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
const OP_RC_READ_COLOR_BUFFER_DMA: u32 = 10064;

const DEFAULT_DISPLAY_W: i32 = 720;
const DEFAULT_DISPLAY_H: i32 = 1280;
const DEFAULT_DISPLAY_DPI: i32 = 320;
const DEFAULT_DISPLAY_FPS: i32 = 60;

/// Software backing store for one guest gfxstream color buffer (RGBA8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColorBuffer {
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub pixels: Vec<u8>,
}

/// Latest guest frame posted through `rcFBPost`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub sequence: u64,
    pub color_buffer: u32,
}

/// `CbExternalMetadata` magic written into guest BAR1 color-buffer blocks by
/// the ranchu gralloc allocator (`hals/gralloc/CbExternalMetadata.h`).
const CB_METADATA_MAGIC: [u8; 8] = 0x2474_39A8_7E42_E932u64.to_le_bytes();
const CB_METADATA_SIZE: u64 = 304;

#[derive(Debug, Clone, Copy)]
struct Bar1Allocation {
    offset: u64,
    size: u64,
}

/// Cross-context color-buffer, display, and posted-frame state for the guest
/// gfxstream renderer. Color-buffer handles and display assignments are shared
/// between all ASG contexts (guest processes/threads).
#[derive(Debug)]
pub struct GraphicsState {
    color_buffers: HashMap<u32, ColorBuffer>,
    next_cb: u32,
    displays: HashMap<u32, u32>,
    display_poses: HashMap<u32, (i32, i32, u32, u32)>,
    next_display: u32,
    posted_cb: u32,
    frame: Option<Frame>,
    frame_seq: u64,
    /// Guest BAR1 allocations that have not yet been matched to a color buffer.
    pending_bar1: Vec<Bar1Allocation>,
    /// All live guest BAR1 allocations (offset -> size).
    bar1_blocks: HashMap<u64, u64>,
    /// Guest physical address of the pixel data for each color buffer handle.
    guest_buffers: HashMap<u32, u64>,
}

impl Default for GraphicsState {
    fn default() -> Self {
        Self {
            color_buffers: HashMap::new(),
            next_cb: 1,
            displays: HashMap::new(),
            display_poses: HashMap::new(),
            next_display: 1,
            posted_cb: 0,
            frame: None,
            frame_seq: 0,
            pending_bar1: Vec::new(),
            bar1_blocks: HashMap::new(),
            guest_buffers: HashMap::new(),
        }
    }
}

