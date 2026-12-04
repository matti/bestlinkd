mod nm;
mod probe;
mod state;

use std::env;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::nm::UplinkSnapshot;
use crate::probe::ProbeConfig;
use crate::state::{Config, Link, LinkAvailability, Mode, ProbePlan, ProbeResult, StateMachine, TickInput, summarize_probe};

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_sig: libc::c_int) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

struct SharedState {
    sm: StateMachine,
    uplinks: UplinkSnapshot,
    applied_wifi_metric: Option<u32>,
    applied_wifi_dns: Option<i32>,
    dry_run: bool,
    started_at: Instant,
    wake_seq: u64,
}

fn socket_path() -> PathBuf {
    if let Ok(dir) = env::var("XDG_RUNTIME_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir).join("bestlinkd.sock");
        }
    }
    let uid = unsafe { libc::geteuid() };
    PathBuf::from(format!("/tmp/bestlinkd-{uid}.sock"))
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("help");

    let res = match cmd {
        "run" => cmd_run(&args[1..]),
        "status" => cmd_status(&args[1..]),
        "mode" => cmd_mode(&args[1..]),
        "probe" => cmd_probe(),
        "help" | "-h" | "--help" => {
            print_usage();
            Ok(())
        }
        other => {
            eprintln!("Unknown command: {other}\n");
            print_usage();
            std::process::exit(2);
        }
    };

    if let Err(err) = res {
        eprintln!("bestlinkd: {err}");
        std::process::exit(1);
    }
}

fn print_usage() {
    println!(
        "\
bestlinkd - Quality-aware Wi-Fi / 5G uplink steering daemon

Usage:
  bestlinkd run [--interval <sec>] [--dry-run]   Run the steering daemon
  bestlinkd status [--json]                      Show live daemon status
  bestlinkd mode <auto|wifi|wwan>                Set steering mode
  bestlinkd probe                                One-shot live probe of Wi-Fi and WWAN
  bestlinkd help                                 Show this help"
    );
}

fn cmd_probe() -> Result<(), String> {
    let uplinks = nm::discover_uplinks().map_err(|e| e.to_string())?;
    let cfg = ProbeConfig::default();

    let (wifi_res, wwan_res) = thread::scope(|s| {
        let w_handle = uplinks.wifi.as_ref().map(|dev| {
            let iface = dev.ip_iface.clone();
            let c = cfg.clone();
            s.spawn(move || probe::probe_interface(&iface, &c, true))
        });
        let c_handle = uplinks.wwan.as_ref().map(|dev| {
            let iface = dev.ip_iface.clone();
            let c = cfg.clone();
            s.spawn(move || probe::probe_interface(&iface, &c, false))
        });

        let w = w_handle.map(|h| h.join().expect("wifi probe thread panicked"));
        let c = c_handle.map(|h| h.join().expect("wwan probe thread panicked"));
        (w, c)
    });

    match (&uplinks.wifi, wifi_res) {
        (Some(dev), Some(Ok(p))) => {
            println!(
                "Wi-Fi  {} ({}) metric={:?} -> {} [score={:.1}]",
                dev.ip_iface,
                dev.connection,
                dev.route_metric,
                summarize_probe(&p),
                p.penalty_score()
            );
        }
        (Some(dev), Some(Err(e))) => {
            println!("Wi-Fi  {} ({}) -> probe error: {e}", dev.ip_iface, dev.connection);
        }
        _ => println!("Wi-Fi  disconnected"),
    }

    match (&uplinks.wwan, wwan_res) {
        (Some(dev), Some(Ok(p))) => {
            let roaming = nm::is_wwan_roaming();
            println!(
                "WWAN   {} ({}) metric={:?} roaming={} -> {} [score={:.1}]",
                dev.ip_iface,
                dev.connection,
                dev.route_metric,
                roaming,
                summarize_probe(&p),
                p.penalty_score()
            );
        }
        (Some(dev), Some(Err(e))) => {
            println!("WWAN   {} ({}) -> probe error: {e}", dev.ip_iface, dev.connection);
        }
        _ => println!("WWAN   disconnected"),
    }

    Ok(())
}

