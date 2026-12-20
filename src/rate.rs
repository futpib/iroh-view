use crate::codec::EncodeQuality;
use std::time::Duration;

/// Default adaptive bitrate ceiling (in kbit/s) scaled with resolution, FPS, and chroma format
/// following Moonlight/Sunshine's `getDefaultBitrate` curve (10 Mbps @ 720p60, 20 Mbps @ 1080p60,
/// 40 Mbps @ 1440p60, 80 Mbps @ 4K60; doubled for YUV 4:4:4; sub-linear FPS scaling above 60 Hz).
///
/// Used ONLY as the upper ceiling for adaptive bitrate when `--bitrate` is not explicitly set:
/// streams still start conservatively (e.g. 12 Mbps) and climb only when the link is uncongested
/// and the encoder actually needs more headroom.
pub fn resolution_bitrate_ceiling(width: u32, height: u32, fps: u32, yuv444: bool) -> u32 {
    const RES_TABLE: &[(f64, f64)] = &[
        (640.0 * 360.0, 1.0),
        (854.0 * 480.0, 2.0),
        (1280.0 * 720.0, 5.0),
        (1920.0 * 1080.0, 10.0),
        (2560.0 * 1440.0, 20.0),
        (3840.0 * 2160.0, 40.0),
    ];
    let fps = fps.max(1) as f64;
    let fps_factor = if fps <= 60.0 {
        fps / 30.0
    } else {
        (fps / 60.0).sqrt() * 2.0
    };
    let pixels = f64::from(width.max(1)) * f64::from(height.max(1));
    let mut res_factor = RES_TABLE.last().unwrap().1;
    for i in 0..RES_TABLE.len() {
        let (p_hi, f_hi) = RES_TABLE[i];
        if pixels <= p_hi {
            res_factor = if i == 0 {
                f_hi
            } else {
                let (p_lo, f_lo) = RES_TABLE[i - 1];
                ((pixels - p_lo) / (p_hi - p_lo)) * (f_hi - f_lo) + f_lo
            };
            break;
        }
    }
    if yuv444 {
        res_factor *= 2.0;
    }
    ((res_factor * fps_factor).round().max(1.0) as u32).saturating_mul(1000)
}

pub struct Controller {
    initial: u32,
    maximum: u32,
    current: u32,
    baseline: Duration,
    quiet: u32,
    cooldown: u32,
    inflated_ticks: u32,
    previous_rtt: Duration,
    had_congestion: bool,
}

impl Controller {
    #[cfg(test)]
    pub fn new(maximum: u32, rtt: Duration) -> Self {
        Self::new_with_ceiling(maximum, maximum, rtt)
    }

    pub fn new_with_ceiling(initial: u32, maximum: u32, rtt: Duration) -> Self {
        let maximum = maximum.max(100);
        let initial = initial.clamp(100, maximum);
        Self {
            initial,
            maximum,
            current: initial,
            baseline: rtt,
            quiet: 0,
            cooldown: 0,
            inflated_ticks: 0,
            previous_rtt: rtt,
            had_congestion: false,
        }
    }

    /// Update the dynamic bitrate ceiling (e.g. when switching between a 4K monitor and a 720p
    /// window). Immediately clamps `current` if the new ceiling is lower.
    pub fn set_maximum(&mut self, maximum: u32) -> Option<u32> {
        let maximum = maximum.max(100);
        self.maximum = maximum;
        self.initial = self.initial.min(maximum);
        if self.current > self.maximum {
            self.current = self.maximum;
            self.quiet = 0;
            Some(self.current)
        } else {
            None
        }
    }

    pub fn reset_path(&mut self, rtt: Duration) {
        self.baseline = rtt;
        self.quiet = 0;
        self.cooldown = 0;
        self.inflated_ticks = 0;
        self.previous_rtt = rtt;
        self.had_congestion = false;
    }

