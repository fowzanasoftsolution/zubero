//! Linux KVM (`/dev/kvm`) ioctl wrappers for VM, memory slot, IRQChip, vCPU setup, and run exits.

#![cfg(target_os = "linux")]

use crate::{HvError, VcpuExit, VcpuRegsX86, X86Vcpu};
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::Error as IoError;
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::ptr;

/// Expected KVM API version (`KVM_API_VERSION`).
pub const KVM_API_VERSION: i32 = 12;

const KVMIO: u8 = 0xAE;

const fn ioc(dir: u64, ty: u8, nr: u8, size: usize) -> u64 {
    (dir << 30) | ((size as u64) << 16) | ((ty as u64) << 8) | (nr as u64)
}
const fn io(ty: u8, nr: u8) -> u64 {
    ioc(0, ty, nr, 0)
}
const fn ior<T>(ty: u8, nr: u8) -> u64 {
    ioc(2, ty, nr, std::mem::size_of::<T>())
}
const fn iow<T>(ty: u8, nr: u8) -> u64 {
    ioc(1, ty, nr, std::mem::size_of::<T>())
}
const fn iowr<T>(ty: u8, nr: u8) -> u64 {
    ioc(3, ty, nr, std::mem::size_of::<T>())
}

/// System-level KVM ioctl numbers (`<linux/kvm.h>`).
pub const KVM_GET_API_VERSION: u64 = io(KVMIO, 0x00);
pub const KVM_CREATE_VM: u64 = io(KVMIO, 0x01);
pub const KVM_CHECK_EXTENSION: u64 = io(KVMIO, 0x03);
pub const KVM_GET_VCPU_MMAP_SIZE: u64 = io(KVMIO, 0x04);
pub const KVM_GET_SUPPORTED_CPUID: u64 = iowr::<KvmCpuid2Header>(KVMIO, 0x05);

/// VM-level ioctl numbers.
pub const KVM_CREATE_VCPU: u64 = io(KVMIO, 0x41);
pub const KVM_SET_USER_MEMORY_REGION: u64 = iow::<KvmUserspaceMemoryRegion>(KVMIO, 0x46);
pub const KVM_SET_TSS_ADDR: u64 = io(KVMIO, 0x47);
pub const KVM_SET_IDENTITY_MAP_ADDR: u64 = iow::<u64>(KVMIO, 0x48);
pub const KVM_CREATE_IRQCHIP: u64 = io(KVMIO, 0x60);
pub const KVM_IRQ_LINE: u64 = iow::<KvmIrqLevel>(KVMIO, 0x61);
pub const KVM_CREATE_PIT2: u64 = iow::<KvmPitConfig>(KVMIO, 0x77);

/// vCPU-level ioctl numbers.
pub const KVM_RUN: u64 = io(KVMIO, 0x80);
pub const KVM_GET_REGS: u64 = ior::<KvmRegs>(KVMIO, 0x81);
pub const KVM_SET_REGS: u64 = iow::<KvmRegs>(KVMIO, 0x82);
pub const KVM_GET_SREGS: u64 = ior::<KvmSregs>(KVMIO, 0x83);
pub const KVM_SET_SREGS: u64 = iow::<KvmSregs>(KVMIO, 0x84);
pub const KVM_GET_FPU: u64 = ior::<KvmFpu>(KVMIO, 0x8c);
pub const KVM_SET_FPU: u64 = iow::<KvmFpu>(KVMIO, 0x8d);
pub const KVM_SET_CPUID2: u64 = iow::<KvmCpuid2Header>(KVMIO, 0x90);

/// `KVM_EXIT_*` reason codes from `<linux/kvm.h>`.
pub const KVM_EXIT_UNKNOWN: u32 = 0;
pub const KVM_EXIT_EXCEPTION: u32 = 1;
pub const KVM_EXIT_IO: u32 = 2;
pub const KVM_EXIT_HYPERCALL: u32 = 3;
pub const KVM_EXIT_DEBUG: u32 = 4;
pub const KVM_EXIT_HLT: u32 = 5;
pub const KVM_EXIT_MMIO: u32 = 6;
pub const KVM_EXIT_IRQ_WINDOW_OPEN: u32 = 7;
pub const KVM_EXIT_SHUTDOWN: u32 = 8;
pub const KVM_EXIT_FAIL_ENTRY: u32 = 9;
pub const KVM_EXIT_INTR: u32 = 10;
pub const KVM_EXIT_INTERNAL_ERROR: u32 = 17;

