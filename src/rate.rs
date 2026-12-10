use std::time::Duration;

pub struct Controller {
    maximum: u32,
    current: u32,
    baseline: Duration,
    quiet: u32,
    cooldown: u32,
    previous_rtt: Duration,
}

impl Controller {
    pub fn new(maximum: u32, rtt: Duration) -> Self {
        Self {
            maximum,
            current: maximum,
            baseline: rtt,
            quiet: 0,
            cooldown: 0,
            previous_rtt: rtt,
        }
    }

    pub fn reset_path(&mut self, rtt: Duration) {
        self.baseline = rtt;
        self.quiet = 0;
        self.cooldown = 0;
        self.previous_rtt = rtt;
    }

    pub fn sample(
        &mut self,
        rtt: Duration,
        transmitted_kbps: u32,
        backpressure: bool,
        tracks: usize,
        audio: bool,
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
            return None;
        }
        if self.cooldown > 0 {
            self.cooldown -= 1;
            if !backpressure {
                return None;
            }
        }
        let inflation = rtt.saturating_sub(self.baseline);
        let congested = backpressure
            || (!draining && inflation > Duration::from_millis(20).max(self.baseline / 2));
        let next = if congested {
            self.quiet = 0;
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
        } else {
            self.quiet += 1;
            if self.quiet < 5 {
                return None;
            }
            self.quiet = 0;
            self.current
                .saturating_add((self.current / 10).max(100))
                .min(self.maximum)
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
}
