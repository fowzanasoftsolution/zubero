//! Sandboxed GPU worker library: backend selection, sandbox policy, IPC server, and 2D scanout backing.

use std::net::{TcpListener, TcpStream};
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
    pub backend: GpuBackend,
    pub sandbox: SandboxPolicy,
    pub framebuffer: ScanoutFramebuffer,
    pub running: bool,
}

impl GpuWorkerServer {
    pub fn new(backend: GpuBackend) -> Self {
        Self {
            backend,
            sandbox: SandboxPolicy::for_current_os(),
            framebuffer: ScanoutFramebuffer::new(16, 16),
            running: true,
        }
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
    fn host_defaults_are_well_defined() {
        let _ = SandboxPolicy::for_current_os();
        let _ = preferred_display_handle();
    }
}
