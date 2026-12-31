//! Heartbeat ownership-loss handling, fast device close, and too-small
//! buffer reporting against the simulator over real GVCP/GVSP.

#![allow(non_snake_case)]

use std::ffi::c_char;
use std::net::Ipv4Addr;
use std::ptr;
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use gentl_core::types::*;
use gentl_gige::*;
use gentl_gvcp::registers;
use gentl_gvcp::GvcpClient;
use gentl_simulator::{SimCamera, SimConfig, StreamConfig, StreamingProtocol};

static TEST_LOCK: Mutex<()> = Mutex::new(());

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

fn start_sim(mac: [u8; 6], w: u32, h: u32) -> (gentl_simulator::SimCamera, gentl_gvcp::GvcpServer) {
    let cam = SimCamera::with_stream(
        SimConfig {
            mac,
            ip: Ipv4Addr::LOCALHOST,
            subnet_mask: Ipv4Addr::new(255, 0, 0, 0),
            gateway: Ipv4Addr::UNSPECIFIED,
            manufacturer_name: "GenTLite".into(),
            model_name: "SimCamHb".into(),
            device_version: "1.0.0".into(),
            serial_number: "SIM-HB".into(),
            streaming: StreamingProtocol::GvspOnly,
        },
        StreamConfig {
            width: w,
            height: h,
            pixel_format: 0x0108_0001,
            channels: 1,
            legacy_headers: false,
            chunk: None,
        },
    );
    let server = cam.start(0).expect("start sim");
    (cam, server)
}

fn open_if_and_dev(device_id: &str) -> (TLHandle, IFHandle, DevHandle) {
    assert_eq!(GCInitLib(), GC_ERR_SUCCESS);
    let mut tl: TLHandle = ptr::null_mut();
    assert_eq!(TLOpen(&mut tl), GC_ERR_SUCCESS);
    let mut num_ifaces = 0u32;
    assert_eq!(TLGetNumInterfaces(tl, &mut num_ifaces), GC_ERR_SUCCESS);
    assert!(num_ifaces >= 1);
    let (r, iface_id) = get_string(|s, n| TLGetInterfaceID(tl, 0, s, n));
    assert_eq!(r, GC_ERR_SUCCESS);
    let mut iface: IFHandle = ptr::null_mut();
    let c_iface = std::ffi::CString::new(iface_id).unwrap();
    assert_eq!(TLOpenInterface(tl, c_iface.as_ptr(), &mut iface), GC_ERR_SUCCESS);
    let mut changed = 0u8;
    assert_eq!(IFUpdateDeviceList(iface, &mut changed, 200), GC_ERR_SUCCESS);
    let c_dev = std::ffi::CString::new(device_id).unwrap();
    let mut dev: DevHandle = ptr::null_mut();
    assert_eq!(
        IFOpenDevice(iface, c_dev.as_ptr(), 4, &mut dev),
        GC_ERR_SUCCESS
    );
    (tl, iface, dev)
}

