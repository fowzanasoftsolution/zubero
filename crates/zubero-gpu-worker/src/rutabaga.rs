//! Dynamic FFI bindings for crosvm's `rutabaga_gfx_ffi` C ABI.
//!
//! `zubero-gpu-worker` stays dependency-free by loading the native
//! `rutabaga_gfx_ffi` shared library at runtime (`rutabaga_gfx_ffi.dll` on
//! Windows, `librutabaga_gfx_ffi.so` on Linux, `librutabaga_gfx_ffi.dylib` on
//! macOS). The library links `rutabaga_gfx` and `virglrenderer` and exposes the
//! C entry points declared in `rutabaga_gfx_ffi.h`.
//!
//! When the shared library or a Vulkan driver is unavailable, [`RutabagaRuntime::initialize`]
//! returns a [`RutabagaError`] so `zubero-gpu-worker` can fall back to its pure-Rust
//! `Software2d` scanout backend.

use std::ffi::{CStr, CString};
use std::fmt;
use std::marker::PhantomData;
use std::os::raw::{c_char, c_void};
use std::path::Path;
use std::ptr;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::GpuBackend;

/// Environment variable overriding the `rutabaga_gfx_ffi` shared library path.
pub const RUTABAGA_ENV_LIBRARY: &str = "ZUBERO_RUTABAGA_LIB";
/// Environment variable selecting a Lavapipe Vulkan ICD JSON when `--backend lavapipe` is used.
pub const RUTABAGA_ENV_LAVAPIPE_ICD: &str = "ZUBERO_LAVAPIPE_ICD";

/// Rutabaga capsets (from `rutabaga_gfx_ffi.h`).
pub const RUTABAGA_CAPSET_VIRGL: u32 = 1;
pub const RUTABAGA_CAPSET_VIRGL2: u32 = 2;
pub const RUTABAGA_CAPSET_GFXSTREAM_VULKAN: u32 = 3;
pub const RUTABAGA_CAPSET_VENUS: u32 = 4;
pub const RUTABAGA_CAPSET_CROSS_DOMAIN: u32 = 5;
pub const RUTABAGA_CAPSET_DRM: u32 = 6;
pub const RUTABAGA_CAPSET_GFXSTREAM_MAGMA: u32 = 7;
pub const RUTABAGA_CAPSET_GFXSTREAM_GLES: u32 = 8;
pub const RUTABAGA_CAPSET_GFXSTREAM_COMPOSER: u32 = 9;

/// Blob memory types and flags.
pub const RUTABAGA_BLOB_MEM_GUEST: u32 = 1;
pub const RUTABAGA_BLOB_MEM_HOST3D: u32 = 2;
pub const RUTABAGA_BLOB_MEM_HOST3D_GUEST: u32 = 3;
pub const RUTABAGA_BLOB_FLAG_USE_MAPPABLE: u32 = 1;
pub const RUTABAGA_BLOB_FLAG_USE_SHAREABLE: u32 = 2;
pub const RUTABAGA_BLOB_FLAG_USE_CROSS_DEVICE: u32 = 4;

/// Mapped memory caching flags.
pub const RUTABAGA_MAP_CACHE_MASK: u32 = 0x0f;
pub const RUTABAGA_MAP_CACHE_CACHED: u32 = 0x01;
pub const RUTABAGA_MAP_CACHE_UNCACHED: u32 = 0x02;
pub const RUTABAGA_MAP_CACHE_WC: u32 = 0x03;

/// Native handle types.
pub const RUTABAGA_MEM_HANDLE_TYPE_OPAQUE_FD: u32 = 0x1;
pub const RUTABAGA_MEM_HANDLE_TYPE_DMABUF: u32 = 0x2;
pub const RUTABAGA_MEM_HANDLE_TYPE_OPAQUE_WIN32: u32 = 0x3;
pub const RUTABAGA_MEM_HANDLE_TYPE_SHM: u32 = 0x4;
pub const RUTABAGA_MEM_HANDLE_TYPE_ZIRCON: u32 = 0x5;
pub const RUTABAGA_FENCE_HANDLE_TYPE_OPAQUE_FD: u32 = 0x6;
pub const RUTABAGA_FENCE_HANDLE_TYPE_SYNC_FD: u32 = 0x7;
pub const RUTABAGA_FENCE_HANDLE_TYPE_OPAQUE_WIN32: u32 = 0x8;
pub const RUTABAGA_FENCE_HANDLE_TYPE_ZIRCON: u32 = 0x9;

/// WSI mode: surfaceless rendering (required for headless worker operation).
pub const RUTABAGA_WSI_SURFACELESS: u64 = 0x1;

/// Default capset string for Venus/Lavapipe.
pub const DEFAULT_VENUS_CAPSETS: &str = "virgl:virgl2:venus";
/// Default capset string for the optional gfxstream backend.
pub const DEFAULT_GFXSTREAM_CAPSETS: &str = "gfxstream-vulkan:gfxstream-gles:gfxstream-composer";

/// `struct rutabaga_create_blob`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RutabagaCreateBlob {
    pub blob_mem: u32,
    pub blob_flags: u32,
    pub blob_id: u64,
    pub size: u64,
}

/// `struct rutabaga_create_3d`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RutabagaCreate3d {
    pub target: u32,
    pub format: u32,
    pub bind: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub array_size: u32,
    pub last_level: u32,
    pub nr_samples: u32,
    pub flags: u32,
}

/// `struct rutabaga_transfer`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RutabagaTransfer {
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub w: u32,
    pub h: u32,
    pub d: u32,
    pub level: u32,
    pub stride: u32,
    pub layer_stride: u32,
    pub offset: u64,
}

/// `struct iovec` as consumed by `rutabaga_gfx_ffi`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RutabagaIovec {
    pub iov_base: *mut c_void,
    pub iov_len: usize,
}

/// `struct rutabaga_iovecs`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RutabagaIovecs {
    pub iovecs: *mut RutabagaIovec,
    pub num_iovecs: usize,
}

/// `struct rutabaga_handle`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RutabagaHandle {
    pub os_handle: i64,
    pub handle_type: u32,
}

/// `struct rutabaga_mapping`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RutabagaMapping {
    pub ptr: *mut c_void,
    pub size: u64,
}

/// `struct rutabaga_command`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RutabagaCommand {
    pub ctx_id: u32,
    pub cmd_size: u32,
    pub cmd: *mut u8,
    pub num_in_fences: u32,
    pub fence_ids: *mut u64,
}

/// `struct rutabaga_channel`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RutabagaChannel {
    pub channel_name: *const c_char,
    pub channel_type: u32,
}

/// `struct rutabaga_channels`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RutabagaChannels {
    pub channels: *const RutabagaChannel,
    pub num_channels: usize,
}

/// `struct rutabaga_fence`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RutabagaFence {
    pub flags: u32,
    pub fence_id: u64,
    pub ctx_id: u32,
    pub ring_idx: u32,
}

/// `struct rutabaga_debug`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RutabagaDebug {
    pub debug_type: u32,
    pub message: *const c_char,
}

/// `rutabaga_fence_callback`.
pub type RutabagaFenceCallback = extern "C" fn(u64, *const RutabagaFence);
/// `rutabaga_debug_callback`.
pub type RutabagaDebugCallback = extern "C" fn(u64, *const RutabagaDebug);

/// `struct rutabaga_builder`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RutabagaBuilder {
    pub user_data: u64,
    pub capset_mask: u64,
    pub wsi: u64,
    pub fence_cb: Option<RutabagaFenceCallback>,
    pub debug_cb: Option<RutabagaDebugCallback>,
    pub channels: *const RutabagaChannels,
}

