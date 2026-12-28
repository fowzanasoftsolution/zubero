//! Reusable Windows WHPX 64-bit long-mode execution helper for `zubero-vmm` and `zubero-cli`.

#![cfg(target_os = "windows")]

use crate::ioapic::{IOAPIC_BASE, IOAPIC_END};
use crate::pit::PIT_FREQ_HZ;
use crate::serial::{COM1_BASE, COM1_END};
use crate::{VmInstance, VmmError};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use zubero_arch::x86_64;
use zubero_hv::whpx::{
    is_hypervisor_present, WhpxPartition, WhvRegisterValue, WHV_RUN_VP_EXIT_REASON_CANCELED,
    WHV_RUN_VP_EXIT_REASON_MEMORY_ACCESS, WHV_RUN_VP_EXIT_REASON_X64_HLT,
    WHV_RUN_VP_EXIT_REASON_X64_IO_PORT_ACCESS, WHV_X64_REGISTER_CR0, WHV_X64_REGISTER_CR3,
    WHV_X64_REGISTER_CR4, WHV_X64_REGISTER_CS, WHV_X64_REGISTER_DS, WHV_X64_REGISTER_EFER,
    WHV_X64_REGISTER_ES, WHV_X64_REGISTER_GDTR, WHV_X64_REGISTER_RAX, WHV_X64_REGISTER_RFLAGS,
    WHV_X64_REGISTER_RIP, WHV_X64_REGISTER_RSI, WHV_X64_REGISTER_RSP, WHV_X64_REGISTER_SS,
};
use zubero_mem::PAGE_SIZE;

fn init_long_mode_regs(part: &WhpxPartition, entry_rip: u64) -> Result<(), VmmError> {
    let cs = WhvRegisterValue::segment(0, 0xFFFF_FFFF, x86_64::regs::KERNEL_CS, 0xA09B);
    let ds = WhvRegisterValue::segment(0, 0xFFFF_FFFF, x86_64::regs::KERNEL_DS, 0xC093);
    let gdtr = WhvRegisterValue::table(
        (x86_64::build_long_mode_gdt().len() * 8 - 1) as u16,
        x86_64::layout::GDT_ADDR,
    );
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
            cs,
            ds,
            ds,
            ds,
            WhvRegisterValue::u64(x86_64::layout::BOOT_STACK_TOP),
            WhvRegisterValue::u64(x86_64::layout::ZERO_PAGE_ADDR),
            WhvRegisterValue::u64(entry_rip),
            WhvRegisterValue::u64(0x2),
            WhvRegisterValue::u64(0),
        ],
    )
    .map_err(|e| VmmError::Io(e.to_string()))
}

/// Shared state used by the background timer thread to inject PIT IRQ0 into the guest.
#[derive(Debug)]
struct TimerIrqShared {
    period_ns: AtomicU64,
    vector: AtomicU32,
    dest: AtomicU32,
    enabled: AtomicBool,
}

impl Default for TimerIrqShared {
    fn default() -> Self {
        Self {
            period_ns: AtomicU64::new(0),
            vector: AtomicU32::new(0),
            dest: AtomicU32::new(0),
            enabled: AtomicBool::new(false),
        }
    }
}

static LAST_SYNC_STATE: AtomicU64 = AtomicU64::new(0);

