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
    /// Always prefer WWAN (cellular) when connected.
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

/// Cellular radio profile ladder used for tireless WWAN self-healing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellularTier {
    /// Default: allowed `3g|4g|5g`, preferred `5g` (5G SA / NSA / 4G).
    Auto5g,
    /// Step 1 fallback: allowed `4g|5g`, preferred `4g` (prefers 4G LTE anchor / 5G NSA).
    Prefer4g,
    /// Step 2 fallback: allowed `4g`, preferred `none` (pure 4G LTE, bypasses broken 5G SA).
    Only4g,
}

impl CellularTier {
    pub fn as_str(self) -> &'static str {
        match self {
            CellularTier::Auto5g => "5g-auto",
            CellularTier::Prefer4g => "4g-pref",
            CellularTier::Only4g => "4g-only",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "5g" | "5g-auto" | "auto" | "sa" => Some(CellularTier::Auto5g),
            "4g-pref" | "nsa" | "prefer4g" => Some(CellularTier::Prefer4g),
            "4g" | "4g-only" | "lte" | "only4g" => Some(CellularTier::Only4g),
            _ => None,
        }
    }
}

/// Action the daemon should execute on the cellular modem for self-healing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WwanAction {
    /// No modem action needed.
    None,
    /// Switch cellular radio modes via `mmcli --set-allowed-modes`.
    SetTier(CellularTier),
    /// Bounce the active WWAN NetworkManager connection (`down` + `up`) to clear a wedged bearer.
    ReconnectBearer,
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

    /// Returns true if WWAN is bad enough to justify a disruptive cellular RAT switch / reconnect.
    pub fn warrants_wwan_heal(&self, cfg: &Config) -> bool {
        if self.is_hard_down() {
            return true;
        }
        if self.loss_pct >= cfg.wwan_heal_loss_pct {
            return true;
        }
        if let Some(rtt) = self.median_rtt_ms {
            if rtt >= cfg.wwan_heal_rtt_ms {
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

    /// Wi-Fi is allowed to be up to this many ms slower than WWAN and still be preferred.
    pub wifi_rtt_margin_ms: f64,

    /// When considering failover from Wi-Fi to WWAN, WWAN's penalty score must be better
    /// by at least this margin so we never switch to an equally bad or worse WWAN link.
    pub switch_to_wwan_min_improvement: f64,

    /// Whether cellular is currently roaming (prefers Wi-Fi more strongly when true).
    pub wwan_roaming: bool,

    /// WWAN packet loss % that triggers cellular RAT fallback ladder when Wi-Fi cannot save us.
    pub wwan_heal_loss_pct: f64,
    /// WWAN median RTT (ms) that triggers cellular RAT fallback ladder when Wi-Fi cannot save us.
    pub wwan_heal_rtt_ms: f64,
    /// Consecutive bad WWAN rounds before escalating to the next cellular tier.
    pub wwan_heal_consecutive: u32,
    /// Cooldown (ms) after a cellular mode switch / bearer reconnect to let the modem settle.
    pub wwan_settle_ms: u64,
    /// Longer backoff (ms) after a full ladder cycle before retrying 5G again.
    pub wwan_cycle_backoff_ms: u64,
    /// Time (ms) spent stably on 4G fallback while cellular-only before retrying 5G.
    pub wwan_restore_5g_ms: u64,
    /// Time (ms) after dropping off 5G before silently restoring 5G in the background on healthy Wi-Fi.
    pub wwan_bg_restore_delay_ms: u64,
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

            wwan_heal_loss_pct: 15.0,
            wwan_heal_rtt_ms: 300.0,
            wwan_heal_consecutive: 3,
            wwan_settle_ms: 20_000,
            wwan_cycle_backoff_ms: 60_000,
            wwan_restore_5g_ms: 900_000,
            wwan_bg_restore_delay_ms: 60_000,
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
    /// No probing needed (neither up, only Wi-Fi up, or manual PreferWifi).
    Idle,
    /// On healthy Wi-Fi with WWAN standby: probe Wi-Fi only so 5G stays in RRC_IDLE.
    WifiOnly,
    /// Only WWAN is up (or manual PreferWwan): monitor WWAN for cellular self-healing.
    WwanOnly,
    /// Wi-Fi looked shaky or we are currently on WWAN while Wi-Fi is connected: probe both.
    Both,
}

/// Output of one state machine tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    /// Which link should currently have the lower route metric / higher DNS priority.
    pub target_link: Option<Link>,
    /// True if `target_link` changed during this tick (caller should apply Wi-Fi metrics).
    pub switched: bool,
    /// Optional cellular self-healing action to execute on the modem.
    pub wwan_action: WwanAction,
    /// Human-readable reason for the current state or last transition.
    pub reason: String,
    /// What to probe on the next tick.
    pub next_probe: ProbePlan,
}

/// Pure, hardware-free steering + WWAN self-healing state machine.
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

    /// True if we entered WWAN due to Wi-Fi quality failover (enables 30s hold + 4-round recovery).
    /// False if we entered WWAN only because Wi-Fi was disconnected (fresh Wi-Fi reconnect recovers fast).
    pub wwan_from_failover: bool,

    // Cellular self-healing ladder state.
    pub cellular_tier: CellularTier,
    pub wwan_heal_streak: u32,
    pub wwan_heal_count: u64,
    pub last_wwan_action_ms: u64,
    pub wwan_tier_entered_ms: u64,
    pub reconnected_at_only4g: bool,
    pub has_taken_wwan_action: bool,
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
            wwan_from_failover: false,
            cellular_tier: CellularTier::Auto5g,
            wwan_heal_streak: 0,
            wwan_heal_count: 0,
            last_wwan_action_ms: 0,
            wwan_tier_entered_ms: 0,
            reconnected_at_only4g: false,
            has_taken_wwan_action: false,
        }
    }

    /// Update user override mode.
    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
        self.wifi_bad_streak = 0;
        self.wifi_good_streak = 0;
        self.wwan_bad_streak = 0;
        self.wwan_heal_streak = 0;
    }

    /// Record a manual cellular tier change (e.g. `bestlinkd cellular 5g|4g-pref|4g`).
    pub fn set_cellular_tier(&mut self, tier: CellularTier, now_ms: u64) {
        self.cellular_tier = tier;
        self.wwan_tier_entered_ms = now_ms;
        self.last_wwan_action_ms = now_ms;
        self.has_taken_wwan_action = true;
        self.wwan_heal_streak = 0;
        self.reconnected_at_only4g = false;
    }

    /// Compute desired Wi-Fi route metric and DNS priority relative to live WWAN metric.
    /// Never modifies WWAN; only moves Wi-Fi below or above WWAN.
    pub fn compute_wifi_steering(target: Link, wwan_metric: u32) -> (u32, i32) {
        match target {
            Link::Wifi => {
                let metric = if wwan_metric > 600 {
                    500
                } else {
                    wwan_metric.saturating_sub(100).max(50)
                };
                (metric, 50)
            }
            Link::Wwan => {
                let metric = wwan_metric.saturating_add(200);
                (metric, 150)
            }
        }
    }

    /// Returns true if the current kernel Wi-Fi metric already achieves the desired
    /// routing order relative to WWAN.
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
        match (avail.wifi_up, avail.wwan_up) {
            (false, false) => ProbePlan::Idle,
            (true, false) => ProbePlan::Idle,
            (false, true) => ProbePlan::WwanOnly,
            (true, true) => match self.mode {
                Mode::PreferWifi => ProbePlan::Idle,
                Mode::PreferWwan => ProbePlan::WwanOnly,
                Mode::Auto => match self.active {
                    Some(Link::Wwan) => ProbePlan::Both,
                    Some(Link::Wifi) if self.wifi_bad_streak > 0 => ProbePlan::Both,
                    Some(Link::Wifi) | None => ProbePlan::WifiOnly,
                },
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

        // 1. Handle 0 or 1 available link.
        match (input.avail.wifi_up, input.avail.wwan_up) {
            (false, false) => {
                let switched = self.active.is_some();
                self.active = None;
                self.reset_streaks();
                self.last_reason = "no active uplink".to_string();
                return Decision {
                    target_link: None,
                    switched,
                    wwan_action: WwanAction::None,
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
                    wwan_action: WwanAction::None,
                    reason: self.last_reason.clone(),
                    next_probe: ProbePlan::Idle,
                };
            }
            (false, true) => {
                let switched = self.transition_to(Link::Wwan, input.now_ms, "only wwan available");
                if switched {
                    self.wwan_from_failover = false;
                }
                self.wifi_bad_streak = 0;
                self.wifi_good_streak = 0;
                let wwan_action = self.evaluate_wwan_healing(input.now_ms, input.wwan.as_ref(), false);
                if let Some(ref wwan) = input.wwan {
                    if wwan_action == WwanAction::None && !switched {
                        self.last_reason = format!(
                            "wwan only [{}] ({})",
                            self.cellular_tier.as_str(),
                            summarize_probe(wwan)
                        );
                    }
                }
                return Decision {
                    target_link: Some(Link::Wwan),
                    switched,
                    wwan_action,
                    reason: self.last_reason.clone(),
                    next_probe: ProbePlan::WwanOnly,
                };
            }
            (true, true) => {}
        }

        // 2. Both links are up. Handle manual overrides first.
        match self.mode {
            Mode::PreferWifi => {
                let switched = self.transition_to(Link::Wifi, input.now_ms, "manual mode: wifi");
                let wwan_action = self.maybe_bg_restore_5g(input.now_ms);
                return Decision {
                    target_link: Some(Link::Wifi),
                    switched,
                    wwan_action,
                    reason: self.last_reason.clone(),
                    next_probe: ProbePlan::Idle,
                };
            }
            Mode::PreferWwan => {
                let switched = self.transition_to(Link::Wwan, input.now_ms, "manual mode: wwan");
                let wwan_action = self.evaluate_wwan_healing(input.now_ms, input.wwan.as_ref(), false);
                return Decision {
                    target_link: Some(Link::Wwan),
                    switched,
                    wwan_action,
                    reason: self.last_reason.clone(),
                    next_probe: ProbePlan::WwanOnly,
                };
            }
            Mode::Auto => {}
        }

        // 3. Initial link selection when both are up and active is None.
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
                wwan_action: WwanAction::None,
                reason: self.last_reason.clone(),
                next_probe: ProbePlan::WifiOnly,
            };
        };

        let degraded = wifi.is_degraded(&self.cfg);
        if !degraded {
            self.wifi_bad_streak = 0;
            self.wwan_heal_streak = 0;
            // Wi-Fi is healthy -> silently restore modem back to 5G in the background if it was on 4G fallback!
            let bg_action = self.maybe_bg_restore_5g(input.now_ms);
            if bg_action == WwanAction::None {
                self.last_reason = format_healthy("wifi healthy", wifi);
            }
            return Decision {
                target_link: Some(Link::Wifi),
                switched: false,
                wwan_action: bg_action,
                reason: self.last_reason.clone(),
                next_probe: ProbePlan::WifiOnly,
            };
        }

        // Wi-Fi is degraded or hard down.
        self.wifi_bad_streak = self.wifi_bad_streak.saturating_add(1);

        let Some(ref wwan) = input.wwan else {
            self.last_reason = format!(
                "wifi degraded ({}); probing wwan before switching",
                summarize_probe(wifi)
            );
            return Decision {
                target_link: Some(Link::Wifi),
                switched: false,
                wwan_action: WwanAction::None,
                reason: self.last_reason.clone(),
                next_probe: ProbePlan::Both,
            };
        };

        let required_fails = if wifi.is_hard_down() {
            1
        } else {
            self.cfg.fail_consecutive.max(1)
        };

        if self.wifi_bad_streak < required_fails {
            // Even while confirming Wi-Fi degradation, track if WWAN is also sick.
            let wwan_action = self.evaluate_wwan_healing(input.now_ms, Some(wwan), false);
            if wwan_action == WwanAction::None {
                self.last_reason = format!(
                    "wifi degraded ({}/{}, {}); monitoring both",
                    self.wifi_bad_streak,
                    required_fails,
                    summarize_probe(wifi)
                );
            }
            return Decision {
                target_link: Some(Link::Wifi),
                switched: false,
                wwan_action,
                reason: self.last_reason.clone(),
                next_probe: ProbePlan::Both,
            };
        }

        // Head-to-head comparison: ONLY switch to WWAN if WWAN is actually clearly better!
        if self.wwan_is_worth_switching_to(wifi, wwan) {
            if wwan.warrants_wwan_heal(&self.cfg) {
                self.wwan_heal_streak = self.wwan_heal_streak.saturating_add(1);
            } else {
                self.wwan_heal_streak = 0;
            }
            let reason = format!(
                "failover wifi->wwan (wifi: {}, wwan: {})",
                summarize_probe(wifi),
                summarize_probe(wwan)
            );
            let switched = self.transition_to(Link::Wwan, input.now_ms, &reason);
            self.wwan_from_failover = true;
            self.reset_streaks();
            return Decision {
                target_link: Some(Link::Wwan),
                switched,
                wwan_action: WwanAction::None,
                reason: self.last_reason.clone(),
                next_probe: ProbePlan::Both,
            };
        }

        // BOTH Wi-Fi AND WWAN are bad right now! Tirelessly try healing WWAN (5G -> 4G-pref -> 4G-only -> reconnect)
        // while keeping traffic on Wi-Fi until WWAN beats it!
        let wwan_action = self.evaluate_wwan_healing(input.now_ms, Some(wwan), false);
        if wwan_action == WwanAction::None {
            self.last_reason = format!(
                "staying on wifi: wwan not better [{}] (wifi: {}, wwan: {})",
                self.cellular_tier.as_str(),
                summarize_probe(wifi),
                summarize_probe(wwan)
            );
        }
        Decision {
            target_link: Some(Link::Wifi),
            switched: false,
            wwan_action,
            reason: self.last_reason.clone(),
            next_probe: ProbePlan::Both,
        }
    }

    fn step_on_wwan(&mut self, input: &TickInput) -> Decision {
        let (Some(wifi), Some(wwan)) = (&input.wifi, &input.wwan) else {
            return Decision {
                target_link: Some(Link::Wwan),
                switched: false,
                wwan_action: WwanAction::None,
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
                    wwan_action: WwanAction::None,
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
        let (required_hold_ms, required_clean) = if self.wwan_from_failover {
            (self.cfg.min_wwan_hold_ms, self.cfg.recover_consecutive.max(1))
        } else {
            // Wi-Fi was simply disconnected and freshly reconnected: 1 clean check is enough!
            (0, 1)
        };
        let hold_elapsed = held_ms >= required_hold_ms;

        if wifi_worthy && hold_elapsed && self.wifi_good_streak >= required_clean {
            let reason = format!(
                "recovered to wifi (wifi: {}, wwan: {})",
                summarize_probe(wifi),
                summarize_probe(wwan)
            );
            let switched = self.transition_to(Link::Wifi, input.now_ms, &reason);
            self.wwan_from_failover = false;
            self.reset_streaks();
            return Decision {
                target_link: Some(Link::Wifi),
                switched,
                wwan_action: WwanAction::None,
                reason: self.last_reason.clone(),
                next_probe: ProbePlan::WifiOnly,
            };
        }

        // If Wi-Fi cannot rescue us right now, evaluate WWAN self-healing ladder (and 15m 5G restore).
        let wifi_can_rescue = !wifi.is_degraded(&self.cfg);
        let wwan_action = self.evaluate_wwan_healing(input.now_ms, Some(wwan), wifi_can_rescue);
        if wwan_action != WwanAction::None {
            return Decision {
                target_link: Some(Link::Wwan),
                switched: false,
                wwan_action,
                reason: self.last_reason.clone(),
                next_probe: ProbePlan::Both,
            };
        }

        if wifi_worthy {
            let remaining_s = self
                .cfg
                .min_wwan_hold_ms
                .saturating_sub(held_ms)
                .div_ceil(1000);
            self.last_reason = format!(
                "wwan active [{}]; wifi recovering ({}/{}, hold {}s left; wifi: {}, wwan: {})",
                self.cellular_tier.as_str(),
                self.wifi_good_streak,
                self.cfg.recover_consecutive,
                remaining_s,
                summarize_probe(wifi),
                summarize_probe(wwan)
            );
        } else {
            self.last_reason = format!(
                "wwan active [{}] (wwan: {}, wifi: {})",
                self.cellular_tier.as_str(),
                summarize_probe(wwan),
                summarize_probe(wifi)
            );
        }

        Decision {
            target_link: Some(Link::Wwan),
            switched: false,
            wwan_action: WwanAction::None,
            reason: self.last_reason.clone(),
            next_probe: ProbePlan::Both,
        }
    }

    /// Evaluate the cellular self-healing ladder (`5g-auto -> 4g-pref -> 4g-only -> reconnect -> cycle`).
    fn evaluate_wwan_healing(
        &mut self,
        now_ms: u64,
        wwan: Option<&ProbeResult>,
        wifi_is_healthy: bool,
    ) -> WwanAction {
        let Some(wwan) = wwan else {
            return WwanAction::None;
        };

        // Respect settle cooldown after a modem change so the radio has time to re-register.
        if self.has_taken_wwan_action {
            let cooldown = if self.reconnected_at_only4g {
                self.cfg.wwan_cycle_backoff_ms
            } else {
                self.cfg.wwan_settle_ms
            };
            if now_ms.saturating_sub(self.last_wwan_action_ms) < cooldown {
                return WwanAction::None;
            }
        }

        if !wwan.warrants_wwan_heal(&self.cfg) {
            // WWAN is healthy on this tier!
            self.wwan_heal_streak = 0;
            self.reconnected_at_only4g = false;

            // If we have been stably running on 4G fallback for a long time (e.g. 15 min),
            // retry 5G once so we do not stay stuck on 4G forever after leaving a bad tower.
            if self.cellular_tier != CellularTier::Auto5g
                && now_ms.saturating_sub(self.wwan_tier_entered_ms) >= self.cfg.wwan_restore_5g_ms
            {
                self.cellular_tier = CellularTier::Auto5g;
                self.wwan_tier_entered_ms = now_ms;
                self.last_wwan_action_ms = now_ms;
                self.has_taken_wwan_action = true;
                self.wwan_heal_count = self.wwan_heal_count.saturating_add(1);
                self.last_reason = "retrying 5g-auto after stable 4g fallback period".to_string();
                return WwanAction::SetTier(CellularTier::Auto5g);
            }
            return WwanAction::None;
        }

        // If Wi-Fi is healthy, let Wi-Fi rescue us instead of thrashing the modem.
        if wifi_is_healthy {
            return WwanAction::None;
        }

        self.wwan_heal_streak = self.wwan_heal_streak.saturating_add(1);
        let required = if wwan.is_hard_down() {
            2.min(self.cfg.wwan_heal_consecutive.max(1))
        } else {
            self.cfg.wwan_heal_consecutive.max(1)
        };

        if self.wwan_heal_streak < required {
            return WwanAction::None;
        }

        // Escalate to the next tier on the ladder!
        self.wwan_heal_streak = 0;
        self.last_wwan_action_ms = now_ms;
        self.has_taken_wwan_action = true;
        self.wwan_heal_count = self.wwan_heal_count.saturating_add(1);

        match self.cellular_tier {
            CellularTier::Auto5g => {
                self.cellular_tier = CellularTier::Prefer4g;
                self.wwan_tier_entered_ms = now_ms;
                self.reconnected_at_only4g = false;
                self.last_reason = format!(
                    "wwan healing: 5g-auto -> 4g-pref ({})",
                    summarize_probe(wwan)
                );
                WwanAction::SetTier(CellularTier::Prefer4g)
            }
            CellularTier::Prefer4g => {
                self.cellular_tier = CellularTier::Only4g;
                self.wwan_tier_entered_ms = now_ms;
                self.reconnected_at_only4g = false;
                self.last_reason = format!(
                    "wwan healing: 4g-pref -> 4g-only ({})",
                    summarize_probe(wwan)
                );
                WwanAction::SetTier(CellularTier::Only4g)
            }
            CellularTier::Only4g if !self.reconnected_at_only4g => {
                self.reconnected_at_only4g = true;
                self.last_reason = format!(
                    "wwan healing: reconnecting bearer on 4g-only ({})",
                    summarize_probe(wwan)
                );
                WwanAction::ReconnectBearer
            }
            CellularTier::Only4g => {
                // Full cycle exhausted after backoff: cycle back to 5g-auto tirelessly.
                self.cellular_tier = CellularTier::Auto5g;
                self.wwan_tier_entered_ms = now_ms;
                self.reconnected_at_only4g = false;
                self.last_reason = format!(
                    "wwan healing: cycling back to 5g-auto ({})",
                    summarize_probe(wwan)
                );
                WwanAction::SetTier(CellularTier::Auto5g)
            }
        }
    }

    /// Silently restore modem back to `Auto5g` when traffic is safely on healthy Wi-Fi.
    fn maybe_bg_restore_5g(&mut self, now_ms: u64) -> WwanAction {
        if self.cellular_tier == CellularTier::Auto5g {
            return WwanAction::None;
        }
        if now_ms.saturating_sub(self.wwan_tier_entered_ms) < self.cfg.wwan_bg_restore_delay_ms {
            return WwanAction::None;
        }
        self.cellular_tier = CellularTier::Auto5g;
        self.wwan_tier_entered_ms = now_ms;
        self.last_wwan_action_ms = now_ms;
        self.has_taken_wwan_action = true;
        self.reconnected_at_only4g = false;
        self.wwan_heal_streak = 0;
        self.last_reason = "restored wwan to 5g-auto in background while on healthy wifi".to_string();
        WwanAction::SetTier(CellularTier::Auto5g)
    }

    fn wwan_is_worth_switching_to(&self, wifi: &ProbeResult, wwan: &ProbeResult) -> bool {
        if wwan.is_hard_down() {
            return false;
        }
        if wifi.is_hard_down() {
            return true;
        }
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

    fn wwan_only() -> LinkAvailability {
        LinkAvailability {
            wifi_up: false,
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

    fn lossy_wwan(loss_pct: f64) -> ProbeResult {
        ProbeResult {
            loss_pct,
            median_rtt_ms: Some(35.0),
            jitter_ms: Some(10.0),
            http: HttpStatus::Ok,
            rssi_dbm: None,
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
        assert_eq!(d.wwan_action, WwanAction::None);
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

        let d1 = sm.step(TickInput {
            now_ms: 6_000,
            avail: both_up(),
            wifi: Some(bad_wifi(Some(400.0), 25.0, HttpStatus::Ok)),
            wwan: None,
        });
        assert_eq!(d1.target_link, Some(Link::Wifi));
        assert!(!d1.switched);
        assert_eq!(d1.next_probe, ProbePlan::Both);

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
        sm.step(TickInput {
            now_ms: 5_000,
            avail: both_up(),
            wifi: Some(bad_wifi(None, 100.0, HttpStatus::Failed)),
            wwan: Some(good_wwan(14.0)),
        });
        assert_eq!(sm.active, Some(Link::Wwan));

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

        let d_hold = sm.step(TickInput {
            now_ms: 25_000,
            avail: both_up(),
            wifi: Some(good_wifi(10.0)),
            wwan: Some(good_wwan(15.0)),
        });
        assert_eq!(d_hold.target_link, Some(Link::Wwan));
        assert!(!d_hold.switched);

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
    fn wwan_only_probes_wwan_for_self_healing() {
        let mut sm = StateMachine::new(Config::default());
        let d = sm.step(TickInput {
            now_ms: 1_000,
            avail: wwan_only(),
            wifi: None,
            wwan: None,
        });
        assert_eq!(d.target_link, Some(Link::Wwan));
        assert!(d.switched);
        assert_eq!(d.next_probe, ProbePlan::WwanOnly);
        assert_eq!(sm.probe_plan(wwan_only()), ProbePlan::WwanOnly);
    }

    #[test]
    fn tireless_wwan_ladder_escalates_5g_to_4g_pref_to_4g_only_to_reconnect_and_cycles() {
        let mut sm = StateMachine::new(Config::default());
        let bad = lossy_wwan(25.0);

        // 3 consecutive lossy rounds on 5g-auto -> escalates to 4g-pref.
        assert_eq!(
            sm.step(TickInput { now_ms: 1_000, avail: wwan_only(), wifi: None, wwan: Some(bad.clone()) }).wwan_action,
            WwanAction::None
        );
        assert_eq!(
            sm.step(TickInput { now_ms: 4_000, avail: wwan_only(), wifi: None, wwan: Some(bad.clone()) }).wwan_action,
            WwanAction::None
        );
        let d1 = sm.step(TickInput { now_ms: 7_000, avail: wwan_only(), wifi: None, wwan: Some(bad.clone()) });
        assert_eq!(d1.wwan_action, WwanAction::SetTier(CellularTier::Prefer4g));
        assert_eq!(sm.cellular_tier, CellularTier::Prefer4g);

        // During 20s settle window, must NOT escalate again!
        for t in [10_000, 15_000, 20_000, 25_000] {
            let d = sm.step(TickInput { now_ms: t, avail: wwan_only(), wifi: None, wwan: Some(bad.clone()) });
            assert_eq!(d.wwan_action, WwanAction::None);
        }

        // After settle (t >= 27_000), 3 more bad rounds -> escalates to 4g-only.
        sm.step(TickInput { now_ms: 28_000, avail: wwan_only(), wifi: None, wwan: Some(bad.clone()) });
        sm.step(TickInput { now_ms: 31_000, avail: wwan_only(), wifi: None, wwan: Some(bad.clone()) });
        let d2 = sm.step(TickInput { now_ms: 34_000, avail: wwan_only(), wifi: None, wwan: Some(bad.clone()) });
        assert_eq!(d2.wwan_action, WwanAction::SetTier(CellularTier::Only4g));
        assert_eq!(sm.cellular_tier, CellularTier::Only4g);

        // After settle (t >= 54_000), 3 more bad rounds -> ReconnectBearer.
        sm.step(TickInput { now_ms: 55_000, avail: wwan_only(), wifi: None, wwan: Some(bad.clone()) });
        sm.step(TickInput { now_ms: 58_000, avail: wwan_only(), wifi: None, wwan: Some(bad.clone()) });
        let d3 = sm.step(TickInput { now_ms: 61_000, avail: wwan_only(), wifi: None, wwan: Some(bad.clone()) });
        assert_eq!(d3.wwan_action, WwanAction::ReconnectBearer);

        // After 60s cycle backoff (t >= 121_000), 3 more bad rounds -> cycles back to 5g-auto tirelessly!
        sm.step(TickInput { now_ms: 122_000, avail: wwan_only(), wifi: None, wwan: Some(bad.clone()) });
        sm.step(TickInput { now_ms: 125_000, avail: wwan_only(), wifi: None, wwan: Some(bad.clone()) });
        let d4 = sm.step(TickInput { now_ms: 128_000, avail: wwan_only(), wifi: None, wwan: Some(bad) });
        assert_eq!(d4.wwan_action, WwanAction::SetTier(CellularTier::Auto5g));
        assert_eq!(sm.cellular_tier, CellularTier::Auto5g);
    }

    #[test]
    fn both_wifi_and_5g_sa_bad_triggers_wwan_healing_to_rescue_connection() {
        let mut sm = StateMachine::new(Config::default());
        let laggy_wifi = bad_wifi(Some(180.0), 15.0, HttpStatus::Ok);
        let worse_sa = lossy_wwan(35.0);

        // 3 rounds where BOTH Wi-Fi and 5G SA are bad (and SA is worse, so traffic stays on Wi-Fi)
        // -> escalates WWAN to 4g-pref in the background while keeping Wi-Fi active!
        sm.step(TickInput { now_ms: 1_000, avail: both_up(), wifi: Some(laggy_wifi.clone()), wwan: Some(worse_sa.clone()) });
        sm.step(TickInput { now_ms: 4_000, avail: both_up(), wifi: Some(laggy_wifi.clone()), wwan: Some(worse_sa.clone()) });
        let d = sm.step(TickInput { now_ms: 7_000, avail: both_up(), wifi: Some(laggy_wifi.clone()), wwan: Some(worse_sa) });
        assert_eq!(d.target_link, Some(Link::Wifi));
        assert_eq!(d.wwan_action, WwanAction::SetTier(CellularTier::Prefer4g));

        // Now WWAN on 4G-pref / NSA is crisp (22ms, 0% loss) -> immediately switches traffic to WWAN!
        let d_win = sm.step(TickInput {
            now_ms: 28_000,
            avail: both_up(),
            wifi: Some(laggy_wifi),
            wwan: Some(good_wwan(22.0)),
        });
        assert_eq!(d_win.target_link, Some(Link::Wwan));
        assert!(d_win.switched);
        assert_eq!(d_win.wwan_action, WwanAction::None);
    }

    #[test]
    fn silently_restores_5g_in_background_when_back_on_healthy_wifi() {
        let mut sm = StateMachine::new(Config::default());
        sm.set_cellular_tier(CellularTier::Only4g, 10_000);
        sm.active = Some(Link::Wifi);

        // Too soon (< 60s) -> wait.
        let d1 = sm.step(TickInput {
            now_ms: 40_000,
            avail: both_up(),
            wifi: Some(good_wifi(12.0)),
            wwan: None,
        });
        assert_eq!(d1.wwan_action, WwanAction::None);

        // After 60s on healthy Wi-Fi -> silently restores modem to 5g-auto!
        let d2 = sm.step(TickInput {
            now_ms: 75_000,
            avail: both_up(),
            wifi: Some(good_wifi(12.0)),
            wwan: None,
        });
        assert_eq!(d2.wwan_action, WwanAction::SetTier(CellularTier::Auto5g));
        assert_eq!(sm.cellular_tier, CellularTier::Auto5g);
    }

    #[test]
    fn retries_5g_after_long_stable_4g_period_when_cellular_only() {
        let mut sm = StateMachine::new(Config::default());
        sm.set_cellular_tier(CellularTier::Only4g, 10_000);

        // Stable on 4G for 10 min -> stays on 4G.
        let d1 = sm.step(TickInput {
            now_ms: 610_000,
            avail: wwan_only(),
            wifi: None,
            wwan: Some(good_wwan(25.0)),
        });
        assert_eq!(d1.wwan_action, WwanAction::None);

        // After 15 min (900_000 ms) -> retries 5g-auto!
        let d2 = sm.step(TickInput {
            now_ms: 920_000,
            avail: wwan_only(),
            wifi: None,
            wwan: Some(good_wwan(25.0)),
        });
        assert_eq!(d2.wwan_action, WwanAction::SetTier(CellularTier::Auto5g));
        assert_eq!(sm.cellular_tier, CellularTier::Auto5g);
    }

    #[test]
    fn freshly_reconnected_wifi_recovers_immediately_without_30s_hold() {
        let mut sm = StateMachine::new(Config::default());
        // Wi-Fi turned off -> only WWAN available.
        let d1 = sm.step(TickInput {
            now_ms: 1_000,
            avail: wwan_only(),
            wifi: None,
            wwan: Some(good_wwan(15.0)),
        });
        assert_eq!(d1.target_link, Some(Link::Wwan));
        assert!(!sm.wwan_from_failover);

        // 5 seconds later Wi-Fi comes back healthy -> must switch back immediately on 1st clean probe!
        let d2 = sm.step(TickInput {
            now_ms: 6_000,
            avail: both_up(),
            wifi: Some(good_wifi(14.0)),
            wwan: Some(good_wwan(15.0)),
        });
        assert_eq!(d2.target_link, Some(Link::Wifi));
        assert!(d2.switched);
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
        assert_eq!(d.next_probe, ProbePlan::WwanOnly);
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
