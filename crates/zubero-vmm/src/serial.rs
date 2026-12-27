//! Minimal 16550 UART serial console (`COM1` I/O ports `0x3F8..=0x3FF`).

/// Base I/O port for COM1.
pub const COM1_BASE: u16 = 0x3F8;
/// End (inclusive) I/O port for COM1.
pub const COM1_END: u16 = 0x3FF;

/// Minimal 16550 UART capturing guest TX bytes.
#[derive(Debug, Default, Clone)]
pub struct Serial16550 {
    pub tx_buffer: Vec<u8>,
    pub ier: u8,
    pub lcr: u8,
    pub mcr: u8,
    pub scr: u8,
}

impl Serial16550 {
    pub fn new() -> Self {
        Self::default()
    }

    /// Handle a byte write to a port offset `0..=7` relative to `COM1_BASE`.
    pub fn write(&mut self, offset: u16, value: u8) {
        match offset {
            0 => self.tx_buffer.push(value), // THR
            1 => self.ier = value,           // IER
            3 => self.lcr = value,           // LCR
            4 => self.mcr = value,           // MCR
            7 => self.scr = value,           // SCR
            _ => {}
        }
    }

    /// Handle a byte read from a port offset `0..=7` relative to `COM1_BASE`.
    pub fn read(&self, offset: u16) -> u8 {
        match offset {
            1 => self.ier,
            3 => self.lcr,
            4 => self.mcr,
            5 => 0x60, // LSR: THR empty | Transmitter empty
            7 => self.scr,
            _ => 0,
        }
    }

    /// Decode captured TX bytes as lossy UTF-8 text.
    pub fn output_string(&self) -> String {
        String::from_utf8_lossy(&self.tx_buffer).into_owned()
    }
}
