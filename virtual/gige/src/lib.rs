//! vgige-front-gige: the GigE Vision front-end — the virtual device a
//! remote client sees. [`GigEFront`] adapts [`RegisterSpace`] to
//! `gentl_gvcp`'s [`DeviceHandler`] (discovery identity, register/memory
//! dispatch) for [`GvcpServer`]; [`GvspSession`] is the [`FrameSession`]
//! that re-emits relayed frames as GigE Vision 3.0 GVSP blocks (20-byte
//! extended header, 36-byte leader body, 8-byte trailer), block_id from 1
//! per channel open (R-259st), sliced to the virtual SCPS0 (§36.58
//! total-size semantics). The virtual device claims GigE Vision 3.0 to
//! match that wire form.
//!
//! Roadmap: a USB3 Vision gadget front (Step 3) implements `FrameSession`
//! against a gadget device and owns a different device model — it will not
//! use [`RegisterSpace`] (no GVCP register space on USB), which is why the
//! front is a crate, not a trait hierarchy.

use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gentl_core::GentlResult;
use gentl_gvcp::gvsp::*;
use gentl_gvcp::registers as reg;
use gentl_gvcp::wire::*;
use gentl_gvcp::DeviceHandler;
use vgige_core::{
    packet_delay, virtual_payload_chunk, CanonicalFrame, FrameSession, RegisterSpace, SharedBack,
    StreamRegs,
};

/// Identity overrides for the up-facing NIC: the virtual device claims
/// this IP and MAC (the down camera's stay hidden from the client).
/// `mask` is the up subnet — the virtual device lives on the up network,
/// so its discovery payload carries the up subnet (the camera's own
/// network stays invisible to the client).
pub struct UpIdentity {
    pub ip: Ipv4Addr,
    pub mac: [u8; 6],
    pub mask: Ipv4Addr,
}

/// Assemble the virtual discovery payload: the camera's identity strings
/// via the back's native bootstrap ([`CameraBack::fetch_identity`]), the
/// up-facing IP/MAC/mask applied, and the network-shaped fields the
/// virtual device owns synthesized:
/// - `spec_version`: the virtual device emits the GigE Vision 3.0 extended
///   GVSP form (20-byte header, 36-byte leader body), so it claims 3.0.
/// - `device_mode`: big-endian + UTF-8 + transmitter. In 1.2 printed bit 0
///   is the endianess bit (1 = big-endian) and printed bits 24-31 are the
///   character-set index (1 = UTF-8); the same MSB stays the 2.x/3.0
///   deprecated always-1 bit.
/// - `ip_config_options/current`: the up NIC is configured by the
///   gateway host, so the claim is persistent-IP + LLA / persistent-IP
///   (§36.5 values; there is no camera NIC to mirror — a U3V back has no
///   network at all);
/// - `default_gateway`: not modeled, 0 (QoI — informational in
///   DISCOVERY_ACK only).
pub fn assemble_identity(back: &SharedBack, up: &UpIdentity) -> GentlResult<DiscoveryInfo> {
    let id = back
        .lock()
        .map_err(|_| gentl_core::GentlError::Io("back lock poisoned".into()))?
        .fetch_identity()
        .map_err(gentl_core::GentlError::GevStatus)?;
    Ok(DiscoveryInfo {
        // The GVSP front is 3.0-form; the downstream camera's native
        // version is not what the virtual wire speaks.
        spec_version_major: 3,
        spec_version_minor: 0,
        device_mode: 0x8000_0001,
        mac: up.mac,
        // §4.3/§4.4: DHCP and LLA support bits are mandatory; the front
        // lives on the up NIC's address and does not implement Persistent
        // IP (§4.2, optional), so its bit stays clear.
        ip_config_options: reg::IP_CFG_DHCP | reg::IP_CFG_LLA,
        ip_config_current: reg::IP_CFG_LLA,
        current_ip: u32::from(up.ip),
        current_subnet_mask: u32::from(up.mask),
        default_gateway: 0,
        manufacturer_name: id.manufacturer,
        model_name: id.model,
        device_version: id.device_version,
        manufacturer_info: String::new(),
        serial_number: id.serial_number,
        user_defined_name: id.user_defined_name,
    })
}

