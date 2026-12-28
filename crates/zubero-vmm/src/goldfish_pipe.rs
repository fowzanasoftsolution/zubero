//! Minimal Goldfish Pipe v2 ACPI MMIO device (`GFSH0003`).
//!
//! Android 15's `allocator@3.0-service.ranchu` opens `/dev/goldfish_pipe_dprctd`
//! (`pipe:refcount`) when allocating GPU color buffers, and `SurfaceFlinger` /
//! `HostConnection` optionally open `pipe:GLProcessPipe` to obtain a unique
//! per-process ID. All main graphics traffic runs over ASG (`gltransport=asg`).
//!
//! Exposing this lightweight v2 device at [`GOLDFISH_PIPE_BASE`] (4 KiB, IRQ
//! [`GOLDFISH_PIPE_IRQ`]) lets `goldfish_pipe.ko` register
//! `/dev/goldfish_pipe_dprctd` cleanly without needing a full QEMU pipe host.

use std::collections::{HashMap, VecDeque};
use zubero_mem::GuestMemoryMap;

pub const GOLDFISH_PIPE_BASE: u64 = 0xD801_0000;
pub const GOLDFISH_PIPE_SIZE: u64 = 0x1000;
pub const GOLDFISH_PIPE_IRQ: u32 = 9;

// Goldfish Pipe v2 MMIO register offsets.
const PIPE_REG_CMD: u64 = 0x00;
const PIPE_REG_SIGNAL_BUFFER_HIGH: u64 = 0x04;
const PIPE_REG_SIGNAL_BUFFER_LOW: u64 = 0x08;
const PIPE_REG_SIGNAL_BUFFER_COUNT: u64 = 0x0C;
const PIPE_REG_OPEN_BUFFER_HIGH: u64 = 0x14;
const PIPE_REG_OPEN_BUFFER_LOW: u64 = 0x18;
const PIPE_REG_VERSION: u64 = 0x24;
const PIPE_REG_GET_SIGNALLED: u64 = 0x20;

const PIPE_VERSION_V2: u32 = 2;
const MAX_BUFFERS_PER_COMMAND: u32 = 336;

// `PipeCmdCode` values from Linux `drivers/platform/goldfish/goldfish_pipe.c`.
const PIPE_CMD_OPEN: u32 = 1;
const PIPE_CMD_CLOSE: u32 = 2;
const PIPE_CMD_POLL: u32 = 3;
const PIPE_CMD_WRITE_BUFFER: u32 = 4;
const PIPE_CMD_WAKE_ON_WRITE: u32 = 5;
const PIPE_CMD_READ_BUFFER: u32 = 6;
const PIPE_CMD_WAKE_ON_READ: u32 = 7;
const PIPE_CMD_WAKE_ON_DONE_IO: u32 = 8;

// `PIPE_POLL_*` bits.
const PIPE_POLL_IN: i32 = 1 << 0;
const PIPE_POLL_OUT: i32 = 1 << 1;

// `PIPE_ERROR_AGAIN` from `goldfish_pipe.h`.
const PIPE_ERROR_AGAIN: i32 = -11;

// Offsets inside `struct goldfish_pipe_command` (verified against Android 15 kernel-ranchu).
const CMD_OFF_ID: u64 = 0x04;
const CMD_OFF_STATUS: u64 = 0x08;
const CMD_OFF_BUFFERS_COUNT: u64 = 0x10;
const CMD_OFF_CONSUMED_SIZE: u64 = 0x14;
const CMD_OFF_PTRS: u64 = 0x18;
const CMD_OFF_SIZES: u64 = CMD_OFF_PTRS + (MAX_BUFFERS_PER_COMMAND as u64) * 8; // 0xA98

#[derive(Debug, Clone)]
struct PipeChannel {
    cmd_buf_paddr: u64,
    service_identified: bool,
    is_sensors: bool,
    rx_queue: VecDeque<u8>,
}

/// Minimal Goldfish Pipe v2 device state.
#[derive(Debug, Clone)]
pub struct GoldfishPipe {
    signal_buf_high: u32,
    signal_buf_low: u32,
    signal_buf_count: u32,
    open_buf_high: u32,
    open_buf_low: u32,
    next_puid: u64,
    channels: HashMap<i32, PipeChannel>,
}

impl Default for GoldfishPipe {
    fn default() -> Self {
        Self {
            signal_buf_high: 0,
            signal_buf_low: 0,
            signal_buf_count: 0,
            open_buf_high: 0,
            open_buf_low: 0,
            next_puid: 1,
            channels: HashMap::new(),
        }
    }
}