/// Description of one capset exposed by the initialized rutabaga instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RutabagaCapset {
    pub id: u32,
    pub version: u32,
    pub size: u32,
}

impl RutabagaCapset {
    /// Human-readable capset name when it is a known rutabaga capset.
    pub fn name(&self) -> &'static str {
        capset_name(self.id)
    }
}

fn capset_name(id: u32) -> &'static str {
    match id {
        RUTABAGA_CAPSET_VIRGL => "virgl",
        RUTABAGA_CAPSET_VIRGL2 => "virgl2",
        RUTABAGA_CAPSET_GFXSTREAM_VULKAN => "gfxstream-vulkan",
        RUTABAGA_CAPSET_VENUS => "venus",
        RUTABAGA_CAPSET_CROSS_DOMAIN => "cross-domain",
        RUTABAGA_CAPSET_DRM => "drm",
        RUTABAGA_CAPSET_GFXSTREAM_MAGMA => "gfxstream-magma",
        RUTABAGA_CAPSET_GFXSTREAM_GLES => "gfxstream-gles",
        RUTABAGA_CAPSET_GFXSTREAM_COMPOSER => "gfxstream-composer",
        _ => "unknown",
    }
}

/// Errors from loading or driving `rutabaga_gfx_ffi`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RutabagaError {
    /// The shared library could not be opened.
    LibraryLoad { path: String, reason: String },
    /// None of the default library names could be opened.
    LibraryNotFound {
        candidates: Vec<String>,
        detail: String,
    },
    /// A required C symbol was missing from the loaded library.
    MissingSymbol { symbol: String },
    /// `rutabaga_init` failed with the given negative errno-style code.
    Init(i32),
    /// Any other rutabaga C call returned a non-zero code.
    Call { operation: &'static str, code: i32 },
    /// An argument could not be represented for the C ABI.
    InvalidArgument(String),
    /// The requested capset mask did not include a required capset.
    MissingCapset { name: &'static str, mask: u64 },
    /// `rutabaga_init` succeeded but returned a null handle.
    NullHandle,
    /// Capset enumeration returned zero capsets.
    NoCapsets,
    /// Capset enumeration returned an implausible number of capsets.
    InvalidCapsetCount(u32),
    /// The requested backend has no rutabaga component in this build.
    UnsupportedBackend(GpuBackend),
    /// `ZUBERO_LAVAPIPE_ICD` was set to a path that does not exist.
    MissingLavapipeIcd(String),
}

impl fmt::Display for RutabagaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LibraryLoad { path, reason } => {
                write!(f, "failed to load rutabaga library {path}: {reason}")
            }
            Self::LibraryNotFound { candidates, detail } => {
                write!(
                    f,
                    "rutabaga_gfx_ffi shared library not found (tried {}): {detail}",
                    candidates.join(", ")
                )
            }
            Self::MissingSymbol { symbol } => {
                write!(f, "rutabaga library is missing required symbol {symbol}")
            }
            Self::Init(code) => write!(f, "rutabaga_init failed with code {code}"),
            Self::Call { operation, code } => {
                write!(f, "{operation} failed with code {code}")
            }
            Self::InvalidArgument(msg) => write!(f, "invalid rutabaga argument: {msg}"),
            Self::MissingCapset { name, mask } => write!(
                f,
                "rutabaga capset {name} was not selected by capset mask 0x{mask:x}"
            ),
            Self::NullHandle => write!(f, "rutabaga_init returned a null handle"),
            Self::NoCapsets => write!(f, "rutabaga reported zero capsets"),
            Self::InvalidCapsetCount(count) => {
                write!(f, "rutabaga reported an invalid capset count: {count}")
            }
            Self::UnsupportedBackend(backend) => {
                write!(f, "GPU backend {backend} is not supported by rutabaga")
            }
            Self::MissingLavapipeIcd(path) => {
                write!(f, "Lavapipe ICD file does not exist: {path}")
            }
        }
    }
}

impl std::error::Error for RutabagaError {}

type CalculateCapsetMaskFn = unsafe extern "C" fn(*const c_char, *mut u64) -> i32;
type InitFn = unsafe extern "C" fn(*const RutabagaBuilder, *mut *mut c_void) -> i32;
type FinishFn = unsafe extern "C" fn(*mut *mut c_void) -> i32;
type GetNumCapsetsFn = unsafe extern "C" fn(*mut c_void, *mut u32) -> i32;
type GetCapsetInfoFn = unsafe extern "C" fn(*mut c_void, u32, *mut u32, *mut u32, *mut u32) -> i32;
type GetCapsetFn = unsafe extern "C" fn(*mut c_void, u32, u32, *mut u8, u32) -> i32;
type ContextCreateFn = unsafe extern "C" fn(*mut c_void, u32, u32, *const c_char, u32) -> i32;
type ContextDestroyFn = unsafe extern "C" fn(*mut c_void, u32) -> i32;
type ContextResourceFn = unsafe extern "C" fn(*mut c_void, u32, u32) -> i32;
type ResourceCreate3dFn = unsafe extern "C" fn(*mut c_void, u32, *const RutabagaCreate3d) -> i32;
type ResourceAttachBackingFn = unsafe extern "C" fn(*mut c_void, u32, *const RutabagaIovecs) -> i32;
type ResourceDetachBackingFn = unsafe extern "C" fn(*mut c_void, u32) -> i32;
type ResourceTransferReadFn = unsafe extern "C" fn(
    *mut c_void,
    u32,
    u32,
    *const RutabagaTransfer,
    *const RutabagaIovec,
) -> i32;
type ResourceTransferWriteFn =
    unsafe extern "C" fn(*mut c_void, u32, u32, *const RutabagaTransfer) -> i32;
type ResourceCreateBlobFn = unsafe extern "C" fn(
    *mut c_void,
    u32,
    u32,
    *const RutabagaCreateBlob,
    *const RutabagaIovecs,
    *const RutabagaHandle,
) -> i32;
type ResourceUnrefFn = unsafe extern "C" fn(*mut c_void, u32) -> i32;
type ResourceExportBlobFn = unsafe extern "C" fn(*mut c_void, u32, *mut RutabagaHandle) -> i32;
type ResourceMapFn = unsafe extern "C" fn(*mut c_void, u32, *mut RutabagaMapping) -> i32;
type ResourceUnmapFn = unsafe extern "C" fn(*mut c_void, u32) -> i32;
type ResourceMapInfoFn = unsafe extern "C" fn(*mut c_void, u32, *mut u32) -> i32;
type SubmitCommandFn = unsafe extern "C" fn(*mut c_void, *mut RutabagaCommand) -> i32;
type CreateFenceFn = unsafe extern "C" fn(*mut c_void, *const RutabagaFence) -> i32;

#[derive(Debug, Clone, Copy)]
struct RutabagaFuncs {
    calculate_capset_mask: CalculateCapsetMaskFn,
    init: InitFn,
    finish: FinishFn,
    get_num_capsets: GetNumCapsetsFn,
    get_capset_info: GetCapsetInfoFn,
    get_capset: GetCapsetFn,
    context_create: ContextCreateFn,
    context_destroy: ContextDestroyFn,
    context_attach_resource: ContextResourceFn,
    context_detach_resource: ContextResourceFn,
    resource_create_3d: ResourceCreate3dFn,
    resource_attach_backing: ResourceAttachBackingFn,
    resource_detach_backing: ResourceDetachBackingFn,
    resource_transfer_read: ResourceTransferReadFn,
    resource_transfer_write: ResourceTransferWriteFn,
    resource_create_blob: ResourceCreateBlobFn,
    resource_unref: ResourceUnrefFn,
    resource_export_blob: ResourceExportBlobFn,
    resource_map: ResourceMapFn,
    resource_unmap: ResourceUnmapFn,
    resource_map_info: ResourceMapInfoFn,
    submit_command: SubmitCommandFn,
    create_fence: CreateFenceFn,
}

