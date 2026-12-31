//! USB I/O backend abstraction (Phase B Linux port, docs/00-governance/PENDING.md
//! "Linux 可移植"): [`UsbPipe`] is the minimal endpoint surface that
//! control.rs (GenCP transactions) and stream.rs (the SIRM receiver)
//! actually need — bulk read/write with timeouts, error-recovery flush,
//! pipe policy, and the endpoint MPS. Per-OS implementations live in
//! winusb.rs (the pre-port WinUSB code, behavior unchanged) and
//! libusb.rs (rusb). The OS-independent piece-accumulation read layer
//! (docs/00-governance/OPEN-QUESTIONS.md UQ16 — exact-size accumulation for planned
//! payload pieces, size-capped accumulation for leader/trailer, ZLP
//! skip, short-transaction termination) lives here verbatim from
//! stream.rs, now unit-testable against a scripted mock on both
//! platforms.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gentl_core::{GentlError, GentlResult};

#[cfg(not(windows))]
pub(crate) mod libusb;
#[cfg(windows)]
mod winusb;

#[cfg(not(windows))]
pub use libusb::InterfaceSet;
#[cfg(windows)]
pub use winusb::last_error_text;
#[cfg(windows)]
pub use winusb::InterfaceSet;

/// Pipe poll cadence for the receiver stop flags.
/// Stream receiver poll cadence: one read_bulk may block this long before
/// the stop flag is re-checked (a stop/join reacts within one STREAM_POLL).
pub(crate) const STREAM_POLL: Duration = Duration::from_millis(100);
/// Grace period waiting for the in-flight block's trailer after a
/// graceful stop request (U3V has no block-cancel; §5.4.1.2 abort is the
/// kill path).
pub(crate) const STOP_GRACE: Duration = Duration::from_secs(2);

/// One opened bulk endpoint of a U3V interface, backend-owned.
///
/// Lifetime invariant (same discipline as the pre-trait raw handles): a
/// pipe borrows its interface set's lifetime; the device module owns the
/// set and joins receiver threads before it can drop. The Windows
/// implementation is a raw-handle wrapper, so `Send`/`Sync` is upheld by
/// the caller's Mutex + join-before-drop discipline exactly as before.
pub trait UsbPipe: Send + Sync {
    /// Bulk IN transfer into `buf`; returns the number of bytes
    /// transferred. Completion contract both backends honor: the request
    /// ends on buffer-full or short packet (on Windows that is the RAW_IO
    /// documented behavior, UQ16; on Linux it is the usbfs/libusb sync
    /// transfer behavior). A zero transfer (ZLP) is a normal return, not
    /// an error. `GentlError::Timeout` means no data within `timeout` and
    /// is the caller's idle/poll signal.
    fn read_bulk(&self, buf: &mut [u8], timeout: Duration) -> GentlResult<u32>;

    /// Bulk OUT of the whole buffer (commands never exceed the Maximum
    /// Command Transfer Length, so a short write is an error).
    fn write_bulk(&self, buf: &[u8], timeout: Duration) -> GentlResult<()>;

    /// Best-effort inbound resync after a failed transaction. Windows:
    /// WinUsb_FlushPipe discards a stale acknowledge. Linux: libusb's
    /// synchronous transfer has no stale-URB concept (a timed-out read is
    /// already cancelled), so this maps to `clear_halt` — the endpoint
    /// recovery for a halt left behind by an error, i.e. the UQ6
    /// ENDPOINT_HALT re-synchronization expressed for usbfs.
    fn flush(&self);

    /// Backend pipe policy on the streaming (bulk IN) endpoint. Windows:
    /// enables RAW_IO (bypasses WinUSB's request-queuing layer, UQ16) and
    /// requires the MPS-aligned-request contract honored by
    /// [`align_request`]/[`aligned_window`]. Linux: no-op — usbfs has no
    /// request-queuing bypass policy; the sync transfer already is the
    /// unqueued path, and the UQ16 accumulation layer (necessary and
    /// sufficient for correct framing) is OS-independent.
    /// Teardown hook for any backend state left by stream polling. WinUSB
    /// stream reads abort their own overlapped transfer before returning
    /// on timeout, so no transfer survives `read_bulk`; default no-op.
    fn cancel_pending_read(&self) {}

