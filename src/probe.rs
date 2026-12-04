use std::ffi::CString;
use std::io::{self, Read, Write};
use std::mem;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

use crate::state::{HttpStatus, ProbeResult};

const ICMP_ECHO_REQUEST: u8 = 8;
const ICMP_ECHO_REPLY: u8 = 0;

/// Targets alternated across a probe burst (anycast, no DNS required).
const ICMP_TARGETS: [Ipv4Addr; 2] = [
    Ipv4Addr::new(1, 1, 1, 1),
    Ipv4Addr::new(9, 9, 9, 9),
];

/// Permanent anycast IP for Cloudflare's HTTP 204 endpoint (`cp.cloudflare.com`).
const HTTP_204_IP: Ipv4Addr = Ipv4Addr::new(1, 1, 1, 1);
const HTTP_204_PORT: u16 = 80;
const HTTP_204_REQUEST: &[u8] =
    b"GET /generate_204 HTTP/1.1\r\nHost: cp.cloudflare.com\r\nUser-Agent: bestlinkd/0.1\r\nConnection: close\r\n\r\n";

/// Parameters for probing one interface.
#[derive(Debug, Clone)]
pub struct ProbeConfig {
    /// Number of ICMP packets per burst (4 handles 5G RRC_IDLE wakeup cleanly via median).
    pub icmp_count: usize,
    /// Timeout waiting for each individual ICMP echo reply.
    pub icmp_timeout: Duration,
    /// Spacing between ICMP packets in a burst.
    pub icmp_spacing: Duration,
    /// Timeout for HTTP 204 captive-portal check.
    pub http_timeout: Duration,
    /// Whether to perform the HTTP 204 check in this probe call.
    pub check_http: bool,
}

impl Default for ProbeConfig {
    fn default() -> Self {
        Self {
            icmp_count: 4,
            icmp_timeout: Duration::from_millis(1000),
            icmp_spacing: Duration::from_millis(120),
            http_timeout: Duration::from_millis(1800),
            check_http: true,
        }
    }
}

/// Probe a specific Linux network interface (e.g. "wlp0s20f3" or "wwan0") using
/// unprivileged ICMP echo sockets (`SOCK_DGRAM`, `IPPROTO_ICMP`) and a raw TCP
/// HTTP 204 check, both bound directly via `SO_BINDTODEVICE`.
pub fn probe_interface(ifname: &str, cfg: &ProbeConfig, read_rssi: bool) -> io::Result<ProbeResult> {
    let (loss_pct, rtts) = run_icmp_burst(ifname, cfg)?;
    let (median_rtt_ms, jitter_ms) = compute_rtt_stats(&rtts);

    let http = if !cfg.check_http {
        HttpStatus::Skipped
    } else if rtts.is_empty() {
        // Still attempt HTTP 204 in case ICMP is blocked by a firewall on a working Wi-Fi.
        check_http_204(ifname, cfg.http_timeout)
    } else {
        check_http_204(ifname, cfg.http_timeout)
    };

    let rssi_dbm = if read_rssi {
        read_wifi_rssi_dbm(ifname)
    } else {
        None
    };

    Ok(ProbeResult {
        loss_pct,
        median_rtt_ms,
        jitter_ms,
        http,
        rssi_dbm,
    })
}

/// Pure statistical summary over received RTT samples (in ms).
///
/// Uses median for RTT (immune to a single 5G RRC_IDLE radio-wakeup spike on packet #1)
/// and median absolute deviation (MAD * 1.4826) over the post-warmup replies for jitter.
pub fn compute_rtt_stats(rtts: &[f64]) -> (Option<f64>, Option<f64>) {
    if rtts.is_empty() {
        return (None, None);
    }

    let mut sorted: Vec<f64> = rtts.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));

    let median = if sorted.len() % 2 == 1 {
        sorted[sorted.len() / 2]
    } else {
        let hi = sorted.len() / 2;
        (sorted[hi - 1] + sorted[hi]) / 2.0
    };

    if sorted.len() < 2 {
        return (Some(median), Some(0.0));
    }

    // Drop the single highest outlier when computing jitter if we have >= 3 samples,
    // so a 5G RRC_IDLE first-packet wakeup (~310ms vs 14ms) does not look like jitter.
    let jitter_slice = if sorted.len() >= 3 {
        &sorted[..sorted.len() - 1]
    } else {
        &sorted[..]
    };

    let mut devs: Vec<f64> = jitter_slice.iter().map(|v| (v - median).abs()).collect();
    devs.sort_by(|a, b| a.total_cmp(b));
    let mad = if devs.len() % 2 == 1 {
        devs[devs.len() / 2]
    } else {
        let hi = devs.len() / 2;
        (devs[hi - 1] + devs[hi]) / 2.0
    };

    (Some(median), Some(mad * 1.4826))
}

