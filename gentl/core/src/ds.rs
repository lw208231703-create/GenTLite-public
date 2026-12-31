//! Protocol-independent data stream core: the announced buffer pool, the
//! input pool / output queue bookkeeping, the acquisition counting state
//! machine, and the `EVENT_NEW_BUFFER` event queue.
//!
//! Transports feed frames in through [`FrameSink`]; the GenTL boundary
//! (gentl-gige) maps core buffer ids to module handles. Semantics follow
//! GenTL 1.6 §5 (acquisition engine) and §6.3.5 (data stream functions).
//!
//! Buffer lifecycle (all states mutually exclusive, one `Mutex`):
//! `Announced` -> `Queued` (input pool) -> `Filling` (in use by the engine)
//! -> `Filled` (output queue) -> delivered by `EventGetData` back to
//! `Announced`.

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::event_queue::{Entry, EventQueue};
use crate::pixfmt;
use crate::{GentlError, GentlResult};

/// `GENTL_INFINITE` (GenTL.h): acquire until `DSStopAcquisition`.
pub const GENTL_INFINITE: u64 = u64::MAX;

/// Chunk region of a delivered frame, as needed by `DSGetBufferChunkData`
/// (GenTL 1.6 §6.3.5.13) and the chunk buffer information commands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChunkRegion {
    /// Offset of the chunk block inside the announced buffer. The block does
    /// NOT include the image chunk (the image is the buffer payload); it
    /// starts after the image chunk's trailing tag.
    pub offset: usize,
    /// Chunk block length in bytes (tags included, transport padding
    /// excluded).
    pub len: usize,
    /// Chunk layout id from the transport trailer (GigE §25.1 /
    /// U3V §5.5.5.2.3); 0 = the transmitter does not support layout ids.
    pub layout_id: u64,
}

/// Metadata of one completed frame, taken from the transport's frame
/// description (the GVSP image leader for GigE Vision).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameMeta {
    pub timestamp: u64,
    pub pixel_format: u32,
    pub width: u32,
    /// Configured/maximum image height (leader size_y).
    pub height: u32,
    /// Actual delivered rows for variable-frame-size sources; None means
    /// `height`.
    pub delivered_height: Option<u32>,
    pub offset_x: u32,
    pub offset_y: u32,
    pub padding_x: u32,
    pub padding_y: u32,
    pub payload_bytes: Option<usize>,
    /// Chunk data of the frame, if the transport decoded any.
    pub chunk: Option<ChunkRegion>,
}

impl FrameMeta {
    /// Expected payload bytes, padding included (the GigE Vision image
    /// payload spans the padded rows).
    pub fn payload_bytes(&self) -> Option<usize> {
        if let Some(bytes) = self.payload_bytes {
            return Some(bytes);
        }
        self.payload_bytes_for_height(self.height)
    }

    /// Payload bytes using the actual delivered row count when the frame
    /// height varied (`delivered_height`), falling back to `height`.
    pub fn delivered_payload_bytes(&self) -> Option<usize> {
        match self.delivered_height {
            Some(rows) => self.payload_bytes_for_height(rows),
            None => self.payload_bytes(),
        }
    }

    fn payload_bytes_for_height(&self, height: u32) -> Option<usize> {
        let stride = pixfmt::payload_size(self.pixel_format, self.width, 1)?;
        let rows = stride
            .checked_add(self.padding_x as usize)?
            .checked_mul(height as usize)?;
        let total = rows.checked_add(self.padding_y as usize)?;
        Some(total)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferState {
    /// Announced only, or already delivered to the consumer. In no pool.
    Announced,
    /// In the input buffer pool, waiting to be filled.
    Queued,
    /// Removed from the input pool, currently being filled.
    Filling,
    /// In the output buffer queue, waiting for delivery.
    Filled,
}

impl BufferState {
    /// `BUFFER_INFO_IS_QUEUED`: input pool, currently filling, or output
    /// queue (§6.4.4.4: the producer owns the buffer and it cannot be
    /// revoked).
    pub fn is_queued_info(self) -> bool {
        matches!(
            self,
            BufferState::Queued | BufferState::Filling | BufferState::Filled
        )
    }
}

/// Backing storage of an announced buffer.
enum Storage {
    /// Memory owned by the GenTL consumer (`DSAnnounceBuffer`).
    External(usize),
    /// Memory allocated by the producer (`DSAllocAndAnnounceBuffer`);
    /// freed when the buffer is revoked or the stream closes.
    Owned(Vec<u8>),
}

impl Storage {
    fn base(&self) -> usize {
        match self {
            Storage::External(p) => *p,
            Storage::Owned(v) => v.as_ptr() as usize,
        }
    }

    fn is_owned(&self) -> bool {
        matches!(self, Storage::Owned(_))
    }
}

/// One announced buffer and its engine bookkeeping.
pub struct DsBuffer {
    pub id: u64,
    /// `pPrivate` from the announcement call; handed back in
    /// `EVENT_NEW_BUFFER_DATA::pUserPointer`.
    user_ptr: usize,
    /// Total size in bytes.
    size: usize,
    pub state: BufferState,
    /// `BUFFER_INFO_NEW_DATA`: filled since the last `DSQueueBuffer`.
    pub new_data: bool,
    /// `BUFFER_INFO_SIZE_FILLED`.
    pub filled_size: usize,
    /// `BUFFER_INFO_DATA_SIZE`: size of the data intended for the buffer.
    /// For a deliberately delivered incomplete frame this is the original
    /// complete size including the lost parts (GenTL 1.6 6.3.4.2), not the
    /// number of bytes that happened to arrive.
    pub data_size: usize,
    /// `BUFFER_INFO_IS_INCOMPLETE`.
    pub incomplete: bool,
    /// `BUFFER_INFO_DATA_LARGER_THAN_BUFFER` (GenTL 1.6 §6.4.4.4).
    pub data_larger_than_buffer: bool,
    /// Frame metadata of the last fill, if any.
    pub meta: Option<FrameMeta>,
    /// `BUFFER_INFO_FRAMEID`: transport block id of the last fill.
    pub block_id: u64,
    storage: Storage,
}

impl DsBuffer {
    /// `BUFFER_INFO_BASE`: current base address of the buffer memory.
    pub fn base_ptr(&self) -> *mut c_void {
        self.storage.base() as *mut c_void
    }

    /// `BUFFER_INFO_USER_PTR`.
    pub fn user_ptr(&self) -> *mut c_void {
        self.user_ptr as *mut c_void
    }

    /// `BUFFER_INFO_SIZE`.
    pub fn size(&self) -> usize {
        self.size
    }

    /// `BUFFER_INFO_DATA_LARGER_THAN_BUFFER`.
    pub fn data_larger_than_buffer(&self) -> bool {
        self.data_larger_than_buffer
    }

    /// Whether the producer allocated the memory (`DSAllocAndAnnounceBuffer`).
    pub fn is_owned(&self) -> bool {
        self.storage.is_owned()
    }

    /// Back to the input pool: `BUFFER_INFO_SIZE_FILLED` resets on
    /// `DSQueueBuffer` (GenTL.h), and NEW_DATA marks the last fill.
    fn reset_for_queue(&mut self) {
        self.state = BufferState::Queued;
        self.filled_size = 0;
        self.data_size = 0;
        self.new_data = false;
        self.incomplete = false;
        self.data_larger_than_buffer = false;
        self.meta = None;
    }
}

/// `DSFlushQueue` operation (ACQ_QUEUE_TYPE, GenTL.h).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcqQueueOp {
    /// All input pool buffers move to the output queue; event entries are
    /// added so every buffer is still delivered through the event.
    InputToOutput,
    /// Output queue buffers are discarded; their event entries removed.
    OutputDiscard,
    /// Every buffer returns to the input pool, including output and buffers
    /// currently being filled (returned once their fill completes); event
    /// entries discarded (GenTL 1.6 §6.4.4.1 `ACQ_QUEUE_ALL_TO_INPUT`).
    AllToInput,
    /// Buffers in no pool return to the input pool.
    UnqueuedToInput,
    /// Everything leaves the pools, including buffers currently being filled;
    /// no buffer bound to the engine; event entries discarded
    /// (GenTL 1.6 §6.4.4.1 `ACQ_QUEUE_ALL_DISCARD`).
    AllDiscard,
}

/// Why [`FrameSink::begin_frame`] could not reserve a buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// The acquisition engine is not grabbing.
    NotAcquiring,
    /// Grabbing but the input pool is empty (queue underrun).
    QueueEmpty,
    /// Head-of-queue buffer is smaller than the expected payload.
    TooSmall,
}

