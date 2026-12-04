use std::fmt;

/// Which uplink interface is currently selected as default route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    Wifi,
    Wwan,
}

impl Link {
    pub fn as_str(self) -> &'static str {
        match self {
            Link::Wifi => "wifi",
            Link::Wwan => "wwan",
        }
    }
}

impl fmt::Display for Link {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// User-selectable steering mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Automatic quality-based switching with hysteresis.
    Auto,
    /// Always prefer Wi-Fi when connected.
    PreferWifi,
    /// Always prefer WWAN (5G) when connected.
    PreferWwan,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Auto => "auto",
            Mode::PreferWifi => "wifi",
            Mode::PreferWwan => "wwan",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Mode::Auto),
            "wifi" | "wlan" => Some(Mode::PreferWifi),
            "wwan" | "5g" | "lte" | "cellular" => Some(Mode::PreferWwan),
            _ => None,
        }
    }
}

/// Result of a Layer-7 HTTP 204 reachability check (detects captive portals).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpStatus {
    /// Got expected HTTP 204 No Content.
    Ok,
    /// Got redirect or non-204 HTML response (captive portal).
    CaptivePortal,
    /// Connection failed or timed out.
    Failed,
    /// Check was skipped in this probe round.
    Skipped,
}

impl HttpStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            HttpStatus::Ok => "ok",
            HttpStatus::CaptivePortal => "captive_portal",
            HttpStatus::Failed => "failed",
            HttpStatus::Skipped => "skipped",
        }
    }
}

/// Measurement snapshot for one interface from a single probe round.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeResult {
    /// Packet loss percentage (0.0 to 100.0).
    pub loss_pct: f64,
    /// Median RTT in milliseconds across received replies (None if 100% loss).
    pub median_rtt_ms: Option<f64>,
    /// Jitter estimate in milliseconds (spread across post-warmup replies).
    pub jitter_ms: Option<f64>,
    /// Layer-7 HTTP 204 status.
    pub http: HttpStatus,
    /// Optional Wi-Fi RSSI in dBm (e.g. -55).
    pub rssi_dbm: Option<i32>,
}

impl ProbeResult {
    /// Returns true if the link is completely unusable (100% loss, captive portal, or HTTP failed).
    pub fn is_hard_down(&self) -> bool {
        self.loss_pct >= 99.9
            || self.median_rtt_ms.is_none()
            || matches!(self.http, HttpStatus::CaptivePortal | HttpStatus::Failed)
    }

    /// Returns true if the link is clearly degraded relative to failure thresholds.
    pub fn is_degraded(&self, cfg: &Config) -> bool {
        if self.is_hard_down() {
            return true;
        }
        if self.loss_pct >= cfg.fail_loss_pct {
            return true;
        }
        if let Some(rtt) = self.median_rtt_ms {
            if rtt >= cfg.fail_rtt_ms {
                return true;
            }
        }
        if let Some(jitter) = self.jitter_ms {
            if jitter >= cfg.fail_jitter_ms {
                return true;
            }
        }
        false
    }

    /// Returns true if the link meets the stricter recovery thresholds.
    pub fn is_clean_for_recovery(&self, cfg: &Config) -> bool {
        if self.is_hard_down() {
            return false;
        }
        if self.loss_pct > cfg.recover_loss_pct {
            return false;
        }
        let Some(rtt) = self.median_rtt_ms else {
            return false;
        };
        if rtt > cfg.recover_rtt_ms {
            return false;
        }
        if let Some(jitter) = self.jitter_ms {
            if jitter > cfg.recover_jitter_ms {
                return false;
            }
        }
        if let Some(rssi) = self.rssi_dbm {
            if rssi < cfg.recover_min_rssi_dbm {
                return false;
            }
        }
        true
    }

    /// Composite penalty score (lower is better). Used for head-to-head comparison.
    pub fn penalty_score(&self) -> f64 {
        if self.http == HttpStatus::CaptivePortal {
            return 100_000.0;
        }
        if self.loss_pct >= 99.9 || self.median_rtt_ms.is_none() {
            return 90_000.0;
        }
        let http_penalty = match self.http {
            HttpStatus::Failed => 50_000.0,
            _ => 0.0,
        };
        let rtt = self.median_rtt_ms.unwrap_or(5_000.0);
        let jitter = self.jitter_ms.unwrap_or(0.0);
        // Each 1% packet loss hurts roughly as much as +25 ms RTT.
        http_penalty + rtt + (self.loss_pct * 25.0) + (jitter * 0.5)
    }
}

