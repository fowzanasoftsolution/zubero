//! Real Windows Hypervisor Platform (`WinHvPlatform.dll`) backend for Zubero.
//!
//! Loads `WinHvPlatform.dll` dynamically via `kernel32` so the binary starts
//! cleanly even on Windows systems without WHPX enabled.

#![cfg(target_os = "windows")]

use crate::HvError;
use std::ffi::c_void;
use std::mem;
use std::ptr;

type HModule = *mut c_void;
type FarProc = *mut c_void;
type HResult = i32;
type WhvPartitionHandle = *mut c_void;

const WHV_CAPABILITY_CODE_HYPERVISOR_PRESENT: u32 = 0x0000_0000;
const WHV_PARTITION_PROPERTY_CODE_EXTENDED_VM_EXITS: u32 = 0x0000_0001;
const WHV_PARTITION_PROPERTY_CODE_LOCAL_APIC_EMULATION_MODE: u32 = 0x0000_1005;
const WHV_PARTITION_PROPERTY_CODE_PROCESSOR_COUNT: u32 = 0x0000_1FFF;

/// `WHV_EXTENDED_VM_EXITS::X64MsrExit` bit.
pub const WHV_EXTENDED_VM_EXIT_X64_MSR: u64 = 1 << 2;
/// `WHV_X64_LOCAL_APIC_EMULATION_MODE::WHvX64LocalApicEmulationModeXApic`.
pub const WHV_X64_LOCAL_APIC_EMULATION_MODE_XAPIC: u32 = 1;

/// Fixed interrupt control block passed to `WHvRequestInterrupt`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct WhvInterruptControl {
    /// Lower bits: `InterruptType` (0 = Fixed), `DestinationMode` (0 = Physical), `TriggerMode` (0 = Edge).
    pub flags: u64,
    pub destination: u32,
    pub vector: u32,
}

const WHV_MAP_GPA_RANGE_FLAG_READ: u32 = 1;
const WHV_MAP_GPA_RANGE_FLAG_WRITE: u32 = 2;
const WHV_MAP_GPA_RANGE_FLAG_EXECUTE: u32 = 4;

// WHV_REGISTER_NAME values (from WinHvPlatformDefs.h)
pub const WHV_X64_REGISTER_RAX: u32 = 0x0000_0000;
pub const WHV_X64_REGISTER_RCX: u32 = 0x0000_0001;
pub const WHV_X64_REGISTER_RDX: u32 = 0x0000_0002;
pub const WHV_X64_REGISTER_RBX: u32 = 0x0000_0003;
pub const WHV_X64_REGISTER_RSP: u32 = 0x0000_0004;
pub const WHV_X64_REGISTER_RBP: u32 = 0x0000_0005;
pub const WHV_X64_REGISTER_RSI: u32 = 0x0000_0006;
pub const WHV_X64_REGISTER_RDI: u32 = 0x0000_0007;
pub const WHV_X64_REGISTER_RIP: u32 = 0x0000_0010;
pub const WHV_X64_REGISTER_RFLAGS: u32 = 0x0000_0011;
pub const WHV_X64_REGISTER_ES: u32 = 0x0000_0012;
pub const WHV_X64_REGISTER_CS: u32 = 0x0000_0013;
pub const WHV_X64_REGISTER_SS: u32 = 0x0000_0014;
pub const WHV_X64_REGISTER_DS: u32 = 0x0000_0015;
pub const WHV_X64_REGISTER_FS: u32 = 0x0000_0016;
pub const WHV_X64_REGISTER_GS: u32 = 0x0000_0017;
pub const WHV_X64_REGISTER_GDTR: u32 = 0x0000_001B;
pub const WHV_X64_REGISTER_CR0: u32 = 0x0000_001C;
pub const WHV_X64_REGISTER_CR3: u32 = 0x0000_001E;
pub const WHV_X64_REGISTER_CR4: u32 = 0x0000_001F;
pub const WHV_X64_REGISTER_EFER: u32 = 0x0000_2001;

