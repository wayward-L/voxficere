// SPDX-License-Identifier: AGPL-3.0-or-later

//! 音量均衡（volume leveling）：上游 `ptutil/SOS/SosProcess.cpp` 里
//! `applyVolumeLeveling()` 的移植。
//!
//! 它是一套自适应 AGC：用侧链高通后的 RMS 估算响度、用三段一阶低通估算
//! "闷/亮"音色、用 30 秒的 1 秒峰值桶估算余量，再把这些分数折算成增益。
//! 目标是让不同素材听起来一样响，而不是简单压限。
//!
//! 所有内部状态都是 `f32`（上游 `realtype` 就是 `float`），逐行照着 C 写，
//! 连 `fmax`/`fmin` 的先后顺序都不改——顺序一改结果就差 ULP。

const CEILING: f32 = 1.0;
const ATTACK_ALPHA: f32 = 0.10;
const RELEASE_ALPHA_FAST: f32 = 0.05;
const RELEASE_ALPHA_SLOW: f32 = 0.02;
const RELEASE_GAP_THRESHOLD: f32 = 0.15;
const PREDICTION_STRENGTH: f32 = 0.35;
const PREDICTION_CLAMP: f32 = 0.15;
const PREDICTION_MISS_RATIO: f32 = 0.35;
const SIDECHAIN_HPF_HZ: f32 = 120.0;
const TONE_LOW_HZ: f32 = 180.0;
const TONE_BODY_HZ: f32 = 1200.0;
const TONE_PRESENCE_HZ: f32 = 4500.0;
const MIN_RATIO_PER_BUFFER: f32 = 0.891_250_94;
const TONALITY_DB_RANGE: f32 = 7.0;
const TONALITY_SMOOTHING: f32 = 0.08;
const MUFFLED_TARGET_BOOST: f32 = 0.12;
const CLEAR_TARGET_REDUCTION: f32 = 0.18;
const CLEAR_CEILING_REDUCTION: f32 = 0.08;
const HEADROOM_TIME_SECONDS: f32 = 60.0;
const HEADROOM_TARGET_BOOST: f32 = 0.08;
const HEADROOM_TARGET_REDUCTION: f32 = 0.14;
const HEADROOM_COMFORT_THRESHOLD: f32 = 0.18;
const HEADROOM_NEAR_CEILING_THRESHOLD: f32 = 0.985;
const HEADROOM_HIT_THRESHOLD: f32 = 0.002;
const VERY_QUIET_RMS_THRESHOLD: f32 = 0.035;
const QUIET_AUDIBLE_PEAK_THRESHOLD: f32 = 0.0035;
const QUIET_FULL_BOOST_PEAK: f32 = 0.02;
const QUIET_MAX_GAIN: f32 = 10.0;
const QUIET_RELEASE_ALPHA: f32 = 0.18;
const QUIET_ACTIVATION_SECONDS: f32 = 10.0;
const QUIET_ACTIVATION_RAMP_SECONDS: f32 = 2.0;
const QUIET_FLOOR_RELEASE_RMS_THRESHOLD: f32 = 0.06;
const QUIET_FLOOR_RELEASE_ALPHA: f32 = 0.02;
const QUIET_FLOOR_SILENCE_DECAY_ALPHA: f32 = 0.08;
const QUIET_PEAK_BUCKET_SECONDS: f32 = 1.0;
const QUIET_PEAK_TARGET_RATIO: f32 = 0.98;
const QUIET_PEAK_FLOOR_RAISE_TIME_SECONDS: f32 = 6.0;
use std::f32::consts::PI;
const MAX_CHANNELS: usize = 8;
const POWER_HISTORY_SIZE: usize = 6;
const PEAK_WINDOW_SIZE: usize = 30;

/// 音量均衡器状态。字段与上游 `sosHdlType` 的 `volume_leveling_*` 一一对应。
#[derive(Debug, Clone)]
pub struct VolumeLeveling {
    target_rms: f32,
    gain: f32,
    power_history: [f32; POWER_HISTORY_SIZE],
    power_sum: f32,
    power_index: usize,
    power_count: usize,
    previous_average_rms: f32,
    previous_predicted_rms: f32,
    alpha_sample_rate: f32,
    sc_hpf_alpha: f32,
    tone_low_alpha: f32,
    tone_body_alpha: f32,
    tone_presence_alpha: f32,
    sc_prev_in: [f32; MAX_CHANNELS],
    sc_prev_out: [f32; MAX_CHANNELS],
    tone_lp_state: [[f32; 3]; MAX_CHANNELS],
    tonality_score: f32,
    headroom_score: f32,
    quiet_duration_seconds: f32,
    quiet_gain_floor: f32,
    quiet_peak_history: [f32; PEAK_WINDOW_SIZE],
    quiet_peak_bucket_max: f32,
    quiet_peak_bucket_seconds: f32,
    quiet_peak_history_index: usize,
    quiet_peak_history_count: usize,
}

