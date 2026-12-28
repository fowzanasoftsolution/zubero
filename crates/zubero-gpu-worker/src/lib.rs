//! Sandboxed GPU worker library: backend selection, sandbox policy, IPC server, and 2D scanout backing.

pub mod rutabaga;

use std::fmt;
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use zubero_gpu_proto::{read_frame, write_frame, DisplayHandleKind, GpuCommand, GpuResponse};

/// Graphics acceleration backend selected for `zubero-gpu-worker`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuBackend {
    /// Vulkan `Venus` (`virglrenderer` 1.0+).
    Venus,
    /// Software Vulkan (`Lavapipe`) fallback for headless CI.
    Lavapipe,
    /// Optional feature-gated `gfxstream` backend.
    Gfxstream,
    /// Pure-Rust 2D software scanout buffer.
    Software2d,
}

impl GpuBackend {
    /// Canonical CLI name for this backend.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Venus => "venus",
            Self::Lavapipe => "lavapipe",
            Self::Gfxstream => "gfxstream",
            Self::Software2d => "software2d",
        }
    }

    /// Parse a backend name from the command line (`software2d`, `venus`,
    /// `lavapipe`, or `gfxstream`).
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "software2d" | "software" | "2d" => Some(Self::Software2d),
            "venus" | "virgl" => Some(Self::Venus),
            "lavapipe" | "lavapipe-vulkan" => Some(Self::Lavapipe),
            "gfxstream" => Some(Self::Gfxstream),
            _ => None,
        }
    }
}

impl fmt::Display for GpuBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for GpuBackend {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value).ok_or_else(|| {
            format!(
                "unknown GPU backend '{value}' (expected software2d, venus, lavapipe, or gfxstream)"
            )
        })
    }
}

/// Platform sandboxing strategy applied to the worker subprocess.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxPolicy {
    LinuxSeccompLandlock,
    WindowsAppContainerJob,
    MacOsSeatbelt,
    NoneForTest,
}

impl SandboxPolicy {
    /// Recommend the native sandbox policy for the current host OS.
    pub fn for_current_os() -> Self {
        #[cfg(target_os = "linux")]
        {
            Self::LinuxSeccompLandlock
        }
        #[cfg(target_os = "windows")]
        {
            Self::WindowsAppContainerJob
        }
        #[cfg(target_os = "macos")]
        {
            Self::MacOsSeatbelt
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            Self::NoneForTest
        }
    }
}

/// Recommend the default zero-copy display handle kind for the current host OS.
pub fn preferred_display_handle() -> DisplayHandleKind {
    #[cfg(target_os = "linux")]
    {
        DisplayHandleKind::DmaBuf
    }
    #[cfg(target_os = "windows")]
    {
        DisplayHandleKind::DxgiShared
    }
    #[cfg(target_os = "macos")]
    {
        DisplayHandleKind::IoSurface
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        DisplayHandleKind::ShmFallback
    }
}

/// Minimal RGBA8 2D scanout framebuffer backing `virtio-gpu` 2D commands.
#[derive(Debug, Clone)]
pub struct ScanoutFramebuffer {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub frame_count: u64,
}

impl ScanoutFramebuffer {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            pixels: vec![0u8; (width * height * 4) as usize],
            frame_count: 0,
        }
    }

    pub fn write_pixel(&mut self, x: u32, y: u32, rgba: [u8; 4]) {
        if x < self.width && y < self.height {
            let off = ((y * self.width + x) * 4) as usize;
            self.pixels[off..off + 4].copy_from_slice(&rgba);
        }
    }

    pub fn fill_rect(&mut self, x: u32, y: u32, width: u32, height: u32, rgba: [u8; 4]) {
        let x_end = x.saturating_add(width).min(self.width);
        let y_end = y.saturating_add(height).min(self.height);
        for py in y..y_end {
            for px in x..x_end {
                self.write_pixel(px, py, rgba);
            }
        }
    }

    pub fn flush(&mut self) -> u64 {
        self.frame_count += 1;
        self.frame_count
    }
}

/// Stateful IPC server processing `GpuCommand` frames against a `ScanoutFramebuffer`.
#[derive(Debug)]
pub struct GpuWorkerServer {
    /// Active backend serving commands. Falls back to `Software2d` when native
    /// `rutabaga_gfx` initialization fails.
    pub backend: GpuBackend,
    pub sandbox: SandboxPolicy,
    pub framebuffer: ScanoutFramebuffer,
    pub running: bool,
    /// Initialized native `rutabaga_gfx` instance when a native backend is active.
    pub rutabaga: Option<rutabaga::RutabagaRuntime>,
    /// Reason the requested native backend fell back to `Software2d`, if any.
    pub backend_fallback: Option<String>,
}

impl GpuWorkerServer {
    /// Create a server for `backend`, attempting to initialize the native
    /// `rutabaga_gfx` runtime for native backends and falling back to
    /// `Software2d` when the library or Vulkan driver is unavailable.
    pub fn new(backend: GpuBackend) -> Self {
        Self::with_rutabaga_library(backend, None)
    }

