//! The relay: virtual stream channel 0 and its generic driver.
//!
//! Opening the virtual channel (SCP0 != 0, spec §36.57) asks the
//! [`CameraBack`] for a downstream [`FrameSource`], builds a front
//! [`FrameSession`] via the factory, and spawns the two driver threads:
//! source → bounded frame ring (depth 4, backpressure boundary) →
//! session. Closing (SCP0 = 0) stops the threads and cascades the
//! downstream close (R-091ca). All wire-specific knowledge lives behind
//! the three traits; this module only owns the channel register file and
//! the thread structure (docs/20-design/linux-vgige-design.md §4).
//!
//! v1 (design note §5): channel 0 only; no PACKETRESEND scheduling towards
//! the remote client (the virtual device does not advertise the capability
//! — the register space masks the bit); the receiving side's buffer sizing
//! is the source implementation's business (back-gige: fixed 16 MiB
//! slots).

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use gentl_gvcp::registers as reg;
use gentl_gvcp::wire::*;

use crate::back::SharedBack;
use crate::frame::{CanonicalFrame, FrameSession, FrameSource};
use crate::GEV_STATUS_ERROR;

/// Ring depth between receiver and sender threads (frames).
const RING_DEPTH: usize = 4;
/// Poll cadence for stop flags / empty rings / idle sources.
const POLL: Duration = Duration::from_millis(100);

/// Virtual stream-channel register file (spec §36.57–§36.60, channel 0).
/// Shared with the front's session: the sender re-reads it per frame for
/// the destination and slice size.
#[derive(Clone, Copy)]
pub struct StreamRegs {
    pub scp: u32,
    pub scps: u32,
    pub scpd: u32,
    pub scda: u32,
    /// GVSP Stream Channel Configuration 0 (§36.63). The virtual channel
    /// supports none of the optional per-channel features, so SCC0 reads 0
    /// and every SCCFG0 bit is reserved: only a zero write is accepted.
    pub sccfg: u32,
    /// Device timestamp tick frequency (Hz) for the SCPD inter-packet delay
    /// unit. 0 = the downstream device exposes no tick frequency; the delay
    /// then has no defined unit (GigE Vision §36.59) and is not applied.
    pub tick_freq: u64,
}

impl Default for StreamRegs {
    fn default() -> Self {
        Self {
            scp: 0,
            // §36.58 packet_size counts IP+UDP+GVSP headers; 1500 is the
            // classic Ethernet MTU the remote client expects by default.
            scps: reg::scps_make(1500),
            scpd: 0,
            scda: 0,
            sccfg: 0,
            tick_freq: 0,
        }
    }
}

/// Inter-packet delay requested by SCPD, in the timestamp tick unit
/// (§36.59). 0 scpd or 0 tick frequency = no delay (the register has no
/// effect when the timestamp counter is unsupported, §36.59).
pub fn packet_delay(scpd: u32, tick_freq: u64) -> Duration {
    if scpd == 0 || tick_freq == 0 {
        return Duration::ZERO;
    }
    let nanos = u128::from(scpd) * 1_000_000_000u128 / u128::from(tick_freq);
    Duration::from_nanos(nanos.min(u128::from(u64::MAX)) as u64)
}

/// Payload bytes per packet derived from a virtual SCPS0 value: packet_size
/// counts IP+UDP+GVSP (§36.58; the 3.0 header budget is
/// GVSP_HEADERS_OVERHEAD = 48). An absurd request (< headers + 1 payload
/// byte) falls back to the 1500-byte MTU default rather than producing a
/// zero-length slice (Q21-class fallback).
pub fn virtual_payload_chunk(scps: u32) -> usize {
    reg::scps_packet_size(scps)
        .checked_sub(reg::GVSP_HEADERS_OVERHEAD)
        .filter(|c| *c >= 1)
        .map(|c| c as usize)
        .unwrap_or(1500 - reg::GVSP_HEADERS_OVERHEAD as usize)
}