/// Recompute the periodic timer injection state from the emulated PIT and I/O APIC.
fn sync_timer_irq(vm: &VmInstance, shared: &TimerIrqShared) {
    let period_ns = vm
        .pit
        .channel0_period_ticks()
        .map(|ticks| ((ticks as u64) * 1_000_000_000u64) / PIT_FREQ_HZ);
    // Legacy IRQ0 is routed to IOAPIC pin 2 via the MADT interrupt source override.
    let low = vm.ioapic.redir[4];
    let high = vm.ioapic.redir[5];
    let masked = (low & (1 << 16)) != 0;
    let delivery_mode = (low >> 8) & 0x7;
    let vector = low & 0xFF;
    let dest = (high >> 24) & 0xFF;
    let enabled = period_ns.is_some() && !masked && delivery_mode == 0 && vector >= 0x20;
    let packed = (low as u64) | ((high as u64) << 32);
    let prev = LAST_SYNC_STATE.swap(packed, Ordering::Relaxed);
    if prev != packed {
        eprintln!(
            "[timer] sync-change period={:?} low={:#x} high={:#x} masked={} dm={} vec={:#x} dest={} enabled={}",
            period_ns, low, high, masked, delivery_mode, vector, dest, enabled
        );
    }
    match period_ns {
        Some(p) if enabled => {
            shared.period_ns.store(p, Ordering::Release);
            shared.vector.store(vector, Ordering::Release);
            shared.dest.store(dest, Ordering::Release);
            shared.enabled.store(true, Ordering::Release);
        }
        _ => {
            shared.enabled.store(false, Ordering::Release);
        }
    }
}

fn read_guest_reg(
    part: &WhpxPartition,
    reg_idx: u32,
    size: usize,
    rex_present: bool,
) -> Result<u64, VmmError> {
    let (base_reg, shift) = if size == 1 && !rex_present && (4..=7).contains(&reg_idx) {
        (reg_idx - 4, 8u32)
    } else {
        (reg_idx, 0u32)
    };
    let vals = part
        .get_registers(0, &[WHV_X64_REGISTER_RAX + base_reg])
        .map_err(|e| VmmError::Io(e.to_string()))?;
    let raw = u64::from_le_bytes(vals[0].raw[0..8].try_into().unwrap());
    let mask = if size >= 8 {
        u64::MAX
    } else {
        (1u64 << (size * 8)) - 1
    };
    Ok((raw >> shift) & mask)
}

fn write_guest_reg(
    part: &WhpxPartition,
    reg_idx: u32,
    size: usize,
    rex_present: bool,
    value: u64,
) -> Result<(), VmmError> {
    let (base_reg, shift) = if size == 1 && !rex_present && (4..=7).contains(&reg_idx) {
        (reg_idx - 4, 8u32)
    } else {
        (reg_idx, 0u32)
    };
    let reg = WHV_X64_REGISTER_RAX + base_reg;
    let vals = part
        .get_registers(0, &[reg])
        .map_err(|e| VmmError::Io(e.to_string()))?;
    let raw = u64::from_le_bytes(vals[0].raw[0..8].try_into().unwrap());
    let mask = if size >= 8 {
        u64::MAX
    } else {
        (1u64 << (size * 8)) - 1
    };
    let new_raw = if shift == 8 {
        (raw & !(0xFFu64 << 8)) | ((value & 0xFF) << 8)
    } else if size >= 4 {
        value & mask
    } else {
        (raw & !mask) | (value & mask)
    };
    part.set_registers(0, &[reg], &[WhvRegisterValue::u64(new_raw)])
        .map_err(|e| VmmError::Io(e.to_string()))
}

