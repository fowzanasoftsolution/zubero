//! Address Space Graphics (ASG) ring-buffer transport and minimal host
//! `renderControl` responder for Android 15 ranchu guests running with
//! `androidboot.hardware.gltransport=asg`.
//!
//! Layout matches AOSP gfxstream `address_space_graphics_types.h` and
//! `ring_buffer.h`:
//! - Each ASG context allocates a 3-page (`0x3000` B) ring storage block and
//!   a power-of-two shared transfer buffer (`0x10_0000` B = 1 MiB) from the
//!   Goldfish address-space BAR1 area (`0xC000_0000`).
//! - Ring pages sit at `+0x0000` (`to_host`), `+0x1000` (`to_host_large_xfer`),
//!   and `+0x2000` (`from_host_large_xfer`).
//! - Within each ring page: `write_pos` at `0x08`, `read_pos` at `0x40`,
//!   2048-byte `buf` at `0x80`, `host_state` at `0x880`, and `ring_config[7]`
//!   at `0x884`.

use std::collections::HashMap;
use zubero_mem::GuestMemoryMap;

use crate::goldfish::GOLDFISH_AS_AREA_BASE;

/// `sizeof(asg_ring_storage)`: 3 x 4 KiB ring pages.
pub const ASG_RING_STORAGE_SIZE: u64 = 0x3000;
/// Shared transfer buffer size per context (must be power of two and multiple
/// of [`ASG_FLUSH_INTERVAL`]).
pub const ASG_BUFFER_SIZE: u64 = 0x0010_0000; // 1 MiB
/// Default `flush_interval` step size written into `ring_config`.
pub const ASG_FLUSH_INTERVAL: u32 = 4096;

/// Subdevice type IDs from `address_space_device.h`.
pub const SUBDEVICE_GRAPHICS: u64 = 0;

/// ASG ping commands (`enum asg_command`).
pub const ASG_GET_RING: u64 = 0;
pub const ASG_GET_BUFFER: u64 = 1;
pub const ASG_SET_VERSION: u64 = 2;
pub const ASG_NOTIFY_AVAILABLE: u64 = 3;
pub const ASG_GET_CONFIG: u64 = 4;

/// Host state values (`enum asg_host_state`).
pub const ASG_HOST_STATE_NEED_NOTIFY: u32 = 0;
pub const ASG_HOST_STATE_CAN_CONSUME: u32 = 1;
pub const ASG_HOST_STATE_EXIT: u32 = 2;
pub const ASG_HOST_STATE_RENDERING: u32 = 4;

const ASG_HOST_VERSION: u64 = 1;

// Offsets inside `struct asg_ring_storage`.
const TO_HOST_OFF: u64 = 0x0000;
const TO_HOST_LARGE_OFF: u64 = 0x1000;
const FROM_HOST_LARGE_OFF: u64 = 0x2000;

// Offsets inside `struct ring_buffer`.
const RING_WRITE_POS_OFF: u64 = 0x0008;
const RING_READ_POS_OFF: u64 = 0x0040;
const RING_BUF_OFF: u64 = 0x0080;
const RING_BUF_LEN: u32 = 2048;
const RING_BUF_MASK: u32 = RING_BUF_LEN - 1;
const RING_STATE_OFF: u64 = 0x0880;
const RING_CONFIG_OFF: u64 = 0x0884;

