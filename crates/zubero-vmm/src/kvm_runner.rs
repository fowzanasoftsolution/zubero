//! Linux KVM 64-bit long-mode execution helper for `zubero-vmm` and `zubero-cli`.

#![cfg(target_os = "linux")]

use crate::goldfish::{GOLDFISH_AS_AREA_BASE, GOLDFISH_AS_AREA_SIZE};
use crate::ioapic::{IOAPIC_BASE, IOAPIC_END};
use crate::pit::PIT_FREQ_HZ;
use crate::serial::{COM1_BASE, COM1_END};
use crate::{VmInstance, VmmError};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use zubero_arch::x86_64;
use zubero_hv::kvm::{
    current_thread_id, install_kick_signal_handler, kick_thread, KvmExit, KvmFpu, KvmRegs,
    KvmSegment, KvmSystem, KvmUserspaceMemoryRegion, KvmVcpu, KvmVm,
};
use zubero_mem::PAGE_SIZE;

/// 4-entry GDT layout: null, code64 (`0x08`), data (`0x10`), TSS (`0x18`).
const GDT_LIMIT: u16 = 32 - 1;
const TSS_GDT_ENTRY: u64 = 0x008F_8B00_0000_FFFF;
const IDT_ADDR: u64 = 0x0000_0520;
const IDT_LIMIT: u16 = 8 - 1;

/// Intel VMX TSS/identity-map addresses in the 32-bit PCI MMIO hole (Firecracker defaults).
const TSS_ADDR: u64 = 0xFFFB_D000;
const IDENTITY_MAP_ADDR: u64 = 0xFFFF_F000;

fn hv_err(e: zubero_hv::HvError) -> VmmError {
    VmmError::Io(e.to_string())
}

fn init_long_mode_regs(vcpu: &mut KvmVcpu, boot_ip: u64) -> Result<(), VmmError> {
    // Derive segment descriptors from the GDT entries written by the loader/smoke setup.
    let code_seg = KvmSegment {
        base: 0,
        limit: 0x000F_FFFF,
        selector: x86_64::regs::KERNEL_CS,
        type_: 0xB,
        present: 1,
        dpl: 0,
        db: 0,
        s: 1,
        l: 1,
        g: 1,
        avl: 0,
        unusable: 0,
        padding: 0,
    };
    let data_seg = KvmSegment {
        base: 0,
        limit: 0x000F_FFFF,
        selector: x86_64::regs::KERNEL_DS,
        type_: 0x3,
        present: 1,
        dpl: 0,
        db: 1,
        s: 1,
        l: 0,
        g: 1,
        avl: 0,
        unusable: 0,
        padding: 0,
    };
    let tss_seg = KvmSegment {
        base: 0,
        limit: 0x000F_FFFF,
        selector: 0x18,
        type_: 0xB,
        present: 1,
        dpl: 0,
        db: 0,
        s: 0,
        l: 0,
        g: 1,
        avl: 0,
        unusable: 0,
        padding: 0,
    };

    let mut sregs = vcpu.get_kvm_sregs().map_err(hv_err)?;
    sregs.cs = code_seg;
    sregs.ds = data_seg;
    sregs.es = data_seg;
    sregs.fs = data_seg;
    sregs.gs = data_seg;
    sregs.ss = data_seg;
    sregs.tr = tss_seg;
    sregs.gdt.base = x86_64::layout::GDT_ADDR;
    sregs.gdt.limit = GDT_LIMIT;
    sregs.idt.base = IDT_ADDR;
    sregs.idt.limit = IDT_LIMIT;
    sregs.cr0 |= x86_64::regs::CR0_LONG_MODE;
    sregs.cr4 |= x86_64::regs::CR4_PAE;
    sregs.efer |= x86_64::regs::EFER_LONG_MODE;
    sregs.cr3 = x86_64::layout::PML4_ADDR;
    vcpu.set_kvm_sregs(&sregs).map_err(hv_err)?;

    let fpu = KvmFpu {
        fcw: 0x037F,
        mxcsr: 0x1F80,
        ..Default::default()
    };
    vcpu.set_fpu(&fpu).map_err(hv_err)?;

    let regs = KvmRegs {
        rflags: 0x2,
        rip: boot_ip,
        rsp: x86_64::layout::BOOT_STACK_TOP,
        rbp: x86_64::layout::BOOT_STACK_TOP,
        rsi: x86_64::layout::ZERO_PAGE_ADDR,
        ..Default::default()
    };
    vcpu.set_kvm_regs(&regs).map_err(hv_err)?;
    Ok(())
}