/// Exclusive write reservation over one buffer, handed to the transport
/// between `begin_frame` and `on_frame`/`abort_frame` (the zero-copy path
/// writes payload data straight into it).
///
/// `token` identifies this reservation: one DataStream may have several
/// frames in flight (a multi-tap camera streams parallel blocks on different
/// channels), so completions are matched by token instead of by a single
/// engine-wide in-flight slot.
#[derive(Debug, PartialEq, Eq)]
pub struct FrameTarget {
    pub token: u64,
    pub buffer_id: u64,
    pub base: *mut u8,
    pub capacity: usize,
}

// The pointer addresses memory owned by the buffer pool; the pool keeps the
// buffer in `Filling` state (exclusively reserved) until the paired
// `on_frame`/`abort_frame` call, and buffer memory outlives the reservation.
unsafe impl Send for FrameTarget {}

/// Transport-facing intake of the acquisition engine. Implemented by
/// [`DsCore`]; the GVSP receiver calls it once per frame block.
///
/// `data` in `on_frame` is empty when the transport already wrote the frame
/// into the reserved buffer via [`FrameTarget`] (zero-copy); otherwise core
/// copies `data` into the reserved buffer.
pub trait FrameSink: Send + Sync {
    /// Reserve the head-of-queue buffer for a frame of `payload_size`
    /// bytes. Moves it from the input pool to `Filling` and returns the
    /// reservation token. Several reservations may be live at once (one
    /// per transport channel); each token is completed or aborted exactly
    /// once, on the thread that reserved it.
    fn begin_frame(&self, payload_size: usize) -> Result<FrameTarget, FrameError>;

    /// Complete the in-flight frame `token` (trailer received): copy `data`
    /// if non-empty, mark the buffer filled, move it to the output queue
    /// and push an `EVENT_NEW_BUFFER` entry. Returns the delivered buffer
    /// id, or `None` if the frame could not be kept.
    fn on_frame(&self, token: u64, block_id: u64, meta: FrameMeta, data: &[u8]) -> Option<u64>;

    /// Discard the in-flight frame `token` (gaps, unsupported, stop). With
    /// `incomplete_to_output` the partially filled buffer still goes to the
    /// output queue flagged `BUFFER_INFO_IS_INCOMPLETE` (ACQ_STOP_FLAGS_KILL
    /// semantics); otherwise it returns to the input pool.
    fn abort_frame(&self, token: u64, incomplete_to_output: bool);
}

/// What [`DsCore::revoke`] hands back to the GenTL boundary.
#[derive(Debug, PartialEq, Eq)]
pub struct RevokedBuffer {
    /// Consumer memory base for `DSAnnounceBuffer` buffers; `None` for
    /// producer-allocated (`DSRevokeBuffer` writes NULL).
    pub base: Option<usize>,
    pub user_ptr: usize,
}

struct InFlight {
    id: u64,
    filled: usize,
    meta: Option<FrameMeta>,
    discarded: bool,
    /// `ACQ_QUEUE_ALL_TO_INPUT` arrived while `Filling`: requeue once the
    /// transport releases the raw buffer pointer.
    to_input: bool,
    overflow: bool,
    /// `frame_progress` was called (distinguishes recorded `filled == 0`).
    progressed: bool,
}

#[derive(Default)]
struct Pool {
    /// Announcement order; the index space of `DSGetBufferID`. Revoking a
    /// buffer shifts the following ones down (GenTL 1.6 §6.3.5.6).
    buffers: Vec<DsBuffer>,
    /// Input pool, FIFO fill order.
    input: VecDeque<u64>,
    /// Output queue, FIFO delivery order.
    output: VecDeque<u64>,
    /// Buffer reservations in flight: token -> reservation progress. Several
    /// may be live at once (one per transport channel of this DataStream).
    in_flight: HashMap<u64, InFlight>,
    /// Next reservation token (never reused).
    next_token: u64,
    next_id: u64,
}

impl Pool {
    fn find(&self, id: u64) -> Option<&DsBuffer> {
        self.buffers.iter().find(|b| b.id == id)
    }

    fn find_mut(&mut self, id: u64) -> Option<&mut DsBuffer> {
        self.buffers.iter_mut().find(|b| b.id == id)
    }

    fn find_external_base(&self, base: usize) -> Option<u64> {
        self.buffers
            .iter()
            .find(|b| !b.is_owned() && b.storage.base() == base)
            .map(|b| b.id)
    }

    fn push(&mut self, mut b: DsBuffer) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        b.id = id;
        self.buffers.push(b);
        id
    }

    /// Move all buffers in state `from` to state `to`; returns the ids.
    /// For `Queued` the input queue drives the walk; for `Filled` the
    /// output queue is emptied as well.
    fn drain_matching(&mut self, from: BufferState, to: BufferState) -> Vec<u64> {
        let mut moved = Vec::new();
        if from == BufferState::Queued {
            let drained: Vec<u64> = self.input.iter().copied().collect();
            self.input.clear();
            for id in drained {
                if let Some(b) = self.find_mut(id) {
                    if b.state == from {
                        b.state = to;
                        moved.push(id);
                    } else {
                        // Filling (in-flight): not in the input pool anymore.
                        self.input.push_back(id);
                    }
                }
            }
            return moved;
        }
        for b in &mut self.buffers {
            if b.state == from {
                b.state = to;
                moved.push(b.id);
            }
        }
        if from == BufferState::Filled {
            self.output.clear();
        }
        moved
    }

    /// Move `ids` into the input pool with the same bookkeeping reset as
    /// `DSQueueBuffer` (GenTL 1.6 §6.4.4.4: `BUFFER_INFO_SIZE_FILLED` and
    /// `BUFFER_INFO_DATA_SIZE` reset when a buffer is placed into the Input
    /// Buffer Pool; NEW_DATA/INCOMPLETE/metadata follow for consistency).
    fn requeue_into_input(&mut self, ids: Vec<u64>) {
        for id in ids {
            if let Some(b) = self.find_mut(id) {
                b.reset_for_queue();
            }
            self.input.push_back(id);
        }
    }
}

#[derive(Default)]
struct AcqState {
    /// `DSStartAcquisition` seen, `DSStopAcquisition` not yet (the stop
    /// call is required even after an auto-stop, GenTL 1.6 §6.3.5.12).
    started: bool,
    /// Buffers may currently be taken from the input pool.
    grabbing: bool,
    /// Remaining frames before auto-stop; `GENTL_INFINITE` = forever.
    num_to_acquire: u64,
    /// Filled/delivered since the last start (STREAM_INFO_NUM_DELIVERED).
    delivered: u64,
    /// Buffers taken into the engine (STREAM_INFO_NUM_STARTED).
    started_buffers: u64,
    /// Frames lost because the input pool was empty.
    underruns: u64,
}