// Minimal `renderControl` opcodes (from gfxstream `renderControl_opcodes.h`).
const OP_RC_GET_RENDERER_VERSION: u32 = 10000;
const OP_RC_GET_EGL_VERSION: u32 = 10001;
const OP_RC_QUERY_EGL_STRING: u32 = 10002;
const OP_RC_GET_GL_STRING: u32 = 10003;
const OP_RC_GET_NUM_CONFIGS: u32 = 10004;
const OP_RC_GET_FB_PARAM: u32 = 10007;
const OP_RC_CREATE_CONTEXT: u32 = 10008;
const OP_RC_DESTROY_CONTEXT: u32 = 10009;
const OP_RC_CREATE_WINDOW_SURFACE: u32 = 10010;
const OP_RC_DESTROY_WINDOW_SURFACE: u32 = 10011;
const OP_RC_CREATE_COLOR_BUFFER: u32 = 10012;
const OP_RC_OPEN_COLOR_BUFFER: u32 = 10013;
const OP_RC_CLOSE_COLOR_BUFFER: u32 = 10014;
const OP_RC_SET_WINDOW_COLOR_BUFFER: u32 = 10015;
const OP_RC_FLUSH_WINDOW_COLOR_BUFFER: u32 = 10016;
const OP_RC_MAKE_CURRENT: u32 = 10017;
const OP_RC_FB_POST: u32 = 10018;
const OP_RC_FB_SET_SWAP_INTERVAL: u32 = 10019;
const OP_RC_COLOR_BUFFER_CACHE_FLUSH: u32 = 10022;
const OP_RC_READ_COLOR_BUFFER: u32 = 10023;
const OP_RC_UPDATE_COLOR_BUFFER: u32 = 10024;
const OP_RC_OPEN_COLOR_BUFFER_2: u32 = 10025;
const OP_RC_SELECT_CHECKSUM_HELPER: u32 = 10028;
const OP_RC_FLUSH_WINDOW_COLOR_BUFFER_ASYNC: u32 = 10031;
const OP_RC_SET_PUID: u32 = 10033;
const OP_RC_UPDATE_COLOR_BUFFER_DMA: u32 = 10034;
const OP_RC_CREATE_COLOR_BUFFER_DMA: u32 = 10035;
const OP_RC_COMPOSE: u32 = 10037;
const OP_RC_CREATE_DISPLAY: u32 = 10038;
const OP_RC_DESTROY_DISPLAY: u32 = 10039;
const OP_RC_SET_DISPLAY_COLOR_BUFFER: u32 = 10040;
const OP_RC_GET_DISPLAY_COLOR_BUFFER: u32 = 10041;
const OP_RC_GET_COLOR_BUFFER_DISPLAY: u32 = 10042;
const OP_RC_GET_DISPLAY_POSE: u32 = 10043;
const OP_RC_SET_DISPLAY_POSE: u32 = 10044;
const OP_RC_SET_COLOR_BUFFER_VULKAN_MODE: u32 = 10045;
const OP_RC_CREATE_COLOR_BUFFER_WITH_HANDLE: u32 = 10048;
const OP_RC_CREATE_BUFFER: u32 = 10049;
const OP_RC_CLOSE_BUFFER: u32 = 10050;
const OP_RC_SET_COLOR_BUFFER_VULKAN_MODE_2: u32 = 10051;
const OP_RC_CREATE_BUFFER_2: u32 = 10053;
const OP_RC_FLUSH_WINDOW_COLOR_BUFFER_ASYNC_WITH_FRAME_NUMBER: u32 = 10055;
const OP_RC_SET_TRACING_FOR_PUID: u32 = 10056;
const OP_RC_COMPOSE_ASYNC: u32 = 10058;
const OP_RC_COMPOSE_WITHOUT_POST: u32 = 10060;
const OP_RC_COMPOSE_ASYNC_WITHOUT_POST: u32 = 10061;
const OP_RC_CREATE_DISPLAY_BY_ID: u32 = 10062;
const OP_RC_SET_DISPLAY_POSE_DPI: u32 = 10063;
const OP_RC_GET_FB_DISPLAY_CONFIGS_COUNT: u32 = 10065;
const OP_RC_GET_FB_DISPLAY_CONFIGS_PARAM: u32 = 10066;
const OP_RC_GET_FB_DISPLAY_ACTIVE_CONFIG: u32 = 10067;
const OP_RC_SET_PROCESS_METADATA: u32 = 10068;
const OP_RC_GET_HOST_EXTENSIONS_STRING: u32 = 10069;

const DEFAULT_DISPLAY_W: i32 = 720;
const DEFAULT_DISPLAY_H: i32 = 1280;
const DEFAULT_DISPLAY_DPI: i32 = 320;
const DEFAULT_DISPLAY_FPS: i32 = 60;

/// Per-handle ASG graphics context state.
#[derive(Debug, Clone)]
pub struct AsgContext {
    pub handle: u32,
    pub ring_offset: u64,
    pub ring_size: u64,
    pub buf_offset: u64,
    pub buf_size: u64,
    pub version: u32,
    pub active: bool,
    client_flags_consumed: bool,
    pending_in: Vec<u8>,
    /// Queued `from_host_large_xfer` bytes awaiting space in the guest's
    /// shared ring buffer (large replies such as raw color-buffer reads can
    /// exceed the ring capacity and must be streamed as the guest consumes).
    pending_out: Vec<u8>,
    pending_out_pos: usize,
    next_cb: u32,
    next_display: u32,
    display_cb: HashMap<u32, u32>,
    display_pose: HashMap<u32, (i32, i32, u32, u32)>,
}

impl AsgContext {
    pub fn new(handle: u32, ring_offset: u64, buf_offset: u64) -> Self {
        Self {
            handle,
            ring_offset,
            ring_size: ASG_RING_STORAGE_SIZE,
            buf_offset,
            buf_size: ASG_BUFFER_SIZE,
            version: ASG_HOST_VERSION as u32,
            active: false,
            client_flags_consumed: false,
            pending_in: Vec::new(),
            pending_out: Vec::new(),
            pending_out_pos: 0,
            next_cb: 1,
            next_display: 1,
            display_cb: HashMap::new(),
            display_pose: HashMap::new(),
        }
    }

    fn ring_gpa(&self) -> u64 {
        GOLDFISH_AS_AREA_BASE + self.ring_offset
    }

    fn buf_gpa(&self) -> u64 {
        GOLDFISH_AS_AREA_BASE + self.buf_offset
    }