impl GraphicsState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return the latest posted guest frame, if any.
    pub fn latest_frame(&self) -> Option<&Frame> {
        self.frame.as_ref()
    }

    /// Monotonically increasing sequence number of the latest posted frame.
    pub fn frame_sequence(&self) -> u64 {
        self.frame_seq
    }

    /// Look up a color buffer by guest handle.
    pub fn color_buffer(&self, cb: u32) -> Option<&ColorBuffer> {
        self.color_buffers.get(&cb)
    }

    /// Record a guest Goldfish address-space block allocation.
    pub fn note_bar1_allocation(&mut self, offset: u64, size: u64) {
        self.bar1_blocks.insert(offset, size);
        self.pending_bar1.push(Bar1Allocation { offset, size });
        if self.pending_bar1.len() > 1024 {
            self.pending_bar1.drain(0..512);
        }
    }

    /// Forget a deallocated guest Goldfish address-space block and any color
    /// buffer mappings that lived inside it.
    pub fn note_bar1_deallocation(&mut self, offset: u64) {
        if let Some(pos) = self.pending_bar1.iter().position(|a| a.offset == offset) {
            self.pending_bar1.remove(pos);
        }
        let Some(size) = self.bar1_blocks.remove(&offset) else {
            return;
        };
        let start = GOLDFISH_AS_AREA_BASE + offset;
        let end = start.saturating_add(size);
        self.guest_buffers
            .retain(|_, paddr| *paddr < start || *paddr >= end);
    }

    fn scan_guest_metadata(
        mem: &GuestMemoryMap,
        start_gpa: u64,
        len: u64,
        block_gpa: u64,
        block_size: u64,
        width: u32,
        height: u32,
    ) -> Option<(u64, String)> {
        const CHUNK: usize = 64 * 1024;
        const OVERLAP: usize = CB_METADATA_MAGIC.len() - 1;
        let mut offset = 0u64;
        let mut carry: Vec<u8> = Vec::new();
        while offset < len {
            let chunk_len = ((len - offset) as usize).min(CHUNK);
            let mut buf = vec![0u8; carry.len() + chunk_len];
            buf[..carry.len()].copy_from_slice(&carry);
            if mem
                .read_bytes(start_gpa + offset, &mut buf[carry.len()..])
                .is_err()
            {
                return None;
            }
            let buf_gpa = start_gpa + offset - carry.len() as u64;
            let mut pos = 0usize;
            while pos + CB_METADATA_MAGIC.len() <= buf.len() {
                let Some(rel) = buf[pos..]
                    .windows(CB_METADATA_MAGIC.len())
                    .position(|w| w == CB_METADATA_MAGIC)
                else {
                    break;
                };
                let at = pos + rel;
                if at + CB_METADATA_SIZE as usize <= buf.len() {
                    let m = &buf[at..];
                    let w = u32::from_le_bytes(m[144..148].try_into().unwrap());
                    let h = u32::from_le_bytes(m[148..152].try_into().unwrap());
                    if w == width && h == height {
                        let reserved = u32::from_le_bytes(m[160..164].try_into().unwrap()) as u64;
                        let plane_size = (m[172] as usize).min(3);
                        let mut image_size = 0u64;
                        for i in 0..plane_size {
                            let base = 16 + i * 16;
                            let plane_off =
                                u32::from_le_bytes(m[base..base + 4].try_into().unwrap()) as u64;
                            let plane_total =
                                u32::from_le_bytes(m[base + 8..base + 12].try_into().unwrap())
                                    as u64;
                            image_size = image_size.max(plane_off.saturating_add(plane_total));
                        }
                        let image_size_aligned = (image_size + 15) & !15;
                        let total_alloc = image_size_aligned + CB_METADATA_SIZE + reserved;
                        let expected_block = total_alloc
                            .checked_add(2 * 4096 - 2)
                            .map(|v| (v / 4096) * 4096)
                            .unwrap_or(0);
                        let meta_gpa = buf_gpa + at as u64;
                        if expected_block == block_size
                            && meta_gpa.checked_sub(block_gpa) == Some(image_size_aligned)
                        {
                            let name_len = (m[173] as usize).min(127);
                            let name = String::from_utf8_lossy(&m[176..176 + name_len]).to_string();
                            return Some((block_gpa, name));
                        }
                    }
                }
                pos = at + 1;
            }
            carry = if buf.len() > OVERLAP {
                buf[buf.len() - OVERLAP..].to_vec()
            } else {
                buf
            };
            offset += chunk_len as u64;
        }
        None
    }

    fn find_guest_metadata(
        mem: &GuestMemoryMap,
        block_gpa: u64,
        block_size: u64,
        width: u32,
        height: u32,
    ) -> Option<(u64, String)> {
        // Metadata sits near the end of the allocation (after the pixel data
        // plus the allocator's guard page), so scan the tail first and fall
        // back to the whole block when a large reserved region shifts it.
        let tail = block_size.min(128 * 1024);
        if let Some(found) = Self::scan_guest_metadata(
            mem,
            block_gpa + block_size - tail,
            tail,
            block_gpa,
            block_size,
            width,
            height,
        ) {
            return Some(found);
        }
        if tail < block_size {
            return Self::scan_guest_metadata(
                mem, block_gpa, block_size, block_gpa, block_size, width, height,
            );
        }
        None
    }

    fn bar1_block_size(total_allocation: u64) -> u64 {
        // Mirrors QEMU's `address_space_align_size` used by goldfish.rs.
        total_allocation
            .checked_add(2 * 4096 - 2)
            .map(|v| (v / 4096) * 4096)
            .unwrap_or(0)
    }

    fn resolve_guest_buffer(&mut self, cb: u32, mem: &GuestMemoryMap) {
        let Some((width, height)) = self.color_buffers.get(&cb).map(|b| (b.width, b.height)) else {
            return;
        };
        if width == 0 || height == 0 {
            return;
        }
        let mut matched = None;
        for (idx, alloc) in self.pending_bar1.iter().enumerate() {
            let block_gpa = GOLDFISH_AS_AREA_BASE + alloc.offset;
            if let Some((paddr, _name)) =
                Self::find_guest_metadata(mem, block_gpa, alloc.size, width, height)
            {
                matched = Some((idx, paddr, alloc.offset, "metadata"));
                break;
            }
        }
        if matched.is_none() {
            // The Android 15 ranchu allocator allocates exactly the pixel
            // image via Goldfish host memory (no trailing metadata struct),
            // so correlate the creation with the most recent pending BAR1
            // block of the expected aligned size. Newer allocators that append
            // `CbExternalMetadata` either match above or use the second
            // candidate size.
            let pixel_bytes = (width as u64)
                .saturating_mul(height as u64)
                .saturating_mul(4);
            let image_aligned = (pixel_bytes + 15) & !15;
            let with_meta = image_aligned.saturating_add(CB_METADATA_SIZE);
            let candidates = [
                Self::bar1_block_size(image_aligned),
                Self::bar1_block_size(with_meta),
            ];
            // Guest `hostMalloc` and `rcCreateColorBufferDMA` calls are issued
            // sequentially in allocation order. When several pairs are queued
            // before the host pumps the ASG ring, pair creations FIFO with the
            // oldest pending block of the expected size.
            if let Some((idx, alloc)) = self
                .pending_bar1
                .iter()
                .enumerate()
                .find(|(_, alloc)| candidates.contains(&alloc.size))
            {
                matched = Some((
                    idx,
                    GOLDFISH_AS_AREA_BASE + alloc.offset,
                    alloc.offset,
                    "size",
                ));
            }
        }
        if let Some((idx, paddr, _offset, _how)) = matched {
            self.pending_bar1.remove(idx);
            self.guest_buffers.insert(cb, paddr);
        }
    }

    fn refresh_posted_frame_from_guest(&mut self, cb: u32, mem: &GuestMemoryMap) -> bool {
        let Some((width, height)) = self.color_buffers.get(&cb).map(|b| (b.width, b.height)) else {
            return false;
        };
        if width == 0 || height == 0 {
            return false;
        }
        let Some(&paddr) = self.guest_buffers.get(&cb) else {
            return false;
        };
        let Some(len) = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
        else {
            return false;
        };
        if len > 64 * 1024 * 1024 {
            return false;
        }
        let mut pixels = vec![0u8; len];
        if mem.read_bytes(paddr, &mut pixels).is_err() {
            return false;
        }
        self.frame_seq = self.frame_seq.wrapping_add(1).max(1);
        self.frame = Some(Frame {
            width,
            height,
            pixels,
            sequence: self.frame_seq,
            color_buffer: cb,
        });
        true
    }

    fn alloc_handle(&mut self) -> u32 {
        let h = self.next_cb.max(1);
        self.next_cb = h.wrapping_add(1).max(1);
        h
    }

    fn alloc_color_buffer(
        &mut self,
        width: u32,
        height: u32,
        format: u32,
        forced_handle: Option<u32>,
    ) -> u32 {
        let handle = match forced_handle {
            Some(h) => {
                let h = h.max(1);
                if h >= self.next_cb {
                    self.next_cb = h.wrapping_add(1).max(1);
                }
                h
            }
            None => self.alloc_handle(),
        };
        let pixel_bytes = (width as u64)
            .checked_mul(height as u64)
            .and_then(|px| px.checked_mul(4))
            .unwrap_or(u64::MAX);
        let (width, height, pixels) = if width > 0
            && height > 0
            && width <= 8192
            && height <= 8192
            && pixel_bytes <= 64 * 1024 * 1024
        {
            (width, height, vec![0u8; pixel_bytes as usize])
        } else {
            (0, 0, Vec::new())
        };
        self.color_buffers.insert(
            handle,
            ColorBuffer {
                width,
                height,
                format,
                pixels,
            },
        );
        handle
    }

    fn update_rect(&mut self, cb: u32, x: i32, y: i32, width: i32, height: i32, src: &[u8]) {
        if width <= 0 || height <= 0 {
            return;
        }
        let w = width as usize;
        let h = height as usize;
        let row_bytes = w.saturating_mul(4);
        if row_bytes == 0 || src.len() < row_bytes.saturating_mul(h) {
            return;
        }
        let Some(buffer) = self.color_buffers.get_mut(&cb) else {
            return;
        };
        let bw = buffer.width as i64;
        let bh = buffer.height as i64;
        if bw == 0 || bh == 0 {
            return;
        }
        for row in 0..h {
            let dy = y as i64 + row as i64;
            if dy < 0 || dy >= bh {
                continue;
            }
            let src_row = &src[row * row_bytes..(row + 1) * row_bytes];
            let start_col = if x < 0 {
                ((-x as i64) as usize).min(w)
            } else {
                0
            };
            let dx = x as i64 + start_col as i64;
            if dx >= bw || start_col >= w {
                continue;
            }
            let cols = (w - start_col).min((bw - dx) as usize);
            if cols == 0 {
                continue;
            }
            let dst = (dy as usize * buffer.width as usize + dx as usize) * 4;
            let src_off = start_col * 4;
            buffer.pixels[dst..dst + cols * 4]
                .copy_from_slice(&src_row[src_off..src_off + cols * 4]);
        }
        if self.posted_cb == cb {
            self.refresh_posted_frame(cb);
        }
    }

    fn read_rect(
        &self,
        cb: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        out_len: usize,
    ) -> Vec<u8> {
        let cap = out_len.min(64 * 1024 * 1024);
        let mut out = vec![0u8; cap];
        let Some(buffer) = self.color_buffers.get(&cb) else {
            out.fill(0xff);
            return out;
        };
        if width <= 0 || height <= 0 || buffer.width == 0 || buffer.height == 0 {
            return out;
        }
        let w = width as usize;
        let h = height as usize;
        let row_bytes = w.saturating_mul(4);
        for row in 0..h {
            let dy = y as i64 + row as i64;
            if dy < 0 || dy >= buffer.height as i64 {
                continue;
            }
            for col in 0..w {
                let dx = x as i64 + col as i64;
                if dx < 0 || dx >= buffer.width as i64 {
                    continue;
                }
                let dst = row * row_bytes + col * 4;
                if dst + 4 > cap {
                    break;
                }
                let src = (dy as usize * buffer.width as usize + dx as usize) * 4;
                if src + 4 <= buffer.pixels.len() {
                    out[dst..dst + 4].copy_from_slice(&buffer.pixels[src..src + 4]);
                }
            }
        }
        out
    }

    fn refresh_posted_frame(&mut self, cb: u32) {
        let Some(buffer) = self.color_buffers.get(&cb) else {
            return;
        };
        let expected = (buffer.width as usize)
            .checked_mul(buffer.height as usize)
            .and_then(|px| px.checked_mul(4))
            .unwrap_or(0);
        if buffer.width == 0 || buffer.height == 0 || expected != buffer.pixels.len() {
            return;
        }
        self.frame_seq = self.frame_seq.wrapping_add(1).max(1);
        self.frame = Some(Frame {
            width: buffer.width,
            height: buffer.height,
            pixels: buffer.pixels.clone(),
            sequence: self.frame_seq,
            color_buffer: cb,
        });
    }

    fn fb_post(&mut self, cb: u32, mem: &GuestMemoryMap) {
        self.posted_cb = cb;
        if !self.refresh_posted_frame_from_guest(cb, mem) {
            self.refresh_posted_frame(cb);
        }
    }

    fn set_display_color_buffer(&mut self, display: u32, cb: u32) {
        self.displays.insert(display, cb);
    }

    fn display_color_buffer(&self, display: u32) -> u32 {
        self.displays.get(&display).copied().unwrap_or(0)
    }

    fn set_display_pose(&mut self, display: u32, x: i32, y: i32, w: u32, h: u32) {
        self.display_poses.insert(display, (x, y, w, h));
    }

    fn display_pose(&self, display: u32) -> (i32, i32, u32, u32) {
        self.display_poses.get(&display).copied().unwrap_or((
            0,
            0,
            DEFAULT_DISPLAY_W as u32,
            DEFAULT_DISPLAY_H as u32,
        ))
    }
}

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
        gfx: &mut GraphicsState,
        offset: u64,
        size: u64,
        metadata: u64,
    ) -> (u64, u64, u64) {
        match metadata {
            ASG_GET_RING => (offset, self.ring_size, self.ring_offset),
            ASG_GET_BUFFER => (offset, self.buf_size, self.buf_offset),
            ASG_SET_VERSION => {
                let negotiated = size.min(ASG_HOST_VERSION);
                self.version = negotiated as u32;
                self.active = true;
                let _ = mem.write_u32(
                    self.ring_gpa() + TO_HOST_OFF + RING_STATE_OFF,
                    ASG_HOST_STATE_CAN_CONSUME,
                );
                (offset, negotiated, 0)
            }
            ASG_NOTIFY_AVAILABLE => {
                self.active = true;
                let _ = mem.write_u32(
                    self.ring_gpa() + TO_HOST_OFF + RING_STATE_OFF,
                    ASG_HOST_STATE_CAN_CONSUME,
                );
                self.pump(mem, gfx);
                (offset, size, 0)
            }
            ASG_GET_CONFIG => {
                self.write_config(mem);
                (offset, size, 0)
            }
            // Unknown commands are ignored; leave the metadata untouched.
            _ => (offset, size, 0),
        }
    }

    /// Consume pending `to_host` type-1 descriptors and `to_host_large_xfer`
    /// type-3 streams, dispatch complete `renderControl` packets, and push
    /// responses into `from_host_large_xfer`.
    pub fn pump(&mut self, mem: &mut GuestMemoryMap, gfx: &mut GraphicsState) -> usize {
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
            let _flags = u32::from_le_bytes(self.pending_in[0..4].try_into().unwrap());
            self.pending_in.drain(0..4);
            self.client_flags_consumed = true;
        }

        // 4) Decode and respond to complete renderControl packets.
        while self.client_flags_consumed && self.pending_in.len() >= 8 {
            let opcode = u32::from_le_bytes(self.pending_in[0..4].try_into().unwrap());
            let pkt_len = u32::from_le_bytes(self.pending_in[4..8].try_into().unwrap()) as usize;
            if !(8..=16 * 1024 * 1024).contains(&pkt_len) {
                self.pending_in.clear();
                break;
            }
            if self.pending_in.len() < pkt_len {
                break;
            }
            let pkt: Vec<u8> = self.pending_in.drain(0..pkt_len).collect();
            if let Some(reply) = self.handle_rc_packet(opcode, &pkt, mem, gfx) {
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

    fn read_u64_at(pkt: &[u8], off: usize) -> u64 {
        pkt.get(off..off + 8)
            .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
            .unwrap_or(0)
    }

    fn handle_rc_packet(
        &mut self,
        opcode: u32,
        pkt: &[u8],
        mem: &mut GuestMemoryMap,
        gfx: &mut GraphicsState,
    ) -> Option<Vec<u8>> {
        let result = match opcode {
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
            | OP_RC_FB_SET_SWAP_INTERVAL
            | OP_RC_SELECT_CHECKSUM_HELPER
            | OP_RC_SET_PUID
            | OP_RC_SET_TRACING_FOR_PUID
            | OP_RC_SET_PROCESS_METADATA
            | OP_RC_CLOSE_BUFFER
            | OP_RC_COMPOSE_ASYNC
            | OP_RC_COMPOSE_ASYNC_WITHOUT_POST => None,
            OP_RC_FB_POST => {
                let cb = Self::read_u32_at(pkt, 8);
                gfx.fb_post(cb, mem);
                None
            }
            OP_RC_READ_COLOR_BUFFER => {
                // Request payload (after 8-byte header):
                // [8] colorBuffer, [12] x, [16] y, [20] width, [24] height,
                // [28] format, [32] type, [36] byte size of pixel buffer.
                // Guest sends this request then `readFully(pixels, size)`s the
                // raw pixels back; there is no status word in the reply.
                let cb = Self::read_u32_at(pkt, 8);
                let x = Self::read_u32_at(pkt, 12) as i32;
                let y = Self::read_u32_at(pkt, 16) as i32;
                let width = Self::read_u32_at(pkt, 20) as i32;
                let height = Self::read_u32_at(pkt, 24) as i32;
                let size = Self::read_u32_at(pkt, 36) as usize;
                Some(gfx.read_rect(cb, x, y, width, height, size))
            }
            OP_RC_READ_COLOR_BUFFER_DMA => {
                let cb = Self::read_u32_at(pkt, 8);
                let x = Self::read_u32_at(pkt, 12) as i32;
                let y = Self::read_u32_at(pkt, 16) as i32;
                let width = Self::read_u32_at(pkt, 20) as i32;
                let height = Self::read_u32_at(pkt, 24) as i32;
                let paddr = Self::read_u64_at(pkt, 36);
                let size = Self::read_u32_at(pkt, 44) as usize;
                let pixels = gfx.read_rect(cb, x, y, width, height, size);
                let _ = mem.write_bytes(paddr, &pixels);
                Some(0i32.to_le_bytes().to_vec())
            }
            OP_RC_CREATE_COLOR_BUFFER => {
                let w = Self::read_u32_at(pkt, 8);
                let h = Self::read_u32_at(pkt, 12);
                let fmt = Self::read_u32_at(pkt, 16);
                let handle = gfx.alloc_color_buffer(w, h, fmt, None);
                Some(handle.to_le_bytes().to_vec())
            }
            OP_RC_CREATE_COLOR_BUFFER_DMA => {
                let w = Self::read_u32_at(pkt, 8);
                let h = Self::read_u32_at(pkt, 12);
                let fmt = Self::read_u32_at(pkt, 16);
                let handle = gfx.alloc_color_buffer(w, h, fmt, None);
                gfx.resolve_guest_buffer(handle, mem);
                Some(handle.to_le_bytes().to_vec())
            }
            OP_RC_CREATE_COLOR_BUFFER_WITH_HANDLE => {
                let w = Self::read_u32_at(pkt, 8);
                let h = Self::read_u32_at(pkt, 12);
                let fmt = Self::read_u32_at(pkt, 16);
                let handle = Self::read_u32_at(pkt, 20);
                gfx.alloc_color_buffer(w, h, fmt, Some(handle));
                // Decoder returns void for rcCreateColorBufferWithHandle.
                None
            }
            OP_RC_CREATE_BUFFER | OP_RC_CREATE_BUFFER_2 => {
                let h = gfx.alloc_handle();
                Some(h.to_le_bytes().to_vec())
            }
            OP_RC_UPDATE_COLOR_BUFFER => {
                // [8] cb, [12] x, [16] y, [20] w, [24] h, [28] fmt, [32] type,
                // [36] byte size, [40..] tightly packed pixels.
                let cb = Self::read_u32_at(pkt, 8);
                let x = Self::read_u32_at(pkt, 12) as i32;
                let y = Self::read_u32_at(pkt, 16) as i32;
                let w = Self::read_u32_at(pkt, 20) as i32;
                let h = Self::read_u32_at(pkt, 24) as i32;
                let size = Self::read_u32_at(pkt, 36) as usize;
                if w > 0 && h > 0 {
                    let expected = (w as usize)
                        .checked_mul(h as usize)
                        .and_then(|px| px.checked_mul(4))
                        .unwrap_or(usize::MAX);
                    if expected <= 64 * 1024 * 1024 {
                        let avail = pkt.len().saturating_sub(40).min(size);
                        let mut src = vec![0u8; expected];
                        let copy_len = avail.min(expected);
                        if pkt.len() >= 40 + copy_len {
                            src[..copy_len].copy_from_slice(&pkt[40..40 + copy_len]);
                        }
                        gfx.update_rect(cb, x, y, w, h, &src);
                    }
                }
                Some(0i32.to_le_bytes().to_vec())
            }
            OP_RC_UPDATE_COLOR_BUFFER_DMA => {
                // [8] cb, [12] x, [16] y, [20] w, [24] h, [28] fmt, [32] type,
                // [36] pixels_guest_paddr (u64), [44] pixels_size.
                let cb = Self::read_u32_at(pkt, 8);
                let x = Self::read_u32_at(pkt, 12) as i32;
                let y = Self::read_u32_at(pkt, 16) as i32;
                let w = Self::read_u32_at(pkt, 20) as i32;
                let h = Self::read_u32_at(pkt, 24) as i32;
                let paddr = Self::read_u64_at(pkt, 36);
                let size = Self::read_u32_at(pkt, 44) as usize;
                if w > 0 && h > 0 {
                    let expected = (w as usize)
                        .checked_mul(h as usize)
                        .and_then(|px| px.checked_mul(4))
                        .unwrap_or(usize::MAX);
                    if expected <= 64 * 1024 * 1024 {
                        let mut src = vec![0u8; expected];
                        let readable = size.min(expected);
                        if mem.read_bytes(paddr, &mut src[..readable]).is_ok() {
                            gfx.update_rect(cb, x, y, w, h, &src);
                        }
                    }
                }
                Some(0i32.to_le_bytes().to_vec())
            }
            OP_RC_MAKE_CURRENT
            | OP_RC_OPEN_COLOR_BUFFER_2
            | OP_RC_COLOR_BUFFER_CACHE_FLUSH
            | OP_RC_SET_COLOR_BUFFER_VULKAN_MODE
            | OP_RC_SET_COLOR_BUFFER_VULKAN_MODE_2
            | OP_RC_COMPOSE
            | OP_RC_COMPOSE_WITHOUT_POST => Some(0i32.to_le_bytes().to_vec()),
            OP_RC_CREATE_DISPLAY => {
                let sz_id = Self::read_u32_at(pkt, 8) as usize;
                let id = gfx.next_display;
                gfx.next_display = gfx.next_display.wrapping_add(1).max(1);
                let mut out = vec![0u8; sz_id + 4];
                if sz_id >= 4 {
                    out[0..4].copy_from_slice(&id.to_le_bytes());
                }
                Some(out)
            }
            OP_RC_CREATE_DISPLAY_BY_ID => Some(0i32.to_le_bytes().to_vec()),
            OP_RC_DESTROY_DISPLAY => {
                let id = Self::read_u32_at(pkt, 8);
                gfx.displays.remove(&id);
                gfx.display_poses.remove(&id);
                Some(0i32.to_le_bytes().to_vec())
            }
            OP_RC_SET_DISPLAY_COLOR_BUFFER => {
                let id = Self::read_u32_at(pkt, 8);
                let cb = Self::read_u32_at(pkt, 12);
                gfx.set_display_color_buffer(id, cb);
                Some(0i32.to_le_bytes().to_vec())
            }
            OP_RC_GET_DISPLAY_COLOR_BUFFER => {
                let id = Self::read_u32_at(pkt, 8);
                let sz_cb = Self::read_u32_at(pkt, 12) as usize;
                let cb = gfx.display_color_buffer(id);
                let mut out = vec![0u8; sz_cb + 4];
                if sz_cb >= 4 {
                    out[0..4].copy_from_slice(&cb.to_le_bytes());
                }
                Some(out)
            }
            OP_RC_GET_COLOR_BUFFER_DISPLAY => {
                let cb = Self::read_u32_at(pkt, 8);
                let sz_id = Self::read_u32_at(pkt, 12) as usize;
                let display = gfx
                    .displays
                    .iter()
                    .find_map(|(display, bound)| (*bound == cb).then_some(*display))
                    .unwrap_or(0);
                let mut out = vec![0u8; sz_id + 4];
                if sz_id >= 4 {
                    out[0..4].copy_from_slice(&display.to_le_bytes());
                }
                Some(out)
            }
            OP_RC_GET_DISPLAY_POSE => {
                let id = Self::read_u32_at(pkt, 8);
                let sz_x = Self::read_u32_at(pkt, 12) as usize;
                let sz_y = Self::read_u32_at(pkt, 16) as usize;
                let sz_w = Self::read_u32_at(pkt, 20) as usize;
                let sz_h = Self::read_u32_at(pkt, 24) as usize;
                let (x, y, w, h) = gfx.display_pose(id);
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
                gfx.set_display_pose(id, x, y, w, h);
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
            _ => None,
        };
        result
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
        let mut gfx = GraphicsState::new();
        ctx.init_shared_memory(&mut mem);
        assert_eq!(ctx.handle_ping(&mut mem, &mut gfx, 0, 0, ASG_GET_RING).2, 0);
        assert_eq!(
            ctx.handle_ping(&mut mem, &mut gfx, 0, 0, ASG_GET_BUFFER).2,
            0x1_0000
        );
        assert_eq!(
            ctx.handle_ping(&mut mem, &mut gfx, 0, 1, ASG_SET_VERSION).1,
            1
        );

        // Write 4-byte clientFlags = 0 into buffer[0..4] and descriptor into to_host.
        mem.write_u32(GOLDFISH_AS_AREA_BASE + 0x1_0000, 0).unwrap();
        let to_host = GOLDFISH_AS_AREA_BASE + TO_HOST_OFF;
        mem.write_u32(to_host + RING_BUF_OFF, 0).unwrap();
        mem.write_u32(to_host + RING_BUF_OFF + 4, 4).unwrap();
        mem.write_u32(to_host + RING_WRITE_POS_OFF, 8).unwrap();
        ctx.pump(&mut mem, &mut gfx);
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
        ctx.pump(&mut mem, &mut gfx);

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
        let mut gfx = GraphicsState::new();
        ctx.buf_size = 0x4000;
        ctx.init_shared_memory(&mut mem);
        assert_eq!(ctx.handle_ping(&mut mem, &mut gfx, 0, 0, ASG_GET_RING).2, 0);
        assert_eq!(
            ctx.handle_ping(&mut mem, &mut gfx, 0, 0, ASG_GET_BUFFER).2,
            0x1_0000
        );
        assert_eq!(
            ctx.handle_ping(&mut mem, &mut gfx, 0, 1, ASG_SET_VERSION).1,
            1
        );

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
        ctx.pump(&mut mem, &mut gfx);
        assert_eq!(
            mem.read_u32(from_host + RING_WRITE_POS_OFF).unwrap(),
            0x3fff
        );
        assert_eq!(ctx.pending_out.len(), 0x9000);
        assert_eq!(ctx.pending_out_pos, 0x3fff);

        // Guest consumes 0x3000 bytes; next pump refills exactly 0x3000.
        mem.write_u32(from_host + RING_READ_POS_OFF, 0x3000)
            .unwrap();
        ctx.pump(&mut mem, &mut gfx);
        assert_eq!(
            mem.read_u32(from_host + RING_WRITE_POS_OFF).unwrap(),
            0x6fff
        );
        assert_eq!(ctx.pending_out_pos, 0x6fff);

        // Ring still full: pump must not write anything.
        ctx.pump(&mut mem, &mut gfx);
        assert_eq!(
            mem.read_u32(from_host + RING_WRITE_POS_OFF).unwrap(),
            0x6fff
        );

        // Guest drains the ring; remaining 0x2001 bytes are delivered.
        mem.write_u32(from_host + RING_READ_POS_OFF, 0x6fff)
            .unwrap();
        ctx.pump(&mut mem, &mut gfx);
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

    fn rc_packet(opcode: u32, body: &[u8]) -> Vec<u8> {
        let mut p = Vec::with_capacity(8 + body.len());
        p.extend_from_slice(&opcode.to_le_bytes());
        p.extend_from_slice(&((8 + body.len()) as u32).to_le_bytes());
        p.extend_from_slice(body);
        p
    }

    fn words(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    #[test]
    fn color_buffers_are_shared_across_contexts_and_capture_dma_frames() {
        let mut mem = GuestMemoryMap::new();
        mem.add_region(zubero_mem::GuestRegion::new(0x1000_0000, 0x10_000, false).unwrap())
            .unwrap();
        let mut gfx = GraphicsState::new();
        let mut ctx_a = AsgContext::new(1, 0, 0);
        let mut ctx_b = AsgContext::new(2, 0, 0);

        let create = rc_packet(OP_RC_CREATE_COLOR_BUFFER_DMA, &words(&[4, 4, 0x1908, 0]));
        let h1 = ctx_a
            .handle_rc_packet(OP_RC_CREATE_COLOR_BUFFER_DMA, &create, &mut mem, &mut gfx)
            .unwrap();
        let h2 = ctx_b
            .handle_rc_packet(OP_RC_CREATE_COLOR_BUFFER_DMA, &create, &mut mem, &mut gfx)
            .unwrap();
        assert_eq!(u32::from_le_bytes(h1.try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(h2.try_into().unwrap()), 2);

        // Guest uploads a 2x2 patch into color buffer 2 via DMA from context B.
        let pixels: [u8; 16] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        mem.write_bytes(0x1000_0100, &pixels).unwrap();
        let dma_pkt = rc_packet(
            OP_RC_UPDATE_COLOR_BUFFER_DMA,
            &words(&[2, 0, 0, 2, 2, 0x1908, 0x1401]),
        );
        let mut dma_pkt = dma_pkt;
        dma_pkt.extend_from_slice(&0x1000_0100u64.to_le_bytes());
        dma_pkt.extend_from_slice(&16u32.to_le_bytes());
        let reply = ctx_b
            .handle_rc_packet(OP_RC_UPDATE_COLOR_BUFFER_DMA, &dma_pkt, &mut mem, &mut gfx)
            .unwrap();
        assert_eq!(reply, 0i32.to_le_bytes());

        // Context A binds the buffer to display 0 and posts it.
        let bind = rc_packet(OP_RC_SET_DISPLAY_COLOR_BUFFER, &words(&[0, 2]));
        assert!(ctx_a
            .handle_rc_packet(OP_RC_SET_DISPLAY_COLOR_BUFFER, &bind, &mut mem, &mut gfx)
            .is_some());
        let post = rc_packet(OP_RC_FB_POST, &words(&[2]));
        assert!(ctx_a
            .handle_rc_packet(OP_RC_FB_POST, &post, &mut mem, &mut gfx)
            .is_none());

        let frame = gfx.latest_frame().unwrap();
        assert_eq!((frame.width, frame.height), (4, 4));
        assert_eq!(&frame.pixels[0..8], &pixels[0..8]);
        assert_eq!(&frame.pixels[8..16], &[0u8; 8]);
        assert_eq!(&frame.pixels[16..24], &pixels[8..16]);
        assert_eq!(gfx.frame_sequence(), 1);

        // Guest readback returns the stored DMA pixels instead of white.
        let read = rc_packet(
            OP_RC_READ_COLOR_BUFFER,
            &words(&[2, 0, 0, 2, 2, 0x1908, 0x1401, 16]),
        );
        let out = ctx_b
            .handle_rc_packet(OP_RC_READ_COLOR_BUFFER, &read, &mut mem, &mut gfx)
            .unwrap();
        assert_eq!(out, pixels);

        // rcReadColorBufferDMA copies into guest memory and returns status 0.
        let mut read_dma = rc_packet(
            OP_RC_READ_COLOR_BUFFER_DMA,
            &words(&[2, 0, 0, 2, 2, 0x1908, 0x1401]),
        );
        read_dma.extend_from_slice(&0x1000_0200u64.to_le_bytes());
        read_dma.extend_from_slice(&16u32.to_le_bytes());
        let reply = ctx_b
            .handle_rc_packet(OP_RC_READ_COLOR_BUFFER_DMA, &read_dma, &mut mem, &mut gfx)
            .unwrap();
        assert_eq!(reply, 0i32.to_le_bytes());
        let mut got = [0u8; 16];
        mem.read_bytes(0x1000_0200, &mut got).unwrap();
        assert_eq!(got, pixels);
    }

    #[test]
    fn bar1_size_mapping_captures_guest_written_frame() {
        let mut mem = GuestMemoryMap::new();
        mem.add_region(
            zubero_mem::GuestRegion::new(GOLDFISH_AS_AREA_BASE + 0x0010_0000, 0x1_0000, false)
                .unwrap(),
        )
        .unwrap();
        let mut gfx = GraphicsState::new();
        let mut ctx = AsgContext::new(1, 0, 0);

        // The Android 15 ranchu allocator allocates exactly the aligned pixel
        // image via Goldfish host memory before calling rcCreateColorBufferDMA.
        let offset = 0x0010_0000u64;
        let block_size = GraphicsState::bar1_block_size(4 * 4 * 4);
        gfx.note_bar1_allocation(offset, block_size);

        let create = rc_packet(OP_RC_CREATE_COLOR_BUFFER_DMA, &words(&[4, 4, 0x1908, 0]));
        let handle = ctx
            .handle_rc_packet(OP_RC_CREATE_COLOR_BUFFER_DMA, &create, &mut mem, &mut gfx)
            .unwrap();
        assert_eq!(u32::from_le_bytes(handle.try_into().unwrap()), 1);

        // SwiftShader writes directly into the guest BAR1 block.
        let pixels: Vec<u8> = (0..64).map(|i| (i + 1) as u8).collect();
        mem.write_bytes(GOLDFISH_AS_AREA_BASE + offset, &pixels)
            .unwrap();
        let bind = rc_packet(OP_RC_SET_DISPLAY_COLOR_BUFFER, &words(&[0, 1]));
        assert!(ctx
            .handle_rc_packet(OP_RC_SET_DISPLAY_COLOR_BUFFER, &bind, &mut mem, &mut gfx)
            .is_some());
        let post = rc_packet(OP_RC_FB_POST, &words(&[1]));
        assert!(ctx
            .handle_rc_packet(OP_RC_FB_POST, &post, &mut mem, &mut gfx)
            .is_none());

        let frame = gfx.latest_frame().unwrap();
        assert_eq!((frame.width, frame.height), (4, 4));
        assert_eq!(frame.color_buffer, 1);
        assert_eq!(frame.pixels, pixels);

        // Freeing the BAR1 block drops the mapping so a later post falls back
        // to the host color-buffer backing store.
        gfx.note_bar1_deallocation(offset);
        assert!(ctx
            .handle_rc_packet(OP_RC_FB_POST, &post, &mut mem, &mut gfx)
            .is_none());
        let frame = gfx.latest_frame().unwrap();
        assert_eq!(frame.pixels, vec![0u8; 64]);
    }

    #[test]
    fn batched_bar1_allocations_pair_with_color_buffers_fifo() {
        let mut mem = GuestMemoryMap::new();
        mem.add_region(
            zubero_mem::GuestRegion::new(GOLDFISH_AS_AREA_BASE + 0x0010_0000, 0x0004_0000, false)
                .unwrap(),
        )
        .unwrap();
        let mut gfx = GraphicsState::new();
        let mut ctx = AsgContext::new(1, 0, 0);

        let block_size = GraphicsState::bar1_block_size(4 * 4 * 4);
        let first = 0x0010_0000u64;
        let second = first + block_size;
        gfx.note_bar1_allocation(first, block_size);
        gfx.note_bar1_allocation(second, block_size);

        let create = rc_packet(OP_RC_CREATE_COLOR_BUFFER_DMA, &words(&[4, 4, 0x1908, 0]));
        let handle = ctx
            .handle_rc_packet(OP_RC_CREATE_COLOR_BUFFER_DMA, &create, &mut mem, &mut gfx)
            .unwrap();
        assert_eq!(u32::from_le_bytes(handle.try_into().unwrap()), 1);
        let handle = ctx
            .handle_rc_packet(OP_RC_CREATE_COLOR_BUFFER_DMA, &create, &mut mem, &mut gfx)
            .unwrap();
        assert_eq!(u32::from_le_bytes(handle.try_into().unwrap()), 2);

        let first_pixels: Vec<u8> = (0..64).map(|i| i as u8).collect();
        let second_pixels: Vec<u8> = (0..64).map(|i| (255 - i) as u8).collect();
        mem.write_bytes(GOLDFISH_AS_AREA_BASE + first, &first_pixels)
            .unwrap();
        mem.write_bytes(GOLDFISH_AS_AREA_BASE + second, &second_pixels)
            .unwrap();

        let bind = rc_packet(OP_RC_SET_DISPLAY_COLOR_BUFFER, &words(&[0, 1]));
        assert!(ctx
            .handle_rc_packet(OP_RC_SET_DISPLAY_COLOR_BUFFER, &bind, &mut mem, &mut gfx)
            .is_some());
        let post = rc_packet(OP_RC_FB_POST, &words(&[1]));
        assert!(ctx
            .handle_rc_packet(OP_RC_FB_POST, &post, &mut mem, &mut gfx)
            .is_none());
        assert_eq!(gfx.latest_frame().unwrap().pixels, first_pixels);

        let post = rc_packet(OP_RC_FB_POST, &words(&[2]));
        assert!(ctx
            .handle_rc_packet(OP_RC_FB_POST, &post, &mut mem, &mut gfx)
            .is_none());
        assert_eq!(gfx.latest_frame().unwrap().pixels, second_pixels);
    }

    #[test]
    fn inline_color_buffer_update_and_forced_handle() {
        let mut mem = GuestMemoryMap::new();
        let mut gfx = GraphicsState::new();
        let mut ctx = AsgContext::new(1, 0, 0);
        let create = rc_packet(
            OP_RC_CREATE_COLOR_BUFFER_WITH_HANDLE,
            &words(&[2, 1, 0x1908, 7]),
        );
        assert!(ctx
            .handle_rc_packet(
                OP_RC_CREATE_COLOR_BUFFER_WITH_HANDLE,
                &create,
                &mut mem,
                &mut gfx
            )
            .is_none());
        assert!(gfx.color_buffer(7).is_some());

        let mut update = rc_packet(
            OP_RC_UPDATE_COLOR_BUFFER,
            &words(&[7, 0, 0, 2, 1, 0x1908, 0x1401, 8]),
        );
        update.extend_from_slice(&[10, 20, 30, 40, 50, 60, 70, 80]);
        let reply = ctx
            .handle_rc_packet(OP_RC_UPDATE_COLOR_BUFFER, &update, &mut mem, &mut gfx)
            .unwrap();
        assert_eq!(reply, 0i32.to_le_bytes());
        assert_eq!(
            &gfx.color_buffer(7).unwrap().pixels,
            &[10, 20, 30, 40, 50, 60, 70, 80]
        );
    }
}
