//! Goldfish address-space PCI device (`0x607d:0xf153`, revision 1).
//!
//! Android's ranchu graphics stack (`goldfish_address_space` kernel module,
//! `GoldfishAddressSpaceHostMemoryAllocator`, and the gralloc3 mapper) requires
//! this device to allocate and map shared host memory blocks. The guest driver
//! only uses BAR0 (4 KiB control register window) and treats BAR1 as a flat
//! allocatable physical area that userspace mmaps through `remap_pfn_range`.
//!
//! To keep the host footprint bounded, BAR1 is backed by a reserved guest RAM
//! region of [`GOLDFISH_AS_AREA_SIZE`] bytes mapped into WHPX at
//! [`GOLDFISH_AS_AREA_BASE`] (inside the 32-bit PCI MMIO hole).

/// PCI device/function used for the Goldfish address-space controller.
pub const GOLDFISH_AS_PCI_DEV: u8 = 11;
/// Control register BAR (BAR0) base and size.
pub const GOLDFISH_AS_BAR0_BASE: u32 = 0xD800_0000;
pub const GOLDFISH_AS_BAR0_SIZE: u32 = 0x1000;
/// Guest physical base and size of the allocatable area BAR (BAR1).
pub const GOLDFISH_AS_AREA_BASE: u64 = 0xC000_0000;
pub const GOLDFISH_AS_AREA_SIZE: u64 = 0x0800_0000; // 128 MiB

const REG_COMMAND: u32 = 0;
const REG_STATUS: u32 = 4;
const REG_GUEST_PAGE_SIZE: u32 = 8;
const REG_BLOCK_SIZE_LOW: u32 = 12;
const REG_BLOCK_SIZE_HIGH: u32 = 16;
const REG_BLOCK_OFFSET_LOW: u32 = 20;
const REG_BLOCK_OFFSET_HIGH: u32 = 24;
const REG_PING: u32 = 28;
const REG_PING_INFO_ADDR_LOW: u32 = 32;
const REG_PING_INFO_ADDR_HIGH: u32 = 36;
const REG_HANDLE: u32 = 40;
const REG_PHYS_START_LOW: u32 = 44;
const REG_PHYS_START_HIGH: u32 = 48;
const REG_PING_WITH_DATA: u32 = 52;

const CMD_ALLOCATE_BLOCK: u32 = 1;
const CMD_DEALLOCATE_BLOCK: u32 = 2;
const CMD_GEN_HANDLE: u32 = 3;
const CMD_DESTROY_HANDLE: u32 = 4;
const CMD_TELL_PING_INFO_ADDR: u32 = 5;

const EINVAL: u32 = 22;
const ENOMEM: u32 = 12;
const ENOSYS: u32 = 38;

#[derive(Debug, Clone, Copy)]
struct AddressBlock {
    offset: u64,
    size: u64,
    available: bool,
}

/// Register and block-allocator state of the Goldfish address-space device.
#[derive(Debug, Clone)]
pub struct GoldfishAddressSpace {
    status: u32,
    guest_page_size: u32,
    size_low: u32,
    size_high: u32,
    offset_low: u32,
    offset_high: u32,
    ping: u32,
    ping_info_addr_low: u32,
    ping_info_addr_high: u32,
    handle: u32,
    phys_start_low: u32,
    phys_start_high: u32,
    next_handle: u32,
    blocks: Vec<AddressBlock>,
    ping_info_addrs: std::collections::HashMap<u32, u64>,
}

impl Default for GoldfishAddressSpace {
    fn default() -> Self {
        Self {
            status: 0,
            guest_page_size: 4096,
            size_low: 0,
            size_high: 0,
            offset_low: 0,
            offset_high: 0,
            ping: 0,
            ping_info_addr_low: 0,
            ping_info_addr_high: 0,
            handle: 0,
            phys_start_low: 0,
            phys_start_high: 0,
            next_handle: 1,
            blocks: vec![AddressBlock {
                offset: 0,
                size: GOLDFISH_AS_AREA_SIZE,
                available: true,
            }],
            ping_info_addrs: std::collections::HashMap::new(),
        }
    }
}

impl GoldfishAddressSpace {
    pub fn new() -> Self {
        Self::default()
    }

    fn merge(low: u32, high: u32) -> u64 {
        (low as u64) | ((high as u64) << 32)
    }

    /// QEMU's `address_space_align_size`: rounds strictly above `size` with a
    /// guard page, returning 0 for a zero-sized request.
    fn align_size(page_size: u64, size: u64) -> u64 {
        if size == 0 || page_size == 0 {
            return 0;
        }
        let Some(num) = size
            .checked_add(page_size.saturating_mul(2))
            .and_then(|v| v.checked_sub(2))
        else {
            return 0;
        };
        num.checked_div(page_size)
            .and_then(|pages| pages.checked_mul(page_size))
            .unwrap_or(0)
    }

