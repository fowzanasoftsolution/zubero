//! Guest physical memory management and atomic dirty-page tracking for Zubero.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

/// Default guest page size (4 KiB).
pub const PAGE_SIZE: usize = 4096;

/// Errors returned by guest physical memory operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemError {
    /// Requested guest physical address range is not mapped.
    Unmapped { addr: u64, len: usize },
    /// Offset or length overflows 64-bit address space.
    Overflow { addr: u64, len: usize },
    /// Two memory regions overlap in guest physical address space.
    Overlap { start: u64, end: u64 },
    /// Region length must be non-zero and page-aligned.
    InvalidAlignment { addr: u64, len: usize },
    /// Backing storage failed to initialize.
    Backing(String),
}

impl fmt::Display for MemError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unmapped { addr, len } => {
                write!(
                    f,
                    "unmapped guest address range: {addr:#x}..{:#x}",
                    addr + *len as u64
                )
            }
            Self::Overflow { addr, len } => {
                write!(f, "guest address overflow: addr={addr:#x}, len={len}")
            }
            Self::Overlap { start, end } => {
                write!(f, "overlapping guest memory region: {start:#x}..{end:#x}")
            }
            Self::InvalidAlignment { addr, len } => {
                write!(
                    f,
                    "region must be page-aligned and non-empty: addr={addr:#x}, len={len}"
                )
            }
            Self::Backing(msg) => write!(f, "memory backing error: {msg}"),
        }
    }
}

impl std::error::Error for MemError {}

/// Lock-free bitmap tracking dirty guest pages inside a memory region.
#[derive(Debug)]
pub struct DirtyBitmap {
    num_pages: usize,
    words: Vec<AtomicU64>,
}

impl DirtyBitmap {
    /// Create a new bitmap covering `num_pages`, all initially clean.
    pub fn new(num_pages: usize) -> Self {
        let word_count = num_pages.div_ceil(64);
        let words = (0..word_count).map(|_| AtomicU64::new(0)).collect();
        Self { num_pages, words }
    }

    /// Total number of pages tracked by this bitmap.
    pub fn num_pages(&self) -> usize {
        self.num_pages
    }

    /// Mark a single page index as dirty.
    pub fn mark_dirty(&self, page_index: usize) {
        if page_index < self.num_pages {
            let word = page_index / 64;
            let bit = 1u64 << (page_index % 64);
            self.words[word].fetch_or(bit, Ordering::Release);
        }
    }

    /// Mark an inclusive-exclusive byte range within the region as dirty.
    pub fn mark_range_dirty(&self, offset: usize, len: usize) {
        if len == 0 {
            return;
        }
        let start_page = offset / PAGE_SIZE;
        let end_page = (offset + len - 1) / PAGE_SIZE;
        for page in start_page..=end_page.min(self.num_pages.saturating_sub(1)) {
            self.mark_dirty(page);
        }
    }

    /// Check whether a page is currently marked dirty.
    pub fn is_dirty(&self, page_index: usize) -> bool {
        if page_index >= self.num_pages {
            return false;
        }
        let word = page_index / 64;
        let bit = 1u64 << (page_index % 64);
        (self.words[word].load(Ordering::Acquire) & bit) != 0
    }

    /// Count how many pages are currently marked dirty.
    pub fn count_dirty(&self) -> usize {
        self.words
            .iter()
            .map(|w| w.load(Ordering::Acquire).count_ones() as usize)
            .sum()
    }

    /// Atomically drain all dirty page indices and reset them to clean.
    pub fn take_dirty_pages(&self) -> Vec<usize> {
        let mut dirty = Vec::new();
        for (word_idx, word) in self.words.iter().enumerate() {
            let mut val = word.swap(0, Ordering::AcqRel);
            while val != 0 {
                let tz = val.trailing_zeros() as usize;
                let page_idx = word_idx * 64 + tz;
                if page_idx < self.num_pages {
                    dirty.push(page_idx);
                }
                val &= val - 1;
            }
        }
        dirty
    }