/// Shared state used by the background timer thread to pulse PIT IRQ0 (GSI2).
#[derive(Debug, Default)]
struct TimerIrqShared {
    period_ns: AtomicU64,
    enabled: AtomicBool,
}

/// Recompute the periodic timer injection state from the emulated PIT.
fn sync_timer_irq(vm: &VmInstance, shared: &TimerIrqShared) {
    let period_ns = vm
        .pit
        .channel0_period_ticks()
        .map(|ticks| ((ticks as u64) * 1_000_000_000u64) / PIT_FREQ_HZ);
    match period_ns {
        Some(p) if p > 0 => {
            shared.period_ns.store(p, Ordering::Release);
            shared.enabled.store(true, Ordering::Release);
        }
        _ => {
            shared.enabled.store(false, Ordering::Release);
        }
    }
}

/// Assert then deassert a GSI on the in-kernel IOAPIC; edge pins latch LAPIC IRR on
/// the rising edge, and level pins are acknowledged by the guest's EOI.
fn inject_irq(kvm_vm: &KvmVm, irq: u32) {
    if let Err(e) = kvm_vm.set_irq_line(irq, 1) {
        eprintln!("[kvm] failed to inject IRQ {irq}: {e}");
    }
    let _ = kvm_vm.set_irq_line(irq, 0);
}

unsafe fn map_region(
    kvm_vm: &KvmVm,
    slot: u32,
    gpa: u64,
    host: *const u8,
    len: usize,
) -> Result<(), VmmError> {
    if len == 0 {
        return Ok(());
    }
    let region = KvmUserspaceMemoryRegion {
        slot,
        flags: 0,
        guest_phys_addr: gpa,
        memory_size: len as u64,
        userspace_addr: host as u64,
    };
    unsafe { kvm_vm.set_user_memory_region(&region) }.map_err(hv_err)
}

fn handle_io_out(
    vm: &mut VmInstance,
    timer: &TimerIrqShared,
    port: u16,
    size: u8,
    value: u64,
    stream_stdout: bool,
) {
    let unit = size.max(1) as usize;
    if (COM1_BASE..=COM1_END).contains(&port) {
        let byte = (value & 0xFF) as u8;
        vm.serial.write(port - COM1_BASE, byte);
        if stream_stdout && port == COM1_BASE {
            use std::io::Write;
            let _ = std::io::stdout().write_all(&[byte]);
            let _ = std::io::stdout().flush();
        }
    } else if port == 0xCF8 {
        vm.pci.set_address(value as u32);
    } else if (0xCFC..=0xCFF).contains(&port) {
        vm.pci_config_write(port - 0xCFC, unit, value);
    } else if matches!(port, 0x40..=0x43 | 0x61) {
        vm.pit.write(port, (value & 0xFF) as u8);
        sync_timer_irq(vm, timer);
    }
}

fn read_io_port(vm: &mut VmInstance, port: u16, size: usize, pm_start: Instant) -> u64 {
    let raw = if (COM1_BASE..=COM1_END).contains(&port) {
        vm.serial.read(port - COM1_BASE) as u64
    } else if port == 0xCF8 {
        vm.pci.address as u64
    } else if (0xCFC..=0xCFF).contains(&port) {
        vm.pci_config_read(port - 0xCFC, size)
    } else if matches!(port, 0x40..=0x43 | 0x61) {
        vm.pit.read(port) as u64
    } else if port == x86_64::layout::PM_TMR_PORT {
        let nanos = pm_start.elapsed().as_nanos();
        (((nanos * 3_579_545) / 1_000_000_000) & 0x00FF_FFFF) as u64
    } else {
        0
    };
    if size >= 8 {
        raw
    } else {
        raw & ((1u64 << (size * 8)) - 1)
    }
}

