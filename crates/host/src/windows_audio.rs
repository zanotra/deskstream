//! Pure sample conversion and timing logic for Windows WASAPI loopback capture, kept free of
//! Windows APIs so it builds and tests on any OS.

use std::time::{Duration, Instant};

/// Upper bound on how old a single shared-mode WASAPI capture packet can legitimately be.
/// Larger values indicate an unusable driver timestamp or clock mismatch and fall back safely.
pub const MAX_CAPTURE_AGE: Duration = Duration::from_millis(500);

/// Silence gap after which the resampler and Opus encoder reset so stale pending samples from
/// before the pause are not prepended to new sound.
pub const GAP_RESET_THRESHOLD: Duration = Duration::from_millis(100);

/// Bounds for the fallback polling sleep when event-driven loopback is rejected by a driver.
const MIN_POLL_INTERVAL: Duration = Duration::from_millis(2);
const MAX_POLL_INTERVAL: Duration = Duration::from_millis(10);
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(5);

/// PCM sample encodings a WASAPI shared-mode render endpoint's mix format can use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleFormat {
    Float32,
    Int16,
    /// 24-bit signed little-endian packed into 3 bytes per sample.
    Int24Packed,
    /// 24-bit or 32-bit signed little-endian left-justified in a 32-bit container.
    Int32,
}

impl SampleFormat {
    /// Classifies a WASAPI PCM format from its sample kind and bit widths.
    pub fn from_pcm(is_float: bool, bits_per_sample: u16, valid_bits: u16) -> Result<Self, String> {
        match (is_float, bits_per_sample, valid_bits) {
            (true, 32, 32 | 0) => Ok(Self::Float32),
            (false, 16, 16 | 0) => Ok(Self::Int16),
            (false, 24, 24 | 0) => Ok(Self::Int24Packed),
            // In WAVEFORMATEXTENSIBLE, 24-bit samples inside 32-bit containers are MSB-aligned
            // with the lowest 8 bits zeroed, so scaling by 2^31 matches 32-bit signed PCM.
            (false, 32, 24 | 32 | 0) => Ok(Self::Int32),
            _ => Err(format!(
                "unsupported WASAPI mix format: {} {valid_bits}/{bits_per_sample}-bit",
                if is_float { "float" } else { "int" }
            )),
        }
    }

    pub const fn bytes_per_sample(self) -> usize {
        match self {
            Self::Float32 | Self::Int32 => 4,
            Self::Int16 => 2,
            Self::Int24Packed => 3,
        }
    }
}

/// Decodes raw little-endian PCM bytes in `format` into normalized `f32` samples in `[-1.0, 1.0]`.
/// Trailing bytes that do not form a complete sample are ignored.
pub fn decode_samples(bytes: &[u8], format: SampleFormat, out: &mut Vec<f32>) {
    out.clear();
    out.reserve(bytes.len() / format.bytes_per_sample());
    match format {
        SampleFormat::Float32 => {
            let (chunks, _) = bytes.as_chunks::<4>();
            out.extend(chunks.iter().map(|&chunk| f32::from_le_bytes(chunk)));
        }
        SampleFormat::Int16 => {
            const SCALE: f32 = 1.0 / 32_768.0;
            let (chunks, _) = bytes.as_chunks::<2>();
            out.extend(
                chunks
                    .iter()
                    .map(|&chunk| f32::from(i16::from_le_bytes(chunk)) * SCALE),
            );
        }
        SampleFormat::Int24Packed => {
            const SCALE: f32 = 1.0 / 2_147_483_648.0;
            let (chunks, _) = bytes.as_chunks::<3>();
            out.extend(chunks.iter().map(|&[b0, b1, b2]| {
                // Place the 24 bits in the upper 3 bytes of an i32 for exact sign extension.
                i32::from_le_bytes([0, b0, b1, b2]) as f32 * SCALE
            }));
        }
        SampleFormat::Int32 => {
            const SCALE: f32 = 1.0 / 2_147_483_648.0;
            let (chunks, _) = bytes.as_chunks::<4>();
            out.extend(
                chunks
                    .iter()
                    .map(|&chunk| i32::from_le_bytes(chunk) as f32 * SCALE),
            );
        }
    }
}

/// Loudest finite sample magnitude in `samples`, or 0.0 when empty or all NaN.
pub fn peak_amplitude(samples: &[f32]) -> f32 {
    samples
        .iter()
        .fold(0.0f32, |peak, sample| peak.max(sample.abs()))
}

/// Converts a WASAPI duration in 100-nanosecond units to a [`Duration`].
pub fn hns_to_duration(hns: u64) -> Duration {
    Duration::from_nanos(hns.saturating_mul(100))
}

/// Converts `count` ticks of a clock at `per_second` Hz into a [`Duration`], using `u128`
/// intermediate arithmetic so long-running audio clocks do not overflow.
pub fn ticks_to_duration(count: u64, per_second: u64) -> Duration {
    if per_second == 0 {
        return Duration::ZERO;
    }
    let nanos = (u128::from(count) * 1_000_000_000) / u128::from(per_second);
    Duration::from_nanos(nanos.min(u128::from(u64::MAX)) as u64)
}