/// Configuration thresholds for the state machine.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// Wi-Fi loss % that marks a round as degraded.
    pub fail_loss_pct: f64,
    /// Wi-Fi median RTT (ms) that marks a round as degraded.
    pub fail_rtt_ms: f64,
    /// Wi-Fi jitter (ms) that marks a round as degraded.
    pub fail_jitter_ms: f64,
    /// Consecutive degraded rounds on Wi-Fi before switching to WWAN.
    pub fail_consecutive: u32,

    /// Maximum Wi-Fi loss % allowed when recovering back to Wi-Fi.
    pub recover_loss_pct: f64,
    /// Maximum Wi-Fi median RTT (ms) allowed when recovering back to Wi-Fi.
    pub recover_rtt_ms: f64,
    /// Maximum Wi-Fi jitter (ms) allowed when recovering back to Wi-Fi.
    pub recover_jitter_ms: f64,
    /// Minimum Wi-Fi RSSI (dBm) required to recover back to Wi-Fi (if RSSI is available).
    pub recover_min_rssi_dbm: i32,
    /// Consecutive clean rounds on Wi-Fi required before switching back from WWAN.
    pub recover_consecutive: u32,

    /// Minimum time (ms) to hold WWAN after failing over before returning to Wi-Fi,
    /// unless WWAN itself becomes degraded while Wi-Fi is healthy.
    pub min_wwan_hold_ms: u64,

    /// Wi-Fi is allowed to be up to this many ms slower than WWAN and still be preferred
    /// (since Wi-Fi is preferred when quality is comparable).
    pub wifi_rtt_margin_ms: f64,

    /// When considering failover from Wi-Fi to WWAN, WWAN's penalty score must be better
    /// by at least this margin so we never switch to an equally bad or worse WWAN link.
    pub switch_to_wwan_min_improvement: f64,

    /// Whether cellular is currently roaming (prefers Wi-Fi more strongly when true).
    pub wwan_roaming: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            fail_loss_pct: 10.0,
            fail_rtt_ms: 120.0,
            fail_jitter_ms: 60.0,
            fail_consecutive: 2,

            recover_loss_pct: 0.0,
            recover_rtt_ms: 60.0,
            recover_jitter_ms: 25.0,
            recover_min_rssi_dbm: -75,
            recover_consecutive: 4,

            min_wwan_hold_ms: 30_000,
            wifi_rtt_margin_ms: 25.0,
            switch_to_wwan_min_improvement: 30.0,
            wwan_roaming: false,
        }
    }
}

/// Which interfaces are currently connected at the OS level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkAvailability {
    pub wifi_up: bool,
    pub wwan_up: bool,
}

/// Observation fed into one state machine tick.
#[derive(Debug, Clone, PartialEq)]
pub struct TickInput {
    /// Monotonic timestamp in milliseconds.
    pub now_ms: u64,
    /// Which links currently have an IP and default route.
    pub avail: LinkAvailability,
    /// Latest Wi-Fi probe result (if probed this round).
    pub wifi: Option<ProbeResult>,
    /// Latest WWAN probe result (if probed this round).
    pub wwan: Option<ProbeResult>,
}

/// What the daemon loop should probe on the next cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbePlan {
    /// Only one (or zero) interface is up: do not send any probes.
    Idle,
    /// On healthy Wi-Fi: probe Wi-Fi only so the 5G radio can stay in RRC_IDLE.
    WifiOnly,
    /// Wi-Fi looked shaky or we are currently on WWAN: probe both head-to-head.
    Both,
}

/// Output of one state machine tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    /// Which link should currently have the lower route metric / higher DNS priority.
    /// None if neither link is up.
    pub target_link: Option<Link>,
    /// True if `target_link` changed during this tick (caller should apply metrics).
    pub switched: bool,
    /// Human-readable reason for the current state or last transition.
    pub reason: String,
    /// What to probe on the next tick.
    pub next_probe: ProbePlan,
}

/// Pure, hardware-free steering state machine.
#[derive(Debug, Clone)]
pub struct StateMachine {
    pub cfg: Config,
    pub mode: Mode,
    pub active: Option<Link>,
    pub last_switch_ms: u64,
    pub switch_count: u64,
    pub wifi_bad_streak: u32,
    pub wifi_good_streak: u32,
    pub wwan_bad_streak: u32,
    pub last_reason: String,
    pub last_wifi: Option<ProbeResult>,
    pub last_wwan: Option<ProbeResult>,
}

