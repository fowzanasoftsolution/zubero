//! Pure-Rust VirtIO device implementations (blk CoW, console, vsock, input, balloon, net, snd).

use crate::queue::{SplitVirtqueue, VirtqError};
use std::collections::{BTreeMap, VecDeque};
use zubero_mem::GuestMemoryMap;

#[cfg(target_os = "windows")]
fn read_exact_at(file: &std::fs::File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_read(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "short read from disk image",
            ));
        }
        buf = &mut buf[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn read_exact_at(file: &std::fs::File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !buf.is_empty() {
        let n = file.read_at(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "short read from disk image",
            ));
        }
        buf = &mut buf[n..];
        offset += n as u64;
    }
    Ok(())
}

/// Sector size for `virtio-blk`.
pub const SECTOR_SIZE: usize = 512;
/// `VIRTIO_BLK_T_IN` (read from device into guest RAM).
pub const VIRTIO_BLK_T_IN: u32 = 0;
/// `VIRTIO_BLK_T_OUT` (write from guest RAM into device).
pub const VIRTIO_BLK_T_OUT: u32 = 1;
/// `VIRTIO_BLK_T_FLUSH`.
pub const VIRTIO_BLK_T_FLUSH: u32 = 4;
/// `VIRTIO_BLK_T_GET_ID`.
pub const VIRTIO_BLK_T_GET_ID: u32 = 8;
/// `VIRTIO_BLK_S_OK`.
pub const VIRTIO_BLK_S_OK: u8 = 0;
/// `VIRTIO_BLK_S_IOERR`.
pub const VIRTIO_BLK_S_IOERR: u8 = 1;
/// `VIRTIO_BLK_S_UNSUPP`.
pub const VIRTIO_BLK_S_UNSUPP: u8 = 2;

/// `VIRTIO_BLK_F_RO` feature bit (read-only block device).
pub const VIRTIO_BLK_F_RO: u64 = 1 << 5;

/// Backing storage for `CowBlockDevice`.
#[derive(Debug, Clone)]
pub enum BlockBacking {
    Memory(Vec<u8>),
    File {
        file: std::sync::Arc<std::fs::File>,
        len: u64,
    },
}

/// Copy-on-Write (`CoW`) block device backing for `virtio-blk`.
#[derive(Debug, Clone)]
pub struct CowBlockDevice {
    base: BlockBacking,
    overlay: BTreeMap<u64, [u8; SECTOR_SIZE]>,
    pub read_only: bool,
    pub flushes: u64,
}

impl CowBlockDevice {
    pub fn new(base: Vec<u8>) -> Self {
        Self {
            base: BlockBacking::Memory(base),
            overlay: BTreeMap::new(),
            read_only: false,
            flushes: 0,
        }
    }