#[test]
fn heartbeat_close_is_immediate_and_control_loss_aborts_all_waiters() {
    let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    const MAC: [u8; 6] = [0x00, 0x11, 0x22, 0x33, 0x44, 0x91];
    const DEV_ID: &str = "00:11:22:33:44:91";
    let (_cam, server) = start_sim(MAC, 64, 64);
    let port = server.local_port().unwrap();
    std::env::set_var("GENTLITE_GVCP_PORT", port.to_string());
    std::env::set_var("GENTLITE_DISCOVERY_TARGETS", format!("127.0.0.1:{port}"));

    // 1. Default 3000 ms heartbeat timeout -> 1000 ms period. DevClose must
    // wake recv_timeout immediately rather than sleeping out the period.
    let (tl, iface, dev) = open_if_and_dev(DEV_ID);
    let close_start = Instant::now();
    assert_eq!(DevClose(dev), GC_ERR_SUCCESS);
    assert!(
        close_start.elapsed() < Duration::from_millis(200),
        "DevClose took {:?} (must not wait for heartbeat period)",
        close_start.elapsed()
    );
    assert_eq!(IFClose(iface), GC_ERR_SUCCESS);
    assert_eq!(TLClose(tl), GC_ERR_SUCCESS);
    assert_eq!(GCCloseLib(), GC_ERR_SUCCESS);

    // 2. Set heartbeat timeout 600 ms -> producer period 200 ms. Then drop
    // CCP privilege bits via the data stream's device port.
    {
        let ext = GvcpClient::connect(Ipv4Addr::LOCALHOST, port).unwrap();
        ext.write_reg(registers::HEARTBEAT_TIMEOUT, 600).unwrap();
    }
    let (tl, iface, dev) = open_if_and_dev(DEV_ID);
    let mut port_h: PortHandle = ptr::null_mut();
    assert_eq!(DevGetPort(dev, &mut port_h), GC_ERR_SUCCESS);
    let mut ds: DSHandle = ptr::null_mut();
    let c_sid = std::ffi::CString::new("Stream0").unwrap();
    assert_eq!(DevOpenDataStream(dev, c_sid.as_ptr(), &mut ds), GC_ERR_SUCCESS);
    let mut ev: EventHandle = ptr::null_mut();
    assert_eq!(GCRegisterEvent(ds, EVENT_NEW_BUFFER, &mut ev), GC_ERR_SUCCESS);

    let (tx, rx) = mpsc::channel();
    let mut threads = Vec::new();
    for _ in 0..4 {
        let tx = tx.clone();
        let ev_addr = ev as usize;
        threads.push(std::thread::spawn(move || {
            let mut buf = [0u8; 16];
            let mut size = buf.len();
            let code = EventGetData(
                ev_addr as EventHandle,
                buf.as_mut_ptr().cast(),
                &mut size,
                GENTL_INFINITE_TIMEOUT,
            );
            tx.send(code).unwrap();
        }));
    }
    drop(tx);
    std::thread::sleep(Duration::from_millis(120));

    let zero = 0u32.to_be_bytes();
    let mut wsize = zero.len();
    assert_eq!(
        GCWritePort(port_h, u64::from(registers::CCP), zero.as_ptr().cast(), &mut wsize),
        GC_ERR_SUCCESS
    );

    let mut codes = Vec::new();
    for _ in 0..4 {
        codes.push(
            rx.recv_timeout(Duration::from_secs(5))
                .expect("blocked EventGetData must wake on control loss"),
        );
    }
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(
        codes,
        vec![GC_ERR_ABORT; 4],
        "all 4 blocked waiters must receive GC_ERR_ABORT, got {codes:?}"
    );

    assert_eq!(
        DSStartAcquisition(ds, 0, u64::MAX),
        GC_ERR_ACCESS_DENIED,
        "DSStartAcquisition denied after control loss"
    );
    let mut last_err: GCError = 0;
    let mut err_buf = [0u8; 128];
    let mut err_size = err_buf.len();
    assert_eq!(
        GCGetLastError(&mut last_err, err_buf.as_mut_ptr() as *mut c_char, &mut err_size),
        GC_ERR_SUCCESS
    );
    assert_eq!(last_err, GC_ERR_ACCESS_DENIED);
    let msg = String::from_utf8_lossy(&err_buf[..err_size.min(err_buf.len()).saturating_sub(1)]).to_lowercase();
    assert!(msg.contains("control"), "last error text explains control loss: {msg}");

    let mut ds2: DSHandle = ptr::null_mut();
    assert_eq!(
        DevOpenDataStream(dev, c_sid.as_ptr(), &mut ds2),
        GC_ERR_ACCESS_DENIED,
        "DevOpenDataStream denied after control loss"
    );

    assert_eq!(GCUnregisterEvent(ds, EVENT_NEW_BUFFER), GC_ERR_SUCCESS);
    assert_eq!(DSClose(ds), GC_ERR_SUCCESS);
    assert_eq!(DevClose(dev), GC_ERR_SUCCESS);
    assert_eq!(IFClose(iface), GC_ERR_SUCCESS);
    assert_eq!(TLClose(tl), GC_ERR_SUCCESS);
    assert_eq!(GCCloseLib(), GC_ERR_SUCCESS);
    server.stop();
}

const GENTL_INFINITE_TIMEOUT: u64 = 0xFFFF_FFFF_FFFF_FFFF;