/// R-562st supported-size normalization: keep the host-requested packet size
/// (clamped to the representable range and 4-byte aligned) and report the
/// stored value back through SCPSx. The link MTU is deliberately NOT applied
/// here: hosts such as NI-IMAQdx write their own PacketSize and never read
/// SCPSx back, so silently shrinking the value makes them lay out every
/// payload packet at `requested - 48` byte offsets while the wire carries the
/// clamped size — every frame is scrambled (2026-12-31 NI MAX investigation).
/// Keeping the requested size lets the IP layer fragment oversized datagrams
/// transparently for hosts that read back SCPSx and for those that do not;
/// real GigE cameras behave the same way.
fn clamp_scps_size(requested: u32) -> u32 {
    const MIN_PACKET_SIZE: u32 = reg::GVSP_HEADERS_OVERHEAD + 4;
    const MAX_PACKET_SIZE: u32 = 65535;
    requested.clamp(MIN_PACKET_SIZE, MAX_PACKET_SIZE) / 4 * 4
}

/// Front plug point: builds the encoding session for one channel open, with
/// the shared register file attached. `FnMut` so the relay stays reusable
/// across open/close cycles (the factory is stored, not consumed).
pub type SessionFactory = Box<dyn FnMut(Arc<Mutex<StreamRegs>>) -> Box<dyn FrameSession> + Send>;

struct RelayInner {
    regs: Arc<Mutex<StreamRegs>>,
    /// Live driver threads; `None` while the virtual channel is closed.
    run: Mutex<Option<RelayRun>>,
    /// A frame has been transmitted on the current channel open. SCPSx is
    /// not writable once transmission is active (§36.58): plain writes and
    /// test-packet requests both answer GEV_STATUS_BUSY.
    transmitting: Arc<AtomicBool>,
    back: SharedBack,
    frames_relayed: Arc<AtomicU32>,
    factory: Mutex<SessionFactory>,
    /// R-567s upstream gate: when true, regular GVSP frames are held back
    /// until `acq_running` (driven by the XML AcquisitionStart/Stop writes).
    acq_gate: Arc<AtomicBool>,
    acq_running: Arc<AtomicBool>,
}

/// Live driver threads of one open channel.
struct RelayRun {
    stop: Arc<AtomicBool>,
    rx: Option<JoinHandle<()>>,
    tx: Option<JoinHandle<()>>,
    /// Shared with the tx driver thread so PACKETRESEND_CMD can reach the
    /// front's block cache while frames are streaming (§16.7.2).
    session: Arc<Mutex<Box<dyn FrameSession>>>,
}

impl RelayRun {
    fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.rx.take() {
            let _ = t.join();
        }
        if let Some(t) = self.tx.take() {
            let _ = t.join();
        }
    }
}

impl Drop for RelayRun {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// Virtual stream channel 0. Cloneable; the register space keeps one
/// instance and routes the stream-channel addresses here.
#[derive(Clone)]
pub struct Relay {
    inner: Arc<RelayInner>,
    stream_enabled: bool,
}

impl Relay {
    pub fn new(back: SharedBack, stream_enabled: bool, factory: SessionFactory) -> Self {
        // SCPD's unit is the device timestamp tick (§36.59). Read it once
        // from the downstream bootstrap; a device without it (or a U3V back,
        // which has no GigE tick register) leaves 0 and the delay is not
        // applied.
        let tick_freq = match back.lock() {
            Ok(mut guard) => match (
                guard.read_reg(reg::TIMESTAMP_TICK_FREQ_HIGH),
                guard.read_reg(reg::TIMESTAMP_TICK_FREQ_LOW),
            ) {
                (Ok(hi), Ok(lo)) => (u64::from(hi) << 32) | u64::from(lo),
                _ => 0,
            },
            Err(_) => 0,
        };
        Self::with_tick_freq(back, stream_enabled, factory, tick_freq)
    }

    fn with_tick_freq(
        back: SharedBack,
        stream_enabled: bool,
        factory: SessionFactory,
        tick_freq: u64,
    ) -> Self {
        let regs = StreamRegs {
            tick_freq,
            ..StreamRegs::default()
        };
        Self {
            inner: Arc::new(RelayInner {
                regs: Arc::new(Mutex::new(regs)),
                run: Mutex::new(None),
                transmitting: Arc::new(AtomicBool::new(false)),
                back,
                frames_relayed: Arc::new(AtomicU32::new(0)),
                factory: Mutex::new(factory),
                acq_gate: Arc::new(AtomicBool::new(false)),
                acq_running: Arc::new(AtomicBool::new(true)),
            }),
            stream_enabled,
        }
    }