    /// Open a host file directly (no full RAM copy) with an in-memory CoW overlay.
    pub fn from_file(path: impl AsRef<std::path::Path>, read_only: bool) -> std::io::Result<Self> {
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            base: BlockBacking::File {
                file: std::sync::Arc::new(file),
                len,
            },
            overlay: BTreeMap::new(),
            read_only,
            flushes: 0,
        })
    }

    pub fn num_sectors(&self) -> u64 {
        let bytes = match &self.base {
            BlockBacking::Memory(v) => v.len() as u64,
            BlockBacking::File { len, .. } => *len,
        };
        bytes / SECTOR_SIZE as u64
    }

    pub fn dirty_sectors(&self) -> usize {
        self.overlay.len()
    }

    pub fn read_sector(&self, sector: u64) -> Option<[u8; SECTOR_SIZE]> {
        if sector >= self.num_sectors() {
            return None;
        }
        if let Some(ov) = self.overlay.get(&sector) {
            return Some(*ov);
        }
        let off = sector * SECTOR_SIZE as u64;
        let mut out = [0u8; SECTOR_SIZE];
        match &self.base {
            BlockBacking::Memory(v) => {
                let o = off as usize;
                out.copy_from_slice(&v[o..o + SECTOR_SIZE]);
                Some(out)
            }
            BlockBacking::File { file, .. } => {
                read_exact_at(file, &mut out, off).ok()?;
                Some(out)
            }
        }
    }

    pub fn write_sector(&mut self, sector: u64, data: [u8; SECTOR_SIZE]) -> bool {
        if self.read_only || sector >= self.num_sectors() {
            return false;
        }
        self.overlay.insert(sector, data);
        true
    }

    pub fn flush(&mut self) {
        self.flushes += 1;
    }

    /// Process all available `virtio-blk` request descriptor chains in `queue`.
    /// Returns the number of completed requests.
    pub fn process_queue(
        &mut self,
        queue: &mut SplitVirtqueue,
        mem: &GuestMemoryMap,
    ) -> Result<usize, VirtqError> {
        let mut completed = 0;
        while let Some(chain) = queue.pop_avail(mem)? {
            if chain.descriptors.len() < 2 {
                queue.push_used(mem, chain.head_index, 0)?;
                completed += 1;
                continue;
            }
            let req_desc = chain.descriptors[0];
            let mut hdr = [0u8; 16];
            mem.read_bytes(req_desc.addr, &mut hdr)?;
            let req_type = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
            let sector = u64::from_le_bytes(hdr[8..16].try_into().unwrap());

            let status_desc = chain.descriptors[chain.descriptors.len() - 1];
            let mut written: u32 = 0;
            let status_byte = match req_type {
                VIRTIO_BLK_T_IN if chain.descriptors.len() >= 3 => {
                    let mut sec_idx = sector;
                    let mut ok = true;
                    for data_desc in &chain.descriptors[1..chain.descriptors.len() - 1] {
                        let mut offset = 0usize;
                        while offset + SECTOR_SIZE <= data_desc.len as usize {
                            if let Some(sec) = self.read_sector(sec_idx) {
                                mem.write_bytes(data_desc.addr + offset as u64, &sec)?;
                                written += SECTOR_SIZE as u32;
                                offset += SECTOR_SIZE;
                                sec_idx += 1;
                            } else {
                                ok = false;
                                break;
                            }
                        }
                        if !ok {
                            break;
                        }
                    }
                    if ok {
                        VIRTIO_BLK_S_OK
                    } else {
                        VIRTIO_BLK_S_IOERR
                    }
                }
                VIRTIO_BLK_T_OUT if chain.descriptors.len() >= 3 => {
                    let mut sec_idx = sector;
                    let mut ok = true;
                    for data_desc in &chain.descriptors[1..chain.descriptors.len() - 1] {
                        let mut offset = 0usize;
                        while offset + SECTOR_SIZE <= data_desc.len as usize {
                            let mut sec = [0u8; SECTOR_SIZE];
                            mem.read_bytes(data_desc.addr + offset as u64, &mut sec)?;
                            if !self.write_sector(sec_idx, sec) {
                                ok = false;
                                break;
                            }
                            offset += SECTOR_SIZE;
                            sec_idx += 1;
                        }
                        if !ok {
                            break;
                        }
                    }
                    if ok {
                        VIRTIO_BLK_S_OK
                    } else {
                        VIRTIO_BLK_S_IOERR
                    }
                }
                VIRTIO_BLK_T_FLUSH => {
                    self.flush();
                    VIRTIO_BLK_S_OK
                }
                VIRTIO_BLK_T_GET_ID => VIRTIO_BLK_S_UNSUPP,
                _ => VIRTIO_BLK_S_IOERR,
            };
            mem.write_bytes(status_desc.addr, &[status_byte])?;
            queue.push_used(mem, chain.head_index, written + 1)?;
            completed += 1;
        }
        Ok(completed)
    }
}

/// Pure-Rust `virtio-console` device ring buffer.
#[derive(Debug, Default)]
pub struct VirtioConsole {
    pub rx: VecDeque<u8>,
    pub tx: Vec<u8>,
}

impl VirtioConsole {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_host_input(&mut self, bytes: &[u8]) {
        self.rx.extend(bytes);
    }

    pub fn guest_write(&mut self, bytes: &[u8]) {
        self.tx.extend_from_slice(bytes);
    }

    pub fn guest_read(&mut self, max: usize) -> Vec<u8> {
        let count = max.min(self.rx.len());
        self.rx.drain(..count).collect()
    }

    /// Drain all available guest TX descriptor chains from `queue` into `self.tx`.
    pub fn process_tx_queue(
        &mut self,
        queue: &mut SplitVirtqueue,
        mem: &GuestMemoryMap,
    ) -> Result<usize, VirtqError> {
        let mut completed = 0;
        while let Some(chain) = queue.pop_avail(mem)? {
            let mut total = 0u32;
            for desc in &chain.descriptors {
                let mut buf = vec![0u8; desc.len as usize];
                mem.read_bytes(desc.addr, &mut buf)?;
                self.tx.extend_from_slice(&buf);
                total += desc.len;
            }
            queue.push_used(mem, chain.head_index, total)?;
            completed += 1;
        }
        Ok(completed)
    }
}

