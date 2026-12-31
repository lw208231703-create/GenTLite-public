//! GVCP client: control-channel transactions from the producer to a device.

use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gentl_core::{GentlError, GentlResult};

use crate::registers;
use crate::wire::*;

const DEFAULT_ACK_TIMEOUT: Duration = Duration::from_millis(500);
const DEFAULT_RETRIES: u32 = 2;
const MAX_TRANSACTION_TIMEOUT: Duration = Duration::from_secs(5);
/// Added to a PENDING_ACK `time_to_completion` before re-arming the socket
/// read timeout (§16.8.1: "plus some margin to allow for network latencies").
const PENDING_ACK_NETWORK_MARGIN: Duration = Duration::from_millis(250);

static DISCOVERY_REQ_ID: AtomicU16 = AtomicU16::new(0x8000);

fn alloc_req_id(counter: &AtomicU16) -> u16 {
    // req_id must never be 0 (spec §15.1); wrap skips 0.
    let id = counter.fetch_add(1, Ordering::Relaxed);
    if id == 0 {
        counter.store(2, Ordering::Relaxed);
        1
    } else {
        id
    }
}

/// Best-effort PACKETRESEND sender sharing a dedicated resend socket and the
/// req_id counter with its `GvcpClient`. Cheap to clone and callable from the
/// GVSP receive loop without taking the control-transaction lock.
#[derive(Clone)]
pub struct PacketResendSender {
    socket: Arc<UdpSocket>,
    device_addr: (Ipv4Addr, u16),
    next_req_id: Arc<AtomicU16>,
}

impl PacketResendSender {
    /// Fire-and-forget PACKETRESEND_CMD. `extended_ids` selects the EI 20-byte
    /// payload (`FLAG_EXTENDED_ID`); otherwise the legacy 12-byte payload
    /// (flag 0, block_id truncated to u16, packet ids to u24). `req_id` still
    /// advances and stays non-zero.
    pub fn send(
        &self,
        stream_channel: u16,
        block_id: u64,
        first: u32,
        last: u32,
        extended_ids: bool,
    ) {
        if extended_ids {
            let p = encode_packet_resend_payload(stream_channel, block_id, first, last);
            self.send_datagram(FLAG_EXTENDED_ID, &p);
        } else {
            let p = encode_packet_resend_payload_legacy(stream_channel, block_id as u16, first, last);
            self.send_datagram(0, &p);
        }
    }

    fn send_datagram(&self, flag: u8, payload: &[u8]) {
        let mut buf = Vec::with_capacity(HEADER_LEN + payload.len());
        let mut hdr = [0u8; HEADER_LEN];
        let mut cmd = CmdHeader::new(PACKETRESEND_CMD, payload.len() as u16, alloc_req_id(&self.next_req_id));
        cmd.flag = flag;
        cmd.encode(&mut hdr);
        buf.extend_from_slice(&hdr);
        buf.extend_from_slice(payload);
        // Best effort: a failed send surfaces as the block never
        // recovering, i.e. the frame-retention timeout (§16.7.3 QoI).
        let _ = self.socket.send_to(&buf, self.device_addr);
    }
}

/// Local IPv4 address a route to `device_ip` would use, probed by a UDP
/// connect (no packets are transmitted).
pub fn route_local_ip(device_ip: Ipv4Addr) -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((device_ip, GVCP_PORT)).ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(v4) => Some(v4),
        std::net::IpAddr::V6(_) => None,
    }
}

struct ReadTimeoutReset<'a>(&'a UdpSocket);

impl Drop for ReadTimeoutReset<'_> {
    fn drop(&mut self) {
        let _ = self.0.set_read_timeout(Some(DEFAULT_ACK_TIMEOUT));
    }
}

/// Transaction client bound to one local UDP socket for control transactions
/// plus a separate send-only resend socket. Not thread-bound: guard with a
/// Mutex at the call site if sharing (use `resend_sender()` for lock-free
/// PACKETRESEND from the GVSP receive loop).
pub struct GvcpClient {
    socket: UdpSocket,
    resend_socket: Arc<UdpSocket>,
    device_addr: (Ipv4Addr, u16),
    next_req_id: Arc<AtomicU16>,
    retries: u32,
    max_tx_timeout: Duration,
}