/// Converts a `QueryPerformanceCounter` reading and frequency into 100-nanosecond units, matching
/// the timebase WASAPI uses for capture packet timestamps.
pub fn qpc_to_hns(count: i64, frequency: i64) -> u64 {
    if count <= 0 || frequency <= 0 {
        return 0;
    }
    let hns = (count as u128 * 10_000_000) / frequency as u128;
    hns.min(u128::from(u64::MAX)) as u64
}

/// Estimates how long before "now" a captured packet's first frame was rendered.
///
/// Prefers the WASAPI QPC timestamp when present and sane, falling back to `IAudioClock` position
/// versus the packet's frame index when `timestamp_error` is set or the timestamp is missing.
pub fn packet_age(
    timestamp_error: bool,
    packet_timestamp_hns: u64,
    qpc_now_hns: u64,
    clock_position: u64,
    clock_frequency: u64,
    frame_index: u64,
    sample_rate: u32,
) -> Duration {
    if !timestamp_error && packet_timestamp_hns > 0 {
        let age = hns_to_duration(qpc_now_hns.saturating_sub(packet_timestamp_hns));
        if age <= MAX_CAPTURE_AGE {
            return age;
        }
    }
    if clock_frequency > 0 && sample_rate > 0 {
        let now_pos = ticks_to_duration(clock_position, clock_frequency);
        let frame_pos = ticks_to_duration(frame_index, u64::from(sample_rate));
        let age = now_pos.saturating_sub(frame_pos);
        if age <= MAX_CAPTURE_AGE {
            return age;
        }
    }
    Duration::ZERO
}

/// Whether the capture resampler and encoder should reset before pushing the next packet.
///
/// Resets after a WASAPI discontinuity or a long silence pause once audio has already flowed,
/// while skipping a redundant reset on the very first packet of a stream.
pub fn should_reset_capture(
    has_pushed: bool,
    discontinuity: bool,
    last_end: Option<Instant>,
    captured_at: Instant,
) -> bool {
    if !has_pushed {
        return false;
    }
    if discontinuity {
        return true;
    }
    last_end.is_some_and(|end| captured_at.saturating_duration_since(end) > GAP_RESET_THRESHOLD)
}

