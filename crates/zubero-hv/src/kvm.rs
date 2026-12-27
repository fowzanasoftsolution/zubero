//! Linux KVM (`/dev/kvm`) ioctl wrappers for VM, memory slot, IRQChip, and vCPU setup.

#![cfg(target_os = "linux")]

use crate::HvError;
use std::fs::{File, OpenOptions};
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};

/// Expected KVM API version (`KVM_API_VERSION`).
pub const KVM_API_VERSION: i32 = 12;

// Linux x86_64/generic ioctl numbers from `<linux/kvm.h>`.
pub const KVM_GET_API_VERSION: u64 = 0xAE00;
pub const KVM_CREATE_VM: u64 = 0xAE01;
pub const KVM_CHECK_EXTENSION: u64 = 0xAE03;
pub const KVM_GET_VCPU_MMAP_SIZE: u64 = 0xAE04;
pub const KVM_CREATE_VCPU: u64 = 0xAE41;
pub const KVM_SET_USER_MEMORY_REGION: u64 = 0x4020_AE46;
pub const KVM_CREATE_IRQCHIP: u64 = 0xAE60;
pub const KVM_RUN: u64 = 0xAE80;

/// Struct passed to `KVM_SET_USER_MEMORY_REGION`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KvmUserspaceMemoryRegion {
    pub slot: u32,
    pub flags: u32,
    pub guest_phys_addr: u64,
    pub memory_size: u64,
    pub userspace_addr: u64,
}

extern "C" {
    fn ioctl(fd: i32, request: u64, ...) -> i32;
}

/// Handle to `/dev/kvm`.
#[derive(Debug)]
pub struct KvmSystem {
    file: File,
}

impl KvmSystem {
    /// Open `/dev/kvm` and verify API version == 12.
    pub fn open() -> Result<Self, HvError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .map_err(|e| HvError::Unavailable(format!("failed to open /dev/kvm: {e}")))?;
        let ver = unsafe { ioctl(file.as_raw_fd(), KVM_GET_API_VERSION, 0u64) };
        if ver != KVM_API_VERSION {
            return Err(HvError::InvalidState(format!(
                "unexpected KVM API version: {ver} (expected {KVM_API_VERSION})"
            )));
        }
        Ok(Self { file })
    }

    /// Check whether a KVM capability extension is supported.
    pub fn check_extension(&self, cap: u64) -> i32 {
        unsafe { ioctl(self.file.as_raw_fd(), KVM_CHECK_EXTENSION, cap) }
    }

    /// Query the `mmap` size required for each vCPU's `kvm_run` struct.
    pub fn vcpu_mmap_size(&self) -> Result<usize, HvError> {
        let sz = unsafe { ioctl(self.file.as_raw_fd(), KVM_GET_VCPU_MMAP_SIZE, 0u64) };
        if sz <= 0 {
            return Err(HvError::Io(format!("KVM_GET_VCPU_MMAP_SIZE failed: {sz}")));
        }
        Ok(sz as usize)
    }

    /// Create a new KVM virtual machine file descriptor.
    pub fn create_vm(&self) -> Result<KvmVm, HvError> {
        let fd = unsafe { ioctl(self.file.as_raw_fd(), KVM_CREATE_VM, 0u64) };
        if fd < 0 {
            return Err(HvError::Io(format!("KVM_CREATE_VM failed: {fd}")));
        }
        Ok(KvmVm {
            file: unsafe { File::from_raw_fd(fd) },
        })
    }

    /// Raw file descriptor for `/dev/kvm`.
    pub fn raw_fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }
}

/// Handle to a KVM VM instance.
#[derive(Debug)]
pub struct KvmVm {
    file: File,
}

impl KvmVm {
    /// Register a host memory slice as a guest physical RAM slot.
    ///
    /// # Safety
    /// Caller must ensure `region.userspace_addr..+memory_size` remains valid and mapped
    /// for as long as the VM slot is active.
    pub unsafe fn set_user_memory_region(
        &self,
        region: &KvmUserspaceMemoryRegion,
    ) -> Result<(), HvError> {
        let rc = unsafe {
            ioctl(
                self.file.as_raw_fd(),
                KVM_SET_USER_MEMORY_REGION,
                region as *const KvmUserspaceMemoryRegion,
            )
        };
        if rc < 0 {
            return Err(HvError::Io(format!(
                "KVM_SET_USER_MEMORY_REGION failed: {rc}"
            )));
        }
        Ok(())
    }

    /// Create the in-kernel interrupt controller (IOAPIC/LAPIC/PIC on x86_64).
    pub fn create_irqchip(&self) -> Result<(), HvError> {
        let rc = unsafe { ioctl(self.file.as_raw_fd(), KVM_CREATE_IRQCHIP, 0u64) };
        if rc < 0 {
            return Err(HvError::Io(format!("KVM_CREATE_IRQCHIP failed: {rc}")));
        }
        Ok(())
    }

    /// Create a new vCPU with index `vcpu_id`.
    pub fn create_vcpu(&self, vcpu_id: u64) -> Result<KvmVcpu, HvError> {
        let fd = unsafe { ioctl(self.file.as_raw_fd(), KVM_CREATE_VCPU, vcpu_id) };
        if fd < 0 {
            return Err(HvError::Io(format!(
                "KVM_CREATE_VCPU({vcpu_id}) failed: {fd}"
            )));
        }
        Ok(KvmVcpu {
            id: vcpu_id,
            file: unsafe { File::from_raw_fd(fd) },
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }
}

/// Handle to a single KVM vCPU.
#[derive(Debug)]
pub struct KvmVcpu {
    pub id: u64,
    file: File,
}

impl KvmVcpu {
    /// Execute one `KVM_RUN` transition.
    pub fn run_raw(&self) -> Result<(), HvError> {
        let rc = unsafe { ioctl(self.file.as_raw_fd(), KVM_RUN, 0u64) };
        if rc < 0 {
            return Err(HvError::Io(format!("KVM_RUN failed: {rc}")));
        }
        Ok(())
    }

    pub fn raw_fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }
}
