//! AirPlay 2 buffered audio processor (stream type 103).
//!
//! Receives encrypted AAC packets over TCP, decrypts with ChaCha20-Poly1305,
//! decodes via symphonia, resamples/mixes down, and delivers F32LE PCM through
//! a timed playout buffer.
//!
//! Three concurrent tasks:
//! - **Receiver** (tokio): accepts TCP, decrypts, decodes, buffers by RTP timestamp
//! - **Command handler** (tokio): processes SetRate/Flush/Stop from RTSP thread
//! - **Delivery** (std::thread): timed playout using anchor-based scheduling

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, info, warn};

use crate::codec::aac::{AacDecoder, AudioSsrc};
use crate::error::{CodecError, NetworkError, ShairplayError};
use crate::net::ptp::PtpClock;
use crate::raop::audio_pipeline::{NONCE_TRAIL_LEN, RTP_HEADER_LEN, decrypt_rtp_chacha};
use crate::raop::{AudioCodec, AudioFormat, AudioHandler, SourceAudioCodec, SourceAudioFormat};
use crate::util::now_ns;

#[derive(Debug, Clone)]
/// Output configuration passed from the server builder.
pub(crate) struct OutputConfig {
    /// Target sample rate, or None for source native rate.
    pub(crate) sample_rate: Option<u32>,
    /// Maximum output channels, or None to pass through.
    pub(crate) max_channels: Option<u8>,
}

#[derive(Debug)]
/// Commands sent from the RTSP handler thread to the playout engine.
pub enum PlayoutCommand {
    /// Set playback rate and anchor point. rate=0 means pause.
    SetRate {
        /// RTP timestamp at the anchor point.
        anchor_rtp: u32,
        /// Network time at the anchor point (ns).
        anchor_time_ns: u64,
        /// PTP timeline identity for `anchor_time_ns`, or zero if omitted.
        anchor_clock_id: u64,
        /// Playback rate (1 = playing, 0 = paused).
        rate: u32,
    },
    /// Pause playout while preserving the current anchor and buffered stream.
    Pause,
    /// Resume the existing stream, re-anchoring to the earliest buffered frame.
    Resume,
    /// Discard a range of buffered audio, including packets still in flight.
    Flush(FlushRange),
    /// Stop playback and tear down.
    Stop,
}

/// The start is optional for an immediate flush. The end identifies the
/// first packet to keep. Never compare packet sequence numbers to RTP time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlushRange {
    /// A range on the 32-bit RTP sample clock.
    Timestamps {
        /// First timestamp to discard, or immediately.
        from: Option<u32>,
        /// First timestamp to keep.
        until: u32,
    },
    /// A range of buffered packet sequence numbers (23 bits plus marker).
    Sequences {
        /// First sequence number to discard, or immediately.
        from: Option<u32>,
        /// First sequence number to keep.
        until: u32,
    },
}

impl FlushRange {
    fn immediate(self) -> bool {
        matches!(
            self,
            Self::Timestamps { from: None, .. } | Self::Sequences { from: None, .. }
        )
    }

    fn position(self, timestamp: u32, sequence: u32) -> std::cmp::Ordering {
        let (value, from, until, shift) = match self {
            Self::Timestamps { from, until } => (timestamp, from, until, 0),
            // Sign-extend the modular difference by moving bit 22 to bit 31.
            Self::Sequences { from, until } => (sequence, from, until, 9),
        };
        let before = |limit| ((value.wrapping_sub(limit) << shift) as i32) < 0;
        if !before(until) {
            std::cmp::Ordering::Greater
        } else if from.is_some_and(before) {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Equal
        }
    }
}

struct BufferedFrame {
    sequence: u32,
    samples: Vec<f32>,
}

struct PendingAnchor {
    master_ns: u64,
    clock_id: u64,
    received_ns: u64,
    fallback_started: bool,
}

struct PlayoutState {
    buffer: BTreeMap<u32, BufferedFrame>,
    pending_flushes: Vec<FlushRange>,
    flush_output: bool,
    last_sent: Option<(u32, u32)>,
    // Also gate packets arriving after a seek whose audio socket lags RTSP.
    start_rtp: Option<u32>,
    anchor_rtp: u32,
    anchor_local_ns: u64,
    anchor_valid: bool,
    mapping: AnchorMapping,
    pending_anchor: Option<PendingAnchor>,
    rate: u32,
    rtp_clock_rate: u32,
    sample_rate: u32,
    channels: u8,
    source_format: Option<SourceAudioFormat>,
    stopped: bool,
    format_changed: bool,
}