/// Simplified `virtio-vsock` packet header (44 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VsockHeader {
    pub src_cid: u64,
    pub dst_cid: u64,
    pub src_port: u32,
    pub dst_port: u32,
    pub len: u32,
    pub kind: u16,
    pub op: u16,
    pub flags: u32,
    pub buf_alloc: u32,
    pub fwd_cnt: u32,
}

impl VsockHeader {
    pub const SIZE: usize = 44;

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0..8].copy_from_slice(&self.src_cid.to_le_bytes());
        b[8..16].copy_from_slice(&self.dst_cid.to_le_bytes());
        b[16..20].copy_from_slice(&self.src_port.to_le_bytes());
        b[20..24].copy_from_slice(&self.dst_port.to_le_bytes());
        b[24..28].copy_from_slice(&self.len.to_le_bytes());
        b[28..30].copy_from_slice(&self.kind.to_le_bytes());
        b[30..32].copy_from_slice(&self.op.to_le_bytes());
        b[32..36].copy_from_slice(&self.flags.to_le_bytes());
        b[36..40].copy_from_slice(&self.buf_alloc.to_le_bytes());
        b[40..44].copy_from_slice(&self.fwd_cnt.to_le_bytes());
        b
    }

    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        if b.len() < Self::SIZE {
            return None;
        }
        Some(Self {
            src_cid: u64::from_le_bytes(b[0..8].try_into().unwrap()),
            dst_cid: u64::from_le_bytes(b[8..16].try_into().unwrap()),
            src_port: u32::from_le_bytes(b[16..20].try_into().unwrap()),
            dst_port: u32::from_le_bytes(b[20..24].try_into().unwrap()),
            len: u32::from_le_bytes(b[24..28].try_into().unwrap()),
            kind: u16::from_le_bytes(b[28..30].try_into().unwrap()),
            op: u16::from_le_bytes(b[30..32].try_into().unwrap()),
            flags: u32::from_le_bytes(b[32..36].try_into().unwrap()),
            buf_alloc: u32::from_le_bytes(b[36..40].try_into().unwrap()),
            fwd_cnt: u32::from_le_bytes(b[40..44].try_into().unwrap()),
        })
    }
}

/// VirtIO vsock packet types (`virtio_vsock_hdr.type`).
pub const VIRTIO_VSOCK_TYPE_STREAM: u16 = 1;
/// VirtIO vsock stream operations (`virtio_vsock_hdr.op`).
pub const VIRTIO_VSOCK_OP_INVALID: u16 = 0;
pub const VIRTIO_VSOCK_OP_REQUEST: u16 = 1;
pub const VIRTIO_VSOCK_OP_RESPONSE: u16 = 2;
pub const VIRTIO_VSOCK_OP_RST: u16 = 3;
pub const VIRTIO_VSOCK_OP_SHUTDOWN: u16 = 4;
pub const VIRTIO_VSOCK_OP_RW: u16 = 5;
pub const VIRTIO_VSOCK_OP_CREDIT_UPDATE: u16 = 6;
pub const VIRTIO_VSOCK_OP_CREDIT_REQUEST: u16 = 7;
/// Well-known vsock CIDs: host is 2, first guest is 3.
pub const VSOCK_HOST_CID: u64 = 2;
pub const VSOCK_GUEST_CID: u64 = 3;
/// Default host-side port exposed by the ADB bridge.
pub const VSOCK_ADB_PORT: u32 = 5555;

/// Complete VirtIO vsock packet: 44-byte header plus payload bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VsockPacket {
    pub header: VsockHeader,
    pub payload: Vec<u8>,
}

impl VsockPacket {
    pub fn new(mut header: VsockHeader, payload: Vec<u8>) -> Self {
        header.len = payload.len() as u32;
        Self { header, payload }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(VsockHeader::SIZE + self.payload.len());
        let mut header = self.header;
        header.len = self.payload.len() as u32;
        out.extend_from_slice(&header.to_bytes());
        out.extend_from_slice(&self.payload);
        out
    }