/// The protocol-independent heart of a data stream. Shared between the
/// GenTL boundary thread(s) and the transport receiver thread.
pub struct DsCore {
    pool: Mutex<Pool>,
    acq: Mutex<AcqState>,
    /// Event queue of the currently registered `EVENT_NEW_BUFFER` object.
    /// `None` while no event is registered: signals are discarded.
    event_queue: Mutex<Option<Arc<EventQueue>>>,
    /// Expected payload size in bytes; the receiver records the last
    /// frame's expected size here (STREAM_INFO_PAYLOAD_SIZE).
    expected_payload: Mutex<usize>,
}

impl Default for DsCore {
    fn default() -> Self {
        Self::new()
    }
}

impl DsCore {
    pub fn new() -> Self {
        Self {
            pool: Mutex::new(Pool::default()),
            acq: Mutex::new(AcqState::default()),
            event_queue: Mutex::new(None),
            expected_payload: Mutex::new(0),
        }
    }

    fn lock_pool(&self) -> MutexGuard<'_, Pool> {
        self.pool.lock().unwrap()
    }

    fn push_event(&self, buffer_id: u64) {
        if let Some(q) = &*self.event_queue.lock().unwrap() {
            q.push(Entry {
                id: buffer_id,
                payload: Vec::new(),
            });
        }
    }

    fn blank(user_ptr: usize, size: usize, storage: Storage) -> DsBuffer {
        DsBuffer {
            id: 0, // assigned by Pool::push
            user_ptr,
            size,
            state: BufferState::Announced,
            new_data: false,
            filled_size: 0,
            data_size: 0,
            incomplete: false,
            data_larger_than_buffer: false,
            meta: None,
            block_id: 0,
            storage,
        }
    }

    // -- expected payload -------------------------------------------------

    pub fn set_expected_payload_size(&self, size: usize) {
        *self.expected_payload.lock().unwrap() = size;
    }

    pub fn expected_payload_size(&self) -> usize {
        *self.expected_payload.lock().unwrap()
    }

    /// Record receiver write progress for an in-flight frame (used by
    /// zero-copy delivery and incomplete-frame reporting, GenTL 1.6 §6.4.4.4).
    pub fn frame_progress(&self, token: u64, filled: usize, meta: Option<FrameMeta>) {
        let mut p = self.lock_pool();
        let Some(id) = p.in_flight.get(&token).map(|f| f.id) else {
            return;
        };
        let size = p.find(id).map_or(0, |b| b.size());
        if let Some(f) = p.in_flight.get_mut(&token) {
            f.filled = filled;
            if meta.is_some() {
                f.meta = meta;
            }
            f.overflow |= filled > size;
            f.progressed = true;
        }
    }

    // -- event registration (called by the GenTL boundary) ----------------

    pub fn set_event_queue(&self, queue: Arc<EventQueue>) {
        *self.event_queue.lock().unwrap() = Some(queue);
    }

    pub fn clear_event_queue(&self) {
        *self.event_queue.lock().unwrap() = None;
    }

    // -- buffer announcement ----------------------------------------------

    /// `DSAnnounceBuffer`: register consumer-allocated memory.
    ///
    /// # Safety
    /// `base` must point to `size` writable bytes staying valid until the
    /// buffer is revoked (the GenTL consumer contract).
    pub fn announce_external(
        &self,
        base: *mut c_void,
        size: usize,
        user_ptr: *mut c_void,
    ) -> GentlResult<u64> {
        if base.is_null() || size == 0 {
            return Err(GentlError::InvalidParameter("pBuffer/iSize"));
        }
        let mut p = self.lock_pool();
        if p.find_external_base(base as usize).is_some() {
            // A buffer can only be announced once to a given stream.
            return Err(GentlError::ResourceInUse);
        }
        Ok(p.push(Self::blank(
            user_ptr as usize,
            size,
            Storage::External(base as usize),
        )))
    }

    /// `DSAllocAndAnnounceBuffer`: allocate and register producer memory.
    pub fn announce_owned(&self, size: usize, user_ptr: *mut c_void) -> GentlResult<u64> {
        if size == 0 {
            return Err(GentlError::InvalidParameter("iSize"));
        }
        let mut p = self.lock_pool();
        Ok(p.push(Self::blank(
            user_ptr as usize,
            size,
            Storage::Owned(vec![0u8; size]),
        )))
    }

    // -- buffer revocation / lookup ----------------------------------------

    /// `DSRevokeBuffer`; only allowed while the buffer is in no pool.
    pub fn revoke(&self, id: u64) -> GentlResult<RevokedBuffer> {
        let mut p = self.lock_pool();
        let Some(pos) = p.buffers.iter().position(|b| b.id == id) else {
            return Err(GentlError::InvalidHandle);
        };
        if p.buffers[pos].state != BufferState::Announced {
            return Err(GentlError::Busy); // queued, filling, or in the output queue
        }
        let b = p.buffers.remove(pos);
        Ok(RevokedBuffer {
            base: (!b.is_owned()).then_some(b.storage.base()),
            user_ptr: b.user_ptr,
        })
    }

    /// `DSGetBufferID`: buffer id at the announcement-order index.
    pub fn buffer_id_at(&self, index: usize) -> Option<u64> {
        self.lock_pool().buffers.get(index).map(|b| b.id)
    }

    /// Read access to one buffer's bookkeeping.
    pub fn with_buffer<R>(&self, id: u64, f: impl FnOnce(&DsBuffer) -> R) -> Option<R> {
        self.lock_pool().find(id).map(f)
    }

    pub fn announced_count(&self) -> usize {
        self.lock_pool().buffers.len()
    }

    pub fn queued_count(&self) -> usize {
        self.lock_pool().input.len()
    }

    pub fn await_delivery_count(&self) -> usize {
        self.lock_pool().output.len()
    }

    /// `DSQueueBuffer`: place an announced/delivered buffer into the input
    /// pool.
    pub fn queue_buffer(&self, id: u64) -> GentlResult<()> {
        let mut p = self.lock_pool();
        let Some(b) = p.find_mut(id) else {
            return Err(GentlError::InvalidHandle);
        };
        if b.state != BufferState::Announced {
            // Already queued/filling/filled: "the buffer is already queued".
            return Err(GentlError::ResourceInUse);
        }
        b.reset_for_queue();
        p.input.push_back(id);
        Ok(())
    }

    // -- DSFlushQueue --------------------------------------------------------

    pub fn flush(&self, op: AcqQueueOp) -> GentlResult<()> {
        let mut p = self.lock_pool();
        match op {
            AcqQueueOp::InputToOutput => {
                let moved = p.drain_matching(BufferState::Queued, BufferState::Filled);
                for id in &moved {
                    p.output.push_back(*id);
                }
                drop(p);
                // "if necessary adds entries in the New Buffer event data
                // queue": every moved buffer is still delivered via the event.
                for id in moved {
                    self.push_event(id);
                }
            }
            AcqQueueOp::OutputDiscard => {
                let moved = p.drain_matching(BufferState::Filled, BufferState::Announced);
                drop(p);
                if let Some(q) = &*self.event_queue.lock().unwrap() {
                    q.retain(|e| !moved.contains(&e.id));
                }
            }
            AcqQueueOp::AllToInput => {
                // GenTL 1.6 §6.4.4.1: ALL_TO_INPUT includes buffers currently
                // being filled. Keep them `Filling` until the transport stops
                // writing the raw pointer (revoke stays `Busy`), then return
                // them to the input pool without delivering stale data.
                for f in p.in_flight.values_mut() {
                    f.to_input = true;
                }
                let mut moved = p.drain_matching(BufferState::Filled, BufferState::Queued);
                moved.extend(p.drain_matching(BufferState::Announced, BufferState::Queued));
                p.requeue_into_input(moved);
                drop(p);
                if let Some(q) = &*self.event_queue.lock().unwrap() {
                    q.flush();
                }
            }
            AcqQueueOp::UnqueuedToInput => {
                let moved = p.drain_matching(BufferState::Announced, BufferState::Queued);
                p.requeue_into_input(moved);
            }
            AcqQueueOp::AllDiscard => {
                // GenTL 1.6 §6.4.4.1: ALL_DISCARD also unbinds Filling buffers.
                // Keep state `Filling` until on_frame/abort_frame releases the
                // reservation so a late write never races with reuse/free.
                for f in p.in_flight.values_mut() {
                    f.discarded = true;
                }
                for id in p.drain_matching(BufferState::Queued, BufferState::Announced) {
                    if let Some(b) = p.find_mut(id) {
                        b.reset_for_queue();
                        b.state = BufferState::Announced;
                    }
                }
                for id in p.drain_matching(BufferState::Filled, BufferState::Announced) {
                    if let Some(b) = p.find_mut(id) {
                        b.reset_for_queue();
                        b.state = BufferState::Announced;
                    }
                }
                p.input.clear();
                p.output.clear();
                drop(p);
                if let Some(q) = &*self.event_queue.lock().unwrap() {
                    q.flush();
                }
            }
        }
        Ok(())
    }

    // -- acquisition state machine -------------------------------------------

    /// `DSStartAcquisition`. `num_to_acquire == 0` is rejected; the caller
    /// (GenTL boundary) opens the transport channel after this succeeds.
    pub fn start_acquisition(&self, num_to_acquire: u64) -> GentlResult<()> {
        if num_to_acquire == 0 {
            return Err(GentlError::InvalidParameter("iNumToAcquire"));
        }
        let mut a = self.acq.lock().unwrap();
        if a.started {
            return Err(GentlError::ResourceInUse);
        }
        a.num_to_acquire = num_to_acquire;
        a.delivered = 0;
        a.started = true;
        a.grabbing = true;
        Ok(())
    }

    /// `DSStopAcquisition`: logically stops the engine. The caller stops
    /// the transport afterwards; the in-flight frame either completes
    /// (default flags) or is aborted incomplete (kill flags).
    pub fn stop_acquisition(&self) -> GentlResult<()> {
        let mut a = self.acq.lock().unwrap();
        if !a.started {
            // "The Acquisition has already been terminated or it has not
            // been started" (GenTL 1.6 §6.3.5.12).
            return Err(GentlError::ResourceInUse);
        }
        a.started = false;
        a.grabbing = false;
        Ok(())
    }

    pub fn is_grabbing(&self) -> bool {
        self.acq.lock().unwrap().grabbing
    }

    /// Receiver-fatal path (transport died: IO error / desync): force the
    /// engine into the stopped state so `DSGetInfo(IS_GRABBING)` reports
    /// reality and a later `DSStopAcquisition` observes "already
    /// terminated" (`GenTL 1.6 §6.3.5.12`). The transport layer is
    /// responsible for additionally aborting event waiters.
    pub fn abort_engine(&self) {
        let mut a = self.acq.lock().unwrap();
        if a.started {
            a.started = false;
            a.grabbing = false;
        }
    }

    pub fn num_delivered(&self) -> u64 {
        self.acq.lock().unwrap().delivered
    }

    pub fn num_started_buffers(&self) -> u64 {
        self.acq.lock().unwrap().started_buffers
    }

    pub fn num_underrun(&self) -> u64 {
        self.acq.lock().unwrap().underruns
    }

    /// Record one delivered frame and apply `iNumToAcquire` auto-stop.
    fn record_delivery(&self) {
        let mut a = self.acq.lock().unwrap();
        a.delivered += 1;
        if a.num_to_acquire != GENTL_INFINITE && a.delivered >= a.num_to_acquire {
            a.grabbing = false; // engine stops automatically; the stop call is still required
        }
    }

    /// Successful `EventGetData` retrieval: the buffer leaves the output
    /// queue without being requeued (GenTL 1.6 §5.1.3).
    pub fn mark_delivered(&self, id: u64) -> GentlResult<()> {
        let mut p = self.lock_pool();
        let Some(b) = p.find_mut(id) else {
            return Err(GentlError::InvalidHandle);
        };
        if b.state != BufferState::Filled {
            return Err(GentlError::InvalidHandle);
        }
        b.state = BufferState::Announced;
        p.output.retain(|&x| x != id);
        Ok(())
    }

    /// `EventFlush` / `GCUnregisterEvent`: discard the output queue and the
    /// pending event entries; input pool and in-flight buffers untouched.
    pub fn discard_output(&self) {
        let mut p = self.lock_pool();
        p.drain_matching(BufferState::Filled, BufferState::Announced);
        p.output.clear();
        drop(p);
        if let Some(q) = &*self.event_queue.lock().unwrap() {
            q.flush();
        }
    }
}