    /// Reset all bits to clean.
    pub fn reset(&self) {
        for word in &self.words {
            word.store(0, Ordering::Release);
        }
    }
}

/// Backing storage kind for a guest memory region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackingKind {
    /// Portable anonymous heap backing (default, works everywhere).
    Anonymous,
    /// Placeholder descriptor for Linux `memfd_create`.
    Memfd,
    /// Placeholder descriptor for Windows shared memory section.
    WindowsSection,
}

/// A contiguous, page-aligned region of guest physical RAM.
pub struct GuestRegion {
    guest_base: u64,
    data: RwLock<Vec<u8>>,
    data_offset: usize,
    usable_len: usize,
    dirty: DirtyBitmap,
    backing: BackingKind,
    track_dirty: bool,
}

impl fmt::Debug for GuestRegion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GuestRegion")
            .field("guest_base", &format_args!("{:#x}", self.guest_base))
            .field("len", &self.len())
            .field("backing", &self.backing)
            .field("track_dirty", &self.track_dirty)
            .field("dirty_pages", &self.dirty.count_dirty())
            .finish()
    }
}

impl GuestRegion {
    /// Allocate a zeroed, 4 KiB host-page-aligned guest memory region starting at `guest_base`.
    /// The backing buffer never reallocates, so `host_ptr()` stays stable for hypervisor mapping.
    pub fn new(guest_base: u64, len: usize, track_dirty: bool) -> Result<Self, MemError> {
        if len == 0
            || !(guest_base as usize).is_multiple_of(PAGE_SIZE)
            || !len.is_multiple_of(PAGE_SIZE)
        {
            return Err(MemError::InvalidAlignment {
                addr: guest_base,
                len,
            });
        }
        let num_pages = len / PAGE_SIZE;
        let buf = vec![0u8; len + PAGE_SIZE];
        let data_offset = (PAGE_SIZE - (buf.as_ptr() as usize % PAGE_SIZE)) % PAGE_SIZE;
        Ok(Self {
            guest_base,
            data: RwLock::new(buf),
            data_offset,
            usable_len: len,
            dirty: DirtyBitmap::new(num_pages),
            backing: BackingKind::Anonymous,
            track_dirty,
        })
    }

    /// Return a 4 KiB-aligned raw pointer to the start of this region's guest RAM.
    ///
    /// # Safety
    /// Caller must ensure the returned pointer does not outlive this `GuestRegion` and
    /// respect concurrent access rules with the hypervisor.
    pub unsafe fn host_ptr(&self) -> Result<*mut u8, MemError> {
        let mut guard = self
            .data
            .write()
            .map_err(|_| MemError::Backing("lock poisoned".into()))?;
        Ok(unsafe { guard.as_mut_ptr().add(self.data_offset) })
    }

    /// Guest physical start address.
    pub fn guest_base(&self) -> u64 {
        self.guest_base
    }

    /// Exclusive guest physical end address.
    pub fn guest_end(&self) -> u64 {
        self.guest_base + self.len() as u64
    }

    /// Length of this region in bytes.
    pub fn len(&self) -> usize {
        self.usable_len
    }

    /// Returns true if region has zero length.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Backing storage kind.
    pub fn backing_kind(&self) -> BackingKind {
        self.backing
    }

    /// Returns true if `addr..addr+len` falls completely inside this region.
    pub fn contains(&self, addr: u64, len: usize) -> bool {
        if let Some(end) = addr.checked_add(len as u64) {
            addr >= self.guest_base && end <= self.guest_end()
        } else {
            false
        }
    }

    /// Read bytes from `addr` into `dst`.
    pub fn read_bytes(&self, addr: u64, dst: &mut [u8]) -> Result<(), MemError> {
        if !self.contains(addr, dst.len()) {
            return Err(MemError::Unmapped {
                addr,
                len: dst.len(),
            });
        }
        let off = self.data_offset + (addr - self.guest_base) as usize;
        let guard = self
            .data
            .read()
            .map_err(|_| MemError::Backing("lock poisoned".into()))?;
        dst.copy_from_slice(&guard[off..off + dst.len()]);
        Ok(())
    }