impl PlayoutState {
    fn first_timestamp(&self) -> Option<u32> {
        let &first = self.buffer.first_key_value()?.0;
        let &last = self.buffer.last_key_value()?.0;
        // A short buffer straddling the RTP rollover starts in the high half.
        if last - first > i32::MAX as u32 {
            self.buffer.range(0x8000_0000..).next().map(|(&ts, _)| ts)
        } else {
            Some(first)
        }
    }

    fn flush(&mut self, range: FlushRange) {
        if range.immediate() {
            self.pending_flushes.clear();
            self.pending_anchor = None;
            self.start_rtp = None;
            self.anchor_valid = false;
        }
        if range.immediate() || self.last_sent.is_some_and(|(ts, seq)| range.position(ts, seq).is_eq()) {
            self.flush_output = true;
        }
        self.buffer
            .retain(|&ts, frame| !range.position(ts, frame.sequence).is_eq());
        // The control connection can get ahead of the TCP audio connection.
        // Bound the number of outstanding deferred ranges from the peer.
        if self.pending_flushes.len() >= 32 {
            self.pending_flushes.remove(0);
        }
        self.pending_flushes.push(range);
        if let Some(ts) = self.first_timestamp() {
            anchor_first_resumed_packet(self, ts);
        }
    }

    fn enqueue(&mut self, timestamp: u32, sequence: u32, samples: Vec<f32>) {
        let mut flushed = false;
        self.pending_flushes.retain(|range| {
            let position = range.position(timestamp, sequence);
            flushed |= position.is_eq();
            !position.is_gt()
        });
        if flushed
            || self
                .start_rtp
                .is_some_and(|start| (timestamp.wrapping_sub(start) as i32) < 0)
        {
            return;
        }
        self.start_rtp = None;
        self.buffer.insert(timestamp, BufferedFrame { sequence, samples });
        anchor_first_resumed_packet(self, timestamp);
    }
}

fn pause_playout(state: &mut PlayoutState) {
    state.rate = 0;
    state.pending_anchor = None;
    state.start_rtp = None;
    state.flush_output = true;
}

fn resume_playout(state: &mut PlayoutState) {
    if state.rate != 0 && state.anchor_valid {
        // A duplicate RECORD must not undo an authoritative SETRATEANCHORTIME.
        return;
    }
    state.rate = 1;
    state.anchor_valid = false;
    if let Some(first_ts) = state.first_timestamp() {
        anchor_first_resumed_packet(state, first_ts);
    }
}