fn handle_mmio_write(
    kvm_vm: &KvmVm,
    vm: &mut VmInstance,
    timer: &TimerIrqShared,
    addr: u64,
    len: u32,
    data: &[u8],
) -> Result<(), VmmError> {
    let size = len as usize;
    if !(1..=8).contains(&size) || data.len() < size {
        return Err(VmmError::Io(format!(
            "KVM invalid MMIO write at addr={addr:#x}: len={len} data_len={}",
            data.len()
        )));
    }
    let mut value = 0u64;
    for (i, &byte) in data.iter().take(size).enumerate() {
        value |= (byte as u64) << (8 * i);
    }
    let is_ioapic = (IOAPIC_BASE..IOAPIC_END).contains(&addr);
    let is_goldfish_as = vm.goldfish_as_contains(addr);
    let is_goldfish_pipe = vm.goldfish_pipe_contains(addr);
    if is_ioapic {
        vm.ioapic.write(addr, value as u32);
        sync_timer_irq(vm, timer);
    } else if is_goldfish_as {
        vm.goldfish_as_write(addr, size, value);
    } else if is_goldfish_pipe {
        vm.goldfish_pipe_write(addr, size, value);
    } else if vm.mmio_bus.write_sized(addr, size, value) {
        let (_done, irq_opt) = vm.dispatch_mmio_notify(addr)?;
        if let Some(irq) = irq_opt {
            inject_irq(kvm_vm, irq);
        }
    } else {
        return Err(VmmError::Io(format!(
            "KVM unhandled MMIO write at addr={addr:#x} size={size} value={value:#x}"
        )));
    }
    Ok(())
}

fn handle_mmio_read(vm: &mut VmInstance, addr: u64, len: u32) -> Result<Vec<u8>, VmmError> {
    let size = len as usize;
    if !(1..=8).contains(&size) {
        return Err(VmmError::Io(format!(
            "KVM invalid MMIO read at addr={addr:#x}: len={len}"
        )));
    }
    let is_ioapic = (IOAPIC_BASE..IOAPIC_END).contains(&addr);
    let is_goldfish_as = vm.goldfish_as_contains(addr);
    let is_goldfish_pipe = vm.goldfish_pipe_contains(addr);
    let mut value = if is_ioapic {
        vm.ioapic.read(addr) as u64
    } else if is_goldfish_as {
        vm.goldfish_as_read(addr, size)
    } else if is_goldfish_pipe {
        vm.goldfish_pipe_read(addr, size)
    } else if let Some(v) = vm.mmio_bus.read_sized(addr, size) {
        v
    } else {
        return Err(VmmError::Io(format!(
            "KVM unhandled MMIO read at addr={addr:#x} len={len}"
        )));
    };
    if size < 8 {
        value &= (1u64 << (size * 8)) - 1;
    }
    let mut out = vec![0u8; size];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = ((value >> (8 * i)) & 0xFF) as u8;
    }
    Ok(out)
}

pub type FrameCallback<'a> = &'a mut dyn FnMut(u32, u32, &[u8]);

struct ExitLoopOptions<'a> {
    max_exits: usize,
    stream_stdout: bool,
    break_on_hlt: bool,
    run_for: Duration,
    on_frame: Option<FrameCallback<'a>>,
}

