//! The AirPlay clock describes when sound should leave the speaker. Hand PCM
//! to Android ahead of that deadline, keeping network jitter and the user's
//! calibration separate from the measured hardware latency.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

const LOOKAHEAD_MS: i32 = 120;
const MIN_QUEUE_MS: i32 = 20;
const MAX_OFFSET_MS: i32 = 1_000;
static AIRPLAY_OFFSET_MS: AtomicI32 = AtomicI32::new(0);

pub(crate) fn set_offset_ms(value: i32) {
    AIRPLAY_OFFSET_MS.store(
        value.clamp(-MAX_OFFSET_MS, MAX_OFFSET_MS),
        Ordering::Relaxed,
    );
}

pub(super) fn offset_ms() -> i32 {
    AIRPLAY_OFFSET_MS.load(Ordering::Relaxed)
}

pub(super) struct AudioBuffer {
    frames: VecDeque<(f32, f32)>,
    rate: u32,
    capacity: usize,
    // Nominal time just after the final sample. Subtracting queued frames
    // yields the time of the front sample, even across callback boundaries.
    tail: Option<Instant>,
    timed: bool,
    started: bool,
    phase: f64,
    last_offset: i32,
    skew: f64,
    latency_ms: Option<f64>,
    fallback_ms: f64,
    underruns: u64,
    overflow_frames: u64,
    last_report: Option<(Instant, i32, bool)>,
}

impl AudioBuffer {
    pub(super) fn new(rate: u32, channels: u16) -> Self {
        debug_assert_eq!(channels, 2);
        // Moving from maximum delay to maximum advance can deliver two
        // seconds of audio in a burst. Capacity is not a prefill threshold.
        let capacity = (rate as usize * (2 * MAX_OFFSET_MS + 2 * LOOKAHEAD_MS) as usize) / 1000;
        Self {
            frames: VecDeque::with_capacity(capacity),
            rate,
            capacity,
            tail: None,
            timed: false,
            started: false,
            phase: 0.0,
            last_offset: 0,
            skew: 0.0,
            latency_ms: None,
            fallback_ms: 0.0,
            underruns: 0,
            overflow_frames: 0,
            last_report: None,
        }
    }

    pub(super) fn clear(&mut self) {
        self.frames.clear();
        self.tail = None;
        self.started = false;
        self.phase = 0.0;
        self.skew = 0.0;
        self.last_report = None;
    }

    pub(super) fn reset_route(&mut self) {
        self.clear();
        self.latency_ms = None;
        self.fallback_ms = 0.0;
    }

    pub(super) fn set_callback_frames(&mut self, callback_frames: usize) {
        self.fallback_ms = callback_frames as f64 * 1000.0 / self.rate as f64;
    }

    pub(super) fn measure(&mut self, value: f64) {
        if value.is_finite() && (0.0..=500.0).contains(&value) {
            self.latency_ms = Some(
                self.latency_ms
                    .map_or(value, |old| old + (value - old) * 0.15),
            );
        }
    }

    fn output_ms(&self) -> f64 {
        self.latency_ms.unwrap_or(self.fallback_ms)
    }

    pub(super) fn advance_us(&self, offset: i32) -> i64 {
        // Positive user values delay the audible sample. The transport uses
        // this only to fetch data; the original timestamp stays unchanged.
        (((LOOKAHEAD_MS - offset) as f64 + self.output_ms()) * 1000.0).round() as i64
    }

    pub(super) fn push(&mut self, samples: &[f32], due: Option<Instant>, now: Instant) {
        let count = samples.len() / 2;
        if count == 0 {
            return;
        }
        if self.timed != due.is_some() {
            self.clear();
            self.timed = due.is_some();
        }
        // Keep earlier PCM in place if a timed packet is missing. Round off
        // small differences in source vs resampled frame durations.
        let mut gap = 0;
        let mut overlap = 0;
        if let (Some(next), Some(prev)) = (due, self.tail) {
            let diff = next.saturating_duration_since(prev).as_secs_f64()
                - prev.saturating_duration_since(next).as_secs_f64();
            if diff.abs() > 0.250 {
                self.clear();
            } else if diff > 0.004 {
                gap = (diff * self.rate as f64).round() as usize;
            } else if diff < -0.004 {
                overlap = (-diff * self.rate as f64).round() as usize;
                if overlap >= count {
                    return;
                }
            }
        }
        // Without a packet timestamp preserve the receiver's local cushion.
        // Anchor once, not to each jittery network arrival.
        let start = due
            .or(self.tail)
            .unwrap_or(now + Duration::from_millis(LOOKAHEAD_MS as u64));
        self.tail = Some(start + Duration::from_secs_f64(count as f64 / self.rate as f64));
        let added = count - overlap + gap;
        let excess = (self.frames.len() + added).saturating_sub(self.capacity);
        if excess > 0 {
            self.overflow_frames += excess as u64;
            self.frames.drain(..excess.min(self.frames.len()));
        }
        self.frames.extend(
            std::iter::repeat_n((0.0, 0.0), gap)
                .chain(samples.chunks_exact(2).skip(overlap).map(|p| (p[0], p[1])))
                .skip(added.saturating_sub(self.capacity)),
        );
    }