/// Direction values for `KVM_EXIT_IO`.
pub const KVM_EXIT_IO_IN: u8 = 0;
pub const KVM_EXIT_IO_OUT: u8 = 1;

const KVM_CPUID_HEADER_SIZE: usize = 8;
const KVM_CPUID_ENTRY_SIZE: usize = 40;
const KVM_CPUID_MAX_BUFFER_ENTRIES: usize = 256;
const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_SHARED: i32 = 1;
const EINTR: i32 = 4;
const EAGAIN: i32 = 11;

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

/// x86 `kvm_regs`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KvmRegs {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rsp: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub rflags: u64,
}

/// x86 `kvm_segment`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KvmSegment {
    pub base: u64,
    pub limit: u32,
    pub selector: u16,
    pub type_: u8,
    pub present: u8,
    pub dpl: u8,
    pub db: u8,
    pub s: u8,
    pub l: u8,
    pub g: u8,
    pub avl: u8,
    pub unusable: u8,
    pub padding: u8,
}

/// x86 `kvm_dtable`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KvmDtable {
    pub base: u64,
    pub limit: u16,
    pub padding: [u16; 3],
}

/// x86 `kvm_sregs`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KvmSregs {
    pub cs: KvmSegment,
    pub ds: KvmSegment,
    pub es: KvmSegment,
    pub fs: KvmSegment,
    pub gs: KvmSegment,
    pub ss: KvmSegment,
    pub tr: KvmSegment,
    pub ldt: KvmSegment,
    pub gdt: KvmDtable,
    pub idt: KvmDtable,
    pub cr0: u64,
    pub cr2: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub cr8: u64,
    pub efer: u64,
    pub apic_base: u64,
    pub interrupt_bitmap: [u64; 4],
}

/// x86 `kvm_fpu`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KvmFpu {
    pub fpr: [[u8; 16]; 8],
    pub fcw: u16,
    pub fsw: u16,
    pub ftwx: u8,
    pub pad1: u8,
    pub last_opcode: u16,
    pub last_ip: u64,
    pub last_dp: u64,
    pub xmm: [[u8; 16]; 16],
    pub mxcsr: u32,
    pub pad2: u32,
}

/// Header of x86 `struct kvm_cpuid2` (followed by `40`-byte `kvm_cpuid_entry2` records).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KvmCpuid2Header {
    pub nent: u32,
    pub padding: u32,
}

/// x86 `struct kvm_irq_level`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KvmIrqLevel {
    pub irq: u32,
    pub level: u32,
}

/// x86 `struct kvm_pit_config`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KvmPitConfig {
    pub flags: u32,
    pub pad: [u32; 15],
}

/// `KVM_EXIT_IO` union payload.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct KvmRunIo {
    direction: u8,
    size: u8,
    port: u16,
    count: u32,
    data_offset: u64,
}

/// `KVM_EXIT_MMIO` union payload.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct KvmRunMmio {
    phys_addr: u64,
    data: [u8; 8],
    len: u32,
    is_write: u8,
}

/// `KVM_EXIT_UNKNOWN` union payload.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct KvmRunHw {
    hardware_exit_reason: u64,
}

/// `KVM_EXIT_EXCEPTION` union payload.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct KvmRunException {
    exception: u32,
    error_code: u32,
}

/// `KVM_EXIT_FAIL_ENTRY` union payload.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct KvmRunFailEntry {
    hardware_entry_failure_reason: u64,
    cpu: u32,
}

/// `KVM_EXIT_INTERNAL_ERROR` union payload.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct KvmRunInternal {
    suberror: u32,
    ndata: u32,
    data: [u64; 16],
}

#[repr(C)]
#[derive(Clone, Copy)]
union KvmRunUnion {
    hw: KvmRunHw,
    ex: KvmRunException,
    io: KvmRunIo,
    fail_entry: KvmRunFailEntry,
    mmio: KvmRunMmio,
    internal: KvmRunInternal,
    padding: [u8; 256],
}

/// KVM shared `struct kvm_run` mapping.
#[repr(C)]
struct KvmRun {
    request_interrupt_window: u8,
    immediate_exit: u8,
    padding1: [u8; 6],
    exit_reason: u32,
    ready_for_interrupt_injection: u8,
    if_flag: u8,
    flags: u16,
    cr8: u64,
    apic_base: u64,
    u: KvmRunUnion,
    kvm_valid_regs: u64,
    kvm_dirty_regs: u64,
    sync: [u8; 2048],
}