impl GoldfishPipe {
    pub fn new() -> Self {
        Self::default()
    }

    fn open_buf_paddr(&self) -> u64 {
        (self.open_buf_low as u64) | ((self.open_buf_high as u64) << 32)
    }

    pub fn mmio_read(&mut self, offset: u64, _size: usize) -> u64 {
        let val = match offset {
            PIPE_REG_VERSION => PIPE_VERSION_V2,
            PIPE_REG_GET_SIGNALLED => 0,
            PIPE_REG_SIGNAL_BUFFER_HIGH => self.signal_buf_high,
            PIPE_REG_SIGNAL_BUFFER_LOW => self.signal_buf_low,
            PIPE_REG_SIGNAL_BUFFER_COUNT => self.signal_buf_count,
            PIPE_REG_OPEN_BUFFER_HIGH => self.open_buf_high,
            PIPE_REG_OPEN_BUFFER_LOW => self.open_buf_low,
            _ => 0,
        };
        if std::env::var_os("ZUBERO_GFX_DEBUG").is_some() && offset != PIPE_REG_GET_SIGNALLED {
            eprintln!("[goldfish-pipe] rd off={offset:#x} -> {val:#x}");
        }
        val as u64
    }

    pub fn mmio_write(&mut self, offset: u64, _size: usize, value: u64, mem: &mut GuestMemoryMap) {
        let val = value as u32;
        static WR_LOG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if std::env::var_os("ZUBERO_GFX_DEBUG").is_some()
            && WR_LOG.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 30
        {
            eprintln!("[goldfish-pipe] wr off={offset:#x} val={val:#x}");
        }
        match offset {
            PIPE_REG_SIGNAL_BUFFER_HIGH => self.signal_buf_high = val,
            PIPE_REG_SIGNAL_BUFFER_LOW => self.signal_buf_low = val,
            PIPE_REG_SIGNAL_BUFFER_COUNT => self.signal_buf_count = val,
            PIPE_REG_OPEN_BUFFER_HIGH => self.open_buf_high = val,
            PIPE_REG_OPEN_BUFFER_LOW => self.open_buf_low = val,
            PIPE_REG_CMD => {
                // Guest writes the pipe channel `id` or `PIPE_CMD_OPEN` (1) to CMD.
                // On v2, `PIPE_REG_CMD` takes the command code; `open_buf_paddr`
                // holds `{u64 cmd_buf_paddr, i32 rw_params_max_count}`.
                self.handle_cmd(val, mem);
            }
            _ => {}
        }
    }