// WHV_RUN_VP_EXIT_REASON values
pub const WHV_RUN_VP_EXIT_REASON_MEMORY_ACCESS: u32 = 0x0000_0001;
pub const WHV_RUN_VP_EXIT_REASON_X64_IO_PORT_ACCESS: u32 = 0x0000_0002;
pub const WHV_RUN_VP_EXIT_REASON_X64_HLT: u32 = 0x0000_0008;
pub const WHV_RUN_VP_EXIT_REASON_CANCELED: u32 = 0x0000_2001;

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryA(name: *const u8) -> HModule;
    fn GetProcAddress(module: HModule, name: *const u8) -> FarProc;
}

type FnWhvGetCapability = unsafe extern "system" fn(
    capability_code: u32,
    capability_buffer: *mut c_void,
    capability_buffer_size_in_bytes: u32,
    written_size_in_bytes: *mut u32,
) -> HResult;
type FnWhvCreatePartition =
    unsafe extern "system" fn(partition: *mut WhvPartitionHandle) -> HResult;
type FnWhvDeletePartition = unsafe extern "system" fn(partition: WhvPartitionHandle) -> HResult;
type FnWhvSetPartitionProperty = unsafe extern "system" fn(
    partition: WhvPartitionHandle,
    property_code: u32,
    property_buffer: *const c_void,
    property_buffer_size_in_bytes: u32,
) -> HResult;
type FnWhvSetupPartition = unsafe extern "system" fn(partition: WhvPartitionHandle) -> HResult;
type FnWhvMapGpaRange = unsafe extern "system" fn(
    partition: WhvPartitionHandle,
    source_address: *const c_void,
    guest_address: u64,
    size_in_bytes: u64,
    flags: u32,
) -> HResult;
type FnWhvCreateVirtualProcessor =
    unsafe extern "system" fn(partition: WhvPartitionHandle, vp_index: u32, flags: u32) -> HResult;
type FnWhvGetVirtualProcessorRegisters = unsafe extern "system" fn(
    partition: WhvPartitionHandle,
    vp_index: u32,
    register_names: *const u32,
    register_count: u32,
    register_values: *mut WhvRegisterValue,
) -> HResult;
type FnWhvSetVirtualProcessorRegisters = unsafe extern "system" fn(
    partition: WhvPartitionHandle,
    vp_index: u32,
    register_names: *const u32,
    register_count: u32,
    register_values: *const WhvRegisterValue,
) -> HResult;
type FnWhvRunVirtualProcessor = unsafe extern "system" fn(
    partition: WhvPartitionHandle,
    vp_index: u32,
    exit_context: *mut WhvRunVpExitContext,
    exit_context_size_in_bytes: u32,
) -> HResult;
type FnWhvRequestInterrupt = unsafe extern "system" fn(
    partition: WhvPartitionHandle,
    interrupt: *const WhvInterruptControl,
    interrupt_control_size: u32,
) -> HResult;
type FnWhvCancelRunVirtualProcessor =
    unsafe extern "system" fn(partition: WhvPartitionHandle, vp_index: u32, flags: u32) -> HResult;
type FnWhvTranslateGva = unsafe extern "system" fn(
    partition: WhvPartitionHandle,
    vp_index: u32,
    gva: u64,
    translate_flags: u32,
    result: *mut WhvTranslateGvaResult,
    gpa: *mut u64,
) -> HResult;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct WhvTranslateGvaResult {
    pub result_code: i32,
    pub reserved: u32,
}

#[repr(C, align(16))]
#[derive(Debug, Clone, Copy)]
pub struct WhvRegisterValue {
    pub raw: [u8; 16],
}