fn send_ipc(cmd: &str) -> Result<String, String> {
    let path = socket_path();
    let mut stream = UnixStream::connect(&path).map_err(|e| {
        format!(
            "cannot connect to daemon socket {}: {e} (is bestlinkd running?)",
            path.display()
        )
    })?;
    stream.set_read_timeout(Some(Duration::from_secs(3))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(3))).ok();
    writeln!(stream, "{cmd}").map_err(|e| e.to_string())?;
    stream.shutdown(std::net::Shutdown::Write).ok();

    let mut out = String::new();
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => out.push_str(&line),
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(out)
}

fn cmd_status(args: &[String]) -> Result<(), String> {
    let json = args.iter().any(|a| a == "--json");
    let resp = send_ipc(if json { "status-json" } else { "status" })?;
    print!("{resp}");
    Ok(())
}

fn cmd_mode(args: &[String]) -> Result<(), String> {
    let Some(val) = args.first() else {
        return Err("missing mode (expected: auto, wifi, or wwan)".to_string());
    };
    let Some(mode) = Mode::parse(val) else {
        return Err(format!("invalid mode '{val}' (expected: auto, wifi, or wwan)"));
    };
    let resp = send_ipc(&format!("mode {}", mode.as_str()))?;
    print!("{resp}");
    Ok(())
}

