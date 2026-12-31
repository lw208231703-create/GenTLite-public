//! WinUSB backend (Windows): overlapped pipe I/O with timeouts,
//! interface collection walking associated interfaces, and RAW_IO pipe
//! policy. This is the pre-port usbio.rs code with the endpoint surface
//! expressed as [`UsbPipe`] impls — the I/O semantics (overlapped
//! completion, timeout cancel via AbortPipe+ResetPipe, RAW_IO contract)
//! are unchanged.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gentl_core::{GentlError, GentlResult};
use windows_sys::Win32::Devices::Usb::{
    UsbdPipeTypeBulk, WinUsb_AbortPipe, WinUsb_FlushPipe, WinUsb_GetOverlappedResult,
    WinUsb_QueryInterfaceSettings, WinUsb_QueryPipe, WinUsb_ReadPipe, WinUsb_ResetPipe,
    WinUsb_SetPipePolicy, WinUsb_WritePipe, RAW_IO, USB_INTERFACE_DESCRIPTOR,
    WINUSB_INTERFACE_HANDLE, WINUSB_PIPE_INFORMATION,
};
use windows_sys::Win32::Foundation::{GetLastError, HANDLE, WAIT_OBJECT_0, WIN32_ERROR};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows_sys::Win32::System::IO::OVERLAPPED;

use crate::descriptors::{
    USB_CLASS_MISC, USB_INTERFACE_SUBCLASS_U3V, USB_PROTOCOL_CONTROL, USB_PROTOCOL_EVENT,
    USB_PROTOCOL_STREAMING,
};
use crate::discovery::OpenedDevice;
use crate::usbio::UsbPipe;

pub fn last_error_text() -> String {
    let code = unsafe { GetLastError() };
    format!("win32 error {code}")
}

/// Owns a manual-reset event used for one overlapped operation at a time.
pub struct Overlapped {
    inner: OVERLAPPED,
    event: HANDLE,
}

impl Overlapped {
    pub fn new() -> GentlResult<Self> {
        // NULL name: unnamed event object (an empty string would create
        // a *named* object shared across calls).
        let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if event.is_null() {
            return Err(GentlError::Io("CreateEvent".into()));
        }
        Ok(Self {
            inner: unsafe { std::mem::zeroed() },
            event,
        })
    }

    pub fn as_mut_ptr(&mut self) -> *mut OVERLAPPED {
        self.inner.hEvent = self.event;
        &mut self.inner
    }

    pub fn event(&self) -> HANDLE {
        self.event
    }

    /// Wait for the pending operation; false on timeout (operation still
    /// pending — cancel with `cancel_pending` before reusing).
    pub fn wait(&mut self, timeout: Duration) -> bool {
        let ms = timeout.as_millis().min(u32::MAX as u128) as u32;
        let r = unsafe { WaitForSingleObject(self.event, ms) };
        r == WAIT_OBJECT_0
    }

    /// Bytes transferred of the completed operation. WinUSB documents
    /// `WinUsb_GetOverlappedResult` (the interface handle is an opaque
    /// context, not a kernel HANDLE).
    pub fn result(&mut self, winusb: WINUSB_INTERFACE_HANDLE) -> std::io::Result<u32> {
        let mut transferred: u32 = 0;
        let ok = unsafe { WinUsb_GetOverlappedResult(winusb, &self.inner, &mut transferred, 1) };
        if ok == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(transferred)
        }
    }
}

impl Drop for Overlapped {
    fn drop(&mut self) {
        unsafe {
            let _ = windows_sys::Win32::Foundation::CloseHandle(self.event);
        }
    }
}