impl WhvRegisterValue {
    pub fn u64(val: u64) -> Self {
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&val.to_le_bytes());
        Self { raw }
    }

    /// Encode an x86 segment register (`Base`, `Limit`, `Selector`, `Attributes`).
    pub fn segment(base: u64, limit: u32, selector: u16, attributes: u16) -> Self {
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&base.to_le_bytes());
        raw[8..12].copy_from_slice(&limit.to_le_bytes());
        raw[12..14].copy_from_slice(&selector.to_le_bytes());
        raw[14..16].copy_from_slice(&attributes.to_le_bytes());
        Self { raw }
    }

    /// Encode an x86 descriptor table register (`GDTR` / `IDTR`: `Pad[6]`, `Limit[2]`, `Base[8]`).
    pub fn table(limit: u16, base: u64) -> Self {
        let mut raw = [0u8; 16];
        raw[6..8].copy_from_slice(&limit.to_le_bytes());
        raw[8..16].copy_from_slice(&base.to_le_bytes());
        Self { raw }
    }
}

/// Raw WHPX exit context buffer (sized >= `sizeof(WHV_RUN_VP_EXIT_CONTEXT)` = 224 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct WhvRunVpExitContext {
    pub exit_reason: u32,
    pub reserved: u32,
    pub vp_context: [u8; 40],
    pub union_bytes: [u8; 176],
}

impl Default for WhvRunVpExitContext {
    fn default() -> Self {
        Self {
            exit_reason: 0,
            reserved: 0,
            vp_context: [0u8; 40],
            union_bytes: [0u8; 176],
        }
    }
}

impl WhvRunVpExitContext {
    /// Extract instruction length (bits 0..4 of byte 2 in `WHV_VP_EXIT_CONTEXT`).
    pub fn instruction_length(&self) -> u64 {
        (self.vp_context[2] & 0x0F) as u64
    }

    /// Extract current guest RIP (bytes 24..32 of `WHV_VP_EXIT_CONTEXT`).
    pub fn rip(&self) -> u64 {
        u64::from_le_bytes(self.vp_context[24..32].try_into().unwrap())
    }

    /// For `X64IoPortAccess`, return `(is_write, access_size, port, rax)`.
    pub fn io_port_access(&self) -> (bool, u8, u16, u64) {
        let access_info = self.union_bytes[20];
        let is_write = (access_info & 1) != 0;
        let access_size = (access_info >> 1) & 0x07;
        let port = u16::from_le_bytes(self.union_bytes[24..26].try_into().unwrap());
        let rax = u64::from_le_bytes(self.union_bytes[32..40].try_into().unwrap());
        (is_write, access_size, port, rax)
    }

    /// For `MemoryAccess`, return `(gpa, gva)`.
    pub fn memory_access_addrs(&self) -> (u64, u64) {
        let gpa = u64::from_le_bytes(self.union_bytes[24..32].try_into().unwrap());
        let gva = u64::from_le_bytes(self.union_bytes[32..40].try_into().unwrap());
        (gpa, gva)
    }

    /// For `MemoryAccess`, return true if access is a write (`AccessType == 1`).
    pub fn memory_access_is_write(&self) -> bool {
        (self.union_bytes[20] & 0x03) == 1
    }

    /// For `MemoryAccess`, return the raw prefetched instruction bytes.
    pub fn memory_access_instr(&self) -> &[u8] {
        let count = (self.union_bytes[0] as usize).min(16);
        &self.union_bytes[4..4 + count]
    }
}

/// Dynamically loaded WHPX function table.
#[derive(Debug)]
struct WhpxApi {
    get_capability: FnWhvGetCapability,
    create_partition: FnWhvCreatePartition,
    delete_partition: FnWhvDeletePartition,
    set_partition_property: FnWhvSetPartitionProperty,
    setup_partition: FnWhvSetupPartition,
    map_gpa_range: FnWhvMapGpaRange,
    create_vp: FnWhvCreateVirtualProcessor,
    get_vp_regs: FnWhvGetVirtualProcessorRegisters,
    set_vp_regs: FnWhvSetVirtualProcessorRegisters,
    run_vp: FnWhvRunVirtualProcessor,
    request_interrupt: Option<FnWhvRequestInterrupt>,
    cancel_vp: Option<FnWhvCancelRunVirtualProcessor>,
    translate_gva: Option<FnWhvTranslateGva>,
}

