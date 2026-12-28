//! Host-side VirtIO vsock bridge: exposes a loopback TCP port that tunnels to a
//! guest AF_VSOCK listener (default guest CID 3, port 5555 for `adbd`), and
//! serves the guest-initiated `qemud` sensors channel on host port 5000.
//!
//! The bridge implements the host end of the `virtio-vsock` stream protocol:
//! it initiates connections with `OP_REQUEST`, accepts guest-initiated service
//! connections, tracks per-connection credit windows, and relays `OP_RW`
//! payloads between the backend (TCP or qemud sensors) and the guest's
//! virtqueue-backed RX/TX packet queues.

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};
use zubero_virtio::devices::{
    VirtioVsock, VsockHeader, VIRTIO_VSOCK_OP_CREDIT_REQUEST, VIRTIO_VSOCK_OP_CREDIT_UPDATE,
    VIRTIO_VSOCK_OP_REQUEST, VIRTIO_VSOCK_OP_RESPONSE, VIRTIO_VSOCK_OP_RST, VIRTIO_VSOCK_OP_RW,
    VIRTIO_VSOCK_OP_SHUTDOWN, VIRTIO_VSOCK_TYPE_STREAM, VSOCK_ADB_PORT, VSOCK_HOST_CID,
};

const HOST_BUF_ALLOC: u32 = 256 * 1024;
/// Maximum payload in a single host->guest `OP_RW` packet. Kept below a page so
/// it always fits a virtio-vsock RX buffer.
const MAX_RW_CHUNK: usize = 1024;
const MAX_TCP_BACKLOG: usize = 1024 * 1024;
const EPHEMERAL_PORT_MIN: u32 = 40000;
const EPHEMERAL_PORT_MAX: u32 = 55000;

/// Host port for the guest-initiated `qemud` sensors service (CID 2, port
/// 5000). The Android sensors HAL opens `pipe:qemud:sensors` over AF_VSOCK and
/// aborts if this connection fails.
const QEMUD_SENSORS_PORT: u32 = 5000;
const QEMUD_SERVICE_NAME: &[u8] = b"pipe:qemud:sensors";
/// Bitmask of emulated sensors advertised to the HAL: handles 0..7
/// (acceleration, gyroscope, magnetic-field, orientation, temperature,
/// proximity, light, pressure).
const QEMUD_SENSORS_MASK: u32 = 0x00ff;
const QEMUD_MAX_FRAME: usize = 1024 * 1024;
const QEMUD_ANNOUNCE_MAX: usize = 64;

fn debug_enabled() -> bool {
    std::env::var_os("ZUBERO_VSOCK_DEBUG").is_some()
}

/// Minimal host-side `qemud` sensors service matching the wire protocol used
/// by Android's `qemu_pipe_open_ns("qemud", "sensors")` transport: the guest
/// first writes the NUL-terminated service announcement, then exchanges
/// frames prefixed by a 4-byte lowercase ASCII hex length header.
struct QemudSensors {
    announced: bool,
    announce_buf: Vec<u8>,
    inbuf: Vec<u8>,
    delay_ms: u32,
    enabled_mask: u32,
    next_event: Instant,
}

impl QemudSensors {
    fn new() -> Self {
        Self {
            announced: false,
            announce_buf: Vec::new(),
            inbuf: Vec::new(),
            delay_ms: 800,
            enabled_mask: 0,
            next_event: Instant::now(),
        }
    }

    fn queue_frame(out: &mut VecDeque<u8>, payload: &[u8]) {
        let header = format!("{:04x}", payload.len());
        out.extend(header.bytes());
        out.extend(payload.iter().copied());
    }

