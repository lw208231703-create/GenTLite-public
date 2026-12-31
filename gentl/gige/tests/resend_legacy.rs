//! 1.2 legacy (8-byte GVSP header) PACKETRESEND end-to-end test in its own
//! binary so process-global discovery/port env vars stay isolated.

#![allow(non_snake_case)]

use std::collections::HashMap;
use std::ffi::c_char;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use gentl_core::types::*;
use gentl_gige::*;
use gentl_gvcp::wire::{
    decode_packet_resend_payload, FLAG_EXTENDED_ID, PACKETRESEND_CMD,
};

const FRAMES_TO_CHECK: usize = 10;
const NUM_BUFFERS: usize = 4;
const W: u32 = 800;
const H: u32 = 600;
const PF: u32 = 0x0108_0001; // PFNC_Mono8

fn get_string(mut f: impl FnMut(*mut c_char, *mut usize) -> GCError) -> (GCError, String) {
    let mut buf = [0u8; 1024];
    let mut size = buf.len();
    let r = f(buf.as_mut_ptr() as *mut c_char, &mut size);
    let s = if r == GC_ERR_SUCCESS {
        String::from_utf8_lossy(&buf[..size.saturating_sub(1)]).into_owned()
    } else {
        String::new()
    };
    (r, s)
}

/// The sim's deterministic Mono8 pattern: pixel `p` of block `b` holds
/// `(p + b) mod 256`. Byte-exact across the dropped/recovered packets.
fn check_payload(buf: &[u8], block_id: u64) {
    let n_pixels = (W * H) as usize;
    assert_eq!(buf.len(), n_pixels);
    for (p, &b) in buf.iter().enumerate() {
        assert_eq!(
            b,
            (p + block_id as usize) as u8,
            "pixel {p} of block {block_id}"
        );
    }
}

/// Fire-and-forget UDP GVCP relay: forwards producer GVCP to the backend
/// server and relays ACKs back to the originating socket (req_id -> peer).
/// PACKETRESEND_CMD packets (flag byte + 12B/20B payload) are recorded on
/// the way through so the test can verify the wire header form.
type ResendRecord = (u8, usize, Option<(u16, u64, u32, u32)>);
type LegacyBlockCache = std::collections::VecDeque<(u64, Vec<(u32, Vec<u8>)>)>;

