//! Core pure-Rust VMM orchestrator for Zubero.

pub mod asg;
pub mod goldfish;
pub mod goldfish_pipe;
pub mod ioapic;
#[cfg(target_os = "linux")]
pub mod kvm_runner;
pub mod loader;
pub mod pci;
pub mod pit;
pub mod serial;
pub mod vsock_host;
#[cfg(target_os = "windows")]
pub mod whpx_runner;

use ioapic::IoApic;
use pci::PciHost;
use pit::Pit8254;
use serial::{Serial16550, COM1_BASE, COM1_END};
use std::fmt;
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use zubero_arch::{aarch64, x86_64, GuestArch};
use zubero_gpu_proto::{read_frame, write_frame, ControlRequest, ControlResponse};
use zubero_hv::{probe_host, HypervisorKind, VcpuExit, X86Vcpu};
use zubero_mem::{GuestMemoryMap, GuestRegion, MemError, PAGE_SIZE};
use zubero_virtio::bus::MmioBus;
use zubero_virtio::devices::{
    CowBlockDevice, VirtioBalloon, VirtioConsole, VirtioNet, VirtioVsock, SECTOR_SIZE,
    VSOCK_GUEST_CID,
};
use zubero_virtio::queue::SplitVirtqueue;
use zubero_virtio::{device_id, VirtioMmioTransport};

/// Snapshot header magic (`"ZBSN"`).
pub const SNAPSHOT_MAGIC: [u8; 4] = *b"ZBSN";

/// Configuration for creating a Zubero VM instance.
#[derive(Debug, Clone)]
pub struct VmConfig {
    pub arch: GuestArch,
    pub memory_mb: u64,
    pub vcpus: u32,
    pub cmdline: String,
    pub disk_bytes: usize,
}

impl Default for VmConfig {
    fn default() -> Self {
        Self {
            arch: GuestArch::X86_64,
            memory_mb: 64,
            vcpus: 2,
            cmdline: "console=ttyS0 androidboot.hardware=zubero".into(),
            disk_bytes: SECTOR_SIZE * 64,
        }
    }
}

/// Errors from VMM initialization or execution.
#[derive(Debug)]
pub enum VmmError {
    Mem(MemError),
    InvalidConfig(String),
    Io(String),
}

impl From<MemError> for VmmError {
    fn from(e: MemError) -> Self {
        Self::Mem(e)
    }
}

impl fmt::Display for VmmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mem(e) => write!(f, "VMM memory error: {e}"),
            Self::InvalidConfig(m) => write!(f, "invalid VM config: {m}"),
            Self::Io(m) => write!(f, "VMM I/O error: {m}"),
        }
    }
}

impl std::error::Error for VmmError {}

/// Live VM instance state owned by `zubero-vmm`.
#[derive(Debug)]
pub struct VmInstance {
    pub config: VmConfig,
    pub mem: GuestMemoryMap,
    pub backend: HypervisorKind,
    pub running: bool,
    pub paused: bool,
    pub block: CowBlockDevice,
    pub extra_blocks: Vec<(u64, CowBlockDevice)>,
    pub console: VirtioConsole,
    pub serial: Serial16550,
    pub pit: Pit8254,
    pub ioapic: IoApic,
    pub balloon: VirtioBalloon,
    pub net: VirtioNet,
    pub input_events: Vec<(u16, u16, i32)>,
    pub mmio_bus: MmioBus,
    pub pci: PciHost,
    pub goldfish_as: goldfish::GoldfishAddressSpace,
    pub goldfish_pipe: goldfish_pipe::GoldfishPipe,
    pub asg_contexts: std::collections::HashMap<u32, asg::AsgContext>,
    pub graphics: asg::GraphicsState,
    pub vsock: VirtioVsock,
    pub vsock_bridge: vsock_host::VsockHostBridge,
}