    /// Read one virtual channel-0 register (`off` is the offset inside the
    /// 0x40 block: SCP/SCPS/SCPD/SCDA/SCC/SCCFG, decoded by
    /// [`reg::stream_channel_addr`]). All of them are served locally —
    /// nothing reaches the camera (§36.57–§36.63 semantics are re-implemented
    /// by the virtual channel).
    pub fn set_acquisition_gating(&self, enabled: bool) {
        self.inner.acq_gate.store(enabled, Ordering::Relaxed);
        self.inner
            .acq_running
            .store(!enabled, Ordering::Relaxed);
    }

    pub fn set_acquisition_running(&self, running: bool) {
        self.inner.acq_running.store(running, Ordering::Relaxed);
    }

    pub fn read_reg(&self, off: u32) -> Result<u32, u16> {
        let regs = self.inner.regs.lock().expect("vgige relay regs poisoned");
        let value = match off {
            reg::SCP_OFFSET => regs.scp,
            reg::SCPS_OFFSET => regs.scps,
            reg::SCPD_OFFSET => regs.scpd,
            reg::SCDA_OFFSET => regs.scda,
            // §36.62/CR-494cd: the register is mandatory, but none of the
            // optional per-channel features is supported, so it reads 0.
            reg::SCC_OFFSET => 0,
            reg::SCCFG_OFFSET => regs.sccfg,
            _ => return Err(GEV_STATUS_INVALID_ADDRESS),
        };
        Ok(value)
    }

    /// Write one virtual channel-0 register. `SCPx` non-zero opens the
    /// relay (downstream stream open + driver threads); `SCPx` = 0 closes
    /// it (threads stopped, then the camera's stream close, R-091ca).
    pub fn write_reg(&self, off: u32, value: u32) -> Result<(), u16> {
        match off {
            reg::SCP_OFFSET => self.write_scp(value),
            reg::SCPS_OFFSET => self.write_scps(value),
            reg::SCPD_OFFSET => {
                self.with_regs_mut(|r| r.scpd = value);
                Ok(())
            }
            reg::SCDA_OFFSET => {
                // R-588cd: write access is disabled while the channel is
                // streaming; the destination is frozen at open.
                if self.inner.run.lock().expect("vgige relay run poisoned").is_some() {
                    return Err(GEV_STATUS_BUSY);
                }
                self.with_regs_mut(|r| r.scda = value);
                Ok(())
            }
            reg::SCCFG_OFFSET => self.write_sccfg(value),
            // §36.62: the capability register is read-only.
            reg::SCC_OFFSET => Err(GEV_STATUS_WRITE_PROTECT),
            _ => Err(GEV_STATUS_INVALID_ADDRESS),
        }
    }

    /// SCCFGx write (§36.63/CR-495cd): the virtual channel supports none of
    /// the optional per-channel features, so every configuration bit is
    /// reserved — a non-zero write is an invalid parameter. R-590cd requires
    /// write access to be disabled while streaming (GEV_STATUS_BUSY).
    fn write_sccfg(&self, value: u32) -> Result<(), u16> {
        let streaming = self
            .inner
            .run
            .lock()
            .expect("vgige relay run poisoned")
            .is_some();
        if streaming {
            return Err(GEV_STATUS_BUSY);
        }
        if value != 0 {
            return Err(GEV_STATUS_INVALID_PARAMETER);
        }
        self.with_regs_mut(|r| r.sccfg = 0);
        Ok(())
    }

    /// Frames relayed since startup (custom-window slot 3, FrameCountRelayed).
    pub fn count(&self) -> u32 {
        self.inner.frames_relayed.load(Ordering::Relaxed)
    }

    /// PACKETRESEND (§16.7.2): forward the request to the front session's
    /// block cache. A front without resend support ignores it (the requester
    /// then times out, §16.7.3) and must not advertise the GVCP capability.
    pub fn packet_resend(&self, channel: u16, block_id: u64, first: u32, last: u32) {
        if channel != 0 {
            return; // the virtual device has exactly one stream channel
        }
        let guard = self.inner.run.lock().expect("vgige relay run poisoned");
        let Some(run) = guard.as_ref() else {
            return;
        };
        let mut session = match run.session.lock() {
            Ok(session) => session,
            Err(_) => return,
        };
        session.packet_resend(block_id, first, last);
    }