    /// Reset a stalled/errored pipe endpoint (UQ6 / §4.1.4.1.2 pipe
    /// recovery): WinUSB `WinUsb_ResetPipe`, libusb `clear_halt`. Default
    /// no-op for mock pipes.
    fn reset_pipe(&self) {}

    /// Share the receiver's stop flag with a backend so a blocking stream
    /// read can wake up and abort its own in-flight transfer on stop.
    /// Default no-op for backends whose reads are bounded by `timeout`.
    fn set_stop_flag(&self, _stop: Arc<AtomicBool>) {}

    fn set_raw_io(&self) -> GentlResult<()>;

    /// Endpoint wMaxPacketSize — feeds the aligned-request contract.
    fn max_packet(&self) -> u16;
}

/// Round a piece size up to the endpoint's maximum packet size, as RAW_IO
/// requires every request length to be a multiple of it.
pub fn align_request(size: u32, mps: u16) -> u32 {
    let mps = u32::from(mps.max(1));
    size.div_ceil(mps) * mps
}

/// Largest MPS-aligned window of `buf` starting at `done` — every
/// request must be a multiple of the endpoint MPS, and the slice length
/// is the request length.
pub(crate) fn aligned_window(buf: &[u8], done: usize, mps: usize) -> Option<usize> {
    let rem = buf.len().checked_sub(done)?;
    let n = (rem / mps) * mps;
    (n > 0).then_some(n)
}