impl VmInstance {
    /// Allocate guest RAM, install boot structures (E820/boot_params/ACPI or DTB), and wire devices.
    pub fn new(config: VmConfig) -> Result<Self, VmmError> {
        if config.memory_mb == 0 {
            return Err(VmmError::InvalidConfig("memory_mb must be > 0".into()));
        }
        let ram_bytes = config.memory_mb * 1024 * 1024;
        let mut mem = GuestMemoryMap::new();
        let base = match config.arch {
            GuestArch::X86_64 => x86_64::layout::LOW_RAM_START,
            GuestArch::Aarch64 => aarch64::layout::RAM_BASE,
        };
        mem.add_region(GuestRegion::new(base, ram_bytes as usize, true)?)?;
        if matches!(config.arch, GuestArch::X86_64) {
            // Backing RAM for the Goldfish address-space BAR1 area, placed in the
            // 32-bit PCI MMIO hole (not advertised in E820).
            mem.add_region(GuestRegion::new(
                goldfish::GOLDFISH_AS_AREA_BASE,
                goldfish::GOLDFISH_AS_AREA_SIZE as usize,
                false,
            )?)?;
        }

        match config.arch {
            GuestArch::X86_64 => {
                let e820 = x86_64::build_e820_map(ram_bytes);
                let cmd_bytes = config.cmdline.as_bytes();
                if cmd_bytes.len() >= x86_64::layout::CMDLINE_MAX_SIZE {
                    return Err(VmmError::InvalidConfig("cmdline exceeds 4 KiB".into()));
                }
                mem.write_bytes(x86_64::layout::CMDLINE_ADDR, cmd_bytes)?;
                let bp = x86_64::build_boot_params(
                    x86_64::layout::CMDLINE_ADDR,
                    cmd_bytes.len(),
                    0,
                    0,
                    &e820,
                );
                mem.write_bytes(x86_64::layout::ZERO_PAGE_ADDR, &bp)?;
                let rsdp = x86_64::build_acpi_rsdp(x86_64::layout::ACPI_XSDT_ADDR);
                mem.write_bytes(x86_64::layout::ACPI_RSDP_ADDR, &rsdp)?;
                let xsdt = x86_64::build_acpi_xsdt(&[
                    x86_64::layout::ACPI_FADT_ADDR,
                    x86_64::layout::ACPI_MADT_ADDR,
                ]);
                mem.write_bytes(x86_64::layout::ACPI_XSDT_ADDR, &xsdt)?;
                let dsdt = x86_64::build_acpi_dsdt();
                mem.write_bytes(x86_64::layout::ACPI_DSDT_ADDR, &dsdt)?;
                let fadt = x86_64::build_acpi_fadt(x86_64::layout::ACPI_DSDT_ADDR);
                mem.write_bytes(x86_64::layout::ACPI_FADT_ADDR, &fadt)?;
                let madt = x86_64::build_acpi_madt(config.vcpus);
                mem.write_bytes(x86_64::layout::ACPI_MADT_ADDR, &madt)?;
            }
            GuestArch::Aarch64 => {
                let dtb = aarch64::build_arm64_dtb(ram_bytes, config.vcpus, &config.cmdline);
                mem.write_bytes(base, &dtb)?;
            }
        }

        let mut mmio_bus = MmioBus::new();
        let mut pci = PciHost::new();
        // PCI device 1..4: built-in VirtIO devices. Extra block disks start at device 5.
        let register_pci = |mmio_bus: &mut MmioBus,
                            pci: &mut PciHost,
                            dev: u8,
                            base: u64,
                            irq: u32,
                            device_id: u32,
                            transport: VirtioMmioTransport| {
            let slot_index = mmio_bus.slots().len();
            mmio_bus.register_pci(base, pci::VIRTIO_PCI_BAR_SIZE as u64, irq, transport);
            pci.add_device(dev, slot_index, irq, device_id, 0x100, base as u32);
        };
        let mut vsock_transport = VirtioMmioTransport::with_queues(
            device_id::VSOCK,
            zubero_virtio::VIRTIO_F_VERSION_1,
            3,
        );
        vsock_transport.set_config(&VSOCK_GUEST_CID.to_le_bytes());
        register_pci(
            &mut mmio_bus,
            &mut pci,
            1,
            0xD000_0000,
            10,
            device_id::CONSOLE,
            VirtioMmioTransport::with_queues(
                device_id::CONSOLE,
                zubero_virtio::VIRTIO_F_VERSION_1,
                2,
            ),
        );
        register_pci(
            &mut mmio_bus,
            &mut pci,
            2,
            0xD000_4000,
            11,
            device_id::VSOCK,
            vsock_transport,
        );
        register_pci(
            &mut mmio_bus,
            &mut pci,
            3,
            0xD000_8000,
            12,
            device_id::INPUT,
            VirtioMmioTransport::with_queues(
                device_id::INPUT,
                zubero_virtio::VIRTIO_F_VERSION_1,
                2,
            ),
        );
        register_pci(
            &mut mmio_bus,
            &mut pci,
            4,
            0xD000_C000,
            13,
            device_id::BALLOON,
            VirtioMmioTransport::with_queues(
                device_id::BALLOON,
                zubero_virtio::VIRTIO_F_VERSION_1,
                5,
            ),
        );
        pci.add_goldfish_address_space(
            goldfish::GOLDFISH_AS_PCI_DEV,
            goldfish::GOLDFISH_AS_BAR0_BASE,
            goldfish::GOLDFISH_AS_BAR0_SIZE,
            goldfish::GOLDFISH_AS_AREA_BASE as u32,
            goldfish::GOLDFISH_AS_AREA_SIZE as u32,
        );

        let probe = probe_host();
        Ok(Self {
            block: CowBlockDevice::new(vec![0u8; config.disk_bytes]),
            extra_blocks: Vec::new(),
            console: VirtioConsole::new(),
            serial: Serial16550::new(),
            pit: Pit8254::new(),
            ioapic: IoApic::new(),
            balloon: VirtioBalloon::default(),
            net: VirtioNet::default(),
            input_events: Vec::new(),
            mmio_bus,
            pci,
            goldfish_as: goldfish::GoldfishAddressSpace::new(),
            goldfish_pipe: goldfish_pipe::GoldfishPipe::new(),
            asg_contexts: std::collections::HashMap::new(),
            graphics: asg::GraphicsState::new(),
            vsock: VirtioVsock::new(VSOCK_GUEST_CID),
            vsock_bridge: vsock_host::VsockHostBridge::new(),
            backend: probe.preferred_backend,
            running: true,
            paused: false,
            config,
            mem,
        })
    }

    /// Process a single control IPC request against this VM.
    pub fn handle_control(&mut self, req: ControlRequest) -> ControlResponse {
        match req {
            ControlRequest::Ping => ControlResponse::Pong,
            ControlRequest::GetStatus => ControlResponse::Status {
                running: self.running,
                paused: self.paused,
                memory_bytes: self.mem.total_bytes(),
                dirty_pages: self.mem.total_dirty_pages() as u64,
                backend: self.backend.to_string(),
            },
            ControlRequest::Pause => {
                self.paused = true;
                ControlResponse::Ack
            }
            ControlRequest::Resume => {
                self.paused = false;
                ControlResponse::Ack
            }
            ControlRequest::Stop => {
                self.running = false;
                ControlResponse::Ack
            }
            ControlRequest::SetBalloonTarget { pages } => {
                self.balloon.set_target_pages(pages);
                ControlResponse::Ack
            }
            ControlRequest::InjectInput { events } => {
                self.input_events.extend(events);
                ControlResponse::Ack
            }
            ControlRequest::RequestSnapshot { path } => match self.export_dirty_snapshot() {
                Ok(bytes) => match std::fs::write(&path, bytes) {
                    Ok(()) => ControlResponse::Ack,
                    Err(e) => ControlResponse::Error(format!("snapshot write failed: {e}")),
                },
                Err(e) => ControlResponse::Error(e.to_string()),
            },
            ControlRequest::RestoreSnapshot { path } => match std::fs::read(&path) {
                Ok(bytes) => match self.import_dirty_snapshot(&bytes) {
                    Ok(_) => ControlResponse::Ack,
                    Err(e) => ControlResponse::Error(e.to_string()),
                },
                Err(e) => ControlResponse::Error(format!("snapshot read failed: {e}")),
            },
        }
    }

    /// Execute an `x86_64` vCPU exit loop, routing COM1 I/O ports (`0x3F8..=0x3FF`) to `self.serial`.
    pub fn run_x86_vcpu(
        &mut self,
        vcpu: &mut dyn X86Vcpu,
        max_exits: usize,
    ) -> Result<usize, VmmError> {
        let mut exits = 0;
        while self.running && exits < max_exits {
            let exit = vcpu.run_once().map_err(|e| VmmError::Io(e.to_string()))?;
            exits += 1;
            match exit {
                VcpuExit::IoOut { port, data } if (COM1_BASE..=COM1_END).contains(&port) => {
                    for &byte in &data {
                        self.serial.write(port - COM1_BASE, byte);
                    }
                }
                VcpuExit::IoIn { port, .. } if (COM1_BASE..=COM1_END).contains(&port) => {
                    let _ = self.serial.read(port - COM1_BASE);
                }
                VcpuExit::MmioRead { addr, .. } => {
                    let _ = self.mmio_bus.read(addr);
                }
                VcpuExit::MmioWrite { addr, data } => {
                    let mut buf = [0u8; 4];
                    let n = data.len().min(4);
                    buf[..n].copy_from_slice(&data[..n]);
                    let val = u32::from_le_bytes(buf);
                    if self.mmio_bus.write(addr, val) {
                        self.dispatch_mmio_notify(addr)?;
                    }
                }
                VcpuExit::Hlt | VcpuExit::Shutdown => break,
                _ => {}
            }
        }
        Ok(exits)
    }