fn run_exit_loop(
    kvm_vm: &KvmVm,
    vcpu: &mut KvmVcpu,
    vm: &mut VmInstance,
    timer: &TimerIrqShared,
    options: ExitLoopOptions<'_>,
) -> Result<(usize, String), VmmError> {
    let ExitLoopOptions {
        max_exits,
        stream_stdout,
        break_on_hlt,
        run_for,
        mut on_frame,
    } = options;
    let mut exits = 0usize;
    let pm_start = Instant::now();
    let deadline = pm_start + run_for;
    let mut last_vsock_pump = Instant::now() - Duration::from_secs(1);
    let mut last_frame_seq = 0u64;

    for _ in 0..max_exits {
        if Instant::now() >= deadline {
            break;
        }
        if last_vsock_pump.elapsed() >= Duration::from_millis(1) || !vm.vsock.tx_packets.is_empty()
        {
            last_vsock_pump = Instant::now();
            if let Ok(Some(irq)) = vm.pump_vsock_host() {
                inject_irq(kvm_vm, irq);
            }
            if !vm.asg_contexts.is_empty() {
                vm.pump_asg();
            }
            let seq = vm.frame_sequence();
            if seq != last_frame_seq {
                if let Some((width, height, pixels)) = vm.latest_framebuffer() {
                    last_frame_seq = seq;
                    if let Some(cb) = on_frame.as_deref_mut() {
                        cb(width, height, &pixels);
                    }
                }
            }
        }

        let exit = vcpu.run().map_err(hv_err)?;
        exits += 1;
        match exit {
            KvmExit::IoOut {
                port,
                size,
                count,
                data,
            } => {
                let unit = size.max(1) as usize;
                let count = count.max(1) as usize;
                for i in 0..count {
                    let off = i.saturating_mul(unit);
                    let mut value = 0u64;
                    for j in 0..unit.min(8) {
                        if let Some(&byte) = data.get(off + j) {
                            value |= (byte as u64) << (8 * j);
                        }
                    }
                    handle_io_out(vm, timer, port, size, value, stream_stdout);
                }
            }
            KvmExit::IoIn {
                port,
                size,
                count,
                data_offset,
            } => {
                let unit = size as usize;
                if !(1..=8).contains(&unit) {
                    return Err(VmmError::Io(format!(
                        "KVM unsupported PIO IN at port {port:#x}: size={size}"
                    )));
                }
                let count = count.max(1) as usize;
                let total = unit.checked_mul(count).ok_or_else(|| {
                    VmmError::Io(format!("KVM PIO IN size overflow at port {port:#x}"))
                })?;
                if total > PAGE_SIZE {
                    return Err(VmmError::Io(format!(
                        "KVM PIO IN buffer {total} exceeds PIO page at port {port:#x}"
                    )));
                }
                let mut buf = vec![0u8; total];
                for i in 0..count {
                    let value = read_io_port(vm, port, unit, pm_start);
                    let start = i * unit;
                    for j in 0..unit {
                        buf[start + j] = ((value >> (8 * j)) & 0xFF) as u8;
                    }
                }
                vcpu.write_io_data(data_offset, &buf).map_err(hv_err)?;
            }
            KvmExit::MmioWrite { addr, len, data } => {
                handle_mmio_write(kvm_vm, vm, timer, addr, len, &data)?;
            }
            KvmExit::MmioRead { addr, len } => {
                let data = handle_mmio_read(vm, addr, len)?;
                vcpu.complete_mmio_read(&data).map_err(hv_err)?;
            }
            KvmExit::Hlt => {
                if break_on_hlt {
                    break;
                }
                // With an in-kernel LAPIC, HLT blocks inside KVM_RUN and a kicker
                // signal wakes it; keep a fallback sleep for non-irqchip runs.
                std::thread::sleep(Duration::from_millis(1));
            }
            KvmExit::Interrupted | KvmExit::Intr => {
                if Instant::now() >= deadline {
                    if stream_stdout {
                        let rip = vcpu.get_kvm_regs().map(|r| r.rip).unwrap_or(0);
                        eprintln!("\n[KVM stopped at rip={rip:#x} after {exits} exits]");
                    }
                    break;
                }
            }
            other => {
                let rip = vcpu.get_kvm_regs().map(|r| r.rip).unwrap_or(0);
                let detail = match other {
                    KvmExit::Shutdown => "shutdown".to_string(),
                    KvmExit::IrqWindowOpen => "irq window open".to_string(),
                    KvmExit::Debug => "debug".to_string(),
                    KvmExit::Hypercall => "hypercall".to_string(),
                    KvmExit::FailEntry { reason } => format!("fail entry reason={reason:#x}"),
                    KvmExit::InternalError { suberror, data } => {
                        format!("internal error suberror={suberror:#x} data={data:?}")
                    }
                    KvmExit::Exception {
                        exception,
                        error_code,
                    } => format!("exception {exception:#x} error_code={error_code:#x}"),
                    KvmExit::Unknown {
                        reason,
                        hardware_reason,
                    } => format!("reason={reason:#x} hw={hardware_reason:#x}"),
                    _ => unreachable!("handled exit variants not matched here"),
                };
                return Err(VmmError::Io(format!(
                    "KVM exit ({detail}) after {exits} exits at rip={rip:#x}"
                )));
            }
        }
    }
    Ok((exits, vm.serial.output_string()))
}

