//! Data stream module: stream channel setup over the SIRM (§5.4), the
//! bulk-IN receiver thread reassembling leader/payload/trailer blocks
//! (§5.2/§5.5), and the EVENT_HANDLE bookkeeping behind
//! EVENT_NEW_BUFFER. Reassembly feeds `gentl_core::ds::FrameSink`
//! zero-copy: payload transfers are read straight into the reserved
//! announced buffer; the core finalizes at the trailer.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use gentl_core::ds::{DsCore, FrameError, FrameMeta, FrameSink, FrameTarget};
use gentl_core::error::{GentlError, GentlResult};
use gentl_core::event_queue::EventQueue;
use gentl_core::types::EventType;

use crate::control::GenCpClient;
use crate::cti::{DeviceAccess, U3vDevice};
use crate::packets::{
    self, decode_image_leader, decode_image_trailer, sirm, ImageLeader, LeaderError, TrailerError,
    IMAGE_LEADER_LEN, IMAGE_TRAILER_LEN,
};
use crate::usbio::{self, ReadAbort, UsbPipe};

/// Live U3V bulk-IN receiver threads (test/diagnostic hook).
static ACTIVE_RX_THREADS: AtomicUsize = AtomicUsize::new(0);

struct ActiveRxGuard;

impl Drop for ActiveRxGuard {
    fn drop(&mut self) {
        ACTIVE_RX_THREADS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Number of live U3V receiver threads.
pub fn active_receiver_threads() -> usize {
    ACTIVE_RX_THREADS.load(Ordering::SeqCst)
}

/// GenTL stream ID for stream channel `i` (format not mandated by the
/// spec; mirrors the GigE producer's "Stream0" style).
pub fn stream_id(index: u32) -> String {
    format!("Stream{index}")
}

/// Round a byte count up to the 4-byte chunk-tag alignment (§5.5.6: chunk
/// data is padded so the chunk ID/length tag stays 32-bit aligned).
fn align4(n: usize) -> usize {
    (n + 3) & !3
}

/// Chunk region of an extended-chunk block (§5.5.5.2): the image is the
/// first chunk (image data padded to 4 bytes, then its 8-byte tag), so the
/// GenTL chunk block starts right after that tag. `valid_payload_size`
/// bounds the valid payload — transfer padding may follow it — and the
/// recorded region never exceeds the bytes actually copied into the buffer.
fn extended_chunk_region(
    image_bytes: usize,
    valid_payload_size: u64,
    written: usize,
    layout_id: u32,
) -> Option<gentl_core::ds::ChunkRegion> {
    let chunk_start = align4(image_bytes).checked_add(8)?;
    let valid = usize::try_from(valid_payload_size).ok()?.min(written);
    (valid > chunk_start).then_some(gentl_core::ds::ChunkRegion {
        offset: chunk_start,
        len: valid - chunk_start,
        layout_id: u64::from(layout_id),
    })
}

/// Preferred size of one payload transfer (§5.2.1.3 "equal sized
/// blocks"). A 1 KiB multiple and well inside every USB limit — EXCEPT
/// the one found the hard way (vgige bring-up 2026-10-27): a 1 MiB
/// piece makes WinUSB/xHCI halt the bulk-IN endpoint on the very first
/// piece (the device sees EPIPE after the leader). On the 2026-11-04
/// benchmark, 512 KiB is the largest stable request (1800/1800 frames);
/// 640 KiB and 1 MiB both EPIPE. 512 KiB also measured slightly faster
/// than 256 KiB for the 2.6 MiB Mono16 frame (about 250–260 MB/s).
/// The precise driver-level mechanism is an open question (Q39).
const PAYLOAD_TRANSFER: u64 = 1 << 19;

/// SIRM snapshot of one stream channel, taken at `DevOpenDataStream`.
#[derive(Debug, Clone)]
pub struct SirmInfo {
    pub address: u64,
    pub si_info: u32,
    pub required_payload: u64,
    pub required_leader: u32,
    pub required_trailer: u32,
    /// SI Supported Payload Modes (§5.4.1.12), read when the device
    /// reports additional modes; kept for diagnostics.
    #[allow(dead_code)]
    pub supported_modes: u32,
    pub payload_mode: u32,
}

impl SirmInfo {
    /// 2^(bits 24-31 of SI Info) — the alignment all "SI Size" register
    /// values must be a multiple of (§5.4.1.1). Returns `None` when the
    /// device reports an exponent the producer cannot honor: every SI Size
    /// register is a 32-bit value, so an alignment above `u32::MAX`
    /// (exponent > 31) is unusable, and shifting by >= 64 would overflow.
    /// Reject it explicitly instead of truncating (review 2026-11-26).
    pub fn alignment(&self) -> Option<u64> {
        let exponent = self.si_info >> 24;
        1u64.checked_shl(exponent)
            .filter(|alignment| *alignment <= u64::from(u32::MAX))
    }

    #[allow(dead_code)] // used by the GenDC follow-up (UQ8)
    pub fn additional_modes(&self) -> bool {
        self.si_info & 1 != 0
    }
}

/// Receiver diagnostics (not the GenTL STREAM_INFO counters; those live
/// in `DsCore`). Published when the receiver thread exits.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReceiverStats {
    pub transfers: u64,
    pub io_errors: u64,
    pub malformed_leaders: u64,
    pub malformed_trailers: u64,
    pub trailer_mismatch: u64,
    pub status_data_discarded: u64,
    pub status_data_overrun: u64,
    pub status_other: u64,
    pub unsupported_payload: u64,
    pub blocks_completed: u64,
    pub blocks_delivered: u64,
    pub blocks_dropped_no_buffer: u64,
    pub blocks_dropped_too_small: u64,
    pub blocks_dropped_error: u64,
    pub blocks_lost: u64,
    pub payload_bytes: u64,
    /// Times a malformed leader sequence was resynchronized back to a
    /// valid `U3VL` image leader at a transfer piece boundary.
    pub resyncs: u64,
}

/// Data stream module behind DS_HANDLE.
pub struct U3vDataStream {
    pub parent: Weak<U3vDevice>,
    pub core: Arc<DsCore>,
    pub channel_index: u32,
    pub sirm: SirmInfo,
    /// This channel's bulk IN pipe (backend-owned endpoint object).
    pipe: Arc<dyn UsbPipe>,
    receiver: Mutex<Option<JoinHandle<()>>>,
    stop_receiver: Arc<AtomicBool>,
    kill_receiver: Arc<AtomicBool>,
    /// Programmed transfer geometry of a running acquisition.
    geometry: Mutex<Option<TransferGeometry>>,
    pub events: Mutex<HashMap<EventType, Arc<EventModule>>>,
    /// Core buffer id -> boxed BUFFER_HANDLE.
    buffer_handles: Mutex<HashMap<u64, usize>>,
    pub receiver_stats: Arc<Mutex<ReceiverStats>>,
}

/// Buffer module behind BUFFER_HANDLE.
pub struct U3vBuffer {
    pub stream: Weak<U3vDataStream>,
    pub id: u64,
}

/// Event module behind EVENT_HANDLE.
pub struct EventModule {
    pub source: Weak<U3vDataStream>,
    pub event_type: EventType,
    pub queue: Arc<EventQueue>,
}

/// The payload transfer program (§5.2.1.3): "equal sized blocks" +
/// final1 + final2. All values are multiples of the SIRM alignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TransferGeometry {
    pub(crate) max_leader: u32,
    pub(crate) transfer_size: u32,
    pub(crate) transfer_count: u32,
    pub(crate) final1: u32,
    pub(crate) final2: u32,
    pub(crate) max_trailer: u32,
}

/// Read one stream channel's SIRM snapshot (the register-read half of
/// `U3vDataStream::open`, shared with the `client` facade — U3V §5.4.1.1).
pub(crate) fn read_sirm(
    client: &GenCpClient,
    sirm_address: u64,
    channel_index: u32,
    sirm_length: u32,
) -> GentlResult<SirmInfo> {
    let address = sirm_address + channel_index as u64 * u64::from(sirm_length);
    let si_info = client.read_reg(address + sirm::SI_INFO)?;
    let mut payload_b = [0u8; 8];
    client.read_mem(address + sirm::SI_REQUIRED_PAYLOAD_SIZE, &mut payload_b)?;
    let required_payload = u64::from_le_bytes(payload_b);
    let required_leader = client.read_reg(address + sirm::SI_REQUIRED_LEADER_SIZE)?;
    let required_trailer = client.read_reg(address + sirm::SI_REQUIRED_TRAILER_SIZE)?;
    // The two mode registers exist only when the device supports
    // additional payload modes (§5.4.1.1 bit 0).
    let (supported_modes, payload_mode) = if si_info & 1 != 0 {
        (
            client.read_reg(address + sirm::SI_SUPPORTED_PAYLOAD_MODES)?,
            client.read_reg(address + sirm::SI_PAYLOAD_MODE)?,
        )
    } else {
        (sirm::MODE_STANDARD, sirm::MODE_STANDARD)
    };
    Ok(SirmInfo {
        address,
        si_info,
        required_payload,
        required_leader,
        required_trailer,
        supported_modes,
        payload_mode,
    })
}