    /// Attach a file-backed or memory-backed `CowBlockDevice` on the VirtIO MMIO bus,
    /// returning `(mmio_base, irq, virtio_mmio_cmdline_arg)`.
    pub fn attach_block_device(&mut self, dev: CowBlockDevice) -> (u64, u32, String) {
        let idx = self.extra_blocks.len() as u64;
        let pci_dev = 5 + idx as u8;
        let base = 0xD001_0000 + idx * pci::VIRTIO_PCI_BAR_SIZE as u64;
        let irq = 14 + idx as u32;
        let features = zubero_virtio::VIRTIO_F_VERSION_1
            | if dev.read_only {
                zubero_virtio::devices::VIRTIO_BLK_F_RO
            } else {
                0
            };
        let mut transport = VirtioMmioTransport::new(device_id::BLOCK, features);
        transport.set_blk_capacity(dev.num_sectors());
        let slot_index = self.mmio_bus.slots().len();
        self.mmio_bus
            .register_pci(base, pci::VIRTIO_PCI_BAR_SIZE as u64, irq, transport);
        self.pci.add_device(
            pci_dev,
            slot_index,
            irq,
            device_id::BLOCK,
            0x100,
            base as u32,
        );
        self.extra_blocks.push((base, dev));
        // Kept for diagnostic output; the guest kernel uses PCI, not virtio-mmio.
        let arg = format!("virtio_mmio.device=512@{base:#x}:{irq}");
        (base, irq, arg)
    }

    /// Read `size` bytes from PCI configuration mechanism #1 at `offset` into the
    /// currently addressed dword.
    pub fn pci_config_read(&self, offset: u16, size: usize) -> u64 {
        self.pci.config_read(offset, size)
    }

    /// Write PCI config space, updating the MMIO bus slot if BAR0 moves.
    pub fn pci_config_write(&mut self, offset: u16, size: usize, value: u64) {
        if let Some((slot_index, new_base)) = self.pci.config_write(offset, size, value) {
            if let Some(slot) = self.mmio_bus.slots_mut().get_mut(slot_index) {
                slot.base = new_base as u64;
            }
        }
    }

    fn goldfish_as_bar0_base(&self) -> u64 {
        self.pci
            .device_bar0(goldfish::GOLDFISH_AS_PCI_DEV)
            .unwrap_or(goldfish::GOLDFISH_AS_BAR0_BASE) as u64
    }

    /// True when `addr` falls in the Goldfish address-space control BAR.
    pub fn goldfish_as_contains(&self, addr: u64) -> bool {
        let base = self.goldfish_as_bar0_base();
        addr >= base && addr < base + goldfish::GOLDFISH_AS_BAR0_SIZE as u64
    }

    /// MMIO read from the Goldfish address-space control BAR.
    pub fn goldfish_as_read(&mut self, addr: u64, size: usize) -> u64 {
        let off = addr.wrapping_sub(self.goldfish_as_bar0_base());
        self.goldfish_as.mmio_read(off, size)
    }

    /// MMIO write to the Goldfish address-space control BAR.
    pub fn goldfish_as_write(&mut self, addr: u64, size: usize, value: u64) {
        let off = addr.wrapping_sub(self.goldfish_as_bar0_base());
        self.goldfish_as.mmio_write(off, size, value);
        for event in self.goldfish_as.take_events() {
            match event {
                goldfish::AddressSpaceEvent::Allocated { offset, size } => {
                    self.graphics.note_bar1_allocation(offset, size);
                }
                goldfish::AddressSpaceEvent::Deallocated { offset } => {
                    self.graphics.note_bar1_deallocation(offset);
                }
            }
        }
        if let Some(h) = self.goldfish_as.last_destroyed_handle(off, size, value) {
            if let Some(ctx) = self.asg_contexts.remove(&h) {
                self.goldfish_as.deallocate_host_block(ctx.ring_offset);
                self.goldfish_as.deallocate_host_block(ctx.buf_offset);
            }
        }
        if goldfish::GoldfishAddressSpace::is_ping_write(off, size) {
            self.handle_goldfish_as_ping(value as u32);
        }
    }

    /// True when `addr` falls in the Goldfish Pipe v2 MMIO window.
    pub fn goldfish_pipe_contains(&self, addr: u64) -> bool {
        (goldfish_pipe::GOLDFISH_PIPE_BASE
            ..goldfish_pipe::GOLDFISH_PIPE_BASE + goldfish_pipe::GOLDFISH_PIPE_SIZE)
            .contains(&addr)
    }

    /// MMIO read from the Goldfish Pipe v2 device.
    pub fn goldfish_pipe_read(&mut self, addr: u64, size: usize) -> u64 {
        let off = addr.wrapping_sub(goldfish_pipe::GOLDFISH_PIPE_BASE);
        self.goldfish_pipe.mmio_read(off, size)
    }

    /// MMIO write to the Goldfish Pipe v2 device.
    pub fn goldfish_pipe_write(&mut self, addr: u64, size: usize, value: u64) {
        let off = addr.wrapping_sub(goldfish_pipe::GOLDFISH_PIPE_BASE);
        self.goldfish_pipe
            .mmio_write(off, size, value, &mut self.mem);
    }

    /// Pump all active ASG graphics contexts for pending ring descriptors.
    pub fn pump_asg(&mut self) -> usize {
        let mut total = 0;
        for ctx in self.asg_contexts.values_mut() {
            total += ctx.pump(&mut self.mem, &mut self.graphics);
        }
        total
    }

    /// Latest guest framebuffer posted through `rcFBPost` as `(width, height, RGBA8)`.
    pub fn latest_framebuffer(&self) -> Option<(u32, u32, Vec<u8>)> {
        self.graphics
            .latest_frame()
            .map(|frame| (frame.width, frame.height, frame.pixels.clone()))
    }

    /// Monotonic sequence number for the latest posted guest frame.
    pub fn frame_sequence(&self) -> u64 {
        self.graphics.frame_sequence()
    }

