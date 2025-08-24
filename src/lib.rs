#[cfg(test)]
mod tests;

use std::alloc::{alloc, Layout};
use std::ptr::NonNull;
use std::slice;
use std::str;
use std::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

#[cfg(all(unix, not(miri)))]
fn page_size() -> usize {
    unsafe {
        let n = libc::sysconf(libc::_SC_PAGESIZE);
        if n > 0 { n as usize } else { 4096 }
    }
}
#[cfg(all(not(unix), not(miri)))]
fn page_size() -> usize { 4096 }

// Use much smaller page size for miri to speed up tests
#[cfg(miri)]
fn page_size() -> usize { 64 }

// ========================= Arena (unchanged idea) =========================

#[derive(Clone, Copy)]
pub struct StrHandle {
    chunk: *const Chunk,
    off: u32,
    len: u32,
}
impl StrHandle {
    #[inline] fn new(chunk: *const Chunk, off: usize, len: usize) -> Self {
        assert!(off <= u32::MAX as usize && len <= u32::MAX as usize);
        Self { chunk, off: off as u32, len: len as u32 }
    }
}

struct Chunk {
    next: AtomicPtr<Chunk>,
    cap: usize,
    write: AtomicUsize,
    data: NonNull<u8>,
}
impl Chunk {
    unsafe fn alloc(pages: usize, page_sz: usize) -> *mut Chunk {
        let cap = pages * page_sz;
        let layout = Layout::from_size_align(cap, page_sz).unwrap();
        let data_ptr = NonNull::new(unsafe { alloc(layout) }).expect("arena alloc failed");
        let chunk = Box::new(Chunk {
            next: AtomicPtr::new(std::ptr::null_mut()),
            cap, write: AtomicUsize::new(0), data: data_ptr,
        });
        Box::into_raw(chunk)
    }
    #[inline] fn try_reserve(&self, len: usize) -> Option<usize> {
        let mut pos = self.write.load(Ordering::Relaxed);
        loop {
            if pos + len > self.cap { return None; }
            match self.write.compare_exchange_weak(
                pos, pos + len, Ordering::AcqRel, Ordering::Relaxed
            ) {
                Ok(_) => return Some(pos),
                Err(cur) => pos = cur,
            }
        }
    }
    #[inline] unsafe fn write_at(&self, off: usize, bytes: &[u8]) {
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.data.as_ptr().add(off), bytes.len());
        }
    }
    #[inline] unsafe fn as_bytes<'a>(&self, off: usize, len: usize) -> &'a [u8] {
        unsafe {
            slice::from_raw_parts(self.data.as_ptr().add(off), len)
        }
    }
}

pub struct StringArena {
    page_sz: usize,
    #[allow(dead_code)]
    first_pages: usize,
    #[allow(dead_code)]
    head: *mut Chunk,
    tail: AtomicPtr<Chunk>,
}

unsafe impl Send for StringArena {}
unsafe impl Sync for StringArena {}
impl StringArena {
    pub fn with_first_pages(first_pages: usize) -> Arc<Self> {
        let page_sz = page_size();
        assert!(first_pages > 0);
        let head = unsafe { Chunk::alloc(first_pages, page_sz) };
        Arc::new(Self { page_sz, first_pages, head, tail: AtomicPtr::new(head) })
    }
    fn grow_pages(prev_pages: usize) -> usize {
        // ceil(prev * 1.5)
        (prev_pages * 15).div_ceil(10)
    }
    fn chunk_pages(&self, c: &Chunk) -> usize { c.cap / self.page_sz }

    pub fn append(&self, bytes: &[u8]) -> StrHandle {
        let len = bytes.len();
        assert!(len > 0);
        loop {
            let tail = self.tail.load(Ordering::Acquire);
            let t = unsafe { &*tail };
            if let Some(off) = t.try_reserve(len) {
                unsafe { t.write_at(off, bytes); }
                return StrHandle::new(tail, off, len);
            }
            // grow
            let prev_pages = self.chunk_pages(t);
            let mut new_pages = Self::grow_pages(prev_pages);
            let min_pages = len.div_ceil(self.page_sz).max(1);
            if new_pages < min_pages { new_pages = min_pages; }
            let new_chunk = unsafe { Chunk::alloc(new_pages, self.page_sz) };
            let linked = t.next.compare_exchange(
                std::ptr::null_mut(), new_chunk, Ordering::AcqRel, Ordering::Acquire
            ).is_ok();
            if linked {
                let _ = self.tail.compare_exchange(tail, new_chunk, Ordering::AcqRel, Ordering::Acquire);
            } else {
                unsafe { drop(Box::from_raw(new_chunk)); } // clean up loser allocation
            }
        }
    }

    /// # Safety
    /// The caller must ensure that the StrHandle is valid and points to memory
    /// that is still allocated and contains valid UTF-8 data.
    #[inline] pub unsafe fn get(&self, h: StrHandle) -> &str {
        let c = unsafe { &*h.chunk };
        let b = unsafe { c.as_bytes(h.off as usize, h.len as usize) };
        unsafe { str::from_utf8_unchecked(b) }
    }
}