impl Default for VolumeLeveling {
    fn default() -> Self {
        Self {
            target_rms: 0.0,
            gain: 1.0,
            power_history: [0.0; POWER_HISTORY_SIZE],
            power_sum: 0.0,
            power_index: 0,
            power_count: 0,
            previous_average_rms: 0.0,
            previous_predicted_rms: 0.0,
            alpha_sample_rate: 0.0,
            sc_hpf_alpha: 0.0,
            tone_low_alpha: 0.0,
            tone_body_alpha: 0.0,
            tone_presence_alpha: 0.0,
            sc_prev_in: [0.0; MAX_CHANNELS],
            sc_prev_out: [0.0; MAX_CHANNELS],
            tone_lp_state: [[0.0; 3]; MAX_CHANNELS],
            tonality_score: 0.0,
            headroom_score: 0.0,
            quiet_duration_seconds: 0.0,
            quiet_gain_floor: 1.0,
            quiet_peak_history: [0.0; PEAK_WINDOW_SIZE],
            quiet_peak_bucket_max: 0.0,
            quiet_peak_bucket_seconds: 0.0,
            quiet_peak_history_index: 0,
            quiet_peak_history_count: 0,
        }
    }
}

impl VolumeLeveling {
    /// 新建一个关闭状态的实例（`target_rms = 0`，处理时原样返回）。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置目标 RMS。`<= 0` 表示关闭，并把全部历史状态复位。
    pub fn set_target_rms(&mut self, target_rms: f32) {
        if !target_rms.is_finite() || target_rms <= 0.0 {
            *self = Self::default();
            return;
        }
        self.target_rms = target_rms;
    }

    /// 当前增益（调试/显示用）。
    #[must_use]
    pub fn gain(&self) -> f32 {
        self.gain
    }

