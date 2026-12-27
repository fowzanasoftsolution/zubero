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

/// Per-queue configuration state selected by `queue_sel` / PCI common cfg.
#[derive(Debug, Clone)]
pub struct VirtQueueState {
    pub queue_num: u32,
    pub ready: bool,
    pub desc: u64,
    pub avail: u64,
    pub used: u64,
}

impl Default for VirtQueueState {
    fn default() -> Self {
        Self {
            queue_num: DEFAULT_QUEUE_MAX as u32,
            ready: false,
            desc: 0,
            avail: 0,
            used: 0,
        }
    }
}

/// Minimal VirtIO MMIO/PCI transport register state machine supporting modern v2 queue setup.
#[derive(Debug, Clone)]
pub struct VirtioMmioTransport {
    pub device_id: u32,
    pub device_features: u64,
    pub driver_features: u64,
    pub device_features_sel: u32,
    pub driver_features_sel: u32,
    pub queue_sel: u32,
    pub num_queues: u16,
    pub queues: Vec<VirtQueueState>,
    pub last_notify: Option<u32>,
    pub status: u32,
    pub interrupt_status: u32,
    pub config_space: Vec<u8>,
}

impl VirtioMmioTransport {
    pub fn new(device_id: u32, device_features: u64) -> Self {
        Self::with_queues(device_id, device_features, 1)
    }

