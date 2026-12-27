//! Pure-Rust VirtIO 1.2+ split virtqueues, MMIO transport, and core devices.

pub mod bus;
pub mod devices;
pub mod queue;

/// VirtIO 1.2 device IDs.
pub mod device_id {
    pub const NET: u32 = 1;
    pub const BLOCK: u32 = 2;
    pub const CONSOLE: u32 = 3;
    pub const BALLOON: u32 = 5;
    pub const GPU: u32 = 16;
    pub const INPUT: u32 = 18;
    pub const VSOCK: u32 = 19;
    pub const SND: u32 = 25;
}

/// VirtIO MMIO magic value (`"virt"`).
pub const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976;
/// VirtIO MMIO version 2 (modern VirtIO 1.x).
pub const VIRTIO_MMIO_VERSION: u32 = 2;
/// `VIRTIO_F_VERSION_1` (bit 32) — required by Linux on all VirtIO 1.x devices.
pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;
/// Default Zubero PCI/MMIO vendor ID.
pub const ZUBERO_VENDOR_ID: u32 = 0x5A55_4245; // "ZUBE"
/// Maximum descriptors per VirtIO MMIO queue.
pub const DEFAULT_QUEUE_MAX: u16 = 256;

/// Minimal VirtIO MMIO transport register state machine supporting modern v2 queue setup.
#[derive(Debug, Clone)]
pub struct VirtioMmioTransport {
    pub device_id: u32,
    pub device_features: u64,
    pub driver_features: u64,
    pub device_features_sel: u32,
    pub driver_features_sel: u32,
    pub queue_sel: u32,
    pub queue_num: u32,
    pub queue_ready: bool,
    pub queue_desc: u64,
    pub queue_avail: u64,
    pub queue_used: u64,
    pub last_notify: Option<u32>,
    pub status: u32,
    pub interrupt_status: u32,
    pub config_space: Vec<u8>,
}

impl VirtioMmioTransport {
    pub fn new(device_id: u32, device_features: u64) -> Self {
        Self {
            device_id,
            device_features,
            driver_features: 0,
            device_features_sel: 0,
            driver_features_sel: 0,
            queue_sel: 0,
            queue_num: DEFAULT_QUEUE_MAX as u32,
            queue_ready: false,
            queue_desc: 0,
            queue_avail: 0,
            queue_used: 0,
            last_notify: None,
            status: 0,
            interrupt_status: 0,
            config_space: Vec::new(),
        }
    }

    /// Populate VirtIO MMIO device configuration space (served at `0x100..`).
    pub fn set_config(&mut self, bytes: &[u8]) {
        self.config_space = bytes.to_vec();
    }

    /// Set `virtio_blk_config.capacity` (number of 512-byte sectors).
    pub fn set_blk_capacity(&mut self, sectors: u64) {
        self.set_config(&sectors.to_le_bytes());
    }

    /// Take and clear the most recently notified queue index.
    pub fn take_notify(&mut self) -> Option<u32> {
        self.last_notify.take()
    }

    /// Raise the VirtIO used-buffer interrupt status flag (bit 0).
    pub fn raise_used_irq(&mut self) {
        self.interrupt_status |= 1;
    }

    pub fn read_reg(&self, offset: u64) -> u32 {
        match offset {
            0x00 => VIRTIO_MMIO_MAGIC,
            0x04 => VIRTIO_MMIO_VERSION,
            0x08 => self.device_id,
            0x0C => ZUBERO_VENDOR_ID,
            0x10 => {
                if self.device_features_sel == 0 {
                    self.device_features as u32
                } else {
                    (self.device_features >> 32) as u32
                }
            }
            0x34 => DEFAULT_QUEUE_MAX as u32,
            0x44 => self.queue_ready as u32,
            0x60 => self.interrupt_status,
            0x70 => self.status,
            off if off >= 0x100 => {
                let idx = (off - 0x100) as usize;
                let mut buf = [0u8; 4];
                if idx < self.config_space.len() {
                    let n = (self.config_space.len() - idx).min(4);
                    buf[..n].copy_from_slice(&self.config_space[idx..idx + n]);
                }
                u32::from_le_bytes(buf)
            }
            _ => 0,
        }
    }

    pub fn write_reg(&mut self, offset: u64, val: u32) {
        match offset {
            0x14 => self.device_features_sel = val,
            0x20 => {
                if self.driver_features_sel == 0 {
                    self.driver_features =
                        (self.driver_features & 0xFFFF_FFFF_0000_0000) | val as u64;
                } else {
                    self.driver_features =
                        (self.driver_features & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32);
                }
            }
            0x24 => self.driver_features_sel = val,
            0x30 => self.queue_sel = val,
            0x38 => self.queue_num = val.min(DEFAULT_QUEUE_MAX as u32),
            0x44 => self.queue_ready = val != 0,
            0x50 => self.last_notify = Some(val),
            0x64 => self.interrupt_status &= !val,
            0x70 => {
                if val == 0 {
                    // VirtIO MMIO device reset (vm_reset()).
                    self.status = 0;
                    self.driver_features = 0;
                    self.device_features_sel = 0;
                    self.driver_features_sel = 0;
                    self.queue_sel = 0;
                    self.queue_ready = false;
                    self.queue_desc = 0;
                    self.queue_avail = 0;
                    self.queue_used = 0;
                    self.last_notify = None;
                    self.interrupt_status = 0;
                } else {
                    self.status = val;
                }
            }
            0x80 => self.queue_desc = (self.queue_desc & 0xFFFF_FFFF_0000_0000) | val as u64,
            0x84 => {
                self.queue_desc = (self.queue_desc & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32)
            }
            0x90 => self.queue_avail = (self.queue_avail & 0xFFFF_FFFF_0000_0000) | val as u64,
            0x94 => {
                self.queue_avail = (self.queue_avail & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32)
            }
            0xA0 => self.queue_used = (self.queue_used & 0xFFFF_FFFF_0000_0000) | val as u64,
            0xA4 => {
                self.queue_used = (self.queue_used & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32)
            }
            _ => {}
        }
    }
}
