//! Minimal PCI bus + modern VirtIO PCI capability emulation.
//!
//! Only what Linux's `virtio_pci` modern driver needs is modelled: a type-0
//! endpoint with a single 16 KiB MMIO BAR and the vendor capability chain
//! (common, notify, ISR, device).

/// Size of each VirtIO PCI BAR window: common (0x0000), ISR (0x1000),
/// device config (0x2000), notify (0x3000).
pub const VIRTIO_PCI_BAR_SIZE: u32 = 0x4000;

/// One PCI function backed by a slot on the VMM MMIO bus (for VirtIO) or by
/// dedicated device emulation (for the Goldfish address-space controller).
#[derive(Debug, Clone)]
pub struct PciDevice {
    pub dev: u8,
    pub func: u8,
    pub slot_index: usize,
    pub irq: u32,
    pub bar_base: u32,
    pub bar1_base: u32,
    pub bar0_size: u32,
    pub bar1_size: u32,
    pub is_virtio: bool,
    pub bar_sizing: bool,
    pub bar1_sizing: bool,
    config: [u8; 256],
}

impl PciDevice {
    pub fn new(
        dev: u8,
        func: u8,
        slot_index: usize,
        irq: u32,
        virtio_device_id: u32,
        device_cfg_len: u32,
        bar_base: u32,
    ) -> Self {
        let mut config = [0u8; 256];
        // VirtIO modern PCI vendor/device IDs (0x1040 + virtio device type).
        config[0..2].copy_from_slice(&0x1AF4u16.to_le_bytes());
        config[2..4].copy_from_slice(&(0x1040u16 + virtio_device_id as u16).to_le_bytes());
        config[4..6].copy_from_slice(&0u16.to_le_bytes()); // command
        config[6..8].copy_from_slice(&0x0010u16.to_le_bytes()); // status: capabilities list
        config[8] = 0; // revision
        config[9] = 0; // programming interface
        config[10] = 0x80; // subclass: other
        config[11] = 0x08; // base class: system peripheral
        config[14] = 0; // header type: normal device
        config[0x10..0x14].copy_from_slice(&bar_base.to_le_bytes());
        config[0x2C..0x2E].copy_from_slice(&0x1AF4u16.to_le_bytes());
        config[0x2E..0x30].copy_from_slice(&0x1100u16.to_le_bytes());
        config[0x34] = 0x40; // capability list pointer
        config[0x3C] = 0; // interrupt line
        config[0x3D] = 1; // interrupt pin: INTA#

        // Vendor-specific capabilities chain.
        let common = 0x40usize;
        config[common] = 0x09;
        config[common + 1] = 0x50;
        config[common + 2] = 16;
        config[common + 3] = 1; // VIRTIO_PCI_CAP_COMMON_CFG
        config[common + 4] = 0; // BAR 0
        config[common + 8..common + 12].copy_from_slice(&0x0000u32.to_le_bytes());
        config[common + 12..common + 16].copy_from_slice(&0x0100u32.to_le_bytes());

        let notify = 0x50usize;
        config[notify] = 0x09;
        config[notify + 1] = 0x64;
        config[notify + 2] = 20;
        config[notify + 3] = 2; // VIRTIO_PCI_CAP_NOTIFY_CFG
        config[notify + 4] = 0;
        config[notify + 8..notify + 12].copy_from_slice(&0x3000u32.to_le_bytes());
        config[notify + 12..notify + 16].copy_from_slice(&0x1000u32.to_le_bytes());
        config[notify + 16..notify + 20].copy_from_slice(&4u32.to_le_bytes());

        let isr = 0x64usize;
        config[isr] = 0x09;
        config[isr + 1] = 0x74;
        config[isr + 2] = 16;
        config[isr + 3] = 3; // VIRTIO_PCI_CAP_ISR_CFG
        config[isr + 4] = 0;
        config[isr + 8..isr + 12].copy_from_slice(&0x1000u32.to_le_bytes());
        config[isr + 12..isr + 16].copy_from_slice(&0x0020u32.to_le_bytes());

        let device = 0x74usize;
        config[device] = 0x09;
        config[device + 1] = 0x00;
        config[device + 2] = 16;
        config[device + 3] = 4; // VIRTIO_PCI_CAP_DEVICE_CFG
        config[device + 4] = 0;
        config[device + 8..device + 12].copy_from_slice(&0x2000u32.to_le_bytes());
        config[device + 12..device + 16].copy_from_slice(&device_cfg_len.to_le_bytes());

        Self {
            dev,
            func,
            slot_index,
            irq,
            bar_base,
            bar1_base: 0,
            bar0_size: VIRTIO_PCI_BAR_SIZE,
            bar1_size: 0,
            is_virtio: true,
            bar_sizing: false,
            bar1_sizing: false,
            config,
        }
    }

