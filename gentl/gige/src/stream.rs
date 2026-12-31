//! Data stream module object: GVSP stream channel setup/teardown over the
//! GVCP control channel (SCDAx/SCPx), one local receiver thread per
//! channel, and the registered-event bookkeeping behind EVENT_HANDLE.
//!
//! Channel rules (docs/10-protocol/gvcp-wirefacts.md, spec §11.5/§36.57): the primary
//! application opens a channel by writing SCDAx (destination IP) and then
//! SCPx with host_port in the low 16 bits (spec §36.57, MSB-first print
//! numbering — identical in GigE 1.2 §27.45; Q31). host_port != 0 activates,
//! 0 closes, and SCPx must be the last stream channel register written when
//! opening. Pure spec-only behavior: a device that ignores the spec encoding
//! fails the readback check with a clear error (docs/00-governance/OPEN-QUESTIONS.md Q31).
//!
//! M3-4a multi-stream fan-out: the single GenTL DataStream ("Stream0",
//! GenTL surface unchanged) drives K GVSP channels, each with its own UDP
//! socket, receiver thread, and reassembler, all feeding the same DsCore.
//! K = min(device channels, `GENTLITE_GEV_STREAM_CHANNELS`), defaulting to
//! the bootstrap `COUNT_STREAM_CHANNELS` (0x0904, at least 1) — see
//! [`crate::discovery::desired_stream_channels`]. Channels 1..511 are
//! optional (spec §36.57): the count is probed by reading SCPx
//! sequentially until the device answers GEV_STATUS_INVALID_ADDRESS. A
//! secondary channel that fails to open degrades the stream to the
//! channels already opened; only total failure (channel 0) fails
//! DSStartAcquisition, matching the historical single-channel behavior.
//! Multi-channel aggregation: the engine admits one in-flight frame per
//! channel (each reservation carries its own token), so frame-striped
//! cameras (whole frames round-robined across channels) and multi-tap
//! parallel cameras (concurrent cross-channel block streams) both deliver
//! correctly. Delivery order is completion order; each delivery still keeps
//! the timestamp of its own leader.
//!
//! M3-2 packet-size negotiation (spec §11.7, R-567s): each channel's SCPSx
//! is negotiated with test packets after the channel open (SCPx readback)
//! and before the receiver thread spawns — the spec's "after open, before
//! regular streaming" window. `GENTLITE_GEV_PACKET_SIZE` overrides:
//! unset/0 = negotiate, >0 = fixed size (written and read back, no test
//! packet — QoI: the operator override is trusted). The test-packet search
//! is skipped for legacy (< 2.0) devices whose XML declares a maximum:
//! firing a test packet can hang such firmware (real 1.2 camera needed a
//! power cycle), and the XML maximum (capped at 8 KiB) is a safe size
//! without firing anything. When the test-packet search yields nothing, the
//! XML maximum is tried first, then the XML/factory current value.
//! Details: [`open_channel`].
//!
//! A-tier host-side tuning (spec-silent, QoI — docs/20-design/gige-100g-rx-design.md
//! §8): a deep SO_RCVBUF on every stream socket (`GENTLITE_GEV_RCVBUF_KB`,
//! default 4096) and optional receiver-thread CPU affinity
//! (`GENTLITE_GEV_RX_CORES`). Deliberately not done: `connect()`ing the
//! stream socket plus SIO_UDP_CONNRESET — that error only exists for
//! connected UDP sockets, and this socket stays unconnected, so the
//! original motivation does not apply.

use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use gentl_core::diag::LogLevel;
use gentl_core::ds::DsCore;
use gentl_core::error::{GentlError, GentlResult};
use gentl_core::event_queue::EventQueue;
use gentl_core::types::EventType;
use gentl_gvcp::gvsp;
use gentl_gvcp::registers;
use gentl_gvcp::wire::GEV_STATUS_INVALID_ADDRESS;
use gentl_gvcp::GvcpClient;

/// Live GVSP receiver threads (test/diagnostic hook for GCCloseLib cleanup).
static ACTIVE_RX_THREADS: AtomicUsize = AtomicUsize::new(0);

struct ActiveRxGuard;