impl RutabagaFuncs {
    fn resolve(handle: &LibraryHandle) -> Result<Self, RutabagaError> {
        macro_rules! load {
            ($name:literal, $ty:ty) => {{
                let raw = handle.symbol($name)?;
                // SAFETY: `$name` is a C function exported by
                // rutabaga_gfx_ffi and `$ty` matches its C declaration.
                unsafe { std::mem::transmute::<*mut c_void, $ty>(raw) }
            }};
        }

        Ok(Self {
            calculate_capset_mask: load!("rutabaga_calculate_capset_mask", CalculateCapsetMaskFn),
            init: load!("rutabaga_init", InitFn),
            finish: load!("rutabaga_finish", FinishFn),
            get_num_capsets: load!("rutabaga_get_num_capsets", GetNumCapsetsFn),
            get_capset_info: load!("rutabaga_get_capset_info", GetCapsetInfoFn),
            get_capset: load!("rutabaga_get_capset", GetCapsetFn),
            context_create: load!("rutabaga_context_create", ContextCreateFn),
            context_destroy: load!("rutabaga_context_destroy", ContextDestroyFn),
            context_attach_resource: load!("rutabaga_context_attach_resource", ContextResourceFn),
            context_detach_resource: load!("rutabaga_context_detach_resource", ContextResourceFn),
            resource_create_3d: load!("rutabaga_resource_create_3d", ResourceCreate3dFn),
            resource_attach_backing: load!(
                "rutabaga_resource_attach_backing",
                ResourceAttachBackingFn
            ),
            resource_detach_backing: load!(
                "rutabaga_resource_detach_backing",
                ResourceDetachBackingFn
            ),
            resource_transfer_read: load!(
                "rutabaga_resource_transfer_read",
                ResourceTransferReadFn
            ),
            resource_transfer_write: load!(
                "rutabaga_resource_transfer_write",
                ResourceTransferWriteFn
            ),
            resource_create_blob: load!("rutabaga_resource_create_blob", ResourceCreateBlobFn),
            resource_unref: load!("rutabaga_resource_unref", ResourceUnrefFn),
            resource_export_blob: load!("rutabaga_resource_export_blob", ResourceExportBlobFn),
            resource_map: load!("rutabaga_resource_map", ResourceMapFn),
            resource_unmap: load!("rutabaga_resource_unmap", ResourceUnmapFn),
            resource_map_info: load!("rutabaga_resource_map_info", ResourceMapInfoFn),
            submit_command: load!("rutabaga_submit_command", SubmitCommandFn),
            create_fence: load!("rutabaga_create_fence", CreateFenceFn),
        })
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use std::ffi::OsStr;
    use std::os::raw::{c_char, c_void};
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        #[link_name = "LoadLibraryW"]
        fn load_library_w(file_name: *const u16) -> *mut c_void;
        #[link_name = "GetProcAddress"]
        fn get_proc_address(module: *mut c_void, proc_name: *const c_char) -> *mut c_void;
        #[link_name = "FreeLibrary"]
        fn free_library(module: *mut c_void) -> i32;
    }

    pub(super) fn open(path: &OsStr) -> Result<*mut c_void, String> {
        let wide: Vec<u16> = path.encode_wide().chain(Some(0)).collect();
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 string.
        let handle = unsafe { load_library_w(wide.as_ptr()) };
        if handle.is_null() {
            Err(std::io::Error::last_os_error().to_string())
        } else {
            Ok(handle)
        }
    }

    pub(super) fn symbol(handle: *mut c_void, name: &str) -> Result<*mut c_void, String> {
        let c_name = std::ffi::CString::new(name).map_err(|e| e.to_string())?;
        // SAFETY: `handle` came from `open` and `c_name` is NUL-terminated.
        let symbol = unsafe { get_proc_address(handle, c_name.as_ptr()) };
        if symbol.is_null() {
            Err(format!("symbol {name} not found"))
        } else {
            Ok(symbol)
        }
    }

    pub(super) fn close(handle: *mut c_void) {
        // SAFETY: `handle` came from `open` and is closed exactly once.
        unsafe {
            free_library(handle);
        }
    }
}

#[cfg(unix)]
mod platform {
    use std::ffi::OsStr;
    use std::os::raw::{c_char, c_int, c_void};
    use std::os::unix::ffi::OsStrExt;

    #[cfg_attr(target_os = "linux", link(name = "dl"))]
    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlclose(handle: *mut c_void) -> c_int;
        fn dlerror() -> *const c_char;
    }

    #[cfg(target_os = "macos")]
    const RTLD_LOCAL: c_int = 0x4;
    #[cfg(not(target_os = "macos"))]
    const RTLD_LOCAL: c_int = 0;
    const RTLD_NOW: c_int = 0x2;

    fn last_error() -> String {
        // SAFETY: `dlerror` returns either NULL or a valid NUL-terminated string.
        let ptr = unsafe { dlerror() };
        if ptr.is_null() {
            "unknown dynamic loader error".into()
        } else {
            // SAFETY: non-null pointer returned by `dlerror` is NUL-terminated.
            unsafe { std::ffi::CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned()
        }
    }

    pub(super) fn open(path: &OsStr) -> Result<*mut c_void, String> {
        let c_path = std::ffi::CString::new(path.as_bytes()).map_err(|e| e.to_string())?;
        // SAFETY: `c_path` is a valid NUL-terminated path string.
        let handle = unsafe { dlopen(c_path.as_ptr(), RTLD_NOW | RTLD_LOCAL) };
        if handle.is_null() {
            Err(last_error())
        } else {
            Ok(handle)
        }
    }

    pub(super) fn symbol(handle: *mut c_void, name: &str) -> Result<*mut c_void, String> {
        let c_name = std::ffi::CString::new(name).map_err(|e| e.to_string())?;
        // SAFETY: `handle` came from `open` and `c_name` is NUL-terminated.
        let symbol = unsafe { dlsym(handle, c_name.as_ptr()) };
        if symbol.is_null() {
            Err(format!("symbol {name} not found"))
        } else {
            Ok(symbol)
        }
    }

    pub(super) fn close(handle: *mut c_void) {
        // SAFETY: `handle` came from `open` and is closed exactly once.
        unsafe {
            dlclose(handle);
        }
    }
}

#[cfg(not(any(target_os = "windows", unix)))]
mod platform {
    use std::ffi::OsStr;
    use std::os::raw::c_void;

    pub(super) fn open(_path: &OsStr) -> Result<*mut c_void, String> {
        Err("dynamic library loading is not supported on this platform".into())
    }

    pub(super) fn symbol(_handle: *mut c_void, name: &str) -> Result<*mut c_void, String> {
        Err(format!("symbol {name} not found"))
    }

    pub(super) fn close(_handle: *mut c_void) {}
}

#[derive(Debug)]
enum LibraryHandle {
    #[cfg(target_os = "windows")]
    Windows(*mut c_void),
    #[cfg(unix)]
    Unix(*mut c_void),
    #[cfg(not(any(target_os = "windows", unix)))]
    Unsupported,
    #[cfg(test)]
    Mock,
}

