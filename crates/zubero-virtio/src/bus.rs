//! Address-decoded MMIO bus routing guest `MmioRead` / `MmioWrite` exits to VirtIO devices.

use crate::queue::SplitVirtqueue;
use crate::VirtioMmioTransport;

/// Single slot on the VirtIO MMIO/PCI BAR bus with persistent virtqueue state.
#[derive(Debug, Clone)]
pub struct MmioSlot {
    pub base: u64,
    pub size: u64,
    pub irq: u32,
    pub transport: VirtioMmioTransport,
    pub active_queues: Vec<Option<SplitVirtqueue>>,
    /// When true, offsets are decoded as a modern VirtIO PCI BAR layout.
    pub pci: bool,
}

/// Bus mapping non-overlapping MMIO ranges to VirtIO transports.
#[derive(Debug, Default, Clone)]
pub struct MmioBus {
    slots: Vec<MmioSlot>,
}

impl MmioBus {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a VirtIO MMIO device at `base..base+size` with the given IRQ number.
    pub fn register(&mut self, base: u64, size: u64, irq: u32, transport: VirtioMmioTransport) {
        let n = transport.num_queues as usize;
        self.slots.push(MmioSlot {
            base,
            size,
            irq,
            transport,
            active_queues: vec![None; n],
            pci: false,
        });
    }

    /// Register a VirtIO PCI BAR window using the modern PCI common/ISR/device/notify layout.
    pub fn register_pci(&mut self, base: u64, size: u64, irq: u32, transport: VirtioMmioTransport) {
        let n = transport.num_queues as usize;
        self.slots.push(MmioSlot {
            base,
            size,
            irq,
            transport,
            active_queues: vec![None; n],
            pci: true,
        });
    }

    /// All registered slots.
    pub fn slots(&self) -> &[MmioSlot] {
        &self.slots
    }

    /// Mutable access to all registered slots.
    pub fn slots_mut(&mut self) -> &mut [MmioSlot] {
        &mut self.slots
    }

    /// True when `addr` is covered by a registered slot.
    pub fn contains(&self, addr: u64) -> bool {
        self.slots
            .iter()
            .any(|s| addr >= s.base && addr < s.base + s.size)
    }

    /// Route a 32-bit MMIO read, returning `Some(value)` if a slot handles `addr`.
    pub fn read(&self, addr: u64) -> Option<u32> {
        self.slots
            .iter()
            .find(|s| addr >= s.base && addr < s.base + s.size)
            .map(|s| s.transport.read_reg(addr - s.base))
    }

    /// Route a sized MMIO read (used for PCI BAR accesses that may be 1/2/4/8 bytes).
    pub fn read_sized(&mut self, addr: u64, size: usize) -> Option<u64> {
        let slot = self
            .slots
            .iter_mut()
            .find(|s| addr >= s.base && addr < s.base + s.size)?;
        let off = addr - slot.base;
        if slot.pci {
            Some(slot.transport.pci_read(off, size))
        } else {
            let value = slot.transport.read_reg(off) as u64;
            let mask = if size >= 4 {
                u64::MAX
            } else {
                (1u64 << (size * 8)) - 1
            };
            Some(value & mask)
        }
    }

    /// Route a 32-bit MMIO write, returning `true` if a slot handled `addr`.
    pub fn write(&mut self, addr: u64, value: u32) -> bool {
        if let Some(slot) = self.find_slot_mut(addr) {
            slot.transport.write_reg(addr - slot.base, value);
            true
        } else {
            false
        }
    }

    /// Route a sized MMIO write (used for PCI BAR accesses that may be 1/2/4/8 bytes).
    pub fn write_sized(&mut self, addr: u64, size: usize, value: u64) -> bool {
        if let Some(slot) = self.find_slot_mut(addr) {
            let off = addr - slot.base;
            if slot.pci {
                slot.transport.pci_write(off, size, value);
            } else {
                slot.transport.write_reg(off, value as u32);
            }
            true
        } else {
            false
        }
    }

    /// Look up the mutable MMIO slot covering `addr`.
    pub fn find_slot_mut(&mut self, addr: u64) -> Option<&mut MmioSlot> {
        self.slots
            .iter_mut()
            .find(|s| addr >= s.base && addr < s.base + s.size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{device_id, VIRTIO_MMIO_MAGIC, VIRTIO_MMIO_VERSION};

    #[test]
    fn mmio_bus_routes_reads_and_writes() {
        let mut bus = MmioBus::new();
        bus.register(
            0xD000_0000,
            0x200,
            5,
            VirtioMmioTransport::new(device_id::BLOCK, 0),
        );
        bus.register(
            0xD000_0200,
            0x200,
            6,
            VirtioMmioTransport::new(device_id::CONSOLE, 0),
        );

        assert_eq!(bus.read(0xD000_0000), Some(VIRTIO_MMIO_MAGIC));
        assert_eq!(bus.read(0xD000_0004), Some(VIRTIO_MMIO_VERSION));
        assert_eq!(bus.read(0xD000_0008), Some(device_id::BLOCK));
        assert_eq!(bus.read(0xD000_0208), Some(device_id::CONSOLE));
        assert!(bus.write(0xD000_0270, 0x0F));
        assert_eq!(bus.read(0xD000_0270), Some(0x0F));
        assert_eq!(bus.read(0xE000_0000), None);
    }
}