    /// Initialize the shared `asg_ring_storage` pages and `ring_config` in
    /// guest BAR1 memory when the context is first created.
    pub fn init_shared_memory(&self, mem: &mut GuestMemoryMap) {
        let zeros = vec![0u8; ASG_RING_STORAGE_SIZE as usize];
        let _ = mem.write_bytes(self.ring_gpa(), &zeros);
        self.write_config(mem);
        let _ = mem.write_u32(
            self.ring_gpa() + TO_HOST_OFF + RING_STATE_OFF,
            ASG_HOST_STATE_CAN_CONSUME,
        );
    }

    /// Write default `asg_ring_config` into `to_host.config[0..7]`.
    pub fn write_config(&self, mem: &mut GuestMemoryMap) {
        let cfg_gpa = self.ring_gpa() + TO_HOST_OFF + RING_CONFIG_OFF;
        let words: [u32; 7] = [
            self.buf_size as u32, // buffer_size
            ASG_FLUSH_INTERVAL,   // flush_interval
            0,                    // host_consumed_pos
            0,                    // guest_write_pos
            1,                    // transfer_mode (1 = type1)
            0,                    // transfer_size
            0,                    // in_error
        ];
        for (i, w) in words.iter().enumerate() {
            let _ = mem.write_u32(cfg_gpa + (i as u64) * 4, *w);
        }
    }

    /// Handle an `ASG_*` ping command on this context.
    /// Returns `(new_offset, new_size, new_metadata)`.
    pub fn handle_ping(
        &mut self,
        mem: &mut GuestMemoryMap,
        offset: u64,
        size: u64,
        metadata: u64,
    ) -> (u64, u64, u64) {
        let debug = std::env::var_os("ZUBERO_GFX_DEBUG").is_some();
        match metadata {
            ASG_GET_RING => {
                if debug {
                    eprintln!(
                        "[asg h={}] GET_RING -> off={:#x} size={:#x}",
                        self.handle, self.ring_offset, self.ring_size
                    );
                }
                (offset, self.ring_size, self.ring_offset)
            }
            ASG_GET_BUFFER => {
                if debug {
                    eprintln!(
                        "[asg h={}] GET_BUFFER -> off={:#x} size={:#x}",
                        self.handle, self.buf_offset, self.buf_size
                    );
                }
                (offset, self.buf_size, self.buf_offset)
            }
            ASG_SET_VERSION => {
                let negotiated = size.min(ASG_HOST_VERSION);
                self.version = negotiated as u32;
                self.active = true;
                let _ = mem.write_u32(
                    self.ring_gpa() + TO_HOST_OFF + RING_STATE_OFF,
                    ASG_HOST_STATE_CAN_CONSUME,
                );
                if debug {
                    eprintln!(
                        "[asg h={}] SET_VERSION guest={size} -> {negotiated}",
                        self.handle
                    );
                }
                (offset, negotiated, 0)
            }
            ASG_NOTIFY_AVAILABLE => {
                self.active = true;
                let _ = mem.write_u32(
                    self.ring_gpa() + TO_HOST_OFF + RING_STATE_OFF,
                    ASG_HOST_STATE_CAN_CONSUME,
                );
                self.pump(mem);
                (offset, size, 0)
            }
            ASG_GET_CONFIG => {
                self.write_config(mem);
                if debug {
                    eprintln!("[asg h={}] GET_CONFIG", self.handle);
                }
                (offset, size, 0)
            }
            other => {
                if debug {
                    eprintln!(
                        "[asg h={}] unknown cmd metadata={other} off={offset:#x} size={size:#x}",
                        self.handle
                    );
                }
                (offset, size, 0)
            }
        }
    }