/// Run the two halves of `DSStopAcquisition` with the transport cleanup
/// guaranteed: the engine half may report "already terminated" (auto-stop
/// after `iNumToAcquire`, or a receiver-fatal `abort_engine`), but the
/// camera-side channel must still be closed. Returns the engine error after
/// the transport half ran, so the GenTL error code is preserved.
pub fn stop_sequence<E>(
    engine_stop: impl FnOnce() -> Result<(), E>,
    transport_stop: impl FnOnce(),
) -> Result<(), E> {
    let engine = engine_stop();
    transport_stop();
    engine
}

impl FrameSink for DsCore {
    fn begin_frame(&self, payload_size: usize) -> Result<FrameTarget, FrameError> {
        if !self.is_grabbing() {
            return Err(FrameError::NotAcquiring);
        }
        let mut p = self.lock_pool();
        let Some(&id) = p.input.front() else {
            self.acq.lock().unwrap().underruns += 1;
            return Err(FrameError::QueueEmpty);
        };
        let size = p.find(id).expect("input pool id").size();
        if size < payload_size {
            // GenTL 1.6 §5.2.1: deliver a too-small buffer flagged incomplete
            // instead of leaving it at the head to stall every later buffer.
            p.input.pop_front();
            {
                let b = p.find_mut(id).expect("input pool id");
                b.state = BufferState::Filled;
                b.incomplete = true;
                b.data_larger_than_buffer = true;
                b.filled_size = 0;
                b.data_size = payload_size;
                b.new_data = true;
                b.meta = None;
                b.block_id = 0;
            }
            p.output.push_back(id);
            drop(p);
            self.record_delivery();
            self.push_event(id);
            return Err(FrameError::TooSmall);
        }
        p.input.pop_front();
        let (base, size) = {
            let b = p.find_mut(id).expect("input pool id");
            b.state = BufferState::Filling;
            b.incomplete = false;
            b.data_larger_than_buffer = false;
            (b.base_ptr() as *mut u8, b.size())
        };
        p.next_token += 1;
        let token = p.next_token;
        p.in_flight.insert(
            token,
            InFlight {
                id,
                filled: 0,
                meta: None,
                discarded: false,
                to_input: false,
                overflow: false,
                progressed: false,
            },
        );
        self.acq.lock().unwrap().started_buffers += 1;
        Ok(FrameTarget {
            token,
            buffer_id: id,
            base,
            capacity: size,
        })
    }