    /// Process a ping-info request written by the guest via the `PING`
    /// register. Subdevice-type pings create ASG graphics contexts (type 0)
    /// or echo their metadata unchanged; ASG handles process `ASG_*` commands;
    /// host memory allocator allocate/unallocate commands clear `metadata` to
    /// 0 on success.
    fn handle_goldfish_as_ping(&mut self, handle: u32) {
        let Some(paddr) = self.goldfish_as.ping_info_addr(handle) else {
            return;
        };
        let mut req = [0u8; 40];
        if self.mem.read_bytes(paddr, &mut req).is_err() {
            return;
        }
        let offset = u64::from_le_bytes(req[0..8].try_into().unwrap());
        let size = u64::from_le_bytes(req[8..16].try_into().unwrap());
        let metadata = u64::from_le_bytes(req[16..24].try_into().unwrap());
        // Existing ASG Graphics context handles receive ASG_* commands.
        if let Some(ctx) = self.asg_contexts.get_mut(&handle) {
            let (new_off, new_sz, new_meta) =
                ctx.handle_ping(&mut self.mem, &mut self.graphics, offset, size, metadata);
            req[0..8].copy_from_slice(&new_off.to_le_bytes());
            req[8..16].copy_from_slice(&new_sz.to_le_bytes());
            req[16..24].copy_from_slice(&new_meta.to_le_bytes());
            let _ = self.mem.write_bytes(paddr, &req);
            return;
        }
        // Subdevice-type ping for AddressSpaceDeviceType::Graphics (0).
        // The Linux driver adds `phys_start` (`GOLDFISH_AS_AREA_BASE`) to `offset`
        // before triggering the ping.
        if (offset == 0 || offset == goldfish::GOLDFISH_AS_AREA_BASE)
            && size == 0
            && metadata == asg::SUBDEVICE_GRAPHICS
        {
            if let (Some(ring_off), Some(buf_off)) = (
                self.goldfish_as
                    .allocate_host_block(asg::ASG_RING_STORAGE_SIZE),
                self.goldfish_as.allocate_host_block(asg::ASG_BUFFER_SIZE),
            ) {
                let ctx = asg::AsgContext::new(handle, ring_off, buf_off);
                ctx.init_shared_memory(&mut self.mem);
                self.asg_contexts.insert(handle, ctx);
            }
            req[16..24].copy_from_slice(&0u64.to_le_bytes());
            let _ = self.mem.write_bytes(paddr, &req);
            return;
        }
        // HOST_MEMORY_ALLOCATOR_COMMAND_ALLOCATE_ID (1) / UNALLOCATE_ID (2).
        // Subdevice-type pings have offset==0 && size==0 (e.g. metadata 5/6).
        if (metadata == 1 || metadata == 2) && (offset != 0 || size != 0) {
            req[16..24].copy_from_slice(&0u64.to_le_bytes());
            let _ = self.mem.write_bytes(paddr, &req);
        }
    }

    /// Dispatch any pending VirtIO `QueueNotify` on the slot covering `addr`,
    /// reusing the slot's persistent `SplitVirtqueue` state across requests.
    /// Returns `(completed_count, irq_pin_to_assert)`.
    pub fn dispatch_mmio_notify(&mut self, addr: u64) -> Result<(usize, Option<u32>), VmmError> {
        let Some(slot) = self.mmio_bus.find_slot_mut(addr) else {
            return Ok((0, None));
        };
        if slot.transport.status == 0 {
            slot.active_queues.fill(None);
            return Ok((0, None));
        }
        let Some(notify_q) = slot.transport.take_notify() else {
            return Ok((0, None));
        };
        let qidx = notify_q as usize;
        let Some(qcfg) = slot.transport.queues.get(qidx).cloned() else {
            return Ok((0, None));
        };
        if !qcfg.ready {
            return Ok((0, None));
        }
        let dev_id = slot.transport.device_id;
        let irq = slot.irq;
        let slot_base = slot.base;
        let qsize = qcfg.queue_num as u16;
        if qsize == 0 || !qsize.is_power_of_two() {
            return Ok((0, None));
        }
        if qidx >= slot.active_queues.len() {
            slot.active_queues.resize(qidx + 1, None);
        }
        let mut q = match slot.active_queues[qidx].take() {
            Some(existing)
                if existing.size == qsize
                    && existing.desc_table == qcfg.desc
                    && existing.avail_ring == qcfg.avail
                    && existing.used_ring == qcfg.used =>
            {
                existing
            }
            _ => {
                let mut fresh =
                    SplitVirtqueue::new(qsize).map_err(|e| VmmError::Io(e.to_string()))?;
                fresh.desc_table = qcfg.desc;
                fresh.avail_ring = qcfg.avail;
                fresh.used_ring = qcfg.used;
                fresh.ready = true;
                fresh
            }
        };
        let done = match dev_id {
            device_id::BLOCK => {
                if let Some((_, dev)) = self.extra_blocks.iter_mut().find(|(b, _)| *b == slot_base)
                {
                    dev.process_queue(&mut q, &self.mem)
                        .map_err(|e| VmmError::Io(e.to_string()))?
                } else {
                    self.block
                        .process_queue(&mut q, &self.mem)
                        .map_err(|e| VmmError::Io(e.to_string()))?
                }
            }
            // VirtIO console: queue 0 is port0 RX (device -> guest); queue 1 is TX.
            device_id::CONSOLE => match qidx {
                0 => 0,
                _ => self
                    .console
                    .process_tx_queue(&mut q, &self.mem)
                    .map_err(|e| VmmError::Io(e.to_string()))?,
            },
            device_id::VSOCK => match qidx {
                // VirtIO vsock queue layout: 0 = RX, 1 = TX, 2 = event.
                0 => self
                    .vsock
                    .process_rx_queue(&mut q, &self.mem)
                    .map_err(|e| VmmError::Io(e.to_string()))?,
                1 => self
                    .vsock
                    .process_tx_queue(&mut q, &self.mem)
                    .map_err(|e| VmmError::Io(e.to_string()))?,
                2 => {
                    let mut completed = 0usize;
                    while let Some(chain) = q
                        .pop_avail(&self.mem)
                        .map_err(|e| VmmError::Io(e.to_string()))?
                    {
                        q.push_used(&self.mem, chain.head_index, 0)
                            .map_err(|e| VmmError::Io(e.to_string()))?;
                        completed += 1;
                    }
                    completed
                }
                _ => 0,
            },
            // VirtIO input: queue 0 is the event queue (host -> guest), queue 1
            // is the status queue (guest -> host).
            device_id::INPUT => match qidx {
                0 => {
                    let mut delivered = 0usize;
                    while !self.input_events.is_empty() {
                        let Some(chain) = q
                            .pop_avail(&self.mem)
                            .map_err(|e| VmmError::Io(e.to_string()))?
                        else {
                            break;
                        };
                        if let Some(desc) = chain.descriptors.first() {
                            if desc.is_write_only() && desc.len >= 8 {
                                let (t, c, v) = self.input_events.remove(0);
                                let mut buf = [0u8; 8];
                                buf[0..2].copy_from_slice(&t.to_le_bytes());
                                buf[2..4].copy_from_slice(&c.to_le_bytes());
                                buf[4..8].copy_from_slice(&v.to_le_bytes());
                                self.mem.write_bytes(desc.addr, &buf)?;
                                q.push_used(&self.mem, chain.head_index, 8)
                                    .map_err(|e| VmmError::Io(e.to_string()))?;
                                delivered += 1;
                                continue;
                            }
                        }
                        q.push_used(&self.mem, chain.head_index, 0)
                            .map_err(|e| VmmError::Io(e.to_string()))?;
                    }
                    delivered
                }
                _ => {
                    let mut completed = 0usize;
                    while let Some(chain) = q
                        .pop_avail(&self.mem)
                        .map_err(|e| VmmError::Io(e.to_string()))?
                    {
                        q.push_used(&self.mem, chain.head_index, 0)
                            .map_err(|e| VmmError::Io(e.to_string()))?;
                        completed += 1;
                    }
                    completed
                }
            },
            _ => 0,
        };
        let raise_irq = if let Some(slot) = self.mmio_bus.find_slot_mut(addr) {
            if qidx >= slot.active_queues.len() {
                slot.active_queues.resize(qidx + 1, None);
            }
            slot.active_queues[qidx] = Some(q);
            if done > 0 {
                slot.transport.raise_used_irq();
                Some(irq)
            } else {
                None
            }
        } else {
            None
        };
        Ok((done, raise_irq))
    }