    fn handle_command(&mut self, payload: &[u8], out: &mut VecDeque<u8>) {
        let Ok(cmd) = std::str::from_utf8(payload) else {
            return;
        };
        if debug_enabled() {
            eprintln!("[vsock] qemud sensors cmd={cmd:?}");
        }
        if cmd == "list-sensors" {
            let reply = format!("{QEMUD_SENSORS_MASK}");
            Self::queue_frame(out, reply.as_bytes());
        } else if cmd == "wake" {
            Self::queue_frame(out, b"wake");
        } else if let Some(rest) = cmd.strip_prefix("set-delay:") {
            if let Ok(ms) = rest.trim().parse::<u32>() {
                self.delay_ms = ms.max(1);
                self.next_event = Instant::now() + Duration::from_millis(self.delay_ms as u64);
            }
        } else if let Some(rest) = cmd.strip_prefix("set:") {
            if let Some((name, state)) = rest.rsplit_once(':') {
                let enabled = state.starts_with('1');
                let bit = sensor_bit_from_name(name);
                if let Some(bit) = bit {
                    if enabled {
                        self.enabled_mask |= 1 << bit;
                    } else {
                        self.enabled_mask &= !(1 << bit);
                    }
                    self.next_event = Instant::now();
                }
            }
        } else if cmd.starts_with("time:") || cmd.starts_with("guest-sync:") {
            // Time synchronization hints; no reply expected.
        }
    }

    /// Emit periodic sensor sample frames (`<sensor>:<values>`) for every
    /// sensor the HAL has reported active, at the requested sampling delay.
    fn tick(&mut self, out: &mut VecDeque<u8>, now: Instant) {
        if self.enabled_mask == 0 || now < self.next_event {
            return;
        }
        let step = Duration::from_millis(self.delay_ms.max(1) as u64);
        while self.next_event <= now {
            self.next_event += step;
        }
        for bit in 0..16u32 {
            if self.enabled_mask & (1 << bit) == 0 {
                continue;
            }
            let line = sensor_event_line(bit);
            if !line.is_empty() {
                Self::queue_frame(out, line.as_bytes());
            }
        }
    }

    /// Consume guest bytes for this connection, appending any framed replies
    /// to `out`.
    fn feed(&mut self, data: &[u8], out: &mut VecDeque<u8>) {
        if !self.announced {
            self.announce_buf.extend_from_slice(data);
            if let Some(nul) = self.announce_buf.iter().position(|&b| b == 0) {
                let announce = self.announce_buf[..nul].to_vec();
                let rest = self.announce_buf[nul + 1..].to_vec();
                if debug_enabled() {
                    eprintln!(
                        "[vsock] qemud sensors announce {:?}",
                        String::from_utf8_lossy(&announce)
                    );
                }
                if !announce.starts_with(QEMUD_SERVICE_NAME) && debug_enabled() {
                    eprintln!("[vsock] qemud sensors unexpected announce");
                }
                self.announced = true;
                self.announce_buf.clear();
                self.inbuf.extend_from_slice(&rest);
            } else if self.announce_buf.len() > QEMUD_ANNOUNCE_MAX {
                self.announced = true;
                self.announce_buf.clear();
            } else {
                return;
            }
        } else {
            self.inbuf.extend_from_slice(data);
        }

        loop {
            if self.inbuf.len() < 4 {
                break;
            }
            let (len, header_len) = if self.inbuf[0] & 0x80 != 0 {
                let raw = u32::from_be_bytes(self.inbuf[..4].try_into().unwrap());
                ((raw & 0x7fff_ffff) as usize, 4usize)
            } else {
                let Ok(text) = std::str::from_utf8(&self.inbuf[..4]) else {
                    self.inbuf.clear();
                    break;
                };
                let Ok(len) = usize::from_str_radix(text, 16) else {
                    self.inbuf.clear();
                    break;
                };
                (len, 4usize)
            };
            if len > QEMUD_MAX_FRAME {
                self.inbuf.clear();
                break;
            }
            if self.inbuf.len() < header_len + len {
                break;
            }
            let payload = self.inbuf[header_len..header_len + len].to_vec();
            self.inbuf.drain(..header_len + len);
            self.handle_command(&payload, out);
        }
    }
}