#[test]
fn too_small_buffer_reports_data_larger_than_buffer_without_stall() {
    let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    const MAC: [u8; 6] = [0x00, 0x11, 0x22, 0x33, 0x44, 0x92];
    const DEV_ID: &str = "00:11:22:33:44:92";
    let (w, h) = (64u32, 64u32);
    let payload_size = (w * h) as usize;
    let (_cam, server) = start_sim(MAC, w, h);
    let port = server.local_port().unwrap();
    std::env::set_var("GENTLITE_GVCP_PORT", port.to_string());
    std::env::set_var("GENTLITE_DISCOVERY_TARGETS", format!("127.0.0.1:{port}"));

    let (tl, iface, dev) = open_if_and_dev(DEV_ID);
    let mut ds: DSHandle = ptr::null_mut();
    let c_sid = std::ffi::CString::new("Stream0").unwrap();
    assert_eq!(DevOpenDataStream(dev, c_sid.as_ptr(), &mut ds), GC_ERR_SUCCESS);
    let mut ev: EventHandle = ptr::null_mut();
    assert_eq!(GCRegisterEvent(ds, EVENT_NEW_BUFFER, &mut ev), GC_ERR_SUCCESS);

    let mut small_mem = vec![0u8; 100];
    let mut big_mem = vec![0u8; payload_size];
    let mut small_h: BufferHandle = ptr::null_mut();
    let mut big_h: BufferHandle = ptr::null_mut();
    assert_eq!(
        DSAnnounceBuffer(ds, small_mem.as_mut_ptr().cast(), small_mem.len(), ptr::null_mut(), &mut small_h),
        GC_ERR_SUCCESS
    );
    assert_eq!(
        DSAnnounceBuffer(ds, big_mem.as_mut_ptr().cast(), big_mem.len(), ptr::null_mut(), &mut big_h),
        GC_ERR_SUCCESS
    );
    assert_eq!(DSQueueBuffer(ds, small_h), GC_ERR_SUCCESS);
    assert_eq!(DSQueueBuffer(ds, big_h), GC_ERR_SUCCESS);
    assert_eq!(DSStartAcquisition(ds, 0, u64::MAX), GC_ERR_SUCCESS);

    let mut saw_small = false;
    let mut saw_big = false;
    for _ in 0..6 {
        let mut raw = [0u8; 16];
        let mut n = raw.len();
        assert_eq!(
            EventGetData(ev, raw.as_mut_ptr().cast(), &mut n, 5_000),
            GC_ERR_SUCCESS
        );
        let nd = unsafe { (raw.as_ptr() as *const EventNewBufferData).read_unaligned() };
        let mut dtype: InfoDataType = 0;
        let mut larger = 0u8;
        let mut size = 1usize;
        assert_eq!(
            DSGetBufferInfo(ds, nd.buffer_handle, 29, &mut dtype, (&mut larger as *mut u8).cast(), &mut size),
            GC_ERR_SUCCESS
        );
        let mut incomplete = 0u8;
        size = 1;
        assert_eq!(
            DSGetBufferInfo(ds, nd.buffer_handle, 7, &mut dtype, (&mut incomplete as *mut u8).cast(), &mut size),
            GC_ERR_SUCCESS
        );
        if nd.buffer_handle == small_h {
            assert_eq!(larger, 1, "BUFFER_INFO_DATA_LARGER_THAN_BUFFER on too-small buffer");
            assert_eq!(incomplete, 1);
            saw_small = true;
        } else if nd.buffer_handle == big_h {
            assert_eq!(larger, 0);
            assert_eq!(incomplete, 0, "too-small buffer at head did not stall normal frame");
            saw_big = true;
            break;
        }
    }
    assert!(saw_small && saw_big);

    assert_eq!(DSStopAcquisition(ds, 0), GC_ERR_SUCCESS);
    assert_eq!(GCUnregisterEvent(ds, EVENT_NEW_BUFFER), GC_ERR_SUCCESS);
    assert_eq!(DSClose(ds), GC_ERR_SUCCESS);
    assert_eq!(DevClose(dev), GC_ERR_SUCCESS);
    assert_eq!(IFClose(iface), GC_ERR_SUCCESS);
    assert_eq!(TLClose(tl), GC_ERR_SUCCESS);
    assert_eq!(GCCloseLib(), GC_ERR_SUCCESS);
    server.stop();
}
