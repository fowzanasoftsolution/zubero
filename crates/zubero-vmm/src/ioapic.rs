//! Minimal 24-pin x86 I/O APIC register state machine (`0xFEC0_0000`..`0xFEC0_1000`).

/// Base guest physical address of the primary I/O APIC.
pub const IOAPIC_BASE: u64 = 0xFEC0_0000;
/// End (exclusive) guest physical address of the primary I/O APIC window.
pub const IOAPIC_END: u64 = 0xFEC0_1000;

/// Minimal x86 I/O APIC (`IOREGSEL` at `+0x00`, `IOWIN` at `+0x10`).
#[derive(Debug, Clone)]
pub struct IoApic {
    /// Selected internal register index (`IOREGSEL`).
    pub reg_sel: u8,
    /// I/O APIC ID register (`reg 0x00`).
    pub id: u32,
    /// Redirection table entries (24 * 64-bit, stored as 48 u32 halves).
    pub redir: [u32; 48],
}

impl Default for IoApic {
    fn default() -> Self {
        Self::new()
    }
}

impl IoApic {
    pub fn new() -> Self {
        // All redirection entries start masked (bit 16 set in low dword).
        let mut redir = [0u32; 48];
        for i in (0..48).step_by(2) {
            redir[i] = 1 << 16;
        }
        Self {
            reg_sel: 0,
            id: 0,
            redir,
        }
    }

    /// Handle a 32-bit MMIO read at `addr` inside `IOAPIC_BASE..IOAPIC_END`.
    pub fn read(&self, addr: u64) -> u32 {
        match addr - IOAPIC_BASE {
            0x00 => self.reg_sel as u32,
            0x10 => self.read_selected(),
            _ => 0,
        }
    }

    /// Handle a 32-bit MMIO write at `addr` inside `IOAPIC_BASE..IOAPIC_END`.
    pub fn write(&mut self, addr: u64, value: u32) {
        match addr - IOAPIC_BASE {
            0x00 => self.reg_sel = (value & 0xFF) as u8,
            0x10 => self.write_selected(value),
            _ => {}
        }
    }

    fn read_selected(&self) -> u32 {
        match self.reg_sel {
            0x00 => self.id,
            // Version 0x20, Max Redirection Entry = 23 (24 pins total)
            0x01 => (23u32 << 16) | 0x20,
            0x02 => 0, // Arbitration ID
            0x10..=0x3F => self.redir[(self.reg_sel - 0x10) as usize],
            _ => 0,
        }
    }

    fn write_selected(&mut self, value: u32) {
        match self.reg_sel {
            0x00 => self.id = value & 0x0F00_0000,
            0x10..=0x3F => self.redir[(self.reg_sel - 0x10) as usize] = value,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioapic_version_and_redirection_rw() {
        let mut apic = IoApic::new();
        apic.write(IOAPIC_BASE, 0x01);
        assert_eq!(apic.read(IOAPIC_BASE + 0x10), (23 << 16) | 0x20);
        apic.write(IOAPIC_BASE, 0x10);
        assert_eq!(apic.read(IOAPIC_BASE + 0x10), 1 << 16);
        apic.write(IOAPIC_BASE + 0x10, 0x0000_0020);
        assert_eq!(apic.read(IOAPIC_BASE + 0x10), 0x0000_0020);
    }
}
