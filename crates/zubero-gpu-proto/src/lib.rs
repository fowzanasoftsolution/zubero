//! Shared binary IPC protocol for `zubero-vmm <-> zubero-gpu-worker <-> zubero-ui/cli`.

use std::fmt;
use std::io::{Read, Write};

/// Frame magic (`"ZUBR"`).
pub const FRAME_MAGIC: [u8; 4] = *b"ZUBR";
/// Protocol version.
pub const PROTO_VERSION: u16 = 1;
/// Maximum allowed IPC payload size (16 MiB).
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

/// Zero-copy display handle kind exported by `zubero-gpu-worker`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayHandleKind {
    DmaBuf = 1,
    IoSurface = 2,
    DxgiShared = 3,
    ShmFallback = 4,
}

/// Control IPC request sent by `zubero-ui` / `zubero-cli` to `zubero-vmm`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlRequest {
    Ping,
    GetStatus,
    Pause,
    Resume,
    Stop,
    RequestSnapshot { path: String },
    RestoreSnapshot { path: String },
    SetBalloonTarget { pages: u32 },
    InjectInput { events: Vec<(u16, u16, i32)> },
}

/// Control IPC response returned by `zubero-vmm`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlResponse {
    Pong,
    Status {
        running: bool,
        paused: bool,
        memory_bytes: u64,
        dirty_pages: u64,
        backend: String,
    },
    Ack,
    Error(String),
}

/// GPU worker IPC command sent by `zubero-vmm` to `zubero-gpu-worker`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuCommand {
    Ping,
    CreateResource2d {
        width: u32,
        height: u32,
    },
    WritePixel {
        x: u32,
        y: u32,
        rgba: [u8; 4],
    },
    FillRect {
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        rgba: [u8; 4],
    },
    GetFramebuffer,
    PresentFrame {
        width: u32,
        height: u32,
        pixels: Vec<u8>,
    },
    ResourceFlush,
    Shutdown,
}

/// GPU worker IPC response returned to `zubero-vmm`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuResponse {
    Pong,
    Ok,
    Flushed {
        frame_count: u64,
    },
    Framebuffer {
        width: u32,
        height: u32,
        pixels: Vec<u8>,
    },
    Error(String),
}

impl GpuCommand {
    pub fn encode(&self) -> Vec<u8> {
        let mut p = Vec::new();
        match self {
            Self::Ping => p.push(1),
            Self::CreateResource2d { width, height } => {
                p.push(2);
                p.extend_from_slice(&width.to_le_bytes());
                p.extend_from_slice(&height.to_le_bytes());
            }
            Self::WritePixel { x, y, rgba } => {
                p.push(3);
                p.extend_from_slice(&x.to_le_bytes());
                p.extend_from_slice(&y.to_le_bytes());
                p.extend_from_slice(rgba);
            }
            Self::ResourceFlush => p.push(4),
            Self::Shutdown => p.push(5),
            Self::FillRect {
                x,
                y,
                width,
                height,
                rgba,
            } => {
                p.push(6);
                p.extend_from_slice(&x.to_le_bytes());
                p.extend_from_slice(&y.to_le_bytes());
                p.extend_from_slice(&width.to_le_bytes());
                p.extend_from_slice(&height.to_le_bytes());
                p.extend_from_slice(rgba);
            }
            Self::GetFramebuffer => p.push(7),
            Self::PresentFrame {
                width,
                height,
                pixels,
            } => {
                p.push(8);
                p.extend_from_slice(&width.to_le_bytes());
                p.extend_from_slice(&height.to_le_bytes());
                p.extend_from_slice(&(pixels.len() as u32).to_le_bytes());
                p.extend_from_slice(pixels);
            }
        }
        p
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let &tag = src.first().ok_or(ProtoError::Truncated)?;
        match tag {
            1 => Ok(Self::Ping),
            2 => {
                if src.len() < 9 {
                    return Err(ProtoError::Truncated);
                }
                Ok(Self::CreateResource2d {
                    width: u32::from_le_bytes(src[1..5].try_into().unwrap()),
                    height: u32::from_le_bytes(src[5..9].try_into().unwrap()),
                })
            }
            3 => {
                if src.len() < 13 {
                    return Err(ProtoError::Truncated);
                }
                Ok(Self::WritePixel {
                    x: u32::from_le_bytes(src[1..5].try_into().unwrap()),
                    y: u32::from_le_bytes(src[5..9].try_into().unwrap()),
                    rgba: src[9..13].try_into().unwrap(),
                })
            }
            4 => Ok(Self::ResourceFlush),
            5 => Ok(Self::Shutdown),
            6 => {
                if src.len() < 21 {
                    return Err(ProtoError::Truncated);
                }
                Ok(Self::FillRect {
                    x: u32::from_le_bytes(src[1..5].try_into().unwrap()),
                    y: u32::from_le_bytes(src[5..9].try_into().unwrap()),
                    width: u32::from_le_bytes(src[9..13].try_into().unwrap()),
                    height: u32::from_le_bytes(src[13..17].try_into().unwrap()),
                    rgba: src[17..21].try_into().unwrap(),
                })
            }
            7 => Ok(Self::GetFramebuffer),
            8 => {
                if src.len() < 13 {
                    return Err(ProtoError::Truncated);
                }
                let width = u32::from_le_bytes(src[1..5].try_into().unwrap());
                let height = u32::from_le_bytes(src[5..9].try_into().unwrap());
                let plen = u32::from_le_bytes(src[9..13].try_into().unwrap()) as usize;
                if src.len() < 13 + plen {
                    return Err(ProtoError::Truncated);
                }
                Ok(Self::PresentFrame {
                    width,
                    height,
                    pixels: src[13..13 + plen].to_vec(),
                })
            }
            other => Err(ProtoError::UnknownTag(other)),
        }
    }
}