    fn allocate_block(&mut self, size: u64) -> Option<u64> {
        let idx = self
            .blocks
            .iter()
            .enumerate()
            .filter(|(_, b)| b.available && b.size >= size)
            .min_by_key(|(_, b)| b.size)
            .map(|(i, _)| i)?;
        let block = self.blocks[idx];
        let alloc_offset;
        if block.size > size {
            let remaining = block.size - size;
            self.blocks[idx].size = remaining;
            alloc_offset = block.offset + remaining;
            self.blocks.insert(
                idx + 1,
                AddressBlock {
                    offset: alloc_offset,
                    size,
                    available: false,
                },
            );
        } else {
            self.blocks[idx].available = false;
            alloc_offset = block.offset;
        }
        Some(alloc_offset)
    }

    fn deallocate_block(&mut self, offset: u64) -> bool {
        let Some(idx) = self
            .blocks
            .iter()
            .position(|b| b.offset == offset && !b.available)
        else {
            return false;
        };
        self.blocks[idx].available = true;
        if idx + 1 < self.blocks.len() && self.blocks[idx + 1].available {
            let next_size = self.blocks[idx + 1].size;
            self.blocks[idx].size += next_size;
            self.blocks.remove(idx + 1);
        }
        if idx > 0 && self.blocks[idx - 1].available {
            let cur_size = self.blocks[idx].size;
            self.blocks[idx - 1].size += cur_size;
            self.blocks.remove(idx);
        }
        true
    }

    fn run_command(&mut self, cmd: u32) -> u32 {
        match cmd {
            CMD_ALLOCATE_BLOCK => {
                let size = Self::merge(self.size_low, self.size_high);
                let aligned = Self::align_size(self.guest_page_size as u64, size);
                if aligned == 0 {
                    return EINVAL;
                }
                let Some(offset) = self.allocate_block(aligned) else {
                    return ENOMEM;
                };
                self.offset_low = offset as u32;
                self.offset_high = (offset >> 32) as u32;
                self.size_low = aligned as u32;
                self.size_high = (aligned >> 32) as u32;
                if std::env::var_os("ZUBERO_GFX_DEBUG").is_some() {
                    eprintln!(
                        "[goldfish-as] allocate size={size:#x} aligned={aligned:#x} offset={offset:#x}"
                    );
                }
                0
            }
            CMD_DEALLOCATE_BLOCK => {
                let offset = Self::merge(self.offset_low, self.offset_high);
                if self.deallocate_block(offset) {
                    if std::env::var_os("ZUBERO_GFX_DEBUG").is_some() {
                        eprintln!("[goldfish-as] deallocate offset={offset:#x}");
                    }
                    0
                } else {
                    EINVAL
                }
            }
            CMD_GEN_HANDLE => {
                let handle = self.next_handle;
                self.next_handle = self.next_handle.checked_add(1).unwrap_or(1).max(1);
                if self.next_handle == u32::MAX {
                    self.next_handle = 1;
                }
                self.handle = handle;
                0
            }
            CMD_DESTROY_HANDLE => {
                self.ping_info_addrs.remove(&self.handle);
                0
            }
            CMD_TELL_PING_INFO_ADDR => {
                let phys = Self::merge(self.ping_info_addr_low, self.ping_info_addr_high);
                self.ping_info_addrs.insert(self.handle, phys);
                0
            }
            _ => ENOSYS,
        }
    }

    /// The ping-info page guest physical address registered by `handle`, if any.
    pub fn ping_info_addr(&self, handle: u32) -> Option<u64> {
        self.ping_info_addrs.get(&handle).copied()
    }

    /// Allocate a host-managed region (e.g. ASG ring or shared transfer buffer)
    /// from the BAR1 area. Returns its offset relative to `GOLDFISH_AS_AREA_BASE`.
    pub fn allocate_host_block(&mut self, size: u64) -> Option<u64> {
        self.allocate_block(size)
    }

    /// Release a previously allocated host-managed BAR1 block.
    pub fn deallocate_host_block(&mut self, offset: u64) -> bool {
        self.deallocate_block(offset)
    }

    /// True when the last MMIO command destroyed `handle`.
    pub fn last_destroyed_handle(&mut self, off: u64, size: usize, value: u64) -> Option<u32> {
        if size == 4 && off == REG_COMMAND as u64 && value as u32 == CMD_DESTROY_HANDLE {
            Some(self.handle)
        } else {
            None
        }
    }

