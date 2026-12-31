//! Local adapter enumeration (GenTL Interfaces) and GVCP device discovery.
//!
//! Adapter enumeration lives in [`crate::sys`] (GetAdaptersAddresses on
//! Windows, getifaddrs on Unix). Discovery
//! sends DISCOVERY_CMD to each interface's directed broadcast address
//! (`ip | !subnet_mask`) plus the limited broadcast `255.255.255.255:3956`
//! (docs/10-protocol/gvcp-wirefacts.md §16.1). Test hook: `GENTLITE_DISCOVERY_TARGETS`
//! (comma-separated `ip:port`) adds unicast targets whose replies are
//! attached without subnet filtering (loopback devices are not reachable
//! via broadcast and 127.0.0.0/8 has no GenTL interface). Stream hook:
//! `GENTLITE_GEV_STREAM_CHANNELS` (see [`desired_stream_channels`]) caps
//! how many GVSP stream channels one DataStream fans out to.

use std::net::Ipv4Addr;
use std::time::Duration;

use gentl_core::GentlResult;
use gentl_gvcp::wire::DiscoveryInfo;

/// GenTL GVCP port (spec §16.1); the device-side port for every target.
pub const GVCP_PORT: u16 = 3956;

/// Limited broadcast, the spec-defined discovery address (§5.1.1:
/// "a UDP broadcast message with a destination IP address of
/// 255.255.255.255"; Table 16-1). Multihomed delivery is left
/// unspecified by the spec — sending it via every NIC's route is the
/// common resolution.
const GLOBAL_DISCOVERY_IP: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 255);

/// A local network adapter (internal only — MVS-style aggregate interface
/// means NICs are discovery inputs, not GenTL interfaces).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NicInfo {
    pub ipv4: Ipv4Addr,
    pub subnet_mask: Ipv4Addr,
}

/// Aggregate interface identity, Basler-style (observed on
/// `ProducerGEV.cti`, 2026-10-12): ID = vendor-scoped module name,
/// DISPLAYNAME = clean user-facing "GigE Vision". MVS uses "GigE Vision"
/// for both. Both are single aggregate interfaces spanning all NICs
/// (docs/00-governance/OPEN-QUESTIONS.md Q3).
pub const AGGREGATE_IFACE_ID: &str = "GenTLite GEV GenTL Interface Module";
pub const AGGREGATE_IFACE_DISPLAY_NAME: &str = "GigE Vision";

/// `00:11:22:33:44:55` style device ID (Q4).
pub fn device_id(mac: &[u8; 6]) -> String {
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

/// Enumerate this host's IPv4-capable network adapters (the discovery
/// inputs for the aggregate interface). Failures of the OS call surface as
/// an empty list: a producer without interfaces is useless but must not
/// crash the consumer.
pub fn list_nics() -> Vec<NicInfo> {
    crate::sys::nic_enums()
        .into_iter()
        .map(|(_name, ipv4, subnet_mask)| NicInfo {
            ipv4,
            subnet_mask,
        })
        .collect()
}

/// Broadcast targets for one interface: directed broadcast plus the global
/// discovery address (wirefacts §16.1).
pub fn broadcast_targets(info: &NicInfo) -> Vec<(Ipv4Addr, u16)> {
    let ip = u32::from(info.ipv4);
    let mask = u32::from(info.subnet_mask);
    vec![
        (Ipv4Addr::from(ip | !mask), GVCP_PORT),
        (GLOBAL_DISCOVERY_IP, GVCP_PORT),
    ]
}

/// Extra unicast discovery targets from `GENTLITE_DISCOVERY_TARGETS`
/// ("ip:port,ip:port"); used for loopback test devices and WAN cameras.
fn extra_targets() -> Vec<(Ipv4Addr, u16)> {
    let Ok(spec) = std::env::var("GENTLITE_DISCOVERY_TARGETS") else {
        return Vec::new();
    };
    spec.split(',')
        .filter_map(|t| {
            let (ip, port) = t.trim().rsplit_once(':')?;
            Some((ip.parse().ok()?, port.parse().ok()?))
        })
        .collect()
}

/// Desired GVSP stream channel count from `GENTLITE_GEV_STREAM_CHANNELS`.
/// Unset or unparseable: `default` (the device's `NUM_STREAM_CHANNELS`,
/// or 1 when that bootstrap read fails). `0`: open every channel the
/// device could implement (probe all 512 slots — channels 1..511 are
/// optional, spec §36.57). Anything else is clamped to 1..=512. The
/// opened count is always min(desired, device channels); channel open
/// failures degrade to the channels already opened (see
/// `GevDataStream::start`).
pub(crate) fn desired_stream_channels(default: u32) -> u32 {
    let default = default.clamp(1, 512);
    match std::env::var("GENTLITE_GEV_STREAM_CHANNELS") {
        Ok(v) => match v.trim().parse::<u32>() {
            Ok(0) => 512,
            Ok(n) => n.clamp(1, 512),
            Err(_) => default,
        },
        Err(_) => default,
    }
}

/// Run GVCP discovery across ALL NICs for the MVS-style aggregate
/// interface: every NIC's directed broadcast plus the global discovery
/// address, plus explicit extra targets. Replies are de-duplicated by
/// device MAC (no subnet filter: the aggregate interface spans subnets).
pub fn discover_all(nics: &[NicInfo], timeout: Duration) -> GentlResult<Vec<DiscoveryInfo>> {
    let extra = extra_targets();
    // One scoped thread per NIC (bound to that NIC's IPv4) plus one thread
    // for explicit unicast extra targets: total wall time stays ~timeout
    // instead of N * timeout. Broadcasts go out on each NIC's own route.
    let batches: Vec<Vec<DiscoveryInfo>> = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for nic in nics {
            let local_ip = nic.ipv4;
            let targets = broadcast_targets(nic);
            handles.push(scope.spawn(move || {
                gentl_gvcp::client::discover_from(local_ip, &targets, timeout).unwrap_or_default()
            }));
        }
        if !extra.is_empty() {
            handles.push(scope.spawn(move || {
                gentl_gvcp::client::discover_from(Ipv4Addr::UNSPECIFIED, &extra, timeout)
                    .unwrap_or_default()
            }));
        }
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_default())
            .collect()
    });
    Ok(merge_discoveries(batches, nics))
}

