# bestlinkd

Quality-aware Wi-Fi / 5G (WWAN) uplink steering daemon and GNOME Shell top bar indicator for Linux laptops using NetworkManager.

## Why

When both Wi-Fi and 5G/LTE WWAN are connected at the same time on a Linux laptop, NetworkManager keeps routing traffic over Wi-Fi as long as the Wi-Fi link returns HTTP 200 every few minutes. High latency (e.g. a 7000 ms hotspot or congested hotel Wi-Fi), heavy packet loss, jitter, or broken Wi-Fi DNS will leave you stuck on bad Wi-Fi even when a 14 ms 5G SA link is sitting right beside it.

`bestlinkd` measures uplink quality directly per interface using unprivileged ICMP echo bursts (`SOCK_DGRAM` + `IPPROTO_ICMP` + `SO_BINDTODEVICE`) and Layer-7 HTTP 204 checks (`1.1.1.1:80` / `cp.cloudflare.com`, zero DNS dependency), then steers IPv4, IPv6, and `systemd-resolved` DNS atomically in memory via NetworkManager.

## Features

- **Check before jumping:** When Wi-Fi is healthy, the 5G modem is left completely idle (no unnecessary radio wakeups). The moment Wi-Fi degrades, `bestlinkd` immediately probes WWAN head-to-head and only switches if WWAN is actually better.
- **5G RRC_IDLE aware:** Sends a 4-packet ICMP burst across `1.1.1.1` and `9.9.9.9` and uses median RTT + outlier-resistant MAD jitter so the ~300 ms cellular radio wakeup on packet #1 does not distort 5G latency.
- **Hysteresis and dampening:** Fast failover on Wi-Fi degradation (or immediate failover on 100% loss / captive portal), conservative recovery back to Wi-Fi (4 consecutive clean rounds, minimum 30 s WWAN hold timer, and head-to-head check so you do not drop from 14 ms 5G SA back onto a sluggish 150 ms hotel Wi-Fi). Emergency failback ignores the hold timer if WWAN itself degrades.
- **Zero disconnects, zero disk writes:** Updates only the Wi-Fi device's runtime metrics (`nmcli device modify <wifi> ipv4.route-metric ... ipv6.route-metric ... ipv4.dns-priority ... ipv6.dns-priority ...`) relative to WWAN's live metric from `/proc/net/route`. Wi-Fi association, DHCP lease, and LAN access stay intact, and the WWAN static MBIM bearer is never disturbed.
- **Tireless cellular self-healing ladder:** If Wi-Fi is absent or also degraded and 5G SA suffers persistent packet loss (`>= 15%`), high latency (`>= 300 ms`), or stalls, `bestlinkd` automatically escalates through `5g-auto` (`3g|4g|5g` pref `5g`) -> `4g-pref` (`4g|5g` pref `4g` for LTE anchor / NSA) -> `4g-only` (`4g` LTE) -> bearer reconnect (`nmcli connection down/up`), cycling back with backoff if needed. When back on healthy Wi-Fi, it silently restores the modem to `5g-auto` in the background with zero interruption (or retries 5G after 15 minutes of stable 4G when cellular-only).
- **Zero idle overhead on Wi-Fi-only:** Sends zero probes when only Wi-Fi is connected; gently monitors WWAN every 8 s when cellular-only so it still self-heals on the road.
- **Roaming aware:** Checks `mmcli` registration status (`home` vs. `roaming`) and prefers Wi-Fi more strongly when roaming.
- **Unprivileged:** Runs as a `systemd --user` service using only Rust `std` + `libc = "0.2"`.
- **GNOME Shell top bar extension:** Optional `bestlinkd@matti.github.io` extension (GNOME Shell 46-51) communicating asynchronously over the Unix control socket with live latency display and `Auto / Prefer Wi-Fi / Prefer 5G` menu.

## Requirements

- Linux with NetworkManager (`nmcli`)
- Unprivileged ICMP enabled (`net.ipv4.ping_group_range`, default on Fedora Workstation)
- Loose reverse-path filtering (`rp_filter = 2`, default on Fedora Workstation) so the non-default interface can receive probe replies
- Optional: `mmcli` (ModemManager) for roaming detection, `iw` for Wi-Fi RSSI

## Usage

```bash
bestlinkd probe                 # One-shot concurrent probe of Wi-Fi and WWAN
bestlinkd status                # Show live daemon status
bestlinkd status --json         # Machine-readable JSON status
bestlinkd mode auto|wifi|wwan   # Override link selection at runtime
bestlinkd cellular 5g|4g-pref|4g # Manually set cellular radio tier
bestlinkd run [--interval 3] [--dry-run]
```

## Build and install (Podman)

```bash
podman run --rm --security-opt label=disable \
  -v "$PWD:/work" -w /work \
  -v bestlinkd-cargo-home:/cargo-home \
  -v bestlinkd-target:/cargo-target \
  -e CARGO_HOME=/cargo-home \
  -e CARGO_TARGET_DIR=/cargo-target \
  registry.fedoraproject.org/fedora:45 \
  bash -c 'dnf install -y cargo && cargo test && cargo build --release && cp /cargo-target/release/bestlinkd /work/bestlinkd'

./install.sh ./bestlinkd
rm -f ./bestlinkd
```

On Wayland, log out and back in once after first installing the GNOME Shell extension so GNOME Shell discovers `bestlinkd@matti.github.io`.

## Architecture

- `src/state.rs`: Pure, hardware-free steering state machine with unit tests covering hysteresis, check-before-switch, captive portal failover, WWAN emergency failback, dampening, roaming margins, and metric calculation.
- `src/probe.rs`: Unprivileged `SOCK_DGRAM` `IPPROTO_ICMP` burst prober and raw TCP HTTP 204 checker bound via `SO_BINDTODEVICE`, plus `/proc/net/wireless` and `iw` RSSI parsers.
- `src/nm.rs`: NetworkManager device discovery, `/proc/net/route` live metric reader, `mmcli` roaming check, and runtime Wi-Fi steering via `nmcli device modify`.
- `src/main.rs`: Daemon loop, Unix domain socket IPC (`$XDG_RUNTIME_DIR/bestlinkd.sock`), and CLI commands.
- `gnome-extension/bestlinkd@matti.github.io/`: Async `Gio.SocketClient` GNOME Shell indicator.

## License

MIT