    fn read_reg(&self, offset: u64, size: usize) -> u64 {
        if size != 4 {
            return 0;
        }
        let off = offset as u32;
        let val = match off {
            REG_STATUS => self.status,
            REG_GUEST_PAGE_SIZE => self.guest_page_size,
            REG_BLOCK_SIZE_LOW => self.size_low,
            REG_BLOCK_SIZE_HIGH => self.size_high,
            REG_BLOCK_OFFSET_LOW => self.offset_low,
            REG_BLOCK_OFFSET_HIGH => self.offset_high,
            REG_PING => self.ping,
            REG_PING_INFO_ADDR_LOW => self.ping_info_addr_low,
            REG_PING_INFO_ADDR_HIGH => self.ping_info_addr_high,
            REG_HANDLE => self.handle,
            REG_PHYS_START_LOW => self.phys_start_low,
            REG_PHYS_START_HIGH => self.phys_start_high,
            _ => 0,
        };
        val as u64
    }

    fn write_reg(&mut self, offset: u64, size: usize, value: u64) {
        if std::env::var_os("ZUBERO_GFX_DEBUG").is_some() {
            eprintln!("[goldfish-as] wr off={offset:#x} size={size} val={value:#x}");
        }
        if size != 4 {
            return;
        }
        let val = value as u32;
        match offset as u32 {
            REG_COMMAND => {
                self.status = self.run_command(val);
            }
            REG_STATUS => {}
            REG_GUEST_PAGE_SIZE => self.guest_page_size = val,
            REG_BLOCK_SIZE_LOW => self.size_low = val,
            REG_BLOCK_SIZE_HIGH => self.size_high = val,
            REG_BLOCK_OFFSET_LOW => self.offset_low = val,
            REG_BLOCK_OFFSET_HIGH => self.offset_high = val,
            REG_PING => self.ping = val,
            REG_PING_INFO_ADDR_LOW => self.ping_info_addr_low = val,
            REG_PING_INFO_ADDR_HIGH => self.ping_info_addr_high = val,
            REG_HANDLE => self.handle = val,
            REG_PHYS_START_LOW => self.phys_start_low = val,
            REG_PHYS_START_HIGH => self.phys_start_high = val,
            REG_PING_WITH_DATA => {}
            _ => {}
        }
    }

    /// MMIO read from the control register BAR.
    pub fn mmio_read(&mut self, offset: u64, size: usize) -> u64 {
        let val = self.read_reg(offset, size);
        if std::env::var_os("ZUBERO_GFX_DEBUG").is_some() {
            eprintln!("[goldfish-as] rd off={offset:#x} size={size} val={val:#x}");
        }
        val
    }

    /// MMIO write to the control register BAR.
    pub fn mmio_write(&mut self, offset: u64, size: usize, value: u64) {
        self.write_reg(offset, size, value);
    }

    /// True when `(offset, size)` is a write to the ping trigger register.
    pub fn is_ping_write(offset: u64, size: usize) -> bool {
        size == 4 && offset == REG_PING as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocator_allocates_and_reclaims_blocks() {
        let mut dev = GoldfishAddressSpace::new();
        // guest_page_size is 4096; 256-byte request is padded with a guard page.
        dev.write_reg(REG_BLOCK_SIZE_LOW as u64, 4, 256);
        dev.write_reg(REG_COMMAND as u64, 4, CMD_ALLOCATE_BLOCK as u64);
        assert_eq!(dev.read_reg(REG_STATUS as u64, 4), 0);
        let off = dev.read_reg(REG_BLOCK_OFFSET_LOW as u64, 4);
        assert_eq!(dev.read_reg(REG_BLOCK_SIZE_LOW as u64, 4), 8192);
        assert_eq!(off, GOLDFISH_AS_AREA_SIZE - 8192);

        dev.write_reg(REG_BLOCK_OFFSET_LOW as u64, 4, off);
        dev.write_reg(REG_COMMAND as u64, 4, CMD_DEALLOCATE_BLOCK as u64);
        assert_eq!(dev.read_reg(REG_STATUS as u64, 4), 0);
        assert_eq!(dev.blocks.len(), 1);
        assert_eq!(dev.blocks[0].size, GOLDFISH_AS_AREA_SIZE);
    }

    #[test]
    fn handles_and_ping_info_roundtrip() {
        let mut dev = GoldfishAddressSpace::new();
        dev.write_reg(REG_COMMAND as u64, 4, CMD_GEN_HANDLE as u64);
        let h = dev.read_reg(REG_HANDLE as u64, 4) as u32;
        assert_ne!(h, 0);
        assert_ne!(h, u32::MAX);
        dev.write_reg(REG_HANDLE as u64, 4, h as u64);
        dev.write_reg(REG_PING_INFO_ADDR_LOW as u64, 4, 0x1234_5000);
        dev.write_reg(REG_COMMAND as u64, 4, CMD_TELL_PING_INFO_ADDR as u64);
        assert_eq!(dev.read_reg(REG_PING_INFO_ADDR_LOW as u64, 4), 0x1234_5000);
    }
}
