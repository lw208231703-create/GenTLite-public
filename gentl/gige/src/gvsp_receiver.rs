//! GVSP receiver: per-datagram reassembly of image blocks (leader +
//! payload packets + trailer) into announced buffers, plus the receive
//! thread reading the stream socket. Wire format: the GVSP section of
//! docs/10-protocol/gvcp-wirefacts.md (spec §24–25), codec in `gentl_gvcp::gvsp`.
//!
//! Reassembly is zero-copy: payload bytes are written directly into the
//! buffer reserved at the leader; core finalizes at the trailer. Packet
//! gaps enter the §16.7 resend window when the device supports it.

use std::collections::BTreeMap;
use std::io;
use std::net::{Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gentl_core::ds::{DsCore, FrameError, FrameMeta, FrameSink, FrameTarget};
use gentl_core::diag::LogLevel;
use gentl_gvcp::gvsp::*;
use gentl_gvcp::wire::{
    GEV_STATUS_NOT_YET_AVAILABLE, GEV_STATUS_PACKET_AND_PREV_REMOVED_FROM_MEMORY,
    GEV_STATUS_PACKET_REMOVED_FROM_MEMORY, GEV_STATUS_PACKET_UNAVAILABLE,
    GEV_STATUS_TEMPORARILY_UNAVAILABLE,
};
use gentl_gvcp::PacketResendSender;

/// Receive buffer size; covers the largest possible UDP datagram.
const RECV_BUF_LEN: usize = 65536;
/// Upper bound on packet ids touched by one RESEND_RANGE_ERROR datagram.
/// The wire fields are u32, but a range error only needs to drain the
/// block's actual missing intervals; anything larger is malformed.
const MAX_RESEND_RANGE_FILL: u64 = 1 << 20;
/// Socket read timeout: the poll cadence for stop/kill flags.
const SOCKET_TIMEOUT: Duration = Duration::from_millis(100);
/// §16.7.3 resend-window poll cadence: while a block has missing packets
/// the loop polls at 1 ms so requests go out promptly (QoI).
const RESEND_POLL: Duration = Duration::from_millis(1);
/// Grace period after a graceful stop request while waiting for the
/// in-flight block's trailer before giving up on it (GVSP has no explicit
/// block-cancel; OPEN-QUESTION Q18).
const STOP_GRACE: Duration = Duration::from_secs(2);

// §16.7.3 resend timing — the spec leaves the mechanism and timing to the
// implementation ("quality of implementation"); the values follow the
// Aravis ecosystem (src/arvgvstreamprivate.h), which interops with the
// broadest range of GigE Vision devices.
//
/// Initial window before the first PACKETRESEND request for a newly
/// detected gap (INITIAL_PACKET_TIMEOUT, 1000 µs in Aravis).
pub const INITIAL_PACKET_TIMEOUT: Duration = Duration::from_millis(1);
/// Re-request interval while a gap stays unfilled (PACKET_TIMEOUT, 20000 µs
/// in Aravis).
pub const PACKET_RESEND_INTERVAL: Duration = Duration::from_millis(20);
/// How long an incomplete block is kept for resends before it is dropped
/// (FRAME_RETENTION, 100000 µs in Aravis). Overridable via
/// `GENTLITE_GEV_FRAME_RETENTION_MS`.
pub const FRAME_RETENTION: Duration = Duration::from_millis(100);

/// §16.7 resend configuration of a reassembler/receive thread.
#[derive(Clone, Copy, Debug)]
pub struct ResendConfig {
    /// R-197ca: only when the device declared PACKETRESEND support and the
    /// operator did not disable it (`GENTLITE_GEV_RESEND=0`).
    pub enabled: bool,
    /// §16.7.3 QoI: how long to keep an incomplete block.
    pub frame_retention: Duration,
}

impl ResendConfig {
    /// The historical M2 behavior: gaps drop the block at the trailer.
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            frame_retention: FRAME_RETENTION,
        }
    }
}

/// §16.7 resend machinery handed to a receive thread: the fire-and-forget
/// sender on its own UDP socket (no control-channel mutex) plus this
/// channel's index and timing configuration. `None` in `receiver_loop`
/// means resend is disabled and gapped blocks are dropped.
pub struct ResendHandle {
    pub sender: PacketResendSender,
    pub channel: u16,
    pub config: ResendConfig,
}

/// Diagnostics counters (not the GenTL STREAM_INFO counters; those live in
/// `DsCore`). Published when the receive thread exits.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReceiverStats {
    pub datagrams: u64,
    /// Undecodable headers, unknown packet formats, trailer/block
    /// mismatches.
    pub malformed: u64,
    /// Packets arriving with the PACKET_RESEND flag set.
    pub resend_packets: u64,
    /// PACKETRESEND_CMD requests sent (§16.7).
    pub resend_requests: u64,
    /// Blocks that arrived with gaps, were kept for resends, and completed.
    pub resend_recovered: u64,
    /// Header-only §16.7.2 error packets (CR-205st) answering a resend.
    pub resend_unavailable: u64,
    /// Retransmitted packets for data already received (deduplicated
    /// before accounting — S-6, compliance/preflight-gige-u3v.md).
    pub duplicate_packets: u64,
    /// Packets marking that the transmitter dropped the previous block.
    pub prev_block_dropped_marks: u64,
    /// Payload/trailer packets outside any known block.
    pub orphan_packets: u64,
    /// Payloads, trailers or resend error replies carrying another block's
    /// id while a block is open (ignored without touching the open block).
    pub foreign_block_packets: u64,
    /// Socket datagrams discarded because their source IP is not the camera.
    pub ignored_datagrams: u64,
    /// Trailers that completed a block (delivered or dropped).
    pub frames_completed: u64,
    /// Completed blocks handed to the acquisition engine.
    pub frames_delivered: u64,
    /// Blocks dropped: in-block packet gaps or trailer mismatch.
    pub frames_dropped_incomplete: u64,
    /// Blocks dropped: input pool empty.
    pub frames_dropped_no_buffer: u64,
    /// Blocks dropped: announced buffer smaller than the payload.
    pub frames_dropped_too_small: u64,
    /// Blocks dropped: engine not grabbing.
    pub frames_dropped_not_acquiring: u64,
    /// Leaders rejected: unparseable.
    pub frames_dropped_unsupported: u64,
    /// Payload bytes written into buffers.
    pub payload_bytes: u64,
}

impl ReceiverStats {
    /// Add another receiver's counters into `self` (M3-4a multi-channel
    /// fan-out reporting: one stats set per channel, one sum per stream).
    pub fn merge(&mut self, other: &ReceiverStats) {
        self.datagrams += other.datagrams;
        self.malformed += other.malformed;
        self.resend_packets += other.resend_packets;
        self.resend_requests += other.resend_requests;
        self.resend_recovered += other.resend_recovered;
        self.resend_unavailable += other.resend_unavailable;
        self.duplicate_packets += other.duplicate_packets;
        self.prev_block_dropped_marks += other.prev_block_dropped_marks;
        self.orphan_packets += other.orphan_packets;
        self.foreign_block_packets += other.foreign_block_packets;
        self.ignored_datagrams += other.ignored_datagrams;
        self.frames_completed += other.frames_completed;
        self.frames_delivered += other.frames_delivered;
        self.frames_dropped_incomplete += other.frames_dropped_incomplete;
        self.frames_dropped_no_buffer += other.frames_dropped_no_buffer;
        self.frames_dropped_too_small += other.frames_dropped_too_small;
        self.frames_dropped_not_acquiring += other.frames_dropped_not_acquiring;
        self.frames_dropped_unsupported += other.frames_dropped_unsupported;
        self.payload_bytes += other.payload_bytes;
    }
}

/// One missing packet-id interval (inclusive ends) of the open block.
struct Gap {
    end: u32,
    /// §16.7.3 QoI: when the next PACKETRESEND request for this gap fires.
    next_request: Instant,
}

/// One open block being reassembled.
struct Block {
    block_id: u64,
    leader: ImageLeader,
    /// Payload bytes per full packet, inferred from the block's first
    /// payload packet (packet_id == 1, R-264st: ids run from 1): R-263st
    /// guarantees all full packets of a block are the same size, so the
    /// first payload is always a full packet. None until it arrives.
    stride: Option<usize>,
    /// Highest payload packet id seen (0 = none yet).
    highest_packet: u32,
    /// Payload bytes written so far (detects truncated blocks: the
    /// trailer cannot be told apart from a short last packet by ids
    /// alone, so the byte count must match the leader's expectation).
    bytes_written: usize,
    /// Missing packet-id intervals (§16.7), keyed by start id. A packet
    /// arriving with an id above highest+1 registers the skipped range;
    /// resends (or §16.7.2 error packets) drain it.
    gaps: BTreeMap<u32, Gap>,
    /// The trailer arrived while gaps were still open: the block stays
    /// alive for resends (§16.7) until the gaps drain or the frame
    /// retention expires. `trailer_body` remembers the trailer for the
    /// final validation once the block completes.
    trailer: bool,
    trailer_body: Vec<u8>,
    /// Set when a trailer-wait (resend) path engaged: the block counts as
    /// resend-recovered if it completes.
    resend_touched: bool,
    /// Leader arrival time: the frame-retention deadline (§16.7.3 QoI).
    opened_at: Instant,
    /// Unrecoverable by resending (a payload would overflow the buffer):
    /// dropped at the next decision point.
    overflow: bool,
    /// Reserved write target; `None` when the block is being dropped.
    target: Option<FrameTarget>,
}

fn frame_meta(l: &ImageLeader) -> FrameMeta {
    FrameMeta {
        timestamp: l.timestamp,
        pixel_format: l.pixel_format,
        width: l.size_x,
        height: l.size_y,
        delivered_height: None,
        offset_x: l.offset_x,
        offset_y: l.offset_y,
        padding_x: l.padding_x,
        padding_y: l.padding_y,
        payload_bytes: None,
        chunk: None,
    }
}