    /// Write bytes from `src` into `addr`, marking touched pages dirty if enabled.
    pub fn write_bytes(&self, addr: u64, src: &[u8]) -> Result<(), MemError> {
        if !self.contains(addr, src.len()) {
            return Err(MemError::Unmapped {
                addr,
                len: src.len(),
            });
        }
        let rel = (addr - self.guest_base) as usize;
        let off = self.data_offset + rel;
        let mut guard = self
            .data
            .write()
            .map_err(|_| MemError::Backing("lock poisoned".into()))?;
        guard[off..off + src.len()].copy_from_slice(src);
        if self.track_dirty {
            self.dirty.mark_range_dirty(rel, src.len());
        }
        Ok(())
    }

    /// Access the dirty-page bitmap for this region.
    pub fn dirty_bitmap(&self) -> &DirtyBitmap {
        &self.dirty
    }

    /// Clone a full page by page index within this region.
    pub fn read_page(&self, page_index: usize) -> Result<Vec<u8>, MemError> {
        let off = page_index
            .checked_mul(PAGE_SIZE)
            .ok_or(MemError::Overflow {
                addr: self.guest_base,
                len: PAGE_SIZE,
            })?;
        let mut buf = vec![0u8; PAGE_SIZE];
        self.read_bytes(self.guest_base + off as u64, &mut buf)?;
        Ok(buf)
    }
}

/// Collection of non-overlapping guest physical RAM regions.
#[derive(Debug, Clone, Default)]
pub struct GuestMemoryMap {
    regions: Vec<Arc<GuestRegion>>,
}

impl GuestMemoryMap {
    /// Create an empty guest physical memory map.
    pub fn new() -> Self {
        Self {
            regions: Vec::new(),
        }
    }

    /// Add a new region, rejecting overlaps.
    pub fn add_region(&mut self, region: GuestRegion) -> Result<(), MemError> {
        let start = region.guest_base();
        let end = region.guest_end();
        for existing in &self.regions {
            if start < existing.guest_end() && end > existing.guest_base() {
                return Err(MemError::Overlap { start, end });
            }
        }
        self.regions.push(Arc::new(region));
        self.regions.sort_by_key(|r| r.guest_base());
        Ok(())
    }

    /// All mapped regions sorted by guest base address.
    pub fn regions(&self) -> &[Arc<GuestRegion>] {
        &self.regions
    }

    /// Total mapped RAM across all regions in bytes.
    pub fn total_bytes(&self) -> u64 {
        self.regions.iter().map(|r| r.len() as u64).sum()
    }

    /// Find the region covering `addr..addr+len`.
    pub fn find_region(&self, addr: u64, len: usize) -> Result<&Arc<GuestRegion>, MemError> {
        addr.checked_add(len as u64)
            .ok_or(MemError::Overflow { addr, len })?;
        self.regions
            .iter()
            .find(|r| r.contains(addr, len))
            .ok_or(MemError::Unmapped { addr, len })
    }

    /// Read bytes from guest physical address space.
    pub fn read_bytes(&self, addr: u64, dst: &mut [u8]) -> Result<(), MemError> {
        self.find_region(addr, dst.len())?.read_bytes(addr, dst)
    }

    /// Write bytes into guest physical address space.
    pub fn write_bytes(&self, addr: u64, src: &[u8]) -> Result<(), MemError> {
        self.find_region(addr, src.len())?.write_bytes(addr, src)
    }

    /// Read a little-endian `u16`.
    pub fn read_u16(&self, addr: u64) -> Result<u16, MemError> {
        let mut buf = [0u8; 2];
        self.read_bytes(addr, &mut buf)?;
        Ok(u16::from_le_bytes(buf))
    }

    /// Read a little-endian `u32`.
    pub fn read_u32(&self, addr: u64) -> Result<u32, MemError> {
        let mut buf = [0u8; 4];
        self.read_bytes(addr, &mut buf)?;
        Ok(u32::from_le_bytes(buf))
    }