    /// Whether the downstream stream is currently open (used by the register
    /// space for §36.38 R-667cd stream-open write gating).
    pub fn is_open(&self) -> bool {
        self.inner
            .run
            .lock()
            .expect("vgige relay run poisoned")
            .is_some()
    }

    /// Idempotent, quiet close: stop the driver threads and cascade the
    /// downstream stream close. Used by the SCP0=0 write path and by
    /// `Drop`.
    pub fn close(&self) {
        let run = self
            .inner
            .run
            .lock()
            .expect("vgige relay run poisoned")
            .take();
        let was_open = run.is_some();
        drop(run); // RelayRun::drop stops and joins the threads.
        self.inner.transmitting.store(false, Ordering::Relaxed);
        self.inner
            .acq_running
            .store(!self.inner.acq_gate.load(Ordering::Relaxed), Ordering::Relaxed);
        if was_open {
            self.with_regs_mut(|r| r.scp = 0);
            let result = self.inner.back.lock().map(|mut b| b.close_stream());
            match result {
                Ok(Ok(())) => {}
                Ok(Err(e)) => eprintln!("vgige: downstream stream close failed: 0x{e:04X}"),
                Err(_) => eprintln!("vgige: back lock poisoned during cascade"),
            }
        }
    }

    fn with_regs_mut(&self, f: impl FnOnce(&mut StreamRegs)) {
        f(&mut self.inner.regs.lock().expect("vgige relay regs poisoned"));
    }

    /// Programmatic open without a GVCP host_port (front-u3v: the U3V
    /// host's Stream Enable is the open trigger, not a SCPx write; the
    /// virtual register file is a GigE-front concept).
    pub fn open(&self) -> Result<(), u16> {
        let open = self
            .inner
            .run
            .lock()
            .expect("vgige relay run poisoned")
            .is_some();
        if open {
            return Err(GEV_STATUS_BUSY);
        }
        if !self.stream_enabled {
            return Err(GEV_STATUS_ACCESS_DENIED);
        }
        self.open_channel(0)
    }

    /// SCPx write (spec §36.57): the host_port field (low 16 bits, §36.57
    /// MSB-first print — Q31 convention) opens/closes the channel.
    fn write_scp(&self, value: u32) -> Result<(), u16> {
        let host_port = reg::scp_host_port(value);
        if value != 0 && host_port == 0 {
            // A non-zero write with the host_port field at 0 carries no
            // port (the pre-Q31 "<<16" layout mistake). Reject loudly so a
            // wrong layout fails at the device instead of silently closing
            // the channel (docs/00-governance/OPEN-QUESTIONS.md Q14/Q31).
            return Err(GEV_STATUS_INVALID_PARAMETER);
        }
        let open = self
            .inner
            .run
            .lock()
            .expect("vgige relay run poisoned")
            .is_some();
        if host_port != 0 {
            // R-586cd: while streaming, only a zero write (close) is
            // accepted; reopening in place is a BUSY write.
            if open {
                return Err(GEV_STATUS_BUSY);
            }
            if !self.stream_enabled {
                // --no-stream control relay: the virtual device runs with
                // streaming withdrawn; channel registers are inaccessible
                // (CR-671cd precedent).
                return Err(GEV_STATUS_ACCESS_DENIED);
            }
            return self.open_channel(host_port);
        }
        if open {
            self.close();
        } else {
            self.with_regs_mut(|r| r.scp = 0);
        }
        Ok(())
    }