impl GpuResponse {
    pub fn encode(&self) -> Vec<u8> {
        let mut p = Vec::new();
        match self {
            Self::Pong => p.push(1),
            Self::Ok => p.push(2),
            Self::Flushed { frame_count } => {
                p.push(3);
                p.extend_from_slice(&frame_count.to_le_bytes());
            }
            Self::Error(msg) => {
                p.push(4);
                push_str(&mut p, msg);
            }
            Self::Framebuffer {
                width,
                height,
                pixels,
            } => {
                p.push(5);
                p.extend_from_slice(&width.to_le_bytes());
                p.extend_from_slice(&height.to_le_bytes());
                p.extend_from_slice(&(pixels.len() as u32).to_le_bytes());
                p.extend_from_slice(pixels);
            }
        }
        p
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let &tag = src.first().ok_or(ProtoError::Truncated)?;
        let mut pos = 1;
        match tag {
            1 => Ok(Self::Pong),
            2 => Ok(Self::Ok),
            3 => {
                if src.len() < 9 {
                    return Err(ProtoError::Truncated);
                }
                Ok(Self::Flushed {
                    frame_count: u64::from_le_bytes(src[1..9].try_into().unwrap()),
                })
            }
            4 => Ok(Self::Error(read_str(src, &mut pos)?)),
            5 => {
                if src.len() < 13 {
                    return Err(ProtoError::Truncated);
                }
                let width = u32::from_le_bytes(src[1..5].try_into().unwrap());
                let height = u32::from_le_bytes(src[5..9].try_into().unwrap());
                let plen = u32::from_le_bytes(src[9..13].try_into().unwrap()) as usize;
                if src.len() < 13 + plen {
                    return Err(ProtoError::Truncated);
                }
                Ok(Self::Framebuffer {
                    width,
                    height,
                    pixels: src[13..13 + plen].to_vec(),
                })
            }
            other => Err(ProtoError::UnknownTag(other)),
        }
    }
}

/// Protocol encoding/decoding error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtoError {
    BadMagic,
    VersionMismatch(u16),
    FrameTooLarge(usize),
    Truncated,
    UnknownTag(u8),
    InvalidUtf8,
    Io(String),
}

impl fmt::Display for ProtoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadMagic => write!(f, "invalid IPC frame magic"),
            Self::VersionMismatch(v) => write!(f, "IPC version mismatch: {v}"),
            Self::FrameTooLarge(n) => write!(f, "IPC frame too large: {n}"),
            Self::Truncated => write!(f, "truncated IPC frame"),
            Self::UnknownTag(t) => write!(f, "unknown IPC message tag: {t}"),
            Self::InvalidUtf8 => write!(f, "invalid UTF-8 in IPC string"),
            Self::Io(e) => write!(f, "IPC I/O error: {e}"),
        }
    }
}

impl std::error::Error for ProtoError {}

fn push_str(buf: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    buf.extend_from_slice(&(b.len() as u32).to_le_bytes());
    buf.extend_from_slice(b);
}