/// Program the SIRM transfer sizes and raise Stream Enable (§5.4.1.2);
/// verifies the enable latched (SI registers inconsistent is rejected by
/// the device with U3V_STATUS_SI_REGISTERS_INCONSISTENT). Shared by
/// `U3vDataStream::start` and the `client` facade.
pub(crate) fn program_sirm(client: &GenCpClient, sirm: &SirmInfo) -> GentlResult<TransferGeometry> {
    if sirm.payload_mode != sirm::MODE_STANDARD {
        // GenDC container/flow modes are not implemented by this
        // producer; streaming a GenDC-configured channel would
        // mis-deliver payloads.
        return Err(GentlError::NotImplemented(
            "non-standard U3V payload mode (GenDC)",
        ));
    }
    let Some(alignment) = sirm.alignment() else {
        // Malformed device SI Info. The SI size registers are u32, so only
        // 2^0..=2^31 make sense; fail DSStartAcquisition cleanly instead of
        // panicking in debug or wrapping the shift in release.
        return Err(GentlError::Io(format!(
            "device SI Info reports an unusable payload-size alignment (exponent {})",
            sirm.si_info >> 24
        )));
    };
    let geometry = plan_geometry(
        sirm.required_payload,
        sirm.required_leader.max(IMAGE_LEADER_LEN as u32),
        sirm.required_trailer.max(IMAGE_TRAILER_LEN as u32),
        alignment,
    );
    let a = sirm.address;
    // Host programs all sizes first; Stream Enable is the last write and
    // is rejected with U3V_STATUS_SI_REGISTERS_INCONSISTENT when the set
    // is illegal (§5.4.1.2).
    client.write_reg(a + sirm::SI_MAX_LEADER_SIZE, geometry.max_leader)?;
    client.write_reg(a + sirm::SI_PAYLOAD_TRANSFER_SIZE, geometry.transfer_size)?;
    client.write_reg(a + sirm::SI_PAYLOAD_TRANSFER_COUNT, geometry.transfer_count)?;
    client.write_reg(a + sirm::SI_PAYLOAD_FINAL1_SIZE, geometry.final1)?;
    client.write_reg(a + sirm::SI_PAYLOAD_FINAL2_SIZE, geometry.final2)?;
    client.write_reg(a + sirm::SI_MAX_TRAILER_SIZE, geometry.max_trailer)?;
    client.write_reg(a + sirm::SI_CONTROL, sirm::CONTROL_STREAM_ENABLE)?;
    let enabled = client.read_reg(a + sirm::SI_CONTROL)?;
    if enabled & sirm::CONTROL_STREAM_ENABLE == 0 {
        disable_sirm(client, sirm);
        return Err(GentlError::Io(
            "Stream Enable did not latch (SI registers inconsistent?)".into(),
        ));
    }
    Ok(geometry)
}

/// Drop Stream Enable (§5.4.1.2: switching to 0 while active aborts the
/// stream). Best effort — used on every teardown path.
pub(crate) fn disable_sirm(client: &GenCpClient, sirm: &SirmInfo) {
    let _ = client.write_reg(sirm.address + sirm::SI_CONTROL, 0);
}

fn align_up(v: u64, alignment: u64) -> u64 {
    if alignment <= 1 {
        v
    } else {
        v.div_ceil(alignment) * alignment
    }
}

/// Program the payload transfer sizes for a required payload (§5.2.1.3
/// Figure 5-2): total = required aligned up; TS = min(512 KiB, total);
/// count = total / TS; final1 = remainder; final2 = 0. All values are
/// multiples of the SIRM alignment. (The spec example additionally
/// assumes a 1 KB/64 KB WinUSB granularity; see docs/00-governance/OPEN-QUESTIONS.md
/// UQ9 — only the alignment rule is normative.)
fn plan_geometry(
    required_payload: u64,
    required_leader: u32,
    required_trailer: u32,
    alignment: u64,
) -> TransferGeometry {
    let total = align_up(required_payload, alignment);
    let ts_cap = align_up(PAYLOAD_TRANSFER, alignment).max(alignment);
    let transfer_size = ts_cap.min(total.max(alignment)).min(u32::MAX as u64) as u32;
    let (transfer_count, final1) = if transfer_size == 0 {
        (0, 0)
    } else {
        (
            (total / transfer_size as u64) as u32,
            (total % transfer_size as u64) as u32,
        )
    };
    TransferGeometry {
        max_leader: align_up(required_leader as u64, alignment).min(u32::MAX as u64) as u32,
        transfer_size,
        transfer_count,
        final1,
        final2: 0,
        max_trailer: align_up(required_trailer as u64, alignment).min(u32::MAX as u64) as u32,
    }
}

impl U3vDataStream {
    /// `DevOpenDataStream`: read the channel's SIRM and snapshot it. Does
    /// not program anything yet (programming happens per acquisition,
    /// R-72cd: the RW* values are captured at Stream Enable).
    pub fn open(device: &Arc<U3vDevice>, channel_index: u32) -> GentlResult<Arc<Self>> {
        let sirm_address = device
            .bootstrap
            .sirm_address
            .ok_or(GentlError::NotAvailable)?; // no streaming interface
        let pipe = device
            .ifaces
            .stream_in
            .get(channel_index as usize)
            .cloned()
            .ok_or(GentlError::InvalidId)?; // channel without an endpoint

        let sirm_info = {
            let c = device
                .client
                .lock()
                .map_err(|_| GentlError::Io("control client lock poisoned".into()))?;
            read_sirm(
                &c,
                sirm_address,
                channel_index,
                device.bootstrap.sirm_length,
            )?
        };
        let core = Arc::new(DsCore::new());
        core.set_expected_payload_size(sirm_info.required_payload as usize);
        Ok(Arc::new(Self {
            parent: Arc::downgrade(device),
            core,
            channel_index,
            sirm: sirm_info,
            pipe,
            receiver: Mutex::new(None),
            stop_receiver: Arc::new(AtomicBool::new(false)),
            kill_receiver: Arc::new(AtomicBool::new(false)),
            geometry: Mutex::new(None),
            events: Mutex::new(HashMap::new()),
            buffer_handles: Mutex::new(HashMap::new()),
            receiver_stats: Arc::new(Mutex::new(ReceiverStats::default())),
        }))
    }

    pub fn is_running(&self) -> bool {
        self.receiver.lock().expect("receiver lock").is_some()
    }

    /// `DSStartAcquisition` transport half: program the SIRM transfer
    /// sizes, raise Stream Enable (§5.4.1.2), start the receiver thread.
    pub fn start(self: &Arc<Self>) -> GentlResult<()> {
        let device = self.parent.upgrade().ok_or(GentlError::InvalidHandle)?;
        if device.access == DeviceAccess::Monitor {
            // SIRM writes are control-channel writes: a monitor control
            // channel must not stream.
            return Err(GentlError::AccessDenied);
        }
        if self.is_running() {
            return Err(GentlError::ResourceInUse);
        }
        // Apply the backend policy before enabling the device, so a policy
        // failure cannot leave SIRM streaming without a receiver.
        self.pipe.set_raw_io()?;
        usbio::drain_stale(&*self.pipe);
        let geometry = {
            let c = device
                .client
                .lock()
                .map_err(|_| GentlError::Io("control client lock poisoned".into()))?;
            program_sirm(&c, &self.sirm)?
        };
        *self.geometry.lock().expect("geometry lock") = Some(geometry);
        self.stop_receiver.store(false, Ordering::SeqCst);
        self.kill_receiver.store(false, Ordering::SeqCst);
        self.pipe.set_stop_flag(self.stop_receiver.clone());

        let pipe = self.pipe.clone();
        let sink = self.core.clone();
        let stop = self.stop_receiver.clone();
        let kill = self.kill_receiver.clone();
        let stats = self.receiver_stats.clone();
        let name = format!("u3v-recv-{}-{}", device.id, self.channel_index);
        // The receiver thread holds a strong device reference: USB handles
        // must outlive the thread even if the consumer closes the device
        // handle first (audit D19: closing the parent must not free
        // handles a live receiver thread is blocked on). It also holds the
        // stream for fatal-exit engine cleanup (audit C16).
        let device = device.clone();
        let me = self.clone();
        ACTIVE_RX_THREADS.fetch_add(1, Ordering::SeqCst);
        let handle = match std::thread::Builder::new().name(name).spawn(move || {
            let _active = ActiveRxGuard;
            receiver_loop(pipe, sink, stop, kill, stats, geometry, me, device)
        }) {
            Ok(handle) => handle,
            Err(e) => {
                ACTIVE_RX_THREADS.fetch_sub(1, Ordering::SeqCst);
                *self.geometry.lock().expect("geometry lock") = None;
                self.pipe.cancel_pending_read();
                if let Some(device) = self.parent.upgrade() {
                    if let Ok(c) = device.client.lock() {
                        disable_sirm(&c, &self.sirm);
                    }
                }
                return Err(GentlError::Io(format!("spawn receiver: {e}")));
            }
        };
        *self.receiver.lock().expect("receiver lock") = Some(handle);
        Ok(())
    }

    /// Receiver-fatal recovery (desync / IO error): best-effort drop
    /// Stream Enable, force the engine to the stopped state and wake all
    /// pending event waiters with an abort, so `DSGetInfo(IS_GRABBING)`
    /// reports reality and consumers do not block forever (audit C16).
    pub fn on_receiver_fatal(self: &Arc<Self>) {
        // Short try_lock on the control client only (never holding other
        // locks): a busy/dead control channel must not wedge the receiver.
        // DSStopAcquisition/close still disable SIRM via stop_sequence.
        if let Some(device) = self.parent.upgrade() {
            if device.access != DeviceAccess::Monitor {
                if let Ok(c) = device.client.try_lock() {
                    disable_sirm(&c, &self.sirm);
                }
            }
        }
        self.core.abort_engine();
        self.pipe.cancel_pending_read();
        if let Ok(events) = self.events.lock() {
            for ev in events.values() {
                ev.queue.abort_all();
            }
        }
    }

