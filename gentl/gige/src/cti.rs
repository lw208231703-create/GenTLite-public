//! Module objects behind the GenTL handles and the ownership graph between
//! them.
//!
//! Handle ownership follows the GenTL module hierarchy:
//! - `TlSystem` is owned by the `TL_HANDLE` box; it holds the enumerated
//!   interface list and the set of currently opened interface IDs.
//! - `GevInterface` instances in the TL list are enumeration *templates*.
//!   `TLOpenInterface` clones one into a fresh instance owned by the
//!   `IF_HANDLE` box, so stale child handles can never revive: a
//!   `GevDevice`/`DevicePort` holds a `Weak` reference to its parent
//!   instance, which dies for good when its handle is closed.
//! - `GevDevice` is owned by the `DEV_HANDLE` box; `DevicePort` holds a
//!   `Weak<GevDevice>` and becomes `GC_ERR_INVALID_HANDLE` after `DevClose`.

use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, Weak};

use gentl_core::{Module, ModuleType};
use gentl_gvcp::{DiscoveryInfo, GvcpClient};

use crate::discovery::NicInfo;
use crate::stream::{EventModule, GevBuffer, GevDataStream};

/// System (TL) module: one per process, created by `TLOpen`.
pub struct TlSystem {
    /// The Basler-style single aggregate interface template.
    pub interfaces: Mutex<Vec<Arc<GevInterface>>>,
    /// NICs used as discovery inputs for the aggregate interface.
    pub nics: Mutex<Vec<NicInfo>>,
    /// IDs of interfaces with a live `IF_HANDLE`; `TLOpenInterface` refuses
    /// a second instantiation with `GC_ERR_RESOURCE_IN_USE` (GenTL 1.6
    /// §6.3.2.7).
    pub opened_interfaces: Mutex<HashSet<String>>,
}

impl TlSystem {
    pub fn new(interfaces: Vec<Arc<GevInterface>>, nics: Vec<NicInfo>) -> Arc<Self> {
        Arc::new(Self {
            interfaces: Mutex::new(interfaces),
            nics: Mutex::new(nics),
            opened_interfaces: Mutex::new(HashSet::new()),
        })
    }
}

/// The single Basler-style aggregate interface: one interface
/// spanning all NICs (observed on MvProducerGEV.cti).
pub struct GevInterface {
    /// Devices found by the last `IFUpdateDeviceList`.
    pub devices: Mutex<Vec<DeviceEntry>>,
    /// Device IDs with a live `DEV_HANDLE`; guards `IFOpenDevice`.
    pub opened_devices: Mutex<HashSet<String>>,
    pub parent: Weak<TlSystem>,
}

impl GevInterface {
    pub const ID: &'static str = crate::discovery::AGGREGATE_IFACE_ID;
    pub const DISPLAY_NAME: &'static str = crate::discovery::AGGREGATE_IFACE_DISPLAY_NAME;

    pub fn new_template(parent: &Arc<TlSystem>) -> Arc<Self> {
        Arc::new(Self {
            devices: Mutex::new(Vec::new()),
            opened_devices: Mutex::new(HashSet::new()),
            parent: Arc::downgrade(parent),
        })
    }

    /// Instantiation handed out by `TLOpenInterface`: a fresh object so a
    /// later re-open never resurrects children of a closed instance.
    pub fn instantiate(self: &Arc<Self>) -> Arc<Self> {
        Arc::new(Self {
            devices: Mutex::new(Vec::new()),
            opened_devices: Mutex::new(HashSet::new()),
            parent: self.parent.clone(),
        })
    }
}

/// One device entry in an interface's device list.
pub struct DeviceEntry {
    /// GenTL device ID (MAC string, see docs/00-governance/OPEN-QUESTIONS.md Q4).
    pub id: String,
    pub discovery: DiscoveryInfo,
}

/// Device access level the producer acquired on the control channel.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DeviceAccess {
    /// No CCP write: read-only (monitor) control channel.
    Monitor,
    /// CCP control access (other hosts may read).
    Control,
    /// CCP exclusive access.
    Exclusive,
}