    fn handle_cmd(&mut self, channel_id: u32, mem: &mut GuestMemoryMap) {
        let debug = std::env::var_os("ZUBERO_GFX_DEBUG").is_some();
        let id = channel_id as i32;
        let open_paddr = self.open_buf_paddr();
        let cmd_buf = if let Some(ch) = self.channels.get(&id) {
            ch.cmd_buf_paddr
        } else if open_paddr != 0 {
            mem.read_u64(open_paddr).unwrap_or(0)
        } else {
            0
        };
        if cmd_buf == 0 {
            if debug {
                eprintln!("[goldfish-pipe] id={id} no cmd_buf (open={open_paddr:#x})");
            }
            return;
        }
        let Ok(cmd) = mem.read_u32(cmd_buf) else {
            return;
        };
        let actual_id = mem.read_u32(cmd_buf + CMD_OFF_ID).unwrap_or(channel_id) as i32;
        let id = if self.channels.contains_key(&actual_id) || cmd == PIPE_CMD_OPEN {
            actual_id
        } else {
            id
        };

        static CMD_LOG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if debug && CMD_LOG.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 40 {
            eprintln!("[goldfish-pipe] cmd={cmd} id={id} cmd_buf={cmd_buf:#x}");
        }

        match cmd {
            PIPE_CMD_OPEN => {
                let _ = mem.write_u32(open_paddr + 8, MAX_BUFFERS_PER_COMMAND);
                self.channels.insert(
                    id,
                    PipeChannel {
                        cmd_buf_paddr: cmd_buf,
                        service_identified: false,
                        is_sensors: false,
                        rx_queue: VecDeque::new(),
                    },
                );
                let _ = mem.write_u32(cmd_buf + CMD_OFF_STATUS, 0);
            }
            PIPE_CMD_CLOSE => {
                self.channels.remove(&id);
                let _ = mem.write_u32(cmd_buf + CMD_OFF_STATUS, 0);
            }
            PIPE_CMD_POLL => {
                let mut mask = PIPE_POLL_OUT;
                if let Some(ch) = self.channels.get(&id) {
                    if !ch.rx_queue.is_empty() {
                        mask |= PIPE_POLL_IN;
                    }
                }
                let _ = mem.write_u32(cmd_buf + CMD_OFF_STATUS, mask as u32);
            }
            PIPE_CMD_WRITE_BUFFER => {
                let count = mem
                    .read_u32(cmd_buf + CMD_OFF_BUFFERS_COUNT)
                    .unwrap_or(0)
                    .min(MAX_BUFFERS_PER_COMMAND);
                let mut total = 0u32;
                let mut first_data = Vec::new();
                for i in 0..count {
                    let sz = mem
                        .read_u32(cmd_buf + CMD_OFF_SIZES + (i as u64) * 4)
                        .unwrap_or(0);
                    if i == 0 && sz > 0 && sz <= 256 {
                        if let Ok(p) = mem.read_u64(cmd_buf + CMD_OFF_PTRS) {
                            let mut tmp = vec![0u8; sz as usize];
                            if mem.read_bytes(p, &mut tmp).is_ok() {
                                first_data = tmp;
                            }
                        }
                    }
                    total = total.saturating_add(sz);
                }
                if let Some(ch) = self.channels.get_mut(&id) {
                    ch.cmd_buf_paddr = cmd_buf;
                    if !ch.service_identified && !first_data.is_empty() {
                        let name = String::from_utf8_lossy(&first_data);
                        if debug {
                            eprintln!(
                                "[goldfish-pipe] id={id} open service={:?}",
                                name.trim_end_matches('\0')
                            );
                        }
                        if name.contains("GLProcessPipe") {
                            let puid = self.next_puid;
                            self.next_puid = self.next_puid.saturating_add(1);
                            ch.rx_queue.extend(puid.to_le_bytes());
                        } else if name.contains("qemud:sensors") {
                            ch.is_sensors = true;
                        }
                        ch.service_identified = true;
                    } else if ch.is_sensors && !first_data.is_empty() {
                        let msg = String::from_utf8_lossy(&first_data);
                        if debug {
                            eprintln!("[goldfish-pipe] id={id} sensors tx={msg:?}");
                        }
                        if msg.contains("list-sensors") {
                            // qemud framing: 4-hex-digit length + payload ("0" = no sensors)
                            ch.rx_queue.extend(b"00010");
                        } else if msg.contains("time:") {
                            ch.rx_queue.extend(b"0002ok");
                        }
                    }
                }
                let _ = mem.write_u32(cmd_buf + CMD_OFF_CONSUMED_SIZE, total);
                let _ = mem.write_u32(cmd_buf + CMD_OFF_STATUS, 0);
            }
            PIPE_CMD_READ_BUFFER => {
                let count = mem
                    .read_u32(cmd_buf + CMD_OFF_BUFFERS_COUNT)
                    .unwrap_or(0)
                    .min(MAX_BUFFERS_PER_COMMAND);
                let mut copied = 0u32;
                if let Some(ch) = self.channels.get_mut(&id) {
                    if ch.rx_queue.is_empty() {
                        let _ = mem.write_u32(cmd_buf + CMD_OFF_CONSUMED_SIZE, 0);
                        let _ = mem.write_u32(cmd_buf + CMD_OFF_STATUS, PIPE_ERROR_AGAIN as u32);
                        return;
                    }
                    for i in 0..count {
                        if ch.rx_queue.is_empty() {
                            break;
                        }
                        let ptr = mem
                            .read_u64(cmd_buf + CMD_OFF_PTRS + (i as u64) * 8)
                            .unwrap_or(0);
                        let sz = mem
                            .read_u32(cmd_buf + CMD_OFF_SIZES + (i as u64) * 4)
                            .unwrap_or(0) as usize;
                        let take = sz.min(ch.rx_queue.len());
                        let bytes: Vec<u8> = ch.rx_queue.drain(0..take).collect();
                        let _ = mem.write_bytes(ptr, &bytes);
                        copied += take as u32;
                    }
                }
                let _ = mem.write_u32(cmd_buf + CMD_OFF_CONSUMED_SIZE, copied);
                let _ = mem.write_u32(cmd_buf + CMD_OFF_STATUS, 0);
            }
            PIPE_CMD_WAKE_ON_WRITE | PIPE_CMD_WAKE_ON_READ | PIPE_CMD_WAKE_ON_DONE_IO => {
                let _ = mem.write_u32(cmd_buf + CMD_OFF_STATUS, 0);
            }
            _ => {
                let _ = mem.write_u32(cmd_buf + CMD_OFF_STATUS, 0);
            }
        }
    }
}