fn bind_socket_to_device(fd: i32, ifname: &str) -> io::Result<()> {
    let c_ifname = CString::new(ifname)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid interface name"))?;
    let ret = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_BINDTODEVICE,
            c_ifname.as_ptr() as *const libc::c_void,
            (ifname.len() + 1) as libc::socklen_t,
        )
    };
    if ret != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn run_icmp_burst(ifname: &str, cfg: &ProbeConfig) -> io::Result<(f64, Vec<f64>)> {
    let raw_fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_NONBLOCK, libc::IPPROTO_ICMP) };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    bind_socket_to_device(fd.as_raw_fd(), ifname)?;

    let count = cfg.icmp_count.max(1);
    let mut rtts = Vec::with_capacity(count);
    let mut rx_buf = [0u8; 256];

    for i in 0..count {
        // Drain any stale late replies before sending the next sequence number.
        loop {
            let n = unsafe {
                libc::recv(
                    fd.as_raw_fd(),
                    rx_buf.as_mut_ptr() as *mut libc::c_void,
                    rx_buf.len(),
                    0,
                )
            };
            if n <= 0 {
                break;
            }
        }

        let seq = (i as u16).wrapping_add(1);
        let target = ICMP_TARGETS[i % ICMP_TARGETS.len()];
        let mut pkt = [0u8; 16];
        pkt[0] = ICMP_ECHO_REQUEST;
        pkt[1] = 0; // code
        // bytes 2..4 checksum (computed by kernel for SOCK_DGRAM ICMP)
        // bytes 4..6 id (filled by kernel for SOCK_DGRAM ICMP)
        pkt[6..8].copy_from_slice(&seq.to_be_bytes());
        pkt[8..16].copy_from_slice(b"bestlink");

        let dest = libc::sockaddr_in {
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: 0,
            sin_addr: libc::in_addr {
                s_addr: u32::from_ne_bytes(target.octets()),
            },
            sin_zero: [0; 8],
        };

        let start = Instant::now();
        let sent = unsafe {
            libc::sendto(
                fd.as_raw_fd(),
                pkt.as_ptr() as *const libc::c_void,
                pkt.len(),
                0,
                &dest as *const libc::sockaddr_in as *const libc::sockaddr,
                mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        };
        if sent < 0 {
            // EHOSTUNREACH / ENETUNREACH / etc. counts as packet loss for this probe.
            continue;
        }

        let deadline = start + cfg.icmp_timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining_ms = (deadline - now).as_millis().min(i32::MAX as u128) as i32;
            let mut pfd = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let pr = unsafe { libc::poll(&mut pfd, 1, remaining_ms) };
            if pr <= 0 {
                if pr < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            let n = unsafe {
                libc::recv(
                    fd.as_raw_fd(),
                    rx_buf.as_mut_ptr() as *mut libc::c_void,
                    rx_buf.len(),
                    0,
                )
            };
            if n < 8 {
                continue;
            }
            let rtt_ms = start.elapsed().as_secs_f64() * 1000.0;
            if rx_buf[0] == ICMP_ECHO_REPLY && u16::from_be_bytes([rx_buf[6], rx_buf[7]]) == seq {
                rtts.push(rtt_ms);
                break;
            }
        }

        if i + 1 < count && !cfg.icmp_spacing.is_zero() {
            std::thread::sleep(cfg.icmp_spacing);
        }
    }

    let lost = count.saturating_sub(rtts.len());
    let loss_pct = (lost as f64 / count as f64) * 100.0;
    Ok((loss_pct, rtts))
}

/// Raw TCP HTTP 204 check bound directly to `ifname` via `SO_BINDTODEVICE`.
/// Uses anycast IP 1.1.1.1:80 (`Host: cp.cloudflare.com`), so DNS issues cannot hang it.
pub fn check_http_204(ifname: &str, timeout: Duration) -> HttpStatus {
    match check_http_204_inner(ifname, timeout) {
        Ok(status) => status,
        Err(_) => HttpStatus::Failed,
    }
}

fn check_http_204_inner(ifname: &str, timeout: Duration) -> io::Result<HttpStatus> {
    let raw_fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_NONBLOCK, 0) };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    bind_socket_to_device(fd.as_raw_fd(), ifname)?;

    let addr = SocketAddrV4::new(HTTP_204_IP, HTTP_204_PORT);
    let sa = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: addr.port().to_be(),
        sin_addr: libc::in_addr {
            s_addr: u32::from_ne_bytes(addr.ip().octets()),
        },
        sin_zero: [0; 8],
    };

    let deadline = Instant::now() + timeout;
    let rc = unsafe {
        libc::connect(
            fd.as_raw_fd(),
            &sa as *const libc::sockaddr_in as *const libc::sockaddr,
            mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(err);
        }
        // Wait for connect completion.
        let rem = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        let pr = unsafe { libc::poll(&mut pfd, 1, rem) };
        if pr <= 0 {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "http connect timeout"));
        }
        let mut so_err: libc::c_int = 0;
        let mut len = mem::size_of::<libc::c_int>() as libc::socklen_t;
        let gr = unsafe {
            libc::getsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                &mut so_err as *mut _ as *mut libc::c_void,
                &mut len,
            )
        };
        if gr != 0 || so_err != 0 {
            return Err(io::Error::from_raw_os_error(so_err));
        }
    }

    // Switch to blocking mode with read/write timeouts for simplicity.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if flags >= 0 {
        unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) };
    }

    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "http timeout"));
    }

    let mut stream = std::net::TcpStream::from(fd);
    stream.set_write_timeout(Some(rem))?;
    stream.set_read_timeout(Some(rem))?;
    stream.write_all(HTTP_204_REQUEST)?;

    let mut buf = [0u8; 256];
    let n = stream.read(&mut buf)?;
    let resp = String::from_utf8_lossy(&buf[..n]);
    Ok(parse_http_204_response(&resp))
}