// ========================= Jagged Hash Table ==============================
//
// A linked list of immutable "segments". Each segment is an open-addressed
// table (linear probing). Inserts probe segment 0, then 1, ...; if all
// segments fail, we link a larger segment and retry. Reads scan all segments.
//

struct Node { #[allow(dead_code)] hash: u64, handle: StrHandle }

struct Seg {
    cap: usize,                 // power-of-two
    mask: usize,                // cap-1
    hashes: Box<[AtomicU64]>,   // 0 = empty; otherwise hash
    ptrs:   Box<[AtomicPtr<Node>]>, // null = not yet published
    next: AtomicPtr<Seg>,
}
impl Seg {
    fn with_capacity_pow2(cap_pow2: usize) -> Box<Self> {
        assert!(cap_pow2.is_power_of_two());
        let n = cap_pow2;
        let mut hashes = Vec::with_capacity(n);
        hashes.resize_with(n, || AtomicU64::new(0));
        let mut ptrs = Vec::with_capacity(n);
        ptrs.resize_with(n, || AtomicPtr::new(std::ptr::null_mut()));
        Box::new(Seg {
            cap: n, mask: n - 1,
            hashes: hashes.into_boxed_slice(),
            ptrs: ptrs.into_boxed_slice(),
            next: AtomicPtr::new(std::ptr::null_mut()),
        })
    }

    #[inline] fn start(&self, h: u64) -> usize { (h as usize) & self.mask }

    /// Try to find or claim a slot for `hash`. If found equal returns Some(handle).
    /// If an empty slot is claimed, returns Ok(index) for caller to publish Node.
    /// If the segment is full along the probe, returns Err to move to next segment.
    fn probe_claim_or_get<'a>(
        &'a self, h: u64, arena: &'a StringArena, key_bytes: &[u8]
    ) -> Result<Result<usize, StrHandle>, ()> {
        let mut i = self.start(h);
        let cap = self.cap;
        let mut steps = 0usize;
        loop {
            let seen = self.hashes[i].load(Ordering::Acquire);
            if seen == 0 {
                // Try to claim this slot by installing our hash.
                if self.hashes[i].compare_exchange(0, h, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                    return Ok(Ok(i)); // caller will publish Node
                } else {
                    // lost race; continue
                }
            } else if seen == h {
                // Possible match; wait for pointer publish (could be null briefly).
                let p = self.ptrs[i].load(Ordering::Acquire);
                if !p.is_null() {
                    let node = unsafe { &*p };
                    // Confirm equality without allocation.
                    let s = unsafe { arena.get(node.handle) };
                    if s.as_bytes() == key_bytes {
                        return Ok(Err(node.handle));
                    }
                }
            }
            i = (i + 1) & self.mask;
            steps += 1;
            if steps == cap { return Err(()); } // full cycle -> give up on this seg
        }
    }
}

pub struct JaggedTable {
    head: *mut Seg,
    tail: AtomicPtr<Seg>,
}

unsafe impl Send for JaggedTable {}
unsafe impl Sync for JaggedTable {}
impl JaggedTable {
    pub fn with_capacity_pow2(first_cap: usize) -> Self {
        let cap = first_cap.next_power_of_two();
        let head = Box::into_raw(Seg::with_capacity_pow2(cap));
        Self { head, tail: AtomicPtr::new(head) }
    }
    #[inline] fn grow_cap(prev_cap: usize) -> usize {
        // ceil(prev * 1.5), then round *up* to next power-of-two
        let need = (prev_cap * 3).div_ceil(2);
        need.next_power_of_two()
    }
    #[allow(dead_code)]
    fn tail_cap(&self) -> usize {
        let t = self.tail.load(Ordering::Acquire);
        unsafe { &*t }.cap
    }
    /// Append a new segment (if none already linked) and advance tail.
    fn append_segment(&self) {
        let tail = self.tail.load(Ordering::Acquire);
        let t = unsafe { &*tail };
        let new_cap = Self::grow_cap(t.cap);
        let new_box = Seg::with_capacity_pow2(new_cap);
        let new_ptr = Box::into_raw(new_box);
        let linked = t.next.compare_exchange(
            std::ptr::null_mut(), new_ptr, Ordering::AcqRel, Ordering::Acquire
        ).is_ok();
        if linked {
            let _ = self.tail.compare_exchange(tail, new_ptr, Ordering::AcqRel, Ordering::Acquire);
        } else {
            unsafe { drop(Box::from_raw(new_ptr)); }
        }
    }

    /// Iterate segments from head to tail (as observed at call time).
    fn for_each_segment<F: FnMut(&Seg)>(&self, mut f: F) {
        let mut cur = self.head;
        // We don't free segments, so walking `next` is safe.
        loop {
            let s = unsafe { &*cur };
            f(s);
            let n = s.next.load(Ordering::Acquire);
            if n.is_null() { break; }
            cur = n;
        }
    }

    /// Try to find existing or reserve a slot in any segment; if none, append segment and retry.
    fn intern_or_reserve<'a>(
        &'a self, h: u64, arena: &'a StringArena, key_bytes: &[u8]
    ) -> Result<StrHandle, (/*seg*/ *const Seg, /*idx*/ usize)> {
        // Probe segments in order: 0,1,2,...
        let mut found_reserve: Option<(*const Seg, usize)> = None;

        self.for_each_segment(|seg| {
            if found_reserve.is_some() { return; }
            match seg.probe_claim_or_get(h, arena, key_bytes) {
                Ok(Err(_handle)) => { found_reserve = Some((std::ptr::null(), usize::MAX)); /* marker for found */ }
                Ok(Ok(idx))     => { found_reserve = Some((seg as *const Seg, idx)); }
                Err(())         => { /* this seg is full along probe; continue */ }
            }
        });

        if let Some((seg_ptr, idx)) = found_reserve {
            if idx == usize::MAX {
                // Found existing (encoded by special marker); caller should lookup again to get handle quickly.
                // But to keep API simple, we re-probe to return the handle.
                let mut ret: Option<StrHandle> = None;
                self.for_each_segment(|seg| {
                    if ret.is_some() { return; }
                    let mut i = seg.start(h);
                    let mut steps = 0usize;
                    loop {
                        let seen = seg.hashes[i].load(Ordering::Acquire);
                        if seen == 0 { break; }
                        if seen == h {
                            let p = seg.ptrs[i].load(Ordering::Acquire);
                            if !p.is_null() {
                                let node = unsafe { &*p };
                                let s = unsafe { arena.get(node.handle) };
                                if s.as_bytes() == key_bytes {
                                    ret = Some(node.handle); break;
                                }
                            }
                        }
                        i = (i + 1) & seg.mask;
                        steps += 1; if steps == seg.cap { break; }
                    }
                });
                return Ok(ret.expect("handle must exist"));
            } else {
                return Err((seg_ptr, idx)); // caller publishes Node here
            }
        }

        // No space found; add a new segment and let caller retry
        self.append_segment();
        Err((std::ptr::null(), usize::MAX))
    }
}