/// The virtual device handed to `gentl_gvcp::GvcpServer`: discovery
/// identity plus register-space dispatch. All behavioral semantics live in
/// [`RegisterSpace`] (vgige-core). Cloneable: the server owns one instance,
/// the assembler keeps a clone for ordered shutdown.
#[derive(Clone)]
pub struct GigEFront {
    identity: DiscoveryInfo,
    space: RegisterSpace,
    pending_test_packet: Arc<Mutex<Option<u32>>>,
}

impl GigEFront {
    pub fn new(identity: DiscoveryInfo, space: RegisterSpace) -> Self {
        Self {
            identity,
            space,
            pending_test_packet: Arc::new(Mutex::new(None)),
        }
    }

    fn maybe_fire_test_packet(&self) {
        let mut pending = match self.pending_test_packet.lock() {
            Ok(p) => p,
            Err(_) => return,
        };
        let Some(size) = *pending else { return };
        let scp = self.space.read_reg(reg::SCP0).unwrap_or(0);
        let scda = self.space.read_reg(reg::SCDA0).unwrap_or(0);
        let port = reg::scp_host_port(scp);
        if port == 0 || scda == 0 {
            return;
        }
        if let Some(packet) = build_test_packet(size) {
            if let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) {
                let target = SocketAddr::from((Ipv4Addr::from(scda), port));
                set_dont_fragment(&socket);
                // §11.7 asks for DF on the test packet, but a host may request
                // a packet size above the path MTU (NI-IMAQdx defaults to
                // PacketSize=8000 on a 1500-MTU link). A DF send would then
                // fail with EMSGSIZE and the host reports 0xBFF69031. Fall
                // back to a fragmentable send so the probe still arrives with
                // the requested total length.
                if socket.send_to(&packet, target).is_err() {
                    clear_dont_fragment(&socket);
                    let _ = socket.send_to(&packet, target);
                }
            }
        }
        *pending = None;
    }
}

impl DeviceHandler for GigEFront {
    fn discovery_info(&self) -> DiscoveryInfo {
        let mut info = self.identity.clone();
        // A successful FORCEIP updates the virtual address state; make the
        // discovery answer agree with the CURRENT_IP register.
        info.current_ip = self.space.current_ip();
        info.current_subnet_mask = self.space.current_subnet_mask();
        info
    }

    fn tick(&self) {
        self.space.tick();
    }

    fn pending_timeout_ms(&self) -> u16 {
        self.space.pending_timeout()
    }

    fn pending_ack_before(&self, command: u16, payload: &[u8]) -> bool {
        // Opening the downstream stream (SCP0 non-zero) is the one gateway
        // operation that can block on the camera long enough to need a
        // PENDING_ACK; all local register accesses are immediate. A
        // WRITEREG may carry several address/value pairs, so scan all of
        // them, not just the first.
        if command != WRITEREG_CMD || payload.len() < 8 || payload.len() % 8 != 0 {
            return false;
        }
        payload.chunks_exact(8).any(|pair| {
            let addr = u32::from_be_bytes([pair[0], pair[1], pair[2], pair[3]]);
            let value = u32::from_be_bytes([pair[4], pair[5], pair[6], pair[7]]);
            addr == reg::SCP0 && value != 0
        })
    }

    fn pending_begin(&self) {
        self.space.pending_begin();
    }

    fn pending_end(&self) {
        self.space.pending_end();
    }

    fn force_ip(&self, _peer: SocketAddr, request: ForceIpRequest) -> ForceIpOutcome {
        self.space.force_ip(&request)
    }

    fn read_reg(&self, addr: u32) -> Result<u32, u16> {
        self.space.read_reg(addr)
    }