    fn on_frame(&self, token: u64, block_id: u64, meta: FrameMeta, data: &[u8]) -> Option<u64> {
        let mut p = self.lock_pool();
        let inflight = p.in_flight.remove(&token)?;
        let id = inflight.id;
        if inflight.discarded || inflight.to_input {
            // Released after ALL_DISCARD / ALL_TO_INPUT: never resurrect into
            // the output queue or fire EVENT_NEW_BUFFER.
            let b = p.find_mut(id)?;
            b.reset_for_queue();
            if inflight.discarded {
                b.state = BufferState::Announced;
            } else {
                p.input.push_back(id);
            }
            return None;
        }
        let b = p.find_mut(id)?;
        b.data_larger_than_buffer = false;
        if !data.is_empty() {
            if data.len() > b.size() {
                // Oversized copy-path frame: requeue the buffer, drop the data.
                b.reset_for_queue();
                p.input.push_back(id);
                return None;
            }
            // SAFETY: the buffer is exclusively reserved (Filling); the
            // copy stays within `size`.
            unsafe {
                std::ptr::copy_nonoverlapping(data.as_ptr(), b.base_ptr() as *mut u8, data.len());
            }
            b.filled_size = data.len();
            b.data_size = b.filled_size;
        } else if inflight.progressed {
            let intended = meta
                .payload_bytes()
                .unwrap_or(inflight.filled)
                .max(inflight.filled);
            b.filled_size = intended.min(b.size());
            b.data_size = intended.max(b.filled_size);
            b.data_larger_than_buffer =
                inflight.overflow || inflight.filled > b.size() || intended > b.size();
            if b.data_larger_than_buffer {
                b.incomplete = true;
            }
        } else {
            // Zero-copy path without progress callback: byte count from metadata.
            b.filled_size = meta.payload_bytes().unwrap_or(0).min(b.size());
            b.data_size = b.filled_size;
        }
        b.state = BufferState::Filled;
        b.new_data = true;
        b.meta = Some(meta);
        b.block_id = block_id;
        p.output.push_back(id);
        drop(p);
        self.record_delivery();
        self.push_event(id);
        Some(id)
    }

