//! Architecture-specific machine definitions for Zubero.

pub mod aarch64;
pub mod x86_64;

/// Target guest CPU architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestArch {
    /// 64-bit x86 (`x86_64`).
    X86_64,
    /// 64-bit ARM (`aarch64`).
    Aarch64,
}