    /// Consume pending `to_host` type-1 descriptors and `to_host_large_xfer`
    /// type-3 streams, dispatch complete `renderControl` packets, and push
    /// responses into `from_host_large_xfer`.
    pub fn pump(&mut self, mem: &mut GuestMemoryMap) -> usize {
        if !self.active {
            return 0;
        }
        let ring_base = self.ring_gpa();
        let buf_base = self.buf_gpa();
        let buf_len = self.buf_size as usize;
        let buf_mask = buf_len - 1;
        let state_gpa = ring_base + TO_HOST_OFF + RING_STATE_OFF;

        let mut handled = 0usize;

        // 1) Drain to_host type-1 descriptors (each 8 bytes: {u32 offset, u32 size}).
        let to_host_base = ring_base + TO_HOST_OFF;
        let Ok(wpos) = mem.read_u32(to_host_base + RING_WRITE_POS_OFF) else {
            return 0;
        };
        let Ok(mut rpos) = mem.read_u32(to_host_base + RING_READ_POS_OFF) else {
            return 0;
        };
        while wpos.wrapping_sub(rpos) >= 8 {
            let _ = mem.write_u32(state_gpa, ASG_HOST_STATE_RENDERING);
            let mut desc = [0u8; 8];
            for (i, b) in desc.iter_mut().enumerate() {
                let off = rpos.wrapping_add(i as u32) & RING_BUF_MASK;
                let mut byte = [0u8; 1];
                if mem
                    .read_bytes(to_host_base + RING_BUF_OFF + off as u64, &mut byte)
                    .is_ok()
                {
                    *b = byte[0];
                }
            }
            let xfer_off = u32::from_le_bytes(desc[0..4].try_into().unwrap()) as usize;
            let xfer_sz = u32::from_le_bytes(desc[4..8].try_into().unwrap()) as usize;
            if xfer_sz > 0 && xfer_off + xfer_sz <= buf_len {
                let mut payload = vec![0u8; xfer_sz];
                if mem
                    .read_bytes(buf_base + xfer_off as u64, &mut payload)
                    .is_ok()
                {
                    self.pending_in.extend_from_slice(&payload);
                }
            }
            rpos = rpos.wrapping_add(8);
            let _ = mem.write_u32(to_host_base + RING_READ_POS_OFF, rpos);
            handled += 1;
        }

        // 2) Drain to_host_large_xfer type-3 bytes directly from shared buffer view.
        let large_base = ring_base + TO_HOST_LARGE_OFF;
        if let (Ok(lw), Ok(mut lr)) = (
            mem.read_u32(large_base + RING_WRITE_POS_OFF),
            mem.read_u32(large_base + RING_READ_POS_OFF),
        ) {
            let avail = lw.wrapping_sub(lr) as usize;
            if avail > 0 && avail <= buf_len {
                let _ = mem.write_u32(state_gpa, ASG_HOST_STATE_RENDERING);
                let mut payload = vec![0u8; avail];
                let start = (lr as usize) & buf_mask;
                let first = (buf_len - start).min(avail);
                let _ = mem.read_bytes(buf_base + start as u64, &mut payload[..first]);
                if first < avail {
                    let _ = mem.read_bytes(buf_base, &mut payload[first..]);
                }
                self.pending_in.extend_from_slice(&payload);
                lr = lr.wrapping_add(avail as u32);
                let _ = mem.write_u32(large_base + RING_READ_POS_OFF, lr);
                handled += 1;
            }
        }

        // 3) Consume initial 4-byte clientFlags sent by HostConnection::connect().
        if !self.client_flags_consumed && self.pending_in.len() >= 4 {
            let flags = u32::from_le_bytes(self.pending_in[0..4].try_into().unwrap());
            self.pending_in.drain(0..4);
            self.client_flags_consumed = true;
            if std::env::var_os("ZUBERO_GFX_DEBUG").is_some() {
                eprintln!("[asg h={}] clientFlags={flags:#x}", self.handle);
            }
        }

        // 4) Decode and respond to complete renderControl packets.
        while self.client_flags_consumed && self.pending_in.len() >= 8 {
            let opcode = u32::from_le_bytes(self.pending_in[0..4].try_into().unwrap());
            let pkt_len = u32::from_le_bytes(self.pending_in[4..8].try_into().unwrap()) as usize;
            if !(8..=16 * 1024 * 1024).contains(&pkt_len) {
                if std::env::var_os("ZUBERO_GFX_DEBUG").is_some() {
                    eprintln!(
                        "[asg h={}] invalid pkt opcode={opcode} len={pkt_len}; clearing buffer",
                        self.handle
                    );
                }
                self.pending_in.clear();
                break;
            }
            if self.pending_in.len() < pkt_len {
                break;
            }
            let pkt: Vec<u8> = self.pending_in.drain(0..pkt_len).collect();
            if let Some(reply) = self.handle_rc_packet(opcode, &pkt) {
                self.pending_out.extend_from_slice(&reply);
            }
            handled += 1;
        }

        // Stream queued host replies into `from_host_large_xfer`, respecting
        // guest read_pos backpressure. Large replies (e.g. full-frame
        // `rcReadColorBuffer` pixel payloads) are delivered across several
        // pumps as the guest drains the shared ring.
        if self.flush_pending_out(mem) {
            handled += 1;
        }

        if handled > 0 {
            let _ = mem.write_u32(state_gpa, ASG_HOST_STATE_CAN_CONSUME);
        }
        handled
    }

