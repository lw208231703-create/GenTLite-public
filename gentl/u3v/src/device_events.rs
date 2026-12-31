//! Device Event Interface (DEI) pump and EVENT_REMOTE_DEVICE modules.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use gentl_core::event_queue::{Entry, EventQueue};
use gentl_core::types::EventType;
use gentl_core::{GentlError, GentlResult, Module, ModuleType};

use crate::cti::U3vDevice;
use crate::packets;
use crate::usbio::UsbPipe;

/// Bounded queue depth per DEI event module: a stalled consumer drops the
/// oldest queued event rather than growing memory without bound.
const EVENT_QUEUE_CAPACITY: usize = 1024;
/// Consecutive non-timeout DEI read errors after which the event channel
/// is declared dead and every registered module queue is `mark_dead()`ed.
const MAX_CONSECUTIVE_ERRORS: u32 = 100;

pub struct DeviceEventModule {
    pub event_type: EventType,
    pub queue: Arc<EventQueue>,
    max_event: usize,
}

impl DeviceEventModule {
    /// DEI buffer size (`EVENT_SIZE_MAX` / `EVENT_INFO_DATA_SIZE_MAX`);
    /// fixed for the lifetime of the registration.
    pub fn max_event_size(&self) -> usize {
        self.max_event
    }
}

impl Module for DeviceEventModule {
    fn module_type(&self) -> ModuleType {
        ModuleType::Event
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn std::any::Any + Send + Sync> {
        self
    }
}

struct EventPump {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
pub struct DeviceEvents {
    /// Serializes register/unregister/close so check+insert+pump start is
    /// atomic with respect to concurrent callers (GenTL 6.3.7.1). Lock
    /// order: `lifecycle` -> `modules` / `pump`; the pump thread itself only
    /// ever takes `modules` briefly to clone `Arc<EventQueue>`s and never
    /// touches `lifecycle` or `pump`, so joining while `lifecycle` is held
    /// cannot deadlock.
    lifecycle: Mutex<()>,
    modules: Arc<Mutex<HashMap<EventType, Arc<DeviceEventModule>>>>,
    pump: Mutex<Option<EventPump>>,
    max_event: AtomicUsize,
}

/// Pump body (standalone so it is unit-testable against fake `UsbPipe`s
/// without a full `U3vDevice`).
fn run_event_pump(
    pipe: Arc<dyn UsbPipe>,
    stop: Arc<AtomicBool>,
    modules: Arc<Mutex<HashMap<EventType, Arc<DeviceEventModule>>>>,
    event_len: usize,
) {
    run_event_pump_with_limits(
        pipe,
        stop,
        modules,
        event_len,
        MAX_CONSECUTIVE_ERRORS,
        Duration::from_millis(20),
    );
}

fn run_event_pump_with_limits(
    pipe: Arc<dyn UsbPipe>,
    stop: Arc<AtomicBool>,
    modules: Arc<Mutex<HashMap<EventType, Arc<DeviceEventModule>>>>,
    event_len: usize,
    max_errors: u32,
    backoff_base: Duration,
) {
    let mut buf = vec![0u8; event_len];
    let mut consecutive_errors: u32 = 0;
    while !stop.load(Ordering::Relaxed) {
        match pipe.read_bulk(&mut buf, Duration::from_millis(100)) {
            Ok(n) => {
                consecutive_errors = 0;
                if let Some(event) = packets::decode_event(&buf[..n as usize]) {
                    let payload = packets::encode_event(&event);
                    let queues: Vec<Arc<EventQueue>> = match modules.lock() {
                        Ok(m) => m.values().map(|m| m.queue.clone()).collect(),
                        Err(_) => break,
                    };
                    for queue in queues {
                        queue.push(Entry {
                            id: u64::from(event.event_id),
                            payload: payload.clone(),
                        });
                    }
                }
            }
            Err(GentlError::Timeout) => {
                // Normal idle poll timeout: poll again immediately without
                // an extra sleep adding event latency.
                continue;
            }
            Err(_) => {
                consecutive_errors = consecutive_errors.saturating_add(1);
                pipe.flush();
                pipe.reset_pipe();
                if consecutive_errors >= max_errors {
                    gentl_core::diag_log!(
                        gentl_core::diag::LogLevel::Warn,
                        "u3v-dei",
                        "DEI channel marked dead after {consecutive_errors} consecutive errors"
                    );
                    if let Ok(m) = modules.lock() {
                        for m in m.values() {
                            m.queue.mark_dead();
                        }
                    }
                    break;
                }
                let backoff = backoff_base
                    .saturating_mul(consecutive_errors)
                    .min(Duration::from_millis(200));
                std::thread::sleep(backoff);
            }
        }
    }
}

impl DeviceEvents {
    pub fn register(
        device: &Arc<U3vDevice>,
        event_type: EventType,
    ) -> GentlResult<Arc<DeviceEventModule>> {
        if event_type != gentl_core::types::EVENT_REMOTE_DEVICE {
            return Err(GentlError::NotImplemented("device event type"));
        }
        let _lifecycle = device
            .events
            .lifecycle
            .lock()
            .map_err(|_| GentlError::Io("events lifecycle lock poisoned".into()))?;
        let pipe = device
            .ifaces
            .event_in
            .clone()
            .ok_or(GentlError::NotAvailable)?;
        let eirm = device
            .bootstrap
            .eirm_address
            .ok_or(GentlError::NotAvailable)?;
        let event_len = device.events.event_buffer_size(device, pipe.as_ref(), eirm);
        let module = {
            let mut modules = device
                .events
                .modules
                .lock()
                .map_err(|_| GentlError::Io("events lock poisoned".into()))?;
            if modules.contains_key(&event_type) {
                return Err(GentlError::ResourceInUse);
            }
            let module = Arc::new(DeviceEventModule {
                event_type,
                queue: Arc::new(EventQueue::with_capacity_limit(EVENT_QUEUE_CAPACITY)),
                max_event: event_len,
            });
            modules.insert(event_type, module.clone());
            module
        };
        if let Err(e) = device.events.start_pump(device, pipe, eirm, event_len) {
            if let Ok(mut m) = device.events.modules.lock() {
                m.remove(&event_type);
            }
            module.queue.mark_dead();
            return Err(e);
        }
        Ok(module)
    }