/// Pure reassembly state over a [`FrameSink`]; unit-testable without
/// sockets (feed it encoded datagrams).
///
/// Both GVSP header forms are accepted, discriminated per datagram by the
/// Extended ID bit (3.0 §24.2; see `gentl_gvcp::gvsp::GvspHeader::
/// decode_auto`): the 3.0 20-byte form and the 1.2 legacy 8-byte form
/// (1.2 §24 Fig 24-1, Q34/M3-9). The leader body is 36 bytes in both forms
/// (3.0 §25.2.1 Figure 25-2 and 1.2 §24 Fig 24-3); only the first u16
/// differs (field_id/field_count+payload_type vs reserved+payload_type).
/// The trailer body is identical in both.
///
/// The payload stride is always inferred from each block's first payload
/// packet (R-263st: full packets of a block are equal; only the last may
/// be short). An SCPS0-derived stride is deliberately not used: the SCPSx
/// packet_size semantics differ between header forms (48-byte header
/// budget at §36.58 vs 36-byte at 1.2 §27.46), and the register value may
/// lag what the wire actually carries (R-562st rounding is the device's
/// own), while the first packet measures the wire directly.
///
/// Packet-loss recovery is §16.7 PACKETRESEND: gaps are tracked per open
/// block, requests go out on `on_tick` (initial window
/// [`INITIAL_PACKET_TIMEOUT`], re-request every [`PACKET_RESEND_INTERVAL`],
/// give up after [`ResendConfig::frame_retention`]), and a block whose
/// trailer arrives with open gaps stays alive until the gaps drain or the
/// retention expires. With resend disabled the historical behavior
/// remains: a gap drops the block at the trailer.
pub struct GvspReassembler {
    block: Option<Block>,
    stats: ReceiverStats,
    resend: ResendConfig,
    /// Packet header form (EI) to use for PACKETRESEND_CMD: updated from
    /// every valid leader (§24.2); initialized from the device spec version.
    extended_ids: bool,
}

impl GvspReassembler {
    pub fn new() -> Self {
        Self::with_resend(ResendConfig::disabled())
    }

    pub fn with_resend(resend: ResendConfig) -> Self {
        Self::with_resend_mode(resend, true)
    }

    pub fn with_resend_mode(resend: ResendConfig, extended_ids: bool) -> Self {
        Self {
            block: None,
            stats: ReceiverStats::default(),
            resend,
            extended_ids,
        }
    }

    pub fn stats(&self) -> &ReceiverStats {
        &self.stats
    }

    pub fn extended_ids(&self) -> bool {
        self.extended_ids
    }

    pub fn note_ignored_datagram(&mut self) {
        self.stats.ignored_datagrams += 1;
    }

    /// A buffer is reserved for the current block.
    pub fn has_in_flight(&self) -> bool {
        self.block.as_ref().is_some_and(|b| b.target.is_some())
    }

    /// §16.7.3: the receive thread should poll fast (1 ms) while a resend
    /// window is open, so requests fire promptly and recovered blocks
    /// complete without waiting for the normal socket timeout.
    pub fn wants_fast_poll(&self) -> bool {
        self.resend.enabled
            && self
                .block
                .as_ref()
                .is_some_and(|b| !b.gaps.is_empty() && !b.overflow)
    }

    /// §16.7.3 resend scheduler, driven by the receive thread (and by the
    /// unit tests directly — no sockets involved). Fires one PACKETRESEND
    /// request per due gap via `emit(block_id, first, last)`; drops the
    /// block as incomplete once the frame retention expires.
    pub fn on_tick(&mut self, sink: &DsCore, now: Instant, emit: &mut dyn FnMut(u64, u32, u32)) {
        if !self.resend.enabled {
            return;
        }
        let mut expired = false;
        let mut due: Vec<(u64, u32, u32)> = Vec::new();
        {
            let Some(block) = &mut self.block else { return };
            if block.gaps.is_empty() || block.overflow {
                return;
            }
            if now.saturating_duration_since(block.opened_at) > self.resend.frame_retention {
                expired = true;
            } else {
                for (&start, gap) in block.gaps.iter() {
                    if now >= gap.next_request {
                        due.push((block.block_id, start, gap.end));
                    }
                }
                for (_, start, _) in &due {
                    if let Some(gap) = block.gaps.get_mut(start) {
                        gap.next_request = now + PACKET_RESEND_INTERVAL;
                    }
                }
            }
        }
        if expired {
            // §16.7.3 QoI: kept the block long enough; give up.
            self.stats.frames_dropped_incomplete += 1;
            self.abandon_block(sink, false);
            return;
        }
        for (block_id, start, end) in due {
            emit(block_id, start, end);
            self.stats.resend_requests += 1;
        }
    }

    /// End the current block without a trailer.
    pub fn abandon_block(&mut self, sink: &DsCore, incomplete_to_output: bool) {
        if let Some(block) = self.block.take() {
            if let Some(target) = block.target {
                sink.abort_frame(target.token, incomplete_to_output);
            }
        }
    }

    /// Process one GVSP datagram, in either header form (§24.2 EI bit,
    /// 1.2 §24 Fig 24-1 — see [`GvspHeader::decode_auto`]).
    pub fn on_datagram(&mut self, sink: &DsCore, dgram: &[u8]) {
        self.stats.datagrams += 1;
        let Some((hdr, header_len)) = GvspHeader::decode_auto(dgram) else {
            self.stats.malformed += 1;
            return;
        };
        let body = &dgram[header_len..];
        if hdr.flag & GEV_FLAG_PACKET_RESEND != 0 {
            // §16.7.2 (CR-204st): a retransmitted packet is counted, then
            // processed like any other packet.
            self.stats.resend_packets += 1;
        }
        if hdr.flag & GEV_FLAG_PREVIOUS_BLOCK_DROPPED != 0 {
            self.stats.prev_block_dropped_marks += 1;
        }
        match hdr.packet_format {
            PACKET_FORMAT_DATA_LEADER => self.on_leader(sink, &hdr, body),
            PACKET_FORMAT_DATA_PAYLOAD => self.on_payload(sink, &hdr, body),
            PACKET_FORMAT_DATA_TRAILER => self.on_trailer(sink, &hdr, body),
            _ => self.stats.malformed += 1, // H.264/multi-part/GenDC: not in M2
        }
    }

    fn on_leader(&mut self, sink: &DsCore, hdr: &GvspHeader, body: &[u8]) {
        // The previous block ended without a trailer: incomplete.
        if self.block.is_some() {
            self.stats.frames_dropped_incomplete += 1;
            self.abandon_block(sink, false);
        }
        // Both leader bodies are 36 bytes (3.0 §25.2.1 Figure 25-2 and
        // 1.2 §24 Fig 24-3); only the first u16 differs: field_id/
        // field_count+payload_type vs reserved+payload_type.
        let leader = if hdr.extended_id {
            ImageLeader::decode(body)
        } else {
            ImageLeader::decode_legacy(body)
        };
        let Some(leader) = leader else {
            self.stats.frames_dropped_unsupported += 1;
            return;
        };
        self.extended_ids = hdr.extended_id;
        // Extended-chunk blocks carry image + chunk data; their total valid
        // payload is only known at the trailer (see deliver). Keep the XML
        // PayloadSize hint until then instead of shrinking it to image-only.
        let expected = frame_meta(&leader).payload_bytes();
        if !leader.is_extended_chunk() {
            sink.set_expected_payload_size(expected.unwrap_or(0));
        }
        // Pixel formats without a known bytes-per-pixel value are still
        // reassembled: payload placement is stride-based (format
        // independent) and completion is decided by the trailer. The
        // expected byte count is unknown, so the size check at the trailer
        // is skipped for such frames — a truncated tail is undetectable
        // (capability loss, docs/00-governance/OPEN-QUESTIONS.md Q21). begin_frame(0)
        // disables the up-front size gate; capacity is still enforced per
        // packet below (a buffer that cannot hold the frame is dropped at
        // the trailer).
        let target = match sink.begin_frame(expected.unwrap_or(0)) {
            Ok(t) => Some(t),
            Err(FrameError::QueueEmpty) => {
                self.stats.frames_dropped_no_buffer += 1;
                None
            }
            Err(FrameError::TooSmall) => {
                self.stats.frames_dropped_too_small += 1;
                None
            }
            Err(FrameError::NotAcquiring) => {
                self.stats.frames_dropped_not_acquiring += 1;
                None
            }
        };
        self.block = Some(Block {
            block_id: hdr.block_id,
            leader,
            stride: None,
            highest_packet: 0,
            bytes_written: 0,
            gaps: BTreeMap::new(),
            trailer: false,
            trailer_body: Vec::new(),
            resend_touched: false,
            opened_at: Instant::now(),
            overflow: false,
            target,
        });
    }

    /// §16.7.2 (CR-205st): a header-only payload packet carrying a
    /// Table 16-2 error status marks the requested packet(s)
    /// unrecoverable; the gap it belongs to is closed and the block either
    /// completes or — with further gaps — waits for the rest.
    fn on_unrecoverable(&mut self, sink: &DsCore, hdr: &GvspHeader, and_previous: bool) {
        self.stats.resend_unavailable += 1;
        let completed = if and_previous {
            // AND_PREV_REMOVED_FROM_MEMORY: everything up to this id is gone.
            let ids: Vec<u32> = match &self.block {
                Some(b) => b
                    .gaps
                    .iter()
                    .flat_map(|(&s, g)| s..=g.end.min(hdr.packet_id))
                    .collect(),
                None => Vec::new(),
            };
            let mut done = false;
            if let Some(block) = &mut self.block {
                for id in ids {
                    done = fill_packet(block, id);
                }
            }
            done
        } else {
            match &mut self.block {
                Some(block) => fill_packet(block, hdr.packet_id),
                None => false,
            }
        };
        if completed {
            self.complete(sink);
        }
    }

    /// §16.7.2 Table 16-2 NOT_YET_AVAILABLE / TEMPORARILY_UNAVAILABLE: push
    /// the matching gap's next retry out by PACKET_RESEND_INTERVAL and keep
    /// the block open (retention expiry in on_tick is still the bound).
    fn defer_gap(&mut self, packet_id: u32) {
        self.stats.resend_unavailable += 1;
        let Some(block) = &mut self.block else {
            return;
        };
        let containing = block
            .gaps
            .range(..=packet_id)
            .next_back()
            .filter(|(_, g)| packet_id <= g.end)
            .map(|(&start, _)| start);
        if let Some(start) = containing {
            if let Some(gap) = block.gaps.get_mut(&start) {
                gap.next_request = Instant::now() + PACKET_RESEND_INTERVAL;
            }
        }
    }

    /// A resend-filled block became complete: run the trailer-time
    /// validation and deliver.
    fn complete(&mut self, sink: &DsCore) {
        let Some(block) = self.block.take() else {
            return;
        };
        let trailer_body = block.trailer_body.clone();
        self.deliver(sink, &block, &trailer_body);
    }