fn anchor_first_resumed_packet(state: &mut PlayoutState, timestamp: u32) {
    if state.rate == 0 || state.anchor_valid {
        return;
    }
    let lead_frames = state.rtp_clock_rate / 10;
    state.anchor_rtp = timestamp.wrapping_sub(lead_frames);
    state.anchor_local_ns = now_ns();
    state.anchor_valid = true;
    state.mapping = AnchorMapping::LocalFallback;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnchorMapping {
    Ptp,
    LocalFallback,
}

impl PendingAnchor {
    fn mapped_time(&self, clock: &PtpClock, now: u64) -> Option<u64> {
        // A mismatched PTP epoch would schedule hours of silence or release
        // every buffered packet at once. Only accept a nearby playback anchor.
        clock
            .local_time_for_master_time_at(self.master_ns, self.clock_id, now)
            .filter(|mapped| mapped.abs_diff(self.received_ns) <= 30_000_000_000)
    }
}

fn set_rate_anchor(
    state: &mut PlayoutState,
    ptp_clock: &PtpClock,
    anchor_rtp: u32,
    anchor_time_ns: u64,
    anchor_clock_id: u64,
    rate: u32,
    local_now_ns: u64,
) -> (AnchorMapping, usize) {
    if rate == 0 {
        pause_playout(state);
        return (AnchorMapping::LocalFallback, 0);
    }

    let active = state.rate != 0 && state.anchor_valid;
    state.rate = rate;
    state.pending_anchor = None;
    if anchor_rtp == 0 && anchor_time_ns == 0 {
        state.start_rtp = None;
        state.anchor_valid = false;
        if let Some(first_ts) = state.first_timestamp() {
            anchor_first_resumed_packet(state, first_ts);
        }
        return (AnchorMapping::LocalFallback, 0);
    }

    let anchor = PendingAnchor {
        master_ns: anchor_time_ns,
        clock_id: anchor_clock_id,
        received_ns: local_now_ns,
        fallback_started: false,
    };
    let mapped = (anchor_time_ns != 0)
        .then(|| anchor.mapped_time(ptp_clock, local_now_ns))
        .flatten();
    // A refreshed anchor on the same timeline may point past packets still
    // waiting for a negative playout advance. Keep those frames and the FIFO.
    let continuous = active
        && state.mapping == AnchorMapping::Ptp
        && mapped.is_some_and(|ns| frame_time_ns(state, anchor_rtp).abs_diff(i128::from(ns)) <= 50_000_000);
    state.anchor_rtp = anchor_rtp;
    state.anchor_valid = true;
    state.anchor_local_ns = mapped.unwrap_or(local_now_ns);
    state.mapping = if mapped.is_some() {
        AnchorMapping::Ptp
    } else {
        // SETRATEANCHORTIME can precede the first complete Sync/Follow_Up.
        // Give it a short opportunity to land before committing to local time.
        if anchor_time_ns != 0 {
            state.pending_anchor = Some(anchor);
        }
        AnchorMapping::LocalFallback
    };

    let old_len = state.buffer.len();
    if !continuous {
        state.flush_output |= state.last_sent.is_some();
        state.buffer.retain(|&ts, _| (ts.wrapping_sub(anchor_rtp) as i32) >= 0);
        state.start_rtp = state.buffer.is_empty().then_some(anchor_rtp);
    }
    (state.mapping, old_len - state.buffer.len())
}

fn clock_ready(state: &mut PlayoutState, clock: &PtpClock, now: u64) -> bool {
    if let Some(anchor) = &mut state.pending_anchor {
        if let Some(local_ns) = anchor.mapped_time(clock, now) {
            state.anchor_local_ns = local_ns;
            state.mapping = AnchorMapping::Ptp;
            state.pending_anchor = None;
            debug!("Resolved buffered audio clock");
        } else if now.saturating_sub(anchor.received_ns) < 100_000_000 {
            return false;
        } else if !anchor.fallback_started {
            // Start local pacing without treating the wait as overdue audio.
            // Keep trying PTP until the first frame actually leaves this queue.
            state.anchor_local_ns = now;
            anchor.fallback_started = true;
        }
    }
    true
}

fn frame_time_ns(state: &PlayoutState, timestamp: u32) -> i128 {
    let frames = timestamp.wrapping_sub(state.anchor_rtp) as i32;
    i128::from(state.anchor_local_ns)
        + (i128::from(frames) * 1_000_000_000).div_euclid(i128::from(state.rtp_clock_rate))
}

/// Signed throughout: negative advance delays delivery, while an earlier
/// handoff must still pass the unmodified presentation instant to the output.
fn delivery_due(
    state: &PlayoutState,
    timestamp: u32,
    local_now_ns: u64,
    monotonic_now: Instant,
    advance_us: i64,
) -> Option<Instant> {
    let remaining_ns = frame_time_ns(state, timestamp) - i128::from(local_now_ns);
    if remaining_ns > i128::from(advance_us) * 1_000 {
        return None;
    }
    let distance = Duration::from_nanos(remaining_ns.unsigned_abs().min(u128::from(u64::MAX)) as u64);
    if remaining_ns < 0 {
        monotonic_now.checked_sub(distance)
    } else {
        monotonic_now.checked_add(distance)
    }
}

/// TCP listener for buffered audio. Binds a port and spawns the processing pipeline.
pub(crate) struct BufferedAudioProcessor {
    /// TCP listener waiting for the iPhone to connect.
    pub(crate) listener: TcpListener,
    /// Server-wide mapping from the sender's PTP clock to local time.
    pub(crate) ptp_clock: PtpClock,
}

impl BufferedAudioProcessor {
    /// Start the processing pipeline. Returns a command sender for playback control.
    pub(crate) fn start(
        self,
        shk: [u8; 32],
        output_config: OutputConfig,
        handler: Arc<dyn AudioHandler>,
    ) -> tokio::sync::mpsc::UnboundedSender<PlayoutCommand> {
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let default_sr = output_config.sample_rate.unwrap_or(44100);

        let state = Arc::new((
            Mutex::new(PlayoutState {
                buffer: BTreeMap::new(),
                pending_flushes: Vec::new(),
                flush_output: false,
                last_sent: None,
                start_rtp: None,
                anchor_rtp: 0,
                anchor_local_ns: 0,
                anchor_valid: false,
                mapping: AnchorMapping::LocalFallback,
                pending_anchor: None,
                rate: 0,
                rtp_clock_rate: 44_100,
                sample_rate: default_sr,
                channels: 2,
                source_format: None,
                stopped: false,
                format_changed: false,
            }),
            Condvar::new(),
        ));

        // Delivery thread
        let state2 = state.clone();
        let handler2 = handler.clone();
        let delivery_clock = self.ptp_clock.clone();
        std::thread::spawn(move || {
            delivery_loop(state2, handler2, delivery_clock);
        });

        // Command handler
        let state3 = state.clone();
        let ptp_clock = self.ptp_clock.clone();
        let mut cmd_rx = cmd_rx;
        tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                let (lock, cvar) = &*state3;
                let mut s = lock.lock().unwrap();
                match cmd {
                    PlayoutCommand::SetRate {
                        anchor_rtp,
                        anchor_time_ns,
                        anchor_clock_id,
                        rate,
                    } => {
                        let was_paused = s.rate == 0;
                        if rate == 0 {
                            pause_playout(&mut s);
                            info!("Playout paused");
                        } else {
                            let (mapping, discarded) = set_rate_anchor(
                                &mut s,
                                &ptp_clock,
                                anchor_rtp,
                                anchor_time_ns,
                                anchor_clock_id,
                                rate,
                                now_ns(),
                            );
                            if discarded != 0 {
                                debug!(discarded, "Discarded stale frames");
                            }
                            if was_paused {
                                info!(
                                    anchor_rtp,
                                    anchor_local_ns = s.anchor_local_ns,
                                    ptp_synchronized = mapping == AnchorMapping::Ptp,
                                    "Playout started"
                                );
                            }
                        }
                        cvar.notify_all();
                    }
                    PlayoutCommand::Pause => {
                        // A plain RTSP PAUSE does not carry a new RTP anchor.
                        // Preserve the old one and, critically, keep the stream
                        // and decoder alive for the matching RECORD.
                        pause_playout(&mut s);
                        info!("Playout paused");
                        cvar.notify_all();
                    }
                    PlayoutCommand::Resume => {
                        resume_playout(&mut s);
                        info!("Playout resumed");
                        cvar.notify_all();
                    }
                    PlayoutCommand::Flush(range) => {
                        s.flush(range);
                        cvar.notify_all();
                    }
                    PlayoutCommand::Stop => {
                        s.stopped = true;
                        s.buffer.clear();
                        cvar.notify_all();
                        break;
                    }
                }
            }
        });

        // Receiver task. A sender may close and reopen only the buffered-audio
        // TCP socket when pausing. Keep accepting sequential data connections
        // until the RTSP stream is explicitly stopped.
        let state4 = state.clone();

        tokio::spawn(async move {
            loop {
                if state4.0.lock().is_ok_and(|state| state.stopped) {
                    break;
                }

                let (stream, addr) = match self.listener.accept().await {
                    Ok(s) => s,
                    Err(e) => {
                        warn!("Buffered audio accept failed: {e}");
                        handler.on_error(&ShairplayError::Network(NetworkError::Io(e)));
                        return;
                    }
                };
                if state4.0.lock().is_ok_and(|state| state.stopped) {
                    break;
                }

                info!(%addr, "Buffered audio client connected");
                receive_loop(stream, &shk, output_config.clone(), state4.clone(), &handler).await;

                if state4.0.lock().is_ok_and(|state| state.stopped) {
                    break;
                }
                info!("Buffered audio client disconnected; waiting for stream resume");
            }
        });

        cmd_tx
    }
}