    /// Build the Goldfish address-space PCI controller (`0x607d:0xf153`, rev 1).
    pub fn new_goldfish_address_space(
        dev: u8,
        func: u8,
        bar0_base: u32,
        bar0_size: u32,
        bar1_base: u32,
        bar1_size: u32,
    ) -> Self {
        let mut config = [0u8; 256];
        config[0..2].copy_from_slice(&0x607Du16.to_le_bytes());
        config[2..4].copy_from_slice(&0xF153u16.to_le_bytes());
        config[4..6].copy_from_slice(&0u16.to_le_bytes()); // command
        config[6..8].copy_from_slice(&0u16.to_le_bytes()); // status
        config[8] = 1; // revision 1 required by goldfish_address_space.ko
        config[9] = 0; // programming interface
        config[10] = 0x00; // subclass
        config[11] = 0xFF; // base class: unassigned / other
        config[14] = 0; // header type: normal device
        config[0x10..0x14].copy_from_slice(&bar0_base.to_le_bytes());
        config[0x14..0x18].copy_from_slice(&bar1_base.to_le_bytes());
        config[0x3C] = 2; // interrupt line (legacy)
        config[0x3D] = 2; // interrupt pin: INB#

        Self {
            dev,
            func,
            slot_index: usize::MAX,
            irq: 0,
            bar_base: bar0_base,
            bar1_base,
            bar0_size,
            bar1_size,
            is_virtio: false,
            bar_sizing: false,
            bar1_sizing: false,
            config,
        }
    }

    fn read_config_bytes(&self, reg: u16, size: usize) -> u64 {
        let mut value = 0u64;
        for i in 0..size.min(4) {
            let off = (reg as usize + i) & 0xFF;
            let mut byte = self.config[off];
            if off == 0x06 && self.is_virtio {
                byte |= 0x10; // capabilities list bit is read-only set
            }
            if (0x10..0x14).contains(&off) && self.bar_sizing {
                let mask = !(self.bar0_size.max(1) - 1);
                byte = ((mask >> (8 * (off - 0x10))) & 0xFF) as u8;
            }
            if (0x14..0x18).contains(&off) && self.bar1_sizing && self.bar1_size > 0 {
                let mask = !(self.bar1_size - 1);
                byte = ((mask >> (8 * (off - 0x14))) & 0xFF) as u8;
            }
            value |= (byte as u64) << (8 * i);
        }
        value
    }

    fn write_config_bytes(&mut self, reg: u16, size: usize, value: u64) {
        for i in 0..size.min(4) {
            let off = (reg as usize + i) & 0xFF;
            // Keep identification and capability metadata read-only.
            if off < 0x04
                || off == 0x06
                || off == 0x07
                || (0x0B..0x10).contains(&off)
                || (0x2C..0x40).contains(&off)
            {
                continue;
            }
            if (0x10..0x18).contains(&off) {
                continue;
            }
            self.config[off] = ((value >> (8 * i)) & 0xFF) as u8;
        }
        // Command register bits are accepted as-is.
    }
}

/// PCI configuration mechanism #1 host bridge (`0xCF8`/`0xCFC`).
#[derive(Debug, Clone, Default)]
pub struct PciHost {
    pub address: u32,
    pub devices: Vec<PciDevice>,
}