/// Bit positions match `goldfish::getQemuSensorNameByHandle` in the guest
/// sensors HAL (`android.hardware.sensors@2.1-impl.ranchu.so`).
fn sensor_bit_from_name(name: &str) -> Option<u32> {
    match name {
        "acceleration" => Some(0),
        "gyroscope" => Some(1),
        "magnetic-field" => Some(2),
        "orientation" => Some(3),
        "temperature" => Some(4),
        "proximity" => Some(5),
        "light" => Some(6),
        "pressure" => Some(7),
        "humidity" => Some(8),
        "magnetic-field-uncalibrated" => Some(9),
        "gyroscope-uncalibrated" => Some(10),
        "hinge-angle0" => Some(11),
        "hinge-angle1" => Some(12),
        "hinge-angle2" => Some(13),
        "heart-rate" => Some(14),
        "rgbc-light" => Some(15),
        _ => None,
    }
}

/// Payload line for one emulated sensor in the qemud sensors wire format
/// understood by `MultihalSensors::parseQemuSensorEventLocked`.
fn sensor_event_line(bit: u32) -> &'static str {
    match bit {
        0 => "acceleration:0.000000:0.000000:9.806650",
        1 => "gyroscope:0.000000:0.000000:0.000000",
        2 => "magnetic:0.000000:45.000000:0.000000",
        3 => "orientation:0.000000:0.000000:0.000000",
        4 => "temperature:25.000000",
        5 => "proximity:5.000000",
        6 => "light:100.000000",
        7 => "pressure:1013.250000",
        8 => "humidity:50.000000",
        9 => "magnetic-uncalibrated:0.000000:45.000000:0.000000",
        10 => "gyroscope-uncalibrated:0.000000:0.000000:0.000000",
        11 => "hinge-angle0:0.000000",
        12 => "hinge-angle1:0.000000",
        13 => "hinge-angle2:0.000000",
        14 => "heart-rate:72.000000",
        // The goldfish sensor parser has no `rgbc-light` event case, so this
        // handle is intentionally advertised out of the active mask and emits
        // no event line if enabled.
        15 => "",
        _ => "",
    }
}

enum Backend {
    Tcp(TcpStream),
    QemudSensors(QemudSensors),
}

struct VsockConnection {
    host_port: u32,
    guest_port: u32,
    backend: Backend,
    established: bool,
    to_backend: VecDeque<u8>,
    from_backend: VecDeque<u8>,
    /// Bytes the host has accepted from the guest (`fwd_cnt` advertised to guest).
    rx_cnt: u32,
    /// Bytes the host has sent to the guest (compared against guest `fwd_cnt`).
    tx_cnt: u32,
    guest_buf_alloc: u32,
    guest_fwd_cnt: u32,
    credit_requested: bool,
    backend_eof: bool,
    dead: bool,
}

impl VsockConnection {
    fn available_guest_credit(&self) -> u32 {
        let outstanding = self.tx_cnt.wrapping_sub(self.guest_fwd_cnt);
        self.guest_buf_alloc.saturating_sub(outstanding)
    }
}

/// Loopback TCP <-> guest vsock bridge owned by a `VmInstance`.
pub struct VsockHostBridge {
    bind_addr: String,
    listener: Option<TcpListener>,
    bind_logged: bool,
    next_bind_attempt: Instant,
    connections: Vec<VsockConnection>,
    next_host_port: u32,
}

impl std::fmt::Debug for VsockHostBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VsockHostBridge")
            .field("bind_addr", &self.bind_addr)
            .field("listening", &self.listener.is_some())
            .field("connections", &self.connections.len())
            .finish()
    }
}

impl VsockHostBridge {
    /// Create a bridge bound lazily on the loopback host port (default 5555,
    /// override with `ZUBERO_VSOCK_HOST_PORT`).
    pub fn new() -> Self {
        let port = std::env::var("ZUBERO_VSOCK_HOST_PORT")
            .ok()
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(5555);
        Self {
            bind_addr: format!("127.0.0.1:{port}"),
            listener: None,
            bind_logged: false,
            next_bind_attempt: Instant::now(),
            connections: Vec::new(),
            next_host_port: EPHEMERAL_PORT_MIN,
        }
    }