fn read_str(src: &[u8], pos: &mut usize) -> Result<String, ProtoError> {
    if *pos + 4 > src.len() {
        return Err(ProtoError::Truncated);
    }
    let len = u32::from_le_bytes(src[*pos..*pos + 4].try_into().unwrap()) as usize;
    *pos += 4;
    if *pos + len > src.len() {
        return Err(ProtoError::Truncated);
    }
    let s = std::str::from_utf8(&src[*pos..*pos + len])
        .map_err(|_| ProtoError::InvalidUtf8)?
        .to_string();
    *pos += len;
    Ok(s)
}

impl ControlRequest {
    pub fn encode(&self) -> Vec<u8> {
        let mut p = Vec::new();
        match self {
            Self::Ping => p.push(1),
            Self::GetStatus => p.push(2),
            Self::Pause => p.push(3),
            Self::Resume => p.push(4),
            Self::Stop => p.push(5),
            Self::RequestSnapshot { path } => {
                p.push(6);
                push_str(&mut p, path);
            }
            Self::RestoreSnapshot { path } => {
                p.push(8);
                push_str(&mut p, path);
            }
            Self::SetBalloonTarget { pages } => {
                p.push(7);
                p.extend_from_slice(&pages.to_le_bytes());
            }
            Self::InjectInput { events } => {
                p.push(9);
                p.extend_from_slice(&(events.len() as u32).to_le_bytes());
                for &(t, c, v) in events {
                    p.extend_from_slice(&t.to_le_bytes());
                    p.extend_from_slice(&c.to_le_bytes());
                    p.extend_from_slice(&v.to_le_bytes());
                }
            }
        }
        p
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let &tag = src.first().ok_or(ProtoError::Truncated)?;
        let mut pos = 1;
        match tag {
            1 => Ok(Self::Ping),
            2 => Ok(Self::GetStatus),
            3 => Ok(Self::Pause),
            4 => Ok(Self::Resume),
            5 => Ok(Self::Stop),
            6 => Ok(Self::RequestSnapshot {
                path: read_str(src, &mut pos)?,
            }),
            7 => {
                if pos + 4 > src.len() {
                    return Err(ProtoError::Truncated);
                }
                let pages = u32::from_le_bytes(src[pos..pos + 4].try_into().unwrap());
                Ok(Self::SetBalloonTarget { pages })
            }
            8 => Ok(Self::RestoreSnapshot {
                path: read_str(src, &mut pos)?,
            }),
            9 => {
                if pos + 4 > src.len() {
                    return Err(ProtoError::Truncated);
                }
                let count = u32::from_le_bytes(src[pos..pos + 4].try_into().unwrap()) as usize;
                pos += 4;
                if pos + count * 8 > src.len() {
                    return Err(ProtoError::Truncated);
                }
                let mut events = Vec::with_capacity(count);
                for _ in 0..count {
                    let t = u16::from_le_bytes(src[pos..pos + 2].try_into().unwrap());
                    let c = u16::from_le_bytes(src[pos + 2..pos + 4].try_into().unwrap());
                    let v = i32::from_le_bytes(src[pos + 4..pos + 8].try_into().unwrap());
                    pos += 8;
                    events.push((t, c, v));
                }
                Ok(Self::InjectInput { events })
            }
            other => Err(ProtoError::UnknownTag(other)),
        }
    }
}

impl ControlResponse {
    pub fn encode(&self) -> Vec<u8> {
        let mut p = Vec::new();
        match self {
            Self::Pong => p.push(1),
            Self::Status {
                running,
                paused,
                memory_bytes,
                dirty_pages,
                backend,
            } => {
                p.push(2);
                p.push(*running as u8);
                p.push(*paused as u8);
                p.extend_from_slice(&memory_bytes.to_le_bytes());
                p.extend_from_slice(&dirty_pages.to_le_bytes());
                push_str(&mut p, backend);
            }
            Self::Ack => p.push(3),
            Self::Error(msg) => {
                p.push(4);
                push_str(&mut p, msg);
            }
        }
        p
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let &tag = src.first().ok_or(ProtoError::Truncated)?;
        let mut pos = 1;
        match tag {
            1 => Ok(Self::Pong),
            2 => {
                if pos + 18 > src.len() {
                    return Err(ProtoError::Truncated);
                }
                let running = src[pos] != 0;
                let paused = src[pos + 1] != 0;
                let memory_bytes = u64::from_le_bytes(src[pos + 2..pos + 10].try_into().unwrap());
                let dirty_pages = u64::from_le_bytes(src[pos + 10..pos + 18].try_into().unwrap());
                pos += 18;
                let backend = read_str(src, &mut pos)?;
                Ok(Self::Status {
                    running,
                    paused,
                    memory_bytes,
                    dirty_pages,
                    backend,
                })
            }
            3 => Ok(Self::Ack),
            4 => Ok(Self::Error(read_str(src, &mut pos)?)),
            other => Err(ProtoError::UnknownTag(other)),
        }
    }
}