    fn read_reg_from(&self, peer: SocketAddr, addr: u32) -> Result<u32, u16> {
        self.space.read_reg_from(peer, addr)
    }

    fn write_reg(&self, addr: u32, value: u32) -> Result<(), u16> {
        self.write_reg_from(
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            addr,
            value,
        )
    }

    fn write_reg_from(&self, peer: SocketAddr, addr: u32, value: u32) -> Result<(), u16> {
        let result = self.space.write_reg_from(peer, addr, value);
        if result.is_ok() {
            if addr == reg::SCPS0 && value & reg::SCPS_FIRE_TEST_PACKET != 0 {
                // R-562st: the register holds the rounded size; the test
                // packet must use that value, not the host's raw request.
                let stored = self.space.read_reg(reg::SCPS0).unwrap_or(value);
                if let Ok(mut pending) = self.pending_test_packet.lock() {
                    *pending = Some(reg::scps_packet_size(stored));
                }
            }
            if addr == reg::SCPS0 || addr == reg::SCP0 || addr == reg::SCDA0 {
                self.maybe_fire_test_packet();
            }
        }
        result
    }

    fn packet_resend(&self, channel: u16, block_id: u64, first: u32, last: u32) {
        self.space.packet_resend(channel, block_id, first, last);
    }

    fn read_mem(&self, addr: u32, count: u16) -> Result<Vec<u8>, u16> {
        self.space.read_block(addr, count)
    }

    fn read_mem_from(&self, peer: SocketAddr, addr: u32, count: u16) -> Result<Vec<u8>, u16> {
        self.space.read_mem_from(peer, addr, count)
    }

    fn write_mem(&self, addr: u32, data: &[u8]) -> Result<(), u16> {
        self.space.write_block(addr, data)
    }

    fn write_mem_from(&self, peer: SocketAddr, addr: u32, data: &[u8]) -> Result<(), u16> {
        self.space.write_mem_from(peer, addr, data)
    }

    fn write_mem_from_progress(
        &self,
        peer: SocketAddr,
        addr: u32,
        data: &[u8],
    ) -> Result<(), (u16, u32)> {
        self.space.write_mem_from_progress(peer, addr, data)
    }
}