/// Synchronous-style overlapped write of the whole buffer. WinUSB
/// returns ERROR_IO_PENDING for the overlapped path; we wait up to
/// `timeout`.
fn write_pipe(
    winusb: WINUSB_INTERFACE_HANDLE,
    pipe: u8,
    buf: &[u8],
    timeout: Duration,
) -> GentlResult<()> {
    let mut ov = Overlapped::new()?;
    let mut written: u32 = 0;
    let ok = unsafe {
        WinUsb_WritePipe(
            winusb,
            pipe,
            buf.as_ptr() as *mut u8,
            buf.len() as u32,
            &mut written,
            ov.as_mut_ptr(),
        )
    };
    let last: WIN32_ERROR = unsafe { GetLastError() };
    if ok == 0 {
        // ERROR_IO_PENDING (997) is the normal overlapped path.
        if last != 997 {
            // Non-timeout failure may have stalled the pipe (UQ6): clear
            // the STALL state best-effort before reporting the error.
            unsafe {
                let _ = WinUsb_ResetPipe(winusb, pipe);
            }
            return Err(GentlError::Io(format!("WinUsb_WritePipe: {last}")));
        }
        if !ov.wait(timeout) {
            cancel_pending(winusb, pipe, ov.event());
            return Err(GentlError::Timeout);
        }
        let n = ov
            .result(winusb)
            .map_err(|e| GentlError::Io(format!("WritePipe overlapped: {e}")))?;
        if n as usize != buf.len() {
            return Err(GentlError::Io(format!(
                "WritePipe short: {n}/{}",
                buf.len()
            )));
        }
    }
    Ok(())
}

/// Classic overlapped read into the caller's buffer; a timeout cancels
/// the transfer (abort + reset, audit B11) before returning Timeout.
/// Used for control/event pipes, whose callers abandon timed-out
/// transactions.
fn read_pipe_cancel_on_timeout(
    winusb: WINUSB_INTERFACE_HANDLE,
    pipe: u8,
    buf: &mut [u8],
    timeout: Duration,
) -> GentlResult<u32> {
    let mut ov = Overlapped::new()?;
    let mut read: u32 = 0;
    let ok = unsafe {
        WinUsb_ReadPipe(
            winusb,
            pipe,
            buf.as_mut_ptr(),
            buf.len() as u32,
            &mut read,
            ov.as_mut_ptr(),
        )
    };
    let last: WIN32_ERROR = unsafe { GetLastError() };
    if ok != 0 {
        return Ok(read); // completed inline (possible for 0-length)
    }
    if last != 997 {
        unsafe {
            let _ = WinUsb_ResetPipe(winusb, pipe);
        }
        return Err(GentlError::Io(format!("WinUsb_ReadPipe: {last}")));
    }
    if !ov.wait(timeout) {
        cancel_pending(winusb, pipe, ov.event());
        return Err(GentlError::Timeout);
    }
    let n = ov
        .result(winusb)
        .map_err(|e| GentlError::Io(format!("ReadPipe overlapped: {e}")))?;
    Ok(n)
}

/// Cancel a stuck WRITE so the pipe stays usable after a timeout (read
/// timeouts keep the transfer outstanding instead — see WinUsbPipe).
fn cancel_pending(winusb: WINUSB_INTERFACE_HANDLE, pipe: u8, event: HANDLE) {
    unsafe {
        let _ = WinUsb_AbortPipe(winusb, pipe);
    }
    // The aborted overlapped op completes with ERROR_OPERATION_ABORTED;
    // drain the event so the next user of the pipe starts clean.
    let _ = unsafe { WaitForSingleObject(event, 1000) };
    // Audit B11: AbortPipe leaves the pipe in an indeterminate state;
    // WinUSB requires a reset before the pipe is reused.
    unsafe {
        let _ = WinUsb_ResetPipe(winusb, pipe);
    }
}

