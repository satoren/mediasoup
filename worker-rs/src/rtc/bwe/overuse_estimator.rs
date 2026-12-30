//! Estimation of how much the delay between groups of received packets grows.

use super::types::BandwidthUsage;
use std::collections::VecDeque;

/// Number of send deltas among which the lowest one is taken.
const MIN_FRAME_PERIOD_HISTORY_LEN: usize = 60;
const MAX_NUM_DELTAS: i64 = 1000;
/// Residuals over this number of standard deviations are not noise.
const MAX_RESIDUAL_DEVIATIONS: f64 = 3.0;
/// Weight of each sample in the noise, being the second one for once there are enough samples.
const NOISE_ALPHA: f64 = 0.01;
const SETTLED_NOISE_ALPHA: f64 = 0.002;
const SETTLED_NUM_DELTAS: i64 = 10 * 30;
/// Frame rate for which the weights above are.
const NOISE_ALPHA_FRAME_RATE: f64 = 30.0;
const MIN_VAR_NOISE_MS2: f64 = 1.0;

const INITIAL_COVARIANCE: [[f64; 2]; 2] = [[100.0, 0.0], [0.0, 1e-1]];
const PROCESS_NOISE: [f64; 2] = [1e-13, 1e-3];

/// Kalman filter that separates the delay due to bigger groups from the rest, which is the time that
/// packets spend in queues.
#[derive(Debug, Clone)]
pub(crate) struct OveruseEstimator {
    num_deltas: i64,
    slope_ms_per_byte: f64,
    offset_ms: f64,
    previous_offset_ms: f64,
    /// Of the slope and the offset.
    covariance: [[f64; 2]; 2],
    avg_noise_ms: f64,
    var_noise_ms2: f64,
    send_delta_history_ms: VecDeque<f64>,
}

impl Default for OveruseEstimator {
    fn default() -> Self {
        Self {
            num_deltas: 0,
            slope_ms_per_byte: 8.0 / 512.0,
            offset_ms: 0.0,
            previous_offset_ms: 0.0,
            covariance: INITIAL_COVARIANCE,
            avg_noise_ms: 0.0,
            var_noise_ms2: 50.0,
            send_delta_history_ms: VecDeque::new(),
        }
    }
}

impl OveruseEstimator {
    /// Feeds the deltas between two consecutive groups along with what the detector says now.
    pub(crate) fn update(
        &mut self,
        arrival_delta_ms: f64,
        send_delta_ms: f64,
        size_delta: i64,
        usage: BandwidthUsage,
    ) {
        let min_frame_period_ms = self.update_min_frame_period(send_delta_ms);
        let size_delta = size_delta as f64;

        self.num_deltas = (self.num_deltas + 1).min(MAX_NUM_DELTAS);

        let mut e = self.covariance;

        e[0][0] += PROCESS_NOISE[0];
        e[1][1] += PROCESS_NOISE[1];

        // Adapt faster if the estimate goes against the detector.
        if (usage == BandwidthUsage::Overusing && self.offset_ms < self.previous_offset_ms)
            || (usage == BandwidthUsage::Underusing && self.offset_ms > self.previous_offset_ms)
        {
            e[1][1] += 10.0 * PROCESS_NOISE[1];
        }

        let h = [size_delta, 1.0];
        let eh = [
            e[0][0] * h[0] + e[0][1] * h[1],
            e[1][0] * h[0] + e[1][1] * h[1],
        ];
        let residual_ms =
            arrival_delta_ms - send_delta_ms - self.slope_ms_per_byte * h[0] - self.offset_ms;

        // While it is over or underused the samples do not show the usual noise.
        if usage == BandwidthUsage::Normal {
            let max_residual_ms = MAX_RESIDUAL_DEVIATIONS * self.var_noise_ms2.sqrt();

            self.update_noise(
                residual_ms.clamp(-max_residual_ms, max_residual_ms),
                min_frame_period_ms,
            );
        }

        let denominator = self.var_noise_ms2 + h[0] * eh[0] + h[1] * eh[1];
        let k = [eh[0] / denominator, eh[1] / denominator];
        let ikh = [
            [1.0 - k[0] * h[0], -k[0] * h[1]],
            [-k[1] * h[0], 1.0 - k[1] * h[1]],
        ];

        self.covariance = [
            [
                e[0][0] * ikh[0][0] + e[1][0] * ikh[0][1],
                e[0][1] * ikh[0][0] + e[1][1] * ikh[0][1],
            ],
            [
                e[0][0] * ikh[1][0] + e[1][0] * ikh[1][1],
                e[0][1] * ikh[1][0] + e[1][1] * ikh[1][1],
            ],
        ];

        // It must be positive semi-definite. Otherwise rounding errors made it useless.
        let e = &self.covariance;

        if !(e[0][0] + e[1][1] >= 0.0
            && e[0][0] * e[1][1] - e[0][1] * e[1][0] >= 0.0
            && e[0][0] >= 0.0)
        {
            self.covariance = INITIAL_COVARIANCE;
        }

        self.slope_ms_per_byte += k[0] * residual_ms;
        self.previous_offset_ms = self.offset_ms;
        self.offset_ms += k[1] * residual_ms;
    }

    /// Growth of the delay between the last groups that is not due to their size.
    pub(crate) fn offset_ms(&self) -> f64 {
        self.offset_ms
    }

    /// Number of samples in which the offset is based.
    pub(crate) fn num_deltas(&self) -> i64 {
        self.num_deltas
    }

    fn update_min_frame_period(&mut self, send_delta_ms: f64) -> f64 {
        if self.send_delta_history_ms.len() >= MIN_FRAME_PERIOD_HISTORY_LEN {
            self.send_delta_history_ms.pop_front();
        }

        self.send_delta_history_ms.push_back(send_delta_ms);

        self.send_delta_history_ms
            .iter()
            .copied()
            .fold(send_delta_ms, f64::min)
    }

    fn update_noise(&mut self, residual_ms: f64, min_frame_period_ms: f64) {
        let alpha = if self.num_deltas > SETTLED_NUM_DELTAS {
            SETTLED_NOISE_ALPHA
        } else {
            NOISE_ALPHA
        };
        let beta = (1.0 - alpha).powf(min_frame_period_ms * NOISE_ALPHA_FRAME_RATE / 1000.0);

        self.avg_noise_ms = beta * self.avg_noise_ms + (1.0 - beta) * residual_ms;

        let deviation_ms = self.avg_noise_ms - residual_ms;

        self.var_noise_ms2 = (beta * self.var_noise_ms2
            + (1.0 - beta) * deviation_ms * deviation_ms)
            .max(MIN_VAR_NOISE_MS2);
    }
}
