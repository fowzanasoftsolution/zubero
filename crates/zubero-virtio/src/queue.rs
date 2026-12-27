//! Split virtqueue engine operating directly over `zubero-mem::GuestMemoryMap`.

use std::fmt;
use zubero_mem::{GuestMemoryMap, MemError};

pub const VRING_DESC_F_NEXT: u16 = 1;
pub const VRING_DESC_F_WRITE: u16 = 2;

/// Single 16-byte virtqueue descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Descriptor {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

impl Descriptor {
    pub fn read_from(mem: &GuestMemoryMap, addr: u64) -> Result<Self, VirtqError> {
        let mut raw = [0u8; 16];
        mem.read_bytes(addr, &mut raw)?;
        Ok(Self {
            addr: u64::from_le_bytes(raw[0..8].try_into().unwrap()),
            len: u32::from_le_bytes(raw[8..12].try_into().unwrap()),
            flags: u16::from_le_bytes(raw[12..14].try_into().unwrap()),
            next: u16::from_le_bytes(raw[14..16].try_into().unwrap()),
        })
    }

    pub fn has_next(&self) -> bool {
        (self.flags & VRING_DESC_F_NEXT) != 0
    }

    pub fn is_write_only(&self) -> bool {
        (self.flags & VRING_DESC_F_WRITE) != 0
    }
}

/// Errors from split virtqueue processing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VirtqError {
    Memory(MemError),
    InvalidQueueSize(u16),
    DescriptorOutOfBounds(u16),
    ChainTooLong,
    NotReady,
}

impl From<MemError> for VirtqError {
    fn from(e: MemError) -> Self {
        Self::Memory(e)
    }
}

impl fmt::Display for VirtqError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Memory(e) => write!(f, "virtqueue memory error: {e}"),
            Self::InvalidQueueSize(s) => write!(f, "invalid virtqueue size: {s}"),
            Self::DescriptorOutOfBounds(i) => write!(f, "descriptor index out of bounds: {i}"),
            Self::ChainTooLong => write!(f, "descriptor chain exceeded queue size (possible loop)"),
            Self::NotReady => write!(f, "virtqueue is not marked ready"),
        }
    }
}

impl std::error::Error for VirtqError {}

/// A popped descriptor chain ready for device handling.
#[derive(Debug, Clone)]
pub struct DescChain {
    pub head_index: u16,
    pub descriptors: Vec<Descriptor>,
}

/// Pure-Rust split virtqueue state.
#[derive(Debug, Clone)]
pub struct SplitVirtqueue {
    pub size: u16,
    pub ready: bool,
    pub desc_table: u64,
    pub avail_ring: u64,
    pub used_ring: u64,
    next_avail: u16,
    next_used: u16,
}

impl SplitVirtqueue {
    pub fn new(size: u16) -> Result<Self, VirtqError> {
        if size == 0 || !size.is_power_of_two() {
            return Err(VirtqError::InvalidQueueSize(size));
        }
        Ok(Self {
            size,
            ready: false,
            desc_table: 0,
            avail_ring: 0,
            used_ring: 0,
            next_avail: 0,
            next_used: 0,
        })
    }

    /// Pop the next available descriptor chain, if any.
    pub fn pop_avail(&mut self, mem: &GuestMemoryMap) -> Result<Option<DescChain>, VirtqError> {
        if !self.ready {
            return Err(VirtqError::NotReady);
        }
        let avail_idx = mem.read_u16(self.avail_ring + 2)?;
        if avail_idx == self.next_avail {
            return Ok(None);
        }
        let ring_slot = (self.next_avail % self.size) as u64;
        let head = mem.read_u16(self.avail_ring + 4 + ring_slot * 2)?;
        self.next_avail = self.next_avail.wrapping_add(1);

        let mut descriptors = Vec::new();
        let mut idx = head;
        for _ in 0..self.size {
            if idx >= self.size {
                return Err(VirtqError::DescriptorOutOfBounds(idx));
            }
            let desc = Descriptor::read_from(mem, self.desc_table + (idx as u64) * 16)?;
            let has_next = desc.has_next();
            let next = desc.next;
            descriptors.push(desc);
            if !has_next {
                return Ok(Some(DescChain {
                    head_index: head,
                    descriptors,
                }));
            }
            idx = next;
        }
        Err(VirtqError::ChainTooLong)
    }

    /// Push a completed descriptor chain head and bytes written into the used ring.
    pub fn push_used(
        &mut self,
        mem: &GuestMemoryMap,
        head_index: u16,
        written_len: u32,
    ) -> Result<(), VirtqError> {
        if !self.ready {
            return Err(VirtqError::NotReady);
        }
        let slot = (self.next_used % self.size) as u64;
        let elem_addr = self.used_ring + 4 + slot * 8;
        mem.write_u32(elem_addr, head_index as u32)?;
        mem.write_u32(elem_addr + 4, written_len)?;
        self.next_used = self.next_used.wrapping_add(1);
        mem.write_u16(self.used_ring + 2, self.next_used)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zubero_mem::{GuestRegion, PAGE_SIZE};

    #[test]
    fn split_virtqueue_pop_and_push_used() {
        let mut mem = GuestMemoryMap::new();
        mem.add_region(GuestRegion::new(0x1000, PAGE_SIZE * 4, true).unwrap())
            .unwrap();

        let desc_addr = 0x1000;
        let avail_addr = 0x2000;
        let used_addr = 0x3000;

        // Write descriptor 0 -> descriptor 1 (write-only)
        mem.write_u64(desc_addr, 0x4000).unwrap();
        mem.write_u32(desc_addr + 8, 16).unwrap();
        mem.write_u16(desc_addr + 12, VRING_DESC_F_NEXT).unwrap();
        mem.write_u16(desc_addr + 14, 1).unwrap();

        mem.write_u64(desc_addr + 16, 0x4010).unwrap();
        mem.write_u32(desc_addr + 24, 64).unwrap();
        mem.write_u16(desc_addr + 28, VRING_DESC_F_WRITE).unwrap();
        mem.write_u16(desc_addr + 30, 0).unwrap();

        // Publish head 0 in avail ring
        mem.write_u16(avail_addr + 4, 0).unwrap();
        mem.write_u16(avail_addr + 2, 1).unwrap();

        let mut q = SplitVirtqueue::new(8).unwrap();
        q.desc_table = desc_addr;
        q.avail_ring = avail_addr;
        q.used_ring = used_addr;
        q.ready = true;

        let chain = q.pop_avail(&mem).unwrap().expect("expected chain");
        assert_eq!(chain.head_index, 0);
        assert_eq!(chain.descriptors.len(), 2);
        assert!(!chain.descriptors[0].is_write_only());
        assert!(chain.descriptors[1].is_write_only());
        assert!(q.pop_avail(&mem).unwrap().is_none());

        q.push_used(&mem, chain.head_index, 32).unwrap();
        assert_eq!(mem.read_u16(used_addr + 2).unwrap(), 1);
        assert_eq!(mem.read_u32(used_addr + 4).unwrap(), 0);
        assert_eq!(mem.read_u32(used_addr + 8).unwrap(), 32);
    }
}