fn cmd_run(args: &[String]) -> Result<(), String> {
    let mut interval_sec: u64 = 3;
    let mut dry_run = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--interval" => {
                i += 1;
                let v = args.get(i).ok_or("--interval requires a value")?;
                interval_sec = v
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --interval value: {v}"))?
                    .max(2);
            }
            "--dry-run" => dry_run = true,
            other => return Err(format!("unknown run option: {other}")),
        }
        i += 1;
    }

    unsafe {
        libc::signal(libc::SIGINT, handle_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, handle_signal as *const () as libc::sighandler_t);
    }

    let sock_path = socket_path();
    let _ = std::fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path)
        .map_err(|e| format!("failed to bind {}: {e}", sock_path.display()))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking failed: {e}"))?;

    let shared = Arc::new((
        Mutex::new(SharedState {
            sm: StateMachine::new(Config::default()),
            uplinks: UplinkSnapshot::default(),
            applied_wifi_metric: None,
            applied_wifi_dns: None,
            dry_run,
            started_at: Instant::now(),
            wake_seq: 0,
        }),
        Condvar::new(),
    ));

    let ipc_shared = Arc::clone(&shared);
    let ipc_thread = thread::spawn(move || run_ipc_loop(listener, ipc_shared));

    eprintln!(
        "[bestlinkd] started (interval={}s, dry_run={}, socket={})",
        interval_sec,
        dry_run,
        sock_path.display()
    );

    let probe_interval = Duration::from_secs(interval_sec);
    let mut round: u64 = 0;
    let mut last_roaming_check = Instant::now() - Duration::from_secs(120);

    while !SHUTDOWN.load(Ordering::SeqCst) {
        round = round.wrapping_add(1);
        let uplinks = match nm::discover_uplinks() {
            Ok(u) => u,
            Err(e) => {
                eprintln!("[bestlinkd] nmcli discovery error: {e}");
                sleep_or_wake(&shared, probe_interval);
                continue;
            }
        };

        let avail = LinkAvailability {
            wifi_up: uplinks.wifi.as_ref().is_some_and(|w| w.route_metric.is_some()),
            wwan_up: uplinks.wwan.as_ref().is_some_and(|c| c.route_metric.is_some()),
        };

        // Refresh cellular roaming flag periodically when WWAN is up.
        if avail.wwan_up && last_roaming_check.elapsed() >= Duration::from_secs(60) {
            let roaming = nm::is_wwan_roaming();
            last_roaming_check = Instant::now();
            let mut guard = shared.0.lock().unwrap();
            if guard.sm.cfg.wwan_roaming != roaming {
                eprintln!("[bestlinkd] wwan roaming={roaming}");
                guard.sm.cfg.wwan_roaming = roaming;
            }
        }

        let (plan, cfg_snapshot) = {
            let guard = shared.0.lock().unwrap();
            (guard.sm.probe_plan(avail), guard.sm.cfg.clone())
        };

        // Run HTTP 204 every round when probing both or on first round, and every 4th round
        // during healthy Wi-Fi to minimize overhead while still catching captive portals.
        let check_http_wifi = match plan {
            ProbePlan::Both => true,
            ProbePlan::WifiOnly => round % 4 == 1,
            ProbePlan::Idle => false,
        };

        let (wifi_probe, wwan_probe) = match plan {
            ProbePlan::Idle => (None, None),
            ProbePlan::WifiOnly => {
                let wifi_iface = uplinks.wifi.as_ref().map(|d| d.ip_iface.as_str());
                let w_res = wifi_iface.and_then(|iface| {
                    let pcfg = ProbeConfig {
                        check_http: check_http_wifi,
                        ..ProbeConfig::default()
                    };
                    probe::probe_interface(iface, &pcfg, true).ok()
                });

                // Check-before-switch: if Wi-Fi just came back degraded, immediately probe
                // WWAN in the same tick so we know whether WWAN is actually better!
                let c_res = if let Some(ref w) = w_res {
                    if w.is_degraded(&cfg_snapshot) {
                        uplinks.wwan.as_ref().and_then(|dev| {
                            probe::probe_interface(&dev.ip_iface, &ProbeConfig::default(), false).ok()
                        })
                    } else {
                        None
                    }
                } else {
                    None
                };

                (w_res, c_res)
            }
            ProbePlan::Both => {
                let wifi_iface = uplinks.wifi.as_ref().map(|d| d.ip_iface.clone());
                let wwan_iface = uplinks.wwan.as_ref().map(|d| d.ip_iface.clone());
                let (w_res, c_res) = thread::scope(|s| {
                    let wh = wifi_iface.map(|iface| {
                        s.spawn(move || {
                            probe::probe_interface(&iface, &ProbeConfig::default(), true).ok()
                        })
                    });
                    let ch = wwan_iface.map(|iface| {
                        s.spawn(move || {
                            probe::probe_interface(&iface, &ProbeConfig::default(), false).ok()
                        })
                    });
                    (
                        wh.and_then(|h| h.join().ok().flatten()),
                        ch.and_then(|h| h.join().ok().flatten()),
                    )
                });
                (w_res, c_res)
            }
        };

        let (decision, desired_steering) = {
            let mut guard = shared.0.lock().unwrap();
            let now_ms = guard.started_at.elapsed().as_millis() as u64;
            let dec = guard.sm.step(TickInput {
                now_ms,
                avail,
                wifi: wifi_probe,
                wwan: wwan_probe,
            });
            guard.uplinks = uplinks.clone();

            let steering = match (dec.target_link, &uplinks.wifi, &uplinks.wwan) {
                (Some(target), Some(wifi_dev), Some(wwan_dev)) => {
                    let wwan_metric = wwan_dev.route_metric.unwrap_or(700);
                    let (metric, dns_prio) = StateMachine::compute_wifi_steering(target, wwan_metric);
                    let satisfied = StateMachine::steering_already_satisfied(
                        target,
                        wifi_dev.route_metric,
                        wwan_metric,
                    );
                    let needs_apply = dec.switched
                        || !satisfied
                        || guard.applied_wifi_dns != Some(dns_prio);
                    if needs_apply {
                        Some((wifi_dev.nm_device.clone(), metric, dns_prio))
                    } else {
                        None
                    }
                }
                _ => {
                    guard.applied_wifi_metric = None;
                    guard.applied_wifi_dns = None;
                    None
                }
            };
            (dec, steering)
        };

        if decision.switched {
            eprintln!(
                "[bestlinkd] switch -> {} ({})",
                decision.target_link.map(Link::as_str).unwrap_or("none"),
                decision.reason
            );
        }

        if let Some((wifi_nm_dev, metric, dns_prio)) = desired_steering {
            if dry_run {
                eprintln!(
                    "[bestlinkd] [dry-run] would steer {wifi_nm_dev}: metric={metric}, dns-priority={dns_prio}"
                );
                let mut guard = shared.0.lock().unwrap();
                guard.applied_wifi_metric = Some(metric);
                guard.applied_wifi_dns = Some(dns_prio);
            } else {
                match nm::apply_wifi_steering(&wifi_nm_dev, metric, dns_prio) {
                    Ok(()) => {
                        eprintln!(
                            "[bestlinkd] applied {wifi_nm_dev}: metric={metric}, dns-priority={dns_prio}"
                        );
                        let mut guard = shared.0.lock().unwrap();
                        guard.applied_wifi_metric = Some(metric);
                        guard.applied_wifi_dns = Some(dns_prio);
                    }
                    Err(e) => {
                        eprintln!("[bestlinkd] failed to apply steering on {wifi_nm_dev}: {e}");
                    }
                }
            }
        }

        let sleep_dur = {
            let guard = shared.0.lock().unwrap();
            if guard.sm.active == Some(Link::Wifi) && guard.sm.wifi_bad_streak > 0 {
                Duration::from_secs(2).min(probe_interval)
            } else {
                probe_interval
            }
        };

        sleep_or_wake(&shared, sleep_dur);
    }

    eprintln!("[bestlinkd] shutting down");
    let _ = ipc_thread.join();
    let _ = std::fs::remove_file(&sock_path);
    Ok(())
}

