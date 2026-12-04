use std::collections::HashMap;
use std::io;
use std::process::Command;

use crate::state::CellularTier;

/// Discovered NetworkManager uplink device (Wi-Fi or WWAN).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NmDevice {
    /// NetworkManager control device name (e.g. `wlp0s20f3`, `wwan0mbim0`).
    pub nm_device: String,
    /// Linux IP network interface name (e.g. `wlp0s20f3`, `wwan0`).
    pub ip_iface: String,
    /// NetworkManager device type (`wifi` or `gsm`).
    pub dev_type: String,
    /// Active connection name (e.g. `powerfamily_5g`, `Telia 5G`).
    pub connection: String,
    /// Current kernel IPv4 default route metric (if present in `/proc/net/route`).
    pub route_metric: Option<u32>,
}

/// Snapshot of active Wi-Fi and WWAN uplinks on the host.
#[derive(Debug, Clone, Default)]
pub struct UplinkSnapshot {
    pub wifi: Option<NmDevice>,
    pub wwan: Option<NmDevice>,
}

/// ModemManager cellular status summary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModemInfo {
    pub roaming: bool,
    pub access_tech: Option<String>,
}

/// Query NetworkManager for currently connected Wi-Fi and WWAN devices and enrich
/// them with live kernel default-route metrics from `/proc/net/route`.
pub fn discover_uplinks() -> io::Result<UplinkSnapshot> {
    let out = Command::new("nmcli")
        .args([
            "-t",
            "-f",
            "GENERAL.DEVICE,GENERAL.TYPE,GENERAL.STATE,GENERAL.CONNECTION,GENERAL.IP-IFACE",
            "device",
            "show",
        ])
        .output()?;

    if !out.status.success() {
        return Err(io::Error::other(format!(
            "nmcli device show failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }

    let metrics = read_default_route_metrics().unwrap_or_default();
    Ok(parse_nmcli_device_show(
        &String::from_utf8_lossy(&out.stdout),
        &metrics,
    ))
}

/// Apply runtime-only metric and DNS priority to the Wi-Fi device via NetworkManager.
///
/// Important: We ONLY ever call `nmcli device modify` on the Wi-Fi device, never on
/// the WWAN/GSM device (`wwan0mbim0`), because NM's `Reapply` on static MBIM bearers
/// can drop the WWAN IPv4 address.
pub fn apply_wifi_steering(wifi_nm_device: &str, route_metric: u32, dns_priority: i32) -> io::Result<()> {
    let metric_s = route_metric.to_string();
    let dns_s = dns_priority.to_string();
    let out = Command::new("nmcli")
        .args([
            "device",
            "modify",
            wifi_nm_device,
            "ipv4.route-metric",
            &metric_s,
            "ipv6.route-metric",
            &metric_s,
            "ipv4.dns-priority",
            &dns_s,
            "ipv6.dns-priority",
            &dns_s,
        ])
        .output()?;

    if !out.status.success() {
        return Err(io::Error::other(format!(
            "nmcli device modify {wifi_nm_device} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

/// Switch cellular allowed/preferred radio modes via ModemManager (`mmcli`).
pub fn apply_cellular_tier(tier: CellularTier) -> io::Result<()> {
    let (allowed, preferred) = match tier {
        CellularTier::Auto5g => ("3g|4g|5g", "5g"),
        CellularTier::Prefer4g => ("4g|5g", "4g"),
        CellularTier::Only4g => ("4g", "none"),
    };

    let out = Command::new("mmcli")
        .args([
            "-m",
            "any",
            &format!("--set-allowed-modes={allowed}"),
            &format!("--set-preferred-mode={preferred}"),
        ])
        .output()?;

    if !out.status.success() {
        return Err(io::Error::other(format!(
            "mmcli set-allowed-modes ({}) failed: {}",
            tier.as_str(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

/// Bounce the active WWAN NetworkManager connection (`down` + `up`) to clear a wedged bearer/CGNAT.
pub fn reconnect_wwan_connection(connection_name: &str) -> io::Result<()> {
    let _ = Command::new("nmcli")
        .args(["connection", "down", connection_name])
        .output();

    let out = Command::new("nmcli")
        .args(["connection", "up", connection_name])
        .output()?;

    if !out.status.success() {
        return Err(io::Error::other(format!(
            "nmcli connection up '{connection_name}' failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

/// Best-effort query of cellular roaming state and active radio technology via `mmcli`.
pub fn query_modem_info() -> ModemInfo {
    let Ok(out) = Command::new("mmcli").args(["-m", "any", "-K"]).output() else {
        return ModemInfo::default();
    };
    if !out.status.success() {
        return ModemInfo::default();
    }
    parse_mmcli_info(&String::from_utf8_lossy(&out.stdout))
}

/// Read live IPv4 default route metrics per interface from `/proc/net/route`.
pub fn read_default_route_metrics() -> io::Result<HashMap<String, u32>> {
    let content = std::fs::read_to_string("/proc/net/route")?;
    Ok(parse_proc_net_route_metrics(&content))
}

/// Pure parser for `/proc/net/route` default routes (`Destination == 00000000`, `Mask == 00000000`).
pub fn parse_proc_net_route_metrics(content: &str) -> HashMap<String, u32> {
    let mut map = HashMap::new();
    for line in content.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 8 {
            continue;
        }
        let iface = cols[0];
        let dest = cols[1];
        let flags = u32::from_str_radix(cols[3], 16).unwrap_or(0);
        let metric = cols[6].parse::<u32>().ok();
        let mask = cols[7];

        // RTF_UP = 0x1
        if dest == "00000000" && mask == "00000000" && (flags & 0x1) != 0 {
            if let Some(m) = metric {
                map.entry(iface.to_string())
                    .and_modify(|cur: &mut u32| {
                        if m < *cur {
                            *cur = m;
                        }
                    })
                    .or_insert(m);
            }
        }
    }
    map
}

/// Pure parser for `nmcli -t -f ... device show` output.
pub fn parse_nmcli_device_show(
    output: &str,
    default_metrics: &HashMap<String, u32>,
) -> UplinkSnapshot {
    let mut snap = UplinkSnapshot::default();

    for block in output.split("\n\n") {
        let mut nm_device = String::new();
        let mut dev_type = String::new();
        let mut state = String::new();
        let mut connection = String::new();
        let mut ip_iface = String::new();

        for line in block.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Some((key, val)) = line.split_once(':') else {
                continue;
            };
            match key {
                "GENERAL.DEVICE" => nm_device = val.to_string(),
                "GENERAL.TYPE" => dev_type = val.to_string(),
                "GENERAL.STATE" => state = val.to_string(),
                "GENERAL.CONNECTION" => connection = val.to_string(),
                "GENERAL.IP-IFACE" => ip_iface = val.to_string(),
                _ => {}
            }
        }

        if !state.starts_with("100") || nm_device.is_empty() || ip_iface.is_empty() {
            continue;
        }

        let metric = default_metrics.get(&ip_iface).copied();
        let dev = NmDevice {
            nm_device,
            ip_iface,
            dev_type: dev_type.clone(),
            connection,
            route_metric: metric,
        };

        if dev_type == "wifi" && snap.wifi.is_none() {
            snap.wifi = Some(dev);
        } else if (dev_type == "gsm" || dev_type == "cdma") && snap.wwan.is_none() {
            snap.wwan = Some(dev);
        }
    }

    snap
}

/// Pure parser for `mmcli -m any -K` roaming and access technology fields.
pub fn parse_mmcli_info(output: &str) -> ModemInfo {
    let mut info = ModemInfo::default();
    let mut techs: Vec<String> = Vec::new();

    for line in output.lines() {
        let line = line.trim();
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        if key == "modem.3gpp.registration-state" || key == "modem.3gpp.registration" {
            info.roaming = val.eq_ignore_ascii_case("roaming");
        } else if key.starts_with("modem.generic.access-technologies.value[") && !val.is_empty() && val != "--" {
            techs.push(val.to_string());
        }
    }

    if !techs.is_empty() {
        info.access_tech = Some(techs.join("+"));
    }
    info
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_net_route_default_metrics() {
        let sample = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
wlp0s20f3\t00000000\t0109A8C0\t0003\t0\t0\t500\t00000000\t0\t0\t0
wwan0\t00000000\t325D460A\t0003\t0\t0\t700\t00000000\t0\t0\t0
wwan0\t305D460A\t00000000\t0001\t0\t0\t700\tFCFFFFFF\t0\t0\t0
wlp0s20f3\t0009A8C0\t00000000\t0001\t0\t0\t500\t00FFFFFF\t0\t0\t0
";
        let m = parse_proc_net_route_metrics(sample);
        assert_eq!(m.get("wlp0s20f3"), Some(&500));
        assert_eq!(m.get("wwan0"), Some(&700));
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn parses_nmcli_device_show_wifi_and_wwan() {
        let sample = "\
GENERAL.DEVICE:wwan0mbim0
GENERAL.TYPE:gsm
GENERAL.STATE:100 (connected)
GENERAL.CONNECTION:Telia 5G
GENERAL.IP-IFACE:wwan0

GENERAL.DEVICE:lo
GENERAL.TYPE:loopback
GENERAL.STATE:100 (connected (externally))
GENERAL.CONNECTION:lo
GENERAL.IP-IFACE:lo

GENERAL.DEVICE:wlp0s20f3
GENERAL.TYPE:wifi
GENERAL.STATE:100 (connected)
GENERAL.CONNECTION:powerfamily_5g
GENERAL.IP-IFACE:wlp0s20f3
";
        let mut metrics = HashMap::new();
        metrics.insert("wwan0".to_string(), 700);
        metrics.insert("wlp0s20f3".to_string(), 500);

        let snap = parse_nmcli_device_show(sample, &metrics);
        let wifi = snap.wifi.unwrap();
        assert_eq!(wifi.nm_device, "wlp0s20f3");
        assert_eq!(wifi.ip_iface, "wlp0s20f3");
        assert_eq!(wifi.connection, "powerfamily_5g");
        assert_eq!(wifi.route_metric, Some(500));

        let wwan = snap.wwan.unwrap();
        assert_eq!(wwan.nm_device, "wwan0mbim0");
        assert_eq!(wwan.ip_iface, "wwan0");
        assert_eq!(wwan.connection, "Telia 5G");
        assert_eq!(wwan.route_metric, Some(700));
    }

    #[test]
    fn parses_mmcli_roaming_and_access_tech() {
        let home_5g = "\
modem.generic.access-technologies.length : 1
modem.generic.access-technologies.value[1] : 5gnr
modem.3gpp.registration-state : home
";
        assert_eq!(
            parse_mmcli_info(home_5g),
            ModemInfo {
                roaming: false,
                access_tech: Some("5gnr".to_string()),
            }
        );

        let roam_nsa = "\
modem.generic.access-technologies.length : 2
modem.generic.access-technologies.value[1] : lte
modem.generic.access-technologies.value[2] : 5gnr
modem.3gpp.registration-state : roaming
";
        assert_eq!(
            parse_mmcli_info(roam_nsa),
            ModemInfo {
                roaming: true,
                access_tech: Some("lte+5gnr".to_string()),
            }
        );
    }
}