    /// Pump the host-side vsock TCP bridge and deliver any queued host->guest
    /// packets into the guest RX virtqueue. Returns the IRQ to inject if at
    /// least one packet was delivered.
    pub fn pump_vsock_host(&mut self) -> Result<Option<u32>, VmmError> {
        self.vsock_bridge.pump(&mut self.vsock);
        if self.vsock.rx_pending.is_empty() {
            return Ok(None);
        }
        let slot_idx = self
            .mmio_bus
            .slots()
            .iter()
            .position(|s| s.transport.device_id == device_id::VSOCK);
        let Some(slot_idx) = slot_idx else {
            return Ok(None);
        };
        let VmInstance {
            mmio_bus,
            vsock,
            mem,
            ..
        } = self;
        let slot = &mut mmio_bus.slots_mut()[slot_idx];
        if slot.transport.status == 0 {
            return Ok(None);
        }
        let Some(qcfg) = slot.transport.queues.first().cloned() else {
            return Ok(None);
        };
        if !qcfg.ready {
            return Ok(None);
        }
        let qsize = qcfg.queue_num as u16;
        if qsize == 0 || !qsize.is_power_of_two() {
            return Ok(None);
        }
        if slot.active_queues.is_empty() {
            slot.active_queues.resize(1, None);
        }
        let mut q = match slot.active_queues[0].take() {
            Some(existing)
                if existing.size == qsize
                    && existing.desc_table == qcfg.desc
                    && existing.avail_ring == qcfg.avail
                    && existing.used_ring == qcfg.used =>
            {
                existing
            }
            _ => {
                let mut fresh =
                    SplitVirtqueue::new(qsize).map_err(|e| VmmError::Io(e.to_string()))?;
                fresh.desc_table = qcfg.desc;
                fresh.avail_ring = qcfg.avail;
                fresh.used_ring = qcfg.used;
                fresh.ready = true;
                fresh
            }
        };
        let delivered = vsock
            .process_rx_queue(&mut q, mem)
            .map_err(|e| VmmError::Io(e.to_string()))?;
        slot.active_queues[0] = Some(q);
        if delivered > 0 {
            slot.transport.raise_used_irq();
            Ok(Some(slot.irq))
        } else {
            Ok(None)
        }
    }

    /// Serve control IPC connections continuously until `ControlRequest::Stop` is received.
    pub fn serve_control_loop(&mut self, listener: &TcpListener) -> Result<(), VmmError> {
        while self.running {
            self.serve_one_control(listener)?;
        }
        Ok(())
    }

    /// Serialize dirty guest RAM pages into a compact Zubero snapshot blob.
    pub fn export_dirty_snapshot(&self) -> Result<Vec<u8>, VmmError> {
        let dirty = self.mem.take_dirty_pages()?;
        let mut out = Vec::new();
        out.write_all(&SNAPSHOT_MAGIC).unwrap();
        out.write_all(&1u16.to_le_bytes()).unwrap(); // version
        out.write_all(&(PAGE_SIZE as u16).to_le_bytes()).unwrap();
        out.write_all(&(dirty.len() as u64).to_le_bytes()).unwrap();
        for (gpa, data) in dirty {
            out.write_all(&gpa.to_le_bytes()).unwrap();
            out.write_all(&data).unwrap();
        }
        Ok(out)
    }

    /// Restore dirty guest RAM pages from a `ZBSN` snapshot blob, returning the restored page count.
    pub fn import_dirty_snapshot(&mut self, blob: &[u8]) -> Result<u64, VmmError> {
        if blob.len() < 16 {
            return Err(VmmError::InvalidConfig("snapshot header truncated".into()));
        }
        if blob[0..4] != SNAPSHOT_MAGIC {
            return Err(VmmError::InvalidConfig("invalid snapshot magic".into()));
        }
        let version = u16::from_le_bytes(blob[4..6].try_into().unwrap());
        if version != 1 {
            return Err(VmmError::InvalidConfig(format!(
                "unsupported snapshot version: {version}"
            )));
        }
        let page_size = u16::from_le_bytes(blob[6..8].try_into().unwrap()) as usize;
        if page_size != PAGE_SIZE {
            return Err(VmmError::InvalidConfig(format!(
                "snapshot page size mismatch: {page_size}"
            )));
        }
        let count = u64::from_le_bytes(blob[8..16].try_into().unwrap());
        let mut pos = 16usize;
        for _ in 0..count {
            if pos + 8 + page_size > blob.len() {
                return Err(VmmError::InvalidConfig(
                    "snapshot page data truncated".into(),
                ));
            }
            let gpa = u64::from_le_bytes(blob[pos..pos + 8].try_into().unwrap());
            pos += 8;
            self.mem.write_bytes(gpa, &blob[pos..pos + page_size])?;
            pos += page_size;
        }
        Ok(count)
    }

    /// Serve a single TCP control IPC client connection (used by `zubero-cli` and tests).
    pub fn serve_one_control(&mut self, listener: &TcpListener) -> Result<(), VmmError> {
        let (mut stream, _) = listener.accept().map_err(|e| VmmError::Io(e.to_string()))?;
        self.handle_stream(&mut stream)
    }