    /// Copy as much of `pending_out` into the `from_host_large_xfer` ring as
    /// fits, advancing its `write_pos`. Returns `true` if bytes were written.
    fn flush_pending_out(&mut self, mem: &mut GuestMemoryMap) -> bool {
        if self.pending_out_pos >= self.pending_out.len() {
            return false;
        }
        let ring_base = self.ring_gpa() + FROM_HOST_LARGE_OFF;
        let buf_base = self.buf_gpa();
        let buf_len = self.buf_size as usize;
        let buf_mask = buf_len - 1;

        let Ok(mut wpos) = mem.read_u32(ring_base + RING_WRITE_POS_OFF) else {
            return false;
        };
        let Ok(rpos) = mem.read_u32(ring_base + RING_READ_POS_OFF) else {
            return false;
        };
        // The guest masks `available_read` by the view mask (`buf_len - 1`),
        // so a completely full ring of `buf_len` bytes would read as empty.
        let capacity = buf_len.saturating_sub(1);
        let used = wpos.wrapping_sub(rpos) as usize;
        if used >= capacity {
            return false;
        }
        let mut free = capacity - used;
        let mut wrote = false;
        while free > 0 && self.pending_out_pos < self.pending_out.len() {
            let avail = self.pending_out.len() - self.pending_out_pos;
            let chunk = avail.min(free);
            let start = (wpos as usize) & buf_mask;
            let first = (buf_len - start).min(chunk);
            let src_start = self.pending_out_pos;
            let _ = mem.write_bytes(
                buf_base + start as u64,
                &self.pending_out[src_start..src_start + first],
            );
            if first < chunk {
                let _ = mem.write_bytes(
                    buf_base,
                    &self.pending_out[src_start + first..src_start + chunk],
                );
            }
            wpos = wpos.wrapping_add(chunk as u32);
            let _ = mem.write_u32(ring_base + RING_WRITE_POS_OFF, wpos);
            self.pending_out_pos += chunk;
            free -= chunk;
            wrote = true;
        }
        if self.pending_out_pos >= self.pending_out.len() {
            self.pending_out.clear();
            self.pending_out_pos = 0;
        } else if self.pending_out_pos >= 64 * 1024
            && self.pending_out_pos >= self.pending_out.len() / 2
        {
            self.pending_out.drain(0..self.pending_out_pos);
            self.pending_out_pos = 0;
        }
        wrote
    }