    /// `DSStopAcquisition` transport half: drop Stream Enable (§5.4.1.2:
    /// switching to 0 while active aborts the stream) and join the
    /// receiver, gracefully or with kill semantics.
    pub fn stop(&self, kill: bool) {
        self.kill_receiver.store(kill, Ordering::SeqCst);
        self.stop_receiver.store(true, Ordering::SeqCst);
        if let Some(h) = self.receiver.lock().expect("receiver lock").take() {
            let _ = h.join();
        }
        // The receiver may have left a timed-out read outstanding; drop it
        // so a later DSStartAcquisition starts from a clean pipe.
        self.pipe.cancel_pending_read();
        *self.geometry.lock().expect("geometry lock") = None;
        if let Some(device) = self.parent.upgrade() {
            if device.access != DeviceAccess::Monitor {
                if let Ok(c) = device.client.lock() {
                    disable_sirm(&c, &self.sirm);
                }
            }
        }
    }

    /// `DSClose` cleanup.
    pub fn close(&self) {
        if self.is_running() {
            self.stop(false);
        }
        for ev in self.events.lock().expect("events lock").values() {
            ev.queue.mark_dead();
        }
        self.core.clear_event_queue();
        let handles: Vec<usize> = self
            .buffer_handles
            .lock()
            .expect("buffer handles lock")
            .values()
            .copied()
            .collect();
        for h in handles {
            unsafe { gentl_core::free_handle(h as *mut core::ffi::c_void) };
        }
        self.buffer_handles
            .lock()
            .expect("buffer handles lock")
            .clear();
    }

    pub fn register_event(
        self: &Arc<Self>,
        event_type: EventType,
    ) -> GentlResult<Arc<EventModule>> {
        let mut map = self.events.lock().expect("events lock");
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

    pub fn unregister_event(&self, event_type: EventType) -> GentlResult<()> {
        let Some(module) = self.events.lock().expect("events lock").remove(&event_type) else {
            return Err(GentlError::NotInitialized);
        };
        module.queue.mark_dead();
        self.core.clear_event_queue();
        self.core.discard_output();
        Ok(())
    }

    pub fn set_buffer_handle(&self, id: u64, handle: *mut core::ffi::c_void) {
        self.buffer_handles
            .lock()
            .expect("buffer handles lock")
            .insert(id, handle as usize);
    }

    pub fn buffer_handle(&self, id: u64) -> Option<*mut core::ffi::c_void> {
        self.buffer_handles
            .lock()
            .expect("buffer handles lock")
            .get(&id)
            .map(|h| *h as *mut core::ffi::c_void)
    }

    pub fn remove_buffer_handle(&self, id: u64) {
        self.buffer_handles
            .lock()
            .expect("buffer handles lock")
            .remove(&id);
    }

    #[cfg(all(test, windows))]
    pub(crate) fn for_test(
        device: &Arc<U3vDevice>,
        pipe: Arc<dyn UsbPipe>,
        required_payload: u64,
    ) -> Arc<Self> {
        let core = Arc::new(DsCore::new());
        core.set_expected_payload_size(required_payload as usize);
        Arc::new(Self {
            parent: Arc::downgrade(device),
            core,
            channel_index: 0,
            sirm: SirmInfo {
                address: 0x10_000,
                si_info: 0,
                required_payload,
                required_leader: IMAGE_LEADER_LEN as u32,
                required_trailer: IMAGE_TRAILER_LEN as u32,
                supported_modes: sirm::MODE_STANDARD,
                payload_mode: sirm::MODE_STANDARD,
            },
            pipe,
            receiver: Mutex::new(None),
            stop_receiver: Arc::new(AtomicBool::new(false)),
            kill_receiver: Arc::new(AtomicBool::new(false)),
            geometry: Mutex::new(None),
            events: Mutex::new(HashMap::new()),
            buffer_handles: Mutex::new(HashMap::new()),
            receiver_stats: Arc::new(Mutex::new(ReceiverStats::default())),
        })
    }
}

/// Reused staging buffers for a receiver run: allocated once outside the
/// block loop and resized only if geometry needs a larger window.
struct BlockBuffers {
    leader: Vec<u8>,
    trailer: Vec<u8>,
    scratch: Vec<u8>,
}

impl BlockBuffers {
    fn new(geometry: &TransferGeometry, mps: u16) -> Self {
        let m = usize::from(mps.max(1));
        Self {
            leader: vec![0u8; Self::leader_len(geometry, mps).max(m)],
            trailer: vec![0u8; Self::trailer_len(geometry, mps).max(m)],
            scratch: vec![
                0u8;
                (usbio::align_request(
                    geometry
                        .transfer_size
                        .max(geometry.final1)
                        .max(geometry.final2)
                        .max(64),
                    mps,
                ) as usize)
                    .max(m)
            ],
        }
    }

    fn leader_len(geometry: &TransferGeometry, mps: u16) -> usize {
        (usbio::align_request(geometry.max_leader, mps) as usize).max(usize::from(mps.max(1)))
    }