/// Pure parser for the HTTP status line returned by the 204 endpoint.
pub fn parse_http_204_response(response: &str) -> HttpStatus {
    let Some(first_line) = response.lines().next() else {
        return HttpStatus::Failed;
    };
    let mut parts = first_line.split_whitespace();
    let Some(proto) = parts.next() else {
        return HttpStatus::Failed;
    };
    if !proto.starts_with("HTTP/") {
        return HttpStatus::Failed;
    }
    let Some(code_str) = parts.next() else {
        return HttpStatus::Failed;
    };
    match code_str.parse::<u16>() {
        Ok(204) => HttpStatus::Ok,
        Ok(200..=399) => HttpStatus::CaptivePortal,
        _ => HttpStatus::Failed,
    }
}

/// Best-effort Wi-Fi RSSI in dBm. Tries `/proc/net/wireless` first, then `iw dev <if> link`.
pub fn read_wifi_rssi_dbm(ifname: &str) -> Option<i32> {
    if let Ok(content) = std::fs::read_to_string("/proc/net/wireless") {
        if let Some(rssi) = parse_proc_net_wireless(&content, ifname) {
            return Some(rssi);
        }
    }
    let out = std::process::Command::new("iw")
        .args(["dev", ifname, "link"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_iw_link_signal(&String::from_utf8_lossy(&out.stdout))
}

/// Pure parser for `/proc/net/wireless`.
pub fn parse_proc_net_wireless(content: &str, ifname: &str) -> Option<i32> {
    for line in content.lines().skip(2) {
        let trimmed = line.trim();
        let Some((dev, rest)) = trimmed.split_once(':') else {
            continue;
        };
        if dev.trim() != ifname {
            continue;
        }
        // Columns after ':': status, link_quality, signal_level, noise_level
        let cols: Vec<&str> = rest.split_whitespace().collect();
        if cols.len() >= 3 {
            let level = cols[2].trim_end_matches('.');
            if let Ok(val) = level.parse::<i32>() {
                // Linux wireless reports either negative dBm (e.g. -58) or 256-wrapped value.
                let dbm = if val > 0 && val <= 255 { val - 256 } else { val };
                return Some(dbm);
            }
        }
    }
    None
}

/// Pure parser for `iw dev <iface> link` output (`signal: -58 dBm`).
pub fn parse_iw_link_signal(output: &str) -> Option<i32> {
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("signal:") {
            let token = rest.split_whitespace().next()?;
            if let Ok(dbm) = token.parse::<i32>() {
                return Some(dbm);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn median_and_jitter_ignore_5g_rrc_idle_wakeup_spike() {
        // Real measurement observed on Telia 5G SA: seq=1 wakes RRC_IDLE (313ms), rest are 13-16ms.
        let rtts = [313.0, 16.1, 12.6, 14.5];
        let (median, jitter) = compute_rtt_stats(&rtts);
        let median = median.unwrap();
        let jitter = jitter.unwrap();
        assert!((median - 15.3).abs() < 0.1, "median={median}");
        assert!(jitter < 5.0, "jitter={jitter} should ignore 313ms wakeup spike");
    }

    #[test]
    fn empty_rtts_returns_none() {
        assert_eq!(compute_rtt_stats(&[]), (None, None));
    }

    #[test]
    fn parses_http_204_and_captive_portal_responses() {
        assert_eq!(
            parse_http_204_response("HTTP/1.1 204 No Content\r\nDate: Fri\r\n"),
            HttpStatus::Ok
        );
        assert_eq!(
            parse_http_204_response("HTTP/1.1 302 Found\r\nLocation: http://hotel.login/\r\n"),
            HttpStatus::CaptivePortal
        );
        assert_eq!(
            parse_http_204_response("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n"),
            HttpStatus::CaptivePortal
        );
        assert_eq!(parse_http_204_response(""), HttpStatus::Failed);
    }

    #[test]
    fn parses_iw_link_signal() {
        let sample = "Connected to aa:bb:cc:dd:ee:ff (on wlp0s20f3)\n\tSSID: powerfamily_5g\n\tsignal: -54 dBm\n\ttx bitrate: 864.7 MBit/s\n";
        assert_eq!(parse_iw_link_signal(sample), Some(-54));
    }

    #[test]
    fn parses_proc_net_wireless() {
        let sample = "Inter-| sta-|   Quality        |   Discarded packets\n face | tus | link level noise |  nwid  crypt\nwlp0s20f3: 0000   58.  -52.  -256        0      0\n";
        assert_eq!(parse_proc_net_wireless(sample, "wlp0s20f3"), Some(-52));
        assert_eq!(parse_proc_net_wireless(sample, "wlan0"), None);
    }
}