/// Decoded KVM vCPU exit events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KvmExit {
    IoIn {
        port: u16,
        size: u8,
        count: u32,
        data_offset: u64,
    },
    IoOut {
        port: u16,
        size: u8,
        count: u32,
        data: Vec<u8>,
    },
    MmioRead {
        addr: u64,
        len: u32,
    },
    MmioWrite {
        addr: u64,
        len: u32,
        data: Vec<u8>,
    },
    Hlt,
    Shutdown,
    IrqWindowOpen,
    Debug,
    FailEntry {
        reason: u64,
    },
    InternalError {
        suberror: u32,
        data: Vec<u64>,
    },
    Hypercall,
    Exception {
        exception: u32,
        error_code: u32,
    },
    Intr,
    Interrupted,
    Unknown {
        reason: u32,
        hardware_reason: u64,
    },
}

extern "C" {
    fn ioctl(fd: i32, request: u64, ...) -> i32;
    fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: i32,
        flags: i32,
        fd: i32,
        offset: i64,
    ) -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> i32;
    fn sigaction(signum: i32, act: *const KvmSigAction, oldact: *mut KvmSigAction) -> i32;
    fn pthread_self() -> u64;
    fn pthread_kill(thread: u64, sig: i32) -> i32;
}

/// Signal used to interrupt a blocked `KVM_RUN` from the runner's kicker thread (`SIGUSR1`).
pub const KVM_KICK_SIGNAL: i32 = 10;

/// Host glibc `struct sigaction` layout on x86_64 Linux.
#[repr(C)]
struct KvmSigAction {
    handler: usize,
    mask: [u64; 16],
    flags: i32,
    restorer: usize,
}

extern "C" fn kvm_noop_signal_handler(_signum: i32) {}

/// Install a no-op `SIGUSR1` handler without `SA_RESTART` so a pending signal
/// makes `KVM_RUN` return `KVM_EXIT_INTR` / `-EINTR` instead of blocking.
pub fn install_kick_signal_handler() -> Result<(), HvError> {
    let action = KvmSigAction {
        handler: kvm_noop_signal_handler as *const () as usize,
        mask: [0u64; 16],
        flags: 0,
        restorer: 0,
    };
    let rc = unsafe { sigaction(KVM_KICK_SIGNAL, &action, ptr::null_mut()) };
    if rc < 0 {
        return Err(io_error("sigaction", IoError::last_os_error()));
    }
    Ok(())
}

/// Opaque identifier for the calling thread's `pthread_t` (for [`kick_thread`]).
pub fn current_thread_id() -> u64 {
    unsafe { pthread_self() }
}

/// Deliver [`KVM_KICK_SIGNAL`] to a thread previously observed via [`current_thread_id`].
pub fn kick_thread(thread_id: u64) -> Result<(), HvError> {
    let rc = unsafe { pthread_kill(thread_id, KVM_KICK_SIGNAL) };
    if rc != 0 {
        return Err(HvError::Io(format!(
            "pthread_kill failed: {}",
            IoError::from_raw_os_error(rc)
        )));
    }
    Ok(())
}

unsafe fn ioctl_val(fd: RawFd, request: u64, arg: usize) -> i32 {
    unsafe { ioctl(fd, request, arg) }
}

unsafe fn ioctl_ptr(fd: RawFd, request: u64, arg: *const c_void) -> i32 {
    unsafe { ioctl(fd, request, arg) }
}

