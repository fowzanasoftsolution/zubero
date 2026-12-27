//! Reusable Windows WHPX 64-bit long-mode execution helper for `zubero-vmm` and `zubero-cli`.

#![cfg(target_os = "windows")]

use crate::ioapic::{IOAPIC_BASE, IOAPIC_END};
use crate::serial::{COM1_BASE, COM1_END};
use crate::{VmInstance, VmmError};
use std::sync::atomic::{AtomicBool, Ordering};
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

/// Decode and emulate 32-bit `MOV [mem], r32` (0x89) and `MOV r32, [mem]` (0x8B)
/// targeting the I/O APIC (`0xFEC0_0000..0xFEC0_1000`) or VirtIO MMIO bus (`0xD000_0000..0xD000_2000`).
fn try_emulate_mmio(
    part: &WhpxPartition,
    vm: &mut VmInstance,
    exit: &zubero_hv::whpx::WhvRunVpExitContext,
    gpa: u64,
) -> Result<bool, VmmError> {
    let is_ioapic = (IOAPIC_BASE..IOAPIC_END).contains(&gpa);
    let is_virtio = (0xD000_0000..0xD000_2000).contains(&gpa);
    if !is_ioapic && !is_virtio {
        return Ok(false);
    }
    let bytes = exit.memory_access_instr();
    let mut pos = 0usize;
    let mut rex = 0u8;
    if let Some(&b) = bytes.get(pos) {
        if (0x40..=0x4F).contains(&b) {
            rex = b;
            pos += 1;
        }
    }
    let Some(&op) = bytes.get(pos) else {
        return Ok(false);
    };
    pos += 1;
    let Some(&modrm) = bytes.get(pos) else {
        return Ok(false);
    };
    pos += 1;
    let mod_bits = modrm >> 6;
    if mod_bits == 3 {
        return Ok(false);
    }
    let reg_idx = (((modrm >> 3) & 0x07) | (((rex >> 2) & 1) << 3)) as u32;
    let rm_low = modrm & 0x07;
    let mut sib_base_5 = false;
    if rm_low == 4 {
        let Some(&sib) = bytes.get(pos) else {
            return Ok(false);
        };
        sib_base_5 = (sib & 0x07) == 5;
        pos += 1;
    }
    let disp_len = match mod_bits {
        0 if rm_low == 5 || sib_base_5 => 4,
        1 => 1,
        2 => 4,
        _ => 0,
    };
    let instr_len = pos + disp_len;
    if bytes.len() < instr_len {
        return Ok(false);
    }
    // WHV_X64_REGISTER_RAX..=R15 are contiguous 0x00..=0x0F.
    let reg_name = WHV_X64_REGISTER_RAX + reg_idx;
    let next_rip = exit.rip() + instr_len as u64;
    match op {
        0x89 => {
            let vals = part
                .get_registers(0, &[reg_name])
                .map_err(|e| VmmError::Io(e.to_string()))?;
            let val = u64::from_le_bytes(vals[0].raw[0..8].try_into().unwrap()) as u32;
            if is_ioapic {
                vm.ioapic.write(gpa, val);
            } else if vm.mmio_bus.write(gpa, val) {
                let (_done, irq_opt) = vm.dispatch_mmio_notify(gpa)?;
                if let Some(irq) = irq_opt {
                    let redir_idx = (irq as usize) * 2;
                    if redir_idx < vm.ioapic.redir.len() {
                        let entry = vm.ioapic.redir[redir_idx];
                        let masked = (entry & (1 << 16)) != 0;
                        let vector = entry & 0xFF;
                        if !masked && vector >= 0x20 {
                            let _ = part.request_interrupt(0, vector);
                        }
                    }
                }
            }
            part.set_registers(
                0,
                &[WHV_X64_REGISTER_RIP],
                &[WhvRegisterValue::u64(next_rip)],
            )
            .map_err(|e| VmmError::Io(e.to_string()))?;
            Ok(true)
        }
        0x8B => {
            let val = if is_ioapic {
                vm.ioapic.read(gpa) as u64
            } else {
                vm.mmio_bus.read(gpa).unwrap_or(0) as u64
            };
            part.set_registers(
                0,
                &[reg_name, WHV_X64_REGISTER_RIP],
                &[WhvRegisterValue::u64(val), WhvRegisterValue::u64(next_rip)],
            )
            .map_err(|e| VmmError::Io(e.to_string()))?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn run_exit_loop(
    part: &WhpxPartition,
    vm: &mut VmInstance,
    max_exits: usize,
    stream_stdout: bool,
) -> Result<(usize, String), VmmError> {
    let mut exits = 0usize;
    let mut last_exit = 0u32;
    let pm_start = std::time::Instant::now();
    let deadline = pm_start + std::time::Duration::from_secs(15);
    for _ in 0..max_exits {
        if std::time::Instant::now() >= deadline {
            break;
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
                    } else if matches!(port, 0x40..=0x43 | 0x61) {
                        vm.pit.write(port, (rax & 0xFF) as u8);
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
                if !try_emulate_mmio(part, vm, &exit, gpa)? {
                    return Err(VmmError::Io(format!(
                        "WHPX unhandled MMIO after {exits} exits at rip={:#x} gpa={gpa:#x} gva={gva:#x} bytes={:02x?}",
                        exit.rip(),
                        exit.memory_access_instr()
                    )));
                }
            }
            WHV_RUN_VP_EXIT_REASON_X64_HLT => break,
            WHV_RUN_VP_EXIT_REASON_CANCELED => {
                if stream_stdout {
                    eprintln!(
                        "\n[WHPX canceled at rip={:#x} after {exits} exits]",
                        exit.rip()
                    );
                }
                break;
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
    let (_, output) = run_exit_loop(&part, vm, max_exits, false)?;
    Ok(output)
}

/// Boot a loaded Linux/Android x86_64 kernel from `vm.mem` on live Windows WHPX silicon,
/// entering `startup_64` at `kernel_addr + 0x200` and streaming COM1 output to stdout.
pub fn boot_loaded_kernel(
    vm: &mut VmInstance,
    kernel_addr: u64,
    ram_bytes: usize,
    max_exits: usize,
) -> Result<(usize, String), VmmError> {
    if !matches!(is_hypervisor_present(), Ok(true)) {
        return Err(VmmError::Io("WHPX hypervisor not enabled on host".into()));
    }
    let mut backing = vec![0u8; ram_bytes + PAGE_SIZE];
    let start = (PAGE_SIZE - (backing.as_ptr() as usize % PAGE_SIZE)) % PAGE_SIZE;
    let guest = &mut backing[start..start + ram_bytes];
    vm.mem.read_bytes(0, guest)?;

    let part =
        Arc::new(WhpxPartition::with_options(1, true).map_err(|e| VmmError::Io(e.to_string()))?);
    let low_len = ram_bytes.min(x86_64::layout::PCI_MMIO_START as usize);
    part.map_guest_ram(guest.as_ptr(), 0, low_len as u64)
        .map_err(|e| VmmError::Io(e.to_string()))?;
    if ram_bytes > low_len {
        let high_len = ram_bytes - low_len;
        part.map_guest_ram(
            unsafe { guest.as_ptr().add(low_len) },
            x86_64::layout::HIGH_RAM_START,
            high_len as u64,
        )
        .map_err(|e| VmmError::Io(e.to_string()))?;
    }
    init_long_mode_regs(&part, kernel_addr + 0x200)?;

    // Watchdog cancel so run_vp always returns cleanly if the guest parks waiting for an IRQ.
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let part_bg = Arc::clone(&part);
    let timer_thread = std::thread::spawn(move || {
        let start = std::time::Instant::now();
        while !stop_bg.load(Ordering::Acquire) {
            if start.elapsed() >= std::time::Duration::from_secs(12) {
                let _ = part_bg.cancel_vp(0);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    });

    let res = run_exit_loop(&part, vm, max_exits, true);
    stop.store(true, Ordering::Release);
    let _ = timer_thread.join();
    res
}