/// An opened remote device: GVCP control channel + heartbeat worker.
pub struct GevDevice {
    pub id: String,
    pub discovery: DiscoveryInfo,
    pub access: DeviceAccess,
    /// Streaming transport selected at open time from the device's
    /// Streaming Capability register (spec §36.27/§36.38). Only GVSP is
    /// implemented; a GVRSP-only device is rejected at open.
    pub transport: StreamTransport,
    /// GVCP Capability test_data bit (print bit 6, 1.2 §27.28 / 3.0 §36.29;
    /// mask [`registers::GVCP_CAPABILITY_TEST_DATA`]): the device fills
    /// test packet payloads with the §24.5.1 LFSR stream. Read once at
    /// open; a read failure degrades to false (payload content then stays
    /// unvalidated, which §24.5 permits for non-declaring devices).
    pub test_data_supported: bool,
    /// GVCP Capability packet_resend bit (print bit 29, mask
    /// [`registers::GVCP_CAPABILITY_PACKET_RESEND`]): the device answers
    /// PACKETRESEND_CMD (§16.7). R-197ca: the producer must not send
    /// resend requests without this bit.
    pub packet_resend_supported: bool,
    /// Shared with the heartbeat thread; `GvcpClient` documents that
    /// sharing needs external synchronization.
    pub client: Arc<Mutex<GvcpClient>>,
    /// Cached location of the GenICam `PayloadSize` feature register.
    /// Outer `None` = not probed yet; inner `None` = the device XML has no
    /// usable `PayloadSize` feature, so the size stays unknown until the
    /// first GVSP leader.
    pub payload_reg: Mutex<Option<Option<crate::payload::PayloadReg>>>,
    /// Sending on or dropping this sender wakes the heartbeat's
    /// `recv_timeout` immediately so `close` never waits out `period`.
    pub hb_stop_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    pub heartbeat_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Set when close begins; heartbeat never triggers control loss after.
    pub stopping: AtomicBool,
    /// Set once when CCP ownership is lost (CCP bits cleared or repeated
    /// CCP read failures); DSStartAcquisition / DevOpenDataStream deny.
    pub control_lost: AtomicBool,
    /// Weak references to opened data streams so heartbeat loss can abort
    /// their engines and event queues without keeping streams alive.
    pub live_streams: Mutex<Vec<Weak<GevDataStream>>>,
    /// Stream IDs with a live `DS_HANDLE`; guards `DevOpenDataStream`
    /// (GenTL 1.6 §6.3.4.6: a second open of the same ID is
    /// GC_ERR_RESOURCE_IN_USE).
    pub opened_streams: Mutex<HashSet<String>>,
    /// Message-channel device events (GenTL `EVENT_REMOTE_DEVICE`): at most
    /// one module per event type plus the receiver pump (see events.rs).
    pub events: crate::events::DeviceEvents,
    pub parent: Weak<GevInterface>,
}

/// Streaming transport negotiated with the device (spec §36.27 capability,
/// §36.38 selection). GVSP is the only implemented backend; the variant
/// list is where a future GVRSP (RoCEv2, spec Part 4) backend plugs in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamTransport {
    Gvsp,
}

/// The remote device port handed out by `DevGetPort`. Wraps the device
/// weakly so the port dies together with the device handle.
pub struct DevicePort {
    pub device: Weak<GevDevice>,
}

// Module trait --------------------------------------------------------------

macro_rules! impl_module {
    ($ty:ty, $kind:expr) => {
        impl_module!($ty, $kind, |_| {});
    };
    ($ty:ty, $kind:expr, $shutdown:expr) => {
        impl Module for $ty {
            fn module_type(&self) -> ModuleType {
                $kind
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
            fn as_any_arc(self: Arc<Self>) -> Arc<dyn std::any::Any + Send + Sync> {
                self
            }
            fn shutdown(&self) {
                // GCCloseLib path: release transport resources without a
                // consumer Close call (GenTL 6.3.1.1).
                let f: fn(&$ty) = $shutdown;
                f(self);
            }
        }
    };
}

impl_module!(TlSystem, ModuleType::System);
impl_module!(GevInterface, ModuleType::Interface);
impl_module!(GevDevice, ModuleType::Device, |d: &GevDevice| {
    d.close();
    if let Ok(mut opened) = d.opened_streams.lock() {
        opened.clear();
    }
});
impl_module!(DevicePort, ModuleType::Port);
impl_module!(GevDataStream, ModuleType::DataStream, |s: &GevDataStream| {
    s.close();
});
impl_module!(GevBuffer, ModuleType::Buffer);
impl_module!(EventModule, ModuleType::Event, |e: &EventModule| {
    e.queue.mark_dead();
});

#[cfg(test)]
mod tests {
    use super::*;
    use gentl_core::{from_handle, to_handle};

    #[test]
    fn handle_roundtrip_and_wrong_type() {
        let tl = TlSystem::new(Vec::new(), Vec::new());
        let h = to_handle(tl);
        // Same type: fine.
        let back = unsafe { from_handle::<TlSystem>(h) };
        assert!(back.is_ok());
        // Wrong type: GC_ERR_INVALID_HANDLE path, no crash.
        let wrong = unsafe { from_handle::<GevInterface>(h) };
        assert!(wrong.is_err());
        unsafe { gentl_core::free_handle(h) };
        // Null: error, no crash.
        assert!(unsafe { from_handle::<TlSystem>(std::ptr::null_mut()) }.is_err());
    }
}