impl PciHost {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_device(
        &mut self,
        dev: u8,
        slot_index: usize,
        irq: u32,
        virtio_device_id: u32,
        device_cfg_len: u32,
        bar_base: u32,
    ) {
        self.devices.push(PciDevice::new(
            dev,
            0,
            slot_index,
            irq,
            virtio_device_id,
            device_cfg_len,
            bar_base,
        ));
    }

    pub fn add_goldfish_address_space(
        &mut self,
        dev: u8,
        bar0_base: u32,
        bar0_size: u32,
        bar1_base: u32,
        bar1_size: u32,
    ) {
        self.devices.push(PciDevice::new_goldfish_address_space(
            dev, 0, bar0_base, bar0_size, bar1_base, bar1_size,
        ));
    }

    /// Current BAR0 base for the device at `dev`/function 0.
    pub fn device_bar0(&self, dev: u8) -> Option<u32> {
        self.devices
            .iter()
            .find(|d| d.dev == dev && d.func == 0)
            .map(|d| d.bar_base)
    }

    /// Current BAR1 base for the device at `dev`/function 0.
    pub fn device_bar1(&self, dev: u8) -> Option<u32> {
        self.devices
            .iter()
            .find(|d| d.dev == dev && d.func == 0)
            .map(|d| d.bar1_base)
    }

    pub fn set_address(&mut self, value: u32) {
        self.address = value & 0x80FF_FFFC;
    }

    fn target(&self) -> (u8, u8, u8, u8) {
        let bus = ((self.address >> 16) & 0xFF) as u8;
        let dev = ((self.address >> 11) & 0x1F) as u8;
        let func = ((self.address >> 8) & 0x07) as u8;
        let reg = (self.address & 0xFC) as u8;
        (bus, dev, func, reg)
    }

    fn enabled(&self) -> bool {
        (self.address & 0x8000_0000) != 0
    }

    pub fn config_read(&self, offset: u16, size: usize) -> u64 {
        if !self.enabled() {
            return match size {
                1 => 0xFF,
                2 => 0xFFFF,
                _ => 0xFFFF_FFFF,
            };
        }
        let (bus, dev, func, reg) = self.target();
        if bus != 0 {
            return match size {
                1 => 0xFF,
                2 => 0xFFFF,
                _ => 0xFFFF_FFFF,
            };
        }
        let Some(d) = self.devices.iter().find(|d| d.dev == dev && d.func == func) else {
            return match size {
                1 => 0xFF,
                2 => 0xFFFF,
                _ => 0xFFFF_FFFF,
            };
        };
        let reg = reg.wrapping_add(offset as u8);
        d.read_config_bytes(reg as u16, size)
    }

    /// Write PCI config space and return `(slot_index, new_bar_base)` if a
    /// VirtIO BAR0 moved.
    pub fn config_write(&mut self, offset: u16, size: usize, value: u64) -> Option<(usize, u32)> {
        if !self.enabled() {
            return None;
        }
        let (bus, dev, func, reg) = self.target();
        if bus != 0 {
            return None;
        }
        let d = self
            .devices
            .iter_mut()
            .find(|d| d.dev == dev && d.func == func)?;
        let reg = reg.wrapping_add(offset as u8);
        if size == 4 && reg == 0x10 {
            let val = value as u32;
            if val == 0xFFFF_FFFF {
                d.bar_sizing = true;
                return None;
            }
            d.bar_sizing = false;
            let new_base = val & !(d.bar0_size.max(1) - 1);
            d.bar_base = new_base;
            d.config[0x10..0x14].copy_from_slice(&new_base.to_le_bytes());
            if d.is_virtio {
                return Some((d.slot_index, new_base));
            }
            return None;
        }
        if size == 4 && reg == 0x14 && d.bar1_size > 0 {
            let val = value as u32;
            if val == 0xFFFF_FFFF {
                d.bar1_sizing = true;
                return None;
            }
            d.bar1_sizing = false;
            let new_base = val & !(d.bar1_size - 1);
            d.bar1_base = new_base;
            d.config[0x14..0x18].copy_from_slice(&new_base.to_le_bytes());
            return None;
        }
        d.write_config_bytes(reg as u16, size, value);
        None
    }
}