impl GvcpClient {
    /// Bind an ephemeral local port on the route's local IP and target
    /// `device_ip:device_port`.
    pub fn connect(device_ip: Ipv4Addr, device_port: u16) -> GentlResult<Self> {
        Self::connect_on(
            device_ip,
            device_port,
            route_local_ip(device_ip).unwrap_or(Ipv4Addr::UNSPECIFIED),
        )
    }

    /// Like `connect`, but binds both the control and resend sockets to
    /// `local_ip` (pass `0.0.0.0` for any local interface).
    pub fn connect_on(
        device_ip: Ipv4Addr,
        device_port: u16,
        local_ip: Ipv4Addr,
    ) -> GentlResult<Self> {
        let socket = UdpSocket::bind((local_ip, 0))
            .map_err(|e| GentlError::Io(format!("bind control: {e}")))?;
        socket
            .set_read_timeout(Some(DEFAULT_ACK_TIMEOUT))
            .map_err(GentlError::from)?;
        // Separate socket so asynchronous PACKETRESEND fire-and-forget sends
        // (CR-198ca / CR-201cd) never share the control socket's read state
        // or queue behind a pending control transaction's lock.
        let resend_socket = UdpSocket::bind((local_ip, 0))
            .map_err(|e| GentlError::Io(format!("bind resend: {e}")))?;
        Ok(Self {
            socket,
            resend_socket: Arc::new(resend_socket),
            device_addr: (device_ip, device_port),
            next_req_id: Arc::new(AtomicU16::new(1)),
            retries: DEFAULT_RETRIES,
            max_tx_timeout: MAX_TRANSACTION_TIMEOUT,
        })
    }

    /// Local address (IP and ephemeral port) of the control socket.
    pub fn local_socket_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    fn alloc_req_id(&self) -> u16 {
        alloc_req_id(&self.next_req_id)
    }

    /// Send one command, wait for its acknowledge, retry on timeout.
    /// Returns the full ack datagram (header + payload).
    ///
    /// R-047ca: a resent command MUST keep the same req_id — the device
    /// deduplicates retransmissions by it. The id is therefore allocated
    /// once, outside the retry loop.
    fn transaction(&self, command: u16, payload: &[u8]) -> GentlResult<Vec<u8>> {
        let req_id = self.alloc_req_id();
        let mut attempts = self.retries + 1;
        loop {
            let mut buf = Vec::with_capacity(HEADER_LEN + payload.len());
            let mut hdr = [0u8; HEADER_LEN];
            CmdHeader::new(command, payload.len() as u16, req_id).encode(&mut hdr);
            buf.extend_from_slice(&hdr);
            buf.extend_from_slice(payload);

            self.socket
                .send_to(&buf, self.device_addr)
                .map_err(|e| GentlError::Io(format!("send {command:#06X}: {e}")))?;

            match self.wait_ack(req_id, command)? {
                Ok(datagram) => return Ok(datagram),
                Err(RetryReason::Timeout) => {
                    attempts -= 1;
                    if attempts == 0 {
                        return Err(GentlError::Timeout);
                    }
                }
            }
        }
    }