fn sleep_or_wake(shared: &Arc<(Mutex<SharedState>, Condvar)>, dur: Duration) {
    let (lock, cvar) = &**shared;
    let guard = lock.lock().unwrap();
    let start_seq = guard.wake_seq;
    let deadline = Instant::now() + dur;
    let mut g = guard;
    while !SHUTDOWN.load(Ordering::SeqCst) && g.wake_seq == start_seq {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let step = (deadline - now).min(Duration::from_millis(250));
        let (ng, _) = cvar.wait_timeout(g, step).unwrap();
        g = ng;
    }
}

fn run_ipc_loop(listener: UnixListener, shared: Arc<(Mutex<SharedState>, Condvar)>) {
    while !SHUTDOWN.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => handle_ipc_client(stream, &shared),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn handle_ipc_client(mut stream: UnixStream, shared: &Arc<(Mutex<SharedState>, Condvar)>) {
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(2))).ok();

    let mut line = String::new();
    {
        let mut reader = BufReader::new(&stream);
        if reader.read_line(&mut line).is_err() {
            return;
        }
    }
    let cmd = line.trim();
    let (lock, cvar) = &**shared;

    let response = if cmd == "status" {
        let g = lock.lock().unwrap();
        format_human_status(&g)
    } else if cmd == "status-json" {
        let g = lock.lock().unwrap();
        format_json_status(&g)
    } else if let Some(rest) = cmd.strip_prefix("mode ") {
        if let Some(m) = Mode::parse(rest) {
            let mut g = lock.lock().unwrap();
            g.sm.set_mode(m);
            g.wake_seq = g.wake_seq.wrapping_add(1);
            cvar.notify_all();
            format!("mode set to {}\n", m.as_str())
        } else {
            format!("error: invalid mode '{rest}'\n")
        }
    } else {
        format!("error: unknown command '{cmd}'\n")
    };

    let _ = stream.write_all(response.as_bytes());
}

