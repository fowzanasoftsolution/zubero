//! Reusable Windows WHPX 64-bit long-mode execution helper for `zubero-vmm` and `zubero-cli`.

#![cfg(target_os = "windows")]

use crate::serial::{COM1_BASE, COM1_END};
use crate::{VmInstance, VmmError};
use zubero_arch::x86_64;
use zubero_hv::whpx::{
    is_hypervisor_present, WhpxPartition, WhvRegisterValue, WHV_RUN_VP_EXIT_REASON_X64_HLT,
    WHV_RUN_VP_EXIT_REASON_X64_IO_PORT_ACCESS, WHV_X64_REGISTER_CR0, WHV_X64_REGISTER_CR3,
    WHV_X64_REGISTER_CR4, WHV_X64_REGISTER_CS, WHV_X64_REGISTER_DS, WHV_X64_REGISTER_EFER,
    WHV_X64_REGISTER_ES, WHV_X64_REGISTER_GDTR, WHV_X64_REGISTER_RAX, WHV_X64_REGISTER_RFLAGS,
    WHV_X64_REGISTER_RIP, WHV_X64_REGISTER_RSI, WHV_X64_REGISTER_RSP, WHV_X64_REGISTER_SS,
};
use zubero_mem::PAGE_SIZE;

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

    let cs = WhvRegisterValue::segment(0, 0xFFFF_FFFF, x86_64::regs::KERNEL_CS, 0xA09B);
    let ds = WhvRegisterValue::segment(0, 0xFFFF_FFFF, x86_64::regs::KERNEL_DS, 0xC093);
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
    .map_err(|e| VmmError::Io(e.to_string()))?;

    for _ in 0..max_exits {
        let exit = part.run_vp(0).map_err(|e| VmmError::Io(e.to_string()))?;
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
                .map_err(|e| VmmError::Io(e.to_string()))?;
            }
            WHV_RUN_VP_EXIT_REASON_X64_HLT => break,
            other => {
                let (gpa, gva) = exit.memory_access_addrs();
                return Err(VmmError::Io(format!(
                    "unexpected WHPX exit {other:#x} at rip={:#x} gpa={gpa:#x} gva={gva:#x}",
                    exit.rip()
                )));
            }
        }
    }
    Ok(vm.serial.output_string())
}