    fn on_payload(&mut self, sink: &DsCore, hdr: &GvspHeader, body: &[u8]) {
        if self
            .block
            .as_ref()
            .is_some_and(|block| block.block_id != hdr.block_id)
        {
            // A late or interleaved packet of another block must neither be
            // written at its packet offset nor close/register current gaps.
            self.stats.foreign_block_packets += 1;
            return;
        }
        if hdr.packet_id == 0 {
            self.stats.malformed += 1; // packet_id 0 is the leader
            return;
        }
        if body.is_empty() {
            // §16.7.2 (CR-205st): a header-only error answer. 0x8010 and
            // 0x8014 are temporary: the packet may still be in camera memory
            // later, so defer the gap retry instead of closing the gap.
            match hdr.status {
                GEV_STATUS_PACKET_UNAVAILABLE
                | GEV_STATUS_PACKET_AND_PREV_REMOVED_FROM_MEMORY
                | GEV_STATUS_PACKET_REMOVED_FROM_MEMORY => {
                    let and_previous = hdr.status == GEV_STATUS_PACKET_AND_PREV_REMOVED_FROM_MEMORY;
                    self.on_unrecoverable(sink, hdr, and_previous);
                }
                GEV_STATUS_NOT_YET_AVAILABLE | GEV_STATUS_TEMPORARILY_UNAVAILABLE => {
                    self.defer_gap(hdr.packet_id);
                }
                _ => self.stats.malformed += 1,
            }
            return;
        }
        // CO-206st / CR-207sr: RESEND_RANGE_ERROR — the whole requested
        // range is unrecoverable; the body carries last_packet_id32 and no
        // data.
        if hdr.flag & GEV_FLAG_RESEND_RANGE_ERROR != 0 {
            if body.len() < 4 {
                self.stats.malformed += 1;
                return;
            }
            let last = u32::from_be_bytes([body[0], body[1], body[2], body[3]])
                .max(hdr.packet_id);
            self.stats.resend_unavailable += 1;
            // Only the block's actual missing intervals matter: an error
            // datagram naming a huge range (u32 fields!) must not make the
            // receive thread iterate billions of ids synchronously.
            let mut drop_block = false;
            let completed = match &mut self.block {
                Some(block) => {
                    let mut plan: Vec<(u32, u32)> = Vec::new();
                    let mut total = 0u64;
                    for (&start, gap) in block.gaps.range(..=last) {
                        let a = start.max(hdr.packet_id);
                        let b = gap.end.min(last);
                        if a <= b {
                            total += u64::from(b - a) + 1;
                            plan.push((a, b));
                        }
                    }
                    if total > MAX_RESEND_RANGE_FILL {
                        block.overflow = true;
                        drop_block = true;
                        false
                    } else {
                        let mut done = false;
                        for (a, b) in plan {
                            for id in a..=b {
                                done = fill_packet(block, id);
                            }
                        }
                        done
                    }
                }
                None => false,
            };
            if drop_block {
                self.abandon_block(sink, true);
                return;
            }
            if completed {
                self.complete(sink);
            }
            return;
        }
        let now = Instant::now();
        let completed = {
            let Some(block) = &mut self.block else {
                self.stats.orphan_packets += 1;
                return;
            };
            let in_gap = in_gap(block, hdr.packet_id);
            if !in_gap && hdr.packet_id <= block.highest_packet {
                // S-6 (compliance/preflight-gige-u3v.md): a retransmitted
                // copy of a packet already accounted for is discarded
                // BEFORE any byte counting — duplicates must not inflate
                // bytes_written.
                self.stats.duplicate_packets += 1;
                return;
            }
            let stride = match block.stride {
                Some(s) => s,
                None => {
                    if hdr.packet_id == 1 {
                        block.stride = Some(body.len());
                        body.len()
                    } else {
                        // Cannot locate the data without a stride.
                        self.stats.malformed += 1;
                        return;
                    }
                }
            };
            // In-block gap registration by packet id sequence (§24: ids
            // run from 1 without holes).
            let prev_highest = block.highest_packet;
            if !in_gap {
                if prev_highest == 0 {
                    register_gap(block, 1, hdr.packet_id - 1, now);
                } else if hdr.packet_id > prev_highest + 1 {
                    register_gap(block, prev_highest + 1, hdr.packet_id - 1, now);
                }
            }
            block.highest_packet = block.highest_packet.max(hdr.packet_id);
            let Some((base, capacity)) = block.target.as_ref().map(|t| (t.base, t.capacity)) else {
                // Dropping block: payloads counted, not written — but a
                // resend still closes its gap so completion can be told
                // apart from a vanished block.
                if in_gap {
                    fill_packet(block, hdr.packet_id);
                }
                return;
            };
            let Some(offset) = (hdr.packet_id as usize)
                .checked_sub(1)
                .and_then(|k| k.checked_mul(stride))
            else {
                block.overflow = true;
                return;
            };
            if offset >= capacity {
                block.overflow = true;
                return;
            }
            let n = body.len().min(capacity - offset);
            if n < body.len() {
                block.overflow = true; // would overflow the buffer
            }
            // SAFETY: `base` is exclusively reserved for this block until
            // the paired on_frame/abort_frame; offset+n <= capacity.
            unsafe {
                std::ptr::copy_nonoverlapping(body.as_ptr(), base.add(offset), n);
            }
            block.bytes_written += n;
            self.stats.payload_bytes += n as u64;
            if let Some(t) = block.target.as_ref() {
                sink.frame_progress(
                    t.token,
                    block.bytes_written,
                    Some(progress_meta(block)),
                );
            }
            if in_gap {
                fill_packet(block, hdr.packet_id)
            } else {
                false
            }
        };
        if completed {
            self.complete(sink);
        }
    }

    fn on_trailer(&mut self, sink: &DsCore, hdr: &GvspHeader, body: &[u8]) {
        let Some(current) = self.block.as_ref() else {
            self.stats.orphan_packets += 1;
            return;
        };
        if current.block_id != hdr.block_id {
            // A trailer of another block says nothing about the open block:
            // ignore it and let block `block_id` finish on its own trailer or
            // retention timeout.
            self.stats.foreign_block_packets += 1;
            return;
        }
        let mut block = self.block.take().expect("block checked");
        if block.target.is_none() {
            return; // dropping block: already counted at the leader
        }
        // The trailer's packet_id is the next id after the last payload
        // (R-264st sequence): any id between the highest payload seen and
        // it never arrived — register the tail gap. Without this, a lost
        // tail would look "complete but short" instead of recoverable.
        let tail_from = block.highest_packet + 1;
        if hdr.packet_id > tail_from {
            register_gap(&mut block, tail_from, hdr.packet_id - 1, Instant::now());
        }
        if block.overflow {
            self.stats.frames_dropped_incomplete += 1;
            if let Some(target) = block.target.as_ref() {
                sink.abort_frame(target.token, false);
            }
            return;
        }
        if !block.gaps.is_empty() && self.resend.enabled {
            // §16.7: the trailer only ends the block's *new* packets —
            // keep it open for resends until the gaps drain or the frame
            // retention expires (on_tick).
            block.trailer = true;
            block.trailer_body = body.to_vec();
            block.resend_touched = true;
            if let Some(t) = block.target.as_ref() {
                sink.frame_progress(t.token, block.bytes_written, Some(progress_meta(&block)));
            }
            self.block = Some(block);
            return;
        }
        self.deliver(sink, &block, body);
    }

    /// Trailer-time delivery of a taken block: validate and hand the
    /// completed block to the engine.
    fn deliver(&mut self, sink: &DsCore, block: &Block, trailer_body: &[u8]) {
        // The reservation token routes the completion to this block's buffer
        // (several channels of one DataStream may have frames in flight).
        let Some(token) = block.target.as_ref().map(|t| t.token) else {
            return;
        };
        if !block.gaps.is_empty() {
            // Never deliver a gapped block as complete — with resend off (or
            // an unknown PFNC whose size cannot be checked) missing packets
            // would otherwise look like a valid short/complete frame.
            self.stats.frames_dropped_incomplete += 1;
            gentl_core::diag_log!(
                LogLevel::Debug,
                "gige-stream",
                "block {} dropped incomplete with {} open gaps",
                block.block_id,
                block.gaps.len()
            );
            sink.abort_frame(token, false);
            return;
        }
        // Trailer sanity: the delivered row count must match the leader,
        // and the accumulated payload must reach the expected size (catches
        // blocks whose tail packets never arrived). Unknown formats cannot
        // be checked this way (Q21).
        //
        // Extended chunk mode (§25.1): the payload is the image chunk
        // (image data padded to 4 bytes, then its 8-byte tag) followed by
        // chunk data whose length the trailer reports; the block may carry
        // packet padding after it, so bytes_written may exceed the valid
        // payload. GenTL then reports the chunk block separately
        // (§6.3.5.13) instead of folding it into the image payload.
        let mut chunk = None;
        let valid = if block.leader.is_extended_chunk() {
            match decode_image_extended_trailer_body(trailer_body) {
                Some((size_y, chunk_len, layout_id)) => {
                    // Variable frame size also applies to extended-chunk
                    // blocks: size_y may be below the leader height.
                    let rows = size_y.min(block.leader.size_y);
                    let mut image_meta = frame_meta(&block.leader);
                    image_meta.delivered_height = Some(rows);
                    let image_bytes = image_meta.delivered_payload_bytes().unwrap_or(0);
                    let chunk_start = align4(image_bytes) + 8;
                    let total_valid = chunk_start + usize::try_from(chunk_len).unwrap_or(0);
                    if chunk_len > 0 && block.bytes_written >= total_valid {
                        chunk = Some(gentl_core::ds::ChunkRegion {
                            offset: chunk_start,
                            len: chunk_len as usize,
                            layout_id: u64::from(layout_id),
                        });
                    }
                    (Some(size_y > 0 && size_y <= block.leader.size_y), total_valid)
                }
                None => (Some(false), block.bytes_written),
            }
        } else {
            (
                Some(
                    decode_image_trailer_body(trailer_body)
                        .map(|size_y| size_y > 0 && size_y <= block.leader.size_y)
                        .unwrap_or(false),
                ),
                frame_meta(&block.leader).payload_bytes().unwrap_or(block.bytes_written),
            )
        };
        let (rows_ok, valid_bytes) = valid;
        let leader_payload = frame_meta(&block.leader).payload_bytes();
        let (size_ok, delivered_height) = if block.leader.is_extended_chunk() {
            (
                block.bytes_written >= valid_bytes,
                if let Some((size_y, _, _)) = decode_image_extended_trailer_body(trailer_body) {
                    if size_y > 0 && size_y < block.leader.size_y { Some(size_y) } else { None }
                } else { None },
            )
        } else {
            match decode_image_trailer_body(trailer_body) {
                Some(size_y) if size_y <= block.leader.size_y && size_y > 0 => {
                    if size_y == block.leader.size_y {
                        (
                            leader_payload
                                .map(|expected| expected == block.bytes_written)
                                .unwrap_or(true),
                            None,
                        )
                    } else {
                        // Variable frame size: trailer size_y is the actual
                        // row count; the payload must match that row count
                        // exactly (a 1-byte "frame" must not pass as two
                        // complete rows).
                        let actual = gentl_core::pixfmt::payload_size(
                            block.leader.pixel_format,
                            block.leader.size_x,
                            size_y,
                        )
                        .map(|bytes| {
                            bytes
                                + usize::try_from(block.leader.padding_x)
                                    .unwrap_or(0)
                                    * size_y as usize
                                + usize::try_from(block.leader.padding_y).unwrap_or(0)
                        });
                        let size_ok = match actual {
                            Some(expected) => block.bytes_written == expected,
                            None => {
                                block.bytes_written > 0
                                    && leader_payload
                                        .map(|max| block.bytes_written <= max)
                                        .unwrap_or(true)
                            }
                        };
                        (size_ok, Some(size_y))
                    }
                }
                _ => (false, None),
            }
        };
        if rows_ok != Some(true) || !size_ok {
            // Gapped/broken blocks are dropped instead of delivering
            // incomplete buffers; the reserved buffer returns to the
            // input pool.
            self.stats.frames_dropped_incomplete += 1;
            sink.abort_frame(token, false);
            return;
        }
        let mut meta = frame_meta(&block.leader);
        meta.payload_bytes = Some(valid_bytes.min(block.bytes_written));
        meta.delivered_height = delivered_height;
        meta.chunk = chunk;
        if block.leader.is_extended_chunk() {
            sink.set_expected_payload_size(meta.payload_bytes.unwrap_or(0));
        }
        if sink.on_frame(token, block.block_id, meta, &[]).is_some() {
            self.stats.frames_delivered += 1;
            if block.resend_touched {
                self.stats.resend_recovered += 1;
            }
        }
        self.stats.frames_completed += 1;
    }
}