    fn trailer_len(geometry: &TransferGeometry, mps: u16) -> usize {
        (usbio::align_request(geometry.max_trailer, mps) as usize).max(usize::from(mps.max(1)))
    }
}

/// Run `f` with a temporary slice into the exclusively reserved GenTL
/// buffer at `target.base + offset` of length `len`. The slice lifetime is
/// bounded by `f`, so it can never be held across a `DsCore` (`sink`) call.
fn with_target_window<R>(
    target: &FrameTarget,
    offset: usize,
    len: usize,
    f: impl FnOnce(&mut [u8]) -> R,
) -> Option<R> {
    let end = offset.checked_add(len)?;
    if end > target.capacity || target.base.is_null() {
        return None;
    }
    // SAFETY: `target` is an exclusive Filling reservation between
    // `begin_frame` and `on_frame`/`abort_frame`; `[offset, end)` is within
    // `capacity`, and the window length passed by the caller is MPS-aligned
    // so RAW_IO piece accumulation fits inside it. `f` only performs USB
    // reads and returns before any `sink` method is called again.
    let slice = unsafe { std::slice::from_raw_parts_mut(target.base.add(offset), len) };
    Some(f(slice))
}

/// The receiver thread body: read one block after another off the bulk
/// IN pipe and hand complete frames to the acquisition engine.
fn receiver_loop(
    pipe: Arc<dyn UsbPipe>,
    sink: Arc<DsCore>,
    stop: Arc<AtomicBool>,
    kill: Arc<AtomicBool>,
    stats: Arc<Mutex<ReceiverStats>>,
    geometry: TransferGeometry,
    stream: Arc<U3vDataStream>,
    _device: Arc<crate::cti::U3vDevice>,
) {
    // SI Required Payload Size: buffer-size fallback for unknown/custom
    // pixel formats (§5.4.1.3). `sirm` outlives the receiver thread (the
    // thread holds `stream`), so a reference is safe here.
    let required_payload = stream.sirm.required_payload;
    let mut state = ReceiverState::default();
    let mut bufs = BlockBuffers::new(&geometry, pipe.max_packet());
    loop {
        if stop.load(Ordering::SeqCst) {
            // Idle stop: no block in flight to finish.
            state.abandon(&sink, kill.load(Ordering::SeqCst));
            break;
        }
        match read_block(
            &*pipe,
            &sink,
            &mut state,
            &stop,
            &geometry,
            required_payload,
            &mut bufs,
        ) {
            BlockOutcome::Completed => {}
            BlockOutcome::Stopped => {
                state.abandon(&sink, kill.load(Ordering::SeqCst));
                break;
            }
            BlockOutcome::Desync(why) => {
                // Without a parseable stream after bounded piece-boundary
                // resync (or on a hard I/O error) the receiver cannot
                // continue safely. The engine must reflect death (C16).
                gentl_core::diag_log!(
                    gentl_core::diag::LogLevel::Error,
                    "u3v-stream",
                    "receiver fatal: {why}"
                );
                state.abandon(&sink, true);
                stream.on_receiver_fatal();
                break;
            }
        }
    }
    *stats.lock().expect("stats lock") = state.stats;
}

enum BlockOutcome {
    Completed,
    Stopped,
    Desync(&'static str),
}

#[derive(Default)]
struct ReceiverState {
    /// Reservation token of the block currently being reassembled; the
    /// engine matches completions by token (several channels of one
    /// DataStream may have frames in flight).
    in_flight: Option<u64>,
    /// Highest block id seen; continuity gaps count lost blocks.
    last_block: Option<u64>,
    /// Last successful leader resync — bounds resync frequency to at most
    /// one per second so persistent misalignment cannot spin the host.
    last_resync: Option<Instant>,
    stats: ReceiverStats,
}

impl ReceiverState {
    fn abandon(&mut self, sink: &Arc<DsCore>, incomplete_to_output: bool) {
        if let Some(token) = self.in_flight.take() {
            sink.abort_frame(token, incomplete_to_output);
        }
    }
}

/// Bounded piece-boundary leader resync limits (§5.2.1.2 / §5.2.2.2: each
/// leader is one USB transfer, terminated by a short packet or ZLP, so
/// piece boundaries are candidate block boundaries).
const RESYNC_MAX_BYTES: u64 = 16 * 1024 * 1024;
const RESYNC_MAX_PIECES: u64 = 64;
const RESYNC_MIN_INTERVAL: Duration = Duration::from_secs(1);

enum LeaderAcquire {
    Image(ImageLeader),
    Done(BlockOutcome),
}

fn non_image_drain(
    pipe: &dyn UsbPipe,
    geometry: &TransferGeometry,
    state: &mut ReceiverState,
    stop: &AtomicBool,
    bufs: &mut BlockBuffers,
) -> BlockOutcome {
    state.stats.unsupported_payload += 1;
    match drain_payload_and_trailer_bufs(pipe, geometry, stop, &mut bufs.scratch, &mut bufs.trailer)
    {
        DrainOutcome::Done => BlockOutcome::Completed,
        DrainOutcome::Stop => BlockOutcome::Stopped,
        DrainOutcome::Desync => {
            state.stats.io_errors += 1;
            BlockOutcome::Desync("drain")
        }
    }
}

fn resync_leader(
    pipe: &dyn UsbPipe,
    sink: &Arc<DsCore>,
    geometry: &TransferGeometry,
    state: &mut ReceiverState,
    stop: &AtomicBool,
    bufs: &mut BlockBuffers,
    first_bad_bytes: u64,
) -> LeaderAcquire {
    state.abandon(sink, true);
    if state
        .last_resync
        .is_some_and(|t| t.elapsed() < RESYNC_MIN_INTERVAL)
    {
        state.stats.malformed_leaders += 1;
        return LeaderAcquire::Done(BlockOutcome::Desync("leader resync rate limited"));
    }
    let leader_cap = BlockBuffers::leader_len(geometry, pipe.max_packet());
    if bufs.leader.len() < leader_cap {
        bufs.leader.resize(leader_cap, 0);
    }
    let mps_usize = usize::from(pipe.max_packet().max(1));
    let mut pieces = 1u64;
    let mut bytes = first_bad_bytes;
    loop {
        if pieces >= RESYNC_MAX_PIECES || bytes > RESYNC_MAX_BYTES {
            gentl_core::diag_log!(
                gentl_core::diag::LogLevel::Warn,
                "u3v-stream",
                "leader resync gave up after {pieces} pieces / {bytes} bytes"
            );
            return LeaderAcquire::Done(BlockOutcome::Desync("leader resync limit exceeded"));
        }
        // Inter-block idle mode: only stop or a hard USB error ends the scan.
        let n = match usbio::read_piece_capped(
            pipe,
            &mut bufs.leader[..leader_cap],
            mps_usize,
            stop,
            false,
        ) {
            Ok(n) => n as usize,
            Err(ReadAbort::Stop) => return LeaderAcquire::Done(BlockOutcome::Stopped),
            Err(ReadAbort::Io(_)) => {
                state.stats.io_errors += 1;
                return LeaderAcquire::Done(BlockOutcome::Desync("leader resync read failed"));
            }
        };
        pieces += 1;
        bytes += n as u64;
        state.stats.malformed_leaders += 1;
        match decode_image_leader(&bufs.leader[..n]) {
            Ok(leader) => {
                state.stats.resyncs += 1;
                state.last_resync = Some(Instant::now());
                gentl_core::diag_log!(
                    gentl_core::diag::LogLevel::Info,
                    "u3v-stream",
                    "resynced to U3VL leader block_id={} after {pieces} candidate pieces",
                    leader.block_id
                );
                return LeaderAcquire::Image(leader);
            }
            Err(LeaderError::UnsupportedPayloadType(_)) => {
                // Also a valid U3VL block boundary: resync back into block
                // framing and drain the non-image payload/trailer.
                state.stats.resyncs += 1;
                state.last_resync = Some(Instant::now());
                return LeaderAcquire::Done(non_image_drain(pipe, geometry, state, stop, bufs));
            }
            Err(_) => continue,
        }
    }
}

fn acquire_leader(
    pipe: &dyn UsbPipe,
    sink: &Arc<DsCore>,
    state: &mut ReceiverState,
    stop: &AtomicBool,
    geometry: &TransferGeometry,
    bufs: &mut BlockBuffers,
) -> LeaderAcquire {
    let leader_cap = BlockBuffers::leader_len(geometry, pipe.max_packet());
    if bufs.leader.len() < leader_cap {
        bufs.leader.resize(leader_cap, 0);
    }
    let mps_usize = usize::from(pipe.max_packet().max(1));
    // Inter-block idle mode: externally-triggered frames may arrive with
    // arbitrarily long gaps and must not trip an idle timeout.
    let n = match usbio::read_piece_capped(
        pipe,
        &mut bufs.leader[..leader_cap],
        mps_usize,
        stop,
        false,
    ) {
        Ok(n) => n as usize,
        Err(ReadAbort::Stop) => return LeaderAcquire::Done(BlockOutcome::Stopped),
        Err(ReadAbort::Io(_)) => {
            state.stats.io_errors += 1;
            return LeaderAcquire::Done(BlockOutcome::Desync("leader read failed"));
        }
    };
    if n > 0 {
        match decode_image_leader(&bufs.leader[..n]) {
            Ok(l) => return LeaderAcquire::Image(l),
            Err(LeaderError::UnsupportedPayloadType(_)) => {
                return LeaderAcquire::Done(non_image_drain(pipe, geometry, state, stop, bufs));
            }
            Err(_) => {}
        }
    }
    state.stats.malformed_leaders += 1;
    resync_leader(pipe, sink, geometry, state, stop, bufs, n as u64)
}

/// Read one data block: leader, payload sequence, trailer (§5.2/§5.5).
fn read_block(
    pipe: &dyn UsbPipe,
    sink: &Arc<DsCore>,
    state: &mut ReceiverState,
    stop: &AtomicBool,
    geometry: &TransferGeometry,
    required_payload: u64,
    bufs: &mut BlockBuffers,
) -> BlockOutcome {
    // -- Leader (single transfer, §5.2.1.2) ------------------------------
    let leader = match acquire_leader(pipe, sink, state, stop, geometry, bufs) {
        LeaderAcquire::Image(l) => l,
        LeaderAcquire::Done(outcome) => return outcome,
    };

    // Block continuity (§5.5.4.3: skipped ids mean discarded blocks).
    if let Some(prev) = state.last_block {
        if leader.block_id > prev + 1 {
            state.stats.blocks_lost += leader.block_id - prev - 1;
        }
    }
    state.last_block = Some(leader.block_id);

    let meta = FrameMeta {
        timestamp: leader.timestamp,
        pixel_format: leader.pixel_format,
        width: leader.size_x,
        height: leader.size_y,
        delivered_height: None,
        offset_x: leader.offset_x,
        offset_y: leader.offset_y,
        padding_x: u32::from(leader.padding_x),
        padding_y: 0,
        payload_bytes: None,
        chunk: None,
    };
    // Expected payload: the leader-derived size when the pixel format is
    // known, else the SIRM-declared SI Required Payload Size (§5.4.1.3).
    let expected = meta.payload_bytes().unwrap_or(required_payload as usize);

    // -- Reserve the output buffer (zero-copy target) ---------------------
    let target: Option<FrameTarget> = match sink.begin_frame(expected) {
        Ok(t) => Some(t),
        Err(FrameError::QueueEmpty) => {
            state.stats.blocks_dropped_no_buffer += 1;
            None
        }
        Err(FrameError::TooSmall) => {
            // Core already delivered the too-small buffer flagged
            // incomplete/data_larger_than_buffer; drain our pipe cleanly.
            state.stats.blocks_dropped_too_small += 1;
            None
        }
        Err(FrameError::NotAcquiring) => {
            state.stats.blocks_dropped_error += 1;
            None
        }
    };
    state.in_flight = target.as_ref().map(|t| t.token);

    // -- Payload sequence (§5.2.1.3) --------------------------------------
    let mps_usize = usize::from(pipe.max_packet().max(1));
    // `received_total` counts every payload byte pulled from the pipe
    // (passed to `frame_progress` so core latches `data_larger_than_buffer`
    // when bytes exceeded buffer capacity); `stored` tracks how many bytes
    // were actually written into the consumer buffer (never overflows).
    let mut received_total: u64 = 0;
    let mut stored: usize = 0;
    let mut short_seen = false;
    let max_piece = geometry
        .transfer_size
        .max(geometry.final1)
        .max(geometry.final2);
    let scratch_cap =
        (usbio::align_request(max_piece.max(64), pipe.max_packet()) as usize).max(mps_usize);
    if bufs.scratch.len() < scratch_cap {
        bufs.scratch.resize(scratch_cap, 0);
    }

    let transfers = std::iter::repeat(geometry.transfer_size)
        .take(geometry.transfer_count as usize)
        .chain([geometry.final1, geometry.final2]);
    for size in transfers {
        if size == 0 {
            continue;
        }
        let size_usize = size as usize;
        let request = usbio::align_request(size, pipe.max_packet()) as usize;

        // Fast path: aligned piece window fits fully inside the remaining
        // GenTL buffer capacity and no earlier short/ZLP occurred — read
        // straight into the reserved buffer with zero intermediate memcpy.
        if !short_seen {
            if let Some(t) = target.as_ref() {
                if t.capacity - stored >= request {
                    let r = with_target_window(t, stored, request, |win| {
                        usbio::read_piece_exact(pipe, win, size_usize, mps_usize, stop, true)
                    });
                    let (n, terminated) = match r {
                        Some(Ok((n, terminated))) => (n, terminated),
                        Some(Err(ReadAbort::Stop)) => return BlockOutcome::Stopped,
                        None | Some(Err(ReadAbort::Io(_))) => {
                            state.stats.io_errors += 1;
                            state.abandon(sink, false);
                            return BlockOutcome::Desync("payload read failed");
                        }
                    };
                    // Borrow of target window ended inside with_target_window
                    // before touching sink/frame_progress.
                    let n = u64::from(n);
                    state.stats.transfers += 1;
                    state.stats.payload_bytes += n;
                    stored += n as usize;
                    received_total += n;
                    if terminated || n < u64::from(size) {
                        short_seen = true;
                    }
                    if let Some(token) = state.in_flight {
                        let filled = usize::try_from(received_total).unwrap_or(usize::MAX);
                        sink.frame_progress(token, filled, Some(meta));
                    }
                    continue;
                }
            }
        }

        // Fallback / drain path: read into reused scratch; copy into the
        // consumer buffer only up to remaining capacity (after a short/ZLP
        // terminator the remaining planned pieces are still read to drain
        // the block per R-127sr, and their bytes land in scratch only).
        if bufs.scratch.len() < request {
            bufs.scratch.resize(request, 0);
        }
        let (n, terminated) = match usbio::read_piece_exact(
            pipe,
            &mut bufs.scratch[..request],
            size_usize,
            mps_usize,
            stop,
            true,
        ) {
            Ok((n, terminated)) => (u64::from(n), terminated),
            Err(ReadAbort::Stop) => return BlockOutcome::Stopped,
            Err(ReadAbort::Io(_)) => {
                state.stats.io_errors += 1;
                state.abandon(sink, false);
                return BlockOutcome::Desync("payload read failed");
            }
        };
        state.stats.transfers += 1;
        if !short_seen {
            if let Some(t) = target.as_ref() {
                let take = (n as usize).min(t.capacity.saturating_sub(stored));
                if take > 0 {
                    // SAFETY: exclusive Filling reservation; `stored` and
                    // `take` are bounded by `t.capacity` so the copy never
                    // writes past the consumer buffer.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            bufs.scratch.as_ptr(),
                            t.base.add(stored),
                            take,
                        );
                    }
                    stored += take;
                    state.stats.payload_bytes += take as u64;
                }
            }
            if terminated || n < u64::from(size) {
                short_seen = true;
            }
        }
        received_total += n;
        if let Some(token) = state.in_flight {
            // Post-short drained bytes (short_seen) are not image bytes
            // (R-127sr); report only stored bytes so they never latch a
            // spurious overflow. Overflow before the short packet was
            // already reported on the piece that exceeded capacity.
            let progress_bytes = if short_seen {
                stored as u64
            } else {
                received_total
            };
            let filled = usize::try_from(progress_bytes).unwrap_or(usize::MAX);
            sink.frame_progress(token, filled, Some(meta));
        }
    }