    /// Receive datagrams from the device's IP until the matching ack
    /// (`ack_id == req_id` and `acknowledge == command + 1`) arrives.
    /// Stray datagrams are dropped without extending the current timeout.
    /// Before PENDING_ACK, a 500 ms read timeout yields `RetryReason::Timeout`
    /// so the caller's retry loop retransmits with the same req_id. After
    /// PENDING_ACK, the read timeout becomes `ttc + PENDING_ACK_NETWORK_MARGIN`
    /// (refreshed by later PENDING_ACKs), always capped by `max_tx_timeout`.
    /// Every exit restores the socket read timeout to `DEFAULT_ACK_TIMEOUT`.
    fn wait_ack(&self, req_id: u16, command: u16) -> GentlResult<Result<Vec<u8>, RetryReason>> {
        let _timeout_reset = ReadTimeoutReset(&self.socket);
        let expected_ack = command.wrapping_add(1);
        let total_deadline = Instant::now() + self.max_tx_timeout;
        let mut pending_deadline: Option<Instant> = None;
        let mut buf = [0u8; 65536];
        loop {
            let now = Instant::now();
            let limit = pending_deadline.map_or(total_deadline, |pd| pd.min(total_deadline));
            let remaining = limit.saturating_duration_since(now);
            if remaining.is_zero() {
                return Ok(Err(RetryReason::Timeout));
            }
            let wait = if pending_deadline.is_some() {
                remaining
            } else {
                DEFAULT_ACK_TIMEOUT.min(remaining)
            };
            self.socket
                .set_read_timeout(Some(wait))
                .map_err(GentlError::from)?;
            let (n, src) = match self.socket.recv_from(&mut buf) {
                Ok(v) => v,
                Err(e) if e.kind() == io::ErrorKind::TimedOut || e.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(Err(RetryReason::Timeout))
                }
                Err(e) => return Err(GentlError::Io(format!("recv: {e}"))),
            };
            if src.ip() != self.device_addr.0 {
                continue; // datagram from another host
            }
            let datagram = &buf[..n];
            let Some(hdr) = AckHeader::decode(datagram) else {
                continue; // truncated header
            };
            // byte0 == GVCP_KEY is a command, not an ack packet_type.
            if datagram[0] == GVCP_KEY || hdr.ack_id != req_id {
                continue; // command packet or stale ack from an earlier attempt
            }
            if n < HEADER_LEN + usize::from(hdr.length) {
                continue; // truncated payload
            }
            if hdr.acknowledge == PENDING_ACK {
                // §16.8.1: extend the ack timeout to time_to_completion plus
                // a network margin, bounded by the absolute transaction cap.
                if let Some(ms) = decode_pending_ack_timeout(&datagram[HEADER_LEN..]) {
                    let announced = Duration::from_millis(u64::from(ms))
                        .saturating_add(PENDING_ACK_NETWORK_MARGIN);
                    pending_deadline = Some((Instant::now() + announced).min(total_deadline));
                }
                continue;
            }
            if hdr.acknowledge != expected_ack {
                continue; // wrong ack command for this transaction
            }
            return Ok(Ok(datagram.to_vec()));
        }
    }

    fn ack_status(datagram: &[u8]) -> GentlResult<u16> {
        let hdr = AckHeader::decode(datagram)
            .ok_or_else(|| GentlError::Io("short ack".into()))?;
        Ok(hdr.status)
    }

    /// Broadcast DISCOVERY_CMD on `local` sockets is handled by
    /// [`discover`]; this is the unicast transaction path.

    /// READREG of one 32-bit register (spec §16.3).
    pub fn read_reg(&self, addr: u32) -> GentlResult<u32> {
        let datagram = self.transaction(READREG_CMD, &encode_readreg(&[addr]))?;
        let status = Self::ack_status(&datagram)?;
        if status != GEV_STATUS_SUCCESS {
            return Err(GentlError::GevStatus(status));
        }
        let values = decode_readreg_payload(&datagram[HEADER_LEN..])
            .ok_or_else(|| GentlError::Io("malformed READREG_ACK".into()))?;
        values
            .first()
            .copied()
            .ok_or_else(|| GentlError::Io("empty READREG_ACK".into()))
    }

    /// WRITEREG of one 32-bit register (spec §16.4).
    pub fn write_reg(&self, addr: u32, value: u32) -> GentlResult<()> {
        let datagram = self.transaction(WRITEREG_CMD, &encode_writereg(&[(addr, value)]))?;
        let status = Self::ack_status(&datagram)?;
        if status != GEV_STATUS_SUCCESS {
            return Err(GentlError::GevStatus(status));
        }
        Ok(())
    }

    /// READMEM: arbitrary aligned-length memory read (spec §16.5).
    /// `buf.len()` must be a multiple of 4; reads larger than 65535-8 bytes
    /// must be split by the caller.
    pub fn read_mem(&self, addr: u32, buf: &mut [u8]) -> GentlResult<()> {
        if buf.len() % 4 != 0 || buf.len() > u16::MAX as usize - 8 {
            return Err(GentlError::InvalidParameter("read_mem size"));
        }
        let payload = encode_readmem_cmd_payload(addr, buf.len() as u16);
        let datagram = self.transaction(READMEM_CMD, &payload)?;
        let status = Self::ack_status(&datagram)?;
        if status != GEV_STATUS_SUCCESS {
            return Err(GentlError::GevStatus(status));
        }
        let (ack_addr, data) = decode_readmem_payload(&datagram[HEADER_LEN..])
            .ok_or_else(|| GentlError::Io("malformed READMEM_ACK".into()))?;
        if ack_addr != addr || data.len() != buf.len() {
            return Err(GentlError::Io("READMEM_ACK mismatch".into()));
        }
        buf.copy_from_slice(data);
        Ok(())
    }

    /// WRITEMEM (spec §16.6): write `data` at `addr`. `data.len()` must be a
    /// multiple of 4 and `addr` 32-bit aligned (R-187c/R-189c); the ack SCD
    /// reports reserved + index, with index = bytes written on success and
    /// the failing byte offset on error (R-193c/R-194cd). Larger writes must
    /// be split by the caller to stay under the control-channel max packet.
    pub fn write_mem(&self, addr: u32, data: &[u8]) -> GentlResult<()> {
        if data.is_empty() || data.len() % 4 != 0 || addr % 4 != 0 {
            return Err(GentlError::InvalidParameter("write_mem alignment"));
        }
        if data.len() > u16::MAX as usize - 8 {
            return Err(GentlError::InvalidParameter("write_mem size"));
        }
        let payload = encode_writemem_cmd_payload(addr, data);
        let datagram = self.transaction(WRITEMEM_CMD, &payload)?;
        let status = Self::ack_status(&datagram)?;
        if status != GEV_STATUS_SUCCESS {
            return Err(GentlError::GevStatus(status));
        }
        let (_reserved, index) = decode_writemem_ack_payload(&datagram[HEADER_LEN..])
            .ok_or_else(|| GentlError::Io("malformed WRITEMEM_ACK".into()))?;
        if usize::from(index) != data.len() {
            return Err(GentlError::Io(format!(
                "WRITEMEM_ACK index {index} != written bytes {}",
                data.len()
            )));
        }
        Ok(())
    }

    /// Number of message channels the device provides (§36.22); 0 means the
    /// device has no message channel.
    pub fn num_message_channels(&self) -> GentlResult<u32> {
        self.read_reg(registers::NUM_MESSAGE_CHANNELS)
    }

    /// Open the message channel (§12.2): destination address first, then the
    /// host port in MCP as the last write. The transmission timeout is set to
    /// 0 so the device clears the ACKNOWLEDGE bit (CR-103cd) and no
    /// EVENT_ACK is required.
    pub fn open_message_channel(&self, host_ip: Ipv4Addr, host_port: u16) -> GentlResult<()> {
        self.write_reg(registers::MESSAGE_CHANNEL_DEST_ADDRESS, u32::from(host_ip))?;
        self.write_reg(registers::MESSAGE_CHANNEL_RETRY_COUNT, 0)?;
        self.write_reg(registers::MESSAGE_CHANNEL_TRANSMISSION_TIMEOUT, 0)?;
        self.write_reg(registers::MESSAGE_CHANNEL_PORT, registers::mcp_make(host_port))
    }

    /// Close the message channel: MCP must be the first register written
    /// (§12.4, CR-106ca).
    pub fn close_message_channel(&self) -> GentlResult<()> {
        self.write_reg(registers::MESSAGE_CHANNEL_PORT, 0)
    }

    /// Fetch the First URL bootstrap register content (512 bytes), trimmed
    /// at the first NUL.
    pub fn xml_url(&self) -> GentlResult<String> {
        let mut buf = [0u8; 512];
        self.read_mem(registers::FIRST_URL, &mut buf)?;
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8(buf[..end].to_vec())
            .map_err(|_| GentlError::Io("XML URL is not ASCII/UTF-8".into()))
    }

    /// PACKETRESEND_CMD (0x0040) with extended IDs for one packet-id range
    /// of a block. Equivalent to `packet_resend_with_ei(..., true)`.
    pub fn packet_resend(&self, stream_channel: u16, block_id: u64, first: u32, last: u32) {
        self.packet_resend_with_ei(stream_channel, block_id, first, last, true);
    }

    /// Fire-and-forget PACKETRESEND_CMD on the dedicated resend socket.
    ///
    /// By spec CR-198ca forbids the ACKNOWLEDGE flag and CR-201cd defines no
    /// PACKETRESEND_ACK — the command is sent without waiting for anything,
    /// and §16.7 explicitly allows it to go out asynchronously, even while
    /// another command's ack is pending. Using a separate socket avoids
    /// sharing the control socket's read queue; `req_id` still advances and
    /// stays non-zero. Retransmission of the REQUEST itself (on no response)
    /// is the receiver's job (§16.7.3). `extended_ids` selects the 20-byte
    /// EI form vs the 12-byte legacy form.
    pub fn packet_resend_with_ei(
        &self,
        stream_channel: u16,
        block_id: u64,
        first: u32,
        last: u32,
        extended_ids: bool,
    ) {
        self.resend_sender()
            .send(stream_channel, block_id, first, last, extended_ids);
    }

    /// A clonable handle to send PACKETRESEND from another thread (e.g. the
    /// GVSP receive loop) without locking the control client.
    pub fn resend_sender(&self) -> PacketResendSender {
        PacketResendSender {
            socket: Arc::clone(&self.resend_socket),
            device_addr: self.device_addr,
            next_req_id: Arc::clone(&self.next_req_id),
        }
    }

    /// Reset the device heartbeat timer by reading the CCP register
    /// (recommended method, spec §10.5). Errors are swallowed by design:
    /// heartbeat loss is surfaced as IO on the next real transaction.
    pub fn heartbeat(&self) {
        let _ = self.read_reg(registers::CCP);
    }
}

