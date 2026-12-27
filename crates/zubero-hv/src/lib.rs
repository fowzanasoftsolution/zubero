//! Architecture-aware hypervisor abstraction and host probes for Zubero.
//!
//! Deliberately separates `x86_64` and `aarch64` traits rather than forcing
//! a lowest-common-denominator interface over KVM, WHPX, and HVF.

use std::fmt;

#[cfg(target_os = "linux")]
pub mod kvm;
#[cfg(target_os = "windows")]
pub mod whpx;

/// Available hypervisor backend kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HypervisorKind {
    /// Linux KVM (`/dev/kvm`).
    Kvm,
    /// Windows Hypervisor Platform (`WinHvPlatform.dll`).
    Whpx,
    /// macOS Hypervisor.framework (`HVF`).
    Hvf,
    /// Deterministic in-process software runner for CI/unit testing.
    Software,
}

impl fmt::Display for HypervisorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Kvm => write!(f, "kvm"),
            Self::Whpx => write!(f, "whpx"),
            Self::Hvf => write!(f, "hvf"),
            Self::Software => write!(f, "software"),
        }
    }
}

/// Result of probing the current host for hardware virtualization support.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostProbe {
    pub os: &'static str,
    pub arch: &'static str,
    pub preferred_backend: HypervisorKind,
    pub hardware_accel_available: bool,
    pub detail: String,
}

/// Hypervisor capabilities summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HypervisorCapabilities {
    pub kind: HypervisorKind,
    pub max_vcpus: u32,
    pub dirty_page_logging: bool,
    pub in_kernel_irqchip: bool,
}

/// Normalized vCPU exit reasons.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VcpuExit {
    IoIn { port: u16, size: u8 },
    IoOut { port: u16, data: Vec<u8> },
    MmioRead { addr: u64, size: u8 },
    MmioWrite { addr: u64, data: Vec<u8> },
    Hlt,
    Shutdown,
    Debug,
    Unknown(u32),
}

/// Minimal `x86_64` general-purpose register set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VcpuRegsX86 {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rsp: u64,
    pub rbp: u64,
    pub rip: u64,
    pub rflags: u64,
}

/// Minimal `aarch64` general-purpose register set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VcpuRegsArm64 {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub pstate: u64,
}

/// Errors from hypervisor backends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HvError {
    Unavailable(String),
    Io(String),
    InvalidState(String),
}

impl fmt::Display for HvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(m) => write!(f, "hypervisor unavailable: {m}"),
            Self::Io(m) => write!(f, "hypervisor I/O error: {m}"),
            Self::InvalidState(m) => write!(f, "invalid hypervisor state: {m}"),
        }
    }
}

impl std::error::Error for HvError {}

/// Architecture-specific trait for `x86_64` vCPUs.
pub trait X86Vcpu {
    fn id(&self) -> u32;
    fn get_regs(&self) -> Result<VcpuRegsX86, HvError>;
    fn set_regs(&mut self, regs: &VcpuRegsX86) -> Result<(), HvError>;
    fn run_once(&mut self) -> Result<VcpuExit, HvError>;
}

/// Architecture-specific trait for `aarch64` vCPUs.
pub trait Arm64Vcpu {
    fn id(&self) -> u32;
    fn get_regs(&self) -> Result<VcpuRegsArm64, HvError>;
    fn set_regs(&mut self, regs: &VcpuRegsArm64) -> Result<(), HvError>;
    fn run_once(&mut self) -> Result<VcpuExit, HvError>;
}

/// Deterministic software `x86_64` vCPU used for unit tests and dry runs.
#[derive(Debug)]
pub struct SoftwareX86Vcpu {
    id: u32,
    regs: VcpuRegsX86,
    scripted_exits: Vec<VcpuExit>,
    cursor: usize,
}

impl SoftwareX86Vcpu {
    pub fn new(id: u32, scripted_exits: Vec<VcpuExit>) -> Self {
        Self {
            id,
            regs: VcpuRegsX86::default(),
            scripted_exits,
            cursor: 0,
        }
    }
}

impl X86Vcpu for SoftwareX86Vcpu {
    fn id(&self) -> u32 {
        self.id
    }

    fn get_regs(&self) -> Result<VcpuRegsX86, HvError> {
        Ok(self.regs)
    }

    fn set_regs(&mut self, regs: &VcpuRegsX86) -> Result<(), HvError> {
        self.regs = *regs;
        Ok(())
    }

    fn run_once(&mut self) -> Result<VcpuExit, HvError> {
        if let Some(exit) = self.scripted_exits.get(self.cursor).cloned() {
            self.cursor += 1;
            Ok(exit)
        } else {
            Ok(VcpuExit::Hlt)
        }
    }
}

/// Probe the current host OS for its native hardware virtualization API.
pub fn probe_host() -> HostProbe {
    #[cfg(target_os = "linux")]
    {
        let kvm_present = std::path::Path::new("/dev/kvm").exists();
        HostProbe {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            preferred_backend: if kvm_present {
                HypervisorKind::Kvm
            } else {
                HypervisorKind::Software
            },
            hardware_accel_available: kvm_present,
            detail: if kvm_present {
                "/dev/kvm detected".into()
            } else {
                "/dev/kvm not present (software fallback active for CI/builds)".into()
            },
        }
    }

    #[cfg(target_os = "windows")]
    {
        let (available, detail) = match whpx::is_hypervisor_present() {
            Ok(true) => (
                true,
                "WHPX active (WHvGetCapability HypervisorPresent=true)".into(),
            ),
            Ok(false) => (
                false,
                "WinHvPlatform.dll present, but WHPX feature disabled".into(),
            ),
            Err(e) => (false, format!("WHPX probe error: {e}")),
        };
        HostProbe {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            preferred_backend: if available {
                HypervisorKind::Whpx
            } else {
                HypervisorKind::Software
            },
            hardware_accel_available: available,
            detail,
        }
    }

    #[cfg(target_os = "macos")]
    {
        HostProbe {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            preferred_backend: HypervisorKind::Hvf,
            hardware_accel_available: true,
            detail: "macOS target (HVF backend planned for Milestone 4)".into(),
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        HostProbe {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            preferred_backend: HypervisorKind::Software,
            hardware_accel_available: false,
            detail: "unsupported OS for hardware virtualization".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn software_vcpu_replays_exits_and_halts() {
        let mut vcpu = SoftwareX86Vcpu::new(
            0,
            vec![
                VcpuExit::IoOut {
                    port: 0x3F8,
                    data: vec![b'Z'],
                },
                VcpuExit::MmioRead {
                    addr: 0xD000_0000,
                    size: 4,
                },
            ],
        );
        let regs = VcpuRegsX86 {
            rip: 0x20_0000,
            rsi: 0x7000,
            ..Default::default()
        };
        vcpu.set_regs(&regs).unwrap();
        assert_eq!(vcpu.get_regs().unwrap().rip, 0x20_0000);
        assert!(matches!(vcpu.run_once().unwrap(), VcpuExit::IoOut { .. }));
        assert!(matches!(
            vcpu.run_once().unwrap(),
            VcpuExit::MmioRead { .. }
        ));
        assert_eq!(vcpu.run_once().unwrap(), VcpuExit::Hlt);
    }

    #[test]
    fn host_probe_populates_fields() {
        let probe = probe_host();
        assert!(!probe.os.is_empty());
        assert!(!probe.arch.is_empty());
        assert!(!probe.detail.is_empty());
    }
}
