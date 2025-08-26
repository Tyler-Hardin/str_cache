#[cfg(test)]
mod tests;

use std::alloc::{Layout, alloc, dealloc};
use std::ptr::NonNull;

use portable_atomic::AtomicU128;
use std::str;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};

#[cfg(all(unix, not(miri)))]
fn page_size() -> usize {
    unsafe {
        let n = libc::sysconf(libc::_SC_PAGESIZE);
        if n > 0 { n as usize } else { 4096 }
    }
}
#[cfg(all(not(unix), not(miri)))]
fn page_size() -> usize {
    4096
}

// Use much smaller page size for miri to speed up tests
#[cfg(miri)]
fn page_size() -> usize {
    64
}

// Global constants for initial capacities
pub const ARENA_INIT_PAGES: usize = 64; // Initial arena size in pages
pub const TABLE_INIT_PAGES: usize = 64; // Initial table size in pages (converted to entries)

// ========================= Arena (unchanged idea) =========================

#[derive(Clone, Copy, Eq)]
pub struct StrHandle(*const u8);

// StrHandle is safe to send between threads since it points to immutable data
// in a global arena that is never freed
unsafe impl Send for StrHandle {}
unsafe impl Sync for StrHandle {}

impl StrHandle {
    #[inline]
    fn new(ptr: *const u8) -> Self {
        Self(ptr)
    }

    #[inline]
    fn as_ptr(self) -> *const u8 {
        self.0
    }

    #[inline]
    fn len(self) -> usize {
        unsafe { *(self.0 as *const u32) as usize }
    }

    #[inline]
    fn as_bytes(self) -> &'static [u8] {
        unsafe {
            let len = self.len();
            std::slice::from_raw_parts(self.0.add(4), len)
        }
    }
}

impl std::ops::Deref for StrHandle {
    type Target = str;

    #[inline]
    fn deref(&self) -> &str {
        unsafe { std::str::from_utf8_unchecked(self.as_bytes()) }
    }
}

// Efficient equality comparison: pointer equality first, then content equality
impl PartialEq for StrHandle {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        // Fast path: if pointers are equal, strings are definitely equal
        if self.0 == other.0 {
            return true;
        }

        // Slow path: compare actual string contents
        // This handles the case where different pointers might contain the same string
        // (though in a well-functioning interner, this shouldn't happen)
        self.as_bytes() == other.as_bytes()
    }
}

// For ordering, we must compare the actual string contents lexicographically
// since pointer ordering has no semantic meaning for strings
impl PartialOrd for StrHandle {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for StrHandle {
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Fast path: if pointers are equal, ordering is Equal
        if self.0 == other.0 {
            return std::cmp::Ordering::Equal;
        }

        // Must compare actual string contents for lexicographical ordering
        self.as_bytes().cmp(other.as_bytes())
    }
}

// Also implement Hash for completeness (useful for HashMap keys, etc.)
impl std::hash::Hash for StrHandle {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // Hash the actual string content, not the pointer
        // This ensures that equal strings have equal hashes even if pointers differ
        self.as_bytes().hash(state);
    }
}

// Debug implementation that shows the actual string content
impl std::fmt::Debug for StrHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Show the actual string content for debugging, not the pointer
        std::fmt::Debug::fmt(&**self, f)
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
            cap,
            write: AtomicUsize::new(0),
            data: data_ptr,
        });
        Box::into_raw(chunk)
    }
    #[inline]
    fn try_reserve(&self, len: usize) -> Option<usize> {
        let mut pos = self.write.load(Ordering::Relaxed);
        loop {
            if pos + len > self.cap {
                return None;
            }
            match self.write.compare_exchange_weak(
                pos,
                pos + len,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(pos),
                Err(cur) => pos = cur,
            }
        }
    }
}