impl StateMachine {
    pub fn new(cfg: Config) -> Self {
        Self {
            cfg,
            mode: Mode::Auto,
            active: None,
            last_switch_ms: 0,
            switch_count: 0,
            wifi_bad_streak: 0,
            wifi_good_streak: 0,
            wwan_bad_streak: 0,
            last_reason: "starting".to_string(),
            last_wifi: None,
            last_wwan: None,
        }
    }

    /// Update user override mode.
    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
        self.wifi_bad_streak = 0;
        self.wifi_good_streak = 0;
        self.wwan_bad_streak = 0;
    }

    /// Compute desired Wi-Fi route metric and DNS priority relative to live WWAN metric.
    /// Never modifies WWAN; only moves Wi-Fi below or above WWAN.
    pub fn compute_wifi_steering(target: Link, wwan_metric: u32) -> (u32, i32) {
        match target {
            Link::Wifi => {
                // Keep Wi-Fi clearly below WWAN (typically 500 when WWAN is 700).
                let metric = if wwan_metric > 600 {
                    500
                } else {
                    wwan_metric.saturating_sub(100).max(50)
                };
                (metric, 50)
            }
            Link::Wwan => {
                // Push Wi-Fi clearly above WWAN (even if NM gave WWAN a +20000 penalty).
                let metric = wwan_metric.saturating_add(200);
                (metric, 150)
            }
        }
    }

    /// Returns true if the current kernel Wi-Fi metric already achieves the desired
    /// routing order relative to WWAN (e.g. a NM connectivity penalty of 20900 already
    /// keeps Wi-Fi below WWAN at 700, avoiding redundant `nmcli device modify` calls).
    pub fn steering_already_satisfied(
        target: Link,
        wifi_metric: Option<u32>,
        wwan_metric: u32,
    ) -> bool {
        let Some(wm) = wifi_metric else {
            return false;
        };
        match target {
            Link::Wifi => wm < wwan_metric,
            Link::Wwan => wm > wwan_metric,
        }
    }

    /// Determine what should be probed right now given current link availability,
    /// before calling `step()`.
    pub fn probe_plan(&self, avail: LinkAvailability) -> ProbePlan {
        if !(avail.wifi_up && avail.wwan_up) {
            return ProbePlan::Idle;
        }
        match self.mode {
            Mode::PreferWifi | Mode::PreferWwan => ProbePlan::Idle,
            Mode::Auto => match self.active {
                Some(Link::Wwan) => ProbePlan::Both,
                Some(Link::Wifi) if self.wifi_bad_streak > 0 => ProbePlan::Both,
                Some(Link::Wifi) | None => ProbePlan::WifiOnly,
            },
        }
    }

    /// Advance the state machine with a new observation.
    pub fn step(&mut self, input: TickInput) -> Decision {
        if let Some(ref w) = input.wifi {
            self.last_wifi = Some(w.clone());
        }
        if let Some(ref c) = input.wwan {
            self.last_wwan = Some(c.clone());
        }

        // 1. Handle 0 or 1 available link immediately (no probing needed).
        match (input.avail.wifi_up, input.avail.wwan_up) {
            (false, false) => {
                let switched = self.active.is_some();
                self.active = None;
                self.reset_streaks();
                self.last_reason = "no active uplink".to_string();
                return Decision {
                    target_link: None,
                    switched,
                    reason: self.last_reason.clone(),
                    next_probe: ProbePlan::Idle,
                };
            }
            (true, false) => {
                let switched = self.transition_to(Link::Wifi, input.now_ms, "only wifi available");
                self.reset_streaks();
                return Decision {
                    target_link: Some(Link::Wifi),
                    switched,
                    reason: self.last_reason.clone(),
                    next_probe: ProbePlan::Idle,
                };
            }
            (false, true) => {
                let switched = self.transition_to(Link::Wwan, input.now_ms, "only wwan available");
                self.reset_streaks();
                return Decision {
                    target_link: Some(Link::Wwan),
                    switched,
                    reason: self.last_reason.clone(),
                    next_probe: ProbePlan::Idle,
                };
            }
            (true, true) => {}
        }

        // 2. Both links are up. Handle manual overrides first.
        match self.mode {
            Mode::PreferWifi => {
                let switched = self.transition_to(Link::Wifi, input.now_ms, "manual mode: wifi");
                return Decision {
                    target_link: Some(Link::Wifi),
                    switched,
                    reason: self.last_reason.clone(),
                    next_probe: ProbePlan::Idle,
                };
            }
            Mode::PreferWwan => {
                let switched = self.transition_to(Link::Wwan, input.now_ms, "manual mode: wwan");
                return Decision {
                    target_link: Some(Link::Wwan),
                    switched,
                    reason: self.last_reason.clone(),
                    next_probe: ProbePlan::Idle,
                };
            }
            Mode::Auto => {}
        }

        // 3. Initial link selection when both are up and active is None: start on Wi-Fi
        //    unless the first probe already shows Wi-Fi is hard down and WWAN is healthy.
        if self.active.is_none() {
            self.active = Some(Link::Wifi);
            self.last_switch_ms = input.now_ms;
            self.last_reason = "initial selection: wifi".to_string();
        }

        let current = self.active.unwrap();
        match current {
            Link::Wifi => self.step_on_wifi(&input),
            Link::Wwan => self.step_on_wwan(&input),
        }
    }

    fn step_on_wifi(&mut self, input: &TickInput) -> Decision {
        let Some(ref wifi) = input.wifi else {
            return Decision {
                target_link: Some(Link::Wifi),
                switched: false,
                reason: self.last_reason.clone(),
                next_probe: ProbePlan::WifiOnly,
            };
        };

        let degraded = wifi.is_degraded(&self.cfg);
        if !degraded {
            self.wifi_bad_streak = 0;
            self.last_reason = format_healthy("wifi healthy", wifi);
            return Decision {
                target_link: Some(Link::Wifi),
                switched: false,
                reason: self.last_reason.clone(),
                next_probe: ProbePlan::WifiOnly,
            };
        }

        // Wi-Fi is degraded or hard down.
        self.wifi_bad_streak = self.wifi_bad_streak.saturating_add(1);

        // Before switching to WWAN, we MUST have a fresh WWAN probe to verify WWAN is better!
        let Some(ref wwan) = input.wwan else {
            self.last_reason = format!(
                "wifi degraded ({}); probing wwan before switching",
                summarize_probe(wifi)
            );
            return Decision {
                target_link: Some(Link::Wifi),
                switched: false,
                reason: self.last_reason.clone(),
                next_probe: ProbePlan::Both,
            };
        };

        // Check whether Wi-Fi has met the failure count (hard down triggers immediately once WWAN is verified).
        let required_fails = if wifi.is_hard_down() {
            1
        } else {
            self.cfg.fail_consecutive.max(1)
        };

        if self.wifi_bad_streak < required_fails {
            self.last_reason = format!(
                "wifi degraded ({}/{}, {}); monitoring both",
                self.wifi_bad_streak,
                required_fails,
                summarize_probe(wifi)
            );
            return Decision {
                target_link: Some(Link::Wifi),
                switched: false,
                reason: self.last_reason.clone(),
                next_probe: ProbePlan::Both,
            };
        }

        // Head-to-head comparison: ONLY switch to WWAN if WWAN is actually clearly better!
        if self.wwan_is_worth_switching_to(wifi, wwan) {
            let reason = format!(
                "failover wifi->wwan (wifi: {}, wwan: {})",
                summarize_probe(wifi),
                summarize_probe(wwan)
            );
            let switched = self.transition_to(Link::Wwan, input.now_ms, &reason);
            self.reset_streaks();
            return Decision {
                target_link: Some(Link::Wwan),
                switched,
                reason: self.last_reason.clone(),
                next_probe: ProbePlan::Both,
            };
        }

        // Stay on Wi-Fi because WWAN is not better.
        self.last_reason = format!(
            "staying on wifi: wwan not better (wifi: {}, wwan: {})",
            summarize_probe(wifi),
            summarize_probe(wwan)
        );
        Decision {
            target_link: Some(Link::Wifi),
            switched: false,
            reason: self.last_reason.clone(),
            next_probe: ProbePlan::Both,
        }
    }

    fn step_on_wwan(&mut self, input: &TickInput) -> Decision {
        let (Some(wifi), Some(wwan)) = (&input.wifi, &input.wwan) else {
            return Decision {
                target_link: Some(Link::Wwan),
                switched: false,
                reason: self.last_reason.clone(),
                next_probe: ProbePlan::Both,
            };
        };

        // Emergency failback: if WWAN is degraded/down and Wi-Fi is actually better right now!
        if wwan.is_degraded(&self.cfg) {
            self.wwan_bad_streak = self.wwan_bad_streak.saturating_add(1);
            let needed = if wwan.is_hard_down() {
                1
            } else {
                self.cfg.fail_consecutive.max(1)
            };
            if self.wwan_bad_streak >= needed && self.wifi_beats_degraded_wwan(wifi, wwan) {
                let reason = format!(
                    "wwan degraded, switching to wifi (wwan: {}, wifi: {})",
                    summarize_probe(wwan),
                    summarize_probe(wifi)
                );
                let switched = self.transition_to(Link::Wifi, input.now_ms, &reason);
                self.reset_streaks();
                return Decision {
                    target_link: Some(Link::Wifi),
                    switched,
                    reason: self.last_reason.clone(),
                    next_probe: ProbePlan::WifiOnly,
                };
            }
        } else {
            self.wwan_bad_streak = 0;
        }

        // Normal recovery back to Wi-Fi: Wi-Fi must be clean AND competitive with WWAN.
        let wifi_worthy = wifi.is_clean_for_recovery(&self.cfg)
            && self.wifi_is_competitive_with_wwan(wifi, wwan);

        if wifi_worthy {
            self.wifi_good_streak = self.wifi_good_streak.saturating_add(1);
        } else {
            self.wifi_good_streak = 0;
        }

        let held_ms = input.now_ms.saturating_sub(self.last_switch_ms);
        let hold_elapsed = held_ms >= self.cfg.min_wwan_hold_ms;

        if wifi_worthy && hold_elapsed && self.wifi_good_streak >= self.cfg.recover_consecutive.max(1)
        {
            let reason = format!(
                "recovered to wifi (wifi: {}, wwan: {})",
                summarize_probe(wifi),
                summarize_probe(wwan)
            );
            let switched = self.transition_to(Link::Wifi, input.now_ms, &reason);
            self.reset_streaks();
            return Decision {
                target_link: Some(Link::Wifi),
                switched,
                reason: self.last_reason.clone(),
                next_probe: ProbePlan::WifiOnly,
            };
        }

        if wifi_worthy {
            let remaining_s = self
                .cfg
                .min_wwan_hold_ms
                .saturating_sub(held_ms)
                .div_ceil(1000);
            self.last_reason = format!(
                "wwan active; wifi recovering ({}/{}, hold {}s left; wifi: {}, wwan: {})",
                self.wifi_good_streak,
                self.cfg.recover_consecutive,
                remaining_s,
                summarize_probe(wifi),
                summarize_probe(wwan)
            );
        } else {
            self.last_reason = format!(
                "wwan active (wwan: {}, wifi: {})",
                summarize_probe(wwan),
                summarize_probe(wifi)
            );
        }

        Decision {
            target_link: Some(Link::Wwan),
            switched: false,
            reason: self.last_reason.clone(),
            next_probe: ProbePlan::Both,
        }
    }

    fn wwan_is_worth_switching_to(&self, wifi: &ProbeResult, wwan: &ProbeResult) -> bool {
        // Never switch to a completely unusable WWAN link.
        if wwan.is_hard_down() {
            return false;
        }
        // If Wi-Fi is hard down (100% loss or captive portal), any working WWAN is worth it.
        if wifi.is_hard_down() {
            return true;
        }
        // When roaming, require WWAN to be substantially better (avoid burning roaming cap on mild Wi-Fi lag).
        let required_margin = if self.cfg.wwan_roaming {
            self.cfg.switch_to_wwan_min_improvement * 3.0
        } else {
            self.cfg.switch_to_wwan_min_improvement
        };
        let wifi_score = wifi.penalty_score();
        let wwan_score = wwan.penalty_score();
        wwan_score + required_margin <= wifi_score
    }

    fn wifi_is_competitive_with_wwan(&self, wifi: &ProbeResult, wwan: &ProbeResult) -> bool {
        if wwan.is_hard_down() {
            return !wifi.is_hard_down();
        }
        let Some(wifi_rtt) = wifi.median_rtt_ms else {
            return false;
        };
        let Some(wwan_rtt) = wwan.median_rtt_ms else {
            return true;
        };
        // When roaming, prefer returning to any clean Wi-Fi generously.
        let margin = if self.cfg.wwan_roaming {
            self.cfg.wifi_rtt_margin_ms * 3.0
        } else {
            self.cfg.wifi_rtt_margin_ms
        };
        wifi_rtt <= wwan_rtt + margin && wifi.loss_pct <= wwan.loss_pct
    }

    fn wifi_beats_degraded_wwan(&self, wifi: &ProbeResult, wwan: &ProbeResult) -> bool {
        if wifi.is_hard_down() {
            return false;
        }
        if wwan.is_hard_down() {
            return true;
        }
        wifi.penalty_score() + 20.0 <= wwan.penalty_score()
    }

    fn transition_to(&mut self, target: Link, now_ms: u64, reason: &str) -> bool {
        self.last_reason = reason.to_string();
        if self.active == Some(target) {
            return false;
        }
        self.active = Some(target);
        self.last_switch_ms = now_ms;
        self.switch_count = self.switch_count.saturating_add(1);
        true
    }

    fn reset_streaks(&mut self) {
        self.wifi_bad_streak = 0;
        self.wifi_good_streak = 0;
        self.wwan_bad_streak = 0;
    }
}