// ========================= Interner using both ============================

fn default_hash(bytes: &[u8]) -> u64 {
    use fxhash::FxHasher;
    use std::hash::Hasher;
    let mut h = FxHasher::default();
    h.write(bytes);
    h.finish()
}

pub struct LockFreeInterner {
    arena: Arc<StringArena>,
    table: JaggedTable,
}
impl LockFreeInterner {
    pub fn with_capacity(first_pages: usize, first_table_cap: usize) -> Self {
        Self {
            arena: StringArena::with_first_pages(first_pages),
            table: JaggedTable::with_capacity_pow2(first_table_cap),
        }
    }

    /// Insert-or-get. Never moves existing entries; grows by linking a new segment when needed.
    pub fn intern(&self, s: &str) -> StrHandle {
        let bytes = s.as_bytes();
        let h = default_hash(bytes);

        loop {
            match self.table.intern_or_reserve(h, &self.arena, bytes) {
                Ok(handle) => return handle, // already present
                Err((seg_ptr, idx)) => {
                    if seg_ptr.is_null() {
                        // A new segment was appended; retry the whole process.
                        continue;
                    }
                    // We own (seg, idx): append bytes first, then publish Node
                    let handle = self.arena.append(bytes);
                    let node = Box::new(Node { hash: h, handle });
                    let raw = Box::into_raw(node);
                    // Safe publication: pointer after data is written
                    let seg = unsafe { &*seg_ptr };
                    seg.ptrs[idx].store(raw, Ordering::Release);
                    return handle;
                }
            }
        }
    }

    /// Lookup without insertion. Scans segments in order.
    pub fn get(&self, s: &str) -> Option<StrHandle> {
        let bytes = s.as_bytes();
        let h = default_hash(bytes);
        let arena = &self.arena;

        let mut found: Option<StrHandle> = None;
        self.table.for_each_segment(|seg| {
            if found.is_some() { return; }
            let mut i = seg.start(h);
            let mut steps = 0usize;
            loop {
                let seen = seg.hashes[i].load(Ordering::Acquire);
                if seen == 0 { break; } // empty -> not in this seg
                if seen == h {
                    let p = seg.ptrs[i].load(Ordering::Acquire);
                    if !p.is_null() {
                        let node = unsafe { &*p };
                        let existing = unsafe { arena.get(node.handle) };
                        if existing.as_bytes() == bytes { found = Some(node.handle); break; }
                    }
                }
                i = (i + 1) & seg.mask;
                steps += 1; if steps == seg.cap { break; }
            }
        });
        found
    }

    /// Zero-copy resolve.
    /// 
    /// # Safety
    /// The caller must ensure that the StrHandle is valid and points to memory
    /// that is still allocated and contains valid UTF-8 data.
    #[inline] pub unsafe fn resolve(&self, h: StrHandle) -> &str { 
        unsafe { self.arena.get(h) }
    }

    /// Get the page size used by the internal arena (for debugging/benchmarking).
    pub fn page_size(&self) -> usize {
        self.arena.page_sz
    }
}