/// Execute a 64-bit IA-32e long-mode guest payload at `entry_rip` on Linux KVM,
/// capturing COM1 (`0x3F8..=0x3FF`) serial output into `vm.serial`.
///
/// No in-kernel IRQ chip is created so the payload's final `HLT` yields
/// `KVM_EXIT_HLT` and terminates the smoke test deterministically.
pub fn run_long_mode_payload(
    vm: &mut VmInstance,
    entry_rip: u64,
    code: &[u8],
    guest_len: usize,
    max_exits: usize,
) -> Result<String, VmmError> {
    if guest_len == 0 || !guest_len.is_multiple_of(PAGE_SIZE) {
        return Err(VmmError::InvalidConfig(format!(
            "guest_len {guest_len:#x} must be a nonzero multiple of {PAGE_SIZE:#x}"
        )));
    }
    if entry_rip as usize + code.len() > guest_len {
        return Err(VmmError::InvalidConfig(format!(
            "payload at {entry_rip:#x} ({} bytes) does not fit in {guest_len:#x} bytes",
            code.len()
        )));
    }
    let mut backing = vec![0u8; guest_len + PAGE_SIZE];
    let start = (PAGE_SIZE - (backing.as_ptr() as usize % PAGE_SIZE)) % PAGE_SIZE;
    let guest = &mut backing[start..start + guest_len];

    let gdt = x86_64::build_long_mode_gdt();
    for (i, entry) in gdt.iter().enumerate() {
        let off = x86_64::layout::GDT_ADDR as usize + i * 8;
        guest[off..off + 8].copy_from_slice(&entry.to_le_bytes());
    }
    let tss_off = x86_64::layout::GDT_ADDR as usize + 24;
    guest[tss_off..tss_off + 8].copy_from_slice(&TSS_GDT_ENTRY.to_le_bytes());
    guest[IDT_ADDR as usize..IDT_ADDR as usize + 8].copy_from_slice(&0u64.to_le_bytes());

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

    let magic_off = x86_64::layout::ZERO_PAGE_ADDR as usize + 0x202;
    guest[magic_off..magic_off + 4].copy_from_slice(&x86_64::LINUX_HEADER_MAGIC.to_le_bytes());
    guest[entry_rip as usize..entry_rip as usize + code.len()].copy_from_slice(code);

    let sys = KvmSystem::open().map_err(hv_err)?;
    let kvm_vm = sys.create_vm().map_err(hv_err)?;
    kvm_vm.set_tss_addr(TSS_ADDR).map_err(hv_err)?;
    kvm_vm
        .set_identity_map_addr(IDENTITY_MAP_ADDR)
        .map_err(hv_err)?;
    let cpuid = sys.get_supported_cpuid().map_err(hv_err)?;
    unsafe {
        map_region(&kvm_vm, 0, 0, guest.as_ptr(), guest_len)?;
    }
    let mut vcpu = kvm_vm.create_vcpu(0).map_err(hv_err)?;
    vcpu.set_cpuid2(&cpuid).map_err(hv_err)?;
    init_long_mode_regs(&mut vcpu, entry_rip)?;

    let timer = TimerIrqShared::default();
    let (_, output) = run_exit_loop(
        &kvm_vm,
        &mut vcpu,
        vm,
        &timer,
        ExitLoopOptions {
            max_exits,
            stream_stdout: false,
            break_on_hlt: true,
            run_for: Duration::from_secs(15),
            on_frame: None,
        },
    )?;
    Ok(output)
}

/// Boot a loaded Linux/Android x86_64 kernel directly from `vm.mem` on Linux KVM
/// (zero-copy mapping shared with VirtIO DMA), entering `startup_64` at `kernel_addr + 0x200`.
pub fn boot_loaded_kernel(
    vm: &mut VmInstance,
    kernel_addr: u64,
    ram_bytes: usize,
    max_exits: usize,
    run_seconds: u64,
) -> Result<(usize, String), VmmError> {
    boot_loaded_kernel_with_frames(vm, kernel_addr, ram_bytes, max_exits, run_seconds, None)
}