    /// Like [`GpuWorkerServer::new`], with an explicit `rutabaga_gfx_ffi`
    /// shared library path (mostly useful for tests and deployment layouts).
    pub fn with_rutabaga_library(backend: GpuBackend, library_path: Option<&Path>) -> Self {
        let mut active_backend = backend;
        let mut runtime = None;
        let mut fallback = None;
        if backend != GpuBackend::Software2d {
            match rutabaga::RutabagaRuntime::initialize(backend, library_path) {
                Ok(initialized) => runtime = Some(initialized),
                Err(err) => {
                    fallback = Some(format!(
                        "requested backend {backend} unavailable, falling back to software2d: {err}"
                    ));
                    active_backend = GpuBackend::Software2d;
                }
            }
        }
        Self {
            backend: active_backend,
            sandbox: SandboxPolicy::for_current_os(),
            framebuffer: ScanoutFramebuffer::new(16, 16),
            running: true,
            rutabaga: runtime,
            backend_fallback: fallback,
        }
    }

    /// Whether the native `rutabaga_gfx` runtime is active.
    pub fn has_native_runtime(&self) -> bool {
        self.rutabaga.is_some()
    }

    pub fn handle_command(&mut self, cmd: GpuCommand) -> GpuResponse {
        match cmd {
            GpuCommand::Ping => GpuResponse::Pong,
            GpuCommand::CreateResource2d { width, height } => {
                if width == 0 || height == 0 || width > 8192 || height > 8192 {
                    return GpuResponse::Error("invalid scanout dimensions".into());
                }
                self.framebuffer = ScanoutFramebuffer::new(width, height);
                GpuResponse::Ok
            }
            GpuCommand::WritePixel { x, y, rgba } => {
                self.framebuffer.write_pixel(x, y, rgba);
                GpuResponse::Ok
            }
            GpuCommand::FillRect {
                x,
                y,
                width,
                height,
                rgba,
            } => {
                self.framebuffer.fill_rect(x, y, width, height, rgba);
                GpuResponse::Ok
            }
            GpuCommand::GetFramebuffer => GpuResponse::Framebuffer {
                width: self.framebuffer.width,
                height: self.framebuffer.height,
                pixels: self.framebuffer.pixels.clone(),
            },
            GpuCommand::PresentFrame {
                width,
                height,
                pixels,
            } => {
                let expected = (width as usize)
                    .checked_mul(height as usize)
                    .and_then(|px| px.checked_mul(4));
                if width == 0
                    || height == 0
                    || width > 8192
                    || height > 8192
                    || expected != Some(pixels.len())
                {
                    return GpuResponse::Error(
                        "invalid presented frame dimensions or payload".into(),
                    );
                }
                self.framebuffer = ScanoutFramebuffer {
                    width,
                    height,
                    pixels,
                    frame_count: self.framebuffer.frame_count,
                };
                self.framebuffer.flush();
                GpuResponse::Ok
            }
            GpuCommand::ResourceFlush => GpuResponse::Flushed {
                frame_count: self.framebuffer.flush(),
            },
            GpuCommand::Shutdown => {
                self.running = false;
                GpuResponse::Ok
            }
        }
    }

    /// Accept and process a single framed `GpuCommand` over a TCP/IPC listener.
    pub fn serve_one(&mut self, listener: &TcpListener) -> Result<(), String> {
        let (mut stream, _) = listener.accept().map_err(|e| e.to_string())?;
        self.handle_stream(&mut stream)
    }

    pub fn handle_stream(&mut self, stream: &mut TcpStream) -> Result<(), String> {
        let raw = read_frame(stream).map_err(|e| e.to_string())?;
        let cmd = GpuCommand::decode(&raw).map_err(|e| e.to_string())?;
        let resp = self.handle_command(cmd);
        write_frame(stream, &resp.encode()).map_err(|e| e.to_string())
    }