/// TCP receive loop: reads length-prefixed packets, decrypts, decodes, buffers.
async fn receive_loop(
    mut stream: TcpStream,
    shk: &[u8; 32],
    output_config: OutputConfig,
    state: Arc<(Mutex<PlayoutState>, Condvar)>,
    handler: &Arc<dyn AudioHandler>,
) {
    use chacha20poly1305::{ChaCha20Poly1305, KeyInit};

    let cipher = ChaCha20Poly1305::new(shk.into());
    let mut len_buf = [0u8; 2];
    let mut decoder: Option<AacDecoder> = None;
    let mut current_ssrc = AudioSsrc::None;
    let mut stream_resampler: Option<crate::codec::resample::StreamResampler> = None;
    let mut source_channels: u8 = 2;
    let mut output_channels: u8 = 2;

    loop {
        if state.0.lock().is_ok_and(|state| state.stopped) {
            break;
        }
        if stream.read_exact(&mut len_buf).await.is_err() {
            break;
        }
        let total_len = u16::from_be_bytes(len_buf) as usize;
        if total_len < 2 {
            break;
        }

        let mut packet = vec![0u8; total_len - 2];
        if stream.read_exact(&mut packet).await.is_err() {
            break;
        }
        if packet.len() <= RTP_HEADER_LEN + NONCE_TRAIL_LEN {
            continue;
        }

        let sequence = u32::from_be_bytes([0, packet[1] & 0x7f, packet[2], packet[3]]);
        let timestamp = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
        let ssrc_val = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);
        let ssrc = AudioSsrc::from_u32(ssrc_val);

        // Detect format change
        if ssrc != current_ssrc
            && let (Some(src_sr), Some(src_ch)) = (ssrc.sample_rate(), ssrc.channels())
        {
            current_ssrc = ssrc;
            info!(ssrc = ?ssrc, src_sr, src_ch, "Audio format detected");

            decoder = AacDecoder::new(src_sr, src_ch).ok();
            if decoder.is_none() {
                warn!("Failed to create AAC decoder for {:?}", ssrc);
                handler.on_error(&ShairplayError::Codec(CodecError::UnsupportedFormat(format!(
                    "AAC decoder init failed (ssrc={ssrc:?}, sample_rate={src_sr}, channels={src_ch})"
                ))));
            }

            let target_sr = output_config.sample_rate.unwrap_or(src_sr);
            let target_ch = output_config.max_channels.map(|max| src_ch.min(max)).unwrap_or(src_ch);

            stream_resampler = crate::codec::resample::StreamResampler::new(src_sr, target_sr, target_ch as usize);
            if stream_resampler.is_some() {
                debug!(from = src_sr, to = target_sr, "Resampler initialized");
            }

            source_channels = src_ch;
            output_channels = target_ch;

            // Signal format change to delivery thread
            let (lock, cvar) = &*state;
            let mut s = lock.lock().unwrap();
            let source_format = SourceAudioFormat {
                codec: if ssrc.is_alac() {
                    SourceAudioCodec::Alac
                } else {
                    SourceAudioCodec::Aac
                },
                bits: ssrc.bit_depth(),
                channels: Some(src_ch),
                sample_rate: Some(src_sr),
            };
            let format_changed =
                s.sample_rate != target_sr || s.channels != target_ch || s.source_format != Some(source_format);
            // RTP timestamps advance in the source clock domain even when PCM
            // is resampled to a different output rate.
            s.rtp_clock_rate = src_sr;
            s.sample_rate = target_sr;
            s.channels = target_ch;
            s.source_format = Some(source_format);
            s.format_changed |= format_changed;
            cvar.notify_all();
        }

        // Decrypt the ChaCha20-Poly1305 RTP frame.
        let Some(plaintext) = decrypt_rtp_chacha(&cipher, &packet) else {
            debug!("Audio decrypt failed");
            continue;
        };

        // Decode
        let pcm = if let Some(dec) = &mut decoder {
            dec.decode(&plaintext)
        } else {
            None
        };

        if let Some(pcm_data) = pcm {
            // Convert bytes to f32 samples for processing
            let samples: Vec<f32> = pcm_data
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect();

            // Mix down + resample to the output format.
            let samples = crate::codec::resample::mixdown_and_resample(
                samples,
                source_channels,
                output_channels,
                &mut stream_resampler,
            );

            let (lock, cvar) = &*state;
            let mut s = lock.lock().unwrap();
            s.enqueue(timestamp, sequence, samples);
            cvar.notify_all();
        }
    }
    debug!("Buffered audio receive loop ended");
}