/// Decode and emulate guest MMIO accesses targeting the I/O APIC or a VirtIO PCI BAR.
fn try_emulate_mmio(
    part: &WhpxPartition,
    vm: &mut VmInstance,
    exit: &zubero_hv::whpx::WhvRunVpExitContext,
    gpa: u64,
    timer: &TimerIrqShared,
) -> Result<bool, VmmError> {
    let is_ioapic = (IOAPIC_BASE..IOAPIC_END).contains(&gpa);
    let is_virtio = vm.mmio_bus.contains(gpa);
    let is_goldfish_as = vm.goldfish_as_contains(gpa);
    let is_goldfish_pipe = vm.goldfish_pipe_contains(gpa);
    if !is_ioapic && !is_virtio && !is_goldfish_as && !is_goldfish_pipe {
        return Ok(false);
    }
    // Some WHPX memory exits report zero instruction bytes. Fall back to
    // fetching the instruction through the guest's current page tables.
    let instr_storage;
    let bytes: &[u8] = if exit.memory_access_instr().is_empty() {
        let mut buf = [0u8; 16];
        let mut got = 0usize;
        while got < buf.len() {
            let gva = exit.rip().wrapping_add(got as u64);
            let Some(gpa) = part.translate_gva(0, gva, 1) else {
                break;
            };
            let page_rem = 0x1000 - (gva & 0xfff) as usize;
            let chunk = (buf.len() - got).min(page_rem);
            if vm.mem.read_bytes(gpa, &mut buf[got..got + chunk]).is_err() {
                break;
            }
            got += chunk;
        }
        instr_storage = buf;
        &instr_storage[..got]
    } else {
        exit.memory_access_instr()
    };
    let mut pos = 0usize;
    let mut has_66 = false;
    let mut has_67 = false;
    loop {
        match bytes.get(pos).copied() {
            Some(0x66) => {
                has_66 = true;
                pos += 1;
            }
            Some(0x67) => {
                has_67 = true;
                pos += 1;
            }
            Some(0xF0) | Some(0xF2) | Some(0xF3) | Some(0x2E) | Some(0x36) | Some(0x3E)
            | Some(0x26) | Some(0x64) | Some(0x65) => {
                pos += 1;
            }
            _ => break,
        }
    }
    let mut rex = 0u8;
    let rex_present = if let Some(&b) = bytes.get(pos) {
        if (0x40..=0x4F).contains(&b) {
            rex = b;
            pos += 1;
            true
        } else {
            false
        }
    } else {
        false
    };
    let Some(&op) = bytes.get(pos) else {
        return Ok(false);
    };
    pos += 1;
    // (is_write, mem_size, dest_size, sign_extend, immediate_len)
    let (is_write, mem_size, dest_size, sign_extend, imm_len) = match op {
        0x88 => (true, 1usize, 1usize, false, 0usize),
        0x89 => {
            let sz = if rex & 0x08 != 0 {
                8
            } else if has_66 {
                2
            } else {
                4
            };
            (true, sz, sz, false, 0)
        }
        0x8A => (false, 1usize, 1usize, false, 0),
        0x8B => {
            let sz = if rex & 0x08 != 0 {
                8
            } else if has_66 {
                2
            } else {
                4
            };
            (false, sz, sz, false, 0)
        }
        0xC6 => (true, 1usize, 1usize, false, 1usize),
        0xC7 => {
            let sz = if rex & 0x08 != 0 {
                8
            } else if has_66 {
                2
            } else {
                4
            };
            let imm = if sz == 8 || sz == 4 { 4 } else { 2 };
            (true, sz, sz, false, imm)
        }
        0x0F => {
            let Some(&op2) = bytes.get(pos) else {
                return Ok(false);
            };
            pos += 1;
            let dest_sz = if rex & 0x08 != 0 { 8 } else { 4 };
            match op2 {
                0xB6 => (false, 1usize, dest_sz, false, 0),
                0xB7 => (false, 2usize, dest_sz, false, 0),
                0xBE => (false, 1usize, dest_sz, true, 0),
                0xBF => (false, 2usize, dest_sz, true, 0),
                _ => return Ok(false),
            }
        }
        _ => return Ok(false),
    };
    let Some(&modrm) = bytes.get(pos) else {
        return Ok(false);
    };
    if modrm >> 6 == 3 {
        return Ok(false);
    }
    let reg_idx = (((modrm >> 3) & 0x07) | (((rex >> 2) & 1) << 3)) as u32;
    let mod_bits = modrm >> 6;
    let rm_low = modrm & 0x07;
    pos += 1;
    let mut disp_len = 0usize;
    if mod_bits == 0 && rm_low == 5 {
        disp_len = 4;
    } else if rm_low == 4 {
        // SIB byte follows; its base field selects the displacement.
        let Some(&sib) = bytes.get(pos) else {
            return Ok(false);
        };
        pos += 1;
        let base_low = sib & 0x07;
        if mod_bits == 0 && base_low == 5 {
            disp_len = 4;
        }
    }
    match mod_bits {
        1 => disp_len = 1,
        2 => disp_len = 4,
        _ => {}
    }
    let _ = has_67;
    // Compute instruction length from decoded bytes. WHPX's
    // InstructionLength field is reported as zero for some memory exits.
    let next_rip = exit.rip() + (pos + disp_len + imm_len) as u64;
    let is_signed = sign_extend;
    if is_write {
        let value = if op == 0xC6 || op == 0xC7 {
            let start = pos + disp_len;
            let mut v = 0u64;
            for i in 0..imm_len {
                let Some(&b) = bytes.get(start + i) else {
                    return Ok(false);
                };
                v |= (b as u64) << (8 * i);
            }
            if mem_size == 8 {
                // imm32 is sign-extended to 64 bits.
                v = (v as u32 as i32 as i64) as u64;
            }
            v
        } else {
            read_guest_reg(part, reg_idx, mem_size, rex_present)?
        };
        if std::env::var_os("ZUBERO_PCI_DEBUG").is_some() {
            eprintln!(
                "[mmio] WR gpa={gpa:#x} sz={mem_size} val={value:#x} rip={:#x} next={next_rip:#x}",
                exit.rip()
            );
        }
        if is_ioapic {
            if std::env::var_os("ZUBERO_PCI_DEBUG").is_some() {
                eprintln!("[ioapic] wr off={:#x} val={value:#x}", gpa - IOAPIC_BASE);
            }
            vm.ioapic.write(gpa, value as u32);
            sync_timer_irq(vm, timer);
        } else if is_goldfish_as {
            vm.goldfish_as_write(gpa, mem_size, value);
        } else if is_goldfish_pipe {
            vm.goldfish_pipe_write(gpa, mem_size, value);
        } else if vm.mmio_bus.write_sized(gpa, mem_size, value) {
            let (done, irq_opt) = vm.dispatch_mmio_notify(gpa)?;
            if std::env::var_os("ZUBERO_PCI_DEBUG").is_some() {
                eprintln!("[notify] gpa={gpa:#x} done={done} irq={irq_opt:?} sel={:#x} redir14={:08x}/{:08x}", vm.ioapic.reg_sel, vm.ioapic.redir[28], vm.ioapic.redir[29]);
            }
            if let Some(irq) = irq_opt {
                inject_irq(part, vm, irq);
            }
        }
        part.set_registers(
            0,
            &[WHV_X64_REGISTER_RIP],
            &[WhvRegisterValue::u64(next_rip)],
        )
        .map_err(|e| VmmError::Io(e.to_string()))?;
        Ok(true)
    } else {
        let mut val = if is_ioapic {
            vm.ioapic.read(gpa) as u64
        } else if is_goldfish_as {
            vm.goldfish_as_read(gpa, mem_size)
        } else if is_goldfish_pipe {
            vm.goldfish_pipe_read(gpa, mem_size)
        } else {
            vm.mmio_bus.read_sized(gpa, mem_size).unwrap_or(0)
        };
        if mem_size < 8 {
            val &= (1u64 << (mem_size * 8)) - 1;
        }
        if is_signed {
            val = match mem_size {
                1 => (val as u8 as i8 as i64) as u64,
                2 => (val as u16 as i16 as i64) as u64,
                _ => val,
            };
            if dest_size == 4 {
                val &= 0xFFFF_FFFF;
            }
        }
        if std::env::var_os("ZUBERO_PCI_DEBUG").is_some() {
            eprintln!(
                "[mmio] RD gpa={gpa:#x} sz={mem_size} val={val:#x} rip={:#x} next={next_rip:#x}",
                exit.rip()
            );
        }
        write_guest_reg(part, reg_idx, dest_size, rex_present, val)?;
        part.set_registers(
            0,
            &[WHV_X64_REGISTER_RIP],
            &[WhvRegisterValue::u64(next_rip)],
        )
        .map_err(|e| VmmError::Io(e.to_string()))?;
        Ok(true)
    }
}