    /// Parse one packet from the start of `data`, returning it and bytes consumed.
    pub fn parse(data: &[u8]) -> Option<(Self, usize)> {
        let header = VsockHeader::from_bytes(data)?;
        let data_len = header.len as usize;
        if data.len() < VsockHeader::SIZE + data_len {
            return None;
        }
        let payload = data[VsockHeader::SIZE..VsockHeader::SIZE + data_len].to_vec();
        Some((Self { header, payload }, VsockHeader::SIZE + data_len))
    }
}

/// VirtIO vsock transport state: guest->host TX packets and host->guest RX queue.
#[derive(Debug, Clone)]
pub struct VirtioVsock {
    pub guest_cid: u64,
    /// Encoded packets awaiting a guest RX descriptor.
    pub rx_pending: VecDeque<Vec<u8>>,
    /// Packets received from the guest TX queue, awaiting host-side handling.
    pub tx_packets: VecDeque<VsockPacket>,
    /// Buffered credit accounting advertised to the guest.
    pub host_buf_alloc: u32,
    pub host_fwd_cnt: u32,
}

impl Default for VirtioVsock {
    fn default() -> Self {
        Self::new(VSOCK_GUEST_CID)
    }
}

impl VirtioVsock {
    pub fn new(guest_cid: u64) -> Self {
        Self {
            guest_cid,
            rx_pending: VecDeque::new(),
            tx_packets: VecDeque::new(),
            host_buf_alloc: 256 * 1024,
            host_fwd_cnt: 0,
        }
    }

    /// `virtio_vsock_config.guest_cid` in little-endian bytes.
    pub fn config_bytes(&self) -> [u8; 8] {
        self.guest_cid.to_le_bytes()
    }

    /// Enqueue a packet to be delivered to the guest via the RX queue.
    /// Per-connection credit fields (`buf_alloc`/`fwd_cnt`) come from the caller.
    pub fn put_rx_packet(&mut self, header: VsockHeader, payload: Vec<u8>) {
        let pkt = VsockPacket::new(header, payload);
        self.rx_pending.push_back(pkt.encode());
    }

    /// Consume available guest TX descriptor chains, parsing one or more packets per chain.
    pub fn process_tx_queue(
        &mut self,
        queue: &mut SplitVirtqueue,
        mem: &GuestMemoryMap,
    ) -> Result<usize, VirtqError> {
        let mut completed = 0;
        while let Some(chain) = queue.pop_avail(mem)? {
            let mut raw = Vec::new();
            for desc in &chain.descriptors {
                if desc.is_write_only() {
                    continue;
                }
                let mut buf = vec![0u8; desc.len as usize];
                mem.read_bytes(desc.addr, &mut buf)?;
                raw.extend_from_slice(&buf);
            }
            let mut offset = 0usize;
            while offset + VsockHeader::SIZE <= raw.len() {
                match VsockPacket::parse(&raw[offset..]) {
                    Some((pkt, used)) => {
                        self.tx_packets.push_back(pkt);
                        offset += used;
                    }
                    None => break,
                }
            }
            queue.push_used(mem, chain.head_index, 0)?;
            completed += 1;
        }
        Ok(completed)
    }

    /// Deliver queued host->guest packets into guest RX descriptor chains.
    pub fn process_rx_queue(
        &mut self,
        queue: &mut SplitVirtqueue,
        mem: &GuestMemoryMap,
    ) -> Result<usize, VirtqError> {
        let mut delivered = 0;
        while !self.rx_pending.is_empty() {
            let Some(chain) = queue.pop_avail(mem)? else {
                break;
            };
            let pkt = self.rx_pending.front().cloned().unwrap_or_default();
            let capacity: usize = chain
                .descriptors
                .iter()
                .filter(|d| d.is_write_only())
                .map(|d| d.len as usize)
                .sum();
            if capacity < pkt.len() {
                // Guest buffer too small for this packet: return it as zero-length
                // and keep the packet queued for the next descriptor.
                queue.push_used(mem, chain.head_index, 0)?;
                continue;
            }
            let mut written = 0usize;
            for desc in &chain.descriptors {
                if !desc.is_write_only() || written >= pkt.len() {
                    continue;
                }
                let n = (pkt.len() - written).min(desc.len as usize);
                mem.write_bytes(desc.addr, &pkt[written..written + n])?;
                written += n;
            }
            self.rx_pending.pop_front();
            self.host_fwd_cnt = self.host_fwd_cnt.wrapping_add(written as u32);
            queue.push_used(mem, chain.head_index, written as u32)?;
            delivered += 1;
        }
        Ok(delivered)
    }
}