    // -- Trailer (single transfer, §5.2.1.4) -------------------------------
    let trailer_cap = BlockBuffers::trailer_len(geometry, pipe.max_packet());
    if bufs.trailer.len() < trailer_cap {
        bufs.trailer.resize(trailer_cap, 0);
    }
    let n = match usbio::read_piece_capped(
        pipe,
        &mut bufs.trailer[..trailer_cap],
        mps_usize,
        stop,
        true,
    ) {
        Ok(n) => n as usize,
        Err(ReadAbort::Stop) => return BlockOutcome::Stopped,
        Err(ReadAbort::Io(_)) => {
            state.stats.io_errors += 1;
            state.abandon(sink, false);
            return BlockOutcome::Desync("trailer read failed");
        }
    };
    state.stats.transfers += 1;
    let trailer = match decode_image_trailer(&bufs.trailer[..n]) {
        Ok(t) => t,
        Err(TrailerError::BadMagic) => {
            state.abandon(sink, false);
            state.stats.malformed_trailers += 1;
            return BlockOutcome::Desync("trailer magic");
        }
        Err(TrailerError::TooShort) | Err(TrailerError::BadSize) => {
            state.abandon(sink, false);
            state.stats.malformed_trailers += 1;
            return BlockOutcome::Desync("trailer size");
        }
    };
    if trailer.block_id != leader.block_id {
        state.stats.trailer_mismatch += 1;
        state.abandon(sink, false);
        return BlockOutcome::Desync("trailer block id");
    }
    state.stats.blocks_completed += 1;

    match trailer.status {
        packets::GENCP_SUCCESS => {}
        packets::U3V_STATUS_DATA_DISCARDED => {
            state.stats.status_data_discarded += 1;
            state.abandon(sink, false);
            state.stats.blocks_dropped_error += 1;
            return BlockOutcome::Completed;
        }
        packets::U3V_STATUS_DATA_OVERRUN => {
            state.stats.status_data_overrun += 1;
            state.abandon(sink, false);
            state.stats.blocks_dropped_error += 1;
            return BlockOutcome::Completed;
        }
        _ => {
            state.stats.status_other += 1;
            state.abandon(sink, false);
            state.stats.blocks_dropped_error += 1;
            return BlockOutcome::Completed;
        }
    }

    // Variable frame size: trailer size_y is actual rows (CR-86st).
    let image_meta = FrameMeta {
        delivered_height: Some(trailer.size_y.min(meta.height)),
        ..meta
    };
    let written_bound = usize::try_from(received_total).unwrap_or(usize::MAX);
    // Extended chunk (§5.5.5.2/§5.5.6/CR-91st): chunk region bounded by
    // valid_payload_size and bytes actually received.
    let chunk = if leader.is_extended_chunk() {
        extended_chunk_region(
            image_meta.payload_bytes().unwrap_or(0),
            trailer.valid_payload_size,
            written_bound,
            trailer.chunk_layout_id,
        )
    } else {
        None
    };
    // R-70st: valid_payload_size excludes transfer padding; SIZE_FILLED is
    // min(received, valid_payload_size). `core::ds::on_frame` uses
    // max(meta.payload_bytes, inflight.filled) once `frame_progress` ran,
    // so record a final progress of exactly `filled_valid` before
    // `on_frame`; any earlier overflow (> capacity) stays latched in
    // `inflight.overflow` and still raises DATA_LARGER_THAN_BUFFER.
    let filled_valid_u64 = received_total.min(trailer.valid_payload_size);
    let filled_valid = usize::try_from(filled_valid_u64).unwrap_or(usize::MAX);
    let meta = FrameMeta {
        payload_bytes: Some(filled_valid),
        chunk,
        ..image_meta
    };
    if let Some(t) = target.as_ref() {
        sink.frame_progress(t.token, filled_valid, Some(meta));
        if sink.on_frame(t.token, leader.block_id, meta, &[]).is_some() {
            state.stats.blocks_delivered += 1;
        }
    }
    state.in_flight = None;
    BlockOutcome::Completed
}

pub(crate) enum DrainOutcome {
    Done,
    Stop,
    Desync,
}

/// Consume the rest of a block whose payload type we do not deliver:
/// payload transfers per the programmed geometry, then the trailer.
/// Uses MPS-aligned piece readers (`read_piece_exact` / `read_piece_capped`)
/// so non-image blocks of multiple MPS pieces are fully drained and do not
/// leave stray payload bytes in front of the next leader. Shared by the
/// zero-copy receiver and the `client` facade's block reader.
pub(crate) fn drain_payload_and_trailer(
    pipe: &dyn UsbPipe,
    geometry: &TransferGeometry,
    stop: &AtomicBool,
) -> DrainOutcome {
    let mps = pipe.max_packet();
    let mut scratch = vec![
        0u8;
        (usbio::align_request(
            geometry
                .transfer_size
                .max(geometry.final1)
                .max(geometry.final2)
                .max(64),
            mps,
        ) as usize)
            .max(usize::from(mps.max(1)))
    ];
    let mut trailer = vec![0u8; BlockBuffers::trailer_len(geometry, mps)];
    drain_payload_and_trailer_bufs(pipe, geometry, stop, &mut scratch, &mut trailer)
}