    fn event_buffer_size(&self, device: &Arc<U3vDevice>, pipe: &dyn UsbPipe, eirm: u64) -> usize {
        let cached = self.max_event.load(Ordering::Acquire);
        if cached != 0 {
            return cached;
        }
        // R-119ch: submit every DEI IN transfer with the length advertised
        // in EIRM Maximum Event Transfer Length, rounded up to endpoint MPS.
        let max_event = device
            .client
            .lock()
            .ok()
            .and_then(|c| {
                c.read_reg(eirm + packets::eirm::MAX_EVENT_TRANSFER_LENGTH)
                    .ok()
            })
            .unwrap_or(4096);
        let len = (crate::usbio::align_request(max_event, pipe.max_packet()) as usize)
            .max(usize::from(pipe.max_packet().max(1)));
        self.max_event.store(len, Ordering::Release);
        len
    }

    /// Start the pump if not already running; caller holds `lifecycle`.
    fn start_pump(
        &self,
        device: &Arc<U3vDevice>,
        pipe: Arc<dyn UsbPipe>,
        eirm: u64,
        event_len: usize,
    ) -> GentlResult<()> {
        let mut guard = self
            .pump
            .lock()
            .map_err(|_| GentlError::Io("event pump lock poisoned".into()))?;
        if let Some(existing) = guard.as_ref() {
            let alive = existing.thread.as_ref().is_some_and(|t| !t.is_finished());
            if alive {
                return Ok(());
            }
        }
        // A previous pump exited (channel death or stopped): reap it.
        if let Some(mut old) = guard.take() {
            old.stop.store(true, Ordering::Relaxed);
            if let Some(thread) = old.thread.take() {
                let _ = thread.join();
            }
        }

        device
            .client
            .lock()
            .map_err(|_| GentlError::Io("control client lock poisoned".into()))?
            .write_reg(eirm + packets::eirm::EI_CONTROL, 1)?;

        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let modules = Arc::clone(&self.modules);
        let thread = match std::thread::Builder::new()
            .name(format!("u3v-dei-{}", device.id))
            .spawn(move || run_event_pump(pipe, thread_stop, modules, event_len))
        {
            Ok(thread) => thread,
            Err(e) => {
                if let Ok(c) = device.client.lock() {
                    let _ = c.write_reg(eirm + packets::eirm::EI_CONTROL, 0);
                }
                return Err(GentlError::Io(format!("spawn event pump: {e}")));
            }
        };
        *guard = Some(EventPump {
            stop,
            thread: Some(thread),
        });
        Ok(())
    }