/// Enable RAW_IO on a streaming (bulk IN) pipe.
///
/// RAW_IO bypasses WinUSB's normal request-queuing layer and submits reads
/// directly to the USB core stack, eliminating the inter-request gaps that
/// some host controllers (laptops in particular) exhibit and that throttle
/// high-bandwidth streams (field-proven on a bulk UVC device; see
/// docs/00-governance/OPEN-QUESTIONS.md UQ16 and docs/00-governance/PENDING.md R1 — including the
/// request-length alignment contract exercised here).
///
/// Contract the receiver relies on (MSDN): with RAW_IO every request
/// length must be a multiple of the endpoint `wMaxPacketSize`; a request
/// still completes on buffer-full or short packet, so U3V piece
/// boundaries (each block piece is its own transfer, §5.2.1.2/§5.2.1.4)
/// keep their meaning via `actual_length`.
fn set_raw_io(handle: WINUSB_INTERFACE_HANDLE, pipe: u8) -> GentlResult<()> {
    let value: u8 = 1; // TRUE
    let ok =
        unsafe { WinUsb_SetPipePolicy(handle, pipe, RAW_IO, 1, &value as *const u8 as *const _) };
    if ok == 0 {
        return Err(GentlError::Io(format!(
            "WinUsb_SetPipePolicy(RAW_IO) pipe 0x{pipe:02x}: {}",
            last_error_text()
        )));
    }
    Ok(())
}

/// One endpoint of a U3V interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PipeInfo {
    pub pipe_id: u8,
    pub is_in: bool,
    /// `wMaxPacketSize` of the endpoint (RAW_IO needs it for request
    /// alignment).
    pub max_packet: u16,
}

/// All interfaces of an opened U3V device with their bulk pipes.
///
/// The raw handles are owned here (`_owner` keeps the file + default
/// interface handle; `associated` the WinUsb_GetAssociatedInterface
/// results, freed with WinUsb_Free on drop); every endpoint is handed out
/// as a [`WinUsbPipe`] wrapper. The device module holding this set must
/// be `Send + Sync` (GenTL handles cross threads; gige's `GevDevice`
/// wraps the same kind of resource).
pub struct InterfaceSet {
    /// All opened interface devices (one per MI_xN child of a composite
    /// device); every pipe borrows its handle, so the set must outlive
    /// the pipes.
    owners: Vec<OpenedDevice>,
    pub control_out: Option<Arc<dyn UsbPipe>>,
    pub control_in: Option<Arc<dyn UsbPipe>>,
    pub event_in: Option<Arc<dyn UsbPipe>>,
    pub stream_in: Vec<Arc<dyn UsbPipe>>,
}

impl InterfaceSet {
    /// Classify the bulk pipes of EVERY interface device by the U3V
    /// interface protocol (§3.2.4/3.2.6/3.2.7). One WinUSB handle per
    /// MI_xN interface: per-interface driver bindings (Zadig style) are
    /// independent device nodes, so WinUsb_GetAssociatedInterface sees
    /// none of them and each interface needs its own CreateFile+WinUSB.
    /// Stream interfaces keep descriptor order (CR-123st: stream index =
    /// SIRM order).
    #[cfg(test)]
    pub(crate) fn for_test(
        control_out: Option<Arc<dyn UsbPipe>>,
        control_in: Option<Arc<dyn UsbPipe>>,
        event_in: Option<Arc<dyn UsbPipe>>,
        stream_in: Vec<Arc<dyn UsbPipe>>,
    ) -> Self {
        Self {
            owners: Vec::new(),
            control_out,
            control_in,
            event_in,
            stream_in,
        }
    }