    pub fn with_queues(device_id: u32, device_features: u64, num_queues: u16) -> Self {
        let num_queues = num_queues.max(1);
        Self {
            device_id,
            device_features,
            driver_features: 0,
            device_features_sel: 0,
            driver_features_sel: 0,
            queue_sel: 0,
            num_queues,
            queues: vec![VirtQueueState::default(); num_queues as usize],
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

    /// The currently selected queue, clamping out-of-range selections to queue 0.
    pub fn selected_queue(&self) -> &VirtQueueState {
        let idx = (self.queue_sel as usize).min(self.queues.len() - 1);
        &self.queues[idx]
    }

    pub fn selected_queue_mut(&mut self) -> &mut VirtQueueState {
        let idx = (self.queue_sel as usize).min(self.queues.len() - 1);
        &mut self.queues[idx]
    }

    /// Queue state by index (only valid when the device advertises that queue).
    pub fn queue(&self, index: u32) -> Option<&VirtQueueState> {
        self.queues.get(index as usize)
    }

    /// Take and clear the most recently notified queue index.
    pub fn take_notify(&mut self) -> Option<u32> {
        self.last_notify.take()
    }

    /// Raise the VirtIO used-buffer interrupt status flag (bit 0).
    pub fn raise_used_irq(&mut self) {
        self.interrupt_status |= 1;
    }

    fn reset(&mut self) {
        self.status = 0;
        self.driver_features = 0;
        self.device_features_sel = 0;
        self.driver_features_sel = 0;
        self.queue_sel = 0;
        self.queues
            .iter_mut()
            .for_each(|q| *q = VirtQueueState::default());
        self.last_notify = None;
        self.interrupt_status = 0;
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
            0x44 => u32::from(self.selected_queue().ready),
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
            0x30 => self.queue_sel = val.min(self.num_queues as u32 - 1),
            0x38 => {
                let q = self.selected_queue_mut();
                q.queue_num = val.min(DEFAULT_QUEUE_MAX as u32);
            }
            0x44 => self.selected_queue_mut().ready = val != 0,
            0x50 => self.last_notify = Some(val),
            0x64 => self.interrupt_status &= !val,
            0x70 => {
                if val == 0 {
                    // VirtIO MMIO device reset (vm_reset()).
                    self.reset();
                } else {
                    self.status = val;
                }
            }
            0x80 => {
                let q = self.selected_queue_mut();
                q.desc = (q.desc & 0xFFFF_FFFF_0000_0000) | val as u64;
            }
            0x84 => {
                let q = self.selected_queue_mut();
                q.desc = (q.desc & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32);
            }
            0x90 => {
                let q = self.selected_queue_mut();
                q.avail = (q.avail & 0xFFFF_FFFF_0000_0000) | val as u64;
            }
            0x94 => {
                let q = self.selected_queue_mut();
                q.avail = (q.avail & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32);
            }
            0xA0 => {
                let q = self.selected_queue_mut();
                q.used = (q.used & 0xFFFF_FFFF_0000_0000) | val as u64;
            }
            0xA4 => {
                let q = self.selected_queue_mut();
                q.used = (q.used & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32);
            }
            _ => {}
        }
    }

    fn pci_common_cfg_bytes(&self) -> [u8; 0x40] {
        let mut buf = [0u8; 0x40];
        let device_feature = if self.device_features_sel == 0 {
            self.device_features as u32
        } else {
            (self.device_features >> 32) as u32
        };
        let guest_feature = if self.driver_features_sel == 0 {
            self.driver_features as u32
        } else {
            (self.driver_features >> 32) as u32
        };
        let q = self.selected_queue();
        buf[0..4].copy_from_slice(&self.device_features_sel.to_le_bytes());
        buf[4..8].copy_from_slice(&device_feature.to_le_bytes());
        buf[8..12].copy_from_slice(&self.driver_features_sel.to_le_bytes());
        buf[12..16].copy_from_slice(&guest_feature.to_le_bytes());
        buf[16..18].copy_from_slice(&0xFFFFu16.to_le_bytes()); // msix_config: no MSI-X
        buf[18..20].copy_from_slice(&self.num_queues.to_le_bytes());
        buf[20] = self.status as u8;
        buf[21] = 0; // config_generation
        buf[22..24].copy_from_slice(&(self.queue_sel as u16).to_le_bytes());
        buf[24..26].copy_from_slice(&(q.queue_num as u16).to_le_bytes());
        buf[26..28].copy_from_slice(&0xFFFFu16.to_le_bytes()); // queue_msix_vector
        buf[28..30].copy_from_slice(&(u16::from(q.ready)).to_le_bytes());
        buf[30..32].copy_from_slice(&0u16.to_le_bytes()); // queue_notify_off
        buf[32..40].copy_from_slice(&q.desc.to_le_bytes());
        buf[40..48].copy_from_slice(&q.avail.to_le_bytes());
        buf[48..56].copy_from_slice(&q.used.to_le_bytes());
        buf
    }

    fn apply_pci_common_cfg(&mut self, old: &[u8; 0x40], new: &[u8; 0x40]) {
        let old_dfsel = u32::from_le_bytes(old[0..4].try_into().unwrap());
        let new_dfsel = u32::from_le_bytes(new[0..4].try_into().unwrap());
        if new_dfsel != old_dfsel {
            self.device_features_sel = new_dfsel;
        }
        let old_gfsel = u32::from_le_bytes(old[8..12].try_into().unwrap());
        let new_gfsel = u32::from_le_bytes(new[8..12].try_into().unwrap());
        if new_gfsel != old_gfsel {
            self.driver_features_sel = new_gfsel;
        }
        let old_gf = u32::from_le_bytes(old[12..16].try_into().unwrap());
        let new_gf = u32::from_le_bytes(new[12..16].try_into().unwrap());
        if new_gf != old_gf {
            if new_gfsel == 0 {
                self.driver_features =
                    (self.driver_features & 0xFFFF_FFFF_0000_0000) | new_gf as u64;
            } else {
                self.driver_features =
                    (self.driver_features & 0x0000_0000_FFFF_FFFF) | ((new_gf as u64) << 32);
            }
        }
        if new[20] != old[20] {
            let status = new[20] as u32;
            if status == 0 {
                self.reset();
                return;
            }
            self.status = status;
        }
        let new_qsel = u16::from_le_bytes(new[22..24].try_into().unwrap());
        let old_qsel = u16::from_le_bytes(old[22..24].try_into().unwrap());
        if new_qsel != old_qsel {
            self.queue_sel = (new_qsel as u32).min(self.num_queues.saturating_sub(1) as u32);
        }
        let new_qsize = u16::from_le_bytes(new[24..26].try_into().unwrap());
        let old_qsize = u16::from_le_bytes(old[24..26].try_into().unwrap());
        if new_qsize != old_qsize {
            self.selected_queue_mut().queue_num = (new_qsize as u32).min(DEFAULT_QUEUE_MAX as u32);
        }
        let new_qen = u16::from_le_bytes(new[28..30].try_into().unwrap());
        let old_qen = u16::from_le_bytes(old[28..30].try_into().unwrap());
        if new_qen != old_qen {
            self.selected_queue_mut().ready = new_qen != 0;
        }
        let new_desc = u64::from_le_bytes(new[32..40].try_into().unwrap());
        let old_desc = u64::from_le_bytes(old[32..40].try_into().unwrap());
        if new_desc != old_desc {
            self.selected_queue_mut().desc = new_desc;
        }
        let new_avail = u64::from_le_bytes(new[40..48].try_into().unwrap());
        let old_avail = u64::from_le_bytes(old[40..48].try_into().unwrap());
        if new_avail != old_avail {
            self.selected_queue_mut().avail = new_avail;
        }
        let new_used = u64::from_le_bytes(new[48..56].try_into().unwrap());
        let old_used = u64::from_le_bytes(old[48..56].try_into().unwrap());
        if new_used != old_used {
            self.selected_queue_mut().used = new_used;
        }
    }

    fn pci_read_byte(&mut self, off: u64) -> u8 {
        match off {
            0x0000..=0x03FF => {
                let buf = self.pci_common_cfg_bytes();
                *buf.get(off as usize).unwrap_or(&0)
            }
            0x1000..=0x1FFF => {
                let b = (self.interrupt_status & 0xFF) as u8;
                self.interrupt_status = 0;
                b
            }
            0x2000..=0x2FFF => {
                let idx = (off - 0x2000) as usize;
                self.config_space.get(idx).copied().unwrap_or(0)
            }
            _ => 0,
        }
    }

    /// Read from a PCI BAR window at `bar_off` (common cfg, ISR, device cfg or notify).
    pub fn pci_read(&mut self, bar_off: u64, size: usize) -> u64 {
        let mut val = 0u64;
        for i in 0..size.min(8) {
            val |= (self.pci_read_byte(bar_off.saturating_add(i as u64)) as u64) << (8 * i);
        }
        val
    }

    fn pci_write_byte(&mut self, off: u64, byte: u8) {
        match off {
            0x0000..=0x03FF => {
                let old = self.pci_common_cfg_bytes();
                let mut new = old;
                if let Some(slot) = new.get_mut(off as usize) {
                    *slot = byte;
                }
                self.apply_pci_common_cfg(&old, &new);
            }
            0x2000..=0x2FFF => {
                let idx = (off - 0x2000) as usize;
                if idx >= self.config_space.len() && idx < 0x1000 {
                    self.config_space.resize(idx + 1, 0);
                }
                if let Some(slot) = self.config_space.get_mut(idx) {
                    *slot = byte;
                }
            }
            0x3000..=0x3FFF => {
                // Driver writes the queue index to the notify register.
                self.last_notify = Some((byte as u32) & 0xFF);
                if off == 0x3001 {
                    if let Some(v) = self.last_notify {
                        self.last_notify = Some((v & 0xFF) | ((byte as u32) << 8));
                    }
                }
            }
            _ => {}
        }
    }

    /// Write to a PCI BAR window at `bar_off` (common cfg, ISR, device cfg or notify).
    pub fn pci_write(&mut self, bar_off: u64, size: usize, value: u64) {
        if (0x3000..=0x3FFF).contains(&bar_off) {
            self.last_notify = Some((value & 0xFFFF) as u32);
            return;
        }
        for i in 0..size.min(8) {
            let byte = ((value >> (8 * i)) & 0xFF) as u8;
            self.pci_write_byte(bar_off.saturating_add(i as u64), byte);
        }
    }
}