    /// 就地处理交错采样。`frames` 与 `channels` 必须与 `buffer` 长度一致。
    pub fn process(
        &mut self,
        buffer: &mut [f32],
        frames: usize,
        channels: usize,
        sample_rate: f32,
    ) {
        if self.target_rms <= 0.0 || frames == 0 || channels == 0 || channels > MAX_CHANNELS {
            self.gain = 1.0;
            return;
        }
        if buffer.len() < frames * channels {
            return;
        }

        let analyzed_channels = channels;
        let effective_sample_rate = if sample_rate > 1000.0 {
            sample_rate
        } else {
            48_000.0
        };
        self.update_coefficients(effective_sample_rate);

        let mut sum_squares = 0.0f32;
        let mut peak = 0.0f32;
        let mut low_energy = 0.0f32;
        let mut body_energy = 0.0f32;
        let mut presence_energy = 0.0f32;
        let mut air_energy = 0.0f32;

        let mut index = 0usize;
        for _sample in 0..frames {
            for channel in 0..channels {
                let value = buffer[index + channel];
                let sc_prev_in = self.sc_prev_in[channel];
                let sc_prev_out = self.sc_prev_out[channel];
                let sc_value = self.sc_hpf_alpha * (sc_prev_out + value - sc_prev_in);
                self.sc_prev_in[channel] = value;
                self.sc_prev_out[channel] = sc_value;

                sum_squares += sc_value * sc_value;

                let abs_value = sc_value.abs();
                if abs_value > peak {
                    peak = abs_value;
                }

                let state = &mut self.tone_lp_state[channel];
                state[0] += self.tone_low_alpha * (value - state[0]);
                state[1] += self.tone_body_alpha * (value - state[1]);
                state[2] += self.tone_presence_alpha * (value - state[2]);

                let low_band = state[0];
                let body_band = state[1] - state[0];
                let presence_band = state[2] - state[1];
                let air_band = value - state[2];

                low_energy += low_band * low_band;
                body_energy += body_band * body_band;
                presence_energy += presence_band * presence_band;
                air_energy += air_band * air_band;
            }
            index += channels;
        }

        let current_power = sum_squares / (frames * analyzed_channels) as f32;
        let current_rms = current_power.sqrt();
        let gain_start = self.gain;
        let mut gain_end = gain_start;

        let headroom_reduce_score = self.headroom_score.max(0.0);
        let headroom_boost_score = (-self.headroom_score).max(0.0);
        let mut quiet_gain_floor = self.quiet_gain_floor.max(1.0);
        let quiet_duration_before = self.quiet_duration_seconds;

        let tonality_ratio = (presence_energy + air_energy * 0.75 + 1e-12)
            / (body_energy * 1.15 + low_energy * 0.85 + 1e-12);
        // 上游是 `(realtype)(10.0f * log10((double)ratio))`：log10 走 double，再落回 float。
        let tonality_db = (10.0_f64 * f64::from(tonality_ratio).log10()) as f32;
        let target_tonality_score = clamp_real(tonality_db / TONALITY_DB_RANGE, -1.0, 1.0);
        self.tonality_score = self.tonality_score * (1.0 - TONALITY_SMOOTHING)
            + target_tonality_score * TONALITY_SMOOTHING;

        let clear_score = self.tonality_score.max(0.0);
        let muffled_score = (-self.tonality_score).max(0.0);
        let buffer_duration_seconds = frames as f32 / effective_sample_rate;

        let tonal_upward_authority = clamp_real(
            1.0 - headroom_reduce_score * 1.5 + headroom_boost_score * 0.25,
            0.0,
            1.0,
        );
        let tonal_downward_authority = clamp_real(0.35 + tonal_upward_authority * 0.65, 0.35, 1.0);
        let guarded_muffled_score = muffled_score * tonal_upward_authority;
        let guarded_clear_score = clear_score * tonal_downward_authority;

        let effective_target_rms = self.target_rms
            * (1.0 + guarded_muffled_score * MUFFLED_TARGET_BOOST
                - guarded_clear_score * CLEAR_TARGET_REDUCTION
                + headroom_boost_score * HEADROOM_TARGET_BOOST
                - headroom_reduce_score * HEADROOM_TARGET_REDUCTION);
        let effective_ceiling = clamp_real(
            CEILING * (1.0 - guarded_clear_score * CLEAR_CEILING_REDUCTION),
            0.92,
            CEILING,
        );
        let mut max_gain_cap = (effective_target_rms / 0.125).max(quiet_gain_floor);

        // 6 个 buffer 的功率滑动平均。
        if self.power_count == POWER_HISTORY_SIZE {
            self.power_sum -= self.power_history[self.power_index];
        } else {
            self.power_count += 1;
        }
        self.power_history[self.power_index] = current_power;
        self.power_sum += current_power;
        self.power_index = (self.power_index + 1) % POWER_HISTORY_SIZE;

        let mut averaged_rms = current_rms;
        if self.power_count > 0 {
            averaged_rms = (self.power_sum / self.power_count as f32).sqrt();
        }

        let mut predicted_rms = averaged_rms;
        let mut prediction_missed = false;
        if self.previous_average_rms > 1e-6 {
            let previous_average_rms = self.previous_average_rms;
            let previous_predicted_rms = self.previous_predicted_rms;
            let predicted_delta = previous_predicted_rms - previous_average_rms;
            let actual_delta = averaged_rms - previous_average_rms;
            let miss_threshold = (previous_average_rms * 0.01).max(1e-5);

            if predicted_delta.abs() > miss_threshold {
                let wrong_direction = predicted_delta * actual_delta < 0.0;
                let overshot = actual_delta.abs() < predicted_delta.abs() * PREDICTION_MISS_RATIO;
                if wrong_direction || overshot {
                    prediction_missed = true;
                }
            }
        }

        if self.previous_average_rms > 1e-6 {
            let gradient = averaged_rms - self.previous_average_rms;
            predicted_rms += gradient * PREDICTION_STRENGTH;

            let min_predicted_rms = averaged_rms * (1.0 - PREDICTION_CLAMP);
            let max_predicted_rms = averaged_rms * (1.0 + PREDICTION_CLAMP);
            predicted_rms = clamp_real(predicted_rms, min_predicted_rms, max_predicted_rms);
        }

        if prediction_missed {
            predicted_rms = averaged_rms;
        }

        predicted_rms = predicted_rms.max(1e-6);
        self.previous_average_rms = averaged_rms;
        self.previous_predicted_rms = predicted_rms;

        if current_rms > 1e-6 {
            let quiet_activation_score = clamp_real(
                (self.quiet_duration_seconds - QUIET_ACTIVATION_SECONDS)
                    / QUIET_ACTIVATION_RAMP_SECONDS,
                0.0,
                1.0,
            );
            let quiet_rms_score = clamp_real(
                (VERY_QUIET_RMS_THRESHOLD - predicted_rms) / VERY_QUIET_RMS_THRESHOLD,
                0.0,
                1.0,
            );
            let audible_peak_score = clamp_real(
                (peak - QUIET_AUDIBLE_PEAK_THRESHOLD)
                    / (QUIET_FULL_BOOST_PEAK - QUIET_AUDIBLE_PEAK_THRESHOLD),
                0.0,
                1.0,
            );
            let quiet_detected_score = quiet_rms_score * audible_peak_score;
            let quiet_boost_score = quiet_detected_score * quiet_activation_score;
            if quiet_boost_score > 0.0 {
                let quiet_gain_cap = max_gain_cap.max(QUIET_MAX_GAIN);
                max_gain_cap += (quiet_gain_cap - max_gain_cap) * quiet_boost_score;
            }

            let mut desired_gain = effective_target_rms / predicted_rms;
            desired_gain = desired_gain.min(max_gain_cap);
            desired_gain = desired_gain.max(quiet_gain_floor);

            let mut alpha = ATTACK_ALPHA;
            if desired_gain >= self.gain {
                let release_gap = desired_gain - self.gain;
                let release_gap_ratio = release_gap / self.gain.max(1e-6);
                alpha = if release_gap_ratio > RELEASE_GAP_THRESHOLD {
                    RELEASE_ALPHA_SLOW
                } else {
                    RELEASE_ALPHA_FAST
                };

                alpha *= clamp_real(
                    1.0 + guarded_muffled_score * 0.20 - guarded_clear_score * 0.35,
                    0.55,
                    1.20,
                );
                alpha = alpha.max(QUIET_RELEASE_ALPHA * quiet_boost_score);
            }
            gain_end = self.gain * (1.0 - alpha) + desired_gain * alpha;
        }

        // 单 buffer 内不许掉太多，否则会有"被压扁"的声音。
        if gain_end < gain_start {
            let min_allowed_gain_end = gain_start * MIN_RATIO_PER_BUFFER;
            if gain_end < min_allowed_gain_end {
                gain_end = min_allowed_gain_end;
            }
        }

        let mut gain_start = gain_start;
        if peak > 1e-6 {
            let peak_safe_gain = effective_ceiling / peak;
            if gain_end > peak_safe_gain {
                gain_end = peak_safe_gain;
            }
            if gain_start > peak_safe_gain {
                gain_start = peak_safe_gain;
            }
        }

        gain_start = clamp_real(gain_start, 0.0, max_gain_cap);
        gain_end = clamp_real(gain_end, 0.0, max_gain_cap);
        self.gain = gain_end;

        let mut post_gain_sum_squares = 0.0f32;
        let mut post_gain_peak_abs = 0.0f32;
        let mut ceiling_hit_count = 0usize;
        let mut index = 0usize;
        for sample in 0..frames {
            let t = sample as f32 / frames as f32;
            let gain = gain_start + t * (gain_end - gain_start);

            for channel in 0..channels {
                let value = &mut buffer[index + channel];
                *value *= gain;
                let post_gain_abs = value.abs();
                post_gain_sum_squares += *value * *value;
                if post_gain_abs > post_gain_peak_abs {
                    post_gain_peak_abs = post_gain_abs;
                }
                if post_gain_abs >= effective_ceiling * HEADROOM_NEAR_CEILING_THRESHOLD {
                    ceiling_hit_count += 1;
                }

                if *value > effective_ceiling {
                    *value = effective_ceiling;
                } else if *value < -effective_ceiling {
                    *value = -effective_ceiling;
                }
            }

            index += channels;
        }

        let post_gain_rms = (post_gain_sum_squares / (frames * analyzed_channels) as f32).sqrt();
        self.update_quiet_peak_window(post_gain_peak_abs, buffer_duration_seconds);
        let rolling_peak_max = self.quiet_peak_window_max();

        let post_gain_still_quiet =
            peak > QUIET_AUDIBLE_PEAK_THRESHOLD && post_gain_rms < VERY_QUIET_RMS_THRESHOLD;
        if post_gain_still_quiet {
            self.quiet_duration_seconds += buffer_duration_seconds;
        } else {
            self.quiet_duration_seconds = 0.0;
        }

        let quiet_boost_had_authority = quiet_duration_before >= QUIET_ACTIVATION_SECONDS
            && gain_end > effective_target_rms / 0.125;
        if quiet_boost_had_authority && gain_end > quiet_gain_floor {
            quiet_gain_floor = gain_end;
        }

        let quiet_peak_window_ready = self.quiet_peak_history_count == PEAK_WINDOW_SIZE;
        let quiet_floor_is_active =
            quiet_duration_before >= QUIET_ACTIVATION_SECONDS || quiet_gain_floor > 1.0;
        let quiet_peak_target = effective_ceiling * QUIET_PEAK_TARGET_RATIO;
        let sustained_headroom_available = rolling_peak_max > QUIET_AUDIBLE_PEAK_THRESHOLD
            && rolling_peak_max < quiet_peak_target
            && headroom_reduce_score < 0.25;
        if quiet_peak_window_ready && quiet_floor_is_active && sustained_headroom_available {
            let mut desired_quiet_floor =
                quiet_gain_floor * (quiet_peak_target / rolling_peak_max.max(1e-6));
            desired_quiet_floor = clamp_real(desired_quiet_floor, quiet_gain_floor, QUIET_MAX_GAIN);

            let quiet_floor_raise_alpha = clamp_real(
                buffer_duration_seconds / QUIET_PEAK_FLOOR_RAISE_TIME_SECONDS,
                0.0005,
                0.05,
            );
            quiet_gain_floor = quiet_gain_floor * (1.0 - quiet_floor_raise_alpha)
                + desired_quiet_floor * quiet_floor_raise_alpha;
        }

        if peak <= QUIET_AUDIBLE_PEAK_THRESHOLD {
            quiet_gain_floor += (1.0 - quiet_gain_floor) * QUIET_FLOOR_SILENCE_DECAY_ALPHA;
        } else if post_gain_rms > QUIET_FLOOR_RELEASE_RMS_THRESHOLD {
            quiet_gain_floor += (1.0 - quiet_gain_floor) * QUIET_FLOOR_RELEASE_ALPHA;
        }

        if quiet_gain_floor < 1.0001 {
            quiet_gain_floor = 1.0;
        }
        self.quiet_gain_floor = quiet_gain_floor;

        let ceiling_hit_ratio = ceiling_hit_count as f32 / (frames * analyzed_channels) as f32;
        let headroom_ratio = clamp_real(
            (effective_ceiling - post_gain_peak_abs) / effective_ceiling,
            0.0,
            1.0,
        );
        let mut target_headroom_score = 0.0f32;

        if ceiling_hit_ratio > HEADROOM_HIT_THRESHOLD {
            target_headroom_score = clamp_real(ceiling_hit_ratio / 0.02, 0.0, 1.0);
        } else if post_gain_peak_abs >= effective_ceiling * HEADROOM_NEAR_CEILING_THRESHOLD {
            target_headroom_score = clamp_real(
                (post_gain_peak_abs / effective_ceiling - HEADROOM_NEAR_CEILING_THRESHOLD)
                    / (1.0 - HEADROOM_NEAR_CEILING_THRESHOLD),
                0.0,
                1.0,
            );
        } else if headroom_ratio > HEADROOM_COMFORT_THRESHOLD {
            target_headroom_score = -clamp_real(
                (headroom_ratio - HEADROOM_COMFORT_THRESHOLD) / 0.25,
                0.0,
                1.0,
            );
        }

        let headroom_alpha = clamp_real(
            buffer_duration_seconds / HEADROOM_TIME_SECONDS,
            0.0005,
            0.05,
        );
        self.headroom_score =
            self.headroom_score * (1.0 - headroom_alpha) + target_headroom_score * headroom_alpha;
    }