impl Drop for Chunk {
    fn drop(&mut self) {
        // Free the data allocated for this chunk
        unsafe {
            // Use the original page alignment, not the capacity as alignment
            // We need to reconstruct the original layout from when it was allocated
            let page_sz = page_size(); // Could also store this in Chunk if needed
            let layout = Layout::from_size_align_unchecked(self.cap, page_sz);
            dealloc(self.data.as_ptr(), layout);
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
    /// Create arena with default initial capacity based on global constant.
    pub fn new() -> Arc<Self> {
        Self::with_first_pages(ARENA_INIT_PAGES)
    }

    /// Create arena with specific initial capacity in pages.
    pub fn with_first_pages(first_pages: usize) -> Arc<Self> {
        let page_sz = page_size();
        assert!(first_pages > 0);
        let head = unsafe { Chunk::alloc(first_pages, page_sz) };
        Arc::new(Self {
            page_sz,
            first_pages,
            head,
            tail: AtomicPtr::new(head),
        })
    }
    fn grow_pages(prev_pages: usize) -> usize {
        // ceil(prev * 1.5)
        (prev_pages * 15).div_ceil(10)
    }
    fn chunk_pages(&self, c: &Chunk) -> usize {
        c.cap / self.page_sz
    }

    pub fn append(&self, bytes: &[u8]) -> StrHandle {
        let len = bytes.len();
        assert!(len > 0);
        assert!(len <= u32::MAX as usize, "String too long");

        // Need space for length prefix (4 bytes) + string data + up to 3 bytes alignment padding
        let content_len = 4 + len;
        let max_total_len = content_len + 3; // Worst case: need 3 bytes for alignment

        loop {
            let tail = self.tail.load(Ordering::Acquire);
            let t = unsafe { &*tail };
            if let Some(off) = t.try_reserve(max_total_len) {
                // Ensure the offset is 4-byte aligned
                let aligned_off = (off + 3) & !3;

                // Verify we have enough space after alignment
                assert!(aligned_off + content_len <= off + max_total_len);

                // Write length prefix first (now properly aligned)
                let len_bytes = (len as u32).to_le_bytes();
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        len_bytes.as_ptr(),
                        t.data.as_ptr().add(aligned_off),
                        4,
                    );
                    // Then write string data
                    std::ptr::copy_nonoverlapping(
                        bytes.as_ptr(),
                        t.data.as_ptr().add(aligned_off + 4),
                        len,
                    );
                }
                // Return handle pointing to the length prefix
                return StrHandle::new(unsafe { t.data.as_ptr().add(aligned_off) });
            }
            // grow
            let prev_pages = self.chunk_pages(t);
            let mut new_pages = Self::grow_pages(prev_pages);
            let min_pages = max_total_len.div_ceil(self.page_sz).max(1);
            if new_pages < min_pages {
                new_pages = min_pages;
            }
            let new_chunk = unsafe { Chunk::alloc(new_pages, self.page_sz) };
            let linked = t
                .next
                .compare_exchange(
                    std::ptr::null_mut(),
                    new_chunk,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok();
            if linked {
                let _ = self.tail.compare_exchange(
                    tail,
                    new_chunk,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            } else {
                unsafe {
                    drop(Box::from_raw(new_chunk));
                } // clean up loser allocation
            }
        }
    }
}

impl Drop for StringArena {
    fn drop(&mut self) {
        // Walk the linked list and free all chunks
        let mut current = self.head;
        while !current.is_null() {
            unsafe {
                let chunk = Box::from_raw(current);
                current = chunk.next.load(Ordering::Acquire);
                // Chunk::drop will be called automatically when the Box is dropped
            }
        }
    }
}

// ========================= Jagged Hash Table ==============================
//
// A linked list of immutable "segments". Each segment is an open-addressed
// table (linear probing). Inserts probe segment 0, then 1, ...; if all
// segments fail, we link a larger segment and retry. Reads scan all segments.
//
// Now using AtomicU128 to pack hash+pointer inline, eliminating Node allocations.
//

struct Seg {
    cap: usize,               // power-of-two
    mask: usize,              // cap-1
    slots: Box<[AtomicU128]>, // 0 = empty; otherwise (hash << 64) | ptr
    next: AtomicPtr<Seg>,
}

impl Seg {
    #[inline]
    fn pack_hash_ptr(hash: u64, ptr: *const u8) -> u128 {
        ((hash as u128) << 64) | (ptr as u64 as u128)
    }

    #[inline]
    fn unpack_hash_ptr(packed: u128) -> (u64, *const u8) {
        let hash = (packed >> 64) as u64;
        let ptr = packed as u64 as *const u8;
        (hash, ptr)
    }
}
impl Seg {
    fn with_capacity_pow2(cap_pow2: usize) -> Box<Self> {
        assert!(cap_pow2.is_power_of_two());
        let n = cap_pow2;
        let mut slots = Vec::with_capacity(n);
        slots.resize_with(n, || AtomicU128::new(0));
        Box::new(Seg {
            cap: n,
            mask: n - 1,
            slots: slots.into_boxed_slice(),
            next: AtomicPtr::new(std::ptr::null_mut()),
        })
    }

    #[inline]
    fn start(&self, h: u64) -> usize {
        (h as usize) & self.mask
    }

    /// Try to find or claim a slot for `hash`. If found equal returns Some(handle).
    /// If an empty slot is claimed, returns Ok(index) for caller to publish packed data.
    /// If the segment is full along the probe, returns Err to move to next segment.
    fn probe_claim_or_get(
        &self,
        h: u64,
        key_bytes: &[u8],
    ) -> Result<Result<usize, StrHandle>, ()> {
        let mut i = self.start(h);
        let cap = self.cap;
        let mut steps = 0usize;
        loop {
            let packed = self.slots[i].load(Ordering::Acquire);
            if packed == 0 {
                // Empty slot - try to claim with a temporary value to reserve it
                // We can't install the final value yet because we haven't allocated the string
                let temp_packed = Self::pack_hash_ptr(h, std::ptr::null());
                if self.slots[i]
                    .compare_exchange(0, temp_packed, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    return Ok(Ok(i)); // caller will update with real pointer
                } else {
                    // lost race; continue
                }
            } else {
                let (slot_hash, ptr) = Self::unpack_hash_ptr(packed);
                if slot_hash == h && !ptr.is_null() {
                    // Potential match - check string equality
                    let handle = StrHandle::new(ptr);
                    if handle.as_bytes() == key_bytes {
                        return Ok(Err(handle));
                    }
                }
                // Not a match, continue probing
            }
            i = (i + 1) & self.mask;
            steps += 1;
            if steps == cap {
                return Err(());
            } // full cycle -> give up on this seg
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
        Self {
            head,
            tail: AtomicPtr::new(head),
        }
    }
    #[inline]
    fn grow_cap(prev_cap: usize) -> usize {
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
        let linked = t
            .next
            .compare_exchange(
                std::ptr::null_mut(),
                new_ptr,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok();
        if linked {
            let _ = self
                .tail
                .compare_exchange(tail, new_ptr, Ordering::AcqRel, Ordering::Acquire);
        } else {
            unsafe {
                drop(Box::from_raw(new_ptr));
            }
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
            if n.is_null() {
                break;
            }
            cur = n;
        }
    }

    /// Try to find existing or reserve a slot in any segment; if none, append segment and retry.
    fn intern_or_reserve(
        &self,
        h: u64,
        key_bytes: &[u8],
    ) -> Result<StrHandle, (/*seg*/ *const Seg, /*idx*/ usize)> {
        // Probe segments in order: 0,1,2,...
        let mut found_reserve: Option<(*const Seg, usize)> = None;

        self.for_each_segment(|seg| {
            if found_reserve.is_some() {
                return;
            }
            match seg.probe_claim_or_get(h, key_bytes) {
                Ok(Err(_handle)) => {
                    found_reserve = Some((std::ptr::null(), usize::MAX)); /* marker for found */
                }
                Ok(Ok(idx)) => {
                    found_reserve = Some((seg as *const Seg, idx));
                }
                Err(()) => { /* this seg is full along probe; continue */ }
            }
        });

        if let Some((seg_ptr, idx)) = found_reserve {
            if idx == usize::MAX {
                // Found existing (encoded by special marker); caller should lookup again to get handle quickly.
                // But to keep API simple, we re-probe to return the handle.
                let mut ret: Option<StrHandle> = None;
                self.for_each_segment(|seg| {
                    if ret.is_some() {
                        return;
                    }
                    let mut i = seg.start(h);
                    let mut steps = 0usize;
                    loop {
                        let packed = seg.slots[i].load(Ordering::Acquire);
                        if packed == 0 {
                            break;
                        }
                        let (slot_hash, ptr) = Seg::unpack_hash_ptr(packed);
                        if slot_hash == h && !ptr.is_null() {
                            let handle = StrHandle::new(ptr);
                            if handle.as_bytes() == key_bytes {
                                ret = Some(handle);
                                break;
                            }
                        }
                        i = (i + 1) & seg.mask;
                        steps += 1;
                        if steps == seg.cap {
                            break;
                        }
                    }
                });
                return Ok(ret.expect("handle must exist"));
            } else {
                return Err((seg_ptr, idx)); // caller publishes packed data here
            }
        }

        // No space found; add a new segment and let caller retry
        self.append_segment();
        Err((std::ptr::null(), usize::MAX))
    }
}

impl Drop for JaggedTable {
    fn drop(&mut self) {
        // Walk the linked list and free all segments
        let mut current = self.head;
        while !current.is_null() {
            unsafe {
                let segment = Box::from_raw(current);
                current = segment.next.load(Ordering::Acquire);
                // Segment will be dropped automatically when the Box is dropped
            }
        }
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

pub struct StrCache {
    arena: Arc<StringArena>,
    table: JaggedTable,
}
impl Default for StrCache {
    fn default() -> Self {
        Self::new()
    }
}

impl StrCache {
    /// Create string cache with default initial capacities based on global constants.
    pub fn new() -> Self {
        Self::with_capacity(
            ARENA_INIT_PAGES,
            Self::table_pages_to_entries(TABLE_INIT_PAGES),
        )
    }

    /// Create string cache with specific initial capacities.
    pub fn with_capacity(first_pages: usize, first_table_cap: usize) -> Self {
        Self {
            arena: StringArena::with_first_pages(first_pages),
            table: JaggedTable::with_capacity_pow2(first_table_cap),
        }
    }

    /// Convert table pages to a reasonable number of hash table entries.
    /// Each AtomicU128 is 16 bytes, so we fit page_size / 16 entries per page.
    fn table_pages_to_entries(pages: usize) -> usize {
        let page_sz = page_size();
        let entries_per_page = page_sz / std::mem::size_of::<portable_atomic::AtomicU128>();
        (pages * entries_per_page).max(64) // Ensure minimum of 64 entries
    }

    /// Insert-or-get. Never moves existing entries; grows by linking a new segment when needed.
    pub fn intern(&self, s: &str) -> StrHandle {
        let bytes = s.as_bytes();
        let h = default_hash(bytes);

        loop {
            match self.table.intern_or_reserve(h, bytes) {
                Ok(handle) => return handle, // already present
                Err((seg_ptr, idx)) => {
                    if seg_ptr.is_null() {
                        // A new segment was appended; retry the whole process.
                        continue;
                    }
                    // We own (seg, idx): append bytes first, then publish packed data
                    let handle = self.arena.append(bytes);
                    let packed = Seg::pack_hash_ptr(h, handle.as_ptr());

                    // Safe publication: atomically update from temporary to final value
                    let seg = unsafe { &*seg_ptr };
                    seg.slots[idx].store(packed, Ordering::Release);
                    return handle;
                }
            }
        }
    }

    /// Lookup without insertion. Scans segments in order.
    pub fn get(&self, s: &str) -> Option<StrHandle> {
        let bytes = s.as_bytes();
        let h = default_hash(bytes);

        let mut found: Option<StrHandle> = None;
        self.table.for_each_segment(|seg| {
            if found.is_some() {
                return;
            }
            let mut i = seg.start(h);
            let mut steps = 0usize;
            loop {
                let packed = seg.slots[i].load(Ordering::Acquire);
                if packed == 0 {
                    break;
                } // empty -> not in this seg
                let (slot_hash, ptr) = Seg::unpack_hash_ptr(packed);
                if slot_hash == h && !ptr.is_null() {
                    let handle = StrHandle::new(ptr);
                    if handle.as_bytes() == bytes {
                        found = Some(handle);
                        break;
                    }
                }
                i = (i + 1) & seg.mask;
                steps += 1;
                if steps == seg.cap {
                    break;
                }
            }
        });
        found
    }

    /// Get the page size used by the internal arena (for debugging/benchmarking).
    pub fn page_size(&self) -> usize {
        self.arena.page_sz
    }
}

// ========================= Global Instance and Free Functions =========================

/// Global string cache instance for convenient access.
/// Initialized lazily on first use with default configuration.
static GLOBAL_CACHE: LazyLock<StrCache> = LazyLock::new(StrCache::new);

/// Intern a string into the global string cache.
///
/// Returns a `StrHandle` that can be used to efficiently access the interned string.
/// If the string was already interned, returns the existing handle.
///
/// # Example
/// ```
/// use str_cache::intern;
///
/// let handle = intern("hello world");
/// let s: &str = &*handle;  // Use Deref to get the string
/// assert_eq!(s, "hello world");
/// ```
pub fn intern(s: &str) -> StrHandle {
    GLOBAL_CACHE.intern(s)
}

/// Look up a string in the global string cache without interning it.
///
/// Returns `Some(handle)` if the string exists in the cache, `None` otherwise.
///
/// # Example
/// ```
/// use str_cache::{intern, get};
///
/// assert_eq!(get("not interned"), None);
///
/// let handle = intern("hello");
/// assert_eq!(get("hello"), Some(handle));
/// ```
pub fn get(s: &str) -> Option<StrHandle> {
    GLOBAL_CACHE.get(s)
}