impl LibraryHandle {
    fn open(path: &std::ffi::OsStr) -> Result<Self, String> {
        #[cfg(target_os = "windows")]
        {
            Ok(Self::Windows(platform::open(path)?))
        }
        #[cfg(unix)]
        {
            Ok(Self::Unix(platform::open(path)?))
        }
        #[cfg(not(any(target_os = "windows", unix)))]
        {
            let _ = path;
            Err("dynamic library loading is unsupported on this platform".into())
        }
    }

    fn symbol(&self, name: &str) -> Result<*mut c_void, RutabagaError> {
        let result = match self {
            #[cfg(target_os = "windows")]
            Self::Windows(handle) => platform::symbol(*handle, name),
            #[cfg(unix)]
            Self::Unix(handle) => platform::symbol(*handle, name),
            #[cfg(not(any(target_os = "windows", unix)))]
            Self::Unsupported => platform::symbol(ptr::null_mut(), name),
            #[cfg(test)]
            Self::Mock => Err("mock library".into()),
        };
        result.map_err(|_| RutabagaError::MissingSymbol {
            symbol: name.to_string(),
        })
    }
}

impl Drop for LibraryHandle {
    fn drop(&mut self) {
        match self {
            #[cfg(target_os = "windows")]
            Self::Windows(handle) => platform::close(*handle),
            #[cfg(unix)]
            Self::Unix(handle) => platform::close(*handle),
            #[cfg(not(any(target_os = "windows", unix)))]
            Self::Unsupported => {}
            #[cfg(test)]
            Self::Mock => {}
        }
    }
}

#[cfg(target_os = "windows")]
fn default_library_names() -> &'static [&'static str] {
    &["rutabaga_gfx_ffi.dll", "rutabaga_gfx.dll"]
}

#[cfg(target_os = "macos")]
fn default_library_names() -> &'static [&'static str] {
    &["librutabaga_gfx_ffi.dylib", "librutabaga_gfx_ffi.so"]
}

#[cfg(all(unix, not(target_os = "macos")))]
fn default_library_names() -> &'static [&'static str] {
    &["librutabaga_gfx_ffi.so", "librutabaga_gfx_ffi.so.0"]
}

#[cfg(not(any(target_os = "windows", unix)))]
fn default_library_names() -> &'static [&'static str] {
    &[]
}

/// Loaded `rutabaga_gfx_ffi` shared library and resolved C entry points.
#[derive(Debug)]
pub struct RutabagaLibrary {
    _handle: LibraryHandle,
    path: String,
    funcs: RutabagaFuncs,
}

impl RutabagaLibrary {
    /// Load the shared library from an explicit path, `ZUBERO_RUTABAGA_LIB`, or
    /// the platform default library names.
    pub fn load(explicit_path: Option<&Path>) -> Result<Self, RutabagaError> {
        if let Some(path) = explicit_path {
            let path_text = path.display().to_string();
            let handle = LibraryHandle::open(path.as_os_str()).map_err(|reason| {
                RutabagaError::LibraryLoad {
                    path: path_text.clone(),
                    reason,
                }
            })?;
            return Self::from_handle(handle, path_text);
        }

        if let Some(env_path) = std::env::var_os(RUTABAGA_ENV_LIBRARY) {
            if !env_path.is_empty() {
                let path_text = Path::new(&env_path).display().to_string();
                let handle = LibraryHandle::open(&env_path).map_err(|reason| {
                    RutabagaError::LibraryLoad {
                        path: path_text.clone(),
                        reason,
                    }
                })?;
                return Self::from_handle(handle, path_text);
            }
        }

        let mut detail = Vec::new();
        for name in default_library_names() {
            match LibraryHandle::open(std::ffi::OsStr::new(name)) {
                Ok(handle) => return Self::from_handle(handle, (*name).to_string()),
                Err(reason) => detail.push(format!("{name}: {reason}")),
            }
        }
        Err(RutabagaError::LibraryNotFound {
            candidates: default_library_names()
                .iter()
                .map(|name| (*name).to_string())
                .collect(),
            detail: detail.join("; "),
        })
    }

    fn from_handle(handle: LibraryHandle, path: String) -> Result<Self, RutabagaError> {
        let funcs = RutabagaFuncs::resolve(&handle)?;
        Ok(Self {
            _handle: handle,
            path,
            funcs,
        })
    }

    #[cfg(test)]
    fn mock(funcs: RutabagaFuncs) -> Self {
        Self {
            _handle: LibraryHandle::Mock,
            path: "<mock>".into(),
            funcs,
        }
    }

    /// Path or library name this instance was loaded from.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Ask rutabaga to translate a colon-delimited capset list into a mask.
    pub fn calculate_capset_mask(&self, capset_names: &str) -> Result<u64, RutabagaError> {
        let names = CString::new(capset_names)
            .map_err(|_| RutabagaError::InvalidArgument("capset names contain NUL".into()))?;
        let mut mask = 0u64;
        // SAFETY: `names` is a valid NUL-terminated C string and `mask` is valid
        // writable storage for the duration of the call.
        let code = unsafe { (self.funcs.calculate_capset_mask)(names.as_ptr(), &mut mask) };
        if code != 0 {
            return Err(RutabagaError::Call {
                operation: "rutabaga_calculate_capset_mask",
                code,
            });
        }
        Ok(mask)
    }
}

#[derive(Debug, Default)]
struct CallbackState {
    fence_count: AtomicU64,
    debug_count: AtomicU64,
    last_fence_id: AtomicU64,
}

extern "C" fn rutabaga_fence_trampoline(user_data: u64, fence: *const RutabagaFence) {
    if user_data == 0 || fence.is_null() {
        return;
    }
    // SAFETY: `user_data` points at the CallbackState owned by the live runtime
    // for the duration of every rutabaga call; `fence` is non-null.
    let state = unsafe { &*(user_data as *const CallbackState) };
    let fence_id = unsafe { (*fence).fence_id };
    state.fence_count.fetch_add(1, Ordering::Relaxed);
    state.last_fence_id.store(fence_id, Ordering::Relaxed);
}

extern "C" fn rutabaga_debug_trampoline(user_data: u64, debug: *const RutabagaDebug) {
    if user_data == 0 || debug.is_null() {
        return;
    }
    // SAFETY: `user_data` points at the CallbackState owned by the live runtime
    // and `debug` is valid for the duration of this callback.
    let state = unsafe { &*(user_data as *const CallbackState) };
    state.debug_count.fetch_add(1, Ordering::Relaxed);
    let debug_type = unsafe { (*debug).debug_type };
    let message = unsafe { (*debug).message };
    if !message.is_null() {
        // SAFETY: rutabaga guarantees a NUL-terminated message string.
        let msg = unsafe { CStr::from_ptr(message) }.to_string_lossy();
        use std::io::Write;
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(
            stderr,
            "zubero-gpu-worker: rutabaga debug[{debug_type}]: {msg}"
        );
    }
}

/// Initialized `rutabaga_gfx` context backed by `virglrenderer`.
///
/// The handle is tied to the thread that initialized it, matching the
/// `rutabaga_gfx_ffi` thread-affinity contract. Dropping the runtime calls
/// `rutabaga_finish`.
pub struct RutabagaRuntime {
    lib: RutabagaLibrary,
    raw: *mut c_void,
    requested_backend: GpuBackend,
    capset_mask: u64,
    capsets: Vec<RutabagaCapset>,
    callbacks: Box<CallbackState>,
    _not_send_or_sync: PhantomData<Rc<()>>,
}

impl fmt::Debug for RutabagaRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RutabagaRuntime")
            .field("library", &self.lib.path)
            .field("requested_backend", &self.requested_backend)
            .field("capset_mask", &format_args!("0x{:x}", self.capset_mask))
            .field("capsets", &self.capsets)
            .field("fence_count", &self.fence_count())
            .field("debug_count", &self.debug_count())
            .finish()
    }
}