/// Frame metadata for `frame_progress`, carrying the trailer's actual row
/// count once a variable-height trailer has arrived for this block.
fn progress_meta(block: &Block) -> FrameMeta {
    let mut meta = frame_meta(&block.leader);
    if block.trailer {
        let trailer_rows = decode_image_extended_trailer_body(&block.trailer_body)
            .map(|(rows, _, _)| rows)
            .or_else(|| decode_image_trailer_body(&block.trailer_body));
        if let Some(rows) = trailer_rows {
            if rows > 0 && rows < block.leader.size_y {
                meta.delivered_height = Some(rows);
            }
        }
    }
    meta
}

/// Round a byte count up to the 4-byte chunk-tag alignment (§24.4: chunk
/// data is padded so the chunk ID/length tag stays 32-bit aligned).
fn align4(n: usize) -> usize {
    (n + 3) & !3
}

/// Is `id` inside one of the block's missing intervals?
fn in_gap(block: &Block, id: u32) -> bool {    block
        .gaps
        .range(..=id)
        .next_back()
        .is_some_and(|(_, g)| id <= g.end)
}

/// Register a missing interval [start, end] (inclusive). The first
/// §16.7.3 resend request fires after the initial window.
fn register_gap(block: &mut Block, start: u32, end: u32, now: Instant) {
    if start == 0 || start > end {
        return;
    }
    block.gaps.insert(
        start,
        Gap {
            end,
            next_request: now + INITIAL_PACKET_TIMEOUT,
        },
    );
}

/// Remove one packet id from the missing set (it arrived, or the device
/// declared it unrecoverable, §16.7.2). Returns true when the block just
/// became complete (trailer seen, nothing missing, deliverable).
fn fill_packet(block: &mut Block, id: u32) -> bool {
    let containing = block
        .gaps
        .range(..=id)
        .next_back()
        .filter(|(_, g)| id <= g.end)
        .map(|(&s, _)| s);
    if let Some(start) = containing {
        let (end, next_request) = {
            let g = &block.gaps[&start];
            (g.end, g.next_request)
        };
        if start == id && end == id {
            block.gaps.remove(&start);
        } else if start == id {
            block.gaps.remove(&start);
            block.gaps.insert(id + 1, Gap { end, next_request });
        } else if end == id {
            block.gaps.get_mut(&start).expect("gap start").end = id - 1;
        } else {
            block.gaps.get_mut(&start).expect("gap start").end = id - 1;
            block.gaps.insert(id + 1, Gap { end, next_request });
        }
    }
    block.trailer && block.gaps.is_empty() && block.target.is_some() && !block.overflow
}

fn parse_watchdog_ms(raw: Option<&str>) -> Duration {
    raw.and_then(|s| s.trim().parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(Duration::ZERO)
}

fn stream_watchdog() -> Duration {
    parse_watchdog_ms(std::env::var("GENTLITE_GEV_STREAM_WATCHDOG_MS").ok().as_deref())
}

#[cfg(not(target_os = "linux"))]
fn from_expected_source(src: &std::net::SocketAddr, expected_src: Option<Ipv4Addr>) -> bool {
    match expected_src {
        Some(ip) => src.ip() == std::net::IpAddr::V4(ip),
        None => true,
    }
}

fn run_resend_tick(reasm: &mut GvspReassembler, sink: &DsCore, resend: &Option<ResendHandle>) {
    // on_tick only acts while a block has open (non-overflow) gaps.
    if !reasm.wants_fast_poll() {
        return;
    }
    if let Some(h) = resend {
        let extended_ids = reasm.extended_ids();
        reasm.on_tick(sink, Instant::now(), &mut |block_id, first, last| {
            gentl_core::diag_log!(
                LogLevel::Debug,
                "gige-stream",
                "packetresend ch={} block={} first={} last={} ei={}",
                h.channel,
                block_id,
                first,
                last,
                extended_ids
            );
            h.sender
                .send(h.channel, block_id, first, last, extended_ids);
        });
    }
}

fn check_stop(
    reasm: &mut GvspReassembler,
    sink: &DsCore,
    stop: &AtomicBool,
    kill: &AtomicBool,
    stop_since: &mut Option<Instant>,
) -> bool {
    if stop.load(Ordering::Relaxed) {
        let since = *stop_since.get_or_insert_with(Instant::now);
        if !reasm.has_in_flight() || kill.load(Ordering::Relaxed) || since.elapsed() > STOP_GRACE {
            reasm.abandon_block(sink, true);
            return true;
        }
    }
    false
}

fn watchdog_expired(last_rx: Instant, watchdog: Duration) -> bool {
    !watchdog.is_zero() && last_rx.elapsed() >= watchdog
}

fn poll_wait_duration(fast: bool, last_rx: Instant, watchdog: Duration) -> Duration {
    let base = if fast { RESEND_POLL } else { SOCKET_TIMEOUT };
    if watchdog.is_zero() {
        return base;
    }
    let remain = watchdog.saturating_sub(last_rx.elapsed());
    base.min(remain).max(Duration::from_millis(1))
}

/// Receive thread: batched `recvmmsg` on Linux and `recv_from` elsewhere.
/// A graceful stop lets the in-flight block finish (its trailer still
/// arrives); a kill aborts it incomplete; both fall back to abandoning the
/// block after [`STOP_GRACE`].
#[allow(clippy::too_many_arguments)]
pub fn receiver_loop(
    socket: UdpSocket,
    sink: Arc<DsCore>,
    stop: Arc<AtomicBool>,
    kill: Arc<AtomicBool>,
    stats_out: Arc<Mutex<ReceiverStats>>,
    stream: Arc<crate::stream::GevDataStream>,
    resend: Option<ResendHandle>,
    expected_src: Option<Ipv4Addr>,
    initial_extended_ids: bool,
) {
    let resend_cfg = resend
        .as_ref()
        .map(|h| h.config)
        .unwrap_or_else(ResendConfig::disabled);
    let mut reasm = GvspReassembler::with_resend_mode(resend_cfg, initial_extended_ids);
    let watchdog = stream_watchdog();
    let mut last_rx = Instant::now();
    let mut stop_since: Option<Instant> = None;

    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let _ = socket.set_nonblocking(true);
        const BATCH: usize = 16;
        let fd = socket.as_raw_fd();
        let mut slab: Vec<Box<[u8]>> = (0..BATCH).map(|_| vec![0u8; RECV_BUF_LEN].into()).collect();
        let mut addrs: Vec<libc::sockaddr_storage> =
            (0..BATCH).map(|_| unsafe { std::mem::zeroed() }).collect();
        let mut iovecs: Vec<libc::iovec> = slab
            .iter_mut()
            .map(|b| libc::iovec {
                iov_base: b.as_mut_ptr().cast(),
                iov_len: RECV_BUF_LEN,
            })
            .collect();
        let mut msgs: Vec<libc::mmsghdr> = (0..BATCH)
            .map(|i| libc::mmsghdr {
                msg_hdr: libc::msghdr {
                    msg_name: (&mut addrs[i] as *mut libc::sockaddr_storage).cast(),
                    msg_namelen: std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t,
                    msg_iov: &mut iovecs[i] as *mut libc::iovec,
                    msg_iovlen: 1,
                    msg_control: std::ptr::null_mut(),
                    msg_controllen: 0,
                    msg_flags: 0,
                },
                msg_len: 0,
            })
            .collect();

        loop {
            if check_stop(&mut reasm, &sink, &stop, &kill, &mut stop_since) {
                break;
            }
            run_resend_tick(&mut reasm, &sink, &resend);

            let timeout_ms: i32 = poll_wait_duration(
                reasm.wants_fast_poll(),
                last_rx,
                watchdog,
            )
            .as_millis()
            .min(i32::MAX as u128) as i32;
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let polled = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if polled < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                diag_log_warn("poll failed", &err);
                reasm.abandon_block(&sink, true);
                stream.on_receiver_fatal();
                break;
            }

            if polled > 0 && pfd.revents & (libc::POLLIN | libc::POLLERR) != 0 {
                loop {
                    for m in &mut msgs {
                        m.msg_len = 0;
                        m.msg_hdr.msg_flags = 0;
                        m.msg_hdr.msg_namelen =
                            std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
                    }
                    let n = unsafe {
                        libc::recvmmsg(
                            fd,
                            msgs.as_mut_ptr(),
                            BATCH as u32,
                            libc::MSG_DONTWAIT,
                            std::ptr::null_mut(),
                        )
                    };
                    if n <= 0 {
                        if n < 0 {
                            let err = io::Error::last_os_error();
                            let code = err.raw_os_error().unwrap_or(0);
                            if code != libc::EAGAIN && code != libc::EWOULDBLOCK && code != libc::EINTR
                            {
                                diag_log_warn("recvmmsg failed", &err);
                                reasm.abandon_block(&sink, true);
                                stream.on_receiver_fatal();
                                *stats_out.lock().unwrap() = reasm.stats().clone();
                                return;
                            }
                        }
                        break;
                    }
                    for i in 0..n as usize {
                        let src = peer_addr(&msgs[i].msg_hdr);
                        let accepted = match (expected_src, src) {
                            (Some(ip), Some(got)) => got == ip,
                            (Some(_), None) => false,
                            (None, _) => true,
                        };
                        if !accepted {
                            reasm.note_ignored_datagram();
                            continue;
                        }
                        // Fire due resends before an incoming datagram (e.g.
                        // the next leader) can retire the gapped block.
                        run_resend_tick(&mut reasm, &sink, &resend);
                        let len = (msgs[i].msg_len as usize).min(RECV_BUF_LEN);
                        reasm.on_datagram(&sink, &slab[i][..len]);
                    }
                    last_rx = Instant::now();
                    run_resend_tick(&mut reasm, &sink, &resend);
                    if check_stop(&mut reasm, &sink, &stop, &kill, &mut stop_since) {
                        *stats_out.lock().unwrap() = reasm.stats().clone();
                        return;
                    }
                }
            }

            if watchdog_expired(last_rx, watchdog) {
                gentl_core::diag_log!(
                    LogLevel::Warn,
                    "gige-stream",
                    "GVSP watchdog expired after {:?} without packets from camera",
                    watchdog
                );
                reasm.abandon_block(&sink, true);
                stream.on_receiver_fatal();
                break;
            }
        }
        *stats_out.lock().unwrap() = reasm.stats().clone();
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = socket.set_read_timeout(Some(SOCKET_TIMEOUT));
        let mut buf = vec![0u8; RECV_BUF_LEN];
        loop {
            if check_stop(&mut reasm, &sink, &stop, &kill, &mut stop_since) {
                break;
            }
            run_resend_tick(&mut reasm, &sink, &resend);
            let _ = socket.set_read_timeout(Some(poll_wait_duration(
                reasm.wants_fast_poll(),
                last_rx,
                watchdog,
            )));
            match socket.recv_from(&mut buf) {
                Ok((n, src)) => {
                    if from_expected_source(&src, expected_src) {
                        // Emit due resends before processing a datagram that
                        // might abandon the open block (next leader).
                        run_resend_tick(&mut reasm, &sink, &resend);
                        reasm.on_datagram(&sink, &buf[..n]);
                        last_rx = Instant::now();
                    } else {
                        reasm.note_ignored_datagram();
                    }
                }
                Err(e)
                    if e.kind() == io::ErrorKind::TimedOut
                        || e.kind() == io::ErrorKind::WouldBlock =>
                {}
                Err(e) => {
                    diag_log_warn("GVSP socket receive failed", &e);
                    reasm.abandon_block(&sink, true);
                    stream.on_receiver_fatal();
                    break;
                }
            }
            run_resend_tick(&mut reasm, &sink, &resend);
            if watchdog_expired(last_rx, watchdog) {
                gentl_core::diag_log!(
                    LogLevel::Warn,
                    "gige-stream",
                    "GVSP watchdog expired after {:?} without packets from camera",
                    watchdog
                );
                reasm.abandon_block(&sink, true);
                stream.on_receiver_fatal();
                break;
            }
        }
        *stats_out.lock().unwrap() = reasm.stats().clone();
    }
}