    fn ensure_listener(&mut self) {
        if self.listener.is_some() {
            return;
        }
        let now = Instant::now();
        if now < self.next_bind_attempt {
            return;
        }
        self.next_bind_attempt = now + Duration::from_secs(1);
        match TcpListener::bind(&self.bind_addr) {
            Ok(listener) => {
                if let Err(e) = listener.set_nonblocking(true) {
                    eprintln!("[vsock] failed to set listener nonblocking: {e}");
                }
                if !self.bind_logged {
                    eprintln!("[vsock] host TCP bridge listening on {}", self.bind_addr);
                    self.bind_logged = true;
                }
                self.listener = Some(listener);
            }
            Err(e) => {
                if !self.bind_logged {
                    eprintln!(
                        "[vsock] host TCP bridge could not bind {}: {e}",
                        self.bind_addr
                    );
                    self.bind_logged = true;
                }
            }
        }
    }

    fn alloc_host_port(&mut self) -> u32 {
        for _ in 0..(EPHEMERAL_PORT_MAX - EPHEMERAL_PORT_MIN) {
            let port = self.next_host_port;
            self.next_host_port += 1;
            if self.next_host_port > EPHEMERAL_PORT_MAX {
                self.next_host_port = EPHEMERAL_PORT_MIN;
            }
            if !self.connections.iter().any(|c| c.host_port == port) {
                return port;
            }
        }
        EPHEMERAL_PORT_MIN
    }

    fn header(
        guest_cid: u64,
        host_port: u32,
        guest_port: u32,
        op: u16,
        flags: u32,
        fwd_cnt: u32,
    ) -> VsockHeader {
        VsockHeader {
            src_cid: VSOCK_HOST_CID,
            dst_cid: guest_cid,
            src_port: host_port,
            dst_port: guest_port,
            len: 0,
            kind: VIRTIO_VSOCK_TYPE_STREAM,
            op,
            flags,
            buf_alloc: HOST_BUF_ALLOC,
            fwd_cnt,
        }
    }

    fn send_control(
        vsock: &mut VirtioVsock,
        host_port: u32,
        guest_port: u32,
        op: u16,
        flags: u32,
        fwd_cnt: u32,
    ) {
        let hdr = Self::header(vsock.guest_cid, host_port, guest_port, op, flags, fwd_cnt);
        vsock.put_rx_packet(hdr, Vec::new());
    }