fn format_human_status(st: &SharedState) -> String {
    let active = st.sm.active.map(Link::as_str).unwrap_or("none");
    let mut s = String::new();
    s.push_str(&format!(
        "active:   {active} (mode: {}, switches: {}, uptime: {}s{})\n",
        st.sm.mode.as_str(),
        st.sm.switch_count,
        st.started_at.elapsed().as_secs(),
        if st.dry_run { ", dry-run" } else { "" }
    ));
    s.push_str(&format!("reason:   {}\n", st.sm.last_reason));

    match &st.uplinks.wifi {
        Some(dev) => {
            let probe_s = st
                .sm
                .last_wifi
                .as_ref()
                .map(summarize_probe)
                .unwrap_or_else(|| "not probed".to_string());
            s.push_str(&format!(
                "wifi:     {} ({}) metric={:?} | {probe_s}\n",
                dev.ip_iface, dev.connection, dev.route_metric
            ));
        }
        None => s.push_str("wifi:     disconnected\n"),
    }

    match &st.uplinks.wwan {
        Some(dev) => {
            let probe_s = st
                .sm
                .last_wwan
                .as_ref()
                .map(summarize_probe)
                .unwrap_or_else(|| "not probed (idle)".to_string());
            s.push_str(&format!(
                "wwan:     {} ({}) metric={:?} roaming={} | {probe_s}\n",
                dev.ip_iface, dev.connection, dev.route_metric, st.sm.cfg.wwan_roaming
            ));
        }
        None => s.push_str("wwan:     disconnected\n"),
    }

    s
}

fn format_json_status(st: &SharedState) -> String {
    let active = match st.sm.active {
        Some(l) => format!("\"{}\"", l.as_str()),
        None => "null".to_string(),
    };
    let wifi_json = format_probe_json(st.sm.last_wifi.as_ref());
    let wwan_json = format_probe_json(st.sm.last_wwan.as_ref());
    let wifi_conn = st
        .uplinks
        .wifi
        .as_ref()
        .map(|d| format!("\"{}\"", json_escape(&d.connection)))
        .unwrap_or_else(|| "null".to_string());
    let wwan_conn = st
        .uplinks
        .wwan
        .as_ref()
        .map(|d| format!("\"{}\"", json_escape(&d.connection)))
        .unwrap_or_else(|| "null".to_string());
    let wifi_metric = st
        .uplinks
        .wifi
        .as_ref()
        .and_then(|d| d.route_metric)
        .map(|m| m.to_string())
        .unwrap_or_else(|| "null".to_string());
    let wwan_metric = st
        .uplinks
        .wwan
        .as_ref()
        .and_then(|d| d.route_metric)
        .map(|m| m.to_string())
        .unwrap_or_else(|| "null".to_string());

    format!(
        "{{\"active\":{active},\"mode\":\"{}\",\"switches\":{},\"uptime_s\":{},\"dry_run\":{},\"roaming\":{},\"reason\":\"{}\",\"wifi\":{{\"connection\":{wifi_conn},\"metric\":{wifi_metric},\"probe\":{wifi_json}}},\"wwan\":{{\"connection\":{wwan_conn},\"metric\":{wwan_metric},\"probe\":{wwan_json}}}}}\n",
        st.sm.mode.as_str(),
        st.sm.switch_count,
        st.started_at.elapsed().as_secs(),
        st.dry_run,
        st.sm.cfg.wwan_roaming,
        json_escape(&st.sm.last_reason),
    )
}

fn format_probe_json(p: Option<&ProbeResult>) -> String {
    let Some(p) = p else {
        return "null".to_string();
    };
    let rtt = p
        .median_rtt_ms
        .map(|v| format!("{v:.2}"))
        .unwrap_or_else(|| "null".to_string());
    let jitter = p
        .jitter_ms
        .map(|v| format!("{v:.2}"))
        .unwrap_or_else(|| "null".to_string());
    let rssi = p
        .rssi_dbm
        .map(|v| v.to_string())
        .unwrap_or_else(|| "null".to_string());
    format!(
        "{{\"loss_pct\":{:.1},\"median_rtt_ms\":{rtt},\"jitter_ms\":{jitter},\"http\":\"{}\",\"rssi_dbm\":{rssi}}}",
        p.loss_pct,
        p.http.as_str()
    )
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}