/// Write a framed binary message (`ZUBR` + version + len + payload).
pub fn write_frame<W: Write>(writer: &mut W, payload: &[u8]) -> Result<(), ProtoError> {
    if payload.len() > MAX_FRAME_LEN {
        return Err(ProtoError::FrameTooLarge(payload.len()));
    }
    let mut header = [0u8; 10];
    header[0..4].copy_from_slice(&FRAME_MAGIC);
    header[4..6].copy_from_slice(&PROTO_VERSION.to_le_bytes());
    header[6..10].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    writer
        .write_all(&header)
        .and_then(|_| writer.write_all(payload))
        .and_then(|_| writer.flush())
        .map_err(|e| ProtoError::Io(e.to_string()))
}

/// Read a framed binary message and verify magic, version, and size bounds.
pub fn read_frame<R: Read>(reader: &mut R) -> Result<Vec<u8>, ProtoError> {
    let mut header = [0u8; 10];
    reader
        .read_exact(&mut header)
        .map_err(|e| ProtoError::Io(e.to_string()))?;
    if header[0..4] != FRAME_MAGIC {
        return Err(ProtoError::BadMagic);
    }
    let version = u16::from_le_bytes(header[4..6].try_into().unwrap());
    if version != PROTO_VERSION {
        return Err(ProtoError::VersionMismatch(version));
    }
    let len = u32::from_le_bytes(header[6..10].try_into().unwrap()) as usize;
    if len > MAX_FRAME_LEN {
        return Err(ProtoError::FrameTooLarge(len));
    }
    let mut payload = vec![0u8; len];
    reader
        .read_exact(&mut payload)
        .map_err(|e| ProtoError::Io(e.to_string()))?;
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn control_request_and_response_frame_roundtrip() {
        let req = ControlRequest::RequestSnapshot {
            path: "state.snap".into(),
        };
        let mut buf = Vec::new();
        write_frame(&mut buf, &req.encode()).unwrap();
        let raw = read_frame(&mut Cursor::new(&buf)).unwrap();
        assert_eq!(ControlRequest::decode(&raw).unwrap(), req);

        let resp = ControlResponse::Status {
            running: true,
            paused: false,
            memory_bytes: 512 * 1024 * 1024,
            dirty_pages: 42,
            backend: "software".into(),
        };
        let mut rbuf = Vec::new();
        write_frame(&mut rbuf, &resp.encode()).unwrap();
        let rraw = read_frame(&mut Cursor::new(&rbuf)).unwrap();
        assert_eq!(ControlResponse::decode(&rraw).unwrap(), resp);
    }

    #[test]
    fn gpu_commands_roundtrip_including_present_frame() {
        let cmds = vec![
            GpuCommand::Ping,
            GpuCommand::CreateResource2d {
                width: 64,
                height: 32,
            },
            GpuCommand::WritePixel {
                x: 1,
                y: 2,
                rgba: [3, 4, 5, 6],
            },
            GpuCommand::FillRect {
                x: 1,
                y: 2,
                width: 3,
                height: 4,
                rgba: [7, 8, 9, 10],
            },
            GpuCommand::GetFramebuffer,
            GpuCommand::PresentFrame {
                width: 2,
                height: 1,
                pixels: vec![1, 2, 3, 4, 5, 6, 7, 8],
            },
            GpuCommand::ResourceFlush,
            GpuCommand::Shutdown,
        ];
        for cmd in cmds {
            assert_eq!(GpuCommand::decode(&cmd.encode()).unwrap(), cmd);
        }
    }

    #[test]
    fn rejects_bad_magic_and_version() {
        let mut bad = vec![0u8; 10];
        bad[0..4].copy_from_slice(b"NOPE");
        assert_eq!(
            read_frame(&mut Cursor::new(&bad)),
            Err(ProtoError::BadMagic)
        );

        let mut bad_ver = vec![0u8; 10];
        bad_ver[0..4].copy_from_slice(&FRAME_MAGIC);
        bad_ver[4..6].copy_from_slice(&99u16.to_le_bytes());
        assert_eq!(
            read_frame(&mut Cursor::new(&bad_ver)),
            Err(ProtoError::VersionMismatch(99))
        );
    }
}