    fn update_coefficients(&mut self, sample_rate: f32) {
        if self.alpha_sample_rate == sample_rate {
            return;
        }

        let dt = 1.0 / sample_rate;
        let rc = 1.0 / (2.0 * PI * SIDECHAIN_HPF_HZ);
        self.sc_hpf_alpha = rc / (rc + dt);
        self.tone_low_alpha = one_pole_alpha(TONE_LOW_HZ, sample_rate);
        self.tone_body_alpha = one_pole_alpha(TONE_BODY_HZ, sample_rate);
        self.tone_presence_alpha = one_pole_alpha(TONE_PRESENCE_HZ, sample_rate);
        self.alpha_sample_rate = sample_rate;
    }

    fn update_quiet_peak_window(&mut self, post_gain_peak_abs: f32, buffer_duration_seconds: f32) {
        self.quiet_peak_bucket_max = self.quiet_peak_bucket_max.max(post_gain_peak_abs);
        self.quiet_peak_bucket_seconds += buffer_duration_seconds;

        while self.quiet_peak_bucket_seconds >= QUIET_PEAK_BUCKET_SECONDS {
            self.quiet_peak_history[self.quiet_peak_history_index] = self.quiet_peak_bucket_max;

            self.quiet_peak_history_index = (self.quiet_peak_history_index + 1) % PEAK_WINDOW_SIZE;

            if self.quiet_peak_history_count < PEAK_WINDOW_SIZE {
                self.quiet_peak_history_count += 1;
            }

            self.quiet_peak_bucket_seconds -= QUIET_PEAK_BUCKET_SECONDS;
            self.quiet_peak_bucket_max = 0.0;
        }
    }