enum RetryReason {
    Timeout,
}

/// Broadcast DISCOVERY_CMD on the given subnet broadcast addresses and
/// collect DISCOVERY_ACKs until `timeout` elapses. Binds to `0.0.0.0`.
pub fn discover(
    broadcast_targets: &[(Ipv4Addr, u16)],
    timeout: Duration,
) -> GentlResult<Vec<DiscoveryInfo>> {
    discover_from(Ipv4Addr::UNSPECIFIED, broadcast_targets, timeout)
}

/// Like `discover`, but binds the discovery socket to `(local_ip, 0)` so
/// discovery goes out through a specific local interface. Only DISCOVERY_ACKs
/// echoing the request's non-zero `req_id` are accepted.
pub fn discover_from(
    local_ip: Ipv4Addr,
    targets: &[(Ipv4Addr, u16)],
    timeout: Duration,
) -> GentlResult<Vec<DiscoveryInfo>> {
    let socket = UdpSocket::bind((local_ip, 0))
        .map_err(|e| GentlError::Io(format!("bind: {e}")))?;
    socket
        .set_broadcast(true)
        .map_err(|e| GentlError::Io(format!("set_broadcast: {e}")))?;

    let req_id = alloc_req_id(&DISCOVERY_REQ_ID);
    let mut buf = [0u8; HEADER_LEN];
    CmdHeader::new(DISCOVERY_CMD, 0, req_id).encode(&mut buf);
    for target in targets {
        // Best effort: some subnets reject broadcast sends.
        let _ = socket.send_to(&buf, target);
    }

    let mut found = Vec::new();
    let deadline = Instant::now() + timeout;
    let mut inbuf = [0u8; 1024];
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        socket.set_read_timeout(Some(remaining)).map_err(GentlError::from)?;
        match socket.recv_from(&mut inbuf) {
            Ok((n, _)) => {
                let Some(hdr) = AckHeader::decode(&inbuf[..n]) else { continue };
                if hdr.acknowledge != DISCOVERY_ACK
                    || hdr.ack_id != req_id
                    || hdr.status != GEV_STATUS_SUCCESS
                    || n < HEADER_LEN + DISCOVERY_ACK_PAYLOAD_LEN
                {
                    continue;
                }
                if let Some(info) = DiscoveryInfo::decode_payload(&inbuf[HEADER_LEN..n]) {
                    found.push(info);
                }
            }
            Err(e)
                if e.kind() == io::ErrorKind::TimedOut
                    || e.kind() == io::ErrorKind::WouldBlock =>
            {
                if Instant::now() < deadline {
                    continue;
                }
                break
            }
            Err(e) => return Err(GentlError::Io(format!("recv: {e}"))),
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, UdpSocket};
    use std::time::Instant;

    /// A PENDING_ACK must re-arm the wait instead of being silently skipped:
    /// the command is not retransmitted while the announced completion time
    /// (plus margin) is still running.
    #[test]
    fn pending_ack_extends_the_ack_timeout() {
        let device = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("device socket");
        let device_addr = device.local_addr().expect("device addr");
        let listener = device.try_clone().expect("clone");
        let fake = std::thread::spawn(move || {
            listener
                .set_read_timeout(Some(Duration::from_millis(50)))
                .expect("timeout");
            let mut buf = [0u8; 512];
            let mut commands = 0u32;
            let mut peer = None;
            let mut req_id = 0u16;
            let deadline = Instant::now() + Duration::from_millis(750);
            while Instant::now() < deadline {
                if let Ok((n, from)) = listener.recv_from(&mut buf) {
                    let Some(cmd) = CmdHeader::decode(&buf[..n]) else {
                        continue;
                    };
                    commands += 1;
                    peer = Some(from);
                    req_id = cmd.req_id;
                    let mut out = [0u8; HEADER_LEN + 4];
                    let mut hdr = [0u8; HEADER_LEN];
                    AckHeader::new(GEV_STATUS_SUCCESS, PENDING_ACK, 4, cmd.req_id)
                        .encode(&mut hdr);
                    out[..HEADER_LEN].copy_from_slice(&hdr);
                    out[HEADER_LEN + 2..].copy_from_slice(&900u16.to_be_bytes());
                    let _ = listener.send_to(&out, from);
                }
            }
            let mut ack = [0u8; HEADER_LEN + 4];
            let mut hdr = [0u8; HEADER_LEN];
            AckHeader::new(GEV_STATUS_SUCCESS, READREG_ACK, 4, req_id).encode(&mut hdr);
            ack[..HEADER_LEN].copy_from_slice(&hdr);
            ack[HEADER_LEN..].copy_from_slice(&0x1234_5678u32.to_be_bytes());
            let _ = listener.send_to(&ack, peer.expect("a command arrived"));
            commands
        });

        let client = GvcpClient::connect(Ipv4Addr::LOCALHOST, device_addr.port())
            .expect("client");
        let value = client.read_reg(0xDEAD_BEEF).expect("read after PENDING_ACK");
        assert_eq!(value, 0x1234_5678);
        let commands = fake.join().expect("fake device thread");
        assert_eq!(
            commands, 1,
            "PENDING_ACK must prevent a retransmission inside the announced window"
        );
    }

    fn readreg_ack_bytes(req_id: u16, value: u32) -> Vec<u8> {
        let mut out = vec![0u8; HEADER_LEN + 4];
        AckHeader::new(GEV_STATUS_SUCCESS, READREG_ACK, 4, req_id).encode((&mut out[..HEADER_LEN]).try_into().unwrap());
        out[HEADER_LEN..].copy_from_slice(&value.to_be_bytes());
        out
    }

    #[test]
    fn mismatched_ack_command_or_type_is_ignored_without_retransmit() {
        let device = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let device_addr = device.local_addr().unwrap();
        let fake = std::thread::spawn(move || {
            device.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
            let mut buf = [0u8; 512];
            let (n, peer) = device.recv_from(&mut buf).unwrap();
            let cmd = CmdHeader::decode(&buf[..n]).unwrap();

            // 1. Same req_id, wrong ack command.
            let mut wrong_cmd = [0u8; HEADER_LEN + 4];
            AckHeader::new(GEV_STATUS_SUCCESS, WRITEREG_ACK, 4, cmd.req_id)
                .encode((&mut wrong_cmd[..HEADER_LEN]).try_into().unwrap());
            device.send_to(&wrong_cmd, peer).unwrap();

            // 2. Matching ack command, wrong req_id.
            device
                .send_to(&readreg_ack_bytes(cmd.req_id.wrapping_add(1), 1), peer)
                .unwrap();

            // 3. Command datagram (GVCP_KEY first byte), not an ack packet.
            let mut fake_cmd = [0u8; HEADER_LEN + 4];
            CmdHeader::new(READREG_ACK, 4, cmd.req_id).encode((&mut fake_cmd[..HEADER_LEN]).try_into().unwrap());
            device.send_to(&fake_cmd, peer).unwrap();

            std::thread::sleep(Duration::from_millis(20));
            device
                .send_to(&readreg_ack_bytes(cmd.req_id, 0xCAFE_BABE), peer)
                .unwrap();

            let mut commands = 1;
            while device.recv_from(&mut buf).is_ok() {
                commands += 1;
            }
            commands
        });

        let client = GvcpClient::connect_on(Ipv4Addr::LOCALHOST, device_addr.port(), Ipv4Addr::LOCALHOST).unwrap();
        assert_eq!(client.local_socket_addr().unwrap().ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        let value = client.read_reg(0x100).unwrap();
        assert_eq!(value, 0xCAFE_BABE);
        assert_eq!(fake.join().unwrap(), 1, "no retransmission expected");
    }

    #[test]
    fn retransmit_keeps_same_req_id() {
        let device = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let device_addr = device.local_addr().unwrap();
        let fake = std::thread::spawn(move || {
            device.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut buf = [0u8; 512];
            let (n1, peer) = device.recv_from(&mut buf).unwrap();
            let c1 = CmdHeader::decode(&buf[..n1]).unwrap();
            let (n2, _) = device.recv_from(&mut buf).unwrap();
            let c2 = CmdHeader::decode(&buf[..n2]).unwrap();
            device
                .send_to(&readreg_ack_bytes(c2.req_id, 0x42), peer)
                .unwrap();
            (c1.req_id, c2.req_id)
        });

        let client = GvcpClient::connect(Ipv4Addr::LOCALHOST, device_addr.port()).unwrap();
        assert_eq!(client.read_reg(0x200).unwrap(), 0x42);
        let (r1, r2) = fake.join().unwrap();
        assert_eq!(r1, r2);
        assert_ne!(r1, 0);
    }

    #[test]
    fn pending_ack_flood_bounded_by_max_tx_timeout_and_restores_socket_timeout() {
        let device = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let device_addr = device.local_addr().unwrap();
        let fake = std::thread::spawn(move || {
            device.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
            let mut buf = [0u8; 512];
            let start = Instant::now();
            let mut peer = None;
            while start.elapsed() < Duration::from_millis(800) {
                if let Ok((n, from)) = device.recv_from(&mut buf) {
                    let cmd = CmdHeader::decode(&buf[..n]).unwrap();
                    peer = Some(from);
                    let mut out = [0u8; HEADER_LEN + 4];
                    AckHeader::new(GEV_STATUS_SUCCESS, PENDING_ACK, 4, cmd.req_id)
                        .encode((&mut out[..HEADER_LEN]).try_into().unwrap());
                    out[HEADER_LEN + 2..].copy_from_slice(&5000u16.to_be_bytes());
                    device.send_to(&out, from).unwrap();
                }
            }
            // Answer a later normal transaction so the test can verify the
            // client's socket read timeout was restored to 500 ms.
            device.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            if let Ok((n, from)) = device.recv_from(&mut buf) {
                let cmd = CmdHeader::decode(&buf[..n]).unwrap();
                device.send_to(&readreg_ack_bytes(cmd.req_id, 7), from).unwrap();
            }
            peer
        });

        let mut client = GvcpClient::connect_on(Ipv4Addr::LOCALHOST, device_addr.port(), Ipv4Addr::LOCALHOST).unwrap();
        client.max_tx_timeout = Duration::from_millis(600);
        client.retries = 0;
        let start = Instant::now();
        let err = client.read_reg(0x300).unwrap_err();
        let elapsed = start.elapsed();
        assert_eq!(err, GentlError::Timeout);
        assert!(elapsed >= Duration::from_millis(550), "elapsed {elapsed:?}");
        assert!(elapsed < Duration::from_millis(1200), "elapsed {elapsed:?}");

        // Socket timeout restored: normal ack succeeds; timeout must not
        // still be stuck on a tiny leftover or the expired PENDING window.
        client.retries = DEFAULT_RETRIES;
        assert_eq!(client.read_reg(0x300).unwrap(), 7);
        assert!(fake.join().unwrap().is_some());
    }

    #[test]
    fn packet_resend_uses_resend_socket_and_supports_legacy_and_ei() {
        let device = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let device_addr = device.local_addr().unwrap();
        device.set_read_timeout(Some(Duration::from_secs(2))).unwrap();

        let client = GvcpClient::connect_on(Ipv4Addr::LOCALHOST, device_addr.port(), Ipv4Addr::LOCALHOST).unwrap();
        let ctrl_port = client.local_socket_addr().unwrap().port();

        client.packet_resend(2, 0x1122, 100, 105);
        let mut buf = [0u8; 128];
        let (n, from) = device.recv_from(&mut buf).unwrap();
        assert_ne!(from.port(), ctrl_port, "resend must not use the control socket");
        let cmd = CmdHeader::decode(&buf[..n]).unwrap();
        assert_eq!(cmd.flag, FLAG_EXTENDED_ID);
        assert_eq!(cmd.command, PACKETRESEND_CMD);
        assert_ne!(cmd.req_id, 0);
        assert_eq!(
            decode_packet_resend_payload(cmd.flag, &buf[HEADER_LEN..n]),
            Some((2, 0x1122, 100, 105))
        );

        client.packet_resend_with_ei(3, 0x1234_5678_9ABC, 0x1_000001, 0x2_000002, false);
        let (n, from) = device.recv_from(&mut buf).unwrap();
        assert_ne!(from.port(), ctrl_port);
        let cmd = CmdHeader::decode(&buf[..n]).unwrap();
        assert_eq!(cmd.flag, 0);
        assert_eq!(n - HEADER_LEN, 12);
        assert_eq!(
            decode_packet_resend_payload(cmd.flag, &buf[HEADER_LEN..n]),
            Some((3, 0x9ABC, 1, 2))
        );

        let sender = client.resend_sender().clone();
        let handle = std::thread::spawn(move || sender.send(1, 7, 10, 20, false));
        handle.join().unwrap();
        let (n, _) = device.recv_from(&mut buf).unwrap();
        let cmd = CmdHeader::decode(&buf[..n]).unwrap();
        assert_ne!(cmd.req_id, 0);
        assert_eq!(
            decode_packet_resend_payload(cmd.flag, &buf[HEADER_LEN..n]),
            Some((1, 7, 10, 20))
        );
    }

    #[test]
    fn route_local_ip_and_discover_from_loopback() {
        assert_eq!(route_local_ip(Ipv4Addr::LOCALHOST), Some(Ipv4Addr::LOCALHOST));

        let device = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let device_addr = device.local_addr().unwrap();
        let fake = std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            let (n, peer) = device.recv_from(&mut buf).unwrap();
            let cmd = CmdHeader::decode(&buf[..n]).unwrap();
            assert_ne!(cmd.req_id, 0);
            assert_eq!(cmd.command, DISCOVERY_CMD);

            let info = DiscoveryInfo {
                spec_version_major: 3,
                spec_version_minor: 0,
                device_mode: 0,
                mac: [2, 0, 0, 0, 0, 1],
                ip_config_options: 0,
                ip_config_current: 0,
                current_ip: u32::from(Ipv4Addr::LOCALHOST),
                current_subnet_mask: 0,
                default_gateway: 0,
                manufacturer_name: "m".into(),
                model_name: "discover_from-test".into(),
                device_version: "1".into(),
                manufacturer_info: String::new(),
                serial_number: "s".into(),
                user_defined_name: String::new(),
            };
            let payload = info.encode_payload();
            let mut out = vec![0u8; HEADER_LEN + payload.len()];
            AckHeader::new(GEV_STATUS_SUCCESS, DISCOVERY_ACK, payload.len() as u16, cmd.req_id)
                .encode((&mut out[..HEADER_LEN]).try_into().unwrap());
            out[HEADER_LEN..].copy_from_slice(&payload);

            // Wrong req_id first: must be filtered out.
            let mut wrong = out.clone();
            AckHeader::new(GEV_STATUS_SUCCESS, DISCOVERY_ACK, payload.len() as u16, cmd.req_id ^ 0x5555)
                .encode((&mut wrong[..HEADER_LEN]).try_into().unwrap());
            device.send_to(&wrong, peer).unwrap();
            device.send_to(&out, peer).unwrap();
        });

        let found = discover_from(
            Ipv4Addr::LOCALHOST,
            &[(Ipv4Addr::LOCALHOST, device_addr.port())],
            Duration::from_millis(400),
        )
        .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].model_name, "discover_from-test");
        fake.join().unwrap();
    }
}