fn on_local_subnet(d: &DiscoveryInfo, nics: &[NicInfo]) -> bool {
    nics.iter().any(|nic| {
        let mask = u32::from(nic.subnet_mask);
        (d.current_ip & mask) == (u32::from(nic.ipv4) & mask)
    })
}

/// De-duplicate by device MAC: when a device answers on several interfaces
/// (or via both directed broadcast and a unicast extra target), prefer the
/// entry whose `current_ip` shares a subnet with a local NIC; otherwise keep
/// the first reply.
fn merge_discoveries(
    batches: impl IntoIterator<Item = Vec<DiscoveryInfo>>,
    nics: &[NicInfo],
) -> Vec<DiscoveryInfo> {
    let mut found: Vec<DiscoveryInfo> = Vec::new();
    for list in batches {
        for d in list {
            if let Some(pos) = found.iter().position(|f| f.mac == d.mac) {
                if !on_local_subnet(&found[pos], nics) && on_local_subnet(&d, nics) {
                    found[pos] = d;
                }
            } else {
                found.push(d);
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_mac_prefers_nic_local_subnet() {
        let nic = NicInfo {
            ipv4: Ipv4Addr::new(192, 168, 1, 10),
            subnet_mask: Ipv4Addr::new(255, 255, 255, 0),
        };
        let base = DiscoveryInfo {
            spec_version_major: 2,
            spec_version_minor: 0,
            device_mode: 0,
            mac: [1, 2, 3, 4, 5, 6],
            ip_config_options: 0,
            ip_config_current: 0,
            current_ip: u32::from(Ipv4Addr::new(10, 0, 0, 5)),
            current_subnet_mask: 0,
            default_gateway: 0,
            manufacturer_name: String::new(),
            model_name: String::new(),
            device_version: String::new(),
            manufacturer_info: String::new(),
            serial_number: String::new(),
            user_defined_name: String::new(),
        };
        let mut local = base.clone();
        local.current_ip = u32::from(Ipv4Addr::new(192, 168, 1, 99));
        let merged = merge_discoveries(
            vec![vec![base.clone()], vec![local.clone()], vec![base]],
            &[nic],
        );
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].current_ip, local.current_ip);
    }

    #[test]
    fn device_id_format() {
        let mac = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55];
        assert_eq!(device_id(&mac), "00:11:22:33:44:55");
        let mac = [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff];
        assert_eq!(device_id(&mac), "aa:bb:cc:dd:ee:ff");
    }

    #[test]
    fn aggregate_identity_is_basler_style() {
        assert_eq!(AGGREGATE_IFACE_ID, "GenTLite GEV GenTL Interface Module");
        assert_eq!(AGGREGATE_IFACE_DISPLAY_NAME, "GigE Vision");
    }

    #[test]
    fn directed_broadcast_uses_inverted_mask() {
        let info = NicInfo {
            ipv4: Ipv4Addr::new(192, 168, 1, 10),
            subnet_mask: Ipv4Addr::new(255, 255, 255, 0),
        };
        let t = broadcast_targets(&info);
        assert_eq!(t[0], (Ipv4Addr::new(192, 168, 1, 255), GVCP_PORT));
        assert_eq!(t[1], (GLOBAL_DISCOVERY_IP, GVCP_PORT));
    }

    /// The only reader of `GENTLITE_GEV_STREAM_CHANNELS` in this test
    /// binary; safe to set the variable despite test-thread parallelism.
    #[test]
    fn stream_channels_env_parsing() {
        use std::sync::{Mutex, OnceLock};
        // Serialize against ourselves (env is process-global).
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        let _g = LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();
        let var = "GENTLITE_GEV_STREAM_CHANNELS";
        let old = std::env::var(var).ok();

        std::env::remove_var(var);
        assert_eq!(desired_stream_channels(8), 8, "unset uses device count");
        assert_eq!(desired_stream_channels(1), 1);
        std::env::set_var(var, "0");
        assert_eq!(desired_stream_channels(1), 512, "0 = probe all channels");
        std::env::set_var(var, "3");
        assert_eq!(desired_stream_channels(1), 3);
        std::env::set_var(var, "99999");
        assert_eq!(desired_stream_channels(1), 512, "clamped to the 512-slot map");
        std::env::set_var(var, "garbage");
        assert_eq!(desired_stream_channels(1), 1, "unparseable uses device count");

        match old {
            Some(v) => std::env::set_var(var, v),
            None => std::env::remove_var(var),
        }
    }
}