    /// Read a little-endian `u64`.
    pub fn read_u64(&self, addr: u64) -> Result<u64, MemError> {
        let mut buf = [0u8; 8];
        self.read_bytes(addr, &mut buf)?;
        Ok(u64::from_le_bytes(buf))
    }

    /// Write a little-endian `u16`.
    pub fn write_u16(&self, addr: u64, val: u16) -> Result<(), MemError> {
        self.write_bytes(addr, &val.to_le_bytes())
    }

    /// Write a little-endian `u32`.
    pub fn write_u32(&self, addr: u64, val: u32) -> Result<(), MemError> {
        self.write_bytes(addr, &val.to_le_bytes())
    }

    /// Write a little-endian `u64`.
    pub fn write_u64(&self, addr: u64, val: u64) -> Result<(), MemError> {
        self.write_bytes(addr, &val.to_le_bytes())
    }

    /// Drain dirty pages across all regions as `(guest_phys_addr, page_bytes)` pairs.
    pub fn take_dirty_pages(&self) -> Result<Vec<(u64, Vec<u8>)>, MemError> {
        let mut out = Vec::new();
        for region in &self.regions {
            for page_idx in region.dirty_bitmap().take_dirty_pages() {
                let gpa = region.guest_base() + (page_idx * PAGE_SIZE) as u64;
                let data = region.read_page(page_idx)?;
                out.push((gpa, data));
            }
        }
        Ok(out)
    }

    /// Total dirty pages currently recorded across all regions.
    pub fn total_dirty_pages(&self) -> usize {
        self.regions
            .iter()
            .map(|r| r.dirty_bitmap().count_dirty())
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_alignment_and_overlap_checks() {
        assert!(GuestRegion::new(0x100, PAGE_SIZE, true).is_err());
        assert!(GuestRegion::new(0, 123, true).is_err());
        assert!(GuestRegion::new(0, 0, true).is_err());

        let mut mem = GuestMemoryMap::new();
        mem.add_region(GuestRegion::new(0x1000, PAGE_SIZE * 4, true).unwrap())
            .unwrap();
        assert_eq!(
            mem.add_region(GuestRegion::new(0x2000, PAGE_SIZE, true).unwrap()),
            Err(MemError::Overlap {
                start: 0x2000,
                end: 0x3000
            })
        );
        mem.add_region(GuestRegion::new(0x5000, PAGE_SIZE * 2, true).unwrap())
            .unwrap();
        assert_eq!(mem.total_bytes(), (PAGE_SIZE * 6) as u64);
    }

    #[test]
    fn read_write_and_dirty_tracking() {
        let mut mem = GuestMemoryMap::new();
        mem.add_region(GuestRegion::new(0x10_0000, PAGE_SIZE * 8, true).unwrap())
            .unwrap();

        mem.write_u64(0x10_0000, 0xDEAD_BEEF_CAFE_BABE).unwrap();
        mem.write_u32(0x10_2004, 0x1234_5678).unwrap();
        assert_eq!(mem.read_u64(0x10_0000).unwrap(), 0xDEAD_BEEF_CAFE_BABE);
        assert_eq!(mem.read_u32(0x10_2004).unwrap(), 0x1234_5678);
        assert_eq!(mem.total_dirty_pages(), 2);

        let dirty = mem.take_dirty_pages().unwrap();
        assert_eq!(dirty.len(), 2);
        assert_eq!(dirty[0].0, 0x10_0000);
        assert_eq!(dirty[1].0, 0x10_2000);
        assert_eq!(mem.total_dirty_pages(), 0);
    }

    #[test]
    fn unmapped_access_errors() {
        let mut mem = GuestMemoryMap::new();
        mem.add_region(GuestRegion::new(0, PAGE_SIZE, false).unwrap())
            .unwrap();
        assert!(mem.read_u32(PAGE_SIZE as u64).is_err());
        assert!(mem
            .write_bytes(PAGE_SIZE as u64 - 2, &[1, 2, 3, 4])
            .is_err());
    }
}