    pub fn collect(owners: Vec<OpenedDevice>) -> GentlResult<Self> {
        if owners.is_empty() {
            return Err(GentlError::Io("device has no openable interface".into()));
        }
        let mut set = Self {
            control_out: None,
            control_in: None,
            event_in: None,
            stream_in: Vec::new(),
            owners,
        };
        for h in set.owners.iter().map(|o| o.winusb) {
            let Some((iface_desc, pipes)) = interface_pipes(h) else {
                continue;
            };
            if iface_desc.bInterfaceClass != USB_CLASS_MISC
                || iface_desc.bInterfaceSubClass != USB_INTERFACE_SUBCLASS_U3V
            {
                continue;
            }
            match iface_desc.bInterfaceProtocol {
                USB_PROTOCOL_CONTROL => {
                    for p in pipes {
                        let pipe: Arc<dyn UsbPipe> = Arc::new(WinUsbPipe {
                            handle: h,
                            pipe: p.pipe_id,
                            mps: p.max_packet,
                            keep_pending: false,
                            stop: Mutex::new(None),
                        });
                        if p.is_in {
                            set.control_in.get_or_insert(pipe);
                        } else {
                            set.control_out.get_or_insert(pipe);
                        }
                    }
                }
                USB_PROTOCOL_EVENT => {
                    for p in pipes {
                        if p.is_in {
                            set.event_in.get_or_insert(Arc::new(WinUsbPipe {
                                handle: h,
                                pipe: p.pipe_id,
                                mps: p.max_packet,
                                keep_pending: false,
                                stop: Mutex::new(None),
                            }));
                        }
                    }
                }
                USB_PROTOCOL_STREAMING => {
                    for p in pipes {
                        if p.is_in {
                            // Stream reads write directly into the caller's
                            // buffer and never outlive read_bulk (stop/cap
                            // triggers AbortPipe+ResetPipe before return),
                            // avoiding a staging-buffer copy per piece.
                            set.stream_in.push(Arc::new(WinUsbPipe {
                                handle: h,
                                pipe: p.pipe_id,
                                mps: p.max_packet,
                                keep_pending: true,
                                stop: Mutex::new(None),
                            }));
                        }
                    }
                }
                _ => {}
            }
        }
        if set.control_out.is_none() || set.control_in.is_none() {
            return Err(GentlError::Io(
                "device lacks the mandatory Device Control Interface bulk endpoints (R-11cd)"
                    .into(),
            ));
        }
        Ok(set)
    }
}

unsafe impl Send for InterfaceSet {}
unsafe impl Sync for InterfaceSet {}

/// WinUSB interface handle + endpoint implementing [`UsbPipe`], moved
/// into the receiver thread. The stream joins the thread before the
/// device module (which owns the handle set) can be dropped.
struct WinUsbPipe {
    handle: WINUSB_INTERFACE_HANDLE,
    pipe: u8,
    mps: u16,
    /// `true` on the bulk streaming pipe: `read_bulk` writes straight into
    /// the caller's buffer (no staging Vec + memcpy). `false` on
    /// control/event pipes: classic cancel-on-timeout overlapped I/O.
    keep_pending: bool,
    /// Shared receiver stop flag (injected via `set_stop_flag`), checked
    /// between short `WaitForSingleObject` segments so a blocking stream
    /// read reacts to stop within ~30 ms.
    stop: Mutex<Option<Arc<AtomicBool>>>,
}

/// Internal cap on one blocking stream `read_bulk` call. Sub-10 ms calls
/// (the pre-acquisition `drain_stale` probe, run while Stream Enable is
/// still 0) time out at their own timeout. Receiver polls pass
/// `STREAM_POLL` (100 ms) and block for up to 7 s (5 s block budget + 2 s
/// grace) before aborting, so normal inter-block pauses do not reset the
/// endpoint every 100 ms (audit B11 / vgige bring-up 2026-10-27) while a
/// hung transfer still cannot pin the caller's `buf` indefinitely.
fn stream_wait_cap(timeout: Duration) -> Duration {
    if timeout < Duration::from_millis(10) {
        timeout.max(Duration::from_millis(1))
    } else {
        timeout.max(Duration::from_secs(7))
    }
}

impl WinUsbPipe {
    fn is_stopped(&self) -> bool {
        self.stop
            .lock()
            .ok()
            .and_then(|g| g.as_ref().cloned())
            .is_some_and(|s| s.load(Ordering::SeqCst))
    }

    /// Direct zero-copy stream read into `buf`. Lifetime invariant: this
    /// never returns while the overlapped transfer into `buf` can still be
    /// outstanding — every non-completed exit goes through
    /// `cancel_pending` (AbortPipe + wait for completion + ResetPipe)
    /// before returning, so `buf` never outlives the kernel write target.
    fn read_stream_direct(&self, buf: &mut [u8], timeout: Duration) -> GentlResult<u32> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.is_stopped() {
            return Err(GentlError::Timeout);
        }
        // Box-pinned like PendingRead was: the kernel writes completion
        // status back through this address until completion/cancel.
        let mut ov = Box::new(Overlapped::new()?);
        let mut read: u32 = 0;
        let ok = unsafe {
            WinUsb_ReadPipe(
                self.handle,
                self.pipe,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut read,
                ov.as_mut_ptr(),
            )
        };
        let last: WIN32_ERROR = unsafe { GetLastError() };
        if ok != 0 {
            return Ok(read.min(buf.len() as u32));
        }
        if last != 997 {
            return Err(GentlError::Io(format!("WinUsb_ReadPipe: {last}")));
        }