    /// Serve multiple pipelined `GpuCommand` frames on a single persistent TCP connection
    /// until the client disconnects or sends `Shutdown`.
    pub fn handle_connection(&mut self, stream: &mut TcpStream) {
        let _ = stream.set_nodelay(true);
        while self.running {
            let Ok(raw) = read_frame(stream) else {
                break;
            };
            let Ok(cmd) = GpuCommand::decode(&raw) else {
                let _ = write_frame(
                    stream,
                    &GpuResponse::Error("invalid command frame".into()).encode(),
                );
                break;
            };
            let resp = self.handle_command(cmd);
            if write_frame(stream, &resp.encode()).is_err() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scanout_framebuffer_writes_and_flushes() {
        let mut fb = ScanoutFramebuffer::new(64, 64);
        fb.write_pixel(1, 2, [255, 0, 128, 255]);
        let off = ((2 * 64 + 1) * 4) as usize;
        assert_eq!(&fb.pixels[off..off + 4], &[255, 0, 128, 255]);
        assert_eq!(fb.flush(), 1);
    }

    #[test]
    fn gpu_worker_ipc_roundtrip() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = std::thread::spawn(move || {
            let mut s = TcpStream::connect(addr).unwrap();
            write_frame(
                &mut s,
                &GpuCommand::CreateResource2d {
                    width: 32,
                    height: 32,
                }
                .encode(),
            )
            .unwrap();
            assert_eq!(
                GpuResponse::decode(&read_frame(&mut s).unwrap()).unwrap(),
                GpuResponse::Ok
            );

            let mut s = TcpStream::connect(addr).unwrap();
            write_frame(
                &mut s,
                &GpuCommand::WritePixel {
                    x: 4,
                    y: 5,
                    rgba: [1, 2, 3, 255],
                }
                .encode(),
            )
            .unwrap();
            assert_eq!(
                GpuResponse::decode(&read_frame(&mut s).unwrap()).unwrap(),
                GpuResponse::Ok
            );

            let mut s = TcpStream::connect(addr).unwrap();
            write_frame(
                &mut s,
                &GpuCommand::FillRect {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 2,
                    rgba: [9, 8, 7, 255],
                }
                .encode(),
            )
            .unwrap();
            assert_eq!(
                GpuResponse::decode(&read_frame(&mut s).unwrap()).unwrap(),
                GpuResponse::Ok
            );

            let mut s = TcpStream::connect(addr).unwrap();
            write_frame(&mut s, &GpuCommand::GetFramebuffer.encode()).unwrap();
            match GpuResponse::decode(&read_frame(&mut s).unwrap()).unwrap() {
                GpuResponse::Framebuffer {
                    width,
                    height,
                    pixels,
                } => {
                    assert_eq!((width, height), (32, 32));
                    assert_eq!(&pixels[0..4], &[9, 8, 7, 255]);
                }
                other => panic!("unexpected gpu response: {other:?}"),
            }

            let mut s = TcpStream::connect(addr).unwrap();
            write_frame(&mut s, &GpuCommand::ResourceFlush.encode()).unwrap();
            assert_eq!(
                GpuResponse::decode(&read_frame(&mut s).unwrap()).unwrap(),
                GpuResponse::Flushed { frame_count: 1 }
            );
        });

        let mut server = GpuWorkerServer::new(GpuBackend::Software2d);
        server.serve_one(&listener).unwrap();
        server.serve_one(&listener).unwrap();
        server.serve_one(&listener).unwrap();
        server.serve_one(&listener).unwrap();
        server.serve_one(&listener).unwrap();
        client.join().unwrap();
        assert_eq!(server.framebuffer.frame_count, 1);
    }

    #[test]
    fn presented_frame_replaces_scanout_and_rejects_bad_payload() {
        let mut server = GpuWorkerServer::new(GpuBackend::Software2d);
        let frame = vec![
            10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
        ];
        assert_eq!(
            server.handle_command(GpuCommand::PresentFrame {
                width: 2,
                height: 2,
                pixels: frame.clone(),
            }),
            GpuResponse::Ok
        );
        match server.handle_command(GpuCommand::GetFramebuffer) {
            GpuResponse::Framebuffer {
                width,
                height,
                pixels,
            } => {
                assert_eq!((width, height), (2, 2));
                assert_eq!(pixels, frame);
            }
            other => panic!("unexpected response: {other:?}"),
        }
        assert_eq!(server.framebuffer.frame_count, 1);
        assert!(matches!(
            server.handle_command(GpuCommand::PresentFrame {
                width: 2,
                height: 2,
                pixels: vec![0; 4],
            }),
            GpuResponse::Error(_)
        ));
    }

    #[test]
    fn host_defaults_are_well_defined() {
        let _ = SandboxPolicy::for_current_os();
        let _ = preferred_display_handle();
    }

    #[test]
    fn backend_names_parse_and_display() {
        assert_eq!(
            GpuBackend::parse("software2d"),
            Some(GpuBackend::Software2d)
        );
        assert_eq!(GpuBackend::parse("Software"), Some(GpuBackend::Software2d));
        assert_eq!(GpuBackend::parse("venus"), Some(GpuBackend::Venus));
        assert_eq!(GpuBackend::parse("lavapipe"), Some(GpuBackend::Lavapipe));
        assert_eq!(GpuBackend::parse("gfxstream"), Some(GpuBackend::Gfxstream));
        assert_eq!(GpuBackend::parse("metal"), None);
        assert_eq!("venus".parse::<GpuBackend>().unwrap(), GpuBackend::Venus);
        assert!("metal".parse::<GpuBackend>().is_err());
        assert_eq!(GpuBackend::Lavapipe.to_string(), "lavapipe");
    }

    #[test]
    fn missing_native_library_falls_back_to_software2d() {
        let missing = Path::new("zubero-definitely-missing-rutabaga-library-xyz");
        let server = GpuWorkerServer::with_rutabaga_library(GpuBackend::Venus, Some(missing));
        assert_eq!(server.backend, GpuBackend::Software2d);
        assert!(!server.has_native_runtime());
        assert!(server.rutabaga.is_none());
        let reason = server.backend_fallback.as_deref().unwrap_or_default();
        assert!(reason.contains("venus"), "unexpected reason: {reason}");
        assert!(
            reason.contains("zubero-definitely-missing"),
            "unexpected reason: {reason}"
        );
    }
}