/// §11.7: the test packet is sent with IPv4 Don't Fragment set.
#[cfg(target_os = "linux")]
fn set_dont_fragment(socket: &UdpSocket) {
    use std::os::fd::AsRawFd;
    let value: libc::c_int = libc::IP_PMTUDISC_DO;
    unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IP,
            libc::IP_MTU_DISCOVER,
            &value as *const libc::c_int as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

#[cfg(windows)]
fn set_dont_fragment(socket: &UdpSocket) {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{setsockopt, SOCKET};
    const IP_DONTFRAGMENT: i32 = 14;
    let value: u32 = 1;
    unsafe {
        setsockopt(
            socket.as_raw_socket() as SOCKET,
            0, // IPPROTO_IP
            IP_DONTFRAGMENT,
            &value as *const u32 as *const u8,
            std::mem::size_of::<u32>() as i32,
        );
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
fn set_dont_fragment(_socket: &UdpSocket) {}

/// Undo [`set_dont_fragment`] so a datagram larger than the path MTU can be
/// IP-fragmented instead of failing with EMSGSIZE.
#[cfg(target_os = "linux")]
fn clear_dont_fragment(socket: &UdpSocket) {
    use std::os::fd::AsRawFd;
    let value: libc::c_int = libc::IP_PMTUDISC_DONT;
    unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IP,
            libc::IP_MTU_DISCOVER,
            &value as *const libc::c_int as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

#[cfg(windows)]
fn clear_dont_fragment(socket: &UdpSocket) {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{setsockopt, SOCKET};
    const IP_DONTFRAGMENT: i32 = 14;
    let value: u32 = 0;
    unsafe {
        setsockopt(
            socket.as_raw_socket() as SOCKET,
            0, // IPPROTO_IP
            IP_DONTFRAGMENT,
            &value as *const u32 as *const u8,
            std::mem::size_of::<u32>() as i32,
        );
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
fn clear_dont_fragment(_socket: &UdpSocket) {}

fn build_test_packet(total: u32) -> Option<Vec<u8>> {
    let total = total as usize;
    if total < 36 {
        return None;
    }
    let mut packet = vec![0u8; total - 28];
    let mut header = [0u8; GVSP_LEGACY_HEADER_LEN];
    GvspHeader {
        status: 0,
        flag: 0,
        extended_id: false,
        packet_format: 0,
        block_id: 0,
        packet_id: 0,
    }
    .encode_legacy(&mut header);
    packet[..GVSP_LEGACY_HEADER_LEN].copy_from_slice(&header);
    Some(packet)
}

/// GVSP 3.0 encoding session: one UDP sender socket plus the virtual
/// channel's register file (destination and slice size are re-read per
/// frame; SCPS0 cannot change once the first frame was sent, §36.58).
/// PACKETRESEND block cache (§16.7.2): the virtual device keeps the most
/// recent blocks so lost packets can be retransmitted. Bounded by bytes so a
/// 16 MiB relay frame cannot grow the gateway footprint without limit.
const RESEND_MAX_BLOCKS: usize = 8;
// Large frames (e.g. a 4096x2731 Mono16 block is ~21 MiB) leave little
// retransmission headroom at 48 MiB; NI's attribute matrix saturates the
// link and asks for resends of the previous blocks, so keep 8 blocks /
// 256 MiB (the cache is per open stream channel and freed on close).
const RESEND_MAX_BYTES: usize = 256 * 1024 * 1024;

struct CachedBlock {
    block_id: u64,
    /// `(packet_id, encoded datagram)`: leader = 0, payloads from 1, trailer
    /// last (R-264st sequence).
    packets: Vec<(u32, Vec<u8>)>,
}

pub struct GvspSession {
    socket: Option<UdpSocket>,
    regs: Arc<Mutex<StreamRegs>>,
    /// Per-channel-open block sequence (R-259st: restarts at 1).
    next_block_id: u64,
    /// Emit the 1.2 legacy 8-byte-header form instead of the 3.0 extended
    /// form. The default is 3.0; the virtual device advertises 3.0, so the
    /// two must not be mixed on one channel.
    legacy: bool,
    scratch: Vec<u8>,
    /// Recent blocks for PACKETRESEND (§16.7.2), newest last.
    cache: VecDeque<CachedBlock>,
    cache_bytes: usize,
}

impl GvspSession {
    pub fn new(regs: Arc<Mutex<StreamRegs>>) -> Self {
        Self {
            socket: None,
            regs,
            next_block_id: 1,
            legacy: false,
            scratch: Vec::with_capacity(65_535),
            cache: VecDeque::new(),
            cache_bytes: 0,
        }
    }

    /// Keep one transmitted block for retransmission, evicting the oldest
    /// blocks beyond the cache limits (always keeping the newest one).
    fn cache_block(&mut self, block_id: u64, packets: Vec<(u32, Vec<u8>)>) {
        if packets.is_empty() {
            return;
        }
        self.cache_bytes += packets.iter().map(|(_, d)| d.len()).sum::<usize>();
        self.cache.push_back(CachedBlock { block_id, packets });
        while self.cache.len() > 1
            && (self.cache.len() > RESEND_MAX_BLOCKS || self.cache_bytes > RESEND_MAX_BYTES)
        {
            if let Some(old) = self.cache.pop_front() {
                self.cache_bytes -= old.packets.iter().map(|(_, d)| d.len()).sum::<usize>();
            }
        }
    }

    /// Current open channel destination (None while the channel is closing).
    fn current_target(&self) -> Option<SocketAddr> {
        let regs = self.regs.lock().ok()?;
        let target = SocketAddr::from((Ipv4Addr::from(regs.scda), reg::scp_host_port(regs.scp)));
        (target.port() != 0).then_some(target)
    }
}

impl FrameSession for GvspSession {
    fn open(&mut self, _payload_hint: usize) -> Result<(), String> {
        // The GVSP front re-reads the virtual SCPS0 every send_frame, but
        // the relay rejects SCPS writes once transmission is active
        // (§36.58), so the value is fixed for the lifetime of the send.
        // The open-time hint is informational here; fronts with a fixed
        // slice (a U3V gadget MTU) consume it directly — that second use is
        // why the parameter exists on the trait.
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|e| e.to_string())?;
        self.socket = Some(socket);
        Ok(())
    }

    fn send_frame(&mut self, frame: CanonicalFrame) {
        let Some(socket) = &self.socket else { return };
        let (target, chunk, delay) = {
            let regs = self.regs.lock().expect("vgige relay regs poisoned");
            let target =
                SocketAddr::from((Ipv4Addr::from(regs.scda), reg::scp_host_port(regs.scp)));
            let chunk = if self.legacy {
                reg::scps_packet_size(regs.scps)
                    .checked_sub(GVSP_LEGACY_HEADERS_OVERHEAD)
                    .filter(|c| *c >= 1)
                    .unwrap_or(1500 - GVSP_LEGACY_HEADERS_OVERHEAD) as usize
            } else {
                virtual_payload_chunk(regs.scps)
            };
            let delay = packet_delay(regs.scpd, regs.tick_freq);
            (target, chunk, delay)
        };
        if target.port() == 0 {
            return; // channel closing; nothing to address.
        }
        let block_id = self.next_block_id;
        let mut packets: Vec<(u32, Vec<u8>)> = Vec::new();
        if self.legacy {
            send_block_legacy(
                socket,
                target,
                block_id,
                &frame,
                chunk,
                delay,
                &mut self.scratch,
                &mut packets,
            );
        } else {
            send_block(
                socket,
                target,
                block_id,
                &frame,
                chunk,
                delay,
                &mut self.scratch,
                &mut packets,
            );
        }
        self.cache_block(block_id, packets);
        self.next_block_id += 1;
    }

    fn close(&mut self) {
        self.socket = None;
        self.cache.clear();
        self.cache_bytes = 0;
    }

    /// PACKETRESEND (§16.7.2/CR-204st): retransmit the requested packet-id
    /// range from the block cache, marking every resent datagram with
    /// GEV_STATUS_PACKET_RESEND and GEV_FLAG_PACKET_RESEND. An unknown block
    /// or an out-of-range request answers a header-only
    /// GEV_STATUS_PACKET_UNAVAILABLE packet (CR-205st) instead of silence.
    fn packet_resend(&mut self, block_id: u64, first: u32, last: u32) {
        let Some(socket) = &self.socket else {
            return;
        };
        let Some(target) = self.current_target() else {
            return;
        };
        let Some(block) = self.cache.iter().find(|b| b.block_id == block_id) else {
            send_packet_unavailable(socket, target, block_id, first);
            return;
        };
        let mut sent = false;
        for (packet_id, datagram) in &block.packets {
            if *packet_id < first {
                continue;
            }
            if last != u32::MAX && *packet_id > last {
                continue;
            }
            let mut data = datagram.clone();
            data[0..2].copy_from_slice(&GEV_STATUS_PACKET_RESEND.to_be_bytes());
            if !self.legacy {
                let flag = u16::from_be_bytes([data[2], data[3]]) | GEV_FLAG_PACKET_RESEND;
                data[2..4].copy_from_slice(&flag.to_be_bytes());
            }
            let _ = socket.send_to(&data, target);
            sent = true;
        }
        if !sent {
            send_packet_unavailable(socket, target, block_id, first);
        }
    }
}

/// Header-only error packet for a PACKETRESEND the cache cannot serve
/// (CR-205st): 3.0 20-byte header, status PACKET_UNAVAILABLE, the requested
/// block/packet id.
fn send_packet_unavailable(
    socket: &UdpSocket,
    target: SocketAddr,
    block_id: u64,
    packet_id: u32,
) {
    let mut hdr = [0u8; GVSP_HEADER_LEN];
    GvspHeader {
        status: GEV_STATUS_PACKET_UNAVAILABLE,
        flag: 0,
        extended_id: true,
        packet_format: PACKET_FORMAT_DATA_PAYLOAD,
        block_id,
        packet_id,
    }
    .encode(&mut hdr);
    let _ = socket.send_to(&hdr, target);
}

/// Emit one block: 3.0 20-byte EI=1 headers (§24.2), leader body in the
/// 36-byte §25.2.1 layout from the canonical metadata, payload bytes
/// verbatim, 8-byte §25.2.3 trailer body.
fn send_block(
    socket: &UdpSocket,
    target: SocketAddr,
    block_id: u64,
    frame: &CanonicalFrame,
    chunk: usize,
    delay: Duration,
    scratch: &mut Vec<u8>,
    packets: &mut Vec<(u32, Vec<u8>)>,
) {
    let leader = ImageLeader {
        field_id: 0,
        field_count: 0,
        // §25.1: a relayed chunk block keeps its extended-chunk payload type;
        // the payload bytes are the camera's chunk-formatted bytes verbatim.
        payload_type: if frame.chunk.is_some() {
            PAYLOAD_TYPE_IMAGE | PAYLOAD_TYPE_EXTENDED_CHUNK_BIT
        } else {
            PAYLOAD_TYPE_IMAGE
        },
        timestamp: frame.timestamp,
        pixel_format: frame.pixel_format,
        size_x: frame.width,
        size_y: frame.height,
        offset_x: frame.offset_x,
        offset_y: frame.offset_y,
        padding_x: frame.padding_x,
        padding_y: frame.padding_y,
    };
    scratch.clear();
    push_header(scratch, PACKET_FORMAT_DATA_LEADER, block_id, 0);
    scratch.extend_from_slice(&encode_image_leader_body(&leader));
    packets.push((0, scratch.clone()));
    if socket.send_to(scratch, target).is_err() {
        return;
    }
    let packet_id = send_payloads(
        socket,
        target,
        block_id,
        &frame.payload,
        chunk,
        delay,
        false,
        scratch,
        packets,
    );
    scratch.clear();
    push_header(scratch, PACKET_FORMAT_DATA_TRAILER, block_id, packet_id);
    let trailer = match frame.chunk {
        // §25.1 Figure 25-1: the extended trailer reports the chunk block
        // length and the layout id; the host parses the tags from the end.
        Some(region) => encode_image_extended_trailer_body(
            frame.height,
            region.len as u32,
            region.layout_id as u32,
        )
        .to_vec(),
        None => encode_image_trailer_body(frame.height).to_vec(),
    };
    scratch.extend_from_slice(&trailer);
    packets.push((packet_id, scratch.clone()));
    let _ = socket.send_to(scratch, target);
}

/// Emit one block in the 1.2 legacy form: 8-byte common header, 36-byte
/// leader body, payload, 8-byte trailer body. This is a fallback path only:
/// the virtual device advertises 3.0 and uses [`send_block`] by default, so
/// a session must not mix the two forms.
fn send_block_legacy(
    socket: &UdpSocket,
    target: SocketAddr,
    block_id: u64,
    frame: &CanonicalFrame,
    chunk: usize,
    delay: Duration,
    scratch: &mut Vec<u8>,
    packets: &mut Vec<(u32, Vec<u8>)>,
) {
    let leader = ImageLeader {
        field_id: 0,
        field_count: 0,
        payload_type: gentl_gvcp::gvsp::PAYLOAD_TYPE_IMAGE,
        timestamp: frame.timestamp,
        pixel_format: frame.pixel_format,
        size_x: frame.width,
        size_y: frame.height,
        offset_x: frame.offset_x,
        offset_y: frame.offset_y,
        padding_x: frame.padding_x,
        padding_y: frame.padding_y,
    };
    scratch.clear();
    push_header_legacy(scratch, PACKET_FORMAT_DATA_LEADER, block_id, 0);
    scratch.extend_from_slice(&encode_image_leader_body_legacy(&leader));
    packets.push((0, scratch.clone()));
    if socket.send_to(scratch, target).is_err() {
        return;
    }
    let packet_id = send_payloads(
        socket,
        target,
        block_id,
        &frame.payload,
        chunk,
        delay,
        true,
        scratch,
        packets,
    );
    scratch.clear();
    push_header_legacy(scratch, PACKET_FORMAT_DATA_TRAILER, block_id, packet_id);
    scratch.extend_from_slice(&encode_image_trailer_body(frame.height));
    packets.push((packet_id, scratch.clone()));
    let _ = socket.send_to(scratch, target);
}

/// Send the payload packets of one block, honoring the SCPD inter-packet
/// delay (§36.59: delay expressed in timestamp ticks, converted by
/// [`packet_delay`]). Returns the next packet id (the trailer's).
#[allow(clippy::too_many_arguments)]
fn send_payloads(
    socket: &UdpSocket,
    target: SocketAddr,
    block_id: u64,
    payload: &[u8],
    chunk: usize,
    delay: Duration,
    legacy: bool,
    scratch: &mut Vec<u8>,
    packets: &mut Vec<(u32, Vec<u8>)>,
) -> u32 {
    let mut packet_id = 1u32;
    let mut chunks = payload.chunks(chunk).peekable();
    while let Some(data) = chunks.next() {
        scratch.clear();
        if legacy {
            push_header_legacy(scratch, PACKET_FORMAT_DATA_PAYLOAD, block_id, packet_id);
        } else {
            push_header(scratch, PACKET_FORMAT_DATA_PAYLOAD, block_id, packet_id);
        }
        scratch.extend_from_slice(data);
        packets.push((packet_id, scratch.clone()));
        if socket.send_to(scratch, target).is_err() {
            return packet_id;
        }
        packet_id += 1;
        // §36.59: delay *between* packets, not after the last one.
        if chunks.peek().is_some() && !delay.is_zero() {
            std::thread::sleep(delay);
        }
    }
    packet_id
}

/// Append a 1.2 legacy GVSP header (8 bytes).
fn push_header_legacy(pkt: &mut Vec<u8>, packet_format: u8, block_id: u64, packet_id: u32) {
    let mut hdr = [0u8; GVSP_LEGACY_HEADER_LEN];
    GvspHeader {
        status: GEV_STATUS_SUCCESS,
        flag: 0,
        extended_id: false,
        packet_format,
        block_id,
        packet_id,
    }
    .encode_legacy(&mut hdr);
    pkt.extend_from_slice(&hdr);
}

/// Append a 3.0 extended GVSP header (§24.2).
fn push_header(pkt: &mut Vec<u8>, packet_format: u8, block_id: u64, packet_id: u32) {
    let mut hdr = [0u8; GVSP_HEADER_LEN];
    GvspHeader {
        status: GEV_STATUS_SUCCESS,
        flag: 0,
        extended_id: true,
        packet_format,
        block_id,
        packet_id,
    }
    .encode(&mut hdr);
    pkt.extend_from_slice(&hdr);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_packet_has_the_requested_total_ip_length() {
        let packet = build_test_packet(1500).expect("test packet");
        assert_eq!(packet.len() + 28, 1500);
        let header = GvspHeader::decode_legacy(&packet).expect("legacy header");
        assert_eq!(header.block_id, 0);
        assert_eq!(header.packet_id, 0);
    }

    #[test]
    fn too_small_test_packet_is_rejected() {
        assert!(build_test_packet(35).is_none());
    }
}