    /// SCPSx write (spec §36.58). While transmission is active on the
    /// channel the register is not writable: the write is rejected with
    /// GEV_STATUS_BUSY, for plain size writes and test-packet requests
    /// alike (§11.7 also says a test packet requested during regular
    /// streaming should answer BUSY). Before the first GVSP frame the
    /// §11.7 negotiation window is open, so the write is accepted and the
    /// value decides the blocks the virtual channel emits. The
    /// fire_test_packet bit is self-cleared on store; the front fires the
    /// test packet while the channel is open and not yet transmitting.
    fn write_scps(&self, value: u32) -> Result<(), u16> {
        if self.inner.transmitting.load(Ordering::Relaxed) {
            return Err(GEV_STATUS_BUSY);
        }
        // R-562st: normalize to the supported range/alignment and report
        // the stored value back through SCPSx. The link MTU is intentionally
        // not applied — see clamp_scps_size.
        let flags = value & !reg::SCPS_SIZE_MASK;
        let requested = reg::scps_packet_size(value);
        let stored = clamp_scps_size(requested);
        // Keep the self-clearing fire bit out of the stored value; the other
        // flag bits (do_not_fragment) are configuration and stay.
        self.with_regs_mut(|r| r.scps = (flags & !reg::SCPS_FIRE_TEST_PACKET) | reg::scps_make(stored));
        Ok(())
    }