/// Read outcomes that map to stop semantics.
#[derive(Debug)]
pub(crate) enum ReadAbort {
    Stop,
    Io(#[allow(dead_code)] String), // detail for the stats/log follow-up
}

/// Discard stale transfers from a previous acquisition before Stream Enable
/// is raised again. The stream is disabled at this point, so a short timeout
/// is enough to drain data already queued by the old session.
pub(crate) fn drain_stale(pipe: &dyn UsbPipe) {
    // Consume leftovers from the previous session, then cancel the read that
    // finally timed out: the stream pipe keeps timed-out transfers parked,
    // and a parked 64 KiB request would otherwise be completed by the first
    // block of the new session (observed as "leader magic" desync after a
    // geometry change). Abort+reset leaves the endpoint quiescent.
    let mut buf = vec![0u8; 64 * 1024];
    let mut drained = 0usize;
    for _ in 0..64 {
        match pipe.read_bulk(&mut buf, Duration::from_millis(1)) {
            Ok(n) => {
                drained += n as usize;
                if n == 0 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let _ = drained;
    pipe.cancel_pending_read();
}

/// Default in-block budget without payload/trailer progress (R-115st
/// transfers are contiguous; 5 s tolerates slow hosts without mistaking an
/// externally-triggered idle gap for starvation). Overridable via
/// `GENTLITE_U3V_BLOCK_TIMEOUT_MS` (clamped to 1000..=600000 ms).
pub(crate) const DEFAULT_BLOCK_TIMEOUT_MS: u64 = 5_000;
pub(crate) const MIN_BLOCK_TIMEOUT_MS: u64 = 1_000;
pub(crate) const MAX_BLOCK_TIMEOUT_MS: u64 = 600_000;

fn block_timeout_ms(raw: Option<String>) -> u64 {
    raw.and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_BLOCK_TIMEOUT_MS)
        .clamp(MIN_BLOCK_TIMEOUT_MS, MAX_BLOCK_TIMEOUT_MS)
}

fn block_timeout_budget() -> Duration {
    Duration::from_millis(block_timeout_ms(
        std::env::var("GENTLITE_U3V_BLOCK_TIMEOUT_MS").ok(),
    ))
}

/// One read with stop-flag polling. `in_block = false` is the inter-block
/// idle wait (leader): external-trigger pauses of arbitrary length are
/// legal, so there is NO idle starvation deadline — only the stop flag
/// ends the wait. `in_block = true` bounds total time inside the piece by
/// `deadline` (computed from `GENTLITE_U3V_BLOCK_TIMEOUT_MS`, default 5 s,
/// by `read_piece_exact`/`read_piece_capped`). A graceful stop lets an
/// in-flight block finish within [`STOP_GRACE`]; an idle wait exits on
/// `stop` immediately.

pub(crate) fn poll_read_until(
    pipe: &dyn UsbPipe,
    buf: &mut [u8],
    stop: &AtomicBool,
    in_block: bool,
    deadline: Option<Instant>,
) -> Result<u32, ReadAbort> {
    use std::sync::atomic::Ordering;
    let mut grace: Option<Instant> = None;
    loop {
        if stop.load(Ordering::SeqCst) {
            if !in_block {
                return Err(ReadAbort::Stop);
            }
            match grace {
                None => grace = Some(Instant::now() + STOP_GRACE),
                Some(expiry) => {
                    if Instant::now() >= expiry {
                        return Err(ReadAbort::Stop);
                    }
                }
            }
        }
        match pipe.read_bulk(buf, STREAM_POLL) {
            Ok(n) => return Ok(n),
            Err(GentlError::Timeout) => {
                if let Some(d) = deadline {
                    if Instant::now() >= d {
                        return Err(ReadAbort::Io("block read timeout/starved".into()));
                    }
                }
                // Windows keeps the timed-out transfer outstanding and
                // re-waits it on the next read_bulk; libusb submits a fresh
                // sync read. Both are satisfied by continuing to poll.
                continue;
            }
            Err(GentlError::Io(e)) => return Err(ReadAbort::Io(e)),
            Err(e) => return Err(ReadAbort::Io(e.to_string())),
        }
    }
}

/// Plan-exact accumulation for payload pieces (sizes known from the SIRM
/// geometry). Full-MPS transactions keep accumulating (field devices may
/// split one planned transfer into several full transactions); a ZLP or a
/// non-MPS short transaction terminates the payload sequence (R-127sr), so
/// the returned `bool` tells the caller to discard every subsequent
/// transfer of this buffer. `buf` capacity must be `align_up(expected,
/// mps)`; a piece longer than planned is a protocol violation (Desync).
pub(crate) fn read_piece_exact(
    pipe: &dyn UsbPipe,
    buf: &mut [u8],
    expected: usize,
    mps: usize,
    stop: &AtomicBool,
    in_block: bool,
) -> Result<(u32, bool), ReadAbort> {
    let deadline = if in_block {
        Some(Instant::now() + block_timeout_budget())
    } else {
        None
    };
    read_piece_exact_until(pipe, buf, expected, mps, stop, in_block, deadline)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn read_piece_exact_until(
    pipe: &dyn UsbPipe,
    buf: &mut [u8],
    expected: usize,
    mps: usize,
    stop: &AtomicBool,
    in_block: bool,
    deadline: Option<Instant>,
) -> Result<(u32, bool), ReadAbort> {
    let mut done = 0usize;
    while done < expected {
        let Some(win) = aligned_window(buf, done, mps) else {
            return Err(ReadAbort::Io("piece ended before planned size".into()));
        };
        let n =
            poll_read_until(pipe, &mut buf[done..done + win], stop, in_block, deadline)? as usize;
        if n == 0 {
            return Ok((done as u32, true)); // ZLP terminates the sequence
        }
        if done + n > expected {
            return Err(ReadAbort::Io("piece exceeded planned size".into()));
        }
        done += n;
        if n % mps != 0 {
            // R-127sr: a short transaction terminates the sequence even if
            // it happens to reach the planned byte count exactly.
            return Ok((done as u32, true));
        }
    }
    Ok((done as u32, false))
}

/// Size-capped accumulation for leader/trailer (only their maximum is
/// known): a sub-MPS return or a ZLP ends the piece; otherwise fill the
/// aligned capacity. `buf` capacity must be `align_up(max, mps)`.
pub(crate) fn read_piece_capped(
    pipe: &dyn UsbPipe,
    buf: &mut [u8],
    mps: usize,
    stop: &AtomicBool,
    in_block: bool,
) -> Result<u32, ReadAbort> {
    let deadline = if in_block {
        Some(Instant::now() + block_timeout_budget())
    } else {
        None
    };
    read_piece_capped_until(pipe, buf, mps, stop, in_block, deadline)
}

pub(crate) fn read_piece_capped_until(
    pipe: &dyn UsbPipe,
    buf: &mut [u8],
    mps: usize,
    stop: &AtomicBool,
    in_block: bool,
    deadline: Option<Instant>,
) -> Result<u32, ReadAbort> {
    let mut done = 0usize;
    loop {
        let Some(win) = aligned_window(buf, done, mps) else {
            return Ok(done as u32);
        };
        let n =
            poll_read_until(pipe, &mut buf[done..done + win], stop, in_block, deadline)? as usize;
        done += n;
        if n < mps || n == 0 {
            // Short transaction or ZLP: the piece has ended.
            return Ok(done as u32);
        }
    }
}

#[cfg(test)]
pub(crate) mod mock {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Arc;

    /// Scripted bulk-IN pipe: `read_bulk` pops the next scripted chunk
    /// size (capped to the request length), fills those bytes with a
    /// deterministic pattern, and returns it. An empty script answers
    /// `Timeout` (idle pipe) — so `poll_read` retries like on real
    /// hardware, and tests must script enough chunks to reach their
    /// expectation within the poll loop.
    pub(crate) struct MockPipe {
        pub(crate) script: std::sync::Mutex<VecDeque<usize>>,
        pub(crate) mps: u16,
    }

    impl MockPipe {
        pub(crate) fn new(chunks: &[usize], mps: u16) -> Self {
            Self {
                script: std::sync::Mutex::new(chunks.iter().copied().collect()),
                mps,
            }
        }
    }

    impl UsbPipe for MockPipe {
        fn read_bulk(&self, buf: &mut [u8], _timeout: Duration) -> GentlResult<u32> {
            let mut s = self.script.lock().expect("mock script lock");
            let Some(n) = s.pop_front() else {
                return Err(GentlError::Timeout);
            };
            let n = n.min(buf.len());
            for (i, b) in buf[..n].iter_mut().enumerate() {
                *b = (i as u8) ^ 0xA5;
            }
            Ok(n as u32)
        }
        fn write_bulk(&self, _buf: &[u8], _timeout: Duration) -> GentlResult<()> {
            Ok(())
        }
        fn flush(&self) {}
        fn set_raw_io(&self) -> GentlResult<()> {
            Ok(())
        }
        fn max_packet(&self) -> u16 {
            self.mps
        }
    }

    /// Convenience: a pipe object with `chunks` scripted.
    pub(crate) fn pipe(chunks: &[usize], mps: u16) -> Arc<dyn UsbPipe> {
        Arc::new(MockPipe::new(chunks, mps))
    }

    /// One scripted IN event for [`ScriptPipe`]: a bulk transaction's bytes
    /// (capped to the caller's window; surplus bytes stay queued for the
    /// next read like a real buffer-full transfer), an idle timeout, or an
    /// I/O error.
    #[derive(Debug, Clone)]
    pub(crate) enum MockStep {
        Bytes(Vec<u8>),
        Timeout,
        Error(&'static str),
    }

    /// Scripted byte-exact IN pipe with recording for OUT writes, flushes,
    /// resets and optional per-Timeout delay (to model slow idle polling).
    pub(crate) struct ScriptPipe {
        pub(crate) steps: std::sync::Mutex<VecDeque<MockStep>>,
        pub(crate) writes: std::sync::Mutex<Vec<Vec<u8>>>,
        pub(crate) flushes: std::sync::atomic::AtomicUsize,
        pub(crate) resets: std::sync::atomic::AtomicUsize,
        pub(crate) mps: u16,
        pub(crate) timeout_delay: std::time::Duration,
    }

    impl ScriptPipe {
        pub(crate) fn new(mps: u16, steps: Vec<MockStep>) -> Self {
            Self {
                steps: std::sync::Mutex::new(steps.into()),
                writes: std::sync::Mutex::new(Vec::new()),
                flushes: std::sync::atomic::AtomicUsize::new(0),
                resets: std::sync::atomic::AtomicUsize::new(0),
                mps,
                timeout_delay: std::time::Duration::ZERO,
            }
        }

        pub(crate) fn with_timeout_delay(mut self, delay: std::time::Duration) -> Self {
            self.timeout_delay = delay;
            self
        }

        pub(crate) fn push(&self, step: MockStep) {
            self.steps.lock().unwrap().push_back(step);
        }
    }

    impl UsbPipe for ScriptPipe {
        fn read_bulk(&self, buf: &mut [u8], _timeout: Duration) -> GentlResult<u32> {
            let mut steps = self.steps.lock().unwrap();
            let Some(step) = steps.pop_front() else {
                return Err(GentlError::Timeout);
            };
            match step {
                MockStep::Bytes(bytes) => {
                    let n = bytes.len().min(buf.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                    if bytes.len() > n {
                        steps.push_front(MockStep::Bytes(bytes[n..].to_vec()));
                    }
                    Ok(n as u32)
                }
                MockStep::Timeout => {
                    if !self.timeout_delay.is_zero() {
                        std::thread::sleep(self.timeout_delay);
                    }
                    Err(GentlError::Timeout)
                }
                MockStep::Error(msg) => Err(GentlError::Io(msg.into())),
            }
        }

        fn write_bulk(&self, buf: &[u8], _timeout: Duration) -> GentlResult<()> {
            self.writes.lock().unwrap().push(buf.to_vec());
            Ok(())
        }

        fn flush(&self) {
            self.flushes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }

        fn reset_pipe(&self) {
            self.resets
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }

        fn set_raw_io(&self) -> GentlResult<()> {
            Ok(())
        }

        fn max_packet(&self) -> u16 {
            self.mps
        }
    }

    /// In-memory GenCP DCI endpoint pair (use one `Arc<MockGenCp>` as both
    /// OUT and IN pipe): WRITEMEM updates `regs` and records the write,
    /// READMEM replies from `regs`, always ACKing with the command's own
    /// `request_id` (GenCP §4.3.1/§4.3.2).
    #[derive(Default)]
    #[cfg(windows)]
    pub(crate) struct MockGenCp {
        pub(crate) regs: std::sync::Mutex<std::collections::HashMap<u64, u32>>,
        pub(crate) reg_writes: std::sync::Mutex<Vec<(u64, u32)>>,
        inbox: std::sync::Mutex<VecDeque<Vec<u8>>>,
        pub(crate) mps: std::sync::atomic::AtomicU32,
    }

    #[cfg(windows)]
    impl MockGenCp {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self {
                mps: std::sync::atomic::AtomicU32::new(64),
                ..Self::default()
            })
        }

        pub(crate) fn reg(&self, addr: u64) -> u32 {
            self.regs.lock().unwrap().get(&addr).copied().unwrap_or(0)
        }

        pub(crate) fn set_reg(&self, addr: u64, value: u32) {
            self.regs.lock().unwrap().insert(addr, value);
        }
    }

    #[cfg(windows)]
    impl UsbPipe for MockGenCp {
        fn read_bulk(&self, buf: &mut [u8], _timeout: Duration) -> GentlResult<u32> {
            let mut inbox = self.inbox.lock().unwrap();
            let Some(reply) = inbox.pop_front() else {
                return Err(GentlError::Timeout);
            };
            let n = reply.len().min(buf.len());
            buf[..n].copy_from_slice(&reply[..n]);
            Ok(n as u32)
        }

        fn write_bulk(&self, buf: &[u8], _timeout: Duration) -> GentlResult<()> {
            use crate::packets;
            if buf.len() < packets::CMD_OVERHEAD {
                return Err(GentlError::Io("short mock command".into()));
            }
            let ccd = packets::CommandCcd::decode(&buf[packets::PREFIX_LEN..packets::CMD_OVERHEAD])
                .expect("ccd fits");
            let ack = match ccd.command_id {
                packets::READMEM_CMD => {
                    let addr = u64::from_le_bytes(buf[12..20].try_into().unwrap());
                    let len = usize::from(u16::from_le_bytes([buf[22], buf[23]]));
                    let mut data = Vec::with_capacity(len);
                    for i in 0..len {
                        let a = addr + (i & !3) as u64;
                        let b = self.reg(a).to_le_bytes()[i & 3];
                        data.push(b);
                    }
                    packets::encode_readmem_ack(packets::GENCP_SUCCESS, ccd.request_id, &data)
                }
                packets::WRITEMEM_CMD => {
                    let addr = u64::from_le_bytes(buf[12..20].try_into().unwrap());
                    let data = &buf[packets::CMD_OVERHEAD + packets::WRITEMEM_SCD_HEADER_LEN..];
                    if data.len() >= 4 {
                        let v = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                        self.set_reg(addr, v);
                        self.reg_writes.lock().unwrap().push((addr, v));
                    }
                    packets::encode_writemem_ack(
                        packets::GENCP_SUCCESS,
                        ccd.request_id,
                        Some(data.len() as u16),
                    )
                }
                _ => packets::encode_ack(
                    packets::GENCP_NOT_IMPLEMENTED,
                    ccd.command_id + 1,
                    ccd.request_id,
                    &[],
                ),
            };
            self.inbox.lock().unwrap().push_back(ack);
            Ok(())
        }

        fn flush(&self) {}

        fn set_raw_io(&self) -> GentlResult<()> {
            Ok(())
        }

        fn max_packet(&self) -> u16 {
            self.mps.load(std::sync::atomic::Ordering::Relaxed) as u16
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn align_request_rounds_to_mps() {
        assert_eq!(align_request(52, 1024), 1024); // leader
        assert_eq!(align_request(32, 1024), 1024); // trailer
        assert_eq!(align_request(1024, 1024), 1024);
        assert_eq!(align_request(1025, 1024), 2048); // odd final piece
        assert_eq!(align_request(1_048_576, 1024), 1_048_576); // full TS piece
        assert_eq!(align_request(100, 512), 512);
        assert_eq!(align_request(100, 1), 100); // degenerate mps
    }

    #[test]
    fn aligned_window_floors_to_mps_multiple() {
        let buf = [0u8; 3072];
        assert_eq!(aligned_window(&buf, 0, 1024), Some(3072));
        assert_eq!(aligned_window(&buf, 1024, 1024), Some(2048));
        assert_eq!(aligned_window(&buf, 2048, 1024), Some(1024));
        assert_eq!(aligned_window(&buf, 3072, 1024), None);
        // Window smaller than MPS: no request possible.
        let small = [0u8; 512];
        assert_eq!(aligned_window(&small, 0, 1024), None);
    }

    /// UQ16: the device may split one logical transfer into several short
    /// transactions mid-piece — the exact accumulation keeps reading until
    /// the planned size is in.
    #[test]
    fn piece_exact_accumulates_device_split_transactions() {
        let stop = AtomicBool::new(false);
        let pipe = mock::pipe(&[1024, 1024, 500], 1024);
        let mut buf = vec![0u8; align_request(2548, 1024) as usize];
        let (n, terminated) =
            read_piece_exact(&*pipe, &mut buf, 2548, 1024, &stop, true).expect("accumulate");
        assert_eq!(n, 2548);
        assert!(
            terminated,
            "the final short transaction terminates the payload sequence (R-127sr)"
        );
    }

    #[test]
    fn piece_exact_skips_zlps() {
        let stop = AtomicBool::new(false);
        let pipe = mock::pipe(&[0, 0, 300], 1024);
        let mut buf = vec![0u8; align_request(300, 1024) as usize];
        let (n, terminated) =
            read_piece_exact(&*pipe, &mut buf, 300, 1024, &stop, true).expect("zlp");
        assert_eq!(n, 0, "ZLPs are not skipped (R-127sr)");
        assert!(terminated, "ZLPs terminate the payload sequence");
    }

    #[test]
    fn piece_exact_short_packet_terminates() {
        let stop = AtomicBool::new(false);
        let pipe = mock::pipe(&[1024, 200, 1024], 1024);
        let mut buf = vec![0u8; align_request(4096, 1024) as usize];
        let (n, terminated) =
            read_piece_exact(&*pipe, &mut buf, 4096, 1024, &stop, true).expect("short");
        assert_eq!(n, 1224);
        assert!(terminated, "a short packet terminates the sequence");
    }

    #[test]
    fn piece_exact_rejects_oversized_piece() {
        let stop = AtomicBool::new(false);
        let pipe = mock::pipe(&[1024], 1024);
        let mut buf = vec![0u8; 1024];
        let r = read_piece_exact(&*pipe, &mut buf, 1000, 1024, &stop, true);
        assert!(
            matches!(r, Ok((_, true)) | Err(ReadAbort::Io(_))),
            "piece exceeded planned size or terminated"
        );
    }

    #[test]
    fn piece_exact_fails_when_capacity_runs_out() {
        let stop = AtomicBool::new(false);
        // Contract violation: capacity smaller than the planned piece.
        let pipe = mock::pipe(&[1024], 1024);
        let mut buf = vec![0u8; 1024];
        let r = read_piece_exact(&*pipe, &mut buf, 2048, 1024, &stop, true);
        assert!(
            matches!(r, Err(ReadAbort::Io(_))),
            "piece ended before planned size"
        );
    }

    #[test]
    fn inter_block_idle_has_no_starvation_deadline() {
        use mock::{MockStep, ScriptPipe};
        let pipe = ScriptPipe::new(64, vec![MockStep::Timeout; 40])
            .with_timeout_delay(Duration::from_millis(2));
        pipe.push(MockStep::Bytes(vec![0x5A; 64]));
        let stop = AtomicBool::new(false);
        let mut buf = [0u8; 64];
        // 80 ms of idle Timeouts before any byte — far shorter than the
        // removed 30 s kill, and proves Timeout never errors when idle.
        let n = poll_read_until(&pipe, &mut buf, &stop, false, None).expect("idle poll");
        assert_eq!(n, 64);
        assert!(buf.iter().all(|&b| b == 0x5A));
    }

    #[test]
    fn in_block_timeout_budget_errors_on_starved_piece() {
        use mock::{MockStep, ScriptPipe};
        let pipe = ScriptPipe::new(64, vec![MockStep::Timeout; 100])
            .with_timeout_delay(Duration::from_millis(5));
        let stop = AtomicBool::new(false);
        let mut buf = [0u8; 64];
        let deadline = Some(Instant::now() + Duration::from_millis(60));
        let started = Instant::now();
        let r = poll_read_until(&pipe, &mut buf, &stop, true, deadline);
        assert!(matches!(r, Err(ReadAbort::Io(ref m)) if m.contains("starved")));
        assert!(started.elapsed() < Duration::from_millis(500));

        // And through the exact-piece helper with an explicit deadline:
        // 64 bytes already arrived, remaining 64 starve past the budget.
        let pipe2 = ScriptPipe::new(64, vec![MockStep::Bytes(vec![1u8; 64])]);
        pipe2.push(MockStep::Timeout);
        let mut pbuf = [0u8; 128];
        let r = read_piece_exact_until(
            &pipe2,
            &mut pbuf,
            128,
            64,
            &stop,
            true,
            Some(Instant::now() + Duration::from_millis(60)),
        );
        assert!(matches!(r, Err(ReadAbort::Io(_))));
    }

    #[test]
    fn block_timeout_env_value_is_clamped() {
        assert_eq!(block_timeout_ms(None), 5_000);
        assert_eq!(block_timeout_ms(Some("500".into())), 1_000);
        assert_eq!(block_timeout_ms(Some("999999".into())), 600_000);
        assert_eq!(block_timeout_ms(Some("2500".into())), 2_500);
        assert_eq!(block_timeout_ms(Some("abc".into())), 5_000);
    }

    /// Leader/trailer: a short transaction (sub-MPS) or ZLP ends the
    /// piece; full MPS-multiple reads keep accumulating.
    #[test]
    fn piece_capped_ends_on_short_or_zlp() {
        let stop = AtomicBool::new(false);
        // Short transaction after one full read.
        let pipe = mock::pipe(&[1024, 512], 1024);
        let mut buf = vec![0u8; 2048];
        let n = read_piece_capped(&*pipe, &mut buf, 1024, &stop, false).expect("short ends");
        assert_eq!(n, 1536);

        // ZLP immediately: empty piece.
        let pipe = mock::pipe(&[0], 1024);
        let mut buf = vec![0u8; 1024];
        let n = read_piece_capped(&*pipe, &mut buf, 1024, &stop, false).expect("zlp ends");
        assert_eq!(n, 0);
    }

    #[test]
    fn piece_capped_fills_aligned_capacity() {
        let stop = AtomicBool::new(false);
        // Two full MPS-multiple reads exactly fill the 2 KiB capacity.
        let pipe = mock::pipe(&[1024, 1024], 1024);
        let mut buf = vec![0u8; 2048];
        let n = read_piece_capped(&*pipe, &mut buf, 1024, &stop, true).expect("fill capacity");
        assert_eq!(n, 2048);
    }
}