struct GvcpTap {
    port: u16,
    resends: Arc<Mutex<Vec<ResendRecord>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl GvcpTap {
    fn start(sim_port: u16) -> Self {
        let front = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = front.local_addr().unwrap().port();
        front.set_nonblocking(true).unwrap();
        let back = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        back.set_nonblocking(true).unwrap();
        let sim_addr: SocketAddr = (Ipv4Addr::LOCALHOST, sim_port).into();
        let resends = Arc::new(Mutex::new(Vec::new()));
        let thread_resends = resends.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut peers = HashMap::<u16, SocketAddr>::new();
            let mut buf = [0u8; 4096];
            while !thread_stop.load(Ordering::Relaxed) {
                while let Ok((n, peer)) = front.recv_from(&mut buf) {
                    if n < 8 {
                        continue;
                    }
                    let cmd = u16::from_be_bytes([buf[2], buf[3]]);
                    if cmd == PACKETRESEND_CMD {
                        thread_resends.lock().unwrap().push((
                            buf[1],
                            n - 8,
                            decode_packet_resend_payload(buf[1], &buf[8..n]),
                        ));
                    } else {
                        peers.insert(u16::from_be_bytes([buf[6], buf[7]]), peer);
                    }
                    let _ = back.send_to(&buf[..n], sim_addr);
                }
                while let Ok((n, _)) = back.recv_from(&mut buf) {
                    if n < 8 {
                        continue;
                    }
                    let req_id = u16::from_be_bytes([buf[6], buf[7]]);
                    if let Some(peer) = peers.get(&req_id) {
                        let _ = front.send_to(&buf[..n], peer);
                    }
                }
                std::thread::sleep(Duration::from_micros(200));
            }
        });
        Self {
            port,
            resends,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for GvcpTap {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Minimal 1.2 legacy GVSP device on GvcpServer with a controllable block
/// cadence (25 ms between blocks) and a multi-block resend cache, so packet
/// loss recovery is tested deterministically (SimCamera's auto-stream uses
/// a fixed 1 ms inter-block gap and a single-block cache, faster than a
/// 1 ms initial resend plus proxy round-trip).
struct LegacyDevice {
    stop: Arc<AtomicBool>,
    target: Arc<Mutex<Option<SocketAddr>>>,
    thread: Option<JoinHandle<()>>,
}

impl LegacyDevice {
    const STRIDE: usize = 59964; // SCPS 60000 - legacy overhead 36

    fn start(mac: [u8; 6]) -> (Self, gentl_gvcp::GvcpServer) {
        use gentl_gvcp::gvsp::{
            encode_image_leader_body_legacy, encode_image_trailer_body, GvspHeader,
            ImageLeader, GVSP_LEGACY_HEADER_LEN, PACKET_FORMAT_DATA_LEADER,
            PACKET_FORMAT_DATA_PAYLOAD, PACKET_FORMAT_DATA_TRAILER, PAYLOAD_TYPE_IMAGE,
        };
        use gentl_gvcp::{DeviceHandler, DiscoveryInfo, GvcpServer};

        let mut init = HashMap::new();
        init.insert(gentl_gvcp::registers::NUM_STREAM_CHANNELS, 1u32);
        init.insert(
            gentl_gvcp::registers::GVCP_CAPABILITY,
            gentl_gvcp::registers::GVCP_CAPABILITY_PACKET_RESEND,
        );
        init.insert(gentl_gvcp::registers::STREAMING_CAPABILITY, 0u32);
        init.insert(gentl_gvcp::registers::HEARTBEAT_TIMEOUT, 3000u32);
        let regs = Arc::new(Mutex::new(init));
        let target: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
        let cache: Arc<Mutex<LegacyBlockCache>> = Arc::new(Mutex::new(LegacyBlockCache::new()));
        let socket = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap());
        let stop = Arc::new(AtomicBool::new(false));

        let thread_target = target.clone();
        let thread_cache = cache.clone();
        let thread_socket = socket.clone();
        let thread_stop = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut next_block = 0u64;
            while !thread_stop.load(Ordering::Relaxed) {
                let dest = *thread_target.lock().unwrap();
                let Some(dest) = dest else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                next_block += 1;
                let block_id = next_block;
                let send_hdr = |fmt: u8, pid: u32| {
                    let mut h = [0u8; GVSP_LEGACY_HEADER_LEN];
                    GvspHeader {
                        status: 0,
                        flag: 0,
                        extended_id: false,
                        packet_format: fmt,
                        block_id,
                        packet_id: pid,
                    }
                    .encode_legacy(&mut h);
                    h
                };
                let mut packets: Vec<(u32, Vec<u8>)> = Vec::new();
                let leader_body = encode_image_leader_body_legacy(&ImageLeader {
                    field_id: 0,
                    field_count: 0,
                    payload_type: PAYLOAD_TYPE_IMAGE,
                    timestamp: block_id * 1_000_000,
                    pixel_format: PF,
                    size_x: W,
                    size_y: H,
                    offset_x: 0,
                    offset_y: 0,
                    padding_x: 0,
                    padding_y: 0,
                });
                let mut leader = send_hdr(PACKET_FORMAT_DATA_LEADER, 0).to_vec();
                leader.extend_from_slice(&leader_body);
                packets.push((0, leader.clone()));
                let _ = thread_socket.send_to(&leader, dest);

                let mut payload = vec![0u8; (W * H) as usize];
                for (i, b) in payload.iter_mut().enumerate() {
                    *b = (i + block_id as usize) as u8;
                }
                for (i, chunk) in payload.chunks(Self::STRIDE).enumerate() {
                    let pid = (i + 1) as u32;
                    let mut d = send_hdr(PACKET_FORMAT_DATA_PAYLOAD, pid).to_vec();
                    d.extend_from_slice(chunk);
                    packets.push((pid, d.clone()));
                    // Payload packets 3 and 7 are lost on the wire for every block.
                    if pid != 3 && pid != 7 {
                        let _ = thread_socket.send_to(&d, dest);
                    }
                }
                let n_payload = payload.len().div_ceil(Self::STRIDE) as u32;
                let trailer_pid = n_payload + 1;
                let mut trailer = send_hdr(PACKET_FORMAT_DATA_TRAILER, trailer_pid).to_vec();
                trailer.extend_from_slice(&encode_image_trailer_body(H));
                packets.push((trailer_pid, trailer.clone()));
                let _ = thread_socket.send_to(&trailer, dest);

                {
                    let mut c = thread_cache.lock().unwrap();
                    c.push_back((block_id, packets));
                    while c.len() > 64 {
                        c.pop_front();
                    }
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        });

        struct Handler {
            regs: Arc<Mutex<HashMap<u32, u32>>>,
            target: Arc<Mutex<Option<SocketAddr>>>,
            cache: Arc<Mutex<LegacyBlockCache>>,
            socket: Arc<UdpSocket>,
            mac: [u8; 6],
        }

        impl DeviceHandler for Handler {
            fn discovery_info(&self) -> DiscoveryInfo {
                DiscoveryInfo {
                    spec_version_major: 1,
                    spec_version_minor: 2,
                    device_mode: 0,
                    mac: self.mac,
                    ip_config_options: 0,
                    ip_config_current: 1,
                    current_ip: u32::from(Ipv4Addr::LOCALHOST),
                    current_subnet_mask: u32::from(Ipv4Addr::new(255, 0, 0, 0)),
                    default_gateway: 0,
                    manufacturer_name: "GenTLite".into(),
                    model_name: "LegacyResendCam".into(),
                    device_version: "1.0.0".into(),
                    manufacturer_info: String::new(),
                    serial_number: "LEG-12-RESEND".into(),
                    user_defined_name: String::new(),
                }
            }
            fn read_reg(&self, addr: u32) -> Result<u32, u16> {
                Ok(self.regs.lock().unwrap().get(&addr).copied().unwrap_or(0))
            }
            fn write_reg(&self, addr: u32, value: u32) -> Result<(), u16> {
                self.regs.lock().unwrap().insert(addr, value);
                if addr == gentl_gvcp::registers::SCP0 {
                    let port = gentl_gvcp::registers::scp_host_port(value);
                    let scda = self
                        .regs
                        .lock()
                        .unwrap()
                        .get(&gentl_gvcp::registers::SCDA0)
                        .copied()
                        .unwrap_or(u32::from(Ipv4Addr::LOCALHOST));
                    *self.target.lock().unwrap() = if port != 0 {
                        Some(SocketAddr::from((Ipv4Addr::from(scda), port)))
                    } else {
                        None
                    };
                }
                Ok(())
            }
            fn read_mem(&self, addr: u32, count: u16) -> Result<Vec<u8>, u16> {
                let mut out = Vec::with_capacity(count as usize);
                for off in (0..count as usize).step_by(4) {
                    let word = self.read_reg(addr + off as u32)?.to_be_bytes();
                    let end = (count as usize - off).min(4);
                    out.extend_from_slice(&word[..end]);
                }
                Ok(out)
            }
            fn write_mem(&self, addr: u32, data: &[u8]) -> Result<(), u16> {
                for (i, w) in data.chunks_exact(4).enumerate() {
                    self.write_reg(addr + (i as u32) * 4, u32::from_be_bytes(w.try_into().unwrap()))?;
                }
                Ok(())
            }
            fn packet_resend(&self, _channel: u16, block_id: u64, first: u32, last: u32) {
                let dest = *self.target.lock().unwrap();
                let Some(dest) = dest else { return };
                let c = self.cache.lock().unwrap();
                let Some((_, packets)) = c.iter().find(|(id, _)| *id == block_id) else { return };
                for (pid, d) in packets.iter() {
                    if *pid >= first && (last == u32::MAX || *pid <= last) {
                        let mut marked = d.clone();
                        marked[0..2]
                            .copy_from_slice(&gentl_gvcp::wire::GEV_STATUS_PACKET_RESEND.to_be_bytes());
                        let _ = self.socket.send_to(&marked, dest);
                    }
                }
            }
        }

        let handler = Handler {
            regs,
            target: target.clone(),
            cache,
            socket,
            mac,
        };
        let server = GvcpServer::start(0, handler).expect("start legacy gvcp server");
        (
            Self {
                stop,
                target,
                thread: Some(thread),
            },
            server,
        )
    }
}

impl Drop for LegacyDevice {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        *self.target.lock().unwrap() = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// 1.2 legacy GVSP stream (8-byte GVSP headers, EI=0) with dropped payload
/// packets must recover via PACKETRESEND, and PACKETRESEND_CMD on the wire
/// must use legacy flag=0 and the 12-byte payload (1.2 §14.7.1).
#[test]
fn legacy_12_packet_resend_recovers_and_uses_legacy_wire_form() {
    const LEGACY_MAC: [u8; 6] = [0x02, 0x11, 0x22, 0x33, 0x44, 0x89];
    const LEGACY_DEV_ID: &str = "02:11:22:33:44:89";
    let (_cam, server) = LegacyDevice::start(LEGACY_MAC);
    let tap = GvcpTap::start(server.local_port().unwrap());
    let saved_fixed = std::env::var("GENTLITE_GEV_PACKET_SIZE").ok();
    std::env::set_var("GENTLITE_GEV_PACKET_SIZE", "60000");
    std::env::set_var("GENTLITE_GVCP_PORT", tap.port.to_string());
    std::env::set_var("GENTLITE_DISCOVERY_TARGETS", format!("127.0.0.1:{}", tap.port));

    assert_eq!(GCInitLib(), GC_ERR_SUCCESS);
    let mut tl: TLHandle = ptr::null_mut();
    assert_eq!(TLOpen(&mut tl), GC_ERR_SUCCESS);
    let mut num_ifaces = 0u32;
    assert_eq!(TLGetNumInterfaces(tl, &mut num_ifaces), GC_ERR_SUCCESS);
    assert!(num_ifaces >= 1, "test needs at least one network adapter");
    let (r, iface_id) = get_string(|s, n| TLGetInterfaceID(tl, 0, s, n));
    assert_eq!(r, GC_ERR_SUCCESS);
    let c_iface = std::ffi::CString::new(iface_id).unwrap();
    let mut iface: IFHandle = ptr::null_mut();
    assert_eq!(TLOpenInterface(tl, c_iface.as_ptr(), &mut iface), GC_ERR_SUCCESS);
    let mut changed = 0u8;
    assert_eq!(IFUpdateDeviceList(iface, &mut changed, 200), GC_ERR_SUCCESS);
    let mut dev: DevHandle = ptr::null_mut();
    let c_dev = std::ffi::CString::new(LEGACY_DEV_ID).unwrap();
    assert_eq!(IFOpenDevice(iface, c_dev.as_ptr(), 4, &mut dev), GC_ERR_SUCCESS);
    let mut ds: DSHandle = ptr::null_mut();
    let c_sid = std::ffi::CString::new("Stream0").unwrap();
    assert_eq!(DevOpenDataStream(dev, c_sid.as_ptr(), &mut ds), GC_ERR_SUCCESS);

    let payload_size = (W * H) as usize;
    let mut buffers: Vec<Vec<u8>> = (0..NUM_BUFFERS).map(|_| vec![0u8; payload_size]).collect();
    let mut handles = Vec::new();
    for buf in buffers.iter_mut() {
        let mut bh: BufferHandle = ptr::null_mut();
        assert_eq!(
            DSAnnounceBuffer(ds, buf.as_mut_ptr().cast(), buf.len(), ptr::null_mut(), &mut bh),
            GC_ERR_SUCCESS
        );
        handles.push(bh);
    }
    for bh in &handles {
        assert_eq!(DSQueueBuffer(ds, *bh), GC_ERR_SUCCESS);
    }
    let mut ev: EventHandle = ptr::null_mut();
    assert_eq!(GCRegisterEvent(ds, 1, &mut ev), GC_ERR_SUCCESS);
    assert_eq!(DSStartAcquisition(ds, 0, u64::MAX), GC_ERR_SUCCESS);

    for checked in 0..FRAMES_TO_CHECK {
        let mut raw = [0u8; 16];
        let mut n = raw.len();
        assert_eq!(
            EventGetData(ev, raw.as_mut_ptr().cast(), &mut n, 20_000),
            GC_ERR_SUCCESS,
            "legacy frame {checked} event"
        );
        let nd = unsafe { (raw.as_ptr() as *const EventNewBufferData).read_unaligned() };
        let pos = handles.iter().position(|h| *h == nd.buffer_handle).unwrap();
        let mut dtype: InfoDataType = 0;
        let mut size = std::mem::size_of::<u64>();
        let mut block_id = 0u64;
        assert_eq!(
            DSGetBufferInfo(ds, nd.buffer_handle, 16, &mut dtype, (&mut block_id as *mut u64).cast(), &mut size),
            GC_ERR_SUCCESS
        );
        let mut incomplete = 1u8;
        size = 1;
        assert_eq!(
            DSGetBufferInfo(ds, nd.buffer_handle, 7, &mut dtype, (&mut incomplete as *mut u8).cast(), &mut size),
            GC_ERR_SUCCESS
        );
        assert_eq!(incomplete, 0, "recovered legacy frame must be complete");
        let mut filled = 0usize;
        size = std::mem::size_of::<usize>();
        assert_eq!(
            DSGetBufferInfo(ds, nd.buffer_handle, 9, &mut dtype, (&mut filled as *mut usize).cast(), &mut size),
            GC_ERR_SUCCESS
        );
        assert_eq!(filled, payload_size);
        check_payload(&buffers[pos], block_id);
        assert_eq!(DSQueueBuffer(ds, nd.buffer_handle), GC_ERR_SUCCESS);
    }

    assert_eq!(DSStopAcquisition(ds, 0), GC_ERR_SUCCESS);
    {
        let records = tap.resends.lock().unwrap();
        assert!(!records.is_empty(), "dropped packets must trigger PACKETRESEND requests");
        for (flag, payload_len, decoded) in records.iter() {
            assert_eq!(
                flag & FLAG_EXTENDED_ID,
                0,
                "legacy stream must request legacy PACKETRESEND (flag EI clear), got flag={flag:#x}"
            );
            assert_eq!(*payload_len, 12, "1.2 PACKETRESEND payload is 12 bytes");
            assert!(decoded.is_some(), "12-byte payload decodes as legacy");
        }
    }

    assert_eq!(EventKill(ev), GC_ERR_SUCCESS);
    assert_eq!(GCUnregisterEvent(ds, 1), GC_ERR_SUCCESS);
    assert_eq!(DSFlushQueue(ds, 4), GC_ERR_SUCCESS);
    for bh in &handles {
        assert_eq!(DSRevokeBuffer(ds, *bh, ptr::null_mut(), ptr::null_mut()), GC_ERR_SUCCESS);
    }
    assert_eq!(DSClose(ds), GC_ERR_SUCCESS);
    assert_eq!(DevClose(dev), GC_ERR_SUCCESS);
    assert_eq!(IFClose(iface), GC_ERR_SUCCESS);
    assert_eq!(TLClose(tl), GC_ERR_SUCCESS);
    assert_eq!(GCCloseLib(), GC_ERR_SUCCESS);
    match saved_fixed {
        Some(v) => std::env::set_var("GENTLITE_GEV_PACKET_SIZE", v),
        None => std::env::remove_var("GENTLITE_GEV_PACKET_SIZE"),
    }
    drop(tap);
    server.stop();
}