impl RutabagaRuntime {
    /// Initialize rutabaga for `backend` (Venus, Lavapipe, or feature-gated gfxstream).
    pub fn initialize(
        backend: GpuBackend,
        library_path: Option<&Path>,
    ) -> Result<Self, RutabagaError> {
        let capset_names = match backend {
            GpuBackend::Venus | GpuBackend::Lavapipe => DEFAULT_VENUS_CAPSETS,
            GpuBackend::Gfxstream => {
                if cfg!(not(feature = "gfxstream")) {
                    return Err(RutabagaError::UnsupportedBackend(backend));
                }
                DEFAULT_GFXSTREAM_CAPSETS
            }
            GpuBackend::Software2d => return Err(RutabagaError::UnsupportedBackend(backend)),
        };

        if backend == GpuBackend::Lavapipe {
            prepare_lavapipe_environment()?;
        }

        let lib = RutabagaLibrary::load(library_path)?;
        Self::initialize_with_library(backend, lib, capset_names)
    }

    fn initialize_with_library(
        backend: GpuBackend,
        lib: RutabagaLibrary,
        capset_names: &str,
    ) -> Result<Self, RutabagaError> {
        let required_capset = match backend {
            GpuBackend::Venus | GpuBackend::Lavapipe => RUTABAGA_CAPSET_VENUS,
            GpuBackend::Gfxstream => RUTABAGA_CAPSET_GFXSTREAM_VULKAN,
            GpuBackend::Software2d => {
                return Err(RutabagaError::UnsupportedBackend(backend));
            }
        };

        let capset_mask = lib.calculate_capset_mask(capset_names)?;
        if capset_mask & (1u64 << required_capset) == 0 {
            return Err(RutabagaError::MissingCapset {
                name: capset_name(required_capset),
                mask: capset_mask,
            });
        }

        let mut callbacks = Box::new(CallbackState::default());
        let builder = RutabagaBuilder {
            user_data: (&mut *callbacks as *mut CallbackState) as u64,
            capset_mask,
            wsi: RUTABAGA_WSI_SURFACELESS,
            fence_cb: Some(rutabaga_fence_trampoline),
            debug_cb: Some(rutabaga_debug_trampoline),
            channels: ptr::null(),
        };
        let mut raw = ptr::null_mut();
        // SAFETY: `builder` is fully initialized with valid callbacks and the
        // output pointer is valid writable storage.
        let code = unsafe { (lib.funcs.init)(&builder, &mut raw) };
        if code != 0 {
            return Err(RutabagaError::Init(code));
        }
        if raw.is_null() {
            return Err(RutabagaError::NullHandle);
        }

        let mut runtime = Self {
            lib,
            raw,
            requested_backend: backend,
            capset_mask,
            capsets: Vec::new(),
            callbacks,
            _not_send_or_sync: PhantomData,
        };
        runtime.refresh_capsets()?;
        if !runtime
            .capsets
            .iter()
            .any(|capset| capset.id == required_capset)
        {
            return Err(RutabagaError::MissingCapset {
                name: capset_name(required_capset),
                mask: capset_mask,
            });
        }
        Ok(runtime)
    }

    fn refresh_capsets(&mut self) -> Result<(), RutabagaError> {
        let mut count = 0u32;
        // SAFETY: `self.raw` is a live handle from rutabaga_init.
        let code = unsafe { (self.lib.funcs.get_num_capsets)(self.raw, &mut count) };
        if code != 0 {
            return Err(RutabagaError::Call {
                operation: "rutabaga_get_num_capsets",
                code,
            });
        }
        if count == 0 {
            return Err(RutabagaError::NoCapsets);
        }
        if count > 64 {
            return Err(RutabagaError::InvalidCapsetCount(count));
        }

        let mut capsets = Vec::with_capacity(count as usize);
        for index in 0..count {
            let mut id = 0u32;
            let mut version = 0u32;
            let mut size = 0u32;
            // SAFETY: `self.raw` is live and all out pointers are valid.
            let code = unsafe {
                (self.lib.funcs.get_capset_info)(self.raw, index, &mut id, &mut version, &mut size)
            };
            if code != 0 {
                return Err(RutabagaError::Call {
                    operation: "rutabaga_get_capset_info",
                    code,
                });
            }
            capsets.push(RutabagaCapset { id, version, size });
        }
        self.capsets = capsets;
        Ok(())
    }

    /// Backend requested at initialization time.
    pub fn requested_backend(&self) -> GpuBackend {
        self.requested_backend
    }

    /// Shared library path or name used for this instance.
    pub fn library_path(&self) -> &str {
        self.lib.path()
    }

    /// Mask passed to `rutabaga_init`.
    pub fn capset_mask(&self) -> u64 {
        self.capset_mask
    }

    /// Capsets exposed by the initialized rutabaga instance.
    pub fn capsets(&self) -> &[RutabagaCapset] {
        &self.capsets
    }

    /// Number of fence callbacks observed.
    pub fn fence_count(&self) -> u64 {
        self.callbacks.fence_count.load(Ordering::Relaxed)
    }

    /// Number of debug callbacks observed.
    pub fn debug_count(&self) -> u64 {
        self.callbacks.debug_count.load(Ordering::Relaxed)
    }

    /// Last fence id reported through the fence callback.
    pub fn last_fence_id(&self) -> u64 {
        self.callbacks.last_fence_id.load(Ordering::Relaxed)
    }

    /// Read the capability set payload for `capset_id`/`version`.
    pub fn get_capset(&self, capset_id: u32, version: u32) -> Result<Vec<u8>, RutabagaError> {
        let capset = self
            .capsets
            .iter()
            .find(|capset| capset.id == capset_id)
            .ok_or(RutabagaError::InvalidArgument(format!(
                "unknown capset id {capset_id}"
            )))?;
        let mut buffer = vec![0u8; capset.size as usize];
        // SAFETY: `self.raw` is live and `buffer` holds `capset.size` writable bytes.
        let code = unsafe {
            (self.lib.funcs.get_capset)(
                self.raw,
                capset_id,
                version,
                buffer.as_mut_ptr(),
                capset.size,
            )
        };
        self.check("rutabaga_get_capset", code)?;
        Ok(buffer)
    }

    /// Create a context (for example `RUTABAGA_CAPSET_VENUS`).
    pub fn create_context(
        &self,
        ctx_id: u32,
        context_init: u32,
        context_name: Option<&str>,
    ) -> Result<(), RutabagaError> {
        let name =
            match context_name {
                Some(name) => Some(CString::new(name).map_err(|_| {
                    RutabagaError::InvalidArgument("context name contains NUL".into())
                })?),
                None => None,
            };
        let (name_ptr, name_len) = match name.as_ref() {
            Some(name) => (name.as_ptr(), name.as_bytes().len() as u32),
            None => (ptr::null(), 0),
        };
        // SAFETY: `self.raw` is live; `name_ptr` is null or a valid C string.
        let code = unsafe {
            (self.lib.funcs.context_create)(self.raw, ctx_id, context_init, name_ptr, name_len)
        };
        self.check("rutabaga_context_create", code)
    }

    /// Destroy a previously created context.
    pub fn destroy_context(&self, ctx_id: u32) -> Result<(), RutabagaError> {
        // SAFETY: `self.raw` is live.
        let code = unsafe { (self.lib.funcs.context_destroy)(self.raw, ctx_id) };
        self.check("rutabaga_context_destroy", code)
    }