    /// Open the relay: downstream stream open via the [`CameraBack`] (the
    /// adapter owns the wire order and the receive socket), then the two
    /// driver threads. Downstream errors pass through as GEV status so the
    /// remote client sees the real reason.
    fn open_channel(&self, host_port: u16) -> Result<(), u16> {
        let source = {
            let mut back = self.inner.back.lock().map_err(|_| GEV_STATUS_ERROR)?;
            back.open_stream().map_err(|status| {
                // The adapter has already logged the wire-level detail.
                status
            })?
        };

        let mut factory = self.inner.factory.lock().map_err(|_| GEV_STATUS_ERROR)?;
        let session: Arc<Mutex<Box<dyn FrameSession>>> =
            Arc::new(Mutex::new(factory(Arc::clone(&self.inner.regs))));
        drop(factory);

        let hint = virtual_payload_chunk(
            self.inner
                .regs
                .lock()
                .expect("vgige relay regs poisoned")
                .scps,
        );
        let open_result = match session.lock() {
            Ok(mut session) => session.open(hint),
            Err(_) => Err("session lock poisoned".to_string()),
        };
        if let Err(e) = open_result {
            eprintln!("vgige: relay session open: {e}");
            let _ = self.inner.back.lock().map(|mut b| b.close_stream());
            return Err(GEV_STATUS_ERROR);
        }

        let stop = Arc::new(AtomicBool::new(false));
        let (frame_tx, frame_rx) = sync_channel(RING_DEPTH);
        let frames_relayed = Arc::clone(&self.inner.frames_relayed);
        let tx_stop = stop.clone();
        let transmitting = Arc::clone(&self.inner.transmitting);
        let tx_session = Arc::clone(&session);
        let acq_gate = Arc::clone(&self.inner.acq_gate);
        let acq_running = Arc::clone(&self.inner.acq_running);
        acq_running.store(!acq_gate.load(Ordering::Relaxed), Ordering::Relaxed);
        transmitting.store(false, Ordering::Relaxed);
        let tx_handle = match std::thread::Builder::new()
            .name("vgige-relay-tx".into())
            .spawn(move || driver_tx(tx_stop, tx_session, frame_rx, frames_relayed, transmitting, acq_gate, acq_running))
        {
            Ok(handle) => handle,
            Err(_) => {
                let _ = self.inner.back.lock().map(|mut b| b.close_stream());
                return Err(GEV_STATUS_ERROR);
            }
        };

        let rx_stop = stop.clone();
        let rx_handle = match std::thread::Builder::new()
            .name("vgige-relay-rx".into())
            .spawn(move || driver_rx(rx_stop, source, frame_tx))
        {
            Ok(handle) => handle,
            Err(_) => {
                stop.store(true, Ordering::Relaxed);
                let _ = tx_handle.join();
                let _ = self.inner.back.lock().map(|mut b| b.close_stream());
                return Err(GEV_STATUS_ERROR);
            }
        };

        self.with_regs_mut(|r| r.scp = reg::scp_make(host_port));
        *self.inner.run.lock().expect("vgige relay run poisoned") = Some(RelayRun {
            stop,
            rx: Some(rx_handle),
            tx: Some(tx_handle),
            session,
        });
        Ok(())
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        // Cascade the channel close downstream (R-091ca) before the back
        // handle goes away; errors are already logged by close().
        self.close();
    }
}

/// Receiver side of the driver: poll the source, push frames into the
/// bounded ring (a full ring blocks here; datagrams the kernel cannot
/// buffer drop upstream and surface as incomplete blocks in the source's
/// own accounting).
fn driver_rx(
    stop: Arc<AtomicBool>,
    mut source: Box<dyn FrameSource>,
    frame_tx: SyncSender<CanonicalFrame>,
) {
    while !stop.load(Ordering::Relaxed) {
        if let Some(frame) = source.next_frame(POLL) {
            // Bounded ring with cancellation: wait for the sender while
            // checking the stop flag.
            let mut frame = frame;
            loop {
                match frame_tx.try_send(frame) {
                    Ok(()) => break,
                    Err(std::sync::mpsc::TrySendError::Full(f)) => {
                        frame = f;
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(std::sync::mpsc::TrySendError::Disconnected(_)) => return,
                }
            }
        }
    }
}

/// Sender side of the driver: pop frames and hand them to the session for
/// wire encoding. The session was opened synchronously before this thread
/// was spawned, so startup errors can roll back the downstream channel.
fn driver_tx(
    stop: Arc<AtomicBool>,
    session: std::sync::Arc<std::sync::Mutex<Box<dyn FrameSession>>>,
    frame_rx: Receiver<CanonicalFrame>,
    frames_relayed: Arc<AtomicU32>,
    transmitting: Arc<AtomicBool>,
    acq_gate: Arc<AtomicBool>,
    acq_running: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Relaxed) {
        match frame_rx.recv_timeout(POLL) {
            Ok(frame) => {
                if acq_gate.load(Ordering::Relaxed) && !acq_running.load(Ordering::Relaxed) {
                    // R-567s: hold regular stream packets while the host is
                    // still in the post-open test-packet negotiation window.
                    continue;
                }
                // §36.58: from the first transmitted frame on, SCPSx is not
                // writable. Set before send so a concurrent SCPSx write is
                // ordered after (BUSY) rather than slipping into the gap.
                transmitting.store(true, Ordering::Relaxed);
                if let Ok(mut session) = session.lock() {
                    session.send_frame(frame);
                }
                frames_relayed.fetch_add(1, Ordering::Relaxed);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    if let Ok(mut session) = session.lock() {
        session.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scps_chunk_math() {
        // §36.58: payload per packet = packet_size - (IP 20 + UDP 8 + GVSP 20).
        assert_eq!(virtual_payload_chunk(reg::scps_make(348)), 300);
        // Absurd sizes fall back to the MTU default instead of 0.
        assert_eq!(virtual_payload_chunk(reg::scps_make(10)), 1452);
        // The default virtual SCPS0 is a plain 1500 (no flag bits).
        assert_eq!(StreamRegs::default().scps, reg::scps_make(1500));
        assert_eq!(virtual_payload_chunk(StreamRegs::default().scps), 1452);
    }

    #[test]
    fn scps_keeps_requested_size_for_hosts_that_do_not_read_back() {
        // A host (e.g. NI-IMAQdx) that writes PacketSize=8000 and assumes a
        // 7952-byte payload per packet must see 8000 actually emitted; the
        // IP layer fragments oversized datagrams on MTU-1500 links.
        assert_eq!(clamp_scps_size(8000), 8000);
        assert_eq!(clamp_scps_size(2001), 2000);
        assert_eq!(clamp_scps_size(65_535), 65_532);
        assert_eq!(clamp_scps_size(10), reg::GVSP_HEADERS_OVERHEAD + 4);
    }

    #[test]
    fn scpd_delay_uses_timestamp_ticks() {
        // §36.59: delay = scpd ticks / tick frequency.
        assert_eq!(packet_delay(0, 125_000_000), Duration::ZERO);
        assert_eq!(packet_delay(125, 125_000_000), Duration::from_micros(1));
        assert_eq!(packet_delay(5, 1_000_000_000), Duration::from_nanos(5));
        // No tick frequency: the register has no effect.
        assert_eq!(packet_delay(1000, 0), Duration::ZERO);
    }
}