/// VirtIO input event (matching Linux `struct input_event` wire format).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputEvent {
    pub event_type: u16,
    pub code: u16,
    pub value: i32,
}

impl InputEvent {
    pub const EV_SYN: u16 = 0;
    pub const EV_KEY: u16 = 1;
    pub const EV_ABS: u16 = 3;

    pub fn syn() -> Self {
        Self {
            event_type: Self::EV_SYN,
            code: 0,
            value: 0,
        }
    }

    pub fn to_bytes(self) -> [u8; 8] {
        let mut b = [0u8; 8];
        b[0..2].copy_from_slice(&self.event_type.to_le_bytes());
        b[2..4].copy_from_slice(&self.code.to_le_bytes());
        b[4..8].copy_from_slice(&self.value.to_le_bytes());
        b
    }
}

/// VirtIO balloon accounting state.
#[derive(Debug, Clone, Default)]
pub struct VirtioBalloon {
    pub target_pages: u32,
    pub actual_pages: u32,
    inflated: Vec<u32>,
}

impl VirtioBalloon {
    pub fn set_target_pages(&mut self, pages: u32) {
        self.target_pages = pages;
    }

    pub fn inflate(&mut self, pfns: &[u32]) {
        self.inflated.extend_from_slice(pfns);
        self.actual_pages = self.inflated.len() as u32;
    }

    pub fn deflate(&mut self, pfns: &[u32]) {
        self.inflated.retain(|p| !pfns.contains(p));
        self.actual_pages = self.inflated.len() as u32;
    }
}

/// Minimal `virtio-net` frame queue contract (ready for `smoltcp` + NAT proxy).
#[derive(Debug, Default)]
pub struct VirtioNet {
    pub mac: [u8; 6],
    pub tx_frames: VecDeque<Vec<u8>>,
    pub rx_frames: VecDeque<Vec<u8>>,
}

/// Minimal `virtio-snd` PCM stream descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtioSndConfig {
    pub sample_rate: u32,
    pub channels: u8,
    pub bits_per_sample: u8,
}

impl Default for VirtioSndConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cow_block_preserves_base_until_overlay() {
        let mut base = vec![0xAAu8; SECTOR_SIZE * 4];
        base[0] = 0x11;
        let mut dev = CowBlockDevice::new(base);
        assert_eq!(dev.read_sector(0).unwrap()[0], 0x11);