    fn abort_frame(&self, token: u64, incomplete_to_output: bool) {
        // Read before taking `pool` to keep a consistent lock order.
        let expected = self.expected_payload_size();
        let mut p = self.lock_pool();
        let Some(inflight) = p.in_flight.remove(&token) else {
            return;
        };
        let id = inflight.id;
        let b = p.find_mut(id).expect("in-flight id");
        if inflight.discarded {
            b.reset_for_queue();
            b.state = BufferState::Announced;
        } else if inflight.to_input {
            b.reset_for_queue();
            p.input.push_back(id);
        } else if incomplete_to_output {
            // GenTL 1.6 §6.4.4.4: SIZE_FILLED = bytes written; DATA_SIZE = full
            // intended size including lost parts; incomplete frame carries no
            // complete-chunk region declaration.
            b.filled_size = inflight.filled.min(b.size());
            b.data_size = expected.max(b.filled_size);
            b.data_larger_than_buffer = inflight.overflow;
            let filled = b.filled_size;
            b.meta = inflight.meta.map(|mut m| {
                m.payload_bytes = Some(filled);
                m.chunk = None;
                m
            });
            b.state = BufferState::Filled;
            b.new_data = true;
            b.incomplete = true;
            p.output.push_back(id);
            drop(p);
            self.push_event(id);
        } else {
            b.reset_for_queue();
            p.input.push_back(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event_queue::WaitResult;
    use std::time::Duration;

    const SHORT: Duration = Duration::from_millis(50);

    fn meta() -> FrameMeta {
        FrameMeta {
            timestamp: 123,
            pixel_format: crate::pixfmt::PFNC_MONO8,
            width: 4,
            height: 3,
            ..FrameMeta::default()
        }
    }

    /// Announce a real allocation (leaked on purpose; tests are short-lived).
    fn announce(core: &DsCore, size: usize) -> (u64, *mut c_void) {
        let v: Vec<u8> = vec![0; size];
        let p = v.leak() as *mut [u8] as *mut c_void;
        let id = core
            .announce_external(p, size, 0xABCDusize as *mut c_void)
            .unwrap();
        (id, p)
    }

    #[test]
    fn announce_queue_revoke_cycle() {
        let core = DsCore::new();
        let (b0, p0) = announce(&core, 64);
        let (b1, _) = announce(&core, 64);
        assert_eq!(core.announced_count(), 2);
        assert_eq!(core.buffer_id_at(0), Some(b0));
        assert_eq!(core.buffer_id_at(1), Some(b1));
        assert_eq!(core.buffer_id_at(2), None);

        // Queue both; double queue is RESOURCE_IN_USE.
        core.queue_buffer(b0).unwrap();
        assert_eq!(core.queue_buffer(b0), Err(GentlError::ResourceInUse));
        core.queue_buffer(b1).unwrap();
        assert_eq!(core.queued_count(), 2);

        // Queued buffer cannot be revoked.
        assert_eq!(core.revoke(b0), Err(GentlError::Busy));

        // Flush everything out of the pools, then revoke.
        core.flush(AcqQueueOp::AllDiscard).unwrap();
        let r = core.revoke(b0).unwrap();
        assert_eq!(r.user_ptr, 0xABCD);
        assert_eq!(r.base, Some(p0 as usize));
        // Announcement-order index space stays dense after a revoke.
        assert_eq!(core.buffer_id_at(0), Some(b1));
    }

    #[test]
    fn announce_validation() {
        let core = DsCore::new();
        assert!(matches!(
            core.announce_external(std::ptr::null_mut(), 16, std::ptr::null_mut()),
            Err(GentlError::InvalidParameter(_))
        ));
        assert!(matches!(
            core.announce_external(1usize as *mut c_void, 0, std::ptr::null_mut()),
            Err(GentlError::InvalidParameter(_))
        ));
        assert!(matches!(
            core.announce_owned(0, std::ptr::null_mut()),
            Err(GentlError::InvalidParameter(_))
        ));
        // Unknown id.
        assert!(matches!(core.revoke(999), Err(GentlError::InvalidHandle)));
        assert!(matches!(
            core.queue_buffer(999),
            Err(GentlError::InvalidHandle)
        ));
    }

    #[test]
    fn announce_owned_revoke_returns_no_base() {
        let core = DsCore::new();
        let id = core.announce_owned(32, std::ptr::null_mut()).unwrap();
        let r = core.revoke(id).unwrap();
        assert!(r.base.is_none(), "producer-allocated: NULL base out");
        assert_eq!(r.user_ptr, 0);
    }

    #[test]
    fn double_announce_same_pointer_rejected() {
        let core = DsCore::new();
        let (id, p) = announce(&core, 16);
        assert_eq!(
            core.announce_external(p, 16, std::ptr::null_mut()),
            Err(GentlError::ResourceInUse)
        );
        // Same pointer with a different size is still the same buffer.
        assert_eq!(
            core.announce_external(p, 8, std::ptr::null_mut()),
            Err(GentlError::ResourceInUse)
        );
        assert!(core.with_buffer(id, |b| !b.is_owned()).unwrap());
    }

    #[test]
    fn frame_copy_path_fills_and_events() {
        let core = DsCore::new();
        let (b0, _) = announce(&core, 64);
        let q = Arc::new(EventQueue::new());
        core.set_event_queue(q.clone());
        core.queue_buffer(b0).unwrap();
        core.start_acquisition(GENTL_INFINITE).unwrap();

        let data = [0x5Au8; 12];
        let t = core.begin_frame(12).expect("begin");
        assert_eq!(t.buffer_id, b0);
        let id = core.on_frame(t.token, 7, meta(), &data).expect("delivered");
        assert_eq!(id, b0);
        assert_eq!(core.num_delivered(), 1);
        assert_eq!(core.await_delivery_count(), 1);
        assert_eq!(core.queued_count(), 0);
        assert_eq!(core.num_started_buffers(), 1);

        core.with_buffer(b0, |b| {
            assert_eq!(b.state, BufferState::Filled);
            assert!(b.new_data);
            assert_eq!(b.filled_size, 12);
            assert_eq!(b.meta.unwrap().timestamp, 123);
            assert_eq!(b.block_id, 7);
            assert_eq!(b.user_ptr(), 0xABCDusize as *mut c_void);
            let mem = unsafe { std::slice::from_raw_parts(b.base_ptr() as *const u8, 12) };
            assert_eq!(mem, &data);
        })
        .unwrap();

        // Event entry pushed, correlated with the buffer id.
        match q.wait(SHORT) {
            WaitResult::Entry(e) => assert_eq!(e.id, b0),
            other => panic!("expected event entry, got {other:?}"),
        }
    }

    #[test]
    fn zero_copy_path_sets_filled_size_from_meta() {
        let core = DsCore::new();
        let (b0, _) = announce(&core, 64);
        core.queue_buffer(b0).unwrap();
        core.start_acquisition(GENTL_INFINITE).unwrap();
        let t = core.begin_frame(12).expect("begin");
        assert_eq!(t.buffer_id, b0);
        assert_eq!(t.capacity, 64);
        // Zero-copy writes go through the target pointer.
        unsafe {
            std::ptr::write_bytes(t.base, 0x11, 12);
        }
        core.on_frame(t.token, 1, meta(), &[]);
        core.with_buffer(b0, |b| {
            assert_eq!(b.filled_size, 12, "4x3 Mono8 = 12 bytes");
            assert!(b.new_data);
            let mem = unsafe { std::slice::from_raw_parts(b.base_ptr() as *const u8, 12) };
            assert!(mem.iter().all(|&x| x == 0x11));
        })
        .unwrap();
    }

    #[test]
    fn begin_frame_errors_and_underrun() {
        let core = DsCore::new();
        // Not acquiring.
        assert_eq!(core.begin_frame(4), Err(FrameError::NotAcquiring));
        core.start_acquisition(2).unwrap();
        // Queue empty.
        assert_eq!(core.begin_frame(4), Err(FrameError::QueueEmpty));
        assert_eq!(core.num_underrun(), 1);

        let (small, _) = announce(&core, 4);
        core.queue_buffer(small).unwrap();
        let (big, _) = announce(&core, 64);
        core.queue_buffer(big).unwrap();
        assert_eq!(core.begin_frame(8), Err(FrameError::TooSmall));
        assert_eq!(core.num_underrun(), 1, "too-small is not an underrun");

        // Too-small buffer was delivered (delivery #1 of 2); drop it from
        // output via AllDiscard and reserve the next two buffers.
        core.flush(AcqQueueOp::AllDiscard).unwrap();
        core.revoke(small).unwrap();
        core.queue_buffer(big).unwrap();
        let (second, _) = announce(&core, 8);
        core.queue_buffer(second).unwrap();
        let t = core.begin_frame(8).expect("reserve");
        // A second concurrent reservation succeeds: one DataStream may hold
        // several frames at once (multi-tap cameras stream parallel blocks on
        // different channels; review 2026-11-26).
        let t2 = core.begin_frame(8).expect("second concurrent reservation");
        assert_ne!(t.token, t2.token);
        core.on_frame(t2.token, 1, meta(), &[]);
        // num_to_acquire=2 reached (too-small + this frame) -> auto-stop.
        assert!(!core.is_grabbing());
        // ...but an already reserved token still completes normally.
        core.on_frame(t.token, 2, meta(), &[]);
        assert_eq!(core.await_delivery_count(), 2);
        assert_eq!(core.begin_frame(4), Err(FrameError::NotAcquiring));
        // DSStopAcquisition is still valid and required.
        core.stop_acquisition().unwrap();
        assert_eq!(core.stop_acquisition(), Err(GentlError::ResourceInUse));
    }

    #[test]
    fn abort_frame_paths() {
        let core = DsCore::new();
        let (b0, _) = announce(&core, 64);
        core.queue_buffer(b0).unwrap();
        core.start_acquisition(GENTL_INFINITE).unwrap();
        let t = core.begin_frame(64).unwrap();

        // Plain abort: back to the input pool.
        core.abort_frame(t.token, false);
        assert_eq!(core.queued_count(), 1);
        assert_eq!(core.await_delivery_count(), 0);

        // Incomplete abort (kill): to the output queue, flagged, and
        // DATA_SIZE keeps the intended complete size (GenTL 1.6 6.3.4.2).
        let t2 = core.begin_frame(64).unwrap();
        core.set_expected_payload_size(64);
        core.abort_frame(t2.token, true);
        assert_eq!(core.queued_count(), 0);
        assert_eq!(core.await_delivery_count(), 1);
        core.with_buffer(b0, |b| {
            assert_eq!(b.state, BufferState::Filled);
            assert!(b.incomplete);
            assert_eq!(b.data_size, 64, "DATA_SIZE is the original frame size");
        })
        .unwrap();
        // Abort with nothing in flight is a no-op.
        core.abort_frame(t.token, false);
        core.abort_frame(t2.token, true);
        assert_eq!(core.await_delivery_count(), 1);
    }

    #[test]
    fn deliver_and_requeue_cycle() {
        let core = DsCore::new();
        let (b0, _) = announce(&core, 64);
        core.queue_buffer(b0).unwrap();
        core.start_acquisition(GENTL_INFINITE).unwrap();
        let _t = core.begin_frame(3).unwrap();
        core.on_frame(_t.token, 1, meta(), &[1, 2, 3]);
        assert!(core.with_buffer(b0, |b| b.new_data).unwrap());
        core.mark_delivered(b0).unwrap();
        core.with_buffer(b0, |b| {
            assert_eq!(b.state, BufferState::Announced);
            assert!(!b.state.is_queued_info());
        })
        .unwrap();
        // Delivering twice is an error.
        assert!(core.mark_delivered(b0).is_err());
        // Requeue clears NEW_DATA and SIZE_FILLED.
        core.queue_buffer(b0).unwrap();
        core.with_buffer(b0, |b| {
            assert!(!b.new_data);
            assert_eq!(b.filled_size, 0);
            assert!(b.state.is_queued_info());
        })
        .unwrap();
    }

    #[test]
    fn flush_operations() {
        let core = DsCore::new();
        let (b0, _) = announce(&core, 16);
        let (b1, _) = announce(&core, 16);
        let (b2, _) = announce(&core, 16);
        core.queue_buffer(b0).unwrap();
        core.queue_buffer(b1).unwrap();
        core.start_acquisition(GENTL_INFINITE).unwrap();
        let _t = core.begin_frame(12).unwrap();
        core.on_frame(_t.token, 1, meta(), &[]); // b0 -> output
        assert_eq!(core.queued_count(), 1); // b1
        assert_eq!(core.await_delivery_count(), 1); // b0

        // INPUT_TO_OUTPUT: queued b1 joins the output queue with an event.
        // (The fill of b0 happened before any event registration and was
        // discarded — signals without a registered event are dropped.)
        let q = Arc::new(EventQueue::new());
        core.set_event_queue(q.clone());
        core.flush(AcqQueueOp::InputToOutput).unwrap();
        assert_eq!(core.queued_count(), 0);
        assert_eq!(core.await_delivery_count(), 2);
        assert_eq!(q.len(), 1, "one event entry added for the flushed buffer");
        core.with_buffer(b1, |b| {
            assert!(!b.new_data, "flush data is not new data");
            assert!(b.state.is_queued_info());
        })
        .unwrap();

        // OUTPUT_DISCARD: output queue drained, its event entries removed.
        core.flush(AcqQueueOp::OutputDiscard).unwrap();
        assert_eq!(core.await_delivery_count(), 0);
        assert_eq!(q.len(), 0);
        assert!(core
            .with_buffer(b0, |b| b.state == BufferState::Announced)
            .unwrap());

        // UNQUEUED_TO_INPUT: b0/b1/b2 are all in no pool by now.
        core.flush(AcqQueueOp::UnqueuedToInput).unwrap();
        assert_eq!(core.queued_count(), 3);
        assert!(core
            .with_buffer(b2, |b| b.state == BufferState::Queued)
            .unwrap());

        // ALL_TO_INPUT: everything stays in the pool, entries flushed.
        core.flush(AcqQueueOp::AllToInput).unwrap();
        assert_eq!(core.queued_count(), 3);
        assert_eq!(core.await_delivery_count(), 0);

        // ALL_DISCARD: revocable again.
        core.flush(AcqQueueOp::AllDiscard).unwrap();
        assert_eq!(core.queued_count(), 0);
        core.revoke(b0).unwrap();
        core.revoke(b1).unwrap();
        core.revoke(b2).unwrap();
    }

    /// Regression (2026-11-26 review): `ALL_TO_INPUT` and
    /// `UNQUEUED_TO_INPUT` place buffers into the Input Buffer Pool, so
    /// `SIZE_FILLED` and `DATA_SIZE` must reset (GenTL 1.6 §6.4.4.4);
    /// `NEW_DATA`/INCOMPLETE/metadata follow `DSQueueBuffer` for
    /// consistency. Before the fix the stale values were still reported
    /// after the flush.
    #[test]
    fn requeue_into_input_resets_buffer_info() {
        let core = DsCore::new();
        let (b0, _) = announce(&core, 16);
        core.queue_buffer(b0).unwrap();
        core.start_acquisition(GENTL_INFINITE).unwrap();
        let _t = core.begin_frame(12).unwrap();
        core.on_frame(_t.token, 1, meta(), &[0x5A; 12]).unwrap();
        core.with_buffer(b0, |b| {
            assert_eq!(b.state, BufferState::Filled);
            assert_eq!(b.filled_size, 12);
            assert_eq!(b.data_size, 12);
            assert!(b.new_data);
            assert!(b.meta.is_some());
        })
        .unwrap();

        core.flush(AcqQueueOp::AllToInput).unwrap();
        core.with_buffer(b0, |b| {
            assert_eq!(b.state, BufferState::Queued);
            assert_eq!(b.filled_size, 0, "SIZE_FILLED resets on input-pool entry");
            assert_eq!(b.data_size, 0, "DATA_SIZE resets on input-pool entry");
            assert!(!b.new_data);
            assert!(!b.incomplete);
            assert!(b.meta.is_none());
        })
        .unwrap();

        // Fill, deliver (Filled -> Announced keeps the last fill's sizes),
        // then UNQUEUED_TO_INPUT must clear them as well.
        let _t2 = core.begin_frame(12).unwrap();
        core.on_frame(_t2.token, 1, meta(), &[0x33; 12]).unwrap();
        core.mark_delivered(b0).unwrap();
        core.with_buffer(b0, |b| assert!(b.filled_size > 0))
            .unwrap();
        core.flush(AcqQueueOp::UnqueuedToInput).unwrap();
        core.with_buffer(b0, |b| {
            assert_eq!(b.state, BufferState::Queued);
            assert_eq!(b.filled_size, 0);
            assert_eq!(b.data_size, 0);
            assert!(!b.new_data);
        })
        .unwrap();
    }

    /// `DSStopAcquisition` must always run the transport half: an
    /// auto-stopped or receiver-fatal-aborted engine reports
    /// `RESOURCE_IN_USE`, but the camera-side channel still has to close.
    #[test]
    fn stop_sequence_always_runs_transport_cleanup() {
        let mut cleaned = 0u32;
        let r = stop_sequence(
            || Err::<(), GentlError>(GentlError::ResourceInUse),
            || cleaned += 1,
        );
        assert_eq!(r, Err(GentlError::ResourceInUse));
        assert_eq!(cleaned, 1, "transport stop runs on the error path");

        let mut cleaned = 0u32;
        let r = stop_sequence(|| Ok::<(), GentlError>(()), || cleaned += 1);
        assert_eq!(r, Ok(()));
        assert_eq!(cleaned, 1, "transport stop runs on the success path");
    }

    #[test]
    fn discard_output_clears_queue_and_output() {
        let core = DsCore::new();
        let (b0, _) = announce(&core, 16);
        let q = Arc::new(EventQueue::new());
        core.set_event_queue(q.clone());
        core.queue_buffer(b0).unwrap();
        core.start_acquisition(GENTL_INFINITE).unwrap();
        let _t = core.begin_frame(12).unwrap();
        core.on_frame(_t.token, 1, meta(), &[]);
        assert_eq!(q.len(), 1);
        core.discard_output();
        assert_eq!(q.len(), 0);
        assert_eq!(core.await_delivery_count(), 0);
        assert!(core
            .with_buffer(b0, |b| b.state == BufferState::Announced)
            .unwrap());
    }

    #[test]
    fn start_parameter_validation() {
        let core = DsCore::new();
        assert!(matches!(
            core.start_acquisition(0),
            Err(GentlError::InvalidParameter(_))
        ));
        core.start_acquisition(5).unwrap();
        assert_eq!(core.start_acquisition(5), Err(GentlError::ResourceInUse));
        core.stop_acquisition().unwrap();
        core.start_acquisition(GENTL_INFINITE).unwrap();
        assert!(core.is_grabbing());
    }

    #[test]
    fn frame_meta_payload_bytes() {
        let m = meta();
        assert_eq!(m.payload_bytes(), Some(12));
        let padded = FrameMeta {
            padding_x: 4,
            padding_y: 2,
            ..meta()
        };
        assert_eq!(padded.payload_bytes(), Some((4 + 4) * 3 + 2));
        let bad = FrameMeta {
            pixel_format: 0xFFFF_FFFF,
            ..meta()
        };
        assert_eq!(bad.payload_bytes(), None);
        let hinted = FrameMeta {
            pixel_format: 0xFFFF_FFFF,
            payload_bytes: Some(17),
            ..meta()
        };
        assert_eq!(hinted.payload_bytes(), Some(17));
        let variable = FrameMeta {
            delivered_height: Some(2),
            ..meta()
        };
        assert_eq!(variable.payload_bytes(), Some(12));
        assert_eq!(variable.delivered_payload_bytes(), Some(8));
        assert_eq!(meta().delivered_payload_bytes(), Some(12));
        let variable_padded = FrameMeta {
            delivered_height: Some(1),
            padding_x: 4,
            padding_y: 2,
            ..meta()
        };
        assert_eq!(variable_padded.delivered_payload_bytes(), Some(10));
    }

    #[test]
    fn too_small_buffer_delivered_without_blocking_head() {
        let core = DsCore::new();
        let q = Arc::new(EventQueue::new());
        core.set_event_queue(q.clone());
        let (small, _) = announce(&core, 4);
        let (big, _) = announce(&core, 64);
        core.queue_buffer(small).unwrap();
        core.queue_buffer(big).unwrap();
        core.start_acquisition(GENTL_INFINITE).unwrap();

        assert_eq!(core.begin_frame(8), Err(FrameError::TooSmall));
        assert_eq!(core.num_underrun(), 0);
        assert_eq!(
            core.num_delivered(),
            1,
            "pushed to output -> record_delivery"
        );
        assert_eq!(core.await_delivery_count(), 1);
        core.with_buffer(small, |b| {
            assert_eq!(b.state, BufferState::Filled);
            assert!(b.incomplete);
            assert!(b.data_larger_than_buffer());
            assert_eq!(b.filled_size, 0);
            assert_eq!(b.data_size, 8);
            assert!(b.new_data);
            assert!(b.meta.is_none());
        })
        .unwrap();
        match q.wait(SHORT) {
            WaitResult::Entry(e) => assert_eq!(e.id, small),
            other => panic!("expected small buffer event, got {other:?}"),
        }

        core.mark_delivered(small).unwrap();
        let t = core.begin_frame(8).expect("next normal buffer not blocked");
        assert_eq!(t.buffer_id, big);
        assert!(core.on_frame(t.token, 1, meta(), &[0x11; 12]).is_some());
        // Requeue resets DATA_LARGER_THAN_BUFFER and other per-frame flags.
        core.queue_buffer(small).unwrap();
        core.with_buffer(small, |b| {
            assert!(!b.data_larger_than_buffer());
            assert!(!b.incomplete);
        })
        .unwrap();
    }

    #[test]
    fn all_discard_prevents_filling_buffer_resurrection() {
        let core = DsCore::new();
        let q = Arc::new(EventQueue::new());
        core.set_event_queue(q.clone());
        let (b0, _) = announce(&core, 64);
        core.queue_buffer(b0).unwrap();
        core.start_acquisition(GENTL_INFINITE).unwrap();

        let t1 = core.begin_frame(12).unwrap();
        core.frame_progress(t1.token, 8, Some(meta()));
        core.flush(AcqQueueOp::AllDiscard).unwrap();
        assert_eq!(core.queued_count(), 0);
        assert_eq!(core.await_delivery_count(), 0);
        assert!(core
            .with_buffer(b0, |b| b.state == BufferState::Filling)
            .unwrap());

        assert!(core.on_frame(t1.token, 1, meta(), &[]).is_none());
        core.with_buffer(b0, |b| {
            assert_eq!(b.state, BufferState::Announced);
            assert!(b.meta.is_none());
            assert!(!b.new_data);
            assert!(!b.incomplete);
            assert!(!b.data_larger_than_buffer());
        })
        .unwrap();
        assert_eq!(q.len(), 0);
        assert_eq!(core.num_delivered(), 0);

        // Same protection when the transport releases via abort_frame(true).
        core.queue_buffer(b0).unwrap();
        let t2 = core.begin_frame(12).unwrap();
        core.frame_progress(t2.token, 5, Some(meta()));
        core.flush(AcqQueueOp::AllDiscard).unwrap();
        core.abort_frame(t2.token, true);
        core.with_buffer(b0, |b| {
            assert_eq!(b.state, BufferState::Announced);
            assert_eq!(b.filled_size, 0);
        })
        .unwrap();
        assert_eq!(core.queued_count(), 0);
        assert_eq!(core.await_delivery_count(), 0);
        assert_eq!(q.len(), 0);
        assert_eq!(core.num_delivered(), 0);
        core.revoke(b0).unwrap();
    }

    #[test]
    fn all_to_input_includes_filling_and_output_without_stale_delivery() {
        let core = DsCore::new();
        let q = Arc::new(EventQueue::new());
        core.set_event_queue(q.clone());
        let (b0, _) = announce(&core, 64);
        let (b1, _) = announce(&core, 64);
        core.queue_buffer(b0).unwrap();
        core.queue_buffer(b1).unwrap();
        core.start_acquisition(GENTL_INFINITE).unwrap();

        let t = core.begin_frame(12).unwrap(); // b0 Filling, b1 Queued
        core.frame_progress(t.token, 12, Some(meta()));
        core.flush(AcqQueueOp::AllToInput).unwrap();
        assert!(core
            .with_buffer(b0, |b| b.state == BufferState::Filling)
            .unwrap());
        // Transport still owns the pointer; release returns b0 to input.
        assert!(core.on_frame(t.token, 1, meta(), &[]).is_none());
        assert_eq!(core.queued_count(), 2);
        assert_eq!(core.await_delivery_count(), 0);
        assert_eq!(q.len(), 0);
        core.with_buffer(b0, |b| {
            assert_eq!(b.state, BufferState::Queued);
            assert_eq!(b.filled_size, 0);
            assert_eq!(b.data_size, 0);
            assert!(!b.new_data);
        })
        .unwrap();
    }

    #[test]
    fn abort_frame_incomplete_uses_frame_progress_and_meta() {
        let core = DsCore::new();
        let q = Arc::new(EventQueue::new());
        core.set_event_queue(q.clone());
        let (b0, _) = announce(&core, 64);
        core.queue_buffer(b0).unwrap();
        core.set_expected_payload_size(12);
        core.start_acquisition(GENTL_INFINITE).unwrap();

        let t = core.begin_frame(12).unwrap();
        let m = FrameMeta {
            chunk: Some(ChunkRegion {
                offset: 12,
                len: 16,
                layout_id: 1,
            }),
            ..meta()
        };
        core.frame_progress(t.token, 7, Some(m));
        core.abort_frame(t.token, true);
        assert_eq!(core.await_delivery_count(), 1);
        assert_eq!(core.queued_count(), 0);
        core.with_buffer(b0, |b| {
            assert_eq!(b.state, BufferState::Filled);
            assert!(b.incomplete);
            assert!(b.new_data);
            assert_eq!(b.filled_size, 7);
            assert_eq!(b.data_size, 12);
            let m = b.meta.unwrap();
            assert_eq!((m.width, m.height), (4, 3));
            assert_eq!(m.payload_bytes, Some(7));
            assert!(m.chunk.is_none());
        })
        .unwrap();
        assert!(matches!(q.wait(SHORT), WaitResult::Entry(e) if e.id == b0));
    }

    #[test]
    fn zero_copy_frame_progress_flags_oversized_delivery() {
        let core = DsCore::new();
        let (b0, _) = announce(&core, 16);
        core.queue_buffer(b0).unwrap();
        core.start_acquisition(GENTL_INFINITE).unwrap();
        let t = core.begin_frame(8).unwrap();
        let m = FrameMeta {
            width: 16,
            height: 2,
            ..meta()
        }; // 32 bytes
        core.frame_progress(t.token, 32, Some(m));
        assert_eq!(core.on_frame(t.token, 1, m, &[]), Some(b0));
        core.with_buffer(b0, |b| {
            assert!(b.data_larger_than_buffer());
            assert!(b.incomplete);
            assert_eq!(b.filled_size, 16);
            assert_eq!(b.data_size, 32);
        })
        .unwrap();
    }
}