    /// Stop and join the DEI pump (if present) without holding `modules`
    /// lock, then disable EI_CONTROL best-effort.
    fn stop_pump_and_disable(&self, device: &U3vDevice) {
        let pump = self.pump.lock().ok().and_then(|mut g| g.take());
        if let Some(mut pump) = pump {
            pump.stop.store(true, Ordering::Relaxed);
            if let Some(thread) = pump.thread.take() {
                let _ = thread.join();
            }
        }
        if let Some(eirm) = device.bootstrap.eirm_address {
            if let Ok(c) = device.client.lock() {
                let _ = c.write_reg(eirm + packets::eirm::EI_CONTROL, 0);
            }
        }
    }

    pub fn unregister(&self, device: &U3vDevice, event_type: EventType) -> GentlResult<()> {
        let _lifecycle = self
            .lifecycle
            .lock()
            .map_err(|_| GentlError::Io("events lifecycle lock poisoned".into()))?;
        let module = self
            .modules
            .lock()
            .map_err(|_| GentlError::Io("events lock poisoned".into()))?
            .remove(&event_type)
            .ok_or(GentlError::NotInitialized)?;
        module.queue.mark_dead();
        let empty = self.modules.lock().map(|m| m.is_empty()).unwrap_or(false);
        if empty {
            self.stop_pump_and_disable(device);
        }
        Ok(())
    }