unsafe fn sym<T: Copy>(module: HModule, name: &'static [u8]) -> Result<T, HvError> {
    let p = unsafe { GetProcAddress(module, name.as_ptr()) };
    if p.is_null() {
        let s = String::from_utf8_lossy(&name[..name.len().saturating_sub(1)]);
        return Err(HvError::Unavailable(format!("missing WHPX symbol: {s}")));
    }
    Ok(unsafe { mem::transmute_copy(&p) })
}

impl WhpxApi {
    fn load() -> Result<Self, HvError> {
        let module = unsafe { LoadLibraryA(c"WinHvPlatform.dll".as_ptr().cast::<u8>()) };
        if module.is_null() {
            return Err(HvError::Unavailable(
                "WinHvPlatform.dll failed to load".into(),
            ));
        }
        unsafe {
            Ok(Self {
                get_capability: sym(module, b"WHvGetCapability\0")?,
                create_partition: sym(module, b"WHvCreatePartition\0")?,
                delete_partition: sym(module, b"WHvDeletePartition\0")?,
                set_partition_property: sym(module, b"WHvSetPartitionProperty\0")?,
                setup_partition: sym(module, b"WHvSetupPartition\0")?,
                map_gpa_range: sym(module, b"WHvMapGpaRange\0")?,
                create_vp: sym(module, b"WHvCreateVirtualProcessor\0")?,
                get_vp_regs: sym(module, b"WHvGetVirtualProcessorRegisters\0")?,
                set_vp_regs: sym(module, b"WHvSetVirtualProcessorRegisters\0")?,
                run_vp: sym(module, b"WHvRunVirtualProcessor\0")?,
                request_interrupt: sym(module, b"WHvRequestInterrupt\0").ok(),
                cancel_vp: sym(module, b"WHvCancelRunVirtualProcessor\0").ok(),
                translate_gva: sym(module, b"WHvTranslateGva\0").ok(),
            })
        }
    }
}

/// Probe whether Windows Hypervisor Platform reports a present hypervisor.
pub fn is_hypervisor_present() -> Result<bool, HvError> {
    let api = WhpxApi::load()?;
    let mut present: u32 = 0;
    let mut written: u32 = 0;
    let hr = unsafe {
        (api.get_capability)(
            WHV_CAPABILITY_CODE_HYPERVISOR_PRESENT,
            (&mut present as *mut u32).cast::<c_void>(),
            mem::size_of::<u32>() as u32,
            &mut written,
        )
    };
    if hr < 0 {
        return Err(HvError::Io(format!(
            "WHvGetCapability failed: HRESULT {hr:#010x}"
        )));
    }
    Ok(present != 0)
}

/// Live Windows WHPX VM partition.
#[derive(Debug)]
pub struct WhpxPartition {
    api: WhpxApi,
    handle: WhvPartitionHandle,
}

// Per WHPX docs, WHvRequestInterrupt and WHvCancelRunVirtualProcessor are thread-safe
// while WHvRunVirtualProcessor executes on another thread.
unsafe impl Send for WhpxPartition {}
unsafe impl Sync for WhpxPartition {}

impl WhpxPartition {
    /// Create and initialize a WHPX partition with `vcpu_count` virtual processors.
    pub fn new(vcpu_count: u32) -> Result<Self, HvError> {
        Self::with_options(vcpu_count, false)
    }