/// Sleep interval for polling-mode fallback, derived from half the endpoint's default period.
pub fn polling_interval(default_period_hns: i64) -> Duration {
    if default_period_hns <= 0 {
        return DEFAULT_POLL_INTERVAL;
    }
    let half = hns_to_duration(default_period_hns as u64 / 2);
    half.clamp(MIN_POLL_INTERVAL, MAX_POLL_INTERVAL)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn sample_format_classification_accepts_standard_pcm_and_rejects_others() {
        assert_eq!(
            SampleFormat::from_pcm(true, 32, 32).unwrap(),
            SampleFormat::Float32
        );
        assert_eq!(
            SampleFormat::from_pcm(true, 32, 0).unwrap(),
            SampleFormat::Float32
        );
        assert_eq!(
            SampleFormat::from_pcm(false, 16, 16).unwrap(),
            SampleFormat::Int16
        );
        assert_eq!(
            SampleFormat::from_pcm(false, 24, 24).unwrap(),
            SampleFormat::Int24Packed
        );
        assert_eq!(
            SampleFormat::from_pcm(false, 32, 24).unwrap(),
            SampleFormat::Int32
        );
        assert_eq!(
            SampleFormat::from_pcm(false, 32, 32).unwrap(),
            SampleFormat::Int32
        );
        assert!(SampleFormat::from_pcm(true, 64, 64).is_err());
        assert!(SampleFormat::from_pcm(false, 8, 8).is_err());
        assert!(SampleFormat::from_pcm(false, 32, 16).is_err());
    }

    #[test]
    fn decode_float32_preserves_values_and_ignores_trailing_bytes() {
        let mut bytes = Vec::new();
        for value in [-1.0f32, -0.25, 0.0, 0.5, 1.0] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.extend_from_slice(&[0xAA, 0xBB]);
        let mut out = vec![99.0];
        decode_samples(&bytes, SampleFormat::Float32, &mut out);
        assert_eq!(out, [-1.0, -0.25, 0.0, 0.5, 1.0]);
    }

    #[test]
    fn decode_int16_maps_full_range() {
        let mut bytes = Vec::new();
        for value in [i16::MIN, -16_384, 0, 16_384, i16::MAX] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        let mut out = Vec::new();
        decode_samples(&bytes, SampleFormat::Int16, &mut out);
        assert_eq!(out.len(), 5);
        assert_eq!(out[0], -1.0);
        assert_eq!(out[1], -0.5);
        assert_eq!(out[2], 0.0);
        assert_eq!(out[3], 0.5);
        assert!((out[4] - (32_767.0 / 32_768.0)).abs() < 1e-6);
    }

    #[test]
    fn decode_int24_packed_sign_extends_and_scales() {
        // -8_388_608 (min), -4_194_304 (-0.5), 0, +4_194_304 (+0.5), +8_388_607 (max)
        let bytes = [
            0x00, 0x00, 0x80, // -1.0
            0x00, 0x00, 0xC0, // -0.5
            0x00, 0x00, 0x00, //  0.0
            0x00, 0x00, 0x40, // +0.5
            0xFF, 0xFF, 0x7F, // ~+1.0
        ];
        let mut out = Vec::new();
        decode_samples(&bytes, SampleFormat::Int24Packed, &mut out);
        assert_eq!(out.len(), 5);
        assert_eq!(out[0], -1.0);
        assert_eq!(out[1], -0.5);
        assert_eq!(out[2], 0.0);
        assert_eq!(out[3], 0.5);
        assert!((out[4] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn decode_int32_handles_32bit_and_msb_aligned_24bit() {
        let mut bytes = Vec::new();
        for value in [i32::MIN, -(1 << 30), 0, 1 << 30, 0x7FFF_FF00] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        let mut out = Vec::new();
        decode_samples(&bytes, SampleFormat::Int32, &mut out);
        assert_eq!(out[0], -1.0);
        assert_eq!(out[1], -0.5);
        assert_eq!(out[2], 0.0);
        assert_eq!(out[3], 0.5);
        assert!((out[4] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn peak_amplitude_finds_largest_finite_magnitude() {
        assert_eq!(peak_amplitude(&[]), 0.0);
        assert_eq!(peak_amplitude(&[f32::NAN]), 0.0);
        assert_eq!(peak_amplitude(&[-0.75, 0.25, f32::NAN, 0.5]), 0.75);
    }

    #[test]
    fn qpc_and_tick_conversions_avoid_overflow() {
        assert_eq!(qpc_to_hns(0, 10_000_000), 0);
        assert_eq!(qpc_to_hns(10_000_000, 0), 0);
        assert_eq!(qpc_to_hns(-5, 10_000_000), 0);
        // 100 days at 10 MHz QPC frequency would overflow u64 if multiplied before dividing.
        let hundred_days_ticks = 10_000_000i64 * 86_400 * 100;
        assert_eq!(
            qpc_to_hns(hundred_days_ticks, 10_000_000),
            10_000_000u64 * 86_400 * 100
        );
        assert_eq!(ticks_to_duration(480, 48_000), Duration::from_millis(10));
        assert_eq!(ticks_to_duration(100, 0), Duration::ZERO);
    }

    #[test]
    fn packet_age_prefers_qpc_and_falls_back_on_error_or_bogus_timestamp() {
        // Normal QPC timestamp: 12 ms old.
        assert_eq!(
            packet_age(false, 1_000_000, 1_120_000, 0, 0, 0, 48_000),
            Duration::from_millis(12)
        );
        // Timestamp ahead of QPC saturates to zero.
        assert_eq!(
            packet_age(false, 2_000_000, 1_000_000, 0, 0, 0, 48_000),
            Duration::ZERO
        );
        // Timestamp error falls back to audio clock position minus frame index (15 ms).
        assert_eq!(
            packet_age(true, 1_000_000, 1_120_000, 1920, 48_000, 1200, 48_000),
            Duration::from_millis(15)
        );
        // Zero packet timestamp falls back to audio clock position.
        assert_eq!(
            packet_age(false, 0, 50_000_000, 1440, 48_000, 960, 48_000),
            Duration::from_millis(10)
        );
        // Outlandishly old timestamp (> 500 ms) falls back to clock, or zero without a clock.
        assert_eq!(
            packet_age(false, 1, 100_000_000, 0, 0, 0, 48_000),
            Duration::ZERO
        );
    }

    #[test]
    fn capture_resets_after_discontinuity_or_silence_gap() {
        let t0 = Instant::now();
        // First packet never resets even when WASAPI flags discontinuity at stream start.
        assert!(!should_reset_capture(false, true, None, t0));
        // Continuous packets do not reset.
        assert!(!should_reset_capture(
            true,
            false,
            Some(t0),
            t0 + Duration::from_millis(10)
        ));
        // Explicit discontinuity resets.
        assert!(should_reset_capture(
            true,
            true,
            Some(t0),
            t0 + Duration::from_millis(10)
        ));
        // Gap beyond threshold resets.
        assert!(should_reset_capture(
            true,
            false,
            Some(t0),
            t0 + Duration::from_millis(250)
        ));
    }

    #[test]
    fn polling_interval_clamps_to_safe_bounds() {
        assert_eq!(polling_interval(0), DEFAULT_POLL_INTERVAL);
        assert_eq!(polling_interval(-100), DEFAULT_POLL_INTERVAL);
        // 10 ms device period -> 5 ms poll.
        assert_eq!(polling_interval(100_000), Duration::from_millis(5));
        // Very short 1 ms period clamps up to 2 ms.
        assert_eq!(polling_interval(10_000), MIN_POLL_INTERVAL);
        // Long 50 ms period clamps down to 10 ms.
        assert_eq!(polling_interval(500_000), MAX_POLL_INTERVAL);
    }
}