    // Called on the producer, never from Oboe's real-time callback.
    pub(super) fn report(
        &mut self,
        now: Instant,
        offset: i32,
        shared_clock: bool,
    ) -> Option<String> {
        if let Some((last, old_offset, measured)) = self.last_report
            && offset == old_offset
            && measured == self.latency_ms.is_some()
            && now.duration_since(last) < Duration::from_secs(15)
        {
            return None;
        }
        self.last_report = Some((now, offset, self.latency_ms.is_some()));
        Some(format!(
            "AirPlay 同步：{}，输出 {:.1} ms（{}），微调 {:+} ms（设置 {:+} ms），队列 {:.1} ms，欠载 {} 次，溢出 {} 帧",
            if shared_clock {
                "103 · PTP 定时"
            } else if self.timed {
                "103 · 本地计时"
            } else {
                "实时流 · 本地计时"
            },
            self.output_ms(),
            if self.latency_ms.is_some() {
                "实测"
            } else {
                "估算"
            },
            self.effective_offset(offset),
            offset,
            self.frames.len() as f64 * 1000.0 / self.rate as f64,
            self.underruns,
            self.overflow_frames,
        ))
    }

    fn effective_offset(&self, offset: i32) -> i32 {
        if self.timed {
            offset
        } else {
            // Realtime streams have no earlier packets to fetch. Reserve a
            // jitter margin even when the output path consumes most of it.
            offset.max((MIN_QUEUE_MS - LOOKAHEAD_MS + self.output_ms().ceil() as i32).min(0))
        }
    }