    /// Create and initialize a WHPX partition, optionally enabling in-kernel xAPIC emulation.
    pub fn with_options(vcpu_count: u32, enable_xapic: bool) -> Result<Self, HvError> {
        let api = WhpxApi::load()?;
        let mut handle: WhvPartitionHandle = ptr::null_mut();
        let hr = unsafe { (api.create_partition)(&mut handle) };
        if hr < 0 {
            return Err(HvError::Io(format!(
                "WHvCreatePartition failed: {hr:#010x}"
            )));
        }
        let part = Self { api, handle };
        let hr = unsafe {
            (part.api.set_partition_property)(
                part.handle,
                WHV_PARTITION_PROPERTY_CODE_PROCESSOR_COUNT,
                (&vcpu_count as *const u32).cast::<c_void>(),
                mem::size_of::<u32>() as u32,
            )
        };
        if hr < 0 {
            return Err(HvError::Io(format!(
                "WHvSetPartitionProperty failed: {hr:#010x}"
            )));
        }
        if enable_xapic {
            let mode = WHV_X64_LOCAL_APIC_EMULATION_MODE_XAPIC;
            let hr = unsafe {
                (part.api.set_partition_property)(
                    part.handle,
                    WHV_PARTITION_PROPERTY_CODE_LOCAL_APIC_EMULATION_MODE,
                    (&mode as *const u32).cast::<c_void>(),
                    mem::size_of::<u32>() as u32,
                )
            };
            if hr < 0 {
                return Err(HvError::Io(format!(
                    "WHvSetPartitionProperty(xAPIC) failed: {hr:#010x}"
                )));
            }
        }
        let hr = unsafe { (part.api.setup_partition)(part.handle) };
        if hr < 0 {
            return Err(HvError::Io(format!("WHvSetupPartition failed: {hr:#010x}")));
        }
        for i in 0..vcpu_count {
            let hr = unsafe { (part.api.create_vp)(part.handle, i, 0) };
            if hr < 0 {
                return Err(HvError::Io(format!(
                    "WHvCreateVirtualProcessor({i}) failed: {hr:#010x}"
                )));
            }
        }
        Ok(part)
    }

    /// Map a host memory slice into guest physical address space (RWX).
    pub fn map_guest_ram(
        &self,
        host_ptr: *const u8,
        guest_addr: u64,
        size: u64,
    ) -> Result<(), HvError> {
        let flags = WHV_MAP_GPA_RANGE_FLAG_READ
            | WHV_MAP_GPA_RANGE_FLAG_WRITE
            | WHV_MAP_GPA_RANGE_FLAG_EXECUTE;
        let hr = unsafe {
            (self.api.map_gpa_range)(
                self.handle,
                host_ptr.cast::<c_void>(),
                guest_addr,
                size,
                flags,
            )
        };
        if hr < 0 {
            return Err(HvError::Io(format!("WHvMapGpaRange failed: {hr:#010x}")));
        }
        Ok(())
    }

    /// Read one or more vCPU registers.
    pub fn get_registers(
        &self,
        vp_index: u32,
        names: &[u32],
    ) -> Result<Vec<WhvRegisterValue>, HvError> {
        let mut values = vec![WhvRegisterValue::u64(0); names.len()];
        let hr = unsafe {
            (self.api.get_vp_regs)(
                self.handle,
                vp_index,
                names.as_ptr(),
                names.len() as u32,
                values.as_mut_ptr(),
            )
        };
        if hr < 0 {
            return Err(HvError::Io(format!(
                "WHvGetVirtualProcessorRegisters failed: {hr:#010x}"
            )));
        }
        Ok(values)
    }

    /// Translate a guest virtual address using the current vCPU page tables.
    /// Returns `None` if the WHPX API is unavailable or translation fails.
    pub fn translate_gva(&self, vp_index: u32, gva: u64, flags: u32) -> Option<u64> {
        let f = self.api.translate_gva?;
        let mut result = WhvTranslateGvaResult::default();
        let mut gpa = 0u64;
        let hr = unsafe {
            (f)(
                self.handle,
                vp_index,
                gva,
                flags,
                &mut result as *mut WhvTranslateGvaResult,
                &mut gpa as *mut u64,
            )
        };
        if hr >= 0 && result.result_code == 0 {
            Some(gpa)
        } else {
            None
        }
    }