    fn quiet_peak_window_max(&self) -> f32 {
        let mut rolling_peak_max = self.quiet_peak_bucket_max;
        for index in 0..self.quiet_peak_history_count {
            rolling_peak_max = rolling_peak_max.max(self.quiet_peak_history[index]);
        }
        rolling_peak_max
    }
}

fn clamp_real(value: f32, min_value: f32, max_value: f32) -> f32 {
    value.max(min_value).min(max_value)
}

fn one_pole_alpha(cutoff_hz: f32, sample_rate: f32) -> f32 {
    let dt = 1.0 / sample_rate;
    let rc = 1.0 / (2.0 * PI * cutoff_hz);
    dt / (rc + dt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_leveling_is_transparent() {
        let mut leveling = VolumeLeveling::new();
        let original = vec![0.25f32; 64];
        let mut buffer = original.clone();
        leveling.process(&mut buffer, 32, 2, 48_000.0);
        assert_eq!(buffer, original);
        assert!((leveling.gain() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn quiet_input_is_turned_up() {
        // 上游的 gain 下限恒为 1.0：leveling 只抬不放（除非撞 ceiling），
        // 所以用安静素材测，别用响素材。
        let mut leveling = VolumeLeveling::new();
        leveling.set_target_rms(0.25);
        let mut buffer: Vec<f32> = (0..48_000)
            .map(|i| 0.05 * (i as f32 * 2.0 * PI * 440.0 / 48_000.0).sin())
            .collect();
        leveling.process(&mut buffer, 24_000, 2, 48_000.0);
        assert!(leveling.gain() > 1.0, "gain = {}", leveling.gain());
        assert!(buffer.iter().all(|v| v.abs() <= 1.0));
    }

    #[test]
    fn coefficients_follow_sample_rate() {
        let mut leveling = VolumeLeveling::new();
        leveling.set_target_rms(0.25);
        let mut buffer = vec![0.1f32; 64];
        leveling.process(&mut buffer, 32, 2, 44_100.0);
        let alpha_44k = leveling.tone_presence_alpha;
        let mut buffer = vec![0.1f32; 64];
        leveling.process(&mut buffer, 32, 2, 48_000.0);
        assert!(leveling.tone_presence_alpha != alpha_44k);
        assert!(
            (leveling.tone_presence_alpha - one_pole_alpha(TONE_PRESENCE_HZ, 48_000.0)).abs()
                < 1e-12
        );
    }

    #[test]
    fn zero_or_negative_target_resets_history() {
        let mut leveling = VolumeLeveling::new();
        leveling.set_target_rms(0.25);
        let mut buffer = vec![0.05f32; 64];
        leveling.process(&mut buffer, 32, 2, 48_000.0);
        assert!(leveling.gain() > 1.0);
        leveling.set_target_rms(0.0);
        assert!((leveling.gain() - 1.0).abs() < 1e-9);
        assert_eq!(leveling.power_count, 0);
    }
}