    pub(super) fn render(&mut self, out: &mut [(f32, f32)], gain: f32, now: Instant, offset: i32) {
        out.fill((0.0, 0.0));
        let Some(tail) = self.tail else { return };
        let rate = self.rate as f64;
        let until_tail = tail.saturating_duration_since(now).as_secs_f64()
            - now.saturating_duration_since(tail).as_secs_f64();
        let device = if self.timed {
            self.output_ms()
        } else {
            self.output_ms().min((LOOKAHEAD_MS - MIN_QUEUE_MS) as f64)
        };
        let offset = self.effective_offset(offset);
        let mut error = (until_tail + (offset as f64 - device) / 1000.0) * rate
            - self.frames.len() as f64
            + self.phase;
        let align = !self.started || self.last_offset != offset || error.abs() > rate * 0.025;
        self.last_offset = offset;
        // At start (and after a large delay change) place the first audible
        // sample within this callback. Do not wait a second prefill period.
        let silence = if align {
            (error.round() as usize).min(out.len())
        } else {
            0
        };
        if silence == out.len() {
            self.started = false;
            return;
        }
        // Adjust a live advance in one step when PCM is available. Blend
        // across the cut rather than pitching music up for several seconds.
        let mut blend = 0;
        let requested = (-error).round() as usize;
        let reserve = self.rate as usize * MIN_QUEUE_MS as usize / 1000 + out.len();
        let available = self.frames.len().saturating_sub(reserve);
        let skip = if requested <= available {
            requested
        } else if available > self.rate as usize / 6 {
            // The sender may not provide the full requested lookahead.
            // Take a partial step, leaving headroom for uneven packet delivery.
            available - self.rate as usize / 25
        } else {
            0
        };
        if align && skip > 0 {
            if self.started {
                blend = out.len().min(self.rate as usize * 3 / 1000);
                for (dst, src) in out[..blend].iter_mut().zip(&self.frames) {
                    *dst = *src;
                }
            }
            self.frames.drain(..skip);
            error += skip as f64;
        }
        // Ignore scheduler jitter and correct only persistent clock skew.
        let residual = (error - silence as f64) / rate;
        if align {
            self.skew = 0.0;
        } else {
            self.skew += (residual - self.skew) * 0.05;
        }
        let speed = if self.skew.abs() < 0.002 || (self.skew < 0.0 && self.frames.len() < reserve) {
            1.0
        } else {
            1.0 - (self.skew * 0.5).clamp(-0.003, 0.003)
        };
        self.started = true;
        for (i, dst) in out[silence..].iter_mut().enumerate() {
            let Some(&(l, r)) = self.frames.front() else {
                self.underruns += 1;
                self.tail = None;
                self.started = false;
                self.phase = 0.0;
                break;
            };
            let (next_l, next_r) = self.frames.get(1).copied().unwrap_or((l, r));
            let f = self.phase as f32;
            let mut sample = (l + (next_l - l) * f, r + (next_r - r) * f);
            if i < blend {
                let mix = (i + 1) as f32 / blend as f32;
                sample.0 = dst.0 + (sample.0 - dst.0) * mix;
                sample.1 = dst.1 + (sample.1 - dst.1) * mix;
            }
            *dst = (sample.0 * gain, sample.1 * gain);
            self.phase += speed;
            while self.phase >= 1.0 {
                self.frames.pop_front();
                self.phase -= 1.0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A 1 kHz clock makes a single stereo sample frame exactly one ms.
    fn play(buffer: &mut AudioBuffer, at: Instant, frames: usize, offset: i32) -> Vec<(f32, f32)> {
        let mut out = vec![(1.0, 1.0); frames];
        buffer.render(&mut out, 0.5, at, offset);
        out
    }

    #[test]
    fn speaker_time_accounts_for_device_and_signed_offset_exactly_once() {
        let now = Instant::now();
        for offset in [-1000, -80, -5, 0, 5, 80, 1000] {
            let mut buffer = AudioBuffer::new(1000, 2);
            buffer.measure(35.0);
            let due = now + Duration::from_millis(1500);
            let output_at = now + Duration::from_millis((1500 + offset - 35) as u64);
            let delivery = output_at - Duration::from_millis(120);
            assert_eq!(
                buffer.advance_us(offset),
                i64::from(120 + 35 - offset) * 1000
            );
            buffer.push(&[0.8, -0.4, 0.2, -0.8], Some(due), delivery);
            let out = play(&mut buffer, delivery, 122, offset);
            assert!(out[..120].iter().all(|&f| f == (0.0, 0.0)));
            assert_eq!(out[120..], [(0.4, -0.2), (0.1, -0.4)]);
        }
    }

    #[test]
    fn local_timing_is_not_anchored_again_by_network_jitter() {
        let t = Instant::now();
        let mut b = AudioBuffer::new(1000, 2);
        b.push(&[1.0; 40], None, t);
        b.push(&[0.5; 40], None, t + Duration::from_millis(12));
        let out = play(&mut b, t, 61, -1000);
        assert_eq!(out[19], (0.0, 0.0));
        assert_eq!(out[20], (0.5, 0.5));
        assert_eq!(out[40], (0.25, 0.25));
        assert_eq!(b.underruns, 1);
        assert!(b.report(t, -1000, false).unwrap().contains("微调 -100 ms"));
        assert!(b.report(t, -1000, false).is_none());
        let later = t + Duration::from_secs(1);
        b.push(&[1.0; 80], None, later);
        let out = play(&mut b, later, 191, 70);
        assert_eq!(out[189], (0.0, 0.0));
        assert_eq!(out[190], (0.5, 0.5));
    }

    #[test]
    fn realtime_compensates_output_only_while_preserving_jitter_margin() {
        let t = Instant::now();
        for (latency, offset, first) in [(35.0, 0, 85), (35.0, -1000, 20), (185.0, 0, 20)] {
            let mut b = AudioBuffer::new(1000, 2);
            b.measure(latency);
            b.push(&[1.0; 20], None, t);
            let out = play(&mut b, t, first + 1, offset);
            assert!(out[..first].iter().all(|&s| s == (0.0, 0.0)));
            assert_eq!(out[first], (0.5, 0.5));
        }
    }

    #[test]
    fn a_missing_or_overlapping_packet_does_not_move_previous_samples() {
        let t = Instant::now();
        let mut b = AudioBuffer::new(1000, 2);
        b.push(&[1.0; 40], Some(t), t);
        b.push(&[0.5; 40], Some(t + Duration::from_millis(40)), t);
        b.push(&[-1.0; 40], Some(t + Duration::from_millis(50)), t);
        let out = play(&mut b, t, 70, 0);
        assert_eq!(&out[0..20], &[(0.5, 0.5); 20]);
        assert_eq!(&out[20..40], &[(0.0, 0.0); 20]);
        assert_eq!(&out[40..60], &[(0.25, 0.25); 20]);
        assert_eq!(&out[60..70], &[(-0.5, -0.5); 10]);
    }

    #[test]
    fn a_large_live_adjustment_finishes_without_changing_pitch() {
        let t = Instant::now();
        let mut b = AudioBuffer::new(1000, 2);
        b.push(&[1.0; 2000], Some(t), t);
        b.push(&[-1.0; 600], Some(t + Duration::from_secs(1)), t);
        play(&mut b, t, 5, 0);
        let shifted = play(&mut b, t + Duration::from_millis(5), 5, -1000);
        assert_eq!(&shifted[3..], &[(-0.5, -0.5); 2]);
        assert_eq!(b.frames.len(), 290);
        // The tail end of a delay spans several callbacks below the skew threshold.
        for i in 2..10 {
            let out = play(&mut b, t + Duration::from_millis(i * 5), 5, -960);
            assert_eq!(out, vec![(0.0, 0.0); 5]);
        }
        assert_eq!(
            play(&mut b, t + Duration::from_millis(50), 5, -960),
            vec![(-0.5, -0.5); 5]
        );
        assert_eq!(b.frames.len(), 285);
    }

    #[test]
    fn limited_lookahead_allows_a_partial_advance_without_starvation() {
        let t = Instant::now();
        let mut b = AudioBuffer::new(1000, 2);
        b.push(&[1.0; 1000], Some(t), t);
        play(&mut b, t, 5, 0);
        play(&mut b, t + Duration::from_millis(5), 5, -1000);
        assert_eq!(b.frames.len(), 60);
        assert_eq!(b.underruns, 0);
        assert!(
            b.report(t, -1000, false)
                .unwrap()
                .contains("103 · 本地计时")
        );
    }

    #[test]
    fn callback_jitter_does_not_change_speed_or_accumulate_delay() {
        let t = Instant::now();
        let mut b = AudioBuffer::new(48_000, 2);
        for i in 0..200 {
            let due = t + Duration::from_millis(i * 10 + 120);
            let at = t + Duration::from_millis(i * 10);
            b.push(&[1.0; 960], Some(due), at);
            let jitter = Duration::from_millis(3);
            let callback = if i <= 12 {
                at
            } else if i % 2 == 0 {
                at + jitter
            } else {
                at - jitter
            };
            play(&mut b, callback, 480, 0);
        }
        assert_eq!(b.frames.len(), 48 * 120);
        assert_eq!(b.underruns, 0);
        assert_eq!(b.phase, 0.0);
    }

    #[test]
    fn live_offset_delays_pending_pcm_and_reset_discards_the_old_timeline() {
        let t = Instant::now();
        let mut b = AudioBuffer::new(1000, 2);
        b.push(&[1.0; 240], Some(t), t);
        assert_eq!(play(&mut b, t, 10, 0), vec![(0.5, 0.5); 10]);
        let out = play(&mut b, t + Duration::from_millis(10), 41, 40);
        assert!(out[..40].iter().all(|&f| f == (0.0, 0.0)));
        assert_eq!(out[40], (0.5, 0.5));
        b.clear();
        assert_eq!(play(&mut b, t, 16, 0), vec![(0.0, 0.0); 16]);
        b.push(&[0.5, -0.5], Some(t), t);
        assert_eq!(play(&mut b, t, 1, 0), vec![(0.25, -0.25)]);
    }

    #[test]
    fn live_advance_converges_without_dumping_the_queue() {
        let t = Instant::now();
        let mut b = AudioBuffer::new(1000, 2);
        b.push(&[1.0; 4000], Some(t), t);
        play(&mut b, t, 10, 0);
        for i in 1..=150 {
            let out = play(&mut b, t + Duration::from_millis(i * 10), 10, -20);
            assert!(out.iter().all(|&f| f == (0.5, 0.5)));
        }
        let advance = 2000 - b.frames.len() - 1510;
        assert!((18..=21).contains(&advance));
        assert_eq!(b.overflow_frames, 0);
    }

    #[test]
    fn invalid_latency_is_ignored_and_a_new_route_forgets_the_old_measurement() {
        let mut b = AudioBuffer::new(48_000, 2);
        b.set_callback_frames(240);
        b.measure(f64::NAN);
        assert_eq!(b.advance_us(0), 125_000);
        b.measure(30.0);
        b.measure(-1.0);
        b.measure(80_000.0);
        assert_eq!(b.advance_us(0), 150_000);
        b.reset_route();
        assert_eq!(b.advance_us(0), 120_000);
    }

    #[test]
    fn calibration_is_bounded_and_resettable() {
        for (requested, expected) in [(1500, 1000), (-1500, -1000), (5, 5), (0, 0)] {
            set_offset_ms(requested);
            assert_eq!(offset_ms(), expected);
        }
    }
}