    /// Set one or more vCPU registers.
    pub fn set_registers(
        &self,
        vp_index: u32,
        names: &[u32],
        values: &[WhvRegisterValue],
    ) -> Result<(), HvError> {
        if names.len() != values.len() {
            return Err(HvError::InvalidState(
                "register names/values length mismatch".into(),
            ));
        }
        let hr = unsafe {
            (self.api.set_vp_regs)(
                self.handle,
                vp_index,
                names.as_ptr(),
                names.len() as u32,
                values.as_ptr(),
            )
        };
        if hr < 0 {
            return Err(HvError::Io(format!(
                "WHvSetVirtualProcessorRegisters failed: {hr:#010x}"
            )));
        }
        Ok(())
    }

    /// Run a virtual processor until the next hypervisor exit.
    pub fn run_vp(&self, vp_index: u32) -> Result<WhvRunVpExitContext, HvError> {
        let mut ctx = WhvRunVpExitContext::default();
        let hr = unsafe {
            (self.api.run_vp)(
                self.handle,
                vp_index,
                &mut ctx,
                mem::size_of::<WhvRunVpExitContext>() as u32,
            )
        };
        if hr < 0 {
            return Err(HvError::Io(format!(
                "WHvRunVirtualProcessor failed: {hr:#010x}"
            )));
        }
        Ok(ctx)
    }

    /// Inject a fixed edge-triggered interrupt vector into `dest_apic_id` (requires xAPIC enabled).
    pub fn request_interrupt(&self, dest_apic_id: u32, vector: u32) -> Result<(), HvError> {
        let Some(func) = self.api.request_interrupt else {
            return Err(HvError::Unavailable(
                "WHvRequestInterrupt unavailable".into(),
            ));
        };
        let ctrl = WhvInterruptControl {
            flags: 0,
            destination: dest_apic_id,
            vector,
        };
        let hr = unsafe {
            func(
                self.handle,
                &ctrl,
                mem::size_of::<WhvInterruptControl>() as u32,
            )
        };
        if hr < 0 {
            return Err(HvError::Io(format!(
                "WHvRequestInterrupt failed: {hr:#010x}"
            )));
        }
        Ok(())
    }

    /// Cancel a blocked `WHvRunVirtualProcessor` call from another thread.
    pub fn cancel_vp(&self, vp_index: u32) -> Result<(), HvError> {
        let Some(func) = self.api.cancel_vp else {
            return Err(HvError::Unavailable(
                "WHvCancelRunVirtualProcessor unavailable".into(),
            ));
        };
        let hr = unsafe { func(self.handle, vp_index, 0) };
        if hr < 0 {
            return Err(HvError::Io(format!(
                "WHvCancelRunVirtualProcessor failed: {hr:#010x}"
            )));
        }
        Ok(())
    }

    /// Enable extended VM exit bitmap flags (e.g., `WHV_EXTENDED_VM_EXIT_X64_MSR`).
    pub fn set_extended_vm_exits(&self, mask: u64) -> Result<(), HvError> {
        let hr = unsafe {
            (self.api.set_partition_property)(
                self.handle,
                WHV_PARTITION_PROPERTY_CODE_EXTENDED_VM_EXITS,
                (&mask as *const u64).cast::<c_void>(),
                mem::size_of::<u64>() as u32,
            )
        };
        if hr < 0 {
            return Err(HvError::Io(format!(
                "WHvSetPartitionProperty(ExtendedVmExits) failed: {hr:#010x}"
            )));
        }
        Ok(())
    }
}

impl Drop for WhpxPartition {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                let _ = (self.api.delete_partition)(self.handle);
            }
        }
    }
}
