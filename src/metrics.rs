use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, time::Duration};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Timing {
    pub count: u64,
    pub mean_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
}

#[derive(Clone, Default)]
pub struct Samples {
    count: u64,
    total: f64,
    max: f64,
    recent: VecDeque<f64>,
}

impl Samples {
    pub fn record(&mut self, duration: Duration) {
        let ms = duration.as_secs_f64() * 1000.0;
        self.count += 1;
        self.total += ms;
        self.max = self.max.max(ms);
        if self.recent.len() == 4096 {
            self.recent.pop_front();
        }
        self.recent.push_back(ms);
    }
    pub fn summary(&self) -> Timing {
        let mut recent: Vec<_> = self.recent.iter().copied().collect();
        recent.sort_by(f64::total_cmp);
        let percentile = |p: usize| {
            recent
                .get(recent.len().saturating_sub(1) * p / 100)
                .copied()
                .unwrap_or(0.0)
        };
        Timing {
            count: self.count,
            mean_ms: self.total / self.count.max(1) as f64,
            p50_ms: percentile(50),
            p95_ms: percentile(95),
            max_ms: self.max,
        }
    }
    /// Compute the 95th percentile over only the most recent `window` samples so live
    /// CPU/GPU load adaptation reacts within 1-2 seconds instead of averaging old history.
    pub fn recent_p95_ms(&self, window: usize) -> f64 {
        if self.recent.is_empty() || window == 0 {
            return 0.0;
        }
        let start = self.recent.len().saturating_sub(window);
        let mut slice: Vec<f64> = self.recent.iter().skip(start).copied().collect();
        slice.sort_by(f64::total_cmp);
        slice[slice.len().saturating_sub(1) * 95 / 100]
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Distribution {
    pub count: u64,
    pub mean: f64,
    pub p50: f64,
    pub p95: f64,
    pub max: f64,
}

#[derive(Clone, Default)]
pub struct ScalarSamples {
    count: u64,
    total: f64,
    max: f64,
    recent: VecDeque<f64>,
}

impl ScalarSamples {
    pub fn record(&mut self, value: f64) {
        if !value.is_finite() {
            return;
        }
        self.count += 1;
        self.total += value;
        self.max = self.max.max(value);
        if self.recent.len() == 4096 {
            self.recent.pop_front();
        }
        self.recent.push_back(value);
    }

    pub fn summary(&self) -> Distribution {
        let mut recent: Vec<_> = self.recent.iter().copied().collect();
        recent.sort_by(f64::total_cmp);
        let percentile = |p: usize| {
            recent
                .get(recent.len().saturating_sub(1) * p / 100)
                .copied()
                .unwrap_or(0.0)
        };
        Distribution {
            count: self.count,
            mean: self.total / self.count.max(1) as f64,
            p50: percentile(50),
            p95: percentile(95),
            max: self.max,
        }
    }

    pub fn recent_p95(&self, window: usize) -> f64 {
        if self.recent.is_empty() || window == 0 {
            return 0.0;
        }
        let start = self.recent.len().saturating_sub(window);
        let mut slice: Vec<f64> = self.recent.iter().skip(start).copied().collect();
        slice.sort_by(f64::total_cmp);
        slice[slice.len().saturating_sub(1) * 95 / 100]
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostTiming {
    pub source: u64,
    #[serde(default)]
    pub congestion: String,
    #[serde(default)]
    pub fps: u32,
    #[serde(default)]
    pub qp: Option<u8>,
    #[serde(default)]
    pub low_power: bool,
    #[serde(default)]
    pub bitrate_kbps: Option<u32>,
    #[serde(default)]
    pub vbv_kbytes: u32,
    #[serde(default)]
    pub quality: String,
    #[serde(default)]
    pub fec: u8,
    #[serde(default)]
    pub gpu_conversion: bool,
    #[serde(default)]
    pub capture_backend: String,
    #[serde(default)]
    pub keyframes: u64,
    #[serde(default)]
    pub idle_skipped: u64,
    #[serde(default)]
    pub refine_frames: u64,
    #[serde(default)]
    pub frame_bytes: Distribution,
    #[serde(default)]
    pub encoded_qp: Distribution,
    pub capture: Timing,
    pub encode: Timing,
    pub producer_drops: u64,
    pub color_convert: Timing,
    pub hw_upload: Timing,
    #[serde(default)]
    pub hw_import: Timing,
    pub encode_submit: Timing,
    pub encode_receive: Timing,
    #[serde(default)]
    pub capture_to_send: Timing,
    #[serde(default)]
    pub datagram_enqueue: Timing,
    #[serde(default)]
    pub expired_frames: u64,
    #[serde(default)]
    pub send_timeouts: u64,
    #[serde(default)]
    pub dependent_drops: u64,
}