fn inject_irq(part: &WhpxPartition, vm: &VmInstance, irq: u32) {
    let redir_idx = (irq as usize) * 2;
    if redir_idx + 1 >= vm.ioapic.redir.len() {
        return;
    }
    let entry = vm.ioapic.redir[redir_idx];
    let masked = (entry & (1 << 16)) != 0;
    let vector = entry & 0xFF;
    let dest = (vm.ioapic.redir[redir_idx + 1] >> 24) & 0xFF;
    if !masked && vector >= 0x20 {
        // Single-vCPU guest: deliver to the BSP regardless of the
        // logical/physical destination fields Linux programs.
        let _ = dest;
        let res = part.request_interrupt(0, vector);
        if std::env::var_os("ZUBERO_PCI_DEBUG").is_some() {
            eprintln!("[irq] inj irq={irq} dest={dest} vec={vector:#x} res={res:?}");
        }
    } else if std::env::var_os("ZUBERO_PCI_DEBUG").is_some() {
        eprintln!(
            "[irq] skip irq={irq} entry={entry:#x} masked={masked} vec={vector:#x} dest={dest}"
        );
    }
}

fn run_exit_loop(
    part: &WhpxPartition,
    vm: &mut VmInstance,
    max_exits: usize,
    stream_stdout: bool,
    break_on_hlt: bool,
    run_for: std::time::Duration,
    timer: &TimerIrqShared,
) -> Result<(usize, String), VmmError> {
    let mut exits = 0usize;
    let mut last_exit = 0u32;
    let pm_start = std::time::Instant::now();
    let deadline = pm_start + run_for;
    let mut last_vsock_pump = std::time::Instant::now() - std::time::Duration::from_secs(1);
    for _ in 0..max_exits {
        if std::time::Instant::now() >= deadline {
            break;
        }
        if last_vsock_pump.elapsed() >= std::time::Duration::from_millis(1)
            || !vm.vsock.tx_packets.is_empty()
        {
            last_vsock_pump = std::time::Instant::now();
            if let Ok(Some(irq)) = vm.pump_vsock_host() {
                if std::env::var_os("ZUBERO_VSOCK_DEBUG").is_some() {
                    eprintln!("[vsock] inject rx irq={irq}");
                }
                inject_irq(part, vm, irq);
            }
            if !vm.asg_contexts.is_empty() {
                vm.pump_asg();
            }
        }
        let exit = part.run_vp(0).map_err(|e| VmmError::Io(e.to_string()))?;
        exits += 1;
        last_exit = exit.exit_reason;
        match exit.exit_reason {
            WHV_RUN_VP_EXIT_REASON_X64_IO_PORT_ACCESS => {
                let (is_write, size, port, rax) = exit.io_port_access();
                if is_write {
                    if (COM1_BASE..=COM1_END).contains(&port) {
                        let byte = (rax & 0xFF) as u8;
                        vm.serial.write(port - COM1_BASE, byte);
                        if stream_stdout && port == COM1_BASE {
                            use std::io::Write;
                            let _ = std::io::stdout().write_all(&[byte]);
                            let _ = std::io::stdout().flush();
                        }
                    } else if port == 0xCF8 {
                        if std::env::var_os("ZUBERO_PCI_DEBUG").is_some() {
                            eprintln!("[pci] CF8 wr {rax:#x}");
                        }
                        vm.pci.set_address(rax as u32);
                    } else if (0xCFC..=0xCFF).contains(&port) {
                        if std::env::var_os("ZUBERO_PCI_DEBUG").is_some() {
                            eprintln!(
                                "[pci] CFC wr off={:#x} sz={size} val={rax:#x}",
                                port - 0xCFC
                            );
                        }
                        vm.pci_config_write(port - 0xCFC, size as usize, rax);
                    } else if matches!(port, 0x40..=0x43 | 0x61) {
                        vm.pit.write(port, (rax & 0xFF) as u8);
                        sync_timer_irq(vm, timer);
                    }
                    let next_rip = exit.rip() + exit.instruction_length();
                    part.set_registers(
                        0,
                        &[WHV_X64_REGISTER_RIP],
                        &[WhvRegisterValue::u64(next_rip)],
                    )
                    .map_err(|e| VmmError::Io(e.to_string()))?;
                } else {
                    // Return UART status, real i8254 PIT, 24-bit ACPI PM Timer (3.579545 MHz), or 0.
                    let raw = if (COM1_BASE..=COM1_END).contains(&port) {
                        vm.serial.read(port - COM1_BASE) as u64
                    } else if port == 0xCF8 {
                        vm.pci.address as u64
                    } else if (0xCFC..=0xCFF).contains(&port) {
                        let v = vm.pci_config_read(port - 0xCFC, size as usize);
                        if std::env::var_os("ZUBERO_PCI_DEBUG").is_some() {
                            eprintln!(
                                "[pci] CFC rd off={:#x} sz={size} val={v:#x} addr={:#x}",
                                port - 0xCFC,
                                vm.pci.address
                            );
                        }
                        v
                    } else if matches!(port, 0x40..=0x43 | 0x61) {
                        vm.pit.read(port) as u64
                    } else if port == x86_64::layout::PM_TMR_PORT {
                        let nanos = pm_start.elapsed().as_nanos();
                        (((nanos * 3_579_545) / 1_000_000_000) & 0x00FF_FFFF) as u64
                    } else {
                        0
                    };
                    // Preserve upper bits of RAX on 8-bit / 16-bit IN instructions.
                    let val = match size {
                        1 => (rax & !0xFF) | (raw & 0xFF),
                        2 => (rax & !0xFFFF) | (raw & 0xFFFF),
                        _ => raw,
                    };
                    let next_rip = exit.rip() + exit.instruction_length();
                    part.set_registers(
                        0,
                        &[WHV_X64_REGISTER_RAX, WHV_X64_REGISTER_RIP],
                        &[WhvRegisterValue::u64(val), WhvRegisterValue::u64(next_rip)],
                    )
                    .map_err(|e| VmmError::Io(e.to_string()))?;
                }
            }
            WHV_RUN_VP_EXIT_REASON_MEMORY_ACCESS => {
                let (gpa, gva) = exit.memory_access_addrs();
                if !try_emulate_mmio(part, vm, &exit, gpa, timer)? {
                    return Err(VmmError::Io(format!(
                        "WHPX unhandled MMIO after {exits} exits at rip={:#x} gpa={gpa:#x} gva={gva:#x} bytes={:02x?}",
                        exit.rip(),
                        exit.memory_access_instr()
                    )));
                }
            }
            WHV_RUN_VP_EXIT_REASON_X64_HLT => {
                // Short-lived payload smoke tests terminate by halting; do not
                // advance RIP past their HLT into unmapped memory.
                if break_on_hlt {
                    break;
                }
                // Advance past the one-byte HLT opcode and idle briefly so periodic
                // timer interrupts can be delivered without an exit storm.
                let vals = part
                    .get_registers(0, &[WHV_X64_REGISTER_RIP])
                    .map_err(|e| VmmError::Io(e.to_string()))?;
                let rip = u64::from_le_bytes(vals[0].raw[0..8].try_into().unwrap());
                let mut op = [0u8; 1];
                let next = if vm.mem.read_bytes(rip, &mut op).is_ok() && op[0] == 0xF4 {
                    rip + 1
                } else {
                    rip
                };
                part.set_registers(0, &[WHV_X64_REGISTER_RIP], &[WhvRegisterValue::u64(next)])
                    .map_err(|e| VmmError::Io(e.to_string()))?;
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            WHV_RUN_VP_EXIT_REASON_CANCELED => {
                // Periodic host kick or deadline cancellation: only stop once
                // the requested run duration has elapsed, otherwise loop back
                // so the host can pump ASG/vsock work and re-enter the guest.
                if std::time::Instant::now() >= deadline {
                    if stream_stdout {
                        eprintln!(
                            "\n[WHPX canceled at rip={:#x} after {exits} exits]",
                            exit.rip()
                        );
                    }
                    break;
                }
            }
            other => {
                let (gpa, gva) = exit.memory_access_addrs();
                return Err(VmmError::Io(format!(
                    "WHPX exit {other:#x} after {exits} exits at rip={:#x} gpa={gpa:#x} gva={gva:#x} bytes={:02x?}",
                    exit.rip(),
                    &exit.union_bytes[0..28]
                )));
            }
        }
    }
    let _ = last_exit;
    Ok((exits, vm.serial.output_string()))
}

/// Execute a 64-bit IA-32e long-mode guest payload at `entry_rip` on live Windows WHPX hardware,
/// capturing COM1 (`0x3F8..=0x3FF`) serial output into `vm.serial`.
pub fn run_long_mode_payload(
    vm: &mut VmInstance,
    entry_rip: u64,
    code: &[u8],
    guest_len: usize,
    max_exits: usize,
) -> Result<String, VmmError> {
    if !matches!(is_hypervisor_present(), Ok(true)) {
        return Err(VmmError::Io("WHPX hypervisor not enabled on host".into()));
    }
    let mut backing = vec![0u8; guest_len + PAGE_SIZE];
    let start = (PAGE_SIZE - (backing.as_ptr() as usize % PAGE_SIZE)) % PAGE_SIZE;
    let guest = &mut backing[start..start + guest_len];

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

    let magic_off = x86_64::layout::ZERO_PAGE_ADDR as usize + 0x202;
    guest[magic_off..magic_off + 4].copy_from_slice(&x86_64::LINUX_HEADER_MAGIC.to_le_bytes());
    guest[entry_rip as usize..entry_rip as usize + code.len()].copy_from_slice(code);

    let part = WhpxPartition::with_options(1, false).map_err(|e| VmmError::Io(e.to_string()))?;
    part.map_guest_ram(guest.as_ptr(), 0, guest_len as u64)
        .map_err(|e| VmmError::Io(e.to_string()))?;
    init_long_mode_regs(&part, entry_rip)?;
    let timer = TimerIrqShared::default();
    let (_, output) = run_exit_loop(
        &part,
        vm,
        max_exits,
        false,
        true,
        std::time::Duration::from_secs(15),
        &timer,
    )?;
    Ok(output)
}

/// Boot a loaded Linux/Android x86_64 kernel directly from `vm.mem` on live Windows WHPX silicon
/// (zero-copy mapping shared with VirtIO DMA), entering `startup_64` at `kernel_addr + 0x200`.
pub fn boot_loaded_kernel(
    vm: &mut VmInstance,
    kernel_addr: u64,
    ram_bytes: usize,
    max_exits: usize,
    run_seconds: u64,
) -> Result<(usize, String), VmmError> {
    if !matches!(is_hypervisor_present(), Ok(true)) {
        return Err(VmmError::Io("WHPX hypervisor not enabled on host".into()));
    }
    let region = vm.mem.find_region(0, ram_bytes)?;
    let host_ptr = unsafe { region.host_ptr()? };

    let part =
        Arc::new(WhpxPartition::with_options(1, true).map_err(|e| VmmError::Io(e.to_string()))?);
    let low_len = ram_bytes.min(x86_64::layout::PCI_MMIO_START as usize);
    part.map_guest_ram(host_ptr, 0, low_len as u64)
        .map_err(|e| VmmError::Io(e.to_string()))?;
    if ram_bytes > low_len {
        let high_len = ram_bytes - low_len;
        part.map_guest_ram(
            unsafe { host_ptr.add(low_len) },
            x86_64::layout::HIGH_RAM_START,
            high_len as u64,
        )
        .map_err(|e| VmmError::Io(e.to_string()))?;
    }
    let area_region = vm.mem.find_region(
        crate::goldfish::GOLDFISH_AS_AREA_BASE,
        crate::goldfish::GOLDFISH_AS_AREA_SIZE as usize,
    )?;
    let area_ptr = unsafe { area_region.host_ptr()? };
    part.map_guest_ram(
        area_ptr,
        crate::goldfish::GOLDFISH_AS_AREA_BASE,
        crate::goldfish::GOLDFISH_AS_AREA_SIZE,
    )
    .map_err(|e| VmmError::Io(e.to_string()))?;
    init_long_mode_regs(&part, kernel_addr + 0x200)?;

    // Background timer thread: injects periodic PIT IRQ0 into the guest via IOAPIC GSI2.
    let stop = Arc::new(AtomicBool::new(false));
    let stop_timer = Arc::clone(&stop);
    let part_timer = Arc::clone(&part);
    let timer = Arc::new(TimerIrqShared::default());
    let timer_bg = Arc::clone(&timer);
    let timer_thread = std::thread::spawn(move || {
        let mut last_period = 0u64;
        let mut next = std::time::Instant::now();
        while !stop_timer.load(Ordering::Acquire) {
            let period = timer_bg.period_ns.load(Ordering::Acquire);
            let enabled = timer_bg.enabled.load(Ordering::Acquire) && period > 0;
            if !enabled {
                last_period = 0;
                std::thread::sleep(std::time::Duration::from_micros(250));
                continue;
            }
            if period != last_period {
                last_period = period;
                next = std::time::Instant::now() + std::time::Duration::from_nanos(period);
            }
            let now = std::time::Instant::now();
            if now >= next {
                let vector = timer_bg.vector.load(Ordering::Acquire);
                let _dest = timer_bg.dest.load(Ordering::Acquire);
                if vector >= 0x20 {
                    static INJ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                    let n = INJ.fetch_add(1, Ordering::Relaxed);
                    let dest = 0u32;
                    let res = part_timer.request_interrupt(dest, vector);
                    if n < 20 {
                        eprintln!(
                            "[timer] inject #{n} vec={:#x} dest={} res={:?}",
                            vector, dest, res
                        );
                    }
                }
                next += std::time::Duration::from_nanos(period);
                if next <= now {
                    next = now + std::time::Duration::from_nanos(period);
                }
            } else {
                let wait = (next - now).min(std::time::Duration::from_micros(250));
                std::thread::sleep(wait);
            }
        }
    });

    // Periodic vCPU kick: the guest can spin indefinitely in shared-memory ring
    // polling (e.g. AddressSpaceStream::speculativeRead waiting for a large
    // host reply) without generating WHPX exits, starving host-side pumps.
    let stop_kick = Arc::clone(&stop);
    let part_kick = Arc::clone(&part);
    let kicker = std::thread::spawn(move || {
        while !stop_kick.load(Ordering::Acquire) {
            std::thread::sleep(std::time::Duration::from_millis(5));
            if stop_kick.load(Ordering::Acquire) {
                break;
            }
            let _ = part_kick.cancel_vp(0);
        }
    });

    // Safety watchdog to cancel a blocked run_vp after the boot deadline elapses.
    let stop_wd = Arc::clone(&stop);
    let part_wd = Arc::clone(&part);
    let watchdog = std::thread::spawn(move || {
        let start = std::time::Instant::now();
        let limit = std::time::Duration::from_secs(run_seconds.saturating_add(5));
        while !stop_wd.load(Ordering::Acquire) {
            if start.elapsed() >= limit {
                let _ = part_wd.cancel_vp(0);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    });

    let res = run_exit_loop(
        &part,
        vm,
        max_exits,
        true,
        false,
        std::time::Duration::from_secs(run_seconds),
        &timer,
    );
    stop.store(true, Ordering::Release);
    let _ = timer_thread.join();
    let _ = kicker.join();
    let _ = watchdog.join();
    res
}