    fn accept_connections(&mut self, vsock: &mut VirtioVsock) {
        self.ensure_listener();
        let mut accepted = Vec::new();
        if let Some(listener) = self.listener.as_ref() {
            loop {
                match listener.accept() {
                    Ok((stream, peer)) => accepted.push((stream, peer)),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) => {
                        if debug_enabled() {
                            eprintln!("[vsock] accept error: {e}");
                        }
                        break;
                    }
                }
            }
        }
        for (stream, peer) in accepted {
            let _ = stream.set_nonblocking(true);
            let _ = stream.set_nodelay(true);
            let host_port = self.alloc_host_port();
            if debug_enabled() {
                eprintln!(
                    "[vsock] tcp connect {peer} -> host_port={host_port} guest_port={VSOCK_ADB_PORT}"
                );
            }
            self.connections.push(VsockConnection {
                host_port,
                guest_port: VSOCK_ADB_PORT,
                backend: Backend::Tcp(stream),
                established: false,
                to_backend: VecDeque::new(),
                from_backend: VecDeque::new(),
                rx_cnt: 0,
                tx_cnt: 0,
                guest_buf_alloc: 0,
                guest_fwd_cnt: 0,
                credit_requested: false,
                backend_eof: false,
                dead: false,
            });
            Self::send_control(
                vsock,
                host_port,
                VSOCK_ADB_PORT,
                VIRTIO_VSOCK_OP_REQUEST,
                0,
                0,
            );
        }
    }

    fn handle_guest_packets(&mut self, vsock: &mut VirtioVsock) {
        while let Some(pkt) = vsock.tx_packets.pop_front() {
            let hdr = pkt.header;
            if hdr.kind != VIRTIO_VSOCK_TYPE_STREAM {
                continue;
            }

            // Guest-initiated connection to the qemud sensors service.
            if hdr.op == VIRTIO_VSOCK_OP_REQUEST && hdr.dst_port == QEMUD_SENSORS_PORT {
                self.connections.retain(|c| {
                    !(c.host_port == QEMUD_SENSORS_PORT && c.guest_port == hdr.src_port)
                });
                if debug_enabled() {
                    eprintln!(
                        "[vsock] guest qemud request src_port={} dst_port={} src_cid={} dst_cid={}",
                        hdr.src_port, hdr.dst_port, hdr.src_cid, hdr.dst_cid
                    );
                }
                self.connections.push(VsockConnection {
                    host_port: QEMUD_SENSORS_PORT,
                    guest_port: hdr.src_port,
                    backend: Backend::QemudSensors(QemudSensors::new()),
                    established: true,
                    to_backend: VecDeque::new(),
                    from_backend: VecDeque::new(),
                    rx_cnt: 0,
                    tx_cnt: 0,
                    guest_buf_alloc: hdr.buf_alloc,
                    guest_fwd_cnt: hdr.fwd_cnt,
                    credit_requested: false,
                    backend_eof: false,
                    dead: false,
                });
                let reply = VsockHeader {
                    src_cid: VSOCK_HOST_CID,
                    dst_cid: hdr.src_cid,
                    src_port: hdr.dst_port,
                    dst_port: hdr.src_port,
                    len: 0,
                    kind: VIRTIO_VSOCK_TYPE_STREAM,
                    op: VIRTIO_VSOCK_OP_RESPONSE,
                    flags: 0,
                    buf_alloc: HOST_BUF_ALLOC,
                    fwd_cnt: 0,
                };
                vsock.put_rx_packet(reply, Vec::new());
                continue;
            }

            let conn_idx = self
                .connections
                .iter()
                .position(|c| c.host_port == hdr.dst_port && c.guest_port == hdr.src_port);
            let Some(idx) = conn_idx else {
                // Guest-initiated connection to a host port we don't serve, or a
                // packet for an already-closed connection: reset it.
                if debug_enabled() {
                    eprintln!(
                        "[vsock] unknown guest pkt op={} len={} src_port={} dst_port={} src_cid={} dst_cid={}",
                        hdr.op,
                        pkt.payload.len(),
                        hdr.src_port,
                        hdr.dst_port,
                        hdr.src_cid,
                        hdr.dst_cid
                    );
                }
                if hdr.op != VIRTIO_VSOCK_OP_RST {
                    let reply = VsockHeader {
                        src_cid: VSOCK_HOST_CID,
                        dst_cid: hdr.src_cid,
                        src_port: hdr.dst_port,
                        dst_port: hdr.src_port,
                        len: 0,
                        kind: VIRTIO_VSOCK_TYPE_STREAM,
                        op: VIRTIO_VSOCK_OP_RST,
                        flags: 0,
                        buf_alloc: 0,
                        fwd_cnt: 0,
                    };
                    vsock.put_rx_packet(reply, Vec::new());
                }
                continue;
            };
            let conn = &mut self.connections[idx];
            if hdr.buf_alloc != 0 {
                conn.guest_buf_alloc = hdr.buf_alloc;
            }
            conn.guest_fwd_cnt = hdr.fwd_cnt;
            conn.credit_requested = false;
            if debug_enabled() {
                eprintln!(
                    "[vsock] guest pkt op={} len={} flags={} buf_alloc={} fwd_cnt={} host_port={}",
                    hdr.op,
                    pkt.payload.len(),
                    hdr.flags,
                    hdr.buf_alloc,
                    hdr.fwd_cnt,
                    conn.host_port
                );
            }
            match hdr.op {
                VIRTIO_VSOCK_OP_RESPONSE => {
                    conn.established = true;
                }
                VIRTIO_VSOCK_OP_RW if !pkt.payload.is_empty() => {
                    conn.rx_cnt = conn.rx_cnt.wrapping_add(pkt.payload.len() as u32);
                    conn.to_backend.extend(pkt.payload.iter().copied());
                    Self::send_control(
                        vsock,
                        conn.host_port,
                        conn.guest_port,
                        VIRTIO_VSOCK_OP_CREDIT_UPDATE,
                        0,
                        conn.rx_cnt,
                    );
                }
                VIRTIO_VSOCK_OP_RW => {}
                VIRTIO_VSOCK_OP_CREDIT_REQUEST => {
                    Self::send_control(
                        vsock,
                        conn.host_port,
                        conn.guest_port,
                        VIRTIO_VSOCK_OP_CREDIT_UPDATE,
                        0,
                        conn.rx_cnt,
                    );
                }
                VIRTIO_VSOCK_OP_CREDIT_UPDATE => {}
                VIRTIO_VSOCK_OP_RST => {
                    conn.dead = true;
                }
                VIRTIO_VSOCK_OP_SHUTDOWN => {
                    // Guest closed (or half-closed) the stream; drop the backend.
                    conn.dead = true;
                }
                _ => {}
            }
        }
    }

    fn pump_backend(conn: &mut VsockConnection) {
        match &mut conn.backend {
            Backend::Tcp(tcp) => {
                // Flush guest->TCP data first.
                while !conn.to_backend.is_empty() {
                    let (written, io_res) = {
                        let (a, b) = conn.to_backend.as_slices();
                        if !a.is_empty() {
                            match tcp.write(a) {
                                Ok(n) => (n, Ok(())),
                                Err(e) if e.kind() == ErrorKind::WouldBlock => (0, Ok(())),
                                Err(e) => (0, Err(e)),
                            }
                        } else {
                            match tcp.write(b) {
                                Ok(n) => (n, Ok(())),
                                Err(e) if e.kind() == ErrorKind::WouldBlock => (0, Ok(())),
                                Err(e) => (0, Err(e)),
                            }
                        }
                    };
                    if io_res.is_err() {
                        conn.dead = true;
                        break;
                    }
                    if written == 0 {
                        break;
                    }
                    conn.to_backend.drain(..written);
                }
                if conn.dead {
                    return;
                }

                // Drain TCP input into memory (bounded).
                if !conn.backend_eof && conn.from_backend.len() < MAX_TCP_BACKLOG {
                    let mut buf = [0u8; 8192];
                    loop {
                        match tcp.read(&mut buf) {
                            Ok(0) => {
                                conn.backend_eof = true;
                                break;
                            }
                            Ok(n) => {
                                conn.from_backend.extend(buf[..n].iter().copied());
                                if conn.from_backend.len() >= MAX_TCP_BACKLOG {
                                    break;
                                }
                            }
                            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                            Err(_) => {
                                conn.dead = true;
                                break;
                            }
                        }
                    }
                }
            }
            Backend::QemudSensors(sensors) => {
                if !conn.to_backend.is_empty() {
                    let data: Vec<u8> = conn.to_backend.drain(..).collect();
                    sensors.feed(&data, &mut conn.from_backend);
                }
                if conn.from_backend.len() < MAX_TCP_BACKLOG {
                    sensors.tick(&mut conn.from_backend, Instant::now());
                }
            }
        }
    }

    fn pump_connections(&mut self, vsock: &mut VirtioVsock) {
        let guest_cid = vsock.guest_cid;
        for conn in self.connections.iter_mut() {
            if conn.dead {
                continue;
            }

            Self::pump_backend(conn);
            if conn.dead {
                continue;
            }

            // Relay pending bytes to the guest within the advertised credit.
            if conn.established {
                loop {
                    if conn.from_backend.is_empty() {
                        break;
                    }
                    let available = conn.available_guest_credit();
                    if available == 0 {
                        if !conn.credit_requested {
                            Self::send_control(
                                vsock,
                                conn.host_port,
                                conn.guest_port,
                                VIRTIO_VSOCK_OP_CREDIT_REQUEST,
                                0,
                                conn.rx_cnt,
                            );
                            conn.credit_requested = true;
                        }
                        break;
                    }
                    let chunk_len = (conn.from_backend.len())
                        .min(available as usize)
                        .min(MAX_RW_CHUNK);
                    let mut chunk = Vec::with_capacity(chunk_len);
                    for _ in 0..chunk_len {
                        chunk.push(conn.from_backend.pop_front().unwrap());
                    }
                    conn.tx_cnt = conn.tx_cnt.wrapping_add(chunk_len as u32);
                    let hdr = Self::header(
                        guest_cid,
                        conn.host_port,
                        conn.guest_port,
                        VIRTIO_VSOCK_OP_RW,
                        0,
                        conn.rx_cnt,
                    );
                    vsock.put_rx_packet(hdr, chunk);
                }
            }

            // TCP EOF: tell the guest both directions are shut down.
            if conn.backend_eof && conn.to_backend.is_empty() {
                Self::send_control(
                    vsock,
                    conn.host_port,
                    conn.guest_port,
                    VIRTIO_VSOCK_OP_SHUTDOWN,
                    3,
                    conn.rx_cnt,
                );
                conn.dead = true;
            }
        }
        self.connections.retain(|c| !c.dead);
    }

    /// Drive all pending host-side vsock work: accept loopback TCP connections,
    /// consume guest TX packets, relay payloads, and enqueue host->guest packets.
    pub fn pump(&mut self, vsock: &mut VirtioVsock) {
        self.accept_connections(vsock);
        self.handle_guest_packets(vsock);
        self.pump_connections(vsock);
    }
}