fn format_healthy(prefix: &str, p: &ProbeResult) -> String {
    format!("{prefix} ({})", summarize_probe(p))
}

pub fn summarize_probe(p: &ProbeResult) -> String {
    let rtt = match p.median_rtt_ms {
        Some(ms) => format!("{ms:.1}ms"),
        None => "timeout".to_string(),
    };
    let mut s = format!("{rtt}, {:.0}% loss", p.loss_pct);
    if p.http != HttpStatus::Ok && p.http != HttpStatus::Skipped {
        s.push_str(&format!(", http={}", p.http.as_str()));
    }
    if let Some(rssi) = p.rssi_dbm {
        s.push_str(&format!(", {rssi}dBm"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn both_up() -> LinkAvailability {
        LinkAvailability {
            wifi_up: true,
            wwan_up: true,
        }
    }

    fn good_wifi(rtt: f64) -> ProbeResult {
        ProbeResult {
            loss_pct: 0.0,
            median_rtt_ms: Some(rtt),
            jitter_ms: Some(2.0),
            http: HttpStatus::Ok,
            rssi_dbm: Some(-55),
        }
    }

    fn good_wwan(rtt: f64) -> ProbeResult {
        ProbeResult {
            loss_pct: 0.0,
            median_rtt_ms: Some(rtt),
            jitter_ms: Some(3.0),
            http: HttpStatus::Ok,
            rssi_dbm: None,
        }
    }

    fn bad_wifi(rtt: Option<f64>, loss_pct: f64, http: HttpStatus) -> ProbeResult {
        ProbeResult {
            loss_pct,
            median_rtt_ms: rtt,
            jitter_ms: rtt.map(|_| 40.0),
            http,
            rssi_dbm: Some(-70),
        }
    }

    #[test]
    fn healthy_wifi_stays_wifi_and_keeps_wwan_idle() {
        let mut sm = StateMachine::new(Config::default());
        let d = sm.step(TickInput {
            now_ms: 1_000,
            avail: both_up(),
            wifi: Some(good_wifi(12.0)),
            wwan: None,
        });
        assert_eq!(d.target_link, Some(Link::Wifi));
        assert!(!d.switched);
        assert_eq!(d.next_probe, ProbePlan::WifiOnly);
        assert_eq!(sm.probe_plan(both_up()), ProbePlan::WifiOnly);
    }

    #[test]
    fn degraded_wifi_probes_wwan_before_switching() {
        let mut sm = StateMachine::new(Config::default());
        sm.step(TickInput {
            now_ms: 1_000,
            avail: both_up(),
            wifi: Some(good_wifi(12.0)),
            wwan: None,
        });

        // First degraded sample with no WWAN probe yet -> must NOT switch blindly!
        let d1 = sm.step(TickInput {
            now_ms: 6_000,
            avail: both_up(),
            wifi: Some(bad_wifi(Some(400.0), 25.0, HttpStatus::Ok)),
            wwan: None,
        });
        assert_eq!(d1.target_link, Some(Link::Wifi));
        assert!(!d1.switched);
        assert_eq!(d1.next_probe, ProbePlan::Both);

        // Second degraded sample with healthy WWAN -> switches cleanly to WWAN!
        let d2 = sm.step(TickInput {
            now_ms: 11_000,
            avail: both_up(),
            wifi: Some(bad_wifi(Some(400.0), 25.0, HttpStatus::Ok)),
            wwan: Some(good_wwan(15.0)),
        });
        assert_eq!(d2.target_link, Some(Link::Wwan));
        assert!(d2.switched);
        assert_eq!(d2.next_probe, ProbePlan::Both);
    }

    #[test]
    fn does_not_switch_to_wwan_if_wwan_is_also_bad_or_down() {
        let mut sm = StateMachine::new(Config::default());
        sm.step(TickInput {
            now_ms: 1_000,
            avail: both_up(),
            wifi: Some(good_wifi(15.0)),
            wwan: None,
        });

        let terrible_wwan = ProbeResult {
            loss_pct: 50.0,
            median_rtt_ms: Some(800.0),
            jitter_ms: Some(100.0),
            http: HttpStatus::Ok,
            rssi_dbm: None,
        };
        let laggy_wifi = bad_wifi(Some(180.0), 10.0, HttpStatus::Ok);

        for t in [6_000, 11_000, 16_000] {
            let d = sm.step(TickInput {
                now_ms: t,
                avail: both_up(),
                wifi: Some(laggy_wifi.clone()),
                wwan: Some(terrible_wwan.clone()),
            });
            assert_eq!(d.target_link, Some(Link::Wifi));
            assert!(!d.switched);
        }

        // Also never switch to a 100%-loss WWAN even if Wi-Fi is captive portal.
        let dead_wwan = ProbeResult {
            loss_pct: 100.0,
            median_rtt_ms: None,
            jitter_ms: None,
            http: HttpStatus::Failed,
            rssi_dbm: None,
        };
        let d = sm.step(TickInput {
            now_ms: 21_000,
            avail: both_up(),
            wifi: Some(bad_wifi(Some(20.0), 0.0, HttpStatus::CaptivePortal)),
            wwan: Some(dead_wwan),
        });
        assert_eq!(d.target_link, Some(Link::Wifi));
        assert!(!d.switched);
    }

    #[test]
    fn captive_portal_on_wifi_fails_over_immediately_when_wwan_is_good() {
        let mut sm = StateMachine::new(Config::default());
        sm.step(TickInput {
            now_ms: 1_000,
            avail: both_up(),
            wifi: Some(good_wifi(10.0)),
            wwan: None,
        });

        let d = sm.step(TickInput {
            now_ms: 6_000,
            avail: both_up(),
            wifi: Some(bad_wifi(Some(15.0), 0.0, HttpStatus::CaptivePortal)),
            wwan: Some(good_wwan(14.0)),
        });
        assert_eq!(d.target_link, Some(Link::Wwan));
        assert!(d.switched);
    }

    #[test]
    fn does_not_recover_to_mediocre_wifi_when_5g_sa_is_much_faster() {
        let mut sm = StateMachine::new(Config::default());
        // Fail over to WWAN at t=5_000.
        sm.step(TickInput {
            now_ms: 5_000,
            avail: both_up(),
            wifi: Some(bad_wifi(None, 100.0, HttpStatus::Failed)),
            wwan: Some(good_wwan(14.0)),
        });
        assert_eq!(sm.active, Some(Link::Wwan));

        // Mediocre 55ms Wi-Fi vs 14ms 5G SA (exceeds 14 + 25 = 39ms margin).
        let mediocre_wifi = good_wifi(55.0);
        for i in 1..=10 {
            let d = sm.step(TickInput {
                now_ms: 5_000 + i * 10_000,
                avail: both_up(),
                wifi: Some(mediocre_wifi.clone()),
                wwan: Some(good_wwan(14.0)),
            });
            assert_eq!(d.target_link, Some(Link::Wwan));
            assert!(!d.switched);
        }
    }

    #[test]
    fn recovers_to_fast_wifi_after_hold_and_consecutive_clean_rounds() {
        let mut sm = StateMachine::new(Config::default());
        sm.step(TickInput {
            now_ms: 5_000,
            avail: both_up(),
            wifi: Some(bad_wifi(None, 100.0, HttpStatus::Failed)),
            wwan: Some(good_wwan(15.0)),
        });
        assert_eq!(sm.active, Some(Link::Wwan));

        // 3 clean samples before hold elapsed -> stay on WWAN.
        for t in [10_000, 15_000, 20_000] {
            let d = sm.step(TickInput {
                now_ms: t,
                avail: both_up(),
                wifi: Some(good_wifi(10.0)),
                wwan: Some(good_wwan(15.0)),
            });
            assert_eq!(d.target_link, Some(Link::Wwan));
            assert!(!d.switched);
        }

        // 4th clean sample still before 30s hold (t=25_000 < 35_000) -> stay on WWAN.
        let d_hold = sm.step(TickInput {
            now_ms: 25_000,
            avail: both_up(),
            wifi: Some(good_wifi(10.0)),
            wwan: Some(good_wwan(15.0)),
        });
        assert_eq!(d_hold.target_link, Some(Link::Wwan));
        assert!(!d_hold.switched);

        // Clean sample after 30s hold (t=36_000) -> recover cleanly to Wi-Fi!
        let d_rec = sm.step(TickInput {
            now_ms: 36_000,
            avail: both_up(),
            wifi: Some(good_wifi(10.0)),
            wwan: Some(good_wwan(15.0)),
        });
        assert_eq!(d_rec.target_link, Some(Link::Wifi));
        assert!(d_rec.switched);
        assert_eq!(d_rec.next_probe, ProbePlan::WifiOnly);
    }

    #[test]
    fn emergency_failback_ignores_hold_timer_when_wwan_dies() {
        let mut sm = StateMachine::new(Config::default());
        sm.step(TickInput {
            now_ms: 5_000,
            avail: both_up(),
            wifi: Some(bad_wifi(None, 100.0, HttpStatus::Failed)),
            wwan: Some(good_wwan(15.0)),
        });
        assert_eq!(sm.active, Some(Link::Wwan));

        // 5 seconds later WWAN drops in a tunnel while Wi-Fi works!
        let dead_wwan = ProbeResult {
            loss_pct: 100.0,
            median_rtt_ms: None,
            jitter_ms: None,
            http: HttpStatus::Failed,
            rssi_dbm: None,
        };
        let d = sm.step(TickInput {
            now_ms: 10_000,
            avail: both_up(),
            wifi: Some(good_wifi(20.0)),
            wwan: Some(dead_wwan),
        });
        assert_eq!(d.target_link, Some(Link::Wifi));
        assert!(d.switched);
    }

    #[test]
    fn single_link_returns_idle_probe_plan() {
        let mut sm = StateMachine::new(Config::default());
        let d = sm.step(TickInput {
            now_ms: 1_000,
            avail: LinkAvailability {
                wifi_up: false,
                wwan_up: true,
            },
            wifi: None,
            wwan: None,
        });
        assert_eq!(d.target_link, Some(Link::Wwan));
        assert!(d.switched);
        assert_eq!(d.next_probe, ProbePlan::Idle);
    }

    #[test]
    fn manual_mode_overrides_automatic_switching() {
        let mut sm = StateMachine::new(Config::default());
        sm.set_mode(Mode::PreferWwan);
        let d = sm.step(TickInput {
            now_ms: 1_000,
            avail: both_up(),
            wifi: None,
            wwan: None,
        });
        assert_eq!(d.target_link, Some(Link::Wwan));
        assert!(d.switched);
        assert_eq!(d.next_probe, ProbePlan::Idle);
    }

    #[test]
    fn metric_computation_handles_normal_and_penalized_wwan() {
        assert_eq!(StateMachine::compute_wifi_steering(Link::Wifi, 700), (500, 50));
        assert_eq!(StateMachine::compute_wifi_steering(Link::Wwan, 700), (900, 150));
        assert_eq!(StateMachine::compute_wifi_steering(Link::Wwan, 20700), (20900, 150));
        assert_eq!(StateMachine::compute_wifi_steering(Link::Wifi, 200), (100, 50));

        assert!(StateMachine::steering_already_satisfied(Link::Wifi, Some(500), 700));
        assert!(!StateMachine::steering_already_satisfied(Link::Wifi, Some(900), 700));
        assert!(StateMachine::steering_already_satisfied(Link::Wwan, Some(900), 700));
        assert!(StateMachine::steering_already_satisfied(Link::Wwan, Some(20900), 700));
        assert!(!StateMachine::steering_already_satisfied(Link::Wwan, Some(600), 700));
    }
}