    fn handle_stream(&mut self, stream: &mut TcpStream) -> Result<(), VmmError> {
        let payload = read_frame(stream).map_err(|e| VmmError::Io(e.to_string()))?;
        let req = ControlRequest::decode(&payload).map_err(|e| VmmError::Io(e.to_string()))?;
        let resp = self.handle_control(req);
        write_frame(stream, &resp.encode()).map_err(|e| VmmError::Io(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vm_initializes_x86_64_boot_structures_and_snapshots() {
        let mut vm = VmInstance::new(VmConfig::default()).unwrap();
        assert_eq!(
            vm.mem
                .read_u32(x86_64::layout::ZERO_PAGE_ADDR + 0x202)
                .unwrap(),
            x86_64::LINUX_HEADER_MAGIC
        );
        let mut rsdp_sig = [0u8; 8];
        vm.mem
            .read_bytes(x86_64::layout::ACPI_RSDP_ADDR, &mut rsdp_sig)
            .unwrap();
        assert_eq!(&rsdp_sig, b"RSD PTR ");

        assert_eq!(
            vm.handle_control(ControlRequest::Ping),
            ControlResponse::Pong
        );
        vm.mem.write_u64(0x10_0000, 0xCAFE_BABE_1234_5678).unwrap();
        assert!(vm.mem.total_dirty_pages() >= 3);
        let snap = vm.export_dirty_snapshot().unwrap();
        assert_eq!(&snap[0..4], &SNAPSHOT_MAGIC);
        assert_eq!(vm.mem.total_dirty_pages(), 0);

        // Overwrite and restore from snapshot.
        vm.mem.write_u64(0x10_0000, 0).unwrap();
        assert_eq!(vm.mem.read_u64(0x10_0000).unwrap(), 0);
        let restored = vm.import_dirty_snapshot(&snap).unwrap();
        assert!(restored >= 3);
        assert_eq!(vm.mem.read_u64(0x10_0000).unwrap(), 0xCAFE_BABE_1234_5678);
    }

    #[test]
    fn vm_initializes_arm64_dtb() {
        let cfg = VmConfig {
            arch: GuestArch::Aarch64,
            memory_mb: 16,
            vcpus: 4,
            cmdline: "console=ttyAMA0".into(),
            disk_bytes: SECTOR_SIZE * 8,
        };
        let vm = VmInstance::new(cfg).unwrap();
        let magic = u32::from_be(vm.mem.read_u32(aarch64::layout::RAM_BASE).unwrap());
        assert_eq!(magic, 0xD00D_FEED);
    }

    #[test]
    fn serial_com1_vcpu_loop_captures_output() {
        use zubero_hv::SoftwareX86Vcpu;
        let mut vm = VmInstance::new(VmConfig {
            memory_mb: 4,
            ..Default::default()
        })
        .unwrap();
        let mut vcpu = SoftwareX86Vcpu::new(
            0,
            vec![
                VcpuExit::IoOut {
                    port: COM1_BASE,
                    data: b"Hello Zubero\n".to_vec(),
                },
                VcpuExit::Hlt,
            ],
        );
        let exits = vm.run_x86_vcpu(&mut vcpu, 10).unwrap();
        assert_eq!(exits, 2);
        assert_eq!(vm.serial.output_string(), "Hello Zubero\n");
    }

    #[cfg(target_os = "windows")]
    static WHPX_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(target_os = "windows")]
    #[test]
    fn whpx_executes_real_x86_serial_payload() {
        let _guard = WHPX_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        use zubero_hv::whpx::{
            is_hypervisor_present, WhpxPartition, WhvRegisterValue, WHV_RUN_VP_EXIT_REASON_X64_HLT,
            WHV_RUN_VP_EXIT_REASON_X64_IO_PORT_ACCESS, WHV_X64_REGISTER_CS, WHV_X64_REGISTER_RAX,
            WHV_X64_REGISTER_RFLAGS, WHV_X64_REGISTER_RIP,
        };
        if !matches!(is_hypervisor_present(), Ok(true)) {
            eprintln!("skipping live WHPX test: hypervisor not enabled on host");
            return;
        }
        // 4 KiB page-aligned guest RAM allocated via Vec with explicit 16-bit code at GPA 0x1000.
        let ram = vec![0u8; PAGE_SIZE * 4];
        let mut vm = VmInstance::new(VmConfig {
            memory_mb: 4,
            ..Default::default()
        })
        .unwrap();

        // 16-bit x86 machine code:
        //   mov dx, 0x3f8   (BA F8 03)
        //   mov al, 'Z'     (B0 5A)
        //   out dx, al      (EE)
        //   mov al, 'u'     (B0 75)
        //   out dx, al      (EE)
        //   mov al, 'b'     (B0 62)
        //   out dx, al      (EE)
        //   mov al, '!'     (B0 21)
        //   out dx, al      (EE)
        //   hlt             (F4)
        let code: &[u8] = &[
            0xBA, 0xF8, 0x03, 0xB0, b'Z', 0xEE, 0xB0, b'u', 0xEE, 0xB0, b'b', 0xEE, 0xB0, b'!',
            0xEE, 0xF4,
        ];
        let mut aligned_ram = ram;
        let page_off = 0x1000;
        aligned_ram[page_off..page_off + code.len()].copy_from_slice(code);

        // Allocate truly page-aligned host memory on Windows using VirtualAlloc isn't needed if we
        // copy into a 4 KiB-aligned offset inside a larger buffer.
        let base_ptr = aligned_ram.as_ptr() as usize;
        let align_pad = (PAGE_SIZE - (base_ptr % PAGE_SIZE)) % PAGE_SIZE;
        let mut big_ram = vec![0u8; PAGE_SIZE * 8];
        let start = (PAGE_SIZE - (big_ram.as_ptr() as usize % PAGE_SIZE)) % PAGE_SIZE;
        big_ram[start + page_off..start + page_off + code.len()].copy_from_slice(code);
        let host_ptr = unsafe { big_ram.as_ptr().add(start) };

        let part =
            WhpxPartition::new(1).expect("WHpxPartition::new should succeed when WHPX active");
        part.map_guest_ram(host_ptr, 0, (PAGE_SIZE * 4) as u64)
            .expect("WHvMapGpaRange should succeed");

        // Real-mode code segment: base=0, limit=0xFFFF, sel=0, attr=0x009B (present, exec/read)
        part.set_registers(
            0,
            &[
                WHV_X64_REGISTER_CS,
                WHV_X64_REGISTER_RIP,
                WHV_X64_REGISTER_RFLAGS,
                WHV_X64_REGISTER_RAX,
            ],
            &[
                WhvRegisterValue::segment(0, 0xFFFF, 0, 0x009B),
                WhvRegisterValue::u64(page_off as u64),
                WhvRegisterValue::u64(0x2),
                WhvRegisterValue::u64(0),
            ],
        )
        .expect("WHvSetVirtualProcessorRegisters should succeed");

        let _ = align_pad;
        for _ in 0..16 {
            let exit = part.run_vp(0).expect("WHvRunVirtualProcessor failed");
            match exit.exit_reason {
                WHV_RUN_VP_EXIT_REASON_X64_IO_PORT_ACCESS => {
                    let (is_write, _size, port, rax) = exit.io_port_access();
                    if is_write && (COM1_BASE..=COM1_END).contains(&port) {
                        vm.serial.write(port - COM1_BASE, (rax & 0xFF) as u8);
                    }
                    let next_rip = exit.rip() + exit.instruction_length();
                    part.set_registers(
                        0,
                        &[WHV_X64_REGISTER_RIP],
                        &[WhvRegisterValue::u64(next_rip)],
                    )
                    .unwrap();
                }
                WHV_RUN_VP_EXIT_REASON_X64_HLT => break,
                other => {
                    let (gpa, gva) = exit.memory_access_addrs();
                    panic!(
                        "unexpected WHPX exit reason: {other:#x}, rip={:#x}, gpa={gpa:#x}, gva={gva:#x}",
                        exit.rip()
                    );
                }
            }
        }
        assert_eq!(vm.serial.output_string(), "Zub!");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn whpx_executes_real_64bit_long_mode_payload() {
        let _guard = WHPX_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        use zubero_hv::whpx::{
            is_hypervisor_present, WhpxPartition, WhvRegisterValue, WHV_RUN_VP_EXIT_REASON_X64_HLT,
            WHV_RUN_VP_EXIT_REASON_X64_IO_PORT_ACCESS, WHV_X64_REGISTER_CR0, WHV_X64_REGISTER_CR3,
            WHV_X64_REGISTER_CR4, WHV_X64_REGISTER_CS, WHV_X64_REGISTER_DS, WHV_X64_REGISTER_EFER,
            WHV_X64_REGISTER_ES, WHV_X64_REGISTER_GDTR, WHV_X64_REGISTER_RAX,
            WHV_X64_REGISTER_RFLAGS, WHV_X64_REGISTER_RIP, WHV_X64_REGISTER_RSI,
            WHV_X64_REGISTER_RSP, WHV_X64_REGISTER_SS,
        };
        if !matches!(is_hypervisor_present(), Ok(true)) {
            eprintln!("skipping live 64-bit WHPX test: hypervisor not enabled on host");
            return;
        }
        let mut vm = VmInstance::new(VmConfig {
            memory_mb: 4,
            ..Default::default()
        })
        .unwrap();

        // 64-bit long-mode guest memory (1 MiB, 4 KiB-aligned)
        let guest_len = 0x10_0000usize;
        let mut backing = vec![0u8; guest_len + PAGE_SIZE];
        let start = (PAGE_SIZE - (backing.as_ptr() as usize % PAGE_SIZE)) % PAGE_SIZE;
        let guest = &mut backing[start..start + guest_len];

        // Install real GDT + identity-mapped PML4/PDPT/PD
        let gdt = x86_64::build_long_mode_gdt();
        for (i, entry) in gdt.iter().enumerate() {
            let off = x86_64::layout::GDT_ADDR as usize + i * 8;
            guest[off..off + 8].copy_from_slice(&entry.to_le_bytes());
        }
        let (pml4, pdpt, pd) =
            x86_64::build_identity_page_tables(x86_64::layout::PDPT_ADDR, x86_64::layout::PD_ADDR);
        for (base, table) in [
            (x86_64::layout::PML4_ADDR as usize, &pml4),
            (x86_64::layout::PDPT_ADDR as usize, &pdpt),
            (x86_64::layout::PD_ADDR as usize, &pd),
        ] {
            for (i, entry) in table.iter().enumerate() {
                let off = base + i * 8;
                guest[off..off + 8].copy_from_slice(&entry.to_le_bytes());
            }
        }

        // Write "HdrS" magic into boot_params at ZERO_PAGE_ADDR + 0x202
        let magic_off = x86_64::layout::ZERO_PAGE_ADDR as usize + 0x202;
        guest[magic_off..magic_off + 4].copy_from_slice(&x86_64::LINUX_HEADER_MAGIC.to_le_bytes());

        // 64-bit x86_64 machine code at 0x20000:
        //   mov edx, 0x3f8          (BA F8 03 00 00)
        //   mov eax, [rsi + 0x202]  (8B 86 02 02 00 00)  ; reads "HdrS" from boot_params!
        //   out dx, al              (EE)                 ; 'H'
        //   shr eax, 8              (C1 E8 08)
        //   out dx, al              (EE)                 ; 'd'
        //   shr eax, 8              (C1 E8 08)
        //   out dx, al              (EE)                 ; 'r'
        //   shr eax, 8              (C1 E8 08)
        //   out dx, al              (EE)                 ; 'S'
        //   hlt                     (F4)
        let entry_rip: u64 = 0x2_0000;
        let code: &[u8] = &[
            0xBA, 0xF8, 0x03, 0x00, 0x00, 0x8B, 0x86, 0x02, 0x02, 0x00, 0x00, 0xEE, 0xC1, 0xE8,
            0x08, 0xEE, 0xC1, 0xE8, 0x08, 0xEE, 0xC1, 0xE8, 0x08, 0xEE, 0xF4,
        ];
        guest[entry_rip as usize..entry_rip as usize + code.len()].copy_from_slice(code);

        let part = WhpxPartition::new(1).expect("WHpxPartition::new failed");
        part.map_guest_ram(guest.as_ptr(), 0, guest_len as u64)
            .expect("WHvMapGpaRange failed");

        let code_seg = WhvRegisterValue::segment(0, 0xFFFF_FFFF, x86_64::regs::KERNEL_CS, 0xA09B);
        let data_seg = WhvRegisterValue::segment(0, 0xFFFF_FFFF, x86_64::regs::KERNEL_DS, 0xC093);
        let gdtr = WhvRegisterValue::table((gdt.len() * 8 - 1) as u16, x86_64::layout::GDT_ADDR);

        part.set_registers(
            0,
            &[
                WHV_X64_REGISTER_CR0,
                WHV_X64_REGISTER_CR3,
                WHV_X64_REGISTER_CR4,
                WHV_X64_REGISTER_EFER,
                WHV_X64_REGISTER_GDTR,
                WHV_X64_REGISTER_CS,
                WHV_X64_REGISTER_DS,
                WHV_X64_REGISTER_ES,
                WHV_X64_REGISTER_SS,
                WHV_X64_REGISTER_RSP,
                WHV_X64_REGISTER_RSI,
                WHV_X64_REGISTER_RIP,
                WHV_X64_REGISTER_RFLAGS,
                WHV_X64_REGISTER_RAX,
            ],
            &[
                WhvRegisterValue::u64(x86_64::regs::CR0_LONG_MODE),
                WhvRegisterValue::u64(x86_64::layout::PML4_ADDR),
                WhvRegisterValue::u64(x86_64::regs::CR4_PAE),
                WhvRegisterValue::u64(x86_64::regs::EFER_LONG_MODE),
                gdtr,
                code_seg,
                data_seg,
                data_seg,
                data_seg,
                WhvRegisterValue::u64(x86_64::layout::BOOT_STACK_TOP),
                WhvRegisterValue::u64(x86_64::layout::ZERO_PAGE_ADDR),
                WhvRegisterValue::u64(entry_rip),
                WhvRegisterValue::u64(0x2),
                WhvRegisterValue::u64(0),
            ],
        )
        .expect("WHvSetVirtualProcessorRegisters failed");

        for _ in 0..16 {
            let exit = part.run_vp(0).expect("WHvRunVirtualProcessor failed");
            match exit.exit_reason {
                WHV_RUN_VP_EXIT_REASON_X64_IO_PORT_ACCESS => {
                    let (is_write, _size, port, rax) = exit.io_port_access();
                    if is_write && (COM1_BASE..=COM1_END).contains(&port) {
                        vm.serial.write(port - COM1_BASE, (rax & 0xFF) as u8);
                    }
                    let next_rip = exit.rip() + exit.instruction_length();
                    part.set_registers(
                        0,
                        &[WHV_X64_REGISTER_RIP],
                        &[WhvRegisterValue::u64(next_rip)],
                    )
                    .unwrap();
                }
                WHV_RUN_VP_EXIT_REASON_X64_HLT => break,
                other => {
                    let (gpa, gva) = exit.memory_access_addrs();
                    panic!(
                        "unexpected 64-bit WHPX exit: {other:#x}, rip={:#x}, gpa={gpa:#x}, gva={gva:#x}",
                        exit.rip()
                    );
                }
            }
        }
        assert_eq!(vm.serial.output_string(), "HdrS");
    }

    #[test]
    fn mmio_queue_notify_dispatches_virtio_console() {
        let mut vm = VmInstance::new(VmConfig {
            memory_mb: 4,
            ..Default::default()
        })
        .unwrap();
        let con_base = 0xD100_0200u64;
        vm.mmio_bus.register(
            con_base,
            0x200,
            10,
            VirtioMmioTransport::with_queues(
                device_id::CONSOLE,
                zubero_virtio::VIRTIO_F_VERSION_1,
                2,
            ),
        );
        let desc = 0x1_0000u64;
        let avail = 0x1_1000u64;
        let used = 0x1_2000u64;
        let data = 0x1_3000u64;
        vm.mem.write_bytes(data, b"MMIO-OK").unwrap();
        vm.mem.write_u64(desc, data).unwrap();
        vm.mem.write_u32(desc + 8, 7).unwrap();
        vm.mem.write_u16(desc + 12, 0).unwrap();
        vm.mem.write_u16(avail + 4, 0).unwrap();
        vm.mem.write_u16(avail + 2, 1).unwrap();

        let mut vcpu = zubero_hv::SoftwareX86Vcpu::new(
            0,
            vec![
                VcpuExit::MmioWrite {
                    addr: con_base + 0x70,
                    data: 0x0Fu32.to_le_bytes().to_vec(),
                },
                VcpuExit::MmioWrite {
                    addr: con_base + 0x30,
                    data: 1u32.to_le_bytes().to_vec(),
                },
                VcpuExit::MmioWrite {
                    addr: con_base + 0x38,
                    data: 8u32.to_le_bytes().to_vec(),
                },
                VcpuExit::MmioWrite {
                    addr: con_base + 0x80,
                    data: (desc as u32).to_le_bytes().to_vec(),
                },
                VcpuExit::MmioWrite {
                    addr: con_base + 0x90,
                    data: (avail as u32).to_le_bytes().to_vec(),
                },
                VcpuExit::MmioWrite {
                    addr: con_base + 0xA0,
                    data: (used as u32).to_le_bytes().to_vec(),
                },
                VcpuExit::MmioWrite {
                    addr: con_base + 0x44,
                    data: 1u32.to_le_bytes().to_vec(),
                },
                VcpuExit::MmioWrite {
                    addr: con_base + 0x50,
                    data: 1u32.to_le_bytes().to_vec(),
                },
                VcpuExit::Hlt,
            ],
        );
        vm.run_x86_vcpu(&mut vcpu, 16).unwrap();
        assert_eq!(vm.console.tx, b"MMIO-OK");
        assert_eq!(vm.mmio_bus.read(con_base + 0x60), Some(1));
    }

    #[test]
    fn virtio_input_drains_injected_events_to_guest_ram() {
        let mut vm = VmInstance::new(VmConfig {
            memory_mb: 4,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            vm.handle_control(ControlRequest::InjectInput {
                events: vec![(1, 30, 1)], // EV_KEY, KEY_A, down
            }),
            ControlResponse::Ack
        );

        let in_base = 0xD100_0600u64;
        vm.mmio_bus.register(
            in_base,
            0x200,
            12,
            VirtioMmioTransport::new(device_id::INPUT, zubero_virtio::VIRTIO_F_VERSION_1),
        );
        let desc = 0x1_0000u64;
        let avail = 0x1_1000u64;
        let used = 0x1_2000u64;
        let evt_buf = 0x1_3000u64;

        // Write-only 8-byte descriptor for incoming input_event.
        vm.mem.write_u64(desc, evt_buf).unwrap();
        vm.mem.write_u32(desc + 8, 8).unwrap();
        vm.mem.write_u16(desc + 12, 2).unwrap(); // VRING_DESC_F_WRITE
        vm.mem.write_u16(avail + 4, 0).unwrap();
        vm.mem.write_u16(avail + 2, 1).unwrap();

        let mut vcpu = zubero_hv::SoftwareX86Vcpu::new(
            0,
            vec![
                VcpuExit::MmioWrite {
                    addr: in_base + 0x70,
                    data: 0x0Fu32.to_le_bytes().to_vec(),
                },
                VcpuExit::MmioWrite {
                    addr: in_base + 0x38,
                    data: 8u32.to_le_bytes().to_vec(),
                },
                VcpuExit::MmioWrite {
                    addr: in_base + 0x80,
                    data: (desc as u32).to_le_bytes().to_vec(),
                },
                VcpuExit::MmioWrite {
                    addr: in_base + 0x90,
                    data: (avail as u32).to_le_bytes().to_vec(),
                },
                VcpuExit::MmioWrite {
                    addr: in_base + 0xA0,
                    data: (used as u32).to_le_bytes().to_vec(),
                },
                VcpuExit::MmioWrite {
                    addr: in_base + 0x44,
                    data: 1u32.to_le_bytes().to_vec(),
                },
                VcpuExit::MmioWrite {
                    addr: in_base + 0x50,
                    data: 0u32.to_le_bytes().to_vec(),
                },
                VcpuExit::Hlt,
            ],
        );
        vm.run_x86_vcpu(&mut vcpu, 16).unwrap();
        assert!(vm.input_events.is_empty());
        assert_eq!(vm.mem.read_u16(evt_buf).unwrap(), 1);
        assert_eq!(vm.mem.read_u16(evt_buf + 2).unwrap(), 30);
        assert_eq!(vm.mem.read_u32(evt_buf + 4).unwrap(), 1);
        assert_eq!(vm.mmio_bus.read(in_base + 0x60), Some(1));
    }

    #[test]
    fn control_ipc_roundtrip_over_loopback() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut client = TcpStream::connect(addr).unwrap();
            write_frame(&mut client, &ControlRequest::GetStatus.encode()).unwrap();
            let raw = read_frame(&mut client).unwrap();
            ControlResponse::decode(&raw).unwrap()
        });
        let mut vm = VmInstance::new(VmConfig {
            memory_mb: 4,
            ..Default::default()
        })
        .unwrap();
        vm.serve_one_control(&listener).unwrap();
        match handle.join().unwrap() {
            ControlResponse::Status {
                running, paused, ..
            } => {
                assert!(running);
                assert!(!paused);
            }
            other => panic!("unexpected response: {other:?}"),
        }
    }
}