    /// Attach a resource to a context.
    pub fn attach_resource(&self, ctx_id: u32, resource_id: u32) -> Result<(), RutabagaError> {
        // SAFETY: `self.raw` is live.
        let code =
            unsafe { (self.lib.funcs.context_attach_resource)(self.raw, ctx_id, resource_id) };
        self.check("rutabaga_context_attach_resource", code)
    }

    /// Detach a resource from a context.
    pub fn detach_resource(&self, ctx_id: u32, resource_id: u32) -> Result<(), RutabagaError> {
        // SAFETY: `self.raw` is live.
        let code =
            unsafe { (self.lib.funcs.context_detach_resource)(self.raw, ctx_id, resource_id) };
        self.check("rutabaga_context_detach_resource", code)
    }

    /// Create a 3D resource.
    pub fn create_resource_3d(
        &self,
        resource_id: u32,
        create: &RutabagaCreate3d,
    ) -> Result<(), RutabagaError> {
        // SAFETY: `self.raw` is live and `create` is a valid descriptor.
        let code = unsafe { (self.lib.funcs.resource_create_3d)(self.raw, resource_id, create) };
        self.check("rutabaga_resource_create_3d", code)
    }

    /// Attach guest memory backing to a resource.
    pub fn attach_backing(
        &self,
        resource_id: u32,
        iovecs: &[RutabagaIovec],
    ) -> Result<(), RutabagaError> {
        let mut vecs = RutabagaIovecs {
            iovecs: if iovecs.is_empty() {
                ptr::null_mut()
            } else {
                iovecs.as_ptr() as *mut RutabagaIovec
            },
            num_iovecs: iovecs.len(),
        };
        // SAFETY: `self.raw` is live and `vecs` references a valid slice for the call.
        let code =
            unsafe { (self.lib.funcs.resource_attach_backing)(self.raw, resource_id, &mut vecs) };
        self.check("rutabaga_resource_attach_backing", code)
    }

    /// Detach backing from a resource.
    pub fn detach_backing(&self, resource_id: u32) -> Result<(), RutabagaError> {
        // SAFETY: `self.raw` is live.
        let code = unsafe { (self.lib.funcs.resource_detach_backing)(self.raw, resource_id) };
        self.check("rutabaga_resource_detach_backing", code)
    }

    /// Create a blob resource.
    ///
    /// If `handle` is provided and this call succeeds, ownership of the OS
    /// descriptor is transferred to rutabaga.
    pub fn create_blob(
        &self,
        ctx_id: u32,
        resource_id: u32,
        blob: &RutabagaCreateBlob,
        iovecs: &[RutabagaIovec],
        handle: Option<&RutabagaHandle>,
    ) -> Result<(), RutabagaError> {
        let mut vecs = RutabagaIovecs {
            iovecs: if iovecs.is_empty() {
                ptr::null_mut()
            } else {
                iovecs.as_ptr() as *mut RutabagaIovec
            },
            num_iovecs: iovecs.len(),
        };
        let handle_ptr = handle.map_or(ptr::null(), |handle| handle as *const RutabagaHandle);
        // SAFETY: `self.raw` is live and all pointers reference valid data for the call.
        let code = unsafe {
            (self.lib.funcs.resource_create_blob)(
                self.raw,
                ctx_id,
                resource_id,
                blob,
                &mut vecs,
                handle_ptr,
            )
        };
        self.check("rutabaga_resource_create_blob", code)
    }

    /// Release a resource.
    pub fn unref_resource(&self, resource_id: u32) -> Result<(), RutabagaError> {
        // SAFETY: `self.raw` is live.
        let code = unsafe { (self.lib.funcs.resource_unref)(self.raw, resource_id) };
        self.check("rutabaga_resource_unref", code)
    }

    /// Export a blob resource's OS handle.
    pub fn export_blob(&self, resource_id: u32) -> Result<RutabagaHandle, RutabagaError> {
        let mut handle = RutabagaHandle {
            os_handle: -1,
            handle_type: 0,
        };
        // SAFETY: `self.raw` is live and `handle` is valid writable storage.
        let code =
            unsafe { (self.lib.funcs.resource_export_blob)(self.raw, resource_id, &mut handle) };
        self.check("rutabaga_resource_export_blob", code)?;
        Ok(handle)
    }

    /// Map a mappable blob resource into the worker address space.
    pub fn map_resource(&self, resource_id: u32) -> Result<RutabagaMapping, RutabagaError> {
        let mut mapping = RutabagaMapping {
            ptr: ptr::null_mut(),
            size: 0,
        };
        // SAFETY: `self.raw` is live and `mapping` is valid writable storage.
        let code = unsafe { (self.lib.funcs.resource_map)(self.raw, resource_id, &mut mapping) };
        self.check("rutabaga_resource_map", code)?;
        Ok(mapping)
    }

    /// Unmap a previously mapped blob resource.
    pub fn unmap_resource(&self, resource_id: u32) -> Result<(), RutabagaError> {
        // SAFETY: `self.raw` is live.
        let code = unsafe { (self.lib.funcs.resource_unmap)(self.raw, resource_id) };
        self.check("rutabaga_resource_unmap", code)
    }

    /// Query mapping info flags for a blob resource.
    pub fn resource_map_info(&self, resource_id: u32) -> Result<u32, RutabagaError> {
        let mut info = 0u32;
        // SAFETY: `self.raw` is live and `info` is valid writable storage.
        let code = unsafe { (self.lib.funcs.resource_map_info)(self.raw, resource_id, &mut info) };
        self.check("rutabaga_resource_map_info", code)?;
        Ok(info & RUTABAGA_MAP_CACHE_MASK)
    }

    /// Flush host-side resource writes into guest backing.
    pub fn transfer_write(
        &self,
        ctx_id: u32,
        resource_id: u32,
        transfer: &RutabagaTransfer,
    ) -> Result<(), RutabagaError> {
        // SAFETY: `self.raw` is live and `transfer` is valid for the call.
        let code = unsafe {
            (self.lib.funcs.resource_transfer_write)(self.raw, ctx_id, resource_id, transfer)
        };
        self.check("rutabaga_resource_transfer_write", code)
    }

    /// Read resource contents into `target.iov_base` (up to `target.iov_len` bytes).
    pub fn transfer_read(
        &self,
        ctx_id: u32,
        resource_id: u32,
        transfer: &RutabagaTransfer,
        target: &mut RutabagaIovec,
    ) -> Result<(), RutabagaError> {
        // SAFETY: `self.raw` is live; `transfer` and `target` describe valid buffers.
        let code = unsafe {
            (self.lib.funcs.resource_transfer_read)(
                self.raw,
                ctx_id,
                resource_id,
                transfer,
                target as *const RutabagaIovec,
            )
        };
        self.check("rutabaga_resource_transfer_read", code)
    }

    /// Submit a 3D command stream for a context.
    pub fn submit_command(&self, ctx_id: u32, command: &mut [u8]) -> Result<(), RutabagaError> {
        let cmd_size = u32::try_from(command.len())
            .map_err(|_| RutabagaError::InvalidArgument("command exceeds u32 length".into()))?;
        let mut cmd = RutabagaCommand {
            ctx_id,
            cmd_size,
            cmd: command.as_mut_ptr(),
            num_in_fences: 0,
            fence_ids: ptr::null_mut(),
        };
        // SAFETY: `self.raw` is live and `cmd` references `command` for the call.
        let code = unsafe { (self.lib.funcs.submit_command)(self.raw, &mut cmd) };
        self.check("rutabaga_submit_command", code)
    }