fn io_error(op: &str, err: IoError) -> HvError {
    HvError::Io(format!("{op} failed: {err}"))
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
        let ver = unsafe { ioctl_val(file.as_raw_fd(), KVM_GET_API_VERSION, 0) };
        if ver < 0 {
            return Err(io_error("KVM_GET_API_VERSION", IoError::last_os_error()));
        }
        if ver != KVM_API_VERSION {
            return Err(HvError::InvalidState(format!(
                "unexpected KVM API version: {ver} (expected {KVM_API_VERSION})"
            )));
        }
        Ok(Self { file })
    }

    /// Check whether a KVM capability extension is supported.
    pub fn check_extension(&self, cap: u64) -> i32 {
        unsafe { ioctl_val(self.file.as_raw_fd(), KVM_CHECK_EXTENSION, cap as usize) }
    }

    /// Query the `mmap` size required for each vCPU's `kvm_run` struct.
    pub fn vcpu_mmap_size(&self) -> Result<usize, HvError> {
        let sz = unsafe { ioctl_val(self.file.as_raw_fd(), KVM_GET_VCPU_MMAP_SIZE, 0) };
        if sz <= 0 {
            let err = IoError::last_os_error();
            return Err(HvError::Io(format!(
                "KVM_GET_VCPU_MMAP_SIZE failed: {sz} ({err})"
            )));
        }
        Ok(sz as usize)
    }

    /// Fetch the host CPU's supported CPUID table as a raw `kvm_cpuid2` blob
    /// (8-byte header followed by `40`-byte entries) ready for `KVM_SET_CPUID2`.
    pub fn get_supported_cpuid(&self) -> Result<Vec<u8>, HvError> {
        let nent = KVM_CPUID_MAX_BUFFER_ENTRIES;
        let mut buf = vec![0u8; KVM_CPUID_HEADER_SIZE + nent * KVM_CPUID_ENTRY_SIZE];
        buf[0..4].copy_from_slice(&(nent as u32).to_le_bytes());
        let rc = unsafe {
            ioctl_ptr(
                self.file.as_raw_fd(),
                KVM_GET_SUPPORTED_CPUID,
                buf.as_mut_ptr().cast::<c_void>(),
            )
        };
        if rc < 0 {
            return Err(io_error(
                "KVM_GET_SUPPORTED_CPUID",
                IoError::last_os_error(),
            ));
        }
        let actual = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
        if actual > nent {
            return Err(HvError::InvalidState(format!(
                "KVM_GET_SUPPORTED_CPUID returned {actual} entries (buffer {nent})"
            )));
        }
        buf.truncate(KVM_CPUID_HEADER_SIZE + actual * KVM_CPUID_ENTRY_SIZE);
        Ok(buf)
    }

    /// Create a new KVM virtual machine file descriptor.
    pub fn create_vm(&self) -> Result<KvmVm, HvError> {
        let mmap_size = self.vcpu_mmap_size()?;
        if mmap_size < std::mem::size_of::<KvmRun>() {
            return Err(HvError::InvalidState(format!(
                "KVM_GET_VCPU_MMAP_SIZE ({mmap_size}) is smaller than struct kvm_run ({})",
                std::mem::size_of::<KvmRun>()
            )));
        }
        let fd = unsafe { ioctl_val(self.file.as_raw_fd(), KVM_CREATE_VM, 0) };
        if fd < 0 {
            return Err(io_error("KVM_CREATE_VM", IoError::last_os_error()));
        }
        Ok(KvmVm {
            file: unsafe { File::from_raw_fd(fd) },
            mmap_size,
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
    mmap_size: usize,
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
            ioctl_ptr(
                self.file.as_raw_fd(),
                KVM_SET_USER_MEMORY_REGION,
                (region as *const KvmUserspaceMemoryRegion).cast::<c_void>(),
            )
        };
        if rc < 0 {
            return Err(io_error(
                "KVM_SET_USER_MEMORY_REGION",
                IoError::last_os_error(),
            ));
        }
        Ok(())
    }

    /// Set the host physical TSS address used by Intel VMX (required before vCPU creation).
    pub fn set_tss_addr(&self, addr: u64) -> Result<(), HvError> {
        let rc = unsafe { ioctl_val(self.file.as_raw_fd(), KVM_SET_TSS_ADDR, addr as usize) };
        if rc < 0 {
            return Err(io_error("KVM_SET_TSS_ADDR", IoError::last_os_error()));
        }
        Ok(())
    }

    /// Set the identity-map page address used for real-mode VMX guests.
    pub fn set_identity_map_addr(&self, addr: u64) -> Result<(), HvError> {
        let value = addr;
        let rc = unsafe {
            ioctl_ptr(
                self.file.as_raw_fd(),
                KVM_SET_IDENTITY_MAP_ADDR,
                (&value as *const u64).cast::<c_void>(),
            )
        };
        if rc < 0 {
            return Err(io_error(
                "KVM_SET_IDENTITY_MAP_ADDR",
                IoError::last_os_error(),
            ));
        }
        Ok(())
    }

    /// Create the in-kernel interrupt controller (IOAPIC/LAPIC/PIC on x86_64).
    pub fn create_irqchip(&self) -> Result<(), HvError> {
        let rc = unsafe { ioctl_val(self.file.as_raw_fd(), KVM_CREATE_IRQCHIP, 0) };
        if rc < 0 {
            return Err(io_error("KVM_CREATE_IRQCHIP", IoError::last_os_error()));
        }
        Ok(())
    }

    /// Assert or deassert a global system interrupt line (in-kernel IOAPIC/PIC).
    pub fn set_irq_line(&self, irq: u32, level: u32) -> Result<(), HvError> {
        let arg = KvmIrqLevel { irq, level };
        let rc = unsafe {
            ioctl_ptr(
                self.file.as_raw_fd(),
                KVM_IRQ_LINE,
                (&arg as *const KvmIrqLevel).cast::<c_void>(),
            )
        };
        if rc < 0 {
            return Err(io_error("KVM_IRQ_LINE", IoError::last_os_error()));
        }
        Ok(())
    }

    /// Create an in-kernel i8254 PIT.
    pub fn create_pit2(&self, config: &KvmPitConfig) -> Result<(), HvError> {
        let rc = unsafe {
            ioctl_ptr(
                self.file.as_raw_fd(),
                KVM_CREATE_PIT2,
                (config as *const KvmPitConfig).cast::<c_void>(),
            )
        };
        if rc < 0 {
            return Err(io_error("KVM_CREATE_PIT2", IoError::last_os_error()));
        }
        Ok(())
    }

    /// Create a new vCPU with index `vcpu_id` and map its shared `kvm_run` page.
    pub fn create_vcpu(&self, vcpu_id: u64) -> Result<KvmVcpu, HvError> {
        let fd = unsafe { ioctl_val(self.file.as_raw_fd(), KVM_CREATE_VCPU, vcpu_id as usize) };
        if fd < 0 {
            return Err(HvError::Io(format!(
                "KVM_CREATE_VCPU({vcpu_id}) failed: {}",
                IoError::last_os_error()
            )));
        }
        let file = unsafe { File::from_raw_fd(fd) };
        let raw = unsafe {
            mmap(
                ptr::null_mut(),
                self.mmap_size,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if raw.is_null() || raw as usize == usize::MAX {
            return Err(io_error("mmap(kvm_run)", IoError::last_os_error()));
        }
        Ok(KvmVcpu {
            id: vcpu_id,
            file,
            run: raw.cast::<KvmRun>(),
            run_len: self.mmap_size,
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
    run: *mut KvmRun,
    run_len: usize,
}

impl KvmVcpu {
    /// Get general-purpose registers via `KVM_GET_REGS`.
    pub fn get_kvm_regs(&self) -> Result<KvmRegs, HvError> {
        let mut regs = KvmRegs::default();
        let rc = unsafe {
            ioctl_ptr(
                self.file.as_raw_fd(),
                KVM_GET_REGS,
                &mut regs as *mut KvmRegs as *const c_void,
            )
        };
        if rc < 0 {
            return Err(io_error("KVM_GET_REGS", IoError::last_os_error()));
        }
        Ok(regs)
    }

    /// Set general-purpose registers via `KVM_SET_REGS`.
    pub fn set_kvm_regs(&self, regs: &KvmRegs) -> Result<(), HvError> {
        let rc = unsafe {
            ioctl_ptr(
                self.file.as_raw_fd(),
                KVM_SET_REGS,
                (regs as *const KvmRegs).cast::<c_void>(),
            )
        };
        if rc < 0 {
            return Err(io_error("KVM_SET_REGS", IoError::last_os_error()));
        }
        Ok(())
    }

    /// Get special registers via `KVM_GET_SREGS`.
    pub fn get_kvm_sregs(&self) -> Result<KvmSregs, HvError> {
        let mut sregs = KvmSregs::default();
        let rc = unsafe {
            ioctl_ptr(
                self.file.as_raw_fd(),
                KVM_GET_SREGS,
                &mut sregs as *mut KvmSregs as *const c_void,
            )
        };
        if rc < 0 {
            return Err(io_error("KVM_GET_SREGS", IoError::last_os_error()));
        }
        Ok(sregs)
    }

    /// Set special registers via `KVM_SET_SREGS`.
    pub fn set_kvm_sregs(&self, sregs: &KvmSregs) -> Result<(), HvError> {
        let rc = unsafe {
            ioctl_ptr(
                self.file.as_raw_fd(),
                KVM_SET_SREGS,
                (sregs as *const KvmSregs).cast::<c_void>(),
            )
        };
        if rc < 0 {
            return Err(io_error("KVM_SET_SREGS", IoError::last_os_error()));
        }
        Ok(())
    }

    /// Set x87/SSE state via `KVM_SET_FPU`.
    pub fn set_fpu(&self, fpu: &KvmFpu) -> Result<(), HvError> {
        let rc = unsafe {
            ioctl_ptr(
                self.file.as_raw_fd(),
                KVM_SET_FPU,
                (fpu as *const KvmFpu).cast::<c_void>(),
            )
        };
        if rc < 0 {
            return Err(io_error("KVM_SET_FPU", IoError::last_os_error()));
        }
        Ok(())
    }

    /// Get x87/SSE state via `KVM_GET_FPU`.
    pub fn get_fpu(&self) -> Result<KvmFpu, HvError> {
        let mut fpu = KvmFpu::default();
        let rc = unsafe {
            ioctl_ptr(
                self.file.as_raw_fd(),
                KVM_GET_FPU,
                &mut fpu as *mut KvmFpu as *const c_void,
            )
        };
        if rc < 0 {
            return Err(io_error("KVM_GET_FPU", IoError::last_os_error()));
        }
        Ok(fpu)
    }

    /// Install the CPUID table previously fetched via [`KvmSystem::get_supported_cpuid`].
    pub fn set_cpuid2(&self, cpuid: &[u8]) -> Result<(), HvError> {
        if cpuid.len() < KVM_CPUID_HEADER_SIZE {
            return Err(HvError::InvalidState(
                "CPUID blob is shorter than kvm_cpuid2 header".into(),
            ));
        }
        let nent = u32::from_le_bytes(cpuid[0..4].try_into().unwrap()) as usize;
        if cpuid.len() < KVM_CPUID_HEADER_SIZE + nent * KVM_CPUID_ENTRY_SIZE {
            return Err(HvError::InvalidState(format!(
                "CPUID blob length {} is too small for {nent} entries",
                cpuid.len()
            )));
        }
        let rc = unsafe {
            ioctl_ptr(
                self.file.as_raw_fd(),
                KVM_SET_CPUID2,
                cpuid.as_ptr().cast::<c_void>(),
            )
        };
        if rc < 0 {
            return Err(io_error("KVM_SET_CPUID2", IoError::last_os_error()));
        }
        Ok(())
    }

    /// Execute one `KVM_RUN` transition and decode the resulting exit.
    pub fn run(&mut self) -> Result<KvmExit, HvError> {
        let rc = unsafe { ioctl_val(self.file.as_raw_fd(), KVM_RUN, 0) };
        if rc < 0 {
            let err = IoError::last_os_error();
            return match err.raw_os_error() {
                Some(EINTR) | Some(EAGAIN) => Ok(KvmExit::Interrupted),
                _ => Err(HvError::Io(format!("KVM_RUN failed: {err}"))),
            };
        }
        let run = unsafe { &*self.run };
        let reason = run.exit_reason;
        match reason {
            KVM_EXIT_IO => {
                let io = unsafe { run.u.io };
                let count = io.count.max(1);
                let unit = io.size as usize;
                let total = unit.saturating_mul(count as usize);
                if io.direction == KVM_EXIT_IO_OUT {
                    let start = io.data_offset as usize;
                    let Some(end) = start.checked_add(total) else {
                        return Err(HvError::InvalidState(
                            "KVM_EXIT_IO data range overflow".into(),
                        ));
                    };
                    if end > self.run_len {
                        return Err(HvError::InvalidState(format!(
                            "KVM_EXIT_IO data range {start}..{end} exceeds kvm_run mapping {}",
                            self.run_len
                        )));
                    }
                    let data = unsafe {
                        std::slice::from_raw_parts(self.run.cast::<u8>().add(start), total)
                    }
                    .to_vec();
                    Ok(KvmExit::IoOut {
                        port: io.port,
                        size: io.size,
                        count,
                        data,
                    })
                } else {
                    Ok(KvmExit::IoIn {
                        port: io.port,
                        size: io.size,
                        count,
                        data_offset: io.data_offset,
                    })
                }
            }
            KVM_EXIT_MMIO => {
                let mmio = unsafe { run.u.mmio };
                let len = mmio.len.min(8);
                if mmio.is_write != 0 {
                    Ok(KvmExit::MmioWrite {
                        addr: mmio.phys_addr,
                        len: mmio.len,
                        data: mmio.data[..len as usize].to_vec(),
                    })
                } else {
                    Ok(KvmExit::MmioRead {
                        addr: mmio.phys_addr,
                        len: mmio.len,
                    })
                }
            }
            KVM_EXIT_HLT => Ok(KvmExit::Hlt),
            KVM_EXIT_SHUTDOWN => Ok(KvmExit::Shutdown),
            KVM_EXIT_IRQ_WINDOW_OPEN => Ok(KvmExit::IrqWindowOpen),
            KVM_EXIT_DEBUG => Ok(KvmExit::Debug),
            KVM_EXIT_HYPERCALL => Ok(KvmExit::Hypercall),
            KVM_EXIT_INTR => Ok(KvmExit::Intr),
            KVM_EXIT_FAIL_ENTRY => {
                let fail = unsafe { run.u.fail_entry };
                Ok(KvmExit::FailEntry {
                    reason: fail.hardware_entry_failure_reason,
                })
            }
            KVM_EXIT_INTERNAL_ERROR => {
                let internal = unsafe { run.u.internal };
                let n = (internal.ndata as usize).min(internal.data.len());
                Ok(KvmExit::InternalError {
                    suberror: internal.suberror,
                    data: internal.data[..n].to_vec(),
                })
            }
            KVM_EXIT_EXCEPTION => {
                let ex = unsafe { run.u.ex };
                Ok(KvmExit::Exception {
                    exception: ex.exception,
                    error_code: ex.error_code,
                })
            }
            KVM_EXIT_UNKNOWN => {
                let hw = unsafe { run.u.hw };
                Ok(KvmExit::Unknown {
                    reason,
                    hardware_reason: hw.hardware_exit_reason,
                })
            }
            other => Ok(KvmExit::Unknown {
                reason: other,
                hardware_reason: 0,
            }),
        }
    }

    /// Write bytes into the shared `kvm_run` data area for an `IoIn` exit.
    pub fn write_io_data(&mut self, data_offset: u64, data: &[u8]) -> Result<(), HvError> {
        let start = data_offset as usize;
        let Some(end) = start.checked_add(data.len()) else {
            return Err(HvError::InvalidState("KVM IO data range overflow".into()));
        };
        if end > self.run_len {
            return Err(HvError::InvalidState(format!(
                "KVM IO data range {start}..{end} exceeds kvm_run mapping {}",
                self.run_len
            )));
        }
        unsafe {
            ptr::copy_nonoverlapping(data.as_ptr(), self.run.cast::<u8>().add(start), data.len());
        }
        Ok(())
    }

    /// Write result bytes into `kvm_run.mmio.data` for an `MmioRead` exit.
    pub fn complete_mmio_read(&mut self, data: &[u8]) -> Result<(), HvError> {
        if data.len() > 8 {
            return Err(HvError::InvalidState(format!(
                "KVM MMIO read completion of {} bytes exceeds 8-byte slot",
                data.len()
            )));
        }
        let run = unsafe { &mut *self.run };
        let mmio = unsafe { &mut run.u.mmio };
        mmio.data = [0u8; 8];
        mmio.data[..data.len()].copy_from_slice(data);
        Ok(())
    }

    /// Execute one `KVM_RUN` transition without decoding the exit.
    pub fn run_raw(&self) -> Result<(), HvError> {
        let rc = unsafe { ioctl_val(self.file.as_raw_fd(), KVM_RUN, 0) };
        if rc < 0 {
            return Err(io_error("KVM_RUN", IoError::last_os_error()));
        }
        Ok(())
    }

    pub fn raw_fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }
}

impl Drop for KvmVcpu {
    fn drop(&mut self) {
        if !self.run.is_null() && self.run_len > 0 {
            unsafe {
                let _ = munmap(self.run.cast::<c_void>(), self.run_len);
            }
            self.run = ptr::null_mut();
            self.run_len = 0;
        }
    }
}

impl X86Vcpu for KvmVcpu {
    fn id(&self) -> u32 {
        self.id as u32
    }

    fn get_regs(&self) -> Result<VcpuRegsX86, HvError> {
        let r = self.get_kvm_regs()?;
        Ok(VcpuRegsX86 {
            rax: r.rax,
            rbx: r.rbx,
            rcx: r.rcx,
            rdx: r.rdx,
            rsi: r.rsi,
            rdi: r.rdi,
            rsp: r.rsp,
            rbp: r.rbp,
            rip: r.rip,
            rflags: r.rflags,
        })
    }

    fn set_regs(&mut self, regs: &VcpuRegsX86) -> Result<(), HvError> {
        let mut r = self.get_kvm_regs()?;
        r.rax = regs.rax;
        r.rbx = regs.rbx;
        r.rcx = regs.rcx;
        r.rdx = regs.rdx;
        r.rsi = regs.rsi;
        r.rdi = regs.rdi;
        r.rsp = regs.rsp;
        r.rbp = regs.rbp;
        r.rip = regs.rip;
        r.rflags = regs.rflags;
        self.set_kvm_regs(&r)
    }

    fn run_once(&mut self) -> Result<VcpuExit, HvError> {
        Ok(match self.run()? {
            KvmExit::IoIn { port, size, .. } => VcpuExit::IoIn { port, size },
            KvmExit::IoOut { port, data, .. } => VcpuExit::IoOut { port, data },
            KvmExit::MmioRead { addr, len } => VcpuExit::MmioRead {
                addr,
                size: len.min(u8::MAX as u32) as u8,
            },
            KvmExit::MmioWrite { addr, data, .. } => VcpuExit::MmioWrite { addr, data },
            KvmExit::Hlt => VcpuExit::Hlt,
            KvmExit::Shutdown => VcpuExit::Shutdown,
            KvmExit::Debug => VcpuExit::Debug,
            KvmExit::Intr | KvmExit::Interrupted => VcpuExit::Unknown(u32::MAX - 1),
            KvmExit::Unknown { reason, .. } => VcpuExit::Unknown(reason),
            KvmExit::IrqWindowOpen
            | KvmExit::Hypercall
            | KvmExit::FailEntry { .. }
            | KvmExit::InternalError { .. }
            | KvmExit::Exception { .. } => VcpuExit::Unknown(u32::MAX),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kvm_ioctl_constants_match_linux_headers() {
        assert_eq!(KVM_GET_API_VERSION, 0xAE00);
        assert_eq!(KVM_CREATE_VM, 0xAE01);
        assert_eq!(KVM_CHECK_EXTENSION, 0xAE03);
        assert_eq!(KVM_GET_VCPU_MMAP_SIZE, 0xAE04);
        assert_eq!(KVM_CREATE_VCPU, 0xAE41);
        assert_eq!(KVM_SET_USER_MEMORY_REGION, 0x4020_AE46);
        assert_eq!(KVM_CREATE_IRQCHIP, 0xAE60);
        assert_eq!(KVM_RUN, 0xAE80);
        assert_eq!(KVM_GET_REGS, 0x8090_AE81);
        assert_eq!(KVM_SET_REGS, 0x4090_AE82);
        assert_eq!(KVM_GET_SREGS, 0x8138_AE83);
        assert_eq!(KVM_SET_SREGS, 0x4138_AE84);
        assert_eq!(KVM_GET_FPU, 0x81A0_AE8C);
        assert_eq!(KVM_SET_FPU, 0x41A0_AE8D);
        assert_eq!(KVM_SET_CPUID2, 0x4008_AE90);
        assert_eq!(KVM_GET_SUPPORTED_CPUID, 0xC008_AE05);
        assert_eq!(KVM_IRQ_LINE, 0x4008_AE61);
        assert_eq!(KVM_SET_TSS_ADDR, 0xAE47);
        assert_eq!(KVM_SET_IDENTITY_MAP_ADDR, 0x4008_AE48);
        assert_eq!(KVM_CREATE_PIT2, 0x4040_AE77);
    }

    #[test]
    fn kvm_struct_layouts_match_linux_headers() {
        assert_eq!(std::mem::size_of::<KvmUserspaceMemoryRegion>(), 32);
        assert_eq!(std::mem::size_of::<KvmRegs>(), 144);
        assert_eq!(std::mem::size_of::<KvmSegment>(), 24);
        assert_eq!(std::mem::size_of::<KvmDtable>(), 16);
        assert_eq!(std::mem::size_of::<KvmSregs>(), 312);
        assert_eq!(std::mem::size_of::<KvmFpu>(), 416);
        assert_eq!(std::mem::size_of::<KvmIrqLevel>(), 8);
        assert_eq!(std::mem::size_of::<KvmPitConfig>(), 64);
        assert_eq!(std::mem::size_of::<KvmCpuid2Header>(), 8);
        assert_eq!(std::mem::size_of::<KvmRun>(), 2352);
    }
}