/// Timed playout delivery thread. Wakes on condvar, delivers due frames to AudioSession.
fn delivery_loop(state: Arc<(Mutex<PlayoutState>, Condvar)>, handler: Arc<dyn AudioHandler>, clock: PtpClock) {
    let (lock, cvar) = &*state;
    let mut session: Option<Box<dyn crate::raop::AudioSession>> = None;

    loop {
        let mut s = lock.lock().unwrap();

        while !s.stopped && !s.flush_output && (s.rate == 0 || !s.anchor_valid || s.buffer.is_empty()) {
            s = cvar.wait(s).unwrap();
        }
        if s.stopped {
            break;
        }
        if s.flush_output {
            s.flush_output = false;
            s.last_sent = None;
            drop(s);
            if let Some(session) = &mut session {
                session.audio_flush();
            }
            continue;
        }

        // Lazy init or reinit session on format change
        if session.is_none() || s.format_changed {
            s.format_changed = false;
            let format = AudioFormat {
                codec: AudioCodec::Pcm,
                bits: 32,
                channels: s.channels,
                sample_rate: s.sample_rate,
                source: s.source_format,
            };
            info!(?format, "Audio session initialized");
            // Emit the previous session's stop before the replacement session
            // announces its start. Reconnected streams with the same format do
            // not take this path and therefore retain their session.
            drop(session.take());
            session = Some(handler.audio_init(format));
        }

        let sess = session.as_mut().unwrap();
        let local_now = now_ns();
        let monotonic_now = Instant::now();
        if !clock_ready(&mut s, &clock, local_now) {
            drop(cvar.wait_timeout(s, Duration::from_millis(5)).unwrap());
            continue;
        }
        let ts = s.first_timestamp().unwrap();
        let ptp = s.mapping == AnchorMapping::Ptp;
        // Both schedules use the source RTP clock. Only their origin differs.
        let advance_us = sess.playout_advance_us();
        let Some(due) = delivery_due(&s, ts, local_now, monotonic_now, advance_us) else {
            drop(cvar.wait_timeout(s, Duration::from_millis(5)).unwrap());
            continue;
        };
        let frame = s.buffer.remove(&ts).unwrap();
        s.last_sent = Some((ts, frame.sequence));
        // Once local PCM is in flight, switching time bases mid-stream would
        // invalidate queued sound. A subsequent sender anchor can resync it.
        s.pending_anchor = None;
        drop(s);
        if ptp {
            sess.audio_process_timed(&frame.samples, due);
        } else {
            sess.audio_process_buffered_local(&frame.samples, due);
        }
    }
    info!("Delivery loop ended");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> PlayoutState {
        PlayoutState {
            buffer: BTreeMap::new(),
            pending_flushes: Vec::new(),
            flush_output: false,
            last_sent: None,
            start_rtp: None,
            anchor_rtp: 123_456,
            anchor_local_ns: 42,
            anchor_valid: true,
            mapping: AnchorMapping::Ptp,
            pending_anchor: None,
            rate: 1,
            rtp_clock_rate: 48_000,
            sample_rate: 48_000,
            channels: 2,
            source_format: None,
            stopped: false,
            format_changed: false,
        }
    }

    #[test]
    fn pause_preserves_anchor_and_buffer_for_resume() {
        let mut state = state();
        state.enqueue(130_000, 5, vec![0.25, -0.25]);

        pause_playout(&mut state);

        assert_eq!(state.rate, 0);
        assert!(state.flush_output);
        assert_eq!(state.anchor_rtp, 123_456);
        assert!(state.anchor_valid);
        assert_eq!(state.buffer.len(), 1);
    }

    #[test]
    fn record_resume_waits_for_and_anchors_the_next_packet() {
        let mut state = state();
        pause_playout(&mut state);
        resume_playout(&mut state);

        assert_eq!(state.rate, 1);
        assert!(!state.anchor_valid);

        anchor_first_resumed_packet(&mut state, 240_000);

        assert!(state.anchor_valid);
        assert_eq!(state.anchor_rtp, 235_200);
        assert_eq!(state.mapping, AnchorMapping::LocalFallback);
    }

    #[test]
    fn ptp_anchor_maps_master_time_to_local_time() {
        let mut state = state();
        let clock = PtpClock::new();
        let local_now = 10_000_000_000;
        let local_to_master_offset = 90_000_000_000;
        clock.update(0x1122, local_now, local_to_master_offset, local_now);

        let (mapping, discarded) = set_rate_anchor(&mut state, &clock, 240_000, 100_500_000_000, 0x1122, 1, local_now);

        assert_eq!(mapping, AnchorMapping::Ptp);
        assert_eq!(discarded, 0);
        resume_playout(&mut state);
        assert_eq!(state.mapping, AnchorMapping::Ptp);
        assert_eq!(state.anchor_local_ns, 10_500_000_000);
    }

    #[test]
    fn future_ptp_anchor_is_not_due_until_local_anchor_time() {
        let mut state = state();
        state.anchor_rtp = 240_000;
        state.anchor_local_ns = 10_500_000_000;
        state.anchor_valid = true;

        let now = Instant::now();
        assert_eq!(delivery_due(&state, 240_000, 10_499_999_999, now, 0), None);
        assert_eq!(delivery_due(&state, 240_000, 10_500_000_000, now, 0), Some(now));
        assert_eq!(delivery_due(&state, 288_000, 11_500_000_000, now, 0), Some(now));
    }

    #[test]
    fn advance_and_delay_move_handoff_but_keep_original_due_time() {
        let mut state = state();
        state.anchor_local_ns = 10_000_000_000;
        let now = Instant::now();
        let ts = state.anchor_rtp;
        for advance in [-1_000_000i64, -5_000, 0, 10_000, 135_000, 1_000_000] {
            let handoff = state.anchor_local_ns.checked_add_signed(-advance * 1_000).unwrap();
            assert_eq!(delivery_due(&state, ts, handoff - 1, now, advance), None);
            let due = delivery_due(&state, ts, handoff, now, advance).unwrap();
            let delta = Duration::from_micros(advance.unsigned_abs());
            assert_eq!(due, if advance < 0 { now - delta } else { now + delta });
        }
    }

    #[test]
    fn new_anchor_on_same_timeline_preserves_audio_waiting_for_manual_delay() {
        let mut state = state();
        let clock = PtpClock::new();
        let now = 10_000_000_000;
        clock.update(1, now, 0, now);
        state.anchor_rtp = 0;
        state.anchor_local_ns = now;
        state.enqueue(24_000, 12, vec![0.25]);
        state.last_sent = Some((23_000, 11));
        let (_, discarded) = set_rate_anchor(&mut state, &clock, 48_000, now + 1_000_000_000, 1, 1, now);
        assert_eq!(discarded, 0);
        assert!(!state.flush_output);
        assert_eq!(frame_time_ns(&state, 24_000), i128::from(now + 500_000_000));
    }

    #[test]
    fn missing_ptp_clock_keeps_local_fallback() {
        let mut state = state();
        let local_now = 10_000_000_000;

        let (mapping, _) = set_rate_anchor(
            &mut state,
            &PtpClock::new(),
            240_000,
            100_500_000_000,
            0x1122,
            1,
            local_now,
        );

        assert_eq!(mapping, AnchorMapping::LocalFallback);
        assert_eq!(state.anchor_local_ns, local_now);
        let clock = PtpClock::new();
        assert!(!clock_ready(&mut state, &clock, local_now));
        assert!(clock_ready(&mut state, &clock, local_now + 100_000_000));
        assert_eq!(state.mapping, AnchorMapping::LocalFallback);
        assert_eq!(state.anchor_local_ns, local_now + 100_000_000);
    }

    #[test]
    fn local_playout_keeps_the_clock_wait_but_does_not_add_a_second_prefill() {
        let mut state = state();
        let clock = PtpClock::new();
        let now = 10_000_000_000;
        let mono = Instant::now();
        set_rate_anchor(&mut state, &clock, 240_000, 100_500_000_000, 7, 1, now);
        let fallback = now + 100_000_000;
        assert!(!clock_ready(&mut state, &clock, fallback - 1));
        assert!(clock_ready(&mut state, &clock, fallback));
        assert_eq!(delivery_due(&state, 240_000, fallback, mono, 120_000), Some(mono));
        // A packet 100 ms into the stream is ready for a 120 ms lookahead,
        // but the default desktop output must still wait for its due time.
        let next = 240_000 + 4_800;
        assert_eq!(delivery_due(&state, next, fallback, mono, 0), None);
        assert_eq!(
            delivery_due(&state, next, fallback, mono, 120_000),
            Some(mono + Duration::from_millis(100))
        );
        assert_eq!(delivery_due(&state, next, fallback + 100_000_000, mono, -10_000), None);
    }

    #[test]
    fn a_late_ptp_sample_can_resolve_a_pending_playback_anchor() {
        let mut state = state();
        let clock = PtpClock::new();
        let now = 10_000_000_000;
        set_rate_anchor(&mut state, &clock, 240_000, 100_500_000_000, 7, 1, now);
        assert!(clock_ready(&mut state, &clock, now + 100_000_000));
        assert!(clock_ready(&mut state, &clock, now + 150_000_000));
        assert_eq!(state.anchor_local_ns, now + 100_000_000);
        clock.update(7, now, 90_000_000_000, now);
        assert!(clock_ready(&mut state, &clock, now + 200_000_000));
        assert_eq!(state.mapping, AnchorMapping::Ptp);
        assert_eq!(state.anchor_local_ns, 10_500_000_000);
    }

    #[test]
    fn wrong_clock_epoch_cannot_make_the_entire_buffer_due() {
        let mut state = state();
        let clock = PtpClock::new();
        let now = 10_000_000_000;
        clock.update(1, now, 0, now);
        let (mapping, _) = set_rate_anchor(&mut state, &clock, 12, 300_000_000_000, 1, 1, now);
        assert_eq!(mapping, AnchorMapping::LocalFallback);
        assert!(clock_ready(&mut state, &clock, now + 100_000_000));
        assert_eq!(state.mapping, AnchorMapping::LocalFallback);
    }

    #[test]
    fn playout_uses_source_rtp_clock_rate_after_resampling() {
        let mut state = state();
        state.sample_rate = 96_000;
        state.rtp_clock_rate = 48_000;
        state.anchor_rtp = 240_000;
        state.anchor_local_ns = 10_000_000_000;

        assert_eq!(frame_time_ns(&state, 288_000), 11_000_000_000);
    }

    #[test]
    fn sequence_flush_removes_only_requested_packets_across_rollover() {
        let mut state = state();
        state.enqueue(123_456, 0x7ffffe, vec![1.0]);
        state.enqueue(124_480, 0x7fffff, vec![2.0]);
        state.flush(FlushRange::Sequences {
            from: Some(0x7fffff),
            until: 1,
        });
        state.enqueue(125_504, 0, vec![3.0]);
        state.enqueue(126_528, 1, vec![4.0]);
        assert_eq!(state.buffer.keys().copied().collect::<Vec<_>>(), [123_456, 126_528]);
        assert!(!state.flush_output);
        assert!(state.pending_flushes.is_empty());
    }

    #[test]
    fn seek_discards_packets_arriving_behind_the_new_anchor() {
        let mut state = state();
        let clock = PtpClock::new();
        let now = 10_000_000_000;
        clock.update(9, now, 0, now);
        state.last_sent = Some((123_456, 12));
        set_rate_anchor(&mut state, &clock, 140_000, now, 9, 1, now);
        assert!(state.flush_output);
        state.enqueue(139_000, 13, vec![1.0]);
        assert!(state.buffer.is_empty());
        state.enqueue(140_000, 14, vec![2.0]);
        assert_eq!(state.first_timestamp(), Some(140_000));
    }

    #[test]
    fn delivery_thread_uses_output_advance_and_flushes_while_paused() {
        use crate::raop::AudioSession;
        use std::sync::mpsc;

        #[derive(Debug, PartialEq)]
        enum Event {
            Timed,
            Flush,
            Local(Instant),
        }

        #[derive(Clone)]
        struct Output(mpsc::Sender<Event>);
        impl AudioHandler for Output {
            fn audio_init(&self, _: AudioFormat) -> Box<dyn AudioSession> {
                Box::new(self.clone())
            }
        }
        impl AudioSession for Output {
            fn audio_process(&mut self, _: &[f32]) {
                panic!("Buffered audio bypassed the scheduling callbacks");
            }
            fn playout_advance_us(&self) -> i64 {
                10_000_000
            }
            fn audio_process_timed(&mut self, _: &[f32], _: Instant) {
                self.0.send(Event::Timed).unwrap();
            }
            fn audio_process_buffered_local(&mut self, _: &[f32], due: Instant) {
                self.0.send(Event::Local(due)).unwrap();
            }
            fn audio_flush(&mut self) {
                self.0.send(Event::Flush).unwrap();
            }
        }

        let mut state = state();
        state.anchor_local_ns = now_ns() + 5_000_000_000;
        state.enqueue(state.anchor_rtp, 10, vec![0.1]);
        let shared = Arc::new((Mutex::new(state), Condvar::new()));
        let (tx, rx) = mpsc::channel();
        let delivery_state = shared.clone();
        let delivery = std::thread::spawn(move || delivery_loop(delivery_state, Arc::new(Output(tx)), PtpClock::new()));
        let wait = || rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(wait(), Event::Timed);
        pause_playout(&mut shared.0.lock().unwrap());
        shared.1.notify_all();
        assert_eq!(wait(), Event::Flush);
        let resumed = Instant::now();
        {
            let mut state = shared.0.lock().unwrap();
            resume_playout(&mut state);
            state.enqueue(125_000, 11, vec![0.2]);
            // Keep this far enough in the future that a missing advance on
            // the local branch would time out even on a busy build host.
            state.anchor_local_ns += 5_000_000_000;
        }
        shared.1.notify_all();
        assert!(matches!(wait(), Event::Local(due) if due >= resumed + Duration::from_secs(4)));
        shared.0.lock().unwrap().stopped = true;
        shared.1.notify_all();
        delivery.join().unwrap();
    }

    #[test]
    fn immediate_timestamp_flush_clears_output_and_rejects_stale_packets_across_wrap() {
        let mut state = state();
        state.anchor_rtp = u32::MAX - 1023;
        state.enqueue(state.anchor_rtp, 5, vec![1.0]);
        state.enqueue(0, 6, vec![2.0]);
        assert_eq!(state.first_timestamp(), Some(u32::MAX - 1023));
        assert_eq!(frame_time_ns(&state, 0), 42 + 21_333_333);
        state.flush(FlushRange::Timestamps {
            from: None,
            until: 2048,
        });
        assert!(state.flush_output);
        assert!(!state.anchor_valid);
        state.enqueue(1024, 7, vec![3.0]);
        state.enqueue(2048, 8, vec![4.0]);
        assert_eq!(state.first_timestamp(), Some(2048));
        assert_eq!(state.mapping, AnchorMapping::LocalFallback);
    }
}