    /// Create a fence for an asynchronous command.
    pub fn create_fence(&self, fence: &RutabagaFence) -> Result<(), RutabagaError> {
        // SAFETY: `self.raw` is live and `fence` is valid for the call.
        let code = unsafe { (self.lib.funcs.create_fence)(self.raw, fence) };
        self.check("rutabaga_create_fence", code)
    }

    fn check(&self, operation: &'static str, code: i32) -> Result<(), RutabagaError> {
        if code == 0 {
            Ok(())
        } else {
            Err(RutabagaError::Call { operation, code })
        }
    }
}

impl Drop for RutabagaRuntime {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            let mut raw = self.raw;
            // SAFETY: `raw` was returned by rutabaga_init and is finished once.
            let _ = unsafe { (self.lib.funcs.finish)(&mut raw) };
            self.raw = ptr::null_mut();
        }
    }
}

fn prepare_lavapipe_environment() -> Result<(), RutabagaError> {
    let Some(icd) = std::env::var_os(RUTABAGA_ENV_LAVAPIPE_ICD) else {
        return Ok(());
    };
    if icd.is_empty() {
        return Ok(());
    }
    let path = Path::new(&icd);
    if !path.is_file() {
        return Err(RutabagaError::MissingLavapipeIcd(
            path.display().to_string(),
        ));
    }
    // The worker initializes its GPU runtime before spawning any threads, so
    // setting the Vulkan loader environment here is race-free.
    std::env::set_var("VK_ICD_FILENAMES", path);
    std::env::set_var("VK_DRIVER_FILES", path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn ffi_struct_layouts_match_c_header() {
        assert_eq!(std::mem::size_of::<RutabagaCreateBlob>(), 24);
        assert_eq!(std::mem::size_of::<RutabagaCreate3d>(), 40);
        assert_eq!(std::mem::size_of::<RutabagaTransfer>(), 48);
        assert_eq!(std::mem::size_of::<RutabagaIovec>(), 16);
        assert_eq!(std::mem::size_of::<RutabagaIovecs>(), 16);
        assert_eq!(std::mem::size_of::<RutabagaHandle>(), 16);
        assert_eq!(std::mem::size_of::<RutabagaMapping>(), 16);
        assert_eq!(std::mem::size_of::<RutabagaCommand>(), 32);
        assert_eq!(std::mem::size_of::<RutabagaChannel>(), 16);
        assert_eq!(std::mem::size_of::<RutabagaChannels>(), 16);
        assert_eq!(std::mem::size_of::<RutabagaFence>(), 24);
        assert_eq!(std::mem::size_of::<RutabagaDebug>(), 16);
        assert_eq!(std::mem::size_of::<RutabagaBuilder>(), 48);

        assert_eq!(std::mem::offset_of!(RutabagaCreateBlob, blob_id), 8);
        assert_eq!(std::mem::offset_of!(RutabagaCreateBlob, size), 16);
        assert_eq!(std::mem::offset_of!(RutabagaTransfer, offset), 40);
        assert_eq!(std::mem::offset_of!(RutabagaHandle, handle_type), 8);
        assert_eq!(std::mem::offset_of!(RutabagaCommand, cmd), 8);
        assert_eq!(std::mem::offset_of!(RutabagaCommand, num_in_fences), 16);
        assert_eq!(std::mem::offset_of!(RutabagaCommand, fence_ids), 24);
        assert_eq!(std::mem::offset_of!(RutabagaFence, fence_id), 8);
        assert_eq!(std::mem::offset_of!(RutabagaBuilder, fence_cb), 24);
        assert_eq!(std::mem::offset_of!(RutabagaBuilder, debug_cb), 32);
        assert_eq!(std::mem::offset_of!(RutabagaBuilder, channels), 40);
    }

    #[test]
    fn missing_library_reports_load_error() {
        let path = Path::new("zubero-definitely-missing-rutabaga-library-xyz");
        let err = RutabagaLibrary::load(Some(path)).unwrap_err();
        assert!(
            matches!(err, RutabagaError::LibraryLoad { ref path, .. } if path == "zubero-definitely-missing-rutabaga-library-xyz")
        );
    }

    static MOCK_INIT_CALLS: AtomicU32 = AtomicU32::new(0);
    static MOCK_FINISH_CALLS: AtomicU32 = AtomicU32::new(0);
    static MOCK_CONTEXT_CALLS: AtomicU32 = AtomicU32::new(0);
    static MOCK_SUBMIT_CALLS: AtomicU32 = AtomicU32::new(0);
    static MOCK_LAST_SUBMIT_LEN: AtomicUsize = AtomicUsize::new(0);

    const FAKE_HANDLE: usize = 0x1234;

    extern "C" fn mock_calculate_capset_mask(names: *const c_char, mask: *mut u64) -> i32 {
        if names.is_null() || mask.is_null() {
            return -1;
        }
        let names = unsafe { CStr::from_ptr(names) }.to_string_lossy();
        if !names.contains("venus") {
            return -1;
        }
        unsafe {
            *mask = (1 << RUTABAGA_CAPSET_VIRGL)
                | (1 << RUTABAGA_CAPSET_VIRGL2)
                | (1 << RUTABAGA_CAPSET_VENUS);
        }
        0
    }

    extern "C" fn mock_init(builder: *const RutabagaBuilder, out: *mut *mut c_void) -> i32 {
        if builder.is_null() || out.is_null() {
            return -1;
        }
        let builder = unsafe { &*builder };
        if builder.wsi != RUTABAGA_WSI_SURFACELESS || builder.fence_cb.is_none() {
            return -1;
        }
        MOCK_INIT_CALLS.fetch_add(1, Ordering::SeqCst);
        unsafe {
            *out = FAKE_HANDLE as *mut c_void;
        }
        0
    }

    extern "C" fn mock_finish(ptr: *mut *mut c_void) -> i32 {
        if ptr.is_null() {
            return -1;
        }
        unsafe {
            if (*ptr as usize) != FAKE_HANDLE {
                return -1;
            }
            *ptr = ptr::null_mut();
        }
        MOCK_FINISH_CALLS.fetch_add(1, Ordering::SeqCst);
        0
    }

    extern "C" fn mock_get_num_capsets(ptr: *mut c_void, count: *mut u32) -> i32 {
        if ptr as usize != FAKE_HANDLE || count.is_null() {
            return -1;
        }
        unsafe {
            *count = 2;
        }
        0
    }

    extern "C" fn mock_get_capset_info(
        ptr: *mut c_void,
        index: u32,
        id: *mut u32,
        version: *mut u32,
        size: *mut u32,
    ) -> i32 {
        if ptr as usize != FAKE_HANDLE || id.is_null() || version.is_null() || size.is_null() {
            return -1;
        }
        let (capset_id, capset_version, capset_size) = match index {
            0 => (RUTABAGA_CAPSET_VENUS, 1, 8),
            1 => (RUTABAGA_CAPSET_VIRGL2, 2, 4),
            _ => return -1,
        };
        unsafe {
            *id = capset_id;
            *version = capset_version;
            *size = capset_size;
        }
        0
    }

    extern "C" fn mock_get_capset(
        ptr: *mut c_void,
        capset_id: u32,
        version: u32,
        data: *mut u8,
        size: u32,
    ) -> i32 {
        if ptr as usize != FAKE_HANDLE || data.is_null() || capset_id != RUTABAGA_CAPSET_VENUS {
            return -1;
        }
        if version != 1 || size != 8 {
            return -1;
        }
        unsafe {
            std::ptr::write_bytes(data, 0x5a, 8);
        }
        0
    }

    extern "C" fn mock_context_create(
        ptr: *mut c_void,
        _ctx_id: u32,
        _context_init: u32,
        _name: *const c_char,
        _name_len: u32,
    ) -> i32 {
        if ptr as usize != FAKE_HANDLE {
            return -1;
        }
        MOCK_CONTEXT_CALLS.fetch_add(1, Ordering::SeqCst);
        0
    }

    extern "C" fn mock_context_resource(ptr: *mut c_void, _ctx_id: u32, _resource_id: u32) -> i32 {
        if ptr as usize != FAKE_HANDLE {
            return -1;
        }
        0
    }

    extern "C" fn mock_submit_command(ptr: *mut c_void, cmd: *mut RutabagaCommand) -> i32 {
        if ptr as usize != FAKE_HANDLE || cmd.is_null() {
            return -1;
        }
        let cmd = unsafe { &*cmd };
        if cmd.cmd.is_null() || cmd.cmd_size == 0 {
            return -1;
        }
        MOCK_SUBMIT_CALLS.fetch_add(1, Ordering::SeqCst);
        MOCK_LAST_SUBMIT_LEN.store(cmd.cmd_size as usize, Ordering::SeqCst);
        0
    }

    unsafe extern "C" fn stub_i32_0(_ptr: *mut c_void, _arg: u32) -> i32 {
        0
    }

    unsafe extern "C" fn stub_context_destroy(_ptr: *mut c_void, _ctx_id: u32) -> i32 {
        0
    }

    unsafe extern "C" fn stub_create_3d(
        _ptr: *mut c_void,
        _resource_id: u32,
        _create: *const RutabagaCreate3d,
    ) -> i32 {
        0
    }

    unsafe extern "C" fn stub_attach_backing(
        _ptr: *mut c_void,
        _resource_id: u32,
        _iovecs: *const RutabagaIovecs,
    ) -> i32 {
        0
    }

    unsafe extern "C" fn stub_transfer_read(
        _ptr: *mut c_void,
        _ctx_id: u32,
        _resource_id: u32,
        _transfer: *const RutabagaTransfer,
        _iovec: *const RutabagaIovec,
    ) -> i32 {
        0
    }

    unsafe extern "C" fn stub_transfer_write(
        _ptr: *mut c_void,
        _ctx_id: u32,
        _resource_id: u32,
        _transfer: *const RutabagaTransfer,
    ) -> i32 {
        0
    }

    unsafe extern "C" fn stub_create_blob(
        _ptr: *mut c_void,
        _ctx_id: u32,
        _resource_id: u32,
        _blob: *const RutabagaCreateBlob,
        _iovecs: *const RutabagaIovecs,
        _handle: *const RutabagaHandle,
    ) -> i32 {
        0
    }

    unsafe extern "C" fn stub_export_blob(
        _ptr: *mut c_void,
        _resource_id: u32,
        _handle: *mut RutabagaHandle,
    ) -> i32 {
        0
    }

    unsafe extern "C" fn stub_map(
        _ptr: *mut c_void,
        _resource_id: u32,
        _mapping: *mut RutabagaMapping,
    ) -> i32 {
        0
    }

    unsafe extern "C" fn stub_map_info(
        _ptr: *mut c_void,
        _resource_id: u32,
        _info: *mut u32,
    ) -> i32 {
        0
    }

    unsafe extern "C" fn stub_create_fence(_ptr: *mut c_void, _fence: *const RutabagaFence) -> i32 {
        0
    }

    fn mock_funcs() -> RutabagaFuncs {
        RutabagaFuncs {
            calculate_capset_mask: mock_calculate_capset_mask,
            init: mock_init,
            finish: mock_finish,
            get_num_capsets: mock_get_num_capsets,
            get_capset_info: mock_get_capset_info,
            get_capset: mock_get_capset,
            context_create: mock_context_create,
            context_destroy: stub_context_destroy,
            context_attach_resource: mock_context_resource,
            context_detach_resource: mock_context_resource,
            resource_create_3d: stub_create_3d,
            resource_attach_backing: stub_attach_backing,
            resource_detach_backing: stub_i32_0,
            resource_transfer_read: stub_transfer_read,
            resource_transfer_write: stub_transfer_write,
            resource_create_blob: stub_create_blob,
            resource_unref: stub_i32_0,
            resource_export_blob: stub_export_blob,
            resource_map: stub_map,
            resource_unmap: stub_i32_0,
            resource_map_info: stub_map_info,
            submit_command: mock_submit_command,
            create_fence: stub_create_fence,
        }
    }

    #[test]
    fn mock_runtime_initializes_queries_capsets_and_finishes() {
        MOCK_INIT_CALLS.store(0, Ordering::SeqCst);
        MOCK_FINISH_CALLS.store(0, Ordering::SeqCst);
        MOCK_CONTEXT_CALLS.store(0, Ordering::SeqCst);
        MOCK_SUBMIT_CALLS.store(0, Ordering::SeqCst);
        MOCK_LAST_SUBMIT_LEN.store(0, Ordering::SeqCst);

        let lib = RutabagaLibrary::mock(mock_funcs());
        let runtime =
            RutabagaRuntime::initialize_with_library(GpuBackend::Venus, lib, DEFAULT_VENUS_CAPSETS)
                .unwrap();
        assert_eq!(runtime.requested_backend(), GpuBackend::Venus);
        assert_eq!(runtime.library_path(), "<mock>");
        assert_eq!(
            runtime.capset_mask(),
            (1 << RUTABAGA_CAPSET_VIRGL)
                | (1 << RUTABAGA_CAPSET_VIRGL2)
                | (1 << RUTABAGA_CAPSET_VENUS)
        );
        assert_eq!(
            runtime.capsets(),
            &[
                RutabagaCapset {
                    id: RUTABAGA_CAPSET_VENUS,
                    version: 1,
                    size: 8
                },
                RutabagaCapset {
                    id: RUTABAGA_CAPSET_VIRGL2,
                    version: 2,
                    size: 4
                }
            ]
        );
        assert_eq!(runtime.capsets()[0].name(), "venus");
        assert_eq!(
            runtime.get_capset(RUTABAGA_CAPSET_VENUS, 1).unwrap(),
            vec![0x5a; 8]
        );

        runtime
            .create_context(7, RUTABAGA_CAPSET_VENUS, Some("venus"))
            .unwrap();
        runtime.destroy_context(7).unwrap();
        runtime.attach_resource(7, 1).unwrap();
        runtime.detach_resource(7, 1).unwrap();
        let mut cmd = [1u8, 2, 3, 4];
        runtime.submit_command(7, &mut cmd).unwrap();
        assert_eq!(MOCK_INIT_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(MOCK_FINISH_CALLS.load(Ordering::SeqCst), 0);
        assert_eq!(MOCK_CONTEXT_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(MOCK_SUBMIT_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(MOCK_LAST_SUBMIT_LEN.load(Ordering::SeqCst), 4);

        drop(runtime);
        assert_eq!(MOCK_FINISH_CALLS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn capset_mask_without_venus_fails() {
        extern "C" fn virgl_only_mask(_names: *const c_char, mask: *mut u64) -> i32 {
            unsafe {
                *mask = 1 << RUTABAGA_CAPSET_VIRGL2;
            }
            0
        }
        let mut funcs = mock_funcs();
        funcs.calculate_capset_mask = virgl_only_mask;
        let lib = RutabagaLibrary::mock(funcs);
        let err =
            RutabagaRuntime::initialize_with_library(GpuBackend::Venus, lib, DEFAULT_VENUS_CAPSETS)
                .unwrap_err();
        assert_eq!(
            err,
            RutabagaError::MissingCapset {
                name: "venus",
                mask: 1 << RUTABAGA_CAPSET_VIRGL2
            }
        );
    }
}