        let cap = stream_wait_cap(timeout);
        let start = Instant::now();
        loop {
            if ov.wait(Duration::from_millis(30)) {
                let n = ov
                    .result(self.handle)
                    .map_err(|e| GentlError::Io(format!("ReadPipe overlapped: {e}")))?;
                return Ok(n.min(buf.len() as u32));
            }
            if self.is_stopped() || start.elapsed() >= cap {
                cancel_pending(self.handle, self.pipe, ov.event());
                return Err(GentlError::Timeout);
            }
        }
    }
}

impl UsbPipe for WinUsbPipe {
    fn read_bulk(&self, buf: &mut [u8], timeout: Duration) -> GentlResult<u32> {
        if !self.keep_pending {
            // Classic path (control/event): submit into the caller's
            // buffer; a timeout cancels + resets the pipe (audit B11)
            // because the GenCP client abandons timed-out transactions.
            return read_pipe_cancel_on_timeout(self.handle, self.pipe, buf, timeout);
        }
        self.read_stream_direct(buf, timeout)
    }

    fn write_bulk(&self, buf: &[u8], timeout: Duration) -> GentlResult<()> {
        write_pipe(self.handle, self.pipe, buf, timeout)
    }

    fn flush(&self) {
        // Same call as the pre-port error path in control.rs
        // (transaction failure → WinUsb_FlushPipe on the IN pipe).
        unsafe {
            let _ = WinUsb_FlushPipe(self.handle, self.pipe);
        }
    }

    fn reset_pipe(&self) {
        unsafe {
            let _ = WinUsb_ResetPipe(self.handle, self.pipe);
        }
    }

    fn set_stop_flag(&self, stop: Arc<AtomicBool>) {
        if let Ok(mut guard) = self.stop.lock() {
            *guard = Some(stop);
        }
    }

    fn set_raw_io(&self) -> GentlResult<()> {
        set_raw_io(self.handle, self.pipe)
    }

    fn max_packet(&self) -> u16 {
        self.mps
    }
}

unsafe impl Send for WinUsbPipe {}
unsafe impl Sync for WinUsbPipe {}

fn interface_pipes(
    h: WINUSB_INTERFACE_HANDLE,
) -> Option<(USB_INTERFACE_DESCRIPTOR, Vec<PipeInfo>)> {
    let mut iface_desc: USB_INTERFACE_DESCRIPTOR = unsafe { std::mem::zeroed() };
    let ok = unsafe { WinUsb_QueryInterfaceSettings(h, 0, &mut iface_desc) };
    if ok == 0 {
        return None;
    }
    let mut pipes = Vec::new();
    for i in 0..iface_desc.bNumEndpoints {
        let mut info: WINUSB_PIPE_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe { WinUsb_QueryPipe(h, 0, i, &mut info) };
        if ok == 0 {
            continue;
        }
        if info.PipeType != UsbdPipeTypeBulk {
            continue; // §3.2.4/§3.2.6/§3.2.7: U3V default interfaces use bulk only
        }
        pipes.push(PipeInfo {
            pipe_id: info.PipeId,
            is_in: info.PipeId & 0x80 != 0,
            max_packet: info.MaximumPacketSize,
        });
    }
    Some((iface_desc, pipes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_wait_cap_bounds_probe_and_poll() {
        assert_eq!(
            stream_wait_cap(Duration::from_millis(1)),
            Duration::from_millis(1)
        );
        assert_eq!(stream_wait_cap(Duration::ZERO), Duration::from_millis(1));
        assert_eq!(
            stream_wait_cap(Duration::from_millis(100)),
            Duration::from_secs(7)
        );
        assert_eq!(
            stream_wait_cap(Duration::from_secs(30)),
            Duration::from_secs(30)
        );
    }
}