    pub fn close(&self, device: &U3vDevice) {
        let _lifecycle = match self.lifecycle.lock() {
            Ok(guard) => guard,
            Err(_) => return,
        };
        if let Ok(mut modules) = self.modules.lock() {
            for module in modules.values() {
                module.queue.mark_dead();
            }
            modules.clear();
        }
        self.stop_pump_and_disable(device);
    }
}

impl Drop for DeviceEvents {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.pump.lock() {
            if let Some(mut pump) = guard.take() {
                pump.stop.store(true, Ordering::Relaxed);
                if let Some(thread) = pump.thread.take() {
                    let _ = thread.join();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usbio::mock::{MockStep, ScriptPipe};
    use gentl_core::event_queue::WaitResult;
    use gentl_core::types::EVENT_REMOTE_DEVICE;
    use std::time::Duration;

    fn test_module(queue: Arc<EventQueue>) -> Arc<DeviceEventModule> {
        Arc::new(DeviceEventModule {
            event_type: EVENT_REMOTE_DEVICE,
            queue,
            max_event: 1024,
        })
    }

    fn padded_event_bytes(id: u16, data: &[u8]) -> Vec<u8> {
        let mut b = packets::encode_event(&packets::EventPacket {
            event_id: id,
            timestamp: 99,
            data: data.to_vec(),
        });
        b.resize(512, 0xEE); // MPS padding that decode_event must trim
        b
    }

    #[test]
    fn pump_decodes_trims_and_pushes_to_bounded_queue() {
        let steps: Vec<MockStep> = (0..5u16)
            .map(|i| MockStep::Bytes(padded_event_bytes(0x1000 + i, &[i as u8; 3])))
            .collect();
        let pipe = Arc::new(ScriptPipe::new(512, steps));
        let stop = Arc::new(AtomicBool::new(false));
        let modules = Arc::new(Mutex::new(HashMap::new()));
        let queue = Arc::new(EventQueue::with_capacity_limit(EVENT_QUEUE_CAPACITY));
        modules
            .lock()
            .unwrap()
            .insert(EVENT_REMOTE_DEVICE, test_module(queue.clone()));

        // Push 5 real events through run_event_pump; also verify capacity
        // eviction directly with 1030 pushes against a 1024 queue.
        for i in 0..1030u64 {
            queue.push(Entry {
                id: i,
                payload: vec![i as u8],
            });
        }
        assert_eq!(queue.len(), 1024);
        assert_eq!(queue.num_dropped(), 6);

        // Run the pump on a fresh small queue for clean assertions.
        let queue2 = Arc::new(EventQueue::new());
        modules
            .lock()
            .unwrap()
            .insert(EVENT_REMOTE_DEVICE, test_module(queue2.clone()));
        queue2.flush();
        let stop_thread = stop.clone();
        let pipe_c = pipe.clone();
        let modules_c = modules.clone();
        let handle = std::thread::spawn(move || {
            run_event_pump(pipe_c, stop_thread, modules_c, 512);
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while queue2.len() < 5 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        stop.store(true, Ordering::Relaxed);
        handle.join().expect("pump join");

        for i in 0..5u16 {
            let ev = packets::decode_event(&match queue2.wait(Duration::from_millis(50)) {
                WaitResult::Entry(e) => e.payload,
                _ => panic!("missing event {i}"),
            })
            .expect("valid event payload");
            assert_eq!(ev.event_id, 0x1000 + i);
            assert_eq!(ev.data, vec![i as u8; 3], "MPS padding excluded");
        }
    }

    #[test]
    fn pump_error_backoff_resets_on_success_and_marks_dead_at_limit() {
        use std::sync::atomic::Ordering;
        // Persistent errors reaching limit -> mark_dead + thread exits.
        let pipe = Arc::new(ScriptPipe::new(512, vec![MockStep::Error("stall"); 10]));
        let queue = Arc::new(EventQueue::new());
        let modules = Arc::new(Mutex::new(HashMap::from([(
            EVENT_REMOTE_DEVICE,
            test_module(queue.clone()),
        )])));
        run_event_pump_with_limits(
            pipe.clone(),
            Arc::new(AtomicBool::new(false)),
            modules,
            512,
            5,
            Duration::from_millis(1),
        );
        assert!(queue.is_dead(), "queue marked dead at error limit");
        assert!(matches!(queue.wait(Duration::ZERO), WaitResult::Dead));
        assert_eq!(
            pipe.flushes.load(Ordering::SeqCst),
            5,
            "flush called per failed read"
        );
        assert_eq!(pipe.resets.load(Ordering::SeqCst), 5);

        // Errors interrupted by a successful event reset the counter.
        let mut steps = Vec::new();
        for _ in 0..3 {
            for _ in 0..4 {
                steps.push(MockStep::Error("transient"));
            }
            steps.push(MockStep::Bytes(padded_event_bytes(0x4FFF, &[])));
        }
        let pipe2 = Arc::new(ScriptPipe::new(512, steps));
        let queue2 = Arc::new(EventQueue::new());
        let modules2 = Arc::new(Mutex::new(HashMap::from([(
            EVENT_REMOTE_DEVICE,
            test_module(queue2.clone()),
        )])));
        let stop2 = Arc::new(AtomicBool::new(false));
        let stop_c = stop2.clone();
        let p2 = pipe2.clone();
        let m2 = modules2.clone();
        let h = std::thread::spawn(move || {
            run_event_pump_with_limits(p2, stop_c, m2, 512, 5, Duration::from_millis(1));
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while queue2.fired() < 3 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        stop2.store(true, Ordering::Relaxed);
        h.join().expect("join");
        assert!(!queue2.is_dead(), "interleaved success kept channel alive");
    }

    #[test]
    #[cfg(windows)]
    fn register_unregister_stops_and_restarts_pump() {
        use crate::usbio::mock::MockGenCp;
        let ctrl = MockGenCp::new();
        let event_pipe = Arc::new(ScriptPipe::new(512, vec![]));
        let device =
            crate::cti::make_test_device(ctrl.clone(), None, Some(event_pipe), Some(0x20_000));
        let eirm = 0x20_000;
        ctrl.set_reg(eirm + packets::eirm::MAX_EVENT_TRANSFER_LENGTH, 1000);
        let m1 = DeviceEvents::register(&device, EVENT_REMOTE_DEVICE).expect("register 1");
        assert_eq!(ctrl.reg(eirm + packets::eirm::EI_CONTROL), 1);
        assert!(device.events.pump.lock().unwrap().is_some());
        assert!(matches!(
            DeviceEvents::register(&device, EVENT_REMOTE_DEVICE),
            Err(GentlError::ResourceInUse)
        ));
        assert_eq!(m1.max_event_size(), 1024); // align_request(1000, mps=512)

        device
            .events
            .unregister(&device, EVENT_REMOTE_DEVICE)
            .expect("unregister");
        assert_eq!(ctrl.reg(eirm + packets::eirm::EI_CONTROL), 0);
        assert!(device.events.pump.lock().unwrap().is_none());

        // Re-register after last module removed starts the pump again.
        let m2 = DeviceEvents::register(&device, EVENT_REMOTE_DEVICE).expect("register 2");
        assert_eq!(ctrl.reg(eirm + packets::eirm::EI_CONTROL), 1);
        device
            .events
            .unregister(&device, EVENT_REMOTE_DEVICE)
            .expect("unregister 2");
        assert_eq!(ctrl.reg(eirm + packets::eirm::EI_CONTROL), 0);
        drop(m2);
    }
}