impl Default for VsockHostBridge {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn framed(cmd: &str) -> Vec<u8> {
        let mut v = format!("{:04x}", cmd.len()).into_bytes();
        v.extend_from_slice(cmd.as_bytes());
        v
    }

    fn pop_frame(out: &mut VecDeque<u8>) -> String {
        assert!(out.len() >= 4);
        let header: String = (0..4).map(|_| out.pop_front().unwrap() as char).collect();
        let len = usize::from_str_radix(&header, 16).unwrap();
        let payload: Vec<u8> = (0..len).map(|_| out.pop_front().unwrap()).collect();
        String::from_utf8(payload).unwrap()
    }

    #[test]
    fn qemud_sensor_handle_bits_match_hal_table() {
        let expected = [
            ("acceleration", 0),
            ("gyroscope", 1),
            ("magnetic-field", 2),
            ("orientation", 3),
            ("temperature", 4),
            ("proximity", 5),
            ("light", 6),
            ("pressure", 7),
            ("humidity", 8),
            ("magnetic-field-uncalibrated", 9),
            ("gyroscope-uncalibrated", 10),
            ("hinge-angle0", 11),
            ("hinge-angle1", 12),
            ("hinge-angle2", 13),
            ("heart-rate", 14),
            ("rgbc-light", 15),
        ];
        for (name, bit) in expected {
            assert_eq!(sensor_bit_from_name(name), Some(bit), "{name}");
            if bit == 15 {
                // The guest parser does not handle `rgbc-light` frames.
                assert!(sensor_event_line(bit).is_empty(), "{name}");
            } else {
                assert!(!sensor_event_line(bit).is_empty(), "{name}");
            }
        }
        assert!(sensor_event_line(2).starts_with("magnetic:"));
        assert!(sensor_event_line(9).starts_with("magnetic-uncalibrated:"));
        assert_eq!(sensor_bit_from_name("bogus"), None);
    }

    #[test]
    fn qemud_sensors_lists_mask_and_emits_enabled_events() {
        let mut sensors = QemudSensors::new();
        let mut out = VecDeque::new();
        let mut input = b"pipe:qemud:sensors\0".to_vec();
        input.extend_from_slice(&framed("list-sensors"));
        sensors.feed(&input, &mut out);
        assert_eq!(pop_frame(&mut out), "255");

        sensors.feed(&framed("set:gyroscope:1"), &mut out);
        sensors.feed(&framed("set-delay:200"), &mut out);
        assert_eq!(sensors.delay_ms, 200);

        let now = Instant::now() + Duration::from_millis(250);
        sensors.tick(&mut out, now);
        assert_eq!(
            pop_frame(&mut out),
            sensor_event_line(1),
            "gyroscope event at handle bit 1"
        );

        // Not due again until the configured delay elapses.
        sensors.tick(&mut out, now);
        assert!(out.is_empty());
        sensors.tick(&mut out, now + Duration::from_millis(200));
        assert_eq!(pop_frame(&mut out), sensor_event_line(1));

        sensors.feed(&framed("set:gyroscope:0"), &mut out);
        sensors.tick(&mut out, now + Duration::from_secs(5));
        assert!(out.is_empty());
    }
}