/// Like [`boot_loaded_kernel`], additionally invoking `on_frame(width, height, rgba)`
/// whenever the guest posts a new framebuffer through ASG `rcFBPost`.
pub fn boot_loaded_kernel_with_frames(
    vm: &mut VmInstance,
    kernel_addr: u64,
    ram_bytes: usize,
    max_exits: usize,
    run_seconds: u64,
    on_frame: Option<FrameCallback<'_>>,
) -> Result<(usize, String), VmmError> {
    let sys = KvmSystem::open().map_err(hv_err)?;
    let host_ptr = {
        let region = vm.mem.find_region(0, ram_bytes)?;
        unsafe { region.host_ptr()? }
    };
    let area_ptr = {
        let area_region = vm
            .mem
            .find_region(GOLDFISH_AS_AREA_BASE, GOLDFISH_AS_AREA_SIZE as usize)?;
        unsafe { area_region.host_ptr()? }
    };

    let kvm_vm = Arc::new(sys.create_vm().map_err(hv_err)?);
    kvm_vm.set_tss_addr(TSS_ADDR).map_err(hv_err)?;
    kvm_vm
        .set_identity_map_addr(IDENTITY_MAP_ADDR)
        .map_err(hv_err)?;

    let low_len = ram_bytes.min(x86_64::layout::PCI_MMIO_START as usize);
    unsafe {
        map_region(&kvm_vm, 0, 0, host_ptr, low_len)?;
    }
    let mut slot = 1u32;
    if ram_bytes > low_len {
        let high_len = ram_bytes - low_len;
        unsafe {
            map_region(
                &kvm_vm,
                slot,
                x86_64::layout::HIGH_RAM_START,
                host_ptr.add(low_len),
                high_len,
            )?;
        }
        slot += 1;
    }
    unsafe {
        map_region(
            &kvm_vm,
            slot,
            GOLDFISH_AS_AREA_BASE,
            area_ptr,
            GOLDFISH_AS_AREA_SIZE as usize,
        )?;
    }
    kvm_vm.create_irqchip().map_err(hv_err)?;

    // Loader writes a 3-entry GDT; extend it with the TSS descriptor and an empty IDT.
    vm.mem
        .write_u64(x86_64::layout::GDT_ADDR + 24, TSS_GDT_ENTRY)?;
    vm.mem.write_u64(IDT_ADDR, 0)?;

    let cpuid = sys.get_supported_cpuid().map_err(hv_err)?;
    let mut vcpu = kvm_vm.create_vcpu(0).map_err(hv_err)?;
    vcpu.set_cpuid2(&cpuid).map_err(hv_err)?;
    init_long_mode_regs(&mut vcpu, kernel_addr + 0x200)?;

    install_kick_signal_handler().map_err(hv_err)?;

    let stop = Arc::new(AtomicBool::new(false));
    let vcpu_tid = Arc::new(AtomicU64::new(0));
    let timer = Arc::new(TimerIrqShared::default());

    // Background timer thread: pulses PIT IRQ0 via GSI2 on the in-kernel IOAPIC.
    let stop_timer = Arc::clone(&stop);
    let timer_bg = Arc::clone(&timer);
    let kvm_vm_timer = Arc::clone(&kvm_vm);
    let timer_thread = std::thread::spawn(move || {
        let mut last_period = 0u64;
        let mut next = Instant::now();
        while !stop_timer.load(Ordering::Acquire) {
            let period = timer_bg.period_ns.load(Ordering::Acquire);
            let enabled = timer_bg.enabled.load(Ordering::Acquire) && period > 0;
            if !enabled {
                last_period = 0;
                std::thread::sleep(Duration::from_micros(250));
                continue;
            }
            if period != last_period {
                last_period = period;
                next = Instant::now() + Duration::from_nanos(period);
            }
            let now = Instant::now();
            if now >= next {
                let _ = kvm_vm_timer.set_irq_line(2, 1);
                let _ = kvm_vm_timer.set_irq_line(2, 0);
                next += Duration::from_nanos(period);
                if next <= now {
                    next = now + Duration::from_nanos(period);
                }
            } else {
                let wait = (next - now).min(Duration::from_micros(250));
                std::thread::sleep(wait);
            }
        }
    });

    // Periodic vCPU kick: the guest can spin in shared-memory polling or halt
    // with the in-kernel LAPIC, so deliver a signal to make KVM_RUN return and
    // let the host pump vsock/ASG work and check the deadline.
    let stop_kick = Arc::clone(&stop);
    let tid_kick = Arc::clone(&vcpu_tid);
    let kicker = std::thread::spawn(move || {
        while !stop_kick.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(5));
            if stop_kick.load(Ordering::Acquire) {
                break;
            }
            let tid = tid_kick.load(Ordering::Acquire);
            if tid != 0 {
                let _ = kick_thread(tid);
            }
        }
    });

    // Safety watchdog to interrupt a blocked run after the boot deadline elapses.
    let stop_wd = Arc::clone(&stop);
    let tid_wd = Arc::clone(&vcpu_tid);
    let watchdog = std::thread::spawn(move || {
        let start = Instant::now();
        let limit = Duration::from_secs(run_seconds.saturating_add(5));
        while !stop_wd.load(Ordering::Acquire) {
            if start.elapsed() >= limit {
                let tid = tid_wd.load(Ordering::Acquire);
                if tid != 0 {
                    let _ = kick_thread(tid);
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });

    vcpu_tid.store(current_thread_id(), Ordering::Release);
    let res = run_exit_loop(
        &kvm_vm,
        &mut vcpu,
        vm,
        &timer,
        ExitLoopOptions {
            max_exits,
            stream_stdout: true,
            break_on_hlt: false,
            run_for: Duration::from_secs(run_seconds),
            on_frame,
        },
    );
    vcpu_tid.store(0, Ordering::Release);
    stop.store(true, Ordering::Release);
    let _ = timer_thread.join();
    let _ = kicker.join();
    let _ = watchdog.join();
    res
}