fn drain_payload_and_trailer_bufs(
    pipe: &dyn UsbPipe,
    geometry: &TransferGeometry,
    stop: &AtomicBool,
    scratch: &mut Vec<u8>,
    trailer_buf: &mut Vec<u8>,
) -> DrainOutcome {
    let mps_usize = usize::from(pipe.max_packet().max(1));
    let transfers = std::iter::repeat(geometry.transfer_size)
        .take(geometry.transfer_count as usize)
        .chain([geometry.final1, geometry.final2]);
    for size in transfers {
        if size == 0 {
            continue;
        }
        let request = usbio::align_request(size, pipe.max_packet()) as usize;
        if scratch.len() < request {
            scratch.resize(request, 0);
        }
        match usbio::read_piece_exact(
            pipe,
            &mut scratch[..request],
            size as usize,
            mps_usize,
            stop,
            true,
        ) {
            Ok(_) => {}
            Err(ReadAbort::Stop) => return DrainOutcome::Stop,
            Err(ReadAbort::Io(_)) => return DrainOutcome::Desync,
        }
    }
    let trailer_len = BlockBuffers::trailer_len(geometry, pipe.max_packet());
    if trailer_buf.len() < trailer_len {
        trailer_buf.resize(trailer_len, 0);
    }
    match usbio::read_piece_capped(pipe, &mut trailer_buf[..trailer_len], mps_usize, stop, true) {
        Ok(_) => DrainOutcome::Done,
        Err(ReadAbort::Stop) => DrainOutcome::Stop,
        Err(ReadAbort::Io(_)) => DrainOutcome::Desync,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry_aligned_and_bounded() {
        let g = plan_geometry(PAYLOAD_TRANSFER + 64_536, 52, 32, 1);
        assert_eq!(g.max_leader, 52);
        assert_eq!(g.max_trailer, 32);
        // One full transfer plus the remaining tail.
        assert_eq!(u64::from(g.transfer_size), PAYLOAD_TRANSFER);
        assert_eq!(g.transfer_count, 1);
        assert_eq!(g.final1, 64_536);
        assert_eq!(g.final2, 0);

        let g = plan_geometry(3 << 20, 52, 32, 1);
        assert_eq!(u64::from(g.transfer_size), PAYLOAD_TRANSFER);
        assert_eq!(g.transfer_count, 6);
        assert_eq!(g.final1, 0);

        // Alignment 4: every programmed value is a multiple of 4.
        let g = plan_geometry(1000, 52, 32, 4);
        assert_eq!(g.transfer_size % 4, 0);
        assert_eq!(g.final1 % 4, 0);
        assert_eq!(g.max_leader % 4, 0);
        assert_eq!(g.max_trailer % 4, 0);
        let total =
            g.transfer_size as u64 * g.transfer_count as u64 + g.final1 as u64 + g.final2 as u64;
        assert!(total >= 1000);

        // Alignment larger than the 512 KiB cap: TS falls back to the
        // alignment itself.
        let g = plan_geometry(1 << 22, 64, 32, 1 << 22);
        assert_eq!(g.transfer_size as u64, 1 << 22);
        assert_eq!(g.transfer_count, 1);
        assert_eq!(g.final1, 0);
    }

    #[test]
    fn alignment_from_si_info() {
        let s = SirmInfo {
            address: 0,
            si_info: 2 << 24,
            required_payload: 0,
            required_leader: 0,
            required_trailer: 0,
            supported_modes: 1,
            payload_mode: 1,
        };
        assert_eq!(s.alignment(), Some(4));
        assert!(!s.additional_modes());

        // Exponents >= 32 cannot be honored: the SI size registers are
        // u32. Exponent 64 is the historical shift-overflow case (debug
        // panic / release wrap); 63 is representable but useless.
        let with_exponent = |exponent: u32| SirmInfo {
            si_info: exponent << 24,
            ..s.clone()
        };
        assert_eq!(with_exponent(31).alignment(), Some(1 << 31));
        assert_eq!(with_exponent(32).alignment(), None);
        assert_eq!(with_exponent(63).alignment(), None);
        assert_eq!(with_exponent(64).alignment(), None);
        assert_eq!(with_exponent(255).alignment(), None);
    }

    /// A device reporting an unusable SI-INFO alignment must be rejected by
    /// `program_sirm` before any register is written (review 2026-11-26).
    #[test]
    fn program_sirm_rejects_unusable_alignment() {
        let client = GenCpClient::new(
            crate::usbio::mock::pipe(&[], 1024),
            crate::usbio::mock::pipe(&[], 1024),
        );
        let sirm = SirmInfo {
            address: 0x30000,
            si_info: 64 << 24,
            required_payload: 1,
            required_leader: 52,
            required_trailer: 32,
            supported_modes: 1,
            payload_mode: 1,
        };
        let err = program_sirm(&client, &sirm).expect_err("unusable alignment");
        assert!(
            matches!(err, GentlError::Io(ref msg) if msg.contains("alignment")),
            "unexpected error: {err:?}"
        );
    }

    /// U3V extended chunk (§5.5.5.2): the image is the first chunk, so its
    /// padded data plus 8-byte tag separates the image from the additional
    /// chunk block that GenTL reports as the chunk region.
    #[test]
    fn extended_chunk_region_starts_after_the_image_chunk_tag() {
        // 640x480 Mono8 = 307200 bytes (already 4-byte aligned).
        let region = extended_chunk_region(307_200, 307_216, 307_216, 9).expect("chunk region");
        assert_eq!(region.offset, 307_208);
        assert_eq!(region.len, 8);
        assert_eq!(region.layout_id, 9);

        // Unaligned image bytes are padded to 4 before the tag (§5.5.6).
        let region = extended_chunk_region(307_201, 307_216, 307_216, 0).expect("padded");
        assert_eq!(region.offset, 307_212);

        // No chunk block when valid_payload_size stops at the image tag.
        assert_eq!(extended_chunk_region(307_200, 307_208, 307_208, 1), None);
        // Truncated transfer: the region is bounded by the bytes actually
        // copied into the buffer.
        let region = extended_chunk_region(100, 200, 150, 1).expect("bounded");
        assert_eq!(region.offset, 108);
        assert_eq!(region.len, 42);
    }

    /// The recorded region is exactly what the GenTL chunk API parses
    /// (little-endian tags decoded from the end, §5.5.6 / CR-91st).
    #[test]
    fn chunk_region_parses_into_chunk_spans() {
        let region = extended_chunk_region(8, 32, 32, 3).expect("chunk region");
        let mut payload = vec![0u8; 32];
        let mut block = Vec::new();
        block.extend_from_slice(&[0xAB; 8]); // chunk data
        block.extend_from_slice(&2u32.to_le_bytes()); // chunk ID
        block.extend_from_slice(&8u32.to_le_bytes()); // data length
        payload[region.offset..region.offset + block.len()].copy_from_slice(&block);

        let chunks = gentl_core::chunk::parse_chunks(
            &payload[region.offset..region.offset + region.len],
            false,
        )
        .expect("chunk tags");
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].id, 2);
        assert_eq!(chunks[0].len, 8);
        assert_eq!(chunks[0].offset, 0);
    }

    /// A fully scripted extended-chunk block through the real receiver:
    /// leader with the extended-chunk bit, image payload + image-chunk tag +
    /// one metadata chunk, and the 36-byte extended trailer. The delivered
    /// frame must carry the chunk region and its tags must parse into the
    /// GenTL chunk layout (§5.5.5.2/§5.5.6).
    #[test]
    fn extended_chunk_block_delivers_a_parseable_chunk_region() {
        use crate::packets::{
            encode_image_leader, encode_image_trailer_extended, ImageLeader, GENCP_SUCCESS,
            PAYLOAD_TYPE_EXTENDED_CHUNK_BIT,
        };
        use crate::usbio::UsbPipe;
        use std::collections::VecDeque;
        use std::io::Cursor;
        use std::sync::Mutex;

        /// Bulk-IN pipe fed from a byte cursor, one scripted transfer size
        /// per read (the USB2 host controller boundary the receiver sees).
        struct ScriptedPipe {
            data: Mutex<Cursor<Vec<u8>>>,
            script: Mutex<VecDeque<usize>>,
        }

        impl UsbPipe for ScriptedPipe {
            fn read_bulk(&self, buf: &mut [u8], _timeout: std::time::Duration) -> GentlResult<u32> {
                let Some(want) = self.script.lock().expect("script").pop_front() else {
                    return Err(GentlError::Timeout);
                };
                let want = want.min(buf.len());
                let mut data = self.data.lock().expect("data");
                let pos = data.position() as usize;
                let bytes = data.get_ref();
                buf[..want].copy_from_slice(&bytes[pos..pos + want]);
                data.set_position((pos + want) as u64);
                Ok(want as u32)
            }
            fn write_bulk(&self, _buf: &[u8], _timeout: std::time::Duration) -> GentlResult<()> {
                Ok(())
            }
            fn flush(&self) {}
            fn set_raw_io(&self) -> GentlResult<()> {
                Ok(())
            }
            fn max_packet(&self) -> u16 {
                512
            }
        }

        const MPS: usize = 512;
        const BLOCK_ID: u64 = 1;
        let mut payload = Vec::new();
        payload.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]); // 2x2 Mono8 image
        payload.extend_from_slice(&1u32.to_le_bytes()); // image chunk ID
        payload.extend_from_slice(&4u32.to_le_bytes()); // image chunk length
        payload.extend_from_slice(&[0xAA; 8]); // metadata chunk data
        payload.extend_from_slice(&0x1000u32.to_le_bytes()); // chunk ID
        payload.extend_from_slice(&8u32.to_le_bytes()); // chunk data length
        let valid = payload.len() as u64;

        let leader = encode_image_leader(&ImageLeader {
            leader_size: crate::packets::IMAGE_LEADER_LEN as u16,
            block_id: BLOCK_ID,
            payload_type: crate::packets::PAYLOAD_TYPE_IMAGE | PAYLOAD_TYPE_EXTENDED_CHUNK_BIT,
            timestamp: 42,
            pixel_format: 0x0108_0001, // Mono8
            size_x: 2,
            size_y: 2,
            offset_x: 0,
            offset_y: 0,
            padding_x: 0,
        });
        let trailer = encode_image_trailer_extended(BLOCK_ID, GENCP_SUCCESS, valid, 2, 0x1234);

        let mut stream = Vec::new();
        stream.extend_from_slice(&leader);
        stream.resize(MPS, 0); // leader piece: one full MPS transfer
        stream.extend_from_slice(&payload); // payload piece: short transfer
        let trailer_at = stream.len();
        stream.extend_from_slice(&trailer);
        stream.resize(trailer_at + MPS, 0); // trailer piece: one full MPS transfer

        let pipe = ScriptedPipe {
            data: Mutex::new(Cursor::new(stream)),
            script: Mutex::new(VecDeque::from([MPS, payload.len(), MPS])),
        };
        let geometry = TransferGeometry {
            transfer_size: MPS as u32,
            transfer_count: 0,
            final1: payload.len() as u32,
            final2: 0,
            max_leader: crate::packets::IMAGE_LEADER_LEN as u32,
            max_trailer: crate::packets::IMAGE_EXTENDED_CHUNK_TRAILER_LEN as u32,
        };
        let core = Arc::new(DsCore::new());
        let id = core
            .announce_owned(64, std::ptr::null_mut())
            .expect("announce");
        core.queue_buffer(id).expect("queue");
        core.start_acquisition(1).expect("start");
        let stop = AtomicBool::new(false);
        let mut state = ReceiverState::default();
        let mut bufs = BlockBuffers::new(&geometry, pipe.max_packet());
        let outcome = read_block(&pipe, &core, &mut state, &stop, &geometry, 0, &mut bufs);
        assert!(matches!(outcome, BlockOutcome::Completed));

        let (meta, filled, base) = core
            .with_buffer(id, |b| (b.meta, b.filled_size, b.base_ptr() as *const u8))
            .expect("buffer");
        let meta = meta.expect("delivered meta");
        assert_eq!(filled, payload.len());
        assert_eq!(
            meta.chunk,
            Some(gentl_core::ds::ChunkRegion {
                offset: 12,
                len: 16,
                layout_id: 0x1234,
            })
        );
        // SAFETY: the buffer is 64 bytes, the region lies inside it.
        let block = unsafe { std::slice::from_raw_parts(base.add(12), 16) };
        let chunks = gentl_core::chunk::parse_chunks(block, false).expect("chunk tags");
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].id, 0x1000);
        assert_eq!(chunks[0].len, 8);
        // GenTL reports offsets relative to the buffer base (offset 12+0).
        assert_eq!(chunks[0].offset, 0);
    }

    mod stream_pipe_tests {
        use super::*;
        use crate::packets::{
            encode_image_leader, encode_image_trailer, ImageLeader, GENCP_SUCCESS,
            PAYLOAD_TYPE_IMAGE,
        };
        use crate::usbio::mock::{MockStep, ScriptPipe};

        const MPS: u16 = 512;
        const MONO8: u32 = gentl_core::pixfmt::PFNC_MONO8;

        fn geom(ts: u32, count: u32, f1: u32) -> TransferGeometry {
            TransferGeometry {
                max_leader: IMAGE_LEADER_LEN as u32,
                transfer_size: ts,
                transfer_count: count,
                final1: f1,
                final2: 0,
                max_trailer: IMAGE_TRAILER_LEN as u32,
            }
        }

        fn leader(block_id: u64, payload_type: u16, pf: u32, w: u32, h: u32) -> Vec<u8> {
            encode_image_leader(&ImageLeader {
                leader_size: IMAGE_LEADER_LEN as u16,
                block_id,
                payload_type,
                timestamp: 1000 + block_id,
                pixel_format: pf,
                size_x: w,
                size_y: h,
                offset_x: 0,
                offset_y: 0,
                padding_x: 0,
            })
            .to_vec()
        }

        fn trailer(block_id: u64, valid: u64, size_y: u32) -> Vec<u8> {
            encode_image_trailer(block_id, GENCP_SUCCESS, valid, size_y).to_vec()
        }

        fn pattern(n: usize, seed: u8) -> Vec<u8> {
            (0..n)
                .map(|i| ((i * 37) as u8).wrapping_add(seed))
                .collect()
        }

        fn running_core(buf_sizes: &[usize]) -> (Arc<DsCore>, Vec<u64>) {
            let core = Arc::new(DsCore::new());
            let mut ids = Vec::new();
            for &sz in buf_sizes {
                let id = core
                    .announce_owned(sz, std::ptr::null_mut())
                    .expect("announce");
                core.queue_buffer(id).expect("queue");
                ids.push(id);
            }
            core.start_acquisition(100).expect("start");
            (core, ids)
        }

        #[test]
        fn direct_write_multi_piece_matches_pixels_and_size_filled() {
            let p = pattern(2048, 7);
            let steps = vec![
                MockStep::Bytes(leader(5, PAYLOAD_TYPE_IMAGE, MONO8, 32, 64)),
                // Piece 1 (1024) split into two full-MPS transactions.
                MockStep::Bytes(p[..512].to_vec()),
                MockStep::Bytes(p[512..1024].to_vec()),
                // Piece 2 (1024) in one transfer.
                MockStep::Bytes(p[1024..].to_vec()),
                MockStep::Bytes(trailer(5, 2048, 64)),
            ];
            let pipe = ScriptPipe::new(MPS, steps);
            let (core, ids) = running_core(&[2048]);
            let mut state = ReceiverState::default();
            let stop = AtomicBool::new(false);
            let mut bufs = BlockBuffers::new(&geom(1024, 1, 1024), MPS);
            let out = read_block(
                &pipe,
                &core,
                &mut state,
                &stop,
                &geom(1024, 1, 1024),
                2048,
                &mut bufs,
            );
            assert!(matches!(out, BlockOutcome::Completed));
            let (filled, incomplete, larger, block_id, meta, bytes) = core
                .with_buffer(ids[0], |b| {
                    // SAFETY: b.size() bytes owned by buffer.
                    let data = unsafe {
                        std::slice::from_raw_parts(b.base_ptr() as *const u8, b.size()).to_vec()
                    };
                    (
                        b.filled_size,
                        b.incomplete,
                        b.data_larger_than_buffer(),
                        b.block_id,
                        b.meta.unwrap(),
                        data,
                    )
                })
                .expect("buffer");
            assert_eq!(filled, 2048);
            assert!(!incomplete);
            assert!(!larger);
            assert_eq!(block_id, 5);
            assert_eq!(meta.delivered_height, Some(64));
            assert_eq!(&bytes[..2048], &p[..]);
            assert_eq!(state.stats.blocks_delivered, 1);
        }

        #[test]
        fn trailer_valid_size_bounds_filled_and_variable_height() {
            // Case 1: device sent 2048 bytes, trailer valid_payload_size=1900.
            let p = pattern(2048, 11);
            let pipe = ScriptPipe::new(
                MPS,
                vec![
                    MockStep::Bytes(leader(1, PAYLOAD_TYPE_IMAGE, MONO8, 32, 64)),
                    MockStep::Bytes(p[..1024].to_vec()),
                    MockStep::Bytes(p[1024..].to_vec()),
                    MockStep::Bytes(trailer(1, 1900, 64)),
                ],
            );
            let (core, ids) = running_core(&[4096]);
            let mut state = ReceiverState::default();
            let mut bufs = BlockBuffers::new(&geom(1024, 1, 1024), MPS);
            assert!(matches!(
                read_block(
                    &pipe,
                    &core,
                    &mut state,
                    &AtomicBool::new(false),
                    &geom(1024, 1, 1024),
                    2048,
                    &mut bufs
                ),
                BlockOutcome::Completed
            ));
            assert_eq!(
                core.with_buffer(ids[0], |b| b.filled_size),
                Some(1900),
                "SIZE_FILLED == min(received, valid_payload_size)"
            );

            // Case 2: short second piece (200 bytes, non-MPS) + variable height.
            let pipe2 = ScriptPipe::new(
                MPS,
                vec![
                    MockStep::Bytes(leader(2, PAYLOAD_TYPE_IMAGE, MONO8, 32, 64)),
                    MockStep::Bytes(p[..1024].to_vec()),
                    MockStep::Bytes(p[1024..1224].to_vec()),
                    // Extra planned piece data after short should be drained;
                    // here sequence ended so trailer follows directly.
                    MockStep::Bytes(trailer(2, 1224, 20)),
                ],
            );
            let (core2, ids2) = running_core(&[4096]);
            let mut state2 = ReceiverState::default();
            let mut bufs2 = BlockBuffers::new(&geom(1024, 1, 1024), MPS);
            assert!(matches!(
                read_block(
                    &pipe2,
                    &core2,
                    &mut state2,
                    &AtomicBool::new(false),
                    &geom(1024, 1, 1024),
                    2048,
                    &mut bufs2
                ),
                BlockOutcome::Completed
            ));
            let (filled, dh, incomplete) = core2
                .with_buffer(ids2[0], |b| {
                    (
                        b.filled_size,
                        b.meta.unwrap().delivered_height,
                        b.incomplete,
                    )
                })
                .unwrap();
            assert_eq!(filled, 1224);
            assert_eq!(dh, Some(20));
            assert!(!incomplete);
        }

        #[test]
        fn oversized_frame_flags_larger_and_never_crosses_capacity() {
            let payload = pattern(2048, 23);
            let pipe = ScriptPipe::new(
                MPS,
                vec![
                    MockStep::Bytes(leader(3, PAYLOAD_TYPE_IMAGE, 0xFFFF_0001, 64, 16)),
                    MockStep::Bytes(payload[..1024].to_vec()),
                    MockStep::Bytes(payload[1024..].to_vec()),
                    MockStep::Bytes(trailer(3, 2048, 16)),
                ],
            );
            let core = Arc::new(DsCore::new());
            let mut backing = vec![0x5Au8; 1024 + 64];
            let id = core
                .announce_external(backing.as_mut_ptr().cast(), 1024, std::ptr::null_mut())
                .expect("announce external");
            core.queue_buffer(id).unwrap();
            core.start_acquisition(10).unwrap();
            // Unknown PFNC -> expected falls back to required_payload=1024,
            // while device actually sends 2048 bytes (2 planned pieces).
            let mut state = ReceiverState::default();
            let mut bufs = BlockBuffers::new(&geom(1024, 1, 1024), MPS);
            assert!(matches!(
                read_block(
                    &pipe,
                    &core,
                    &mut state,
                    &AtomicBool::new(false),
                    &geom(1024, 1, 1024),
                    1024,
                    &mut bufs
                ),
                BlockOutcome::Completed
            ));
            core.with_buffer(id, |b| {
                assert_eq!(b.filled_size, 1024);
                assert!(b.data_larger_than_buffer());
                assert!(b.incomplete);
            });
            assert_eq!(&backing[..1024], &payload[..1024]);
            assert!(
                backing[1024..].iter().all(|&b| b == 0x5A),
                "canary bytes past capacity untouched"
            );
        }

        #[test]
        fn too_small_head_buffer_drained_then_next_large_buffer_ok() {
            let p1 = pattern(1024, 3);
            let p2 = pattern(1024, 0x77);
            let pipe = ScriptPipe::new(
                MPS,
                vec![
                    MockStep::Bytes(leader(10, PAYLOAD_TYPE_IMAGE, MONO8, 32, 32)),
                    MockStep::Bytes(p1[..512].to_vec()),
                    MockStep::Bytes(p1[512..].to_vec()),
                    MockStep::Bytes(trailer(10, 1024, 32)),
                    MockStep::Bytes(leader(11, PAYLOAD_TYPE_IMAGE, MONO8, 32, 32)),
                    MockStep::Bytes(p2.clone()),
                    MockStep::Bytes(trailer(11, 1024, 32)),
                ],
            );
            let (core, ids) = running_core(&[256, 1024]);
            let mut state = ReceiverState::default();
            let g = geom(1024, 1, 0);
            let mut bufs = BlockBuffers::new(&g, MPS);
            let stop = AtomicBool::new(false);
            assert!(matches!(
                read_block(&pipe, &core, &mut state, &stop, &g, 1024, &mut bufs),
                BlockOutcome::Completed
            ));
            assert!(matches!(
                read_block(&pipe, &core, &mut state, &stop, &g, 1024, &mut bufs),
                BlockOutcome::Completed
            ));
            core.with_buffer(ids[0], |b| {
                assert_eq!(b.filled_size, 0);
                assert!(b.incomplete);
                assert!(b.data_larger_than_buffer());
            });
            core.with_buffer(ids[1], |b| {
                assert_eq!(b.filled_size, 1024);
                assert!(!b.incomplete);
                // SAFETY: filled_size <= b.size().
                let got = unsafe { std::slice::from_raw_parts(b.base_ptr() as *const u8, 1024) };
                assert_eq!(got, &p2[..]);
            });
            assert_eq!(state.stats.blocks_dropped_too_small, 1);
            assert_eq!(state.stats.blocks_delivered, 1);
        }

        #[test]
        fn unsupported_payload_drain_keeps_next_image_in_sync() {
            let p_non = pattern(1024, 0x11);
            let p_img = pattern(1024, 0x42);
            let pipe = ScriptPipe::new(
                MPS,
                vec![
                    MockStep::Bytes(leader(20, 0x4000, 0, 32, 32)),
                    // Device splits the single planned 1024-byte payload
                    // transfer into two 512-byte transactions.
                    MockStep::Bytes(p_non[..512].to_vec()),
                    MockStep::Bytes(p_non[512..].to_vec()),
                    MockStep::Bytes(trailer(20, 1024, 32)),
                    MockStep::Bytes(leader(21, PAYLOAD_TYPE_IMAGE, MONO8, 32, 32)),
                    MockStep::Bytes(p_img.clone()),
                    MockStep::Bytes(trailer(21, 1024, 32)),
                ],
            );
            let (core, ids) = running_core(&[1024]);
            let mut state = ReceiverState::default();
            let g = geom(1024, 1, 0);
            let mut bufs = BlockBuffers::new(&g, MPS);
            let stop = AtomicBool::new(false);
            assert!(matches!(
                read_block(&pipe, &core, &mut state, &stop, &g, 1024, &mut bufs),
                BlockOutcome::Completed
            ));
            assert_eq!(state.stats.unsupported_payload, 1);
            assert_eq!(state.stats.blocks_delivered, 0);
            assert!(matches!(
                read_block(&pipe, &core, &mut state, &stop, &g, 1024, &mut bufs),
                BlockOutcome::Completed
            ));
            core.with_buffer(ids[0], |b| {
                assert_eq!(b.filled_size, 1024);
                let got = unsafe { std::slice::from_raw_parts(b.base_ptr() as *const u8, 1024) };
                assert_eq!(got, &p_img[..]);
            });
            assert_eq!(state.stats.blocks_delivered, 1);
        }

        #[test]
        fn leader_resync_recovers_and_enforces_caps_and_io_errors() {
            let p_img = pattern(512, 0x55);
            // Case A: two bad leader pieces, then a valid image block.
            let pipe = ScriptPipe::new(
                MPS,
                vec![
                    MockStep::Bytes(vec![0xDE; 60]),
                    MockStep::Bytes(vec![0x00; 1024]), // 2 pieces at 512 window
                    MockStep::Bytes(leader(7, PAYLOAD_TYPE_IMAGE, MONO8, 16, 32)),
                    MockStep::Bytes(p_img.clone()),
                    MockStep::Bytes(trailer(7, 512, 32)),
                    // Rate limit: another bad leader < 1 s after success -> Desync.
                    MockStep::Bytes(vec![0xDE; 52]),
                ],
            );
            let (core, ids) = running_core(&[512]);
            let mut state = ReceiverState::default();
            let g = geom(512, 1, 0);
            let mut bufs = BlockBuffers::new(&g, MPS);
            let stop = AtomicBool::new(false);
            assert!(matches!(
                read_block(&pipe, &core, &mut state, &stop, &g, 512, &mut bufs),
                BlockOutcome::Completed
            ));
            assert_eq!(state.stats.resyncs, 1);
            assert!(state.stats.malformed_leaders >= 2);
            core.with_buffer(ids[0], |b| {
                assert_eq!(b.filled_size, 512);
                let got = unsafe { std::slice::from_raw_parts(b.base_ptr() as *const u8, 512) };
                assert_eq!(got, &p_img[..]);
            });
            assert!(matches!(
                read_block(&pipe, &core, &mut state, &stop, &g, 512, &mut bufs),
                BlockOutcome::Desync("leader resync rate limited")
            ));
            assert_eq!(state.stats.resyncs, 1);

            // Case B: continuous bad leader pieces exceed piece cap (64).
            let many_bad: Vec<MockStep> =
                (0..70).map(|_| MockStep::Bytes(vec![0x11; 52])).collect();
            let pipe_b = ScriptPipe::new(MPS, many_bad);
            let (core_b, _) = running_core(&[512]);
            let mut state_b = ReceiverState::default();
            let mut bufs_b = BlockBuffers::new(&g, MPS);
            assert!(matches!(
                read_block(&pipe_b, &core_b, &mut state_b, &stop, &g, 512, &mut bufs_b),
                BlockOutcome::Desync(_)
            ));
            assert_eq!(state_b.stats.resyncs, 0);

            // Case C: hard USB error during resync -> immediate Desync.
            let pipe_c = ScriptPipe::new(
                MPS,
                vec![
                    MockStep::Bytes(vec![0x11; 52]),
                    MockStep::Error("usb disconnect"),
                ],
            );
            let (core_c, _) = running_core(&[512]);
            let mut state_c = ReceiverState::default();
            let mut bufs_c = BlockBuffers::new(&g, MPS);
            assert!(matches!(
                read_block(&pipe_c, &core_c, &mut state_c, &stop, &g, 512, &mut bufs_c),
                BlockOutcome::Desync(_)
            ));
            assert!(state_c.stats.io_errors >= 1);
        }

        #[test]
        fn inter_block_idle_timeouts_wait_for_late_leader() {
            let p = pattern(512, 0x99);
            let mut steps: Vec<MockStep> = (0..40).map(|_| MockStep::Timeout).collect();
            steps.push(MockStep::Bytes(leader(
                42,
                PAYLOAD_TYPE_IMAGE,
                MONO8,
                16,
                32,
            )));
            steps.push(MockStep::Bytes(p.clone()));
            steps.push(MockStep::Bytes(trailer(42, 512, 32)));
            let pipe = ScriptPipe::new(MPS, steps).with_timeout_delay(Duration::from_millis(2));
            let (core, ids) = running_core(&[512]);
            let mut state = ReceiverState::default();
            let g = geom(512, 1, 0);
            let mut bufs = BlockBuffers::new(&g, MPS);
            assert!(matches!(
                read_block(
                    &pipe,
                    &core,
                    &mut state,
                    &AtomicBool::new(false),
                    &g,
                    512,
                    &mut bufs
                ),
                BlockOutcome::Completed
            ));
            assert_eq!(state.stats.blocks_delivered, 1);
            assert_eq!(core.with_buffer(ids[0], |b| b.filled_size), Some(512));
        }

        #[test]
        #[cfg(windows)]
        fn on_receiver_fatal_aborts_all_queues_and_disables_sirm() {
            use crate::usbio::mock::MockGenCp;
            use crate::usbio::UsbPipe;
            use gentl_core::event_queue::WaitResult;
            use gentl_core::types::EVENT_NEW_BUFFER;

            let ctrl = MockGenCp::new();
            let sirm_addr = 0x10_000;
            ctrl.set_reg(sirm_addr + sirm::SI_CONTROL, 1);
            let stream_pipe: Arc<dyn UsbPipe> = Arc::new(ScriptPipe::new(MPS, vec![]));
            let device =
                crate::cti::make_test_device(ctrl.clone(), Some(stream_pipe.clone()), None, None);
            let ds = U3vDataStream::for_test(&device, stream_pipe, 512);
            ds.core.start_acquisition(10).unwrap();
            let ev = ds.register_event(EVENT_NEW_BUFFER).expect("event");
            // A second registered event object to prove abort_all hits all.
            let ev2 = Arc::new(EventModule {
                source: Arc::downgrade(&ds),
                event_type: 999,
                queue: Arc::new(EventQueue::new()),
            });
            ds.events.lock().unwrap().insert(999, ev2.clone());

            // Even when the control client is currently busy, try_lock never
            // blocks and still aborts queues / aborts engine.
            let guard = device.client.lock().unwrap();
            ds.on_receiver_fatal();
            drop(guard);
            assert!(matches!(ev.queue.wait(Duration::ZERO), WaitResult::Killed));
            assert!(matches!(ev2.queue.wait(Duration::ZERO), WaitResult::Killed));
            assert!(!ds.core.is_grabbing());

            // When client lock is free, SI_CONTROL=0 is written best-effort.
            ctrl.set_reg(sirm_addr + sirm::SI_CONTROL, 1);
            ds.on_receiver_fatal();
            assert_eq!(ctrl.reg(sirm_addr + sirm::SI_CONTROL), 0);
            assert!(matches!(ev.queue.wait(Duration::ZERO), WaitResult::Killed));
        }
    }
}