    #[cfg(test)]
    pub fn sample(
        &mut self,
        rtt: Duration,
        transmitted_kbps: u32,
        backpressure: bool,
        tracks: usize,
        audio: bool,
    ) -> Option<u32> {
        self.sample_with_demand(rtt, transmitted_kbps, backpressure, tracks, audio, 0.0, true)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn sample_with_demand(
        &mut self,
        rtt: Duration,
        transmitted_kbps: u32,
        backpressure: bool,
        tracks: usize,
        audio: bool,
        qp_p95: f64,
        supports_live_bitrate: bool,
    ) -> Option<u32> {
        let draining = rtt < self.previous_rtt.mul_f64(0.9);
        self.previous_rtt = rtt;
        if !rtt.is_zero() {
            self.baseline = if self.baseline.is_zero() {
                rtt
            } else {
                self.baseline.min(rtt)
            };
        }
        if tracks == 0 {
            self.quiet = 0;
            self.inflated_ticks = 0;
            return None;
        }
        if self.cooldown > 0 {
            self.cooldown -= 1;
            if !backpressure {
                return None;
            }
        }
        // When the stream is app-limited (e.g. XDamage skipping static frames), low transmitted
        // bitrate is NOT link congestion; avoid collapsing bitrate on unrelated RTT spikes.
        let app_limited = !backpressure && transmitted_kbps < self.current / 2;
        let inflation = rtt.saturating_sub(self.baseline);
        let moderate_inflation =
            !app_limited && !draining && inflation > Duration::from_millis(25).max(self.baseline / 2);
        let severe_inflation =
            !app_limited && !draining && inflation > Duration::from_millis(100).max(self.baseline * 2);
        if moderate_inflation {
            self.inflated_ticks = self.inflated_ticks.saturating_add(1);
        } else {
            self.inflated_ticks = 0;
        }
        // Single-tick moderate RTT blips (e.g. Wi-Fi beacon/power-save 20-40 ms) without
        // backpressure wait for a second consecutive tick before triggering an encoder reset.
        let congested = backpressure || severe_inflation || self.inflated_ticks >= 2;
        let next = if congested {
            self.quiet = 0;
            self.inflated_ticks = 0;
            self.had_congestion = true;
            let available = (transmitted_kbps.saturating_sub(if audio { 128 } else { 0 }) as u64
                * 85
                / 100
                / tracks as u64) as u32;
            let cut = if inflation > Duration::from_millis(250) {
                50
            } else {
                75
            };
            (self.current * cut / 100).min(available).max(100)
        } else if moderate_inflation {
            // Single-tick RTT blip: do not cut yet, and do not count as a quiet recovery tick.
            return None;
        } else if self.current < self.initial {
            // Recover back up to the baseline starting rate after congestion (+10% / 5 quiet ticks).
            self.quiet += 1;
            if self.quiet < 5 {
                return None;
            }
            self.quiet = 0;
            let mut stepped = self
                .current
                .saturating_add((self.current / 10).max(100))
                .min(self.initial);
            // Snap within 5% of target so recovery never triggers an extra encoder recreate
            // for a tiny tail delta (e.g. 11979 -> 12000 kbps).
            if self.initial.saturating_sub(stepped) <= self.initial / 20 {
                stepped = self.initial;
            }
            stepped
        } else if self.current < self.maximum {
            // Grow above the conservative starting rate toward the resolution ceiling ONLY when
            // the stream actually needs more bits (high QP or high throughput utilization) on an
            // uncongested path. Idle desktops stay at the conservative rate instead of inflating
            // needlessly over WAN/relays.
            let demanded = if supports_live_bitrate {
                qp_p95 >= 24.0 || transmitted_kbps >= self.current / 2
            } else {
                qp_p95 >= 28.0 || transmitted_kbps >= self.current * 3 / 4
            };
            if !demanded {
                self.quiet = 0;
                return None;
            }
            let ticks_needed = if supports_live_bitrate { 5 } else { 10 };
            self.quiet += 1;
            if self.quiet < ticks_needed {
                return None;
            }
            self.quiet = 0;
            let bump = if !supports_live_bitrate {
                // Coarse +50% steps avoid repeatedly recreating VAAPI/QSV encoders.
                (self.current / 2).max(1000)
            } else if self.had_congestion {
                (self.current / 10).max(500)
            } else {
                // Live in-place bitrate update (NVENC/libx264): smooth +25% ramp.
                (self.current / 4).max(1000)
            };
            let mut stepped = self.current.saturating_add(bump).min(self.maximum);
            let snap_div = if supports_live_bitrate { 20 } else { 10 };
            if self.maximum.saturating_sub(stepped) <= self.maximum / snap_div {
                stepped = self.maximum;
            }
            stepped
        } else {
            self.quiet = 0;
            return None;
        };
        if next == self.current {
            return None;
        }
        self.current = next;
        if congested {
            self.cooldown = 2;
        }
        Some(next)
    }
}

/// Per-second telemetry snapshot fed into [`AutoQuality`] from host encode & Iroh network stats.
#[derive(Debug, Clone, Copy, Default)]
pub struct LoadSample {
    pub rtt: Duration,
    pub transmitted_kbps: u32,
    pub backpressure: bool,
    pub recovery_requests: u64,
    pub encode_p95_ms: f64,
    pub frame_budget_ms: f64,
    pub qp_p95: f64,
    pub producer_drops: u64,
    pub expired_frames: u64,
    pub tracks: usize,
    pub audio: bool,
    pub supports_intra_refresh: bool,
    pub supports_live_bitrate: bool,
    /// Optional dynamic bitrate ceiling (e.g. from resolution/FPS curve when `auto_bitrate` is on).
    pub max_bitrate_kbps: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QualityState {
    pub tier: EncodeQuality,
    pub bitrate_kbps: u32,
    pub fec: u8,
    pub intra_refresh: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QualityUpdate {
    pub state: QualityState,
    /// True when encoder parameters (tier, bitrate, or intra_refresh) changed and require
    /// encoder reconfiguration; false when only live transport FEC changed (zero interruption).
    pub reconfigure_encoder: bool,
}

/// Unified closed-loop quality controller (`--quality auto`) that adapts encoder preset tier
/// (`Fast`/`Balanced`/`High`), target bitrate, per-frame Reed-Solomon FEC, and WAN intra-refresh
/// from live CPU/GPU encode load and Iroh network conditions.
pub struct AutoQuality {
    auto_mode: bool,
    adapt_bitrate: bool,
    rate: Controller,
    state: QualityState,
    min_fec: u8,
    max_auto_fec: u8,
    explicit_intra_refresh: bool,
    overload_ticks: u32,
    headroom_ticks: u32,
    tier_upgrade_cooldown: u32,
    tier_downgrade_cooldown: u32,
    ticks_since_upgrade: u32,
    upgrade_rejections: u32,
    fec_clean_ticks: u32,
    loss_burst_ticks: u32,
}

impl AutoQuality {
    #[cfg(test)]
    pub fn new(
        auto_mode: bool,
        adapt_bitrate: bool,
        initial_tier: EncodeQuality,
        requested_bitrate: u32,
        min_fec: u8,
        explicit_intra_refresh: bool,
        initial_rtt: Duration,
    ) -> Self {
        Self::new_with_ceiling(
            auto_mode,
            adapt_bitrate,
            initial_tier,
            requested_bitrate,
            requested_bitrate,
            min_fec,
            explicit_intra_refresh,
            initial_rtt,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_ceiling(
        auto_mode: bool,
        adapt_bitrate: bool,
        initial_tier: EncodeQuality,
        initial_bitrate: u32,
        max_bitrate: u32,
        min_fec: u8,
        explicit_intra_refresh: bool,
        initial_rtt: Duration,
    ) -> Self {
        let rate = Controller::new_with_ceiling(initial_bitrate, max_bitrate, initial_rtt);
        let starting_bitrate = rate.current;
        Self {
            auto_mode,
            adapt_bitrate,
            rate,
            state: QualityState {
                tier: initial_tier,
                bitrate_kbps: starting_bitrate,
                fec: min_fec,
                intra_refresh: explicit_intra_refresh,
            },
            min_fec,
            max_auto_fec: min_fec.max(20).min(50),
            explicit_intra_refresh,
            overload_ticks: 0,
            headroom_ticks: 0,
            tier_upgrade_cooldown: 0,
            tier_downgrade_cooldown: 0,
            ticks_since_upgrade: u32::MAX,
            upgrade_rejections: 0,
            fec_clean_ticks: 0,
            loss_burst_ticks: 0,
        }
    }

    pub fn reset_path(&mut self, rtt: Duration) {
        self.rate.reset_path(rtt);
        self.fec_clean_ticks = 0;
        self.loss_burst_ticks = 0;
    }

    pub fn sample(&mut self, s: LoadSample) -> Option<QualityUpdate> {
        if s.tracks == 0 {
            self.overload_ticks = 0;
            self.headroom_ticks = 0;
            return None;
        }
        let prev = self.state;
        let mut next = self.state;

        // 1. Network bitrate adaptation (enabled in --quality auto when not in --qp mode, or
        //    whenever --adaptive-bitrate was explicitly requested).
        if self.adapt_bitrate {
            if let Some(ceiling) = s.max_bitrate_kbps
                && let Some(clamped) = self.rate.set_maximum(ceiling)
            {
                next.bitrate_kbps = clamped;
            }
            let video_budget =
                (u64::from(s.transmitted_kbps) * 100 / (100 + u64::from(next.fec))) as u32;
            if let Some(bitrate) = self.rate.sample_with_demand(
                s.rtt,
                video_budget,
                s.backpressure,
                s.tracks,
                s.audio,
                s.qp_p95,
                s.supports_live_bitrate,
            ) {
                next.bitrate_kbps = bitrate;
            }
        }

        if self.auto_mode {
            // 2. Dynamic per-frame FEC (0% -> 10% -> 20% under packet loss; back to floor after
            //    15 clean seconds). Zero encoder interruption!
            if s.recovery_requests > 0 {
                self.fec_clean_ticks = 0;
                let step = if s.recovery_requests >= 3 { 20 } else { 10 };
                let raised = (next.fec.saturating_add(step)).min(self.max_auto_fec);
                next.fec = raised.max(self.min_fec);
                if s.rtt >= Duration::from_millis(5) {
                    self.loss_burst_ticks = self.loss_burst_ticks.saturating_add(1);
                }
            } else if !s.backpressure {
                self.fec_clean_ticks = self.fec_clean_ticks.saturating_add(1);
                if self.fec_clean_ticks >= 15 && next.fec > self.min_fec {
                    next.fec = next.fec.saturating_sub(10).max(self.min_fec);
                    self.fec_clean_ticks = 0;
                    self.loss_burst_ticks = 0;
                }
            } else {
                self.fec_clean_ticks = 0;
            }

            // 3. Automatic WAN intra-refresh when repeated loss bursts occur on non-loopback NVENC.
            if !self.explicit_intra_refresh && s.supports_intra_refresh {
                if !next.intra_refresh && self.loss_burst_ticks >= 2 {
                    next.intra_refresh = true;
                } else if next.intra_refresh && self.fec_clean_ticks >= 20 {
                    next.intra_refresh = false;
                    self.loss_burst_ticks = 0;
                }
            }

            // 4. CPU/GPU encode load adaptation (High <-> Balanced <-> Fast).
            if self.tier_downgrade_cooldown > 0 {
                self.tier_downgrade_cooldown -= 1;
            }
            self.ticks_since_upgrade = self.ticks_since_upgrade.saturating_add(1);
            if self.ticks_since_upgrade >= 30 {
                self.upgrade_rejections = 0;
            }
            let load_ratio = if s.frame_budget_ms > 0.0 && s.encode_p95_ms > 0.0 {
                s.encode_p95_ms / s.frame_budget_ms
            } else {
                0.0
            };
            let severe_overload =
                s.producer_drops > 0 || s.expired_frames > 0 || load_ratio > 1.05;
            if severe_overload || load_ratio > 0.85 {
                self.overload_ticks = self.overload_ticks.saturating_add(1);
                self.headroom_ticks = 0;
            } else {
                self.overload_ticks = 0;
            }

            if (severe_overload || self.overload_ticks >= 2) && self.tier_downgrade_cooldown == 0 {
                let stepped = match next.tier {
                    EncodeQuality::High => EncodeQuality::Balanced,
                    EncodeQuality::Balanced => EncodeQuality::Fast,
                    EncodeQuality::Fast => EncodeQuality::Fast,
                };
                if stepped != next.tier {
                    next.tier = stepped;
                    self.overload_ticks = 0;
                    self.headroom_ticks = 0;
                    if self.ticks_since_upgrade <= 15 {
                        self.upgrade_rejections = (self.upgrade_rejections + 1).min(4);
                        self.tier_upgrade_cooldown = 15u32 << self.upgrade_rejections;
                    } else {
                        self.tier_upgrade_cooldown = 12;
                    }
                    self.tier_downgrade_cooldown = 3;
                    self.ticks_since_upgrade = u32::MAX;
                }
            } else if load_ratio > 0.0
                && load_ratio < 0.52
                && !s.backpressure
                && s.recovery_requests == 0
                && s.producer_drops == 0
                && s.expired_frames == 0
            {
                if self.tier_upgrade_cooldown > 0 {
                    self.tier_upgrade_cooldown -= 1;
                } else {
                    self.headroom_ticks = self.headroom_ticks.saturating_add(1);
                    if self.headroom_ticks >= 6 {
                        let stepped = match next.tier {
                            EncodeQuality::Fast => EncodeQuality::Balanced,
                            EncodeQuality::Balanced => EncodeQuality::High,
                            EncodeQuality::High => EncodeQuality::High,
                        };
                        if stepped != next.tier {
                            next.tier = stepped;
                            self.headroom_ticks = 0;
                            self.tier_upgrade_cooldown = 10;
                            self.tier_downgrade_cooldown = 3;
                            self.ticks_since_upgrade = 0;
                        }
                    }
                }
            } else {
                self.headroom_ticks = 0;
            }
        }

        if next == prev {
            return None;
        }
        self.state = next;
        let reconfigure_encoder = next.tier != prev.tier
            || next.bitrate_kbps != prev.bitrate_kbps
            || next.intra_refresh != prev.intra_refresh;
        Some(QualityUpdate {
            state: next,
            reconfigure_encoder,
        })
    }
}

/// Choose a sensible starting quality tier before live encode timings exist.
pub fn initial_auto_tier(width: u32, height: u32, fps: u32, encoder_name: &str) -> EncodeQuality {
    let pixels = u64::from(width) * u64::from(height);
    if encoder_name == "libx264" && pixels >= 1920 * 1080 && fps >= 30 {
        EncodeQuality::Fast
    } else {
        EncodeQuality::Balanced
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn congestion_reduces_each_track_and_recovers_without_exceeding_request() {
        let base = Duration::from_millis(10);
        let mut controller = Controller::new(12000, base);
        assert_eq!(
            controller.sample(Duration::from_millis(150), 8000, true, 2, false),
            Some(3400)
        );
        for _ in 0..6 {
            assert_eq!(controller.sample(base, 7000, false, 2, false), None);
        }
        assert_eq!(controller.sample(base, 7000, false, 2, false), Some(3740));
        for _ in 0..100 {
            if let Some(rate) = controller.sample(base, 30000, false, 2, false) {
                assert!(rate <= 12000);
            }
        }
        assert_eq!(controller.current, 12000);
    }

    #[test]
    fn path_changes_and_idle_sources_do_not_trigger_a_rate_collapse() {
        let mut controller = Controller::new(100, Duration::from_millis(1));
        controller.reset_path(Duration::from_millis(200));
        assert_eq!(
            controller.sample(Duration::from_millis(200), 100, false, 1, true),
            None
        );
        assert_eq!(
            controller.sample(Duration::from_secs(1), 0, true, 0, true),
            None
        );
        assert_eq!(controller.current, 100);
        let mut controller = Controller::new(12000, Duration::ZERO);
        assert_eq!(
            controller.sample(Duration::from_millis(200), 12000, false, 1, false),
            None
        );
    }

    #[test]
    fn draining_queues_do_not_trigger_repeated_quality_cuts() {
        let mut controller = Controller::new(12000, Duration::from_millis(10));
        assert_eq!(
            controller.sample(Duration::from_millis(350), 8000, false, 1, false),
            Some(6000)
        );
        for rtt in [280, 230, 180] {
            assert_eq!(
                controller.sample(Duration::from_millis(rtt), 7000, false, 1, false),
                None
            );
        }
        assert_eq!(controller.current, 6000);
    }

    #[test]
    fn isolated_wifi_rtt_blip_does_not_oscillate_and_recovery_snaps_to_max() {
        let mut controller = Controller::new(12000, Duration::from_millis(3));
        // Single 35 ms Wi-Fi beacon/power-save blip with no backpressure must NOT cut bitrate.
        assert_eq!(
            controller.sample(Duration::from_millis(35), 12000, false, 1, true),
            None
        );
        // Next tick back at 3 ms resets blip counter.
        assert_eq!(
            controller.sample(Duration::from_millis(3), 12000, false, 1, true),
            None
        );
        assert_eq!(controller.current, 12000);

        // Two consecutive sustained inflated ticks DO cut bitrate cleanly.
        assert_eq!(
            controller.sample(Duration::from_millis(40), 12000, false, 1, true),
            None
        );
        assert_eq!(
            controller.sample(Duration::from_millis(45), 12000, false, 1, true),
            Some(9000)
        );
        // Recovery from 9000 -> 9900 -> 10890 -> 12000 (snaps directly instead of 11979 -> 12000).
        let mut steps = Vec::new();
        for _ in 0..30 {
            if let Some(rate) = controller.sample(Duration::from_millis(3), 12000, false, 1, true) {
                steps.push(rate);
            }
        }
        assert_eq!(steps, vec![9900, 10890, 12000]);

        // App-limited idle stream (static screen skipping frames -> low transmitted_kbps)
        // must not collapse bitrate on unrelated RTT spikes without backpressure.
        assert_eq!(
            controller.sample(Duration::from_millis(200), 150, false, 1, true),
            None
        );
        assert_eq!(
            controller.sample(Duration::from_millis(220), 150, false, 1, true),
            None
        );
        assert_eq!(controller.current, 12000);
    }

    #[test]
    fn auto_quality_steps_down_on_gpu_overload_and_upgrades_on_headroom() {
        let mut aq = AutoQuality::new(
            true,
            true,
            EncodeQuality::Balanced,
            50_000,
            0,
            false,
            Duration::from_millis(5),
        );
        let budget = 1000.0 / 60.0; // 16.67 ms
        let base = LoadSample {
            rtt: Duration::from_millis(5),
            transmitted_kbps: 50_000,
            backpressure: false,
            recovery_requests: 0,
            encode_p95_ms: 15.0, // 90% of budget -> sustained overload
            frame_budget_ms: budget,
            producer_drops: 0,
            expired_frames: 0,
            tracks: 1,
            audio: false,
            supports_intra_refresh: true,
            ..Default::default()
        };
        // First overloaded tick waits for confirmation (hysteresis); second steps down Balanced -> Fast.
        assert_eq!(aq.sample(base), None);
        let u = aq.sample(base).expect("expected downgrade to Fast");
        assert_eq!(u.state.tier, EncodeQuality::Fast);
        assert!(u.reconfigure_encoder);

        // Plenty of headroom (< 52% budget): respects 12-second cooldown + 6 quiet seconds before upgrading.
        let cool = LoadSample {
            encode_p95_ms: 6.5, // 39% of budget
            ..base
        };
        for _ in 0..17 {
            assert_eq!(aq.sample(cool), None);
        }
        let u = aq.sample(cool).expect("expected upgrade Fast -> Balanced");
        assert_eq!(u.state.tier, EncodeQuality::Balanced);
        assert!(u.reconfigure_encoder);

        // Continued strong headroom promotes Balanced -> High after cooldown + 6 ticks.
        for _ in 0..15 {
            assert_eq!(aq.sample(cool), None);
        }
        let u = aq.sample(cool).expect("expected upgrade Balanced -> High");
        assert_eq!(u.state.tier, EncodeQuality::High);
        assert!(u.reconfigure_encoder);

        // A sudden producer drop steps immediately High -> Balanced.
        for _ in 0..3 {
            let _ = aq.sample(cool);
        }
        let drop_sample = LoadSample {
            producer_drops: 2,
            ..cool
        };
        let u = aq.sample(drop_sample).expect("expected drop downgrade High -> Balanced");
        assert_eq!(u.state.tier, EncodeQuality::Balanced);
        assert!(u.reconfigure_encoder);
    }

    #[test]
    fn auto_quality_ramps_fec_and_wan_intra_refresh_without_unnecessary_reconfigures() {
        let mut aq = AutoQuality::new(
            true,
            true,
            EncodeQuality::Balanced,
            30_000,
            0,
            false,
            Duration::from_millis(20),
        );
        let lossy = LoadSample {
            rtt: Duration::from_millis(20),
            transmitted_kbps: 30_000,
            backpressure: false,
            recovery_requests: 1,
            encode_p95_ms: 9.5,
            frame_budget_ms: 16.67,
            producer_drops: 0,
            expired_frames: 0,
            tracks: 1,
            audio: false,
            supports_intra_refresh: true,
            ..Default::default()
        };
        // First loss tick: ramps FEC 0% -> 10% with NO encoder reconfigure!
        let u1 = aq.sample(lossy).expect("expected FEC ramp to 10%");
        assert_eq!(u1.state.fec, 10);
        assert!(!u1.reconfigure_encoder);

        // Second consecutive WAN loss tick: ramps FEC 10% -> 20% AND enables intra-refresh!
        let u2 = aq.sample(lossy).expect("expected FEC 20% + intra-refresh");
        assert_eq!(u2.state.fec, 20);
        assert!(u2.state.intra_refresh);
        assert!(u2.reconfigure_encoder);

        // 15 clean seconds: steps FEC back down 20% -> 10% without encoder reconfigure.
        let clean = LoadSample {
            recovery_requests: 0,
            ..lossy
        };
        for _ in 0..14 {
            assert_eq!(aq.sample(clean), None);
        }
        let u3 = aq.sample(clean).expect("expected FEC step-down 20% -> 10%");
        assert_eq!(u3.state.fec, 10);
        assert!(!u3.reconfigure_encoder);

        // 15 more clean seconds: steps FEC 10% -> 0% cleanly.
        for _ in 0..14 {
            assert_eq!(aq.sample(clean), None);
        }
        let u4 = aq.sample(clean).expect("expected FEC step-down 10% -> 0%");
        assert_eq!(u4.state.fec, 0);
        assert!(!u4.reconfigure_encoder);
    }

    #[test]
    fn initial_auto_tier_uses_fast_for_high_res_cpu_and_balanced_for_gpu() {
        assert_eq!(
            initial_auto_tier(1920, 1080, 60, "libx264"),
            EncodeQuality::Fast
        );
        assert_eq!(
            initial_auto_tier(3840, 2160, 60, "hevc_nvenc"),
            EncodeQuality::Balanced
        );
        assert_eq!(
            initial_auto_tier(3840, 2160, 60, "h264_vaapi"),
            EncodeQuality::Balanced
        );
    }

    #[test]
    fn auto_quality_backs_off_upgrade_probes_when_higher_tier_overloads() {
        let mut aq = AutoQuality::new(
            true,
            true,
            EncodeQuality::Balanced,
            40_000,
            0,
            false,
            Duration::from_millis(2),
        );
        let easy_balanced = LoadSample {
            rtt: Duration::from_millis(2),
            transmitted_kbps: 40_000,
            backpressure: false,
            recovery_requests: 0,
            encode_p95_ms: 6.0,
            frame_budget_ms: 16.67,
            producer_drops: 0,
            expired_frames: 0,
            tracks: 1,
            audio: false,
            supports_intra_refresh: true,
            ..Default::default()
        };
        let overloaded_high = LoadSample {
            encode_p95_ms: 19.0,
            ..easy_balanced
        };
        // 6 quiet ticks at Balanced -> upgrades to High.
        let mut upgraded = None;
        for _ in 0..6 {
            upgraded = aq.sample(easy_balanced);
        }
        assert_eq!(upgraded.unwrap().state.tier, EncodeQuality::High);
        // Immediate overload on High (within cooldown window -> after 3 ticks) steps back down to Balanced.
        let mut downgraded = None;
        for _ in 0..4 {
            if let Some(u) = aq.sample(overloaded_high) {
                downgraded = Some(u);
                break;
            }
        }
        assert_eq!(downgraded.unwrap().state.tier, EncodeQuality::Balanced);
        // Exponential backoff prevents flapping back to High after just 18 ticks (needs 30 cooldown + 6 headroom).
        for _ in 0..25 {
            assert_eq!(aq.sample(easy_balanced), None);
        }
    }

    #[test]
    fn resolution_bitrate_ceiling_matches_moonlight_sunshine_curve() {
        assert_eq!(resolution_bitrate_ceiling(640, 360, 60, false), 2_000);
        assert_eq!(resolution_bitrate_ceiling(1280, 720, 60, false), 10_000);
        assert_eq!(resolution_bitrate_ceiling(1920, 1080, 60, false), 20_000);
        assert_eq!(resolution_bitrate_ceiling(2560, 1440, 60, false), 40_000);
        assert_eq!(resolution_bitrate_ceiling(3840, 2160, 60, false), 80_000);
        assert_eq!(resolution_bitrate_ceiling(3840, 2160, 30, false), 40_000);
        // Sub-linear FPS scaling above 60 Hz (sqrt(120/60) * 80M ≈ 113M).
        assert_eq!(resolution_bitrate_ceiling(3840, 2160, 120, false), 113_000);
        // Dual-4K layout clamps at the 4K ceiling per track.
        assert_eq!(resolution_bitrate_ceiling(7680, 2160, 60, false), 80_000);
        // YUV 4:4:4 doubles the ceiling.
        assert_eq!(resolution_bitrate_ceiling(1920, 1080, 60, true), 40_000);
        assert_eq!(resolution_bitrate_ceiling(3840, 2160, 60, true), 160_000);
    }

    #[test]
    fn auto_bitrate_ceiling_grows_only_under_demand_and_clamps_on_resolution_shrink() {
        let mut aq = AutoQuality::new_with_ceiling(
            true,
            true,
            EncodeQuality::High,
            12_000,
            80_000,
            0,
            false,
            Duration::from_millis(5),
        );
        // Idle desktop (low throughput, crisp QP): NEVER climbs blindly over a slow/idle link.
        let idle = LoadSample {
            rtt: Duration::from_millis(5),
            transmitted_kbps: 500,
            encode_p95_ms: 8.0,
            frame_budget_ms: 16.67,
            qp_p95: 18.0,
            tracks: 1,
            supports_live_bitrate: true,
            max_bitrate_kbps: Some(80_000),
            ..Default::default()
        };
        for _ in 0..30 {
            assert_eq!(aq.sample(idle), None);
        }

        // Dense 4K terminal switching pushes QP >= 24 on clean 5 ms LAN -> climbs smoothly
        // via live bitrate updates (12k -> 15k -> 18.75k -> ... -> 80k).
        let busy = LoadSample {
            qp_p95: 32.0,
            ..idle
        };
        let mut rates = Vec::new();
        for _ in 0..60 {
            if let Some(u) = aq.sample(busy) {
                rates.push(u.state.bitrate_kbps);
            }
        }
        assert_eq!(rates.first().copied(), Some(15_000));
        assert_eq!(rates.last().copied(), Some(80_000));
        assert!(rates.windows(2).all(|w| w[1] > w[0]));

        // Switching from a 4K monitor to a 720p window shrinks ceiling -> clamps immediately.
        let small = LoadSample {
            max_bitrate_kbps: Some(10_000),
            ..idle
        };
        let clamped = aq.sample(small).expect("expected immediate clamp to 10 Mbps");
        assert_eq!(clamped.state.bitrate_kbps, 10_000);
    }

    #[test]
    fn non_live_bitrate_encoders_use_coarse_growth_steps() {
        let mut ctrl = Controller::new_with_ceiling(12_000, 80_000, Duration::from_millis(4));
        let mut updates = Vec::new();
        for _ in 0..60 {
            if let Some(rate) =
                ctrl.sample_with_demand(Duration::from_millis(4), 10_000, false, 1, false, 32.0, false)
            {
                updates.push(rate);
            }
        }
        // Coarse +50% steps every 10s keep VAAPI/QSV encoder recreations minimal (<= 5 steps).
        assert!(updates.len() <= 5, "too many recreates: {updates:?}");
        assert_eq!(updates.last().copied(), Some(80_000));
    }
}