        let mut new_sec = [0x55u8; SECTOR_SIZE];
        new_sec[0] = 0x22;
        assert!(dev.write_sector(1, new_sec));
        assert_eq!(dev.dirty_sectors(), 1);
        assert_eq!(dev.read_sector(1).unwrap()[0], 0x22);
        assert_eq!(dev.read_sector(2).unwrap()[0], 0xAA);
        assert!(!dev.write_sector(99, new_sec));
        dev.flush();
        assert_eq!(dev.flushes, 1);
    }

    #[test]
    fn vsock_header_roundtrip() {
        let hdr = VsockHeader {
            src_cid: 3,
            dst_cid: 2,
            src_port: 5555,
            dst_port: 1024,
            len: 128,
            kind: 1,
            op: 5,
            flags: 0,
            buf_alloc: 65536,
            fwd_cnt: 0,
        };
        assert_eq!(VsockHeader::from_bytes(&hdr.to_bytes()), Some(hdr));
    }

    #[test]
    fn balloon_inflate_deflate() {
        let mut b = VirtioBalloon::default();
        b.set_target_pages(100);
        b.inflate(&[10, 11, 12]);
        assert_eq!(b.actual_pages, 3);
        b.deflate(&[11]);
        assert_eq!(b.actual_pages, 2);
    }

    #[test]
    fn console_roundtrip() {
        let mut c = VirtioConsole::new();
        c.push_host_input(b"hello");
        assert_eq!(c.guest_read(3), b"hel");
        c.guest_write(b"ok");
        assert_eq!(c.tx, b"ok");
    }

    #[test]
    fn virtio_blk_and_console_process_real_virtqueues() {
        use crate::queue::{VRING_DESC_F_NEXT, VRING_DESC_F_WRITE};
        use zubero_mem::{GuestRegion, PAGE_SIZE};

        let mut mem = GuestMemoryMap::new();
        mem.add_region(GuestRegion::new(0x1000, PAGE_SIZE * 8, true).unwrap())
            .unwrap();

        let desc = 0x1000;
        let avail = 0x2000;
        let used = 0x3000;
        let req = 0x4000;
        let data = 0x5000;
        let status = 0x6000;

        // Build VIRTIO_BLK_T_OUT writing sector 0 filled with 0xAB
        mem.write_u32(req, VIRTIO_BLK_T_OUT).unwrap();
        mem.write_u64(req + 8, 0).unwrap();
        mem.write_bytes(data, &[0xABu8; SECTOR_SIZE]).unwrap();
        mem.write_bytes(status, &[0xFF]).unwrap();

        // Chain: 0 (req hdr) -> 1 (data) -> 2 (status, write-only)
        mem.write_u64(desc, req).unwrap();
        mem.write_u32(desc + 8, 16).unwrap();
        mem.write_u16(desc + 12, VRING_DESC_F_NEXT).unwrap();
        mem.write_u16(desc + 14, 1).unwrap();

        mem.write_u64(desc + 16, data).unwrap();
        mem.write_u32(desc + 24, SECTOR_SIZE as u32).unwrap();
        mem.write_u16(desc + 28, VRING_DESC_F_NEXT).unwrap();
        mem.write_u16(desc + 30, 2).unwrap();

        mem.write_u64(desc + 32, status).unwrap();
        mem.write_u32(desc + 40, 1).unwrap();
        mem.write_u16(desc + 44, VRING_DESC_F_WRITE).unwrap();
        mem.write_u16(desc + 46, 0).unwrap();

        mem.write_u16(avail + 4, 0).unwrap();
        mem.write_u16(avail + 2, 1).unwrap();

        let mut q = SplitVirtqueue::new(8).unwrap();
        q.desc_table = desc;
        q.avail_ring = avail;
        q.used_ring = used;
        q.ready = true;

        let mut blk = CowBlockDevice::new(vec![0u8; SECTOR_SIZE * 4]);
        assert_eq!(blk.process_queue(&mut q, &mem).unwrap(), 1);
        let mut st = [0u8; 1];
        mem.read_bytes(status, &mut st).unwrap();
        assert_eq!(st[0], VIRTIO_BLK_S_OK);
        assert_eq!(blk.read_sector(0).unwrap()[0], 0xAB);

        // Now test console TX queue
        let cdata = 0x7000;
        mem.write_bytes(cdata, b"ZuberoTX").unwrap();
        mem.write_u64(desc, cdata).unwrap();
        mem.write_u32(desc + 8, 8).unwrap();
        mem.write_u16(desc + 12, 0).unwrap();
        mem.write_u16(avail + 4, 0).unwrap();
        mem.write_u16(avail + 2, 1).unwrap();

        let mut cq = SplitVirtqueue::new(8).unwrap();
        cq.desc_table = desc;
        cq.avail_ring = avail;
        cq.used_ring = used;
        cq.ready = true;
        let mut con = VirtioConsole::new();
        assert_eq!(con.process_tx_queue(&mut cq, &mem).unwrap(), 1);
        assert_eq!(con.tx, b"ZuberoTX");
    }

    #[test]
    fn file_backed_cow_block_and_mmio_capacity() {
        let path = std::env::temp_dir().join("zubero-cow-test.img");
        let mut raw = vec![0x33u8; SECTOR_SIZE * 2];
        raw[0] = 0x7F;
        std::fs::write(&path, &raw).unwrap();

        let mut ro = CowBlockDevice::from_file(&path, true).unwrap();
        assert_eq!(ro.num_sectors(), 2);
        assert_eq!(ro.read_sector(0).unwrap()[0], 0x7F);
        assert!(!ro.write_sector(0, [0x99u8; SECTOR_SIZE]));

        let mut rw = CowBlockDevice::from_file(&path, false).unwrap();
        assert!(rw.write_sector(0, [0x99u8; SECTOR_SIZE]));
        assert_eq!(rw.read_sector(0).unwrap()[0], 0x99);
        assert_eq!(rw.read_sector(1).unwrap()[0], 0x33);

        let mut t = crate::VirtioMmioTransport::new(crate::device_id::BLOCK, VIRTIO_BLK_F_RO);
        t.set_blk_capacity(0x0000_0001_0000_0042);
        assert_eq!(t.read_reg(0x100), 0x0000_0042);
        assert_eq!(t.read_reg(0x104), 0x0000_0001);

        let _ = std::fs::remove_file(&path);
    }
}