fn diag_log_warn(op: &str, err: &io::Error) {
    gentl_core::diag_log!(LogLevel::Warn, "gige-stream", "{}: {}", op, err);
}

#[cfg(target_os = "linux")]
fn peer_addr(hdr: &libc::msghdr) -> Option<Ipv4Addr> {
    if hdr.msg_namelen < std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t
        || hdr.msg_name.is_null()
    {
        return None;
    }
    unsafe {
        let sa = hdr.msg_name as *const libc::sockaddr_in;
        if (*sa).sin_family as i32 != libc::AF_INET {
            return None;
        }
        Some(Ipv4Addr::from(u32::from_be((*sa).sin_addr.s_addr)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gentl_core::ds::{AcqQueueOp, BufferState, GENTL_INFINITE};
    use gentl_core::pixfmt;

    const W: u32 = 6;
    const H: u32 = 4;
    const PF: u32 = pixfmt::PFNC_MONO8;
    const PAYLOAD: usize = (W * H) as usize; // 24 bytes
    const CHUNK: usize = 10; // 3 packets: 10 + 10 + 4

    fn leader_dgram(block_id: u64, ts: u64) -> Vec<u8> {
        let hdr = GvspHeader {
            status: 0,
            flag: 0,
            extended_id: true,
            packet_format: PACKET_FORMAT_DATA_LEADER,
            block_id,
            packet_id: 0,
        };
        let mut h = [0u8; GVSP_HEADER_LEN];
        hdr.encode(&mut h);
        let leader = ImageLeader {
            field_id: 0,
            field_count: 0,
            payload_type: gentl_gvcp::gvsp::PAYLOAD_TYPE_IMAGE,
            timestamp: ts,
            pixel_format: PF,
            size_x: W,
            size_y: H,
            offset_x: 0,
            offset_y: 0,
            padding_x: 0,
            padding_y: 0,
        };
        let mut v = h.to_vec();
        v.extend_from_slice(&encode_image_leader_body(&leader));
        v
    }

    fn payload_dgram(block_id: u64, packet_id: u32, data: &[u8]) -> Vec<u8> {
        let hdr = GvspHeader {
            status: 0,
            flag: 0,
            extended_id: true,
            packet_format: PACKET_FORMAT_DATA_PAYLOAD,
            block_id,
            packet_id,
        };
        let mut h = [0u8; GVSP_HEADER_LEN];
        hdr.encode(&mut h);
        let mut v = h.to_vec();
        v.extend_from_slice(data);
        v
    }

    fn trailer_dgram(block_id: u64) -> Vec<u8> {
        // packet_id = last payload id + 1, per the R-264st sequence — the
        // receiver derives the expected packet count from it.
        let hdr = GvspHeader {
            status: 0,
            flag: 0,
            extended_id: true,
            packet_format: PACKET_FORMAT_DATA_TRAILER,
            block_id,
            packet_id: 4, // the test frame has 3 payload packets
        };
        let mut h = [0u8; GVSP_HEADER_LEN];
        hdr.encode(&mut h);
        let mut v = h.to_vec();
        v.extend_from_slice(&encode_image_trailer_body(H));
        v
    }

    fn trailer_dgram_height(block_id: u64, size_y: u32, next_packet_id: u32) -> Vec<u8> {
        let hdr = GvspHeader {
            status: 0,
            flag: 0,
            extended_id: true,
            packet_format: PACKET_FORMAT_DATA_TRAILER,
            block_id,
            packet_id: next_packet_id,
        };
        let mut h = [0u8; GVSP_HEADER_LEN];
        hdr.encode(&mut h);
        let mut v = h.to_vec();
        v.extend_from_slice(&encode_image_trailer_body(size_y));
        v
    }

    /// A full frame as the wire carries it.
    fn frame(block_id: u64, pattern_seed: u8) -> Vec<Vec<u8>> {
        let payload: Vec<u8> = (0..PAYLOAD).map(|i| i as u8 ^ pattern_seed).collect();
        let mut d = vec![leader_dgram(block_id, u64::from(pattern_seed))];
        for (i, chunk) in payload.chunks(CHUNK).enumerate() {
            d.push(payload_dgram(block_id, (i + 1) as u32, chunk));
        }
        d.push(trailer_dgram(block_id));
        d
    }

    fn started_sink() -> (Arc<DsCore>, u64) {
        let core = Arc::new(DsCore::new());
        let backing: Vec<u8> = vec![0; 4096];
        let id = core
            .announce_external(
                backing.leak() as *mut [u8] as *mut core::ffi::c_void,
                4096,
                std::ptr::null_mut(),
            )
            .unwrap();
        core.queue_buffer(id).unwrap();
        core.start_acquisition(GENTL_INFINITE).unwrap();
        (core, id)
    }

    #[test]
    fn reassembles_frame_zero_copy() {
        let (core, buf_id) = started_sink();
        let mut r = GvspReassembler::new();
        for d in frame(1, 0xF0) {
            r.on_datagram(&core, &d);
        }
        let s = r.stats();
        assert_eq!(s.frames_delivered, 1);
        assert_eq!(s.frames_completed, 1);
        assert_eq!(s.malformed, 0);
        assert_eq!(s.payload_bytes, PAYLOAD as u64);
        assert_eq!(core.await_delivery_count(), 1);
        core.with_buffer(buf_id, |b| {
            assert_eq!(b.state, BufferState::Filled);
            let mem = unsafe { std::slice::from_raw_parts(b.base_ptr() as *const u8, PAYLOAD) };
            let expect: Vec<u8> = (0..PAYLOAD).map(|i| i as u8 ^ 0xF0).collect();
            assert_eq!(mem, &expect);
            assert_eq!(b.meta.unwrap().timestamp, 0xF0);
            assert_eq!(b.filled_size, PAYLOAD);
        })
        .unwrap();
    }

    /// A full frame as a 1.2 legacy (EI=0, 8-byte header) wire carries it:
    /// 8-byte headers, 36-byte leader body, u24 packet ids. Same payload
    /// layout as [`frame`] otherwise.
    fn legacy_frame(block_id: u64, pattern_seed: u8) -> Vec<Vec<u8>> {
        let hdr = |packet_format: u8, packet_id: u32| -> [u8; GVSP_LEGACY_HEADER_LEN] {
            let mut buf = [0u8; GVSP_LEGACY_HEADER_LEN];
            GvspHeader {
                status: 0,
                flag: 0,
                extended_id: false,
                packet_format,
                block_id,
                packet_id,
            }
            .encode_legacy(&mut buf);
            buf
        };
        let leader_body = encode_image_leader_body_legacy(&ImageLeader {
            field_id: 0,
            field_count: 0,
            payload_type: gentl_gvcp::gvsp::PAYLOAD_TYPE_IMAGE,
            timestamp: u64::from(pattern_seed),
            pixel_format: PF,
            size_x: W,
            size_y: H,
            offset_x: 0,
            offset_y: 0,
            padding_x: 0,
            padding_y: 0,
        });
        let mut v = vec![[hdr(PACKET_FORMAT_DATA_LEADER, 0).as_slice(), &leader_body].concat()];
        let payload: Vec<u8> = (0..PAYLOAD).map(|i| i as u8 ^ pattern_seed).collect();
        for (i, chunk) in payload.chunks(CHUNK).enumerate() {
            v.push(
                [
                    hdr(PACKET_FORMAT_DATA_PAYLOAD, (i + 1) as u32).as_slice(),
                    chunk,
                ]
                .concat(),
            );
        }
        v.push(
            [
                hdr(PACKET_FORMAT_DATA_TRAILER, 0).as_slice(),
                &encode_image_trailer_body(H),
            ]
            .concat(),
        );
        v
    }

    /// M3-9: the 1.2 legacy form (8-byte header, EI=0, 1.2 §24 Fig 24-1)
    /// reassembles end to end: header form discrimination, 36-byte leader
    /// body, u16 paddings, u24 packet ids, trailer identical to 3.0.
    #[test]
    fn reassembles_legacy_12_frames() {
        let (core, buf_id) = started_sink();
        let mut r = GvspReassembler::new();
        for d in legacy_frame(1, 0xF0) {
            r.on_datagram(&core, &d);
        }
        let s = r.stats();
        assert_eq!(s.frames_delivered, 1);
        assert_eq!(s.malformed, 0);
        assert_eq!(s.payload_bytes, PAYLOAD as u64);
        core.with_buffer(buf_id, |b| {
            assert_eq!(b.state, BufferState::Filled);
            let mem = unsafe { std::slice::from_raw_parts(b.base_ptr() as *const u8, PAYLOAD) };
            let expect: Vec<u8> = (0..PAYLOAD).map(|i| i as u8 ^ 0xF0).collect();
            assert_eq!(mem, &expect);
            // Metadata comes from the 36-byte 1.2 leader body.
            assert_eq!(b.meta.unwrap().timestamp, 0xF0);
            assert_eq!(b.meta.unwrap().width, W);
            assert_eq!(b.meta.unwrap().height, H);
        })
        .unwrap();
        // A 3.0 frame right after a legacy one: per-datagram EI
        // discrimination keeps both forms working on one reassembler.
        // Return the delivered buffer to the input pool first (the engine
        // admits one in-flight frame).
        core.flush(AcqQueueOp::AllDiscard).unwrap();
        core.queue_buffer(buf_id).unwrap();
        for d in frame(2, 0x0F) {
            r.on_datagram(&core, &d);
        }
        assert_eq!(r.stats().frames_delivered, 2);
    }

    #[test]
    fn packet_gap_drops_block_and_counts() {
        let (core, buf_id) = started_sink();
        let mut r = GvspReassembler::new();
        r.on_datagram(&core, &leader_dgram(1, 1));
        let payload: Vec<u8> = (0..PAYLOAD).map(|i| i as u8).collect();
        // Packets 1 and 3 only: packet 2 is missing.
        r.on_datagram(&core, &payload_dgram(1, 1, &payload[..CHUNK]));
        r.on_datagram(&core, &payload_dgram(1, 3, &payload[2 * CHUNK..]));
        r.on_datagram(&core, &trailer_dgram(1));
        let s = r.stats();
        assert_eq!(s.frames_dropped_incomplete, 1);
        assert_eq!(s.frames_delivered, 0);
        // Buffer went back to the input pool, frame data not delivered.
        assert_eq!(core.queued_count(), 1);
        assert_eq!(core.await_delivery_count(), 0);
        assert!(core.with_buffer(buf_id, |b| !b.new_data).unwrap());
    }

    #[test]
    fn missing_trailer_drops_block_on_next_leader() {
        let (core, _) = started_sink();
        let mut r = GvspReassembler::new();
        r.on_datagram(&core, &leader_dgram(1, 1));
        r.on_datagram(&core, &leader_dgram(2, 2));
        assert_eq!(r.stats().frames_dropped_incomplete, 1);
        assert_eq!(r.stats().frames_delivered, 0);
        // Second block completes normally.
        let payload: Vec<u8> = (0..PAYLOAD).map(|i| i as u8).collect();
        for (i, chunk) in payload.chunks(CHUNK).enumerate() {
            r.on_datagram(&core, &payload_dgram(2, (i + 1) as u32, chunk));
        }
        r.on_datagram(&core, &trailer_dgram(2));
        assert_eq!(r.stats().frames_delivered, 1);
        assert_eq!(r.stats().frames_completed, 1);
    }

    #[test]
    fn no_buffer_counts_underrun_and_keeps_streaming() {
        let core = Arc::new(DsCore::new());
        core.start_acquisition(GENTL_INFINITE).unwrap();
        let mut r = GvspReassembler::new();
        for d in frame(1, 0) {
            r.on_datagram(&core, &d);
        }
        assert_eq!(r.stats().frames_dropped_no_buffer, 1);
        assert_eq!(r.stats().frames_delivered, 0);
        assert_eq!(core.num_underrun(), 1);
        assert_eq!(core.expected_payload_size(), PAYLOAD);
    }

    #[test]
    fn unknown_pixel_format_reassembles_and_completes_via_trailer() {
        let (core, buf_id) = started_sink();
        let mut r = GvspReassembler::new();
        // A leader whose pixel format the producer cannot size (a value
        // outside the PFNC table — here a never-assigned range) is not
        // rejected: placement is stride-based and the trailer alone
        // decides completion.
        let mut lead = leader_dgram(1, 1);
        lead[GVSP_HEADER_LEN + 12..GVSP_HEADER_LEN + 16]
            .copy_from_slice(&0xDEAD_BEEFu32.to_be_bytes()); // not in pixfmt_table
        r.on_datagram(&core, &lead);
        assert_eq!(r.stats().frames_dropped_unsupported, 0);
        assert_eq!(core.expected_payload_size(), 0, "unknown expected size");
        let payload: Vec<u8> = (0..PAYLOAD).map(|i| i as u8).collect();
        for (i, chunk) in payload.chunks(CHUNK).enumerate() {
            r.on_datagram(&core, &payload_dgram(1, (i + 1) as u32, chunk));
        }
        r.on_datagram(&core, &trailer_dgram(1));
        let s = r.stats();
        assert_eq!(s.frames_delivered, 1);
        assert_eq!(s.frames_completed, 1);
        // The trailer-delivered byte count is carried as a metadata hint,
        // so SIZE_FILLED reports the actual payload even for an unknown
        // pixel format.
        core.with_buffer(buf_id, |b| {
            assert_eq!(b.state, BufferState::Filled);
            assert_eq!(b.filled_size, PAYLOAD);
            let mem = unsafe { std::slice::from_raw_parts(b.base_ptr() as *const u8, PAYLOAD) };
            assert_eq!(mem, &payload);
        })
        .unwrap();
    }

    #[test]
    fn unparseable_leader_still_counts_unsupported() {
        let (core, _) = started_sink();
        let mut r = GvspReassembler::new();
        let mut d = leader_dgram(1, 1);
        d.truncate(GVSP_HEADER_LEN + 20); // image leader body needs 36 bytes
        r.on_datagram(&core, &d);
        r.on_datagram(&core, &trailer_dgram(1));
        assert_eq!(r.stats().frames_dropped_unsupported, 1);
        assert_eq!(r.stats().frames_delivered, 0);
        assert_eq!(core.num_underrun(), 0);
    }

    #[test]
    fn orphan_and_malformed_datagrams_counted() {
        let (core, _) = started_sink();
        let mut r = GvspReassembler::new();
        r.on_datagram(&core, &[0u8; 8]); // too short
        r.on_datagram(&core, &payload_dgram(9, 1, &[1, 2, 3])); // no block
        r.on_datagram(&core, &trailer_dgram(9)); // no block
        let d = frame(1, 1);
        for x in d {
            r.on_datagram(&core, &x);
        }
        assert_eq!(r.stats().malformed, 1);
        assert_eq!(r.stats().orphan_packets, 2);
        assert_eq!(r.stats().frames_delivered, 1);
    }

    #[test]
    fn resend_and_prev_dropped_flags_counted() {
        let (core, _) = started_sink();
        let mut r = GvspReassembler::new();
        let mut lead = leader_dgram(1, 1);
        lead[2..4].copy_from_slice(&GEV_FLAG_PREVIOUS_BLOCK_DROPPED.to_be_bytes());
        r.on_datagram(&core, &lead);
        let mut resend = payload_dgram(1, 1, &[0u8; CHUNK]);
        resend[2..4].copy_from_slice(&GEV_FLAG_PACKET_RESEND.to_be_bytes());
        r.on_datagram(&core, &resend);
        assert_eq!(r.stats().prev_block_dropped_marks, 1);
        assert_eq!(r.stats().resend_packets, 1);
        assert_eq!(r.stats().frames_delivered, 0, "block still open");
        // Block is gapped (only packet 1 of 3 seen); trailer drops it.
        r.on_datagram(&core, &trailer_dgram(1));
        assert_eq!(r.stats().frames_dropped_incomplete, 1);
    }

    #[test]
    fn stop_mid_block_abandons_incomplete() {
        let (core, _) = started_sink();
        let mut r = GvspReassembler::new();
        r.on_datagram(&core, &leader_dgram(1, 1));
        assert!(r.has_in_flight());
        r.abandon_block(&core, true);
        assert!(!r.has_in_flight());
        assert_eq!(core.await_delivery_count(), 1, "kill: incomplete to output");
        let expected = core.expected_payload_size();
        assert!(expected > 0, "the leader recorded the frame size");
        core.with_buffer(core.buffer_id_at(0).unwrap(), |b| {
            assert!(b.incomplete);
            assert_eq!(b.state, BufferState::Filled);
            assert_eq!(
                b.data_size, expected,
                "DATA_SIZE reports the complete frame, including the lost block tail"
            );
        })
        .unwrap();
        // Return the buffer to the input pool, then a fresh frame works.
        core.flush(AcqQueueOp::AllDiscard).unwrap();
        core.queue_buffer(core.buffer_id_at(0).unwrap()).unwrap();
        for d in frame(2, 7) {
            r.on_datagram(&core, &d);
        }
        assert_eq!(r.stats().frames_delivered, 1);
    }

    #[test]
    fn flush_back_to_input_via_sink() {
        let (core, _) = started_sink();
        let mut r = GvspReassembler::new();
        r.on_datagram(&core, &leader_dgram(1, 1));
        r.abandon_block(&core, false);
        assert_eq!(core.queued_count(), 1, "graceful abort returns to input");
        core.flush(AcqQueueOp::AllDiscard).unwrap();
    }

    /// A §16.7.2 retransmitted payload datagram: data plus the resend
    /// markers (GEV_FLAG_PACKET_RESEND, status GEV_STATUS_PACKET_RESEND).
    fn resend_payload_dgram(block_id: u64, packet_id: u32, data: &[u8]) -> Vec<u8> {
        let mut d = payload_dgram(block_id, packet_id, data);
        d[0..2].copy_from_slice(&gentl_gvcp::wire::GEV_STATUS_PACKET_RESEND.to_be_bytes());
        let flag = u16::from_be_bytes([d[2], d[3]]) | GEV_FLAG_PACKET_RESEND;
        d[2..4].copy_from_slice(&flag.to_be_bytes());
        d
    }

    /// §16.7: a block with a lost packet is kept past its trailer, a
    /// PACKETRESEND request fires after the initial window (on_tick is
    /// deterministic — no sockets), and the marked retransmission
    /// completes the block with the payload intact.
    #[test]
    fn resend_recovers_gapped_block() {
        let (core, buf_id) = started_sink();
        let mut r = GvspReassembler::with_resend(ResendConfig {
            enabled: true,
            frame_retention: FRAME_RETENTION,
        });
        let t0 = Instant::now();
        let payload: Vec<u8> = (0..PAYLOAD).map(|i| i as u8).collect();
        r.on_datagram(&core, &leader_dgram(1, 1));
        r.on_datagram(&core, &payload_dgram(1, 1, &payload[..CHUNK]));
        // Packet 2 is lost; packet 3 registers the gap (2..=2).
        r.on_datagram(&core, &payload_dgram(1, 3, &payload[2 * CHUNK..]));
        r.on_datagram(&core, &trailer_dgram(1));
        // Trailer with an open gap: kept for resends, not dropped.
        assert_eq!(r.stats().frames_dropped_incomplete, 0);
        assert!(r.wants_fast_poll());
        // Initial window (§16.7.3 QoI, 1 ms) passes: one request [2, 2].
        let mut emitted = Vec::new();
        r.on_tick(&core, t0 + Duration::from_millis(5), &mut |b, f, l| {
            emitted.push((b, f, l))
        });
        assert_eq!(emitted, vec![(1, 2, 2)]);
        assert_eq!(r.stats().resend_requests, 1);
        // Not due again immediately (20 ms re-request interval).
        let mut again = Vec::new();
        r.on_tick(&core, t0 + Duration::from_millis(6), &mut |b, f, l| {
            again.push((b, f, l))
        });
        assert!(again.is_empty());
        // The device answers with the marked retransmission.
        r.on_datagram(
            &core,
            &resend_payload_dgram(1, 2, &payload[CHUNK..2 * CHUNK]),
        );
        let s = r.stats();
        assert_eq!(s.resend_packets, 1);
        assert_eq!(s.resend_recovered, 1);
        assert_eq!(s.frames_delivered, 1);
        assert_eq!(s.frames_completed, 1);
        assert!(!r.wants_fast_poll());
        core.with_buffer(buf_id, |b| {
            let mem = unsafe { std::slice::from_raw_parts(b.base_ptr() as *const u8, PAYLOAD) };
            assert_eq!(mem, &payload, "gap-filled payload intact");
        })
        .unwrap();
    }

    /// §16.7.2 (CR-205st): a header-only error packet (here
    /// GEV_STATUS_PACKET_UNAVAILABLE) marks the packet unrecoverable; the
    /// block then completes but fails the byte-count check and drops.
    #[test]
    fn resend_error_packet_marks_packet_unrecoverable() {
        let (core, _) = started_sink();
        let mut r = GvspReassembler::with_resend(ResendConfig {
            enabled: true,
            frame_retention: FRAME_RETENTION,
        });
        let t0 = Instant::now();
        let payload: Vec<u8> = (0..PAYLOAD).map(|i| i as u8).collect();
        r.on_datagram(&core, &leader_dgram(1, 1));
        r.on_datagram(&core, &payload_dgram(1, 1, &payload[..CHUNK]));
        r.on_datagram(&core, &payload_dgram(1, 3, &payload[2 * CHUNK..]));
        r.on_datagram(&core, &trailer_dgram(1));
        let mut emitted = Vec::new();
        r.on_tick(&core, t0 + Duration::from_millis(5), &mut |b, f, l| {
            emitted.push((b, f, l))
        });
        assert_eq!(emitted, vec![(1, 2, 2)]);
        // Header-only error answer for packet 2.
        let mut err = payload_dgram(1, 2, &[]);
        err[0..2].copy_from_slice(&gentl_gvcp::wire::GEV_STATUS_PACKET_UNAVAILABLE.to_be_bytes());
        r.on_datagram(&core, &err);
        let s = r.stats();
        assert_eq!(s.resend_unavailable, 1);
        assert_eq!(
            s.frames_dropped_incomplete, 1,
            "24 bytes expected, 20 written"
        );
        assert_eq!(s.frames_delivered, 0);
    }

    /// §16.7.3 QoI: past the frame retention an unanswered gap gives up —
    /// the block drops as incomplete without further requests.
    #[test]
    fn resend_retention_expiry_drops_block() {
        let (core, _) = started_sink();
        let mut r = GvspReassembler::with_resend(ResendConfig {
            enabled: true,
            frame_retention: FRAME_RETENTION,
        });
        let t0 = Instant::now();
        let payload: Vec<u8> = (0..PAYLOAD).map(|i| i as u8).collect();
        r.on_datagram(&core, &leader_dgram(1, 1));
        r.on_datagram(&core, &payload_dgram(1, 1, &payload[..CHUNK]));
        r.on_datagram(&core, &payload_dgram(1, 3, &payload[2 * CHUNK..]));
        r.on_datagram(&core, &trailer_dgram(1));
        let mut emitted = Vec::new();
        r.on_tick(
            &core,
            t0 + FRAME_RETENTION + Duration::from_millis(50),
            &mut |b, f, l| emitted.push((b, f, l)),
        );
        assert!(emitted.is_empty(), "expired before any request fired");
        let s = r.stats();
        assert_eq!(s.frames_dropped_incomplete, 1);
        assert_eq!(s.resend_requests, 0);
        assert!(!r.wants_fast_poll());
    }

    /// S-6 (compliance/preflight-gige-u3v.md): a duplicate packet — a
    /// marked retransmission of data already received — is discarded
    /// before byte accounting; bytes_written and the payload stay exact.
    #[test]
    fn resend_duplicate_does_not_double_count() {
        let (core, buf_id) = started_sink();
        let mut r = GvspReassembler::with_resend(ResendConfig {
            enabled: true,
            frame_retention: FRAME_RETENTION,
        });
        let t0 = Instant::now();
        let payload: Vec<u8> = (0..PAYLOAD).map(|i| i as u8).collect();
        r.on_datagram(&core, &leader_dgram(1, 1));
        r.on_datagram(&core, &payload_dgram(1, 1, &payload[..CHUNK]));
        // Packets 2 and 3 are lost (one gap 2..=3).
        r.on_datagram(&core, &trailer_dgram(1));
        let mut emitted = Vec::new();
        r.on_tick(&core, t0 + Duration::from_millis(5), &mut |b, f, l| {
            emitted.push((b, f, l))
        });
        assert_eq!(emitted, vec![(1, 2, 3)]);
        // The resend of packet 2 arrives twice (device memory kept the
        // whole requested range; re-requesting also re-sends). The second
        // copy is an in-block duplicate and must not double-count.
        r.on_datagram(
            &core,
            &resend_payload_dgram(1, 2, &payload[CHUNK..2 * CHUNK]),
        );
        r.on_datagram(
            &core,
            &resend_payload_dgram(1, 2, &payload[CHUNK..2 * CHUNK]),
        );
        let s = r.stats();
        assert_eq!(s.duplicate_packets, 1);
        assert_eq!(s.frames_delivered, 0, "packet 3 still missing");
        assert_eq!(s.payload_bytes, 2 * CHUNK as u64, "S-6: no double counting");
        // Packet 3 completes the block.
        r.on_datagram(&core, &resend_payload_dgram(1, 3, &payload[2 * CHUNK..]));
        let s = r.stats();
        assert_eq!(s.resend_recovered, 1);
        assert_eq!(s.frames_delivered, 1);
        assert_eq!(s.payload_bytes, PAYLOAD as u64);
        core.with_buffer(buf_id, |b| {
            let mem = unsafe { std::slice::from_raw_parts(b.base_ptr() as *const u8, PAYLOAD) };
            assert_eq!(mem, &payload);
        })
        .unwrap();
    }

    /// A trailer or payload carrying another block's id is ignored: the
    /// open block is neither aborted nor gap-modified and still completes
    /// on its own matching trailer. Without a matching trailer the open
    /// block still expires on its retention deadline (covered by
    /// `resend_retention_expiry_drops_block`).
    #[test]
    fn foreign_payload_and_trailer_leave_current_block_open() {
        let (core, _) = started_sink();
        let mut r = GvspReassembler::new();
        let payload: Vec<u8> = (0..PAYLOAD).map(|i| i as u8).collect();
        r.on_datagram(&core, &leader_dgram(7, 1));
        r.on_datagram(&core, &payload_dgram(7, 1, &payload[..CHUNK]));
        // Foreign payload (would otherwise register a tail/gap for id 2 of
        // block 7) and foreign trailer arrive early.
        r.on_datagram(&core, &payload_dgram(99, 2, &payload[CHUNK..2 * CHUNK]));
        r.on_datagram(&core, &trailer_dgram(99));
        assert_eq!(r.stats().foreign_block_packets, 2);
        assert_eq!(r.stats().frames_dropped_incomplete, 0);
        assert!(r.has_in_flight());

        r.on_datagram(&core, &payload_dgram(7, 2, &payload[CHUNK..2 * CHUNK]));
        r.on_datagram(&core, &payload_dgram(7, 3, &payload[2 * CHUNK..]));
        r.on_datagram(&core, &trailer_dgram(7));
        assert_eq!(r.stats().frames_delivered, 1);
        assert_eq!(r.stats().frames_dropped_incomplete, 0);
        assert_eq!(r.stats().malformed, 0);
        assert_eq!(core.queued_count(), 0);
    }

    /// Table 16-2 0x8014 / 0x8010 are temporary: the gap stays open and is
    /// re-requested after PACKET_RESEND_INTERVAL rather than closed.
    #[test]
    fn temporarily_unavailable_defers_gap_and_retries() {
        for status in [GEV_STATUS_TEMPORARILY_UNAVAILABLE, GEV_STATUS_NOT_YET_AVAILABLE] {
            let (core, buf_id) = started_sink();
            let mut r = GvspReassembler::with_resend(ResendConfig {
                enabled: true,
                frame_retention: FRAME_RETENTION,
            });
            let payload: Vec<u8> = (0..PAYLOAD).map(|i| i as u8).collect();
            r.on_datagram(&core, &leader_dgram(1, 1));
            r.on_datagram(&core, &payload_dgram(1, 1, &payload[..CHUNK]));
            r.on_datagram(&core, &payload_dgram(1, 3, &payload[2 * CHUNK..]));
            r.on_datagram(&core, &trailer_dgram(1));

            let mut emitted = Vec::new();
            r.on_tick(&core, Instant::now() + Duration::from_millis(5), &mut |b, f, l| {
                emitted.push((b, f, l))
            });
            assert_eq!(emitted, vec![(1, 2, 2)]);

            let mut err = payload_dgram(1, 2, &[]);
            err[0..2].copy_from_slice(&status.to_be_bytes());
            r.on_datagram(&core, &err);
            assert!(r.wants_fast_poll(), "0x{status:04x} must not close the gap");
            assert_eq!(r.stats().frames_dropped_incomplete, 0);

            let now = Instant::now();
            let mut early = Vec::new();
            r.on_tick(&core, now, &mut |b, f, l| early.push((b, f, l)));
            assert!(early.is_empty(), "retry deferred by packet_resend_interval");

            let mut retried = Vec::new();
            r.on_tick(
                &core,
                now + PACKET_RESEND_INTERVAL + Duration::from_millis(2),
                &mut |b, f, l| retried.push((b, f, l)),
            );
            assert_eq!(retried, vec![(1, 2, 2)], "gap re-requested on retry");
            r.on_datagram(
                &core,
                &resend_payload_dgram(1, 2, &payload[CHUNK..2 * CHUNK]),
            );
            assert_eq!(r.stats().frames_delivered, 1);
            assert_eq!(r.stats().resend_recovered, 1);
            core.with_buffer(buf_id, |b| {
                assert_eq!(b.filled_size, PAYLOAD);
                assert!(!b.incomplete);
            })
            .unwrap();
        }
    }

    /// Permanent 0x8014 answers that never deliver data still give up at
    /// frame retention and drop incomplete — never fake a complete frame.
    #[test]
    fn persistent_temporarily_unavailable_expires_at_retention() {
        let (core, _) = started_sink();
        let mut r = GvspReassembler::with_resend(ResendConfig {
            enabled: true,
            frame_retention: Duration::from_millis(80),
        });
        let payload: Vec<u8> = (0..PAYLOAD).map(|i| i as u8).collect();
        r.on_datagram(&core, &leader_dgram(1, 1));
        r.on_datagram(&core, &payload_dgram(1, 1, &payload[..CHUNK]));
        r.on_datagram(&core, &payload_dgram(1, 3, &payload[2 * CHUNK..]));
        r.on_datagram(&core, &trailer_dgram(1));
        for _ in 0..5 {
            let mut err = payload_dgram(1, 2, &[]);
            err[0..2].copy_from_slice(&GEV_STATUS_TEMPORARILY_UNAVAILABLE.to_be_bytes());
            r.on_datagram(&core, &err);
        }
        r.on_tick(
            &core,
            Instant::now() + Duration::from_millis(200),
            &mut |_, _, _| {},
        );
        assert_eq!(r.stats().frames_dropped_incomplete, 1);
        assert_eq!(r.stats().frames_delivered, 0);
        assert_eq!(core.queued_count(), 1);
    }

    #[test]
    fn resend_disabled_never_delivers_gapped_unknown_pixel_format() {
        let (core, _) = started_sink();
        let mut r = GvspReassembler::new();
        let mut lead = leader_dgram(1, 1);
        lead[GVSP_HEADER_LEN + 12..GVSP_HEADER_LEN + 16]
            .copy_from_slice(&0xDEAD_BEEFu32.to_be_bytes());
        r.on_datagram(&core, &lead);
        r.on_datagram(&core, &payload_dgram(1, 1, &[0u8; CHUNK]));
        r.on_datagram(&core, &payload_dgram(1, 3, &[0u8; CHUNK]));
        r.on_datagram(&core, &trailer_dgram(1));
        assert_eq!(r.stats().frames_delivered, 0);
        assert_eq!(r.stats().frames_dropped_incomplete, 1);
        assert_eq!(core.queued_count(), 1);
    }

    #[test]
    fn frame_progress_records_partial_bytes_for_incomplete_output() {
        let (core, buf_id) = started_sink();
        let mut r = GvspReassembler::new();
        r.on_datagram(&core, &leader_dgram(1, 1));
        r.on_datagram(&core, &payload_dgram(1, 1, &[0x5Au8; CHUNK]));
        r.abandon_block(&core, true);
        core.with_buffer(buf_id, |b| {
            assert!(b.incomplete);
            assert_eq!(b.filled_size, CHUNK);
            assert!(b.meta.is_some());
        })
        .unwrap();
    }

    #[test]
    fn extended_chunk_updates_expected_payload_size_at_delivery() {
        let (core, buf_id) = started_sink();
        core.set_expected_payload_size(999);
        let mut r = GvspReassembler::new();
        let mut lead = leader_dgram(1, 1);
        lead[GVSP_HEADER_LEN + 2..GVSP_HEADER_LEN + 4]
            .copy_from_slice(&(PAYLOAD_TYPE_IMAGE | PAYLOAD_TYPE_EXTENDED_CHUNK_BIT).to_be_bytes());
        r.on_datagram(&core, &lead);
        assert_eq!(
            core.expected_payload_size(),
            999,
            "leader must not shrink PayloadSize to image-only"
        );
        // W*H = 24 image bytes + 8-byte image tag + 12-byte chunk block = 44.
        let expected_valid = 24 + 8 + 12;
        let body = [0u8; 44];
        for (i, chunk) in body.chunks(11).enumerate() {
            r.on_datagram(&core, &payload_dgram(1, (i + 1) as u32, chunk));
        }
        let hdr = GvspHeader {
            status: 0,
            flag: 0,
            extended_id: true,
            packet_format: PACKET_FORMAT_DATA_TRAILER,
            block_id: 1,
            packet_id: 5,
        };
        let mut h = [0u8; GVSP_HEADER_LEN];
        hdr.encode(&mut h);
        let mut trailer = h.to_vec();
        trailer.extend_from_slice(&encode_image_extended_trailer_body(H, 12, 0x77));
        r.on_datagram(&core, &trailer);
        assert_eq!(r.stats().frames_delivered, 1, "stats: {:?}", r.stats());
        assert_eq!(core.expected_payload_size(), expected_valid);
        assert_eq!(
            core.expected_payload_size(),
            core.with_buffer(buf_id, |b| b.filled_size).unwrap()
        );
    }

    #[test]
    fn resend_extended_id_flag_follows_leaders() {
        let (core, _) = started_sink();
        let mut r = GvspReassembler::with_resend_mode(ResendConfig::disabled(), true);
        assert!(r.extended_ids());
        r.on_datagram(&core, &legacy_frame(1, 1)[0]);
        assert!(!r.extended_ids(), "1.2 leader switches resend to legacy");
        r.abandon_block(&core, false);
        r.on_datagram(&core, &leader_dgram(2, 2));
        assert!(r.extended_ids(), "3.0 leader switches resend back to EI");
    }

    #[test]
    fn watchdog_env_parsing_defaults_to_off() {
        assert_eq!(parse_watchdog_ms(None), Duration::ZERO);
        assert_eq!(parse_watchdog_ms(Some("0")), Duration::ZERO);
        assert_eq!(parse_watchdog_ms(Some("garbage")), Duration::ZERO);
        assert_eq!(parse_watchdog_ms(Some("250")), Duration::from_millis(250));
    }

    /// A RESEND_RANGE_ERROR datagram can name u32::MAX..u32::MAX; the
    /// receive thread must only touch the block's real gaps (here: none).
    #[test]
    fn resend_range_error_does_not_iterate_the_named_range() {
        let (core, _) = started_sink();
        let mut r = GvspReassembler::with_resend(ResendConfig {
            enabled: true,
            frame_retention: FRAME_RETENTION,
        });
        r.on_datagram(&core, &leader_dgram(1, 1));
        r.on_datagram(&core, &payload_dgram(1, 1, &[0u8; CHUNK]));
        let mut body = Vec::new();
        body.extend_from_slice(&u32::MAX.to_be_bytes());
        let mut range = payload_dgram(1, 1, &body);
        range[2..4].copy_from_slice(&GEV_FLAG_RESEND_RANGE_ERROR.to_be_bytes());
        let started = Instant::now();
        r.on_datagram(&core, &range);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "range fill must be bounded by actual gaps"
        );
        assert_eq!(r.stats().resend_unavailable, 1);
        assert_eq!(r.stats().frames_delivered, 0);
    }

    /// GigE 3.0 variable frame size: trailer size_y may be smaller than the
    /// leader's configured height; the frame is delivered with the actual
    /// row count, not dropped as incomplete.
    #[test]
    fn variable_frame_height_is_delivered() {
        let (core, _) = started_sink();
        let mut r = GvspReassembler::new();
        // Two rows of 6 Mono8 bytes = 12 bytes.
        let payload = vec![0x5Au8; 12];
        r.on_datagram(&core, &leader_dgram(1, 1));
        for (i, chunk) in payload.chunks(CHUNK).enumerate() {
            r.on_datagram(&core, &payload_dgram(1, (i + 1) as u32, chunk));
        }
        r.on_datagram(&core, &trailer_dgram_height(1, 2, 3));
        assert_eq!(r.stats().frames_delivered, 1);
        assert_eq!(r.stats().frames_dropped_incomplete, 0);
    }

    /// A variable-height trailer does not license a truncated payload: two
    /// declared rows with one byte must be dropped, not delivered.
    #[test]
    fn variable_frame_truncated_payload_is_rejected() {
        let (core, _) = started_sink();
        let mut r = GvspReassembler::new();
        r.on_datagram(&core, &leader_dgram(1, 1));
        r.on_datagram(&core, &payload_dgram(1, 1, &[0xAA]));
        r.on_datagram(&core, &trailer_dgram_height(1, 2, 2));
        assert_eq!(r.stats().frames_delivered, 0);
        assert_eq!(r.stats().frames_dropped_incomplete, 1);
    }
}