impl Drop for ActiveRxGuard {
    fn drop(&mut self) {
        ACTIVE_RX_THREADS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Number of live GVSP receiver threads.
pub fn active_receiver_threads() -> usize {
    ACTIVE_RX_THREADS.load(Ordering::SeqCst)
}

use crate::cti::{DeviceAccess, GevDevice};
use crate::discovery::desired_stream_channels;
use crate::gvsp_receiver::{receiver_loop, ReceiverStats};

/// The single stream channel's ID (fixed across sessions, GenTL 1.6 §3;
/// format not mandated by the spec — OPEN-QUESTION Q19).
pub const STREAM_ID: &str = "Stream0";

// §11.7 probe candidates: "To find the search limits one can write a very
// small and a very big value (e.g. 0 and 65535) to the register and read
// back the rounded values."
const PROBE_MIN: u32 = 0;
const PROBE_MAX: u32 = 65_535;
/// Single test-packet wait. QoI: spec §11.7 leaves arrival detection to
/// the management entity ("It is beyond the scope of this specification to
/// define how a management entity determines that a test packet is
/// received ... It is left as a quality of implementation"); 100 ms
/// covers a slow link with margin while keeping the search (≈17 probes)
/// around two seconds.
const TEST_PACKET_TIMEOUT: Duration = Duration::from_millis(100);
/// QoI cap for the no-test-packet fallback when the XML declares a larger
/// maximum: 8 KiB is the largest total packet size NI-IMAQdx validated on
/// common 1 GbE cameras, and larger values only add IP-fragmentation risk on
/// default-MTU hosts. A device-declared maximum below the cap is used as-is.
const FALLBACK_PACKET_SIZE_CAP: u32 = 8000;

/// Requested SCPSx total packet size (IP+UDP+GVSP headers included) from
/// `GENTLITE_GEV_PACKET_SIZE`. Unset, 0, or unparseable: 0 = §11.7
/// automatic test-packet negotiation (the default). Any other value is a
/// fixed size written as-is; the device may round it (R-562st — the
/// readback wins). QoI: §11.7 leaves the search to the management entity,
/// and a fixed override is how an operator pins a known-good MTU.
fn desired_packet_size() -> u32 {
    std::env::var("GENTLITE_GEV_PACKET_SIZE")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(0)
}

/// Stream socket SO_RCVBUF request in KiB from `GENTLITE_GEV_RCVBUF_KB`
/// (default 4096). QoI host-side tuning: the GigE RX design notes
/// (docs/20-design/gige-100g-rx-design.md §8) list deep receive buffers as a
/// countermeasure against burst drops; the spec is silent on host tuning.
fn desired_rcvbuf_kb() -> u32 {
    const DEFAULT_KB: u32 = 4096;
    std::env::var("GENTLITE_GEV_RCVBUF_KB")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(DEFAULT_KB)
}

/// Receiver-thread CPU affinity mask from `GENTLITE_GEV_RX_CORES` (hex bit
/// mask, e.g. 0x00F0). Unset or unparseable: no binding. QoI: the spec is
/// silent on host thread placement and core selection is a deployment-side
/// decision — nothing here picks cores automatically (that would be
/// guessing).
fn desired_rx_affinity() -> Option<usize> {
    let v = std::env::var("GENTLITE_GEV_RX_CORES").ok()?;
    let hex = v.trim().trim_start_matches("0x").trim_start_matches("0X");
    usize::from_str_radix(hex, 16).ok()
}

/// §16.7 resend switch from `GENTLITE_GEV_RESEND`: unset or any value
/// other than "0" = enabled (the default; a device without the
/// PACKETRESEND capability bit still never sees a request, R-197ca);
/// "0" = disabled even when the device supports it.
fn desired_resend() -> bool {
    std::env::var("GENTLITE_GEV_RESEND")
        .map(|v| v.trim() != "0")
        .unwrap_or(true)
}

/// §16.7.3 frame retention (QoI — Aravis FRAME_RETENTION 100 ms) from
/// `GENTLITE_GEV_FRAME_RETENTION_MS`, clamped to 10..=60000 ms.
fn desired_frame_retention() -> Duration {
    const DEFAULT_MS: u64 = 100;
    let ms = std::env::var("GENTLITE_GEV_FRAME_RETENTION_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_MS);
    Duration::from_millis(ms.clamp(10, 60_000))
}

/// Set SO_RCVBUF on a stream socket and store the granted buffer size in
/// bytes (0 when the call failed); OS details live in [`crate::sys`].
fn apply_so_rcvbuf(socket: &UdpSocket, kb: u32) -> usize {
    crate::sys::set_recv_buffer(socket, kb as usize)
}

/// Bind the calling thread to the `GENTLITE_GEV_RX_CORES` mask. Best
/// effort: an out-of-range mask fails silently and the thread keeps its
/// default placement (QoI — see [`desired_rx_affinity`]).
fn set_rx_affinity(mask: usize) {
    crate::sys::set_thread_affinity(mask as u64);
}

/// Transport context of one GVSP stream channel (spec §36.57 SCPx): one
/// local UDP socket, one receiver thread with its own reassembler, one
/// stop/kill flag pair, and the channel's own SCPSx-derived payload
/// stride. The socket stays bound across stop/start; only DSClose drops
/// the stream and its channels.
struct ChannelCtx {
    /// Channel number x of the SCPx/SCPSx/SCPDx/SCDAx address map.
    index: u16,
    /// Local GVSP socket, bound at open to the route-selected local IP; its
    /// port is written into SCPx at start.
    socket: UdpSocket,
    receiver: Mutex<Option<JoinHandle<()>>>,
    stop: Arc<AtomicBool>,
    kill: Arc<AtomicBool>,
    /// This channel's receiver counters, published when its thread exits.
    stats: Arc<Mutex<ReceiverStats>>,
    /// Set once the channel open sequence verified (SCPx readback); stop
    /// closes only opened channels.
    opened: Mutex<bool>,
    /// Granted SO_RCVBUF in bytes (getsockopt readback; 0 = the
    /// setsockopt failed and the OS default is in effect). Linux reports
    /// double the requested bytes in its socket accounting.
    so_rcvbuf: usize,
}

/// True when the kernel-granted SO_RCVBUF falls short of the request
/// (Linux doubles the value on getsockopt for accounting).
fn rcvbuf_shortfall(requested_bytes: usize, granted_bytes: usize) -> bool {
    #[cfg(target_os = "linux")]
    {
        granted_bytes == 0 || granted_bytes / 2 < requested_bytes
    }
    #[cfg(not(target_os = "linux"))]
    {
        granted_bytes < requested_bytes
    }
}

impl ChannelCtx {
    fn new(index: u16, socket: UdpSocket) -> Self {
        // Applied before the channel opens so the negotiation window
        // already benefits.
        let requested_kb = desired_rcvbuf_kb();
        let so_rcvbuf = apply_so_rcvbuf(&socket, requested_kb);
        if rcvbuf_shortfall(requested_kb as usize * 1024, so_rcvbuf) {
            gentl_core::diag_log!(
                LogLevel::Warn,
                "gige-stream",
                "ch={} SO_RCVBUF requested={} effective={} — tune net.core.rmem_max / SO_RCVBUF limits",
                index,
                requested_kb as usize * 1024,
                so_rcvbuf
            );
        }
        ChannelCtx {
            index,
            socket,
            receiver: Mutex::new(None),
            stop: Arc::new(AtomicBool::new(false)),
            kill: Arc::new(AtomicBool::new(false)),
            stats: Arc::new(Mutex::new(ReceiverStats::default())),
            opened: Mutex::new(false),
            so_rcvbuf,
        }
    }
}

/// Probe mode: §11.7's verbatim three-step (write the size plain, read
/// back the rounded value, fire it) versus the fire-only variant used when
/// a device rejects a plain SCPSx write on an open channel
/// ([`negotiate_packet_size`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum ProbeMode {
    ThreeStep,
    FireOnly,
}

/// One §11.7 probe of candidate total packet size `m` (IP+UDP+GVSP
/// headers included, spec §36.58). Returns the device-rounded size r
/// (R-562st: the register holds the value the device supports, so writes
/// must be read back) and whether r's test packet arrived. Any SCPSx
/// transaction error aborts the whole negotiation with None — the caller
/// silently keeps the factory SCPSx-derived stride (old/read-only
/// devices).
fn probe(
    c: &GvcpClient,
    x: u32,
    socket: &UdpSocket,
    m: u32,
    mode: ProbeMode,
    test_data_supported: bool,
) -> Option<(u32, bool)> {
    let r = match mode {
        ProbeMode::ThreeStep => {
            // §11.7 verbatim: "Write the packet size without bit 0
            // (fire_test_packet) set, read back the rounded packet size,
            // write the rounded packet size with bit 0 set".
            c.write_reg(registers::scps(x), registers::scps_make(m))
                .ok()?;
            let r = registers::scps_packet_size(c.read_reg(registers::scps(x)).ok()?);
            c.write_reg(
                registers::scps(x),
                r | registers::SCPS_FIRE_TEST_PACKET | registers::SCPS_DO_NOT_FRAGMENT,
            )
            .ok()?;
            r
        }
        ProbeMode::FireOnly => {
            // One combined write: fire + DF + candidate size. The device
            // rounds, stores, and fires the stored size; the readback then
            // yields the rounded r.
            c.write_reg(
                registers::scps(x),
                registers::scps_make(m)
                    | registers::SCPS_FIRE_TEST_PACKET
                    | registers::SCPS_DO_NOT_FRAGMENT,
            )
            .ok()?;
            registers::scps_packet_size(c.read_reg(registers::scps(x)).ok()?)
        }
    };
    // A rounded value with no room for even one payload byte is a device
    // error, not a size. The floor is the smallest header budget of either
    // form: 36 = IP 20 + UDP 8 + the 1.2 legacy GVSP header (3.0 devices
    // round higher anyway — §36.58's domain starts at 48+1).
    if r <= gvsp::GVSP_LEGACY_HEADERS_OVERHEAD {
        return None;
    }
    Some((r, test_packet_arrived(socket, r, test_data_supported)))
}

/// The §11.7 search from a confirmed lower bound: the 65535 bound probe
/// reads back the device's rounded upper limit; each further probe grows
/// `lo` when the test packet arrived and shrinks `hi` when it did not,
/// until the two meet. Device rounding (R-562st) can map a candidate
/// outside (lo, hi]; the `last_mid` stop rule guarantees termination in
/// that case instead of spinning on a repeated probe.
fn search_from(
    c: &GvcpClient,
    x: u32,
    socket: &UdpSocket,
    lo0: u32,
    mode: ProbeMode,
    test_data_supported: bool,
) -> Option<u32> {
    let mut lo = lo0;
    let (hi_r, hi_arrived) = probe(c, x, socket, PROBE_MAX, mode, test_data_supported)?;
    let mut hi = if hi_arrived {
        hi_r
    } else {
        hi_r.saturating_sub(1)
    };
    let mut last_mid = u32::MAX;
    while hi > lo {
        let mid = lo + (hi - lo + 1) / 2;
        if mid == last_mid {
            break;
        }
        last_mid = mid;
        let (r, arrived) = probe(c, x, socket, mid, mode, test_data_supported)?;
        if arrived {
            lo = r.max(lo);
        } else {
            hi = r.saturating_sub(1).min(hi);
        }
    }
    Some(lo)
}

/// §11.7 packet-size negotiation (R-567s: after the channel is open,
/// before regular streaming — the receiver thread has not spawned yet, so
/// this thread is the only reader of the stream socket: point-to-point
/// arrival detection). Returns the negotiated SCPSx total packet size.
///
/// The first probe uses the spec's three-step. When its plain SCPSx write
/// is rejected — a device that blocks SCPSx writes once the channel
/// streams (§36.58's block, QoI-extended in the sim, Q33) cannot take
/// step one even though §11.7's window is right after the open — the
/// search retries in fire-only mode: every probe write carries
/// fire_test_packet, the one SCPSx write a test-packet-tolerating device
/// must still accept. Devices that reject those too, and devices whose
/// minimum-size test packet does not arrive, return None and the caller
/// silently keeps the factory stride.
fn negotiate_packet_size(
    c: &GvcpClient,
    x: u32,
    socket: &UdpSocket,
    test_data_supported: bool,
) -> Option<u32> {
    match probe(
        c,
        x,
        socket,
        PROBE_MIN,
        ProbeMode::ThreeStep,
        test_data_supported,
    ) {
        Some((r, true)) => search_from(c, x, socket, r, ProbeMode::ThreeStep, test_data_supported),
        // Minimum size undeliverable: nothing below it can work either.
        Some((_, false)) => None,
        None => bisect_fire_only(c, x, socket, test_data_supported),
    }
}

/// Fire-only retry of the whole §11.7 search ([`negotiate_packet_size`]).
fn bisect_fire_only(
    c: &GvcpClient,
    x: u32,
    socket: &UdpSocket,
    test_data_supported: bool,
) -> Option<u32> {
    let (r, arrived) = probe(
        c,
        x,
        socket,
        PROBE_MIN,
        ProbeMode::FireOnly,
        test_data_supported,
    )?;
    if !arrived {
        return None;
    }
    search_from(c, x, socket, r, ProbeMode::FireOnly, test_data_supported)
}

/// Fixed-size mode (`GENTLITE_GEV_PACKET_SIZE` > 0): write the requested
/// total size without fire, read back the rounded value (R-562st), use it.
/// No test packet is fired — the operator override is trusted (QoI).
fn fixed_packet_size(c: &GvcpClient, x: u32, size: u32) -> Option<u32> {
    c.write_reg(registers::scps(x), registers::scps_make(size))
        .ok()?;
    let r = registers::scps_packet_size(c.read_reg(registers::scps(x)).ok()?);
    (r > registers::GVSP_HEADERS_OVERHEAD).then_some(r)
}

/// QoI arrival criterion (§11.7 NOTE: detection is left as a quality of
/// implementation; on this point-to-point socket the producer is the
/// GVSP receiver): a test packet is a datagram whose IPv4 total length
/// equals the SCPSx-declared size — §24.5: "IP Header (20 bytes) + UDP
/// Header (8 bytes) + GVSP Header + payload data is equal to the packet
/// size" — and whose GVSP block_id field is 0 (§16.7: "0 is reserved for
/// the test packet"; regular blocks start at 1, R-259st). The test packet
/// does not follow the usual GVSP layout and the EI bit is don't care
/// (§24.5), so an undecodable datagram simply does not count as a test
/// packet. Regular stream frames slipping into the window (block_id ≠ 0,
/// or a length mismatch) are discarded, not counted. When the device
/// declares the test_data capability, CR-280st makes the §24.5.1 LFSR
/// fill mandatory and the payload is compared against it (CO-281sr
/// SHOULD, gated on the declaration).
fn test_packet_arrived(socket: &UdpSocket, total: u32, test_data_supported: bool) -> bool {
    let deadline = Instant::now() + TEST_PACKET_TIMEOUT;
    // The socket has no read timeout yet (receiver_loop sets its own at
    // start); a failed set here just makes recv_from block — bounded by
    // the deadline check only on the next datagram, so ignore the result
    // and rely on the OS default never having been observed to fail.
    let _ = socket.set_read_timeout(Some(TEST_PACKET_TIMEOUT));
    let mut buf = [0u8; 65536];
    while Instant::now() < deadline {
        match socket.recv_from(&mut buf) {
            Ok((n, _)) => {
                if n as u32 + 20 + 8 != total {
                    continue; // regular frame or foreign datagram
                }
                // §24.5 leaves the test packet's Extended ID bit don't care
                // and the layout "closer to the GigE Vision 1.x packet
                // style", so a 1.2 transmitter fires it with an 8-byte
                // header: discriminate per datagram like the receiver does
                // (decode_auto) instead of assuming the 20-byte form.
                let Some((hdr, header_len)) = gvsp::GvspHeader::decode_auto(&buf[..n]) else {
                    continue; // not decodable as either anticipated form
                };
                if hdr.block_id != 0 {
                    continue; // regular stream block (R-259st: ids from 1)
                }
                if test_data_supported && !lfsr_matches(&buf[header_len..n]) {
                    continue; // CR-280st fill violated: not a valid test packet
                }
                return true;
            }
            Err(e)
                if e.kind() == io::ErrorKind::TimedOut || e.kind() == io::ErrorKind::WouldBlock =>
            {
                break
            }
            Err(_) => break, // socket error: count the probe as missed (QoI)
        }
    }
    false
}

/// §24.5.1 test-data generator, straight from the spec's C
/// pseudo-implementation: a 16-bit right-shifted LFSR with polynomial
/// 0x8016 and initial value 0xFFFF, clocked once per byte, each byte the
/// LSB of the register (the first payload byte is therefore 0xFF).
fn lfsr_matches(payload: &[u8]) -> bool {
    const POLYNOMIAL: u16 = 0x8016;
    let mut lfsr: u16 = 0xFFFF;
    for &byte in payload {
        if byte != (lfsr & 0xFF) as u8 {
            return false;
        }
        lfsr = (lfsr >> 1) ^ (0u16.wrapping_sub(lfsr & 1) & POLYNOMIAL);
    }
    true
}

/// Drain negotiation leftovers — test packets and stream frames of the
/// search window — so the receiver thread starts from a quiet socket
/// (R-567s ordering). Datagrams arriving between here and the receiver's
/// first read are handled by the reassembler's orphan/gap accounting.
fn drain_socket(socket: &UdpSocket) {
    let _ = socket.set_nonblocking(true);
    let mut buf = [0u8; 65536];
    loop {
        match socket.recv_from(&mut buf) {
            Ok(_) => continue,
            Err(_) => break,
        }
    }
    let _ = socket.set_nonblocking(false);
}

/// Open GVSP stream channel #x towards `local_ip:port`.
///
/// R-561ca (spec §36.57): host_port must be 0 before writing SCDAx. A
/// fresh channel satisfies this; a stale non-zero value means a previous
/// session died without closing — close it first (writing 0 is always
/// allowed, R-586cd). SCPx is the last stream channel register written
/// when opening; the only writes allowed after it are the SCPSx
/// packet-size negotiation of spec §11.7 (R-567s), implemented here (M3-2)
/// before the receiver thread spawns. The open is verified by reading
/// SCPx back: a device may refuse or silently adjust the register, and a
/// host_port of 0 means the channel did not open. Spec-only: no
/// non-compliant-device fallback (project decision 2026-10-12,
/// docs/00-governance/OPEN-QUESTIONS.md Q25).
///
/// The receiver's payload stride is inferred from each block's first
/// payload packet (see [`crate::gvsp_receiver::GvspReassembler`]), so the
/// SCPSx readback is not needed here; negotiation still writes SCPSx on
/// the device, which is what the §11.7 contract is about.
#[allow(clippy::too_many_arguments)]
fn open_channel(
    c: &GvcpClient,
    x: u32,
    local_ip: Ipv4Addr,
    port: u16,
    socket: &UdpSocket,
    test_data_supported: bool,
    spec_version_major: u16,
    xml_packet_size: Option<u32>,
    xml_packet_size_max: Option<u32>,
    so_rcvbuf: usize,
    n_channels: usize,
) -> GentlResult<()> {
    if registers::scp_host_port(c.read_reg(registers::scp(x))?) != 0 {
        c.write_reg(registers::scp(x), registers::scp_make(0))?;
    }
    // Preserve the factory/default SCPSx before any 11.7 probe writes it.
    // This is both the fallback and the value restored if negotiation
    // fails, so a failed search cannot leave SCPSx at zero/65535.
    let factory_scps = c.read_reg(registers::scps(x)).ok();
    let result = (|| -> GentlResult<()> {
        c.write_reg(registers::scda(x), u32::from(local_ip))?;
        c.write_reg(registers::scp(x), registers::scp_make(port))?;
        if registers::scp_host_port(c.read_reg(registers::scp(x))?) == 0 {
            return Err(GentlError::Io(format!(
                "stream channel {x} did not open (SCPx host_port reads back 0)"
            )));
        }
        // Unset/0 env = 11.7 test-packet search; >0 = fixed size. The search
        // is skipped for legacy (< 2.0) devices whose XML declares a maximum:
        // some 1.2 firmware mishandles `fire_test_packet` so badly that
        // firing one hangs the GVCP stack until power-cycle (real LeadingOE
        // camera, 2026-11-27). In the skipped case the XML maximum (capped) is
        // used directly; the search remains the fallback when XML is silent.
        let mtu_total = crate::sys::nic_ipv4_mtu(local_ip).unwrap_or(1500);
        let selected = match desired_packet_size() {
            0 => {
                let start_with_search =
                    test_packet_search_allowed(spec_version_major, xml_packet_size_max);
                if start_with_search {
                    negotiate_packet_size(c, x, socket, test_data_supported).or_else(|| {
                        fallback_packet_size(
                            c,
                            x,
                            factory_scps,
                            xml_packet_size,
                            xml_packet_size_max,
                            mtu_total,
                        )
                    })
                } else {
                    fallback_packet_size(
                        c,
                        x,
                        factory_scps,
                        xml_packet_size,
                        xml_packet_size_max,
                        mtu_total,
                    )
                }
            }
            fixed => {
                if fixed > mtu_total.saturating_sub(28) {
                    gentl_core::diag_log!(
                        LogLevel::Warn,
                        "gige-stream",
                        "ch={} fixed packet size {} exceeds NIC MTU {} (operator override kept)",
                        x,
                        fixed,
                        mtu_total
                    );
                }
                fixed_packet_size(c, x, fixed)
            }
        };
        if let Some(sz) = selected {
            // The §11.7 search leaves SCPSx at its last probe (or fire flag
            // set); write the negotiated size back and read back the
            // device-rounded value. Devices that block plain SCPSx writes on
            // an open channel (§36.58) still accept the fire-carrying
            // negotiation write; the emitted test packet is then drained
            // before the receiver thread starts.
            let mut write_res =
                c.write_reg(registers::scps(x), registers::scps_make(sz));
            if write_res.is_err() {
                write_res = c.write_reg(
                    registers::scps(x),
                    registers::scps_make(sz)
                        | registers::SCPS_FIRE_TEST_PACKET
                        | registers::SCPS_DO_NOT_FRAGMENT,
                );
            }
            match write_res {
                Ok(()) => {
                    drain_socket(socket);
                    let raw = c
                        .read_reg(registers::scps(x))
                        .unwrap_or_else(|_| registers::scps_make(sz));
                    gentl_core::diag_log!(
                        LogLevel::Info,
                        "gige-stream",
                        "ch={}/{} scps={} (raw=0x{:08x}, mtu={}) so_rcvbuf={}",
                        x,
                        n_channels,
                        registers::scps_packet_size(raw),
                        raw,
                        mtu_total,
                        so_rcvbuf
                    );
                }
                Err(e) => {
                    gentl_core::diag_log!(
                        LogLevel::Warn,
                        "gige-stream",
                        "ch={} failed to write back negotiated SCPS {}: {}",
                        x,
                        sz,
                        e
                    );
                    if let Some(raw) = factory_scps {
                        let _ = c.write_reg(registers::scps(x), raw);
                    }
                    drain_socket(socket);
                }
            }
        } else {
            if let Some(raw) = factory_scps {
                let _ = c.write_reg(registers::scps(x), raw);
            }
            drain_socket(socket);
            gentl_core::diag_log!(
                LogLevel::Warn,
                "gige-stream",
                "ch={} packet-size negotiation/fallback failed; restored factory SCPS {:?}",
                x,
                factory_scps.map(registers::scps_packet_size)
            );
        }
        Ok(())
    })();
    if result.is_err() {
        // Close a partially opened channel so a failed negotiation cannot
        // leave the device in a streaming state.
        let _ = c.write_reg(registers::scp(x), registers::scp_make(0));
    }
    result
}

/// Whether the §11.7 test-packet search should run before using the XML
/// packet-size hints.
///
/// Firing a test packet is not harmless on every device: a real LeadingOE
/// GV 1.2 camera acknowledges the SCPSx fire write and then stops answering
/// GVCP entirely (power-cycle required), and its test packet never arrives.
/// Such legacy devices are also exactly the ones whose XML usually carries a
/// static maximum, which is a safe packet size without firing anything.
/// The search stays enabled for modern devices and for legacy devices whose
/// XML declares no maximum (no better information is available there).
fn test_packet_search_allowed(
    spec_version_major: u16,
    xml_packet_size_max: Option<u32>,
) -> bool {
    !(spec_version_major < 2 && xml_packet_size_max.is_some())
}

/// Clamp an automatically chosen total packet size (IP+UDP+GVSP headers
/// included) to the NIC MTU payload budget (`mtu - 28`), keeping a floor of
/// 576 total bytes for minimal-path-MTU links.
fn clamp_auto_packet_size(candidate: u32, mtu_total: u32) -> u32 {
    let mtu_payload = mtu_total.saturating_sub(28);
    let cap = mtu_payload.max(576);
    candidate.min(cap)
}

fn fallback_packet_size(
    c: &GvcpClient,
    x: u32,
    factory_scps: Option<u32>,
    xml_packet_size: Option<u32>,
    xml_packet_size_max: Option<u32>,
    mtu_total: u32,
) -> Option<u32> {
    let factory_size = factory_scps.map(registers::scps_packet_size);
    // The XML maximum first (capped at 8 KiB and the NIC MTU): when the test
    // packet never arrives this is the spec-declared hint of what the device
    // can carry, clamped so automatic mode never asks for IP fragmentation.
    let clamp = |size: u32| clamp_auto_packet_size(size, mtu_total);
    let xml_max = xml_packet_size_max.map(|size| clamp(size.min(FALLBACK_PACKET_SIZE_CAP)));
    let candidates = [xml_max, xml_packet_size.map(clamp), factory_size.map(clamp)];
    let granted =
        first_accepted_packet_size(candidates, |size| fixed_packet_size(c, x, size));
    if granted.is_none() {
        if let Some(raw) = factory_scps {
            let _ = c.write_reg(registers::scps(x), raw);
        }
    }
    granted
}

/// Try packet-size candidates in order, returning the first one the
/// device accepts. Candidates at or below the legacy header budget cannot
/// carry a payload byte and are skipped. This is deliberately separate
/// from the GVCP writes so the preference order (XML maximum, XML current,
/// factory) and the all-failed case are unit-testable without a device.
fn first_accepted_packet_size(
    candidates: impl IntoIterator<Item = Option<u32>>,
    mut try_size: impl FnMut(u32) -> Option<u32>,
) -> Option<u32> {
    candidates
        .into_iter()
        .flatten()
        .filter(|size| *size > gvsp::GVSP_LEGACY_HEADERS_OVERHEAD)
        .find_map(|size| try_size(size))
}

/// Data Stream module behind DS_HANDLE.
pub struct GevDataStream {
    pub parent: Weak<GevDevice>,
    /// Protocol-independent engine state (buffer pools, acquisition
    /// counting, event data push); shared by every GVSP channel.
    pub core: Arc<DsCore>,
    /// Control channel shared with the device (externally synchronized).
    pub control: Arc<Mutex<GvcpClient>>,
    /// One transport context per GVSP stream channel. Channel 0 is always
    /// present; further channels were probed at open (spec §36.57 — they
    /// are optional and answer GEV_STATUS_INVALID_ADDRESS past the device
    /// count).
    channels: Mutex<Vec<ChannelCtx>>,
    /// Device timestamp tick frequency, for BUFFER_INFO_TIMESTAMP_NS.
    pub tick_freq: Option<u64>,
    /// Registered events by type.
    events: Mutex<HashMap<EventType, Arc<EventModule>>>,
    /// Core buffer id -> boxed BUFFER_HANDLE; the value handed out at
    /// announcement is returned by DSGetBufferID and EVENT_NEW_BUFFER_DATA.
    buffer_handles: Mutex<HashMap<u64, usize>>,
}
/// Buffer module behind BUFFER_HANDLE.
pub struct GevBuffer {
    pub stream: Weak<GevDataStream>,
    pub id: u64,
}

/// Event module behind EVENT_HANDLE (GenTL 1.6 §4.2). One registered event
/// object; its queue backs EventGetData/EventGetInfo/EventFlush/EventKill.
pub struct EventModule {
    pub source: Weak<GevDataStream>,
    pub event_type: EventType,
    pub queue: Arc<EventQueue>,
}

/// Local source IP that would reach `device_ip` (for SCDAx). A connected
/// UDP socket performs no handshake; the kernel only resolves the route.
fn local_ip_for(device_ip: Ipv4Addr) -> GentlResult<Ipv4Addr> {
    let s = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(GentlError::from)?;
    s.connect((device_ip, 9)).map_err(GentlError::from)?;
    let addr = s.local_addr().map_err(GentlError::from)?;
    match addr.ip() {
        std::net::IpAddr::V4(ip) => Ok(ip),
        std::net::IpAddr::V6(_) => Err(GentlError::Io("no IPv4 route to device".into())),
    }
}

impl GevDataStream {
    /// `DevOpenDataStream`: probe the stream channel count (spec §36.57)
    /// and read the tick frequency, then bind one local socket per
    /// channel. Does not touch the device's channel state.
    pub fn open(device: &Arc<GevDevice>) -> GentlResult<Arc<Self>> {
        if device.control_lost.load(Ordering::SeqCst) {
            return Err(GentlError::AccessDenied);
        }
        let control = device.client.clone();
        let bind_ip = local_ip_for(Ipv4Addr::from(device.discovery.current_ip))
            .unwrap_or(Ipv4Addr::UNSPECIFIED);
        let (n_channels, tick_freq) = {
            let c = control
                .lock()
                .map_err(|_| GentlError::Io("client lock poisoned".into()))?;
            // The bootstrap COUNT_STREAM_CHANNELS (0x0904) is authoritative
            // when readable. Do not probe seven optional channels on a
            // single-channel device: the old default of 8 was both slow and
            // unsafe for cameras whose stream state machine dislikes SCPx
            // reads. An explicit GENTLITE_GEV_STREAM_CHANNELS still wins.
            let reported = c
                .read_reg(registers::NUM_STREAM_CHANNELS)
                .ok()
                .filter(|n| *n > 0)
                .unwrap_or(1)
                .min(512);
            let desired = desired_stream_channels(reported);
            // §36.57: channels 1..511 are optional; a device without
            // channel x answers GEV_STATUS_INVALID_ADDRESS — the probe
            // terminator. Any other failure stops the probe too: the
            // count is best-effort and degrades, never errors (a device
            // that drops probe reads still gets its channel 0).
            let mut have = 1u32; // channel 0 always exists
            for x in 1..desired {
                match c.read_reg(registers::scp(x)) {
                    Ok(_) => have += 1,
                    Err(GentlError::GevStatus(GEV_STATUS_INVALID_ADDRESS)) => break,
                    Err(_) => break,
                }
            }
            // Tick frequency read is best-effort (defaults below).
            let hi = c.read_reg(registers::TIMESTAMP_TICK_FREQ_HIGH);
            let lo = c.read_reg(registers::TIMESTAMP_TICK_FREQ_LOW);
            let freq = match (hi, lo) {
                (Ok(h), Ok(l)) => Some((u64::from(h) << 32) | u64::from(l)),
                _ => None,
            };
            (have, freq)
        };
        let mut channels = Vec::new();
        for x in 0..n_channels {
            // A bind failure of a secondary channel degrades to the
            // channels already bound; channel 0 must bind or the stream
            // is unusable (historical single-channel behavior).
            match UdpSocket::bind((bind_ip, 0)) {
                Ok(socket) => channels.push(ChannelCtx::new(x as u16, socket)),
                Err(e) if x == 0 => return Err(GentlError::from(e)),
                Err(_) => break,
            }
        }
        let stream = Arc::new(Self {
            parent: Arc::downgrade(device),
            core: Arc::new(DsCore::new()),
            control,
            channels: Mutex::new(channels),
            tick_freq,
            events: Mutex::new(HashMap::new()),
            buffer_handles: Mutex::new(HashMap::new()),
        });
        // GenTL 1.6 §6.4.4: consumers query STREAM_INFO_PAYLOAD_SIZE after
        // opening the stream and before DSStartAcquisition. Resolve the
        // mandatory PayloadSize feature now; the first GVSP leader would be
        // too late (ld-style pre-start checks see 0 and refuse to start).
        if let Some(size) = device.payload_size() {
            stream.core.set_expected_payload_size(size);
        }
        if let Ok(mut live) = device.live_streams.lock() {
            live.retain(|w| w.strong_count() > 0);
            live.push(Arc::downgrade(&stream));
        }
        Ok(stream)
    }

    /// Receiver thread running on any channel?
    pub fn is_running(&self) -> bool {
        self.channels
            .lock()
            .unwrap()
            .iter()
            .any(|ch| ch.receiver.lock().unwrap().is_some())
    }

    /// `DSStartAcquisition` transport half: open every stream channel
    /// (SCDAx + SCPx sequence per channel) and start one receiver thread
    /// per channel, all feeding the shared engine.
    ///
    /// Degradation rule (spec §36.57 optional channels): a secondary
    /// channel whose open fails leaves the stream running on the channels
    /// already opened; only failure of channel 0 (or no channel at all)
    /// fails the start, matching the historical single-channel behavior.
    pub fn start(self: &Arc<Self>) -> GentlResult<()> {
        let device = self.parent.upgrade().ok_or(GentlError::InvalidHandle)?;
        if device.control_lost.load(Ordering::SeqCst) {
            return Err(GentlError::AccessDenied);
        }
        // A ROI/PixelFormat change between stream open and start changes
        // PayloadSize (GigE Vision 3.0 §37.5.3): re-read before the stream
        // channel opens so a pre-start DSGetInfo query is current.
        if let Some(size) = device.payload_size() {
            self.core.set_expected_payload_size(size);
        }
        // GVRSP-only devices were rejected at device open; the match stays
        // as the dispatch point for a future GVRSP (RoCEv2) backend.
        match device.transport {
            crate::cti::StreamTransport::Gvsp => {}
        }
        if device.access == DeviceAccess::Monitor {
            // SCDAx/SCPx are writes; a monitor control channel must not
            // stream (spec §10).
            return Err(GentlError::AccessDenied);
        }
        if self.is_running() {
            return Err(GentlError::ResourceInUse);
        }
        let result = (|| {
            let local_ip = local_ip_for(Ipv4Addr::from(device.discovery.current_ip))?;
            let rx_affinity = desired_rx_affinity();
            let test_data_supported = device.test_data_supported;
            let spec_version_major = device.discovery.spec_version_major;
            // §16.7 (R-197ca): resend only when the device declares the
            // PACKETRESEND capability and the operator did not switch it off.
            let resend_wanted = desired_resend();
            let resend_cfg = crate::gvsp_receiver::ResendConfig {
                enabled: device.packet_resend_supported && resend_wanted,
                frame_retention: desired_frame_retention(),
            };
            gentl_core::diag_log!(
                LogLevel::Info,
                "gige-stream",
                "resend cfg enabled={} packet_resend_supported={} desired={}",
                resend_cfg.enabled,
                device.packet_resend_supported,
                resend_wanted
            );
            // Read the XML's factory/default and maximum packet size before
            // any test packet search writes SCPSx. Channel 0's XML maximum
            // also guards secondary channels of the same device from firing
            // risky test packets when their XML max hint is absent; other
            // channels still prefer their own XML current / factory SCPS.
            let (xml_packet_size, xml_packet_size_max) = device.stream_packet_size_hints();
            // Dedicated PACKETRESEND socket sender cloned from GVCP once;
            // resend requests never wait on the control Mutex (§16.7).
            let resend_sender = if resend_cfg.enabled {
                let c = self
                    .control
                    .lock()
                    .map_err(|_| GentlError::Io("client lock poisoned".into()))?;
                Some(c.resend_sender())
            } else {
                None
            };
            let initial_extended_ids = spec_version_major >= 3;
            let expected_src = Some(Ipv4Addr::from(device.discovery.current_ip));
            let channels = self.channels.lock().unwrap();
            let n_channels = channels.len();
            let mut opened = 0usize;
            let mut first_err: Option<GentlError> = None;
            for idx in 0..channels.len() {
                let x = u32::from(channels[idx].index);
                let port = channels[idx]
                    .socket
                    .local_addr()
                    .map_err(GentlError::from)?
                    .port();
                let hint = if x == 0 { xml_packet_size } else { None };
                let hint_max = xml_packet_size_max;
                let res = {
                    let c = self
                        .control
                        .lock()
                        .map_err(|_| GentlError::Io("client lock poisoned".into()))?;
                    open_channel(
                        &c,
                        x,
                        local_ip,
                        port,
                        &channels[idx].socket,
                        test_data_supported,
                        spec_version_major,
                        hint,
                        hint_max,
                        channels[idx].so_rcvbuf,
                        n_channels,
                    )
                };
                match res {
                    Ok(()) => {
                        *channels[idx].opened.lock().unwrap() = true;
                        channels[idx].stop.store(false, Ordering::SeqCst);
                        channels[idx].kill.store(false, Ordering::SeqCst);
                        let sock = channels[idx].socket.try_clone().map_err(GentlError::from)?;
                        let sink = self.core.clone();
                        let stop = channels[idx].stop.clone();
                        let kill = channels[idx].kill.clone();
                        let stats = channels[idx].stats.clone();
                        let resend = resend_sender.clone().map(|sender| {
                            crate::gvsp_receiver::ResendHandle {
                                sender,
                                channel: x as u16,
                                config: resend_cfg,
                            }
                        });
                        let name = format!("gvsp-recv-{}-ch{x}", device.id);
                        let me = self.clone();
                        ACTIVE_RX_THREADS.fetch_add(1, Ordering::SeqCst);
                        let handle = match std::thread::Builder::new()
                            .name(name)
                            .spawn(move || {
                                let _active = ActiveRxGuard;
                                if let Some(mask) = rx_affinity {
                                    set_rx_affinity(mask);
                                }
                                receiver_loop(
                                    sock,
                                    sink,
                                    stop,
                                    kill,
                                    stats,
                                    me,
                                    resend,
                                    expected_src,
                                    initial_extended_ids,
                                )
                            }) {
                            Ok(handle) => handle,
                            Err(e) => {
                                ACTIVE_RX_THREADS.fetch_sub(1, Ordering::SeqCst);
                                return Err(GentlError::Io(format!(
                                    "spawn receiver: {e}"
                                )));
                            }
                        };
                        *channels[idx].receiver.lock().unwrap() = Some(handle);
                        opened += 1;
                    }
                    Err(e) => {
                        // open_channel already tries to close the channel,
                        // but keep this belt-and-braces close for a failure
                        // before it reached its own cleanup block.
                        if let Ok(c) = self.control.lock() {
                            let _ = c.write_reg(registers::scp(x), registers::scp_make(0));
                        }
                        first_err = Some(e);
                        break;
                    }
                }
            }
            if opened == 0 {
                return Err(first_err.unwrap_or_else(|| {
                    GentlError::Io("no stream channel available".into())
                }));
            }
            Ok(())
        })();
        if result.is_err() {
            self.stop(true);
        }
        result
    }

    /// Receiver-fatal recovery (IO error / unrecoverable desync): the
    /// transport is dead, so the engine must reflect that — otherwise
    /// `DSGetInfo(IS_GRABBING)` keeps reporting true and `EventGetData`
    /// blocks forever. Forces the core engine to the stopped state and
    /// wakes pending event waiters with an abort.
    pub fn on_receiver_fatal(self: &Arc<Self>) {
        self.core.abort_engine();
        if let Ok(events) = self.events.lock() {
            for ev in events.values() {
                ev.queue.abort_all();
            }
        }
    }

    /// Heartbeat lost CCP ownership: stop the acquisition engine and wake
    /// every DS event waiter with GC_ERR_ABORT (§10.5 / GenTL §6.3.7).
    pub fn abort_for_control_loss(&self) {
        self.core.abort_engine();
        if let Ok(events) = self.events.lock() {
            for ev in events.values() {
                ev.queue.abort_all();
            }
        }
    }

    fn log_stats_summary(&self, reason: &str) {
        let mut total = ReceiverStats::default();
        if let Ok(channels) = self.channels.lock() {
            for ch in channels.iter() {
                if let Ok(s) = ch.stats.lock() {
                    total.merge(&s);
                }
            }
        }
        gentl_core::diag_log!(
            LogLevel::Info,
            "gige-stream",
            "stream {} stats: datagrams={} payload_bytes={} frames_completed={} frames_delivered={} resend_recovered={} resend_requests={} resend_pkts={} incomplete_drops={} no_buffer_drops={} too_small_drops={} not_acq_drops={} unsup_drops={} orphan={} foreign={} ignored={} engine_delivered={} engine_started={} engine_underrun={}",
            reason,
            total.datagrams,
            total.payload_bytes,
            total.frames_completed,
            total.frames_delivered,
            total.resend_recovered,
            total.resend_requests,
            total.resend_packets,
            total.frames_dropped_incomplete,
            total.frames_dropped_no_buffer,
            total.frames_dropped_too_small,
            total.frames_dropped_not_acquiring,
            total.frames_dropped_unsupported,
            total.orphan_packets,
            total.foreign_block_packets,
            total.ignored_datagrams,
            self.core.num_delivered(),
            self.core.num_started_buffers(),
            self.core.num_underrun()
        );
        let drops = total.frames_dropped_incomplete
            + total.frames_dropped_too_small
            + total.frames_dropped_unsupported;
        if drops > 0 || self.core.num_underrun() > 0 {
            gentl_core::diag_log!(
                LogLevel::Warn,
                "gige-stream",
                "{} stream summary has drops={} no_buffer={} underrun={} resend_unavailable={}",
                reason,
                drops,
                total.frames_dropped_no_buffer,
                self.core.num_underrun(),
                total.resend_unavailable
            );
        }
    }

    /// `DSStopAcquisition` transport half: stop every receiver (graceful
    /// or kill) and close every opened channel (SCPx host_port = 0).
    pub fn stop(&self, kill: bool) {
        let channels = self.channels.lock().unwrap();
        for ch in channels.iter() {
            ch.kill.store(kill, Ordering::SeqCst);
            ch.stop.store(true, Ordering::SeqCst);
        }
        for ch in channels.iter() {
            if let Some(h) = ch.receiver.lock().unwrap().take() {
                let _ = h.join();
            }
        }
        if let Ok(c) = self.control.lock() {
            for ch in channels.iter() {
                let mut opened = ch.opened.lock().unwrap();
                if *opened {
                    // 0 closes the channel (spec §36.57).
                    let _ = c
                        .write_reg(registers::scp(u32::from(ch.index)), registers::scp_make(0));
                    *opened = false;
                }
            }
        }
        drop(channels);
        self.log_stats_summary(if kill { "kill-stop" } else { "normal-stop" });
    }

    /// `DSClose` cleanup: stop the engine, kill event registrations, free
    /// the buffer handle boxes (the buffers themselves die with the core).
    pub fn close(&self) {
        if self.is_running() {
            self.stop(false);
        } else {
            self.log_stats_summary("close");
        }
        for ev in self.events.lock().unwrap().values() {
            ev.queue.mark_dead();
        }
        self.core.clear_event_queue();
        let handles: Vec<usize> = self
            .buffer_handles
            .lock()
            .unwrap()
            .values()
            .copied()
            .collect();
        for h in handles {
            unsafe { gentl_core::free_handle(h as *mut core::ffi::c_void) };
        }
        self.buffer_handles.lock().unwrap().clear();
    }

    /// `GCRegisterEvent`.
    pub fn register_event(
        self: &Arc<Self>,
        event_type: EventType,
    ) -> GentlResult<Arc<EventModule>> {
        let mut map = self.events.lock().unwrap();
        if map.contains_key(&event_type) {
            return Err(GentlError::ResourceInUse);
        }
        let module = Arc::new(EventModule {
            source: Arc::downgrade(self),
            event_type,
            queue: Arc::new(EventQueue::new()),
        });
        map.insert(event_type, module.clone());
        self.core.set_event_queue(module.queue.clone());
        Ok(module)
    }

    /// `GCUnregisterEvent`: pending events are silently discarded, pending
    /// output-queue buffers become non-queued, waiters get ABORT.
    pub fn unregister_event(&self, event_type: EventType) -> GentlResult<()> {
        let Some(module) = self.events.lock().unwrap().remove(&event_type) else {
            // GenTL 1.6 §6.3.7.7 lists this case as GC_ERR_NOT_INITIALIZED.
            return Err(GentlError::NotInitialized);
        };
        module.queue.mark_dead();
        self.core.clear_event_queue();
        self.core.discard_output();
        Ok(())
    }

    /// Record the handle handed out for a core buffer id. Stored as an
    /// address-sized integer so the stream stays `Send`/`Sync`.
    pub fn set_buffer_handle(&self, id: u64, handle: *mut core::ffi::c_void) {
        self.buffer_handles
            .lock()
            .unwrap()
            .insert(id, handle as usize);
    }

    /// The stable BUFFER_HANDLE for a core buffer id.
    pub fn buffer_handle(&self, id: u64) -> Option<*mut core::ffi::c_void> {
        self.buffer_handles
            .lock()
            .unwrap()
            .get(&id)
            .map(|h| *h as *mut core::ffi::c_void)
    }

    /// Drop a buffer's handle registration (does not free the box; the
    /// caller does that).
    pub fn remove_buffer_handle(&self, id: u64) {
        self.buffer_handles.lock().unwrap().remove(&id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_ip_for_loopback_is_loopback() {
        let ip = local_ip_for(Ipv4Addr::LOCALHOST).unwrap();
        assert_eq!(ip, Ipv4Addr::LOCALHOST);
    }

    /// §24.5.1: 16-bit right-shifted LFSR, polynomial 0x8016, init
    /// 0xFFFF, byte = LSB of the register. First byte 0xFF, and a
    /// corruption anywhere fails the comparison.
    #[test]
    fn lfsr_test_data_pattern() {
        const POLYNOMIAL: u16 = 0x8016;
        let mut lfsr: u16 = 0xFFFF;
        let mut expected = Vec::new();
        for _ in 0..512 {
            expected.push((lfsr & 0xFF) as u8);
            lfsr = (lfsr >> 1) ^ (0u16.wrapping_sub(lfsr & 1) & POLYNOMIAL);
        }
        assert_eq!(expected[0], 0xFF, "first byte is the LFSR init LSB");
        assert!(lfsr_matches(&expected));
        let mut corrupted = expected.clone();
        corrupted[100] ^= 0x01;
        assert!(!lfsr_matches(&corrupted));
        assert!(lfsr_matches(&[]), "empty payload vacuously matches");
    }

    /// SO_RCVBUF request + readback wiring: the granted size lands in the
    /// channel context. (The OS clamps the request; the readback is
    /// always > 0 for a valid socket.)
    #[test]
    fn so_rcvbuf_granted_value_is_stored() {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let ch = ChannelCtx::new(0, socket);
        assert!(ch.so_rcvbuf > 0, "getsockopt readback of SO_RCVBUF");
    }

    /// After a failed test-packet search the XML hint wins over the
    /// factory SCPS value. Only the accepted candidate is written.
    #[test]
    fn packet_fallback_prefers_xml_hint() {
        let mut tried = Vec::new();
        let selected = first_accepted_packet_size([Some(9000), Some(1448)], |size| {
            tried.push(size);
            (size == 9000).then_some(size)
        });
        assert_eq!(selected, Some(9000));
        assert_eq!(tried, vec![9000]);
    }

    /// A rejected XML hint falls through to the factory SCPS size.
    #[test]
    fn packet_fallback_falls_back_to_factory_scps() {
        let mut tried = Vec::new();
        let selected = first_accepted_packet_size([Some(9000), Some(1448)], |size| {
            tried.push(size);
            (size == 1448).then_some(size)
        });
        assert_eq!(selected, Some(1448));
        assert_eq!(tried, vec![9000, 1448]);
    }

    /// When the §11.7 test packet never arrives, the XML-declared maximum is
    /// tried before the XML current value and the factory stride. Real 1.2
    /// camera (2026-11-27): factory 1400, XML max 8000; the factory stride
    /// lost most payload packets at 90 fps.
    #[test]
    fn packet_fallback_prefers_xml_max() {
        let mut tried = Vec::new();
        let selected =
            first_accepted_packet_size([Some(8000), Some(1400), Some(576)], |size| {
                tried.push(size);
                Some(size)
            });
        assert_eq!(selected, Some(8000));
        assert_eq!(tried, vec![8000]);
    }

    /// Receiver-fatal recovery aborts every waiter on the DS event queue
    /// (abort_all), not just one waiter (kill_one).
    #[test]
    fn receiver_fatal_aborts_all_waiting_event_threads() {
        use gentl_core::event_queue::WaitResult;
        use gentl_core::types::EVENT_NEW_BUFFER;

        let control_client = GvcpClient::connect(Ipv4Addr::LOCALHOST, 9).unwrap();
        let stream = Arc::new(GevDataStream {
            parent: Weak::new(),
            core: Arc::new(DsCore::new()),
            control: Arc::new(Mutex::new(control_client)),
            channels: Mutex::new(Vec::new()),
            tick_freq: None,
            events: Mutex::new(HashMap::new()),
            buffer_handles: Mutex::new(HashMap::new()),
        });
        let module = stream.register_event(EVENT_NEW_BUFFER).unwrap();
        assert!(stream.core.start_acquisition(u64::MAX).is_ok());

        let (tx, rx) = std::sync::mpsc::channel();
        let mut threads = Vec::new();
        for _ in 0..4 {
            let q = module.queue.clone();
            let tx = tx.clone();
            threads.push(std::thread::spawn(move || {
                tx.send(matches!(q.wait(Duration::from_secs(10)), WaitResult::Killed))
                    .unwrap();
            }));
        }
        drop(tx);
        std::thread::sleep(Duration::from_millis(50));
        stream.on_receiver_fatal();
        assert!(module.queue.is_fatal());
        let results: Vec<bool> = rx.iter().collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(results.len(), 4);
        assert!(results.into_iter().all(|killed| killed));
        assert!(!stream.core.is_grabbing(), "engine aborted by fatal");
    }

    /// §11.7 negotiation leaves SCPSx at the last (failed) probe candidate;
    /// open_channel must write the best negotiated size back (no fire bit)
    /// and leave the device register at that rounded value (R-562st).
    #[test]
    fn open_channel_writes_back_best_negotiated_scps() {
        use gentl_gvcp::gvsp::{
            GvspHeader, GVSP_HEADER_LEN, PACKET_FORMAT_DATA_PAYLOAD,
        };
        use gentl_gvcp::{DeviceHandler, DiscoveryInfo, GvcpServer};

        struct ScpsMock {
            scp: std::sync::Mutex<u32>,
            scps: std::sync::Mutex<u32>,
            target: std::net::SocketAddr,
            udp: UdpSocket,
            max_test_total: u32,
            block_plain: bool,
        }

        impl DeviceHandler for ScpsMock {
            fn discovery_info(&self) -> DiscoveryInfo {
                DiscoveryInfo {
                    spec_version_major: 3,
                    spec_version_minor: 0,
                    device_mode: 0,
                    mac: [0; 6],
                    ip_config_options: 0,
                    ip_config_current: 0,
                    current_ip: u32::from(Ipv4Addr::LOCALHOST),
                    current_subnet_mask: 0,
                    default_gateway: 0,
                    manufacturer_name: String::new(),
                    model_name: String::new(),
                    device_version: String::new(),
                    manufacturer_info: String::new(),
                    serial_number: String::new(),
                    user_defined_name: String::new(),
                }
            }
            fn read_reg(&self, addr: u32) -> Result<u32, u16> {
                match addr {
                    registers::SCP0 => Ok(*self.scp.lock().unwrap()),
                    registers::SCPS0 => Ok(*self.scps.lock().unwrap()),
                    _ => Ok(0),
                }
            }
            fn write_reg(&self, addr: u32, value: u32) -> Result<(), u16> {
                match addr {
                    registers::SCP0 => *self.scp.lock().unwrap() = value,
                    registers::SCPS0 => {
                        if self.block_plain
                            && value & registers::SCPS_FIRE_TEST_PACKET == 0
                        {
                            return Err(0x8007);
                        }
                        let requested = registers::scps_packet_size(value);
                        let rounded = 48 + ((requested.clamp(49, 65_535) - 48) / 8) * 8;
                        *self.scps.lock().unwrap() = registers::scps_make(rounded);
                        if value & registers::SCPS_FIRE_TEST_PACKET != 0
                            && rounded <= self.max_test_total
                        {
                            let total = rounded as usize;
                            let mut pkt = vec![0u8; total - 28];
                            let mut h = [0u8; GVSP_HEADER_LEN];
                            GvspHeader {
                                status: 0,
                                flag: 0,
                                extended_id: true,
                                packet_format: PACKET_FORMAT_DATA_PAYLOAD,
                                block_id: 0,
                                packet_id: 0,
                            }
                            .encode(&mut h);
                            pkt[..GVSP_HEADER_LEN].copy_from_slice(&h);
                            let _ = self.udp.send_to(&pkt, self.target);
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
            fn read_mem(&self, _addr: u32, count: u16) -> Result<Vec<u8>, u16> {
                Ok(vec![0u8; count as usize])
            }
            fn write_mem(&self, _addr: u32, data: &[u8]) -> Result<(), u16> {
                self.write_reg(0, u32::from_be_bytes([
                    data.first().copied().unwrap_or(0),
                    data.get(1).copied().unwrap_or(0),
                    data.get(2).copied().unwrap_or(0),
                    data.get(3).copied().unwrap_or(0),
                ]))
            }
        }

        for block_plain in [false, true] {
            let stream_sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let local_port = stream_sock.local_addr().unwrap().port();
            let mock = ScpsMock {
                scp: std::sync::Mutex::new(0),
                scps: std::sync::Mutex::new(registers::scps_make(1448)),
                target: (Ipv4Addr::LOCALHOST, local_port).into(),
                udp: UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap(),
                max_test_total: 2048,
                block_plain,
            };
            let server = GvcpServer::start(0, mock).unwrap();
            let client = GvcpClient::connect(
                Ipv4Addr::LOCALHOST,
                server.local_port().unwrap(),
            )
            .unwrap();

            open_channel(
                &client,
                0,
                Ipv4Addr::LOCALHOST,
                local_port,
                &stream_sock,
                false,
                3,
                None,
                None,
                4096 * 1024,
                1,
            )
            .unwrap();

            let final_scps = client.read_reg(registers::SCPS0).unwrap();
            assert_eq!(
                registers::scps_packet_size(final_scps),
                2048,
                "final SCPSx is the negotiated optimum (block_plain={block_plain}), not the last failed probe"
            );
            assert_eq!(final_scps & registers::SCPS_FIRE_TEST_PACKET, 0);
            assert_eq!(
                registers::scp_host_port(client.read_reg(registers::SCP0).unwrap()),
                local_port
            );
            server.stop();
        }
    }

    /// Automatic packet-size fallback is clamped to `mtu - 28` (floor 576).
    #[test]
    fn clamp_auto_packet_size_respects_mtu_and_floor() {
        assert_eq!(clamp_auto_packet_size(8000, 1500), 1472);
        assert_eq!(clamp_auto_packet_size(1448, 1500), 1448);
        assert_eq!(clamp_auto_packet_size(8000, 9000), 8000);
        assert_eq!(clamp_auto_packet_size(500, 1500), 500);
        assert_eq!(clamp_auto_packet_size(900, 600), 576);
        assert_eq!(clamp_auto_packet_size(500, 500), 500);
    }

    /// Firing a §11.7 test packet is skipped for legacy devices that declare
    /// a maximum (the real 1.2 camera hangs until power-cycle on fire writes);
    /// modern devices and legacy devices without an XML maximum still use the
    /// spec search.
    #[test]
    fn test_packet_search_is_skipped_for_risky_devices() {
        assert!(!test_packet_search_allowed(1, Some(8000)));
        assert!(test_packet_search_allowed(2, Some(8000)));
        assert!(test_packet_search_allowed(3, Some(8000)));
        // No XML maximum: the search is the only way to learn a size.
        assert!(test_packet_search_allowed(1, None));
    }

    /// No XML hint: the factory size is still tried.
    #[test]
    fn packet_fallback_without_xml_uses_factory() {
        let mut tried = Vec::new();
        let selected = first_accepted_packet_size([None, Some(1500)], |size| {
            tried.push(size);
            Some(size)
        });
        assert_eq!(selected, Some(1500));
        assert_eq!(tried, vec![1500]);
    }

    /// Header-only/zero candidates are skipped, and an exhausted candidate
    /// list returns None rather than inventing a size. `open_channel`
    /// keeps the channel open in that case: packet-size negotiation is
    /// best-effort, so a read-only/legacy device can still stream with its
    /// factory stride.
    #[test]
    fn packet_fallback_rejects_header_only_and_exhaustion() {
        let overhead = gvsp::GVSP_LEGACY_HEADERS_OVERHEAD;
        let mut tried = Vec::new();
        let selected = first_accepted_packet_size([Some(overhead), Some(overhead + 1)], |size| {
            tried.push(size);
            None
        });
        assert_eq!(selected, None);
        assert_eq!(tried, vec![overhead + 1], "header-only size is skipped");
    }
}