    fn read_u32_at(pkt: &[u8], off: usize) -> u32 {
        pkt.get(off..off + 4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
            .unwrap_or(0)
    }

    fn handle_rc_packet(&mut self, opcode: u32, pkt: &[u8]) -> Option<Vec<u8>> {
        let debug = std::env::var_os("ZUBERO_GFX_DEBUG").is_some();
        if debug {
            eprintln!("[asg h={}] rc op={opcode} len={}", self.handle, pkt.len());
        }
        match opcode {
            OP_RC_GET_RENDERER_VERSION => Some(1i32.to_le_bytes().to_vec()),
            OP_RC_GET_EGL_VERSION => {
                let sz_maj = Self::read_u32_at(pkt, 8) as usize;
                let sz_min = Self::read_u32_at(pkt, 12) as usize;
                let mut out = vec![0u8; sz_maj + sz_min + 4];
                if sz_maj >= 4 {
                    out[0..4].copy_from_slice(&1i32.to_le_bytes());
                }
                if sz_min >= 4 {
                    out[sz_maj..sz_maj + 4].copy_from_slice(&4i32.to_le_bytes());
                }
                out[sz_maj + sz_min..].copy_from_slice(&1i32.to_le_bytes());
                Some(out)
            }
            OP_RC_QUERY_EGL_STRING | OP_RC_GET_GL_STRING => {
                let sz_buf = Self::read_u32_at(pkt, 12) as usize;
                let mut out = vec![0u8; sz_buf + 4];
                let ret = if sz_buf >= 1 { 1i32 } else { -1i32 };
                out[sz_buf..].copy_from_slice(&ret.to_le_bytes());
                Some(out)
            }
            OP_RC_GET_NUM_CONFIGS => Some(0i32.to_le_bytes().to_vec()),
            OP_RC_GET_FB_PARAM => {
                let param = Self::read_u32_at(pkt, 8);
                let val: i32 = match param {
                    1 => DEFAULT_DISPLAY_W,   // FB_WIDTH
                    2 => DEFAULT_DISPLAY_H,   // FB_HEIGHT
                    3 => DEFAULT_DISPLAY_DPI, // FB_XDPI
                    4 => DEFAULT_DISPLAY_DPI, // FB_YDPI
                    5 => DEFAULT_DISPLAY_FPS, // FB_FPS
                    6 | 7 => 1,               // FB_MIN/MAX_SWAP_INTERVAL
                    8 => 24,                  // FB_ZSIZE
                    _ => 0,
                };
                Some(val.to_le_bytes().to_vec())
            }
            OP_RC_CREATE_CONTEXT | OP_RC_CREATE_WINDOW_SURFACE => Some(1u32.to_le_bytes().to_vec()),
            OP_RC_DESTROY_CONTEXT
            | OP_RC_DESTROY_WINDOW_SURFACE
            | OP_RC_OPEN_COLOR_BUFFER
            | OP_RC_CLOSE_COLOR_BUFFER
            | OP_RC_SET_WINDOW_COLOR_BUFFER
            | OP_RC_FLUSH_WINDOW_COLOR_BUFFER
            | OP_RC_FLUSH_WINDOW_COLOR_BUFFER_ASYNC
            | OP_RC_FLUSH_WINDOW_COLOR_BUFFER_ASYNC_WITH_FRAME_NUMBER
            | OP_RC_FB_POST
            | OP_RC_FB_SET_SWAP_INTERVAL
            | OP_RC_SELECT_CHECKSUM_HELPER
            | OP_RC_SET_PUID
            | OP_RC_SET_TRACING_FOR_PUID
            | OP_RC_SET_PROCESS_METADATA
            | OP_RC_CLOSE_BUFFER
            | OP_RC_COMPOSE_ASYNC
            | OP_RC_COMPOSE_ASYNC_WITHOUT_POST => None,
            OP_RC_READ_COLOR_BUFFER => {
                // Request payload (after 8-byte header):
                // [8] colorBuffer, [12] x, [16] y, [20] width, [24] height,
                // [28] format, [32] type, [36] byte size of pixel buffer.
                // Guest sends this request then `readFully(pixels, size)`s the
                // raw pixels back; there is no status word in the reply.
                let cb = Self::read_u32_at(pkt, 8);
                let x = Self::read_u32_at(pkt, 12);
                let y = Self::read_u32_at(pkt, 16);
                let w = Self::read_u32_at(pkt, 20);
                let h = Self::read_u32_at(pkt, 24);
                let format = Self::read_u32_at(pkt, 28);
                let ty = Self::read_u32_at(pkt, 32);
                let size = Self::read_u32_at(pkt, 36) as usize;
                if debug {
                    eprintln!(
                        "[asg h={}] rcReadColorBuffer cb={cb} xy=({x},{y}) wh=({w},{h}) fmt={format:#x} type={ty:#x} bytes={size}",
                        self.handle
                    );
                }
                // Sanity-cap to avoid absurd allocations from a malformed
                // guest request. Fill opaque white so screenshots are valid.
                let capped = size.min(64 * 1024 * 1024);
                Some(vec![0xffu8; capped])
            }
            OP_RC_CREATE_COLOR_BUFFER | OP_RC_CREATE_COLOR_BUFFER_DMA => {
                let h = self.next_cb;
                self.next_cb = self.next_cb.wrapping_add(1).max(1);
                Some(h.to_le_bytes().to_vec())
            }
            OP_RC_CREATE_COLOR_BUFFER_WITH_HANDLE => {
                let h = Self::read_u32_at(pkt, 24).max(1);
                Some(h.to_le_bytes().to_vec())
            }
            OP_RC_CREATE_BUFFER | OP_RC_CREATE_BUFFER_2 => {
                let h = self.next_cb;
                self.next_cb = self.next_cb.wrapping_add(1).max(1);
                Some(h.to_le_bytes().to_vec())
            }
            OP_RC_MAKE_CURRENT
            | OP_RC_OPEN_COLOR_BUFFER_2
            | OP_RC_COLOR_BUFFER_CACHE_FLUSH
            | OP_RC_UPDATE_COLOR_BUFFER
            | OP_RC_UPDATE_COLOR_BUFFER_DMA
            | OP_RC_SET_COLOR_BUFFER_VULKAN_MODE
            | OP_RC_SET_COLOR_BUFFER_VULKAN_MODE_2
            | OP_RC_COMPOSE
            | OP_RC_COMPOSE_WITHOUT_POST => Some(0i32.to_le_bytes().to_vec()),
            OP_RC_CREATE_DISPLAY => {
                let sz_id = Self::read_u32_at(pkt, 8) as usize;
                let id = self.next_display;
                self.next_display = self.next_display.wrapping_add(1).max(1);
                let mut out = vec![0u8; sz_id + 4];
                if sz_id >= 4 {
                    out[0..4].copy_from_slice(&id.to_le_bytes());
                }
                Some(out)
            }
            OP_RC_CREATE_DISPLAY_BY_ID => Some(0i32.to_le_bytes().to_vec()),
            OP_RC_DESTROY_DISPLAY => {
                let id = Self::read_u32_at(pkt, 8);
                self.display_cb.remove(&id);
                self.display_pose.remove(&id);
                Some(0i32.to_le_bytes().to_vec())
            }
            OP_RC_SET_DISPLAY_COLOR_BUFFER => {
                let id = Self::read_u32_at(pkt, 8);
                let cb = Self::read_u32_at(pkt, 12);
                self.display_cb.insert(id, cb);
                Some(0i32.to_le_bytes().to_vec())
            }
            OP_RC_GET_DISPLAY_COLOR_BUFFER => {
                let id = Self::read_u32_at(pkt, 8);
                let sz_cb = Self::read_u32_at(pkt, 12) as usize;
                let cb = self.display_cb.get(&id).copied().unwrap_or(0);
                let mut out = vec![0u8; sz_cb + 4];
                if sz_cb >= 4 {
                    out[0..4].copy_from_slice(&cb.to_le_bytes());
                }
                Some(out)
            }
            OP_RC_GET_COLOR_BUFFER_DISPLAY => {
                let sz_id = Self::read_u32_at(pkt, 12) as usize;
                let mut out = vec![0u8; sz_id + 4];
                if sz_id >= 4 {
                    out[0..4].copy_from_slice(&0u32.to_le_bytes());
                }
                Some(out)
            }
            OP_RC_GET_DISPLAY_POSE => {
                let id = Self::read_u32_at(pkt, 8);
                let sz_x = Self::read_u32_at(pkt, 12) as usize;
                let sz_y = Self::read_u32_at(pkt, 16) as usize;
                let sz_w = Self::read_u32_at(pkt, 20) as usize;
                let sz_h = Self::read_u32_at(pkt, 24) as usize;
                let (x, y, w, h) = self.display_pose.get(&id).copied().unwrap_or((
                    0,
                    0,
                    DEFAULT_DISPLAY_W as u32,
                    DEFAULT_DISPLAY_H as u32,
                ));
                let mut out = vec![0u8; sz_x + sz_y + sz_w + sz_h + 4];
                if sz_x >= 4 {
                    out[0..4].copy_from_slice(&x.to_le_bytes());
                }
                if sz_y >= 4 {
                    out[sz_x..sz_x + 4].copy_from_slice(&y.to_le_bytes());
                }
                if sz_w >= 4 {
                    out[sz_x + sz_y..sz_x + sz_y + 4].copy_from_slice(&w.to_le_bytes());
                }
                if sz_h >= 4 {
                    out[sz_x + sz_y + sz_w..sz_x + sz_y + sz_w + 4]
                        .copy_from_slice(&h.to_le_bytes());
                }
                Some(out)
            }
            OP_RC_SET_DISPLAY_POSE | OP_RC_SET_DISPLAY_POSE_DPI => {
                let id = Self::read_u32_at(pkt, 8);
                let x = Self::read_u32_at(pkt, 12) as i32;
                let y = Self::read_u32_at(pkt, 16) as i32;
                let w = Self::read_u32_at(pkt, 20);
                let h = Self::read_u32_at(pkt, 24);
                self.display_pose.insert(id, (x, y, w, h));
                Some(0i32.to_le_bytes().to_vec())
            }
            OP_RC_GET_FB_DISPLAY_CONFIGS_COUNT => Some(1i32.to_le_bytes().to_vec()),
            OP_RC_GET_FB_DISPLAY_CONFIGS_PARAM => {
                let param = Self::read_u32_at(pkt, 12);
                let val: i32 = match param {
                    1 => DEFAULT_DISPLAY_W,
                    2 => DEFAULT_DISPLAY_H,
                    3 => DEFAULT_DISPLAY_DPI,
                    4 => DEFAULT_DISPLAY_DPI,
                    5 => 16_666_666, // 60 Hz vsync period (ns)
                    _ => 0,
                };
                Some(val.to_le_bytes().to_vec())
            }
            OP_RC_GET_FB_DISPLAY_ACTIVE_CONFIG => Some(0i32.to_le_bytes().to_vec()),
            OP_RC_GET_HOST_EXTENSIONS_STRING => {
                let _buf_size = Self::read_u32_at(pkt, 8) as usize;
                let sz_buf = Self::read_u32_at(pkt, 12) as usize;
                // Non-empty minimal token so HostConnection::queryHostExtensions
                // caches the result on the first call instead of re-querying.
                const EXT: &[u8] = b"ANDROID_EMU_gles_max_version_2\0";
                let mut out = vec![0u8; sz_buf + 4];
                let ret = if sz_buf >= EXT.len() {
                    out[..EXT.len()].copy_from_slice(EXT);
                    EXT.len() as i32
                } else {
                    -(EXT.len() as i32)
                };
                out[sz_buf..].copy_from_slice(&ret.to_le_bytes());
                Some(out)
            }
            other => {
                if debug {
                    eprintln!("[asg h={}] unhandled rc opcode={other}", self.handle);
                }
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asg_handshake_and_extensions_roundtrip() {
        let mut mem = GuestMemoryMap::new();
        mem.add_region(
            zubero_mem::GuestRegion::new(GOLDFISH_AS_AREA_BASE, 0x0020_0000, false).unwrap(),
        )
        .unwrap();

        let mut ctx = AsgContext::new(1, 0, 0x1_0000);
        ctx.init_shared_memory(&mut mem);
        assert_eq!(ctx.handle_ping(&mut mem, 0, 0, ASG_GET_RING).2, 0);
        assert_eq!(ctx.handle_ping(&mut mem, 0, 0, ASG_GET_BUFFER).2, 0x1_0000);
        assert_eq!(ctx.handle_ping(&mut mem, 0, 1, ASG_SET_VERSION).1, 1);

        // Write 4-byte clientFlags = 0 into buffer[0..4] and descriptor into to_host.
        mem.write_u32(GOLDFISH_AS_AREA_BASE + 0x1_0000, 0).unwrap();
        let to_host = GOLDFISH_AS_AREA_BASE + TO_HOST_OFF;
        mem.write_u32(to_host + RING_BUF_OFF, 0).unwrap();
        mem.write_u32(to_host + RING_BUF_OFF + 4, 4).unwrap();
        mem.write_u32(to_host + RING_WRITE_POS_OFF, 8).unwrap();
        ctx.pump(&mut mem);
        assert_eq!(mem.read_u32(to_host + RING_READ_POS_OFF).unwrap(), 8);

        // Send OP_rcGetRendererVersion (10000, len=8).
        mem.write_u32(
            GOLDFISH_AS_AREA_BASE + 0x1_0000 + 4,
            OP_RC_GET_RENDERER_VERSION,
        )
        .unwrap();
        mem.write_u32(GOLDFISH_AS_AREA_BASE + 0x1_0000 + 8, 8)
            .unwrap();
        mem.write_u32(to_host + RING_BUF_OFF + 8, 4).unwrap();
        mem.write_u32(to_host + RING_BUF_OFF + 12, 8).unwrap();
        mem.write_u32(to_host + RING_WRITE_POS_OFF, 16).unwrap();
        ctx.pump(&mut mem);

        let from_host = GOLDFISH_AS_AREA_BASE + FROM_HOST_LARGE_OFF;
        assert_eq!(mem.read_u32(from_host + RING_WRITE_POS_OFF).unwrap(), 4);
        assert_eq!(mem.read_u32(GOLDFISH_AS_AREA_BASE + 0x1_0000).unwrap(), 1);
    }

    #[test]
    fn asg_read_color_buffer_streams_with_ring_backpressure() {
        let mut mem = GuestMemoryMap::new();
        mem.add_region(
            zubero_mem::GuestRegion::new(GOLDFISH_AS_AREA_BASE, 0x0020_0000, false).unwrap(),
        )
        .unwrap();

        let mut ctx = AsgContext::new(3, 0, 0x1_0000);
        ctx.buf_size = 0x4000;
        ctx.init_shared_memory(&mut mem);
        assert_eq!(ctx.handle_ping(&mut mem, 0, 0, ASG_GET_RING).2, 0);
        assert_eq!(ctx.handle_ping(&mut mem, 0, 0, ASG_GET_BUFFER).2, 0x1_0000);
        assert_eq!(ctx.handle_ping(&mut mem, 0, 1, ASG_SET_VERSION).1, 1);

        let buf_gpa = GOLDFISH_AS_AREA_BASE + 0x1_0000;
        let to_host = GOLDFISH_AS_AREA_BASE + TO_HOST_OFF;
        // clientFlags = 0 followed by a 40-byte OP_RC_READ_COLOR_BUFFER request.
        mem.write_u32(buf_gpa, 0).unwrap();
        mem.write_u32(buf_gpa + 4, OP_RC_READ_COLOR_BUFFER).unwrap();
        mem.write_u32(buf_gpa + 8, 40).unwrap();
        mem.write_u32(buf_gpa + 4 + 36, 0x9000).unwrap();
        mem.write_u32(to_host + RING_BUF_OFF, 0).unwrap();
        mem.write_u32(to_host + RING_BUF_OFF + 4, 44).unwrap();
        mem.write_u32(to_host + RING_WRITE_POS_OFF, 8).unwrap();

        let from_host = GOLDFISH_AS_AREA_BASE + FROM_HOST_LARGE_OFF;
        // First pump enqueues 0x9000 bytes but only `buf_size - 1` (0x3fff)
        // can be visible to the guest's mask-based available_read.
        ctx.pump(&mut mem);
        assert_eq!(
            mem.read_u32(from_host + RING_WRITE_POS_OFF).unwrap(),
            0x3fff
        );
        assert_eq!(ctx.pending_out.len(), 0x9000);
        assert_eq!(ctx.pending_out_pos, 0x3fff);

        // Guest consumes 0x3000 bytes; next pump refills exactly 0x3000.
        mem.write_u32(from_host + RING_READ_POS_OFF, 0x3000)
            .unwrap();
        ctx.pump(&mut mem);
        assert_eq!(
            mem.read_u32(from_host + RING_WRITE_POS_OFF).unwrap(),
            0x6fff
        );
        assert_eq!(ctx.pending_out_pos, 0x6fff);

        // Ring still full: pump must not write anything.
        ctx.pump(&mut mem);
        assert_eq!(
            mem.read_u32(from_host + RING_WRITE_POS_OFF).unwrap(),
            0x6fff
        );

        // Guest drains the ring; remaining 0x2001 bytes are delivered.
        mem.write_u32(from_host + RING_READ_POS_OFF, 0x6fff)
            .unwrap();
        ctx.pump(&mut mem);
        assert_eq!(
            mem.read_u32(from_host + RING_WRITE_POS_OFF).unwrap(),
            0x9000
        );
        assert!(ctx.pending_out.is_empty());
        assert_eq!(ctx.pending_out_pos, 0);

        let mut pixel = [0u8; 4];
        mem.read_bytes(GOLDFISH_AS_AREA_BASE + 0x1_0000, &mut pixel)
            .unwrap();
        assert_eq!(pixel, [0xff; 4]);
    }
}
