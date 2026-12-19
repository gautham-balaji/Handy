use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Instant;

use handy_recorder::{AudioChunk, Sink};

use crate::audio_toolkit::{
    audio::AudioVisualiser,
    constants,
    segmenter::{Cut, Segmenter, SegmenterConfig, VadTiming},
    vad::{frames_for_duration_ms, VadFrame, VoiceActivityDetector, VAD_ONSET_MS},
};

/// How 16 kHz mono frames should be filtered for one recording session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VadPolicy {
    /// Bypass VAD and forward every frame.
    Disabled,
    /// Current offline-tuned VAD profile.
    Offline,
    /// VAD profile with a longer post-speech tail for streaming-capable models.
    Streaming,
}

/// A single VAD engine plus the two hangover-tail lengths its smoothing wrapper
/// should use. The offline and streaming policies are never active
/// concurrently, so one detector is reconfigured per recording rather than
/// kept as two resident engines.
pub struct CaptureVad {
    detector: Box<dyn VoiceActivityDetector>,
    offline_hangover_frames: usize,
    streaming_hangover_frames: usize,
}

impl CaptureVad {
    pub fn new(
        detector: Box<dyn VoiceActivityDetector>,
        offline_hangover_frames: usize,
        streaming_hangover_frames: usize,
    ) -> Self {
        assert!(
            detector.frame_samples() > 0,
            "VAD frame size must be non-zero"
        );
        Self {
            detector,
            offline_hangover_frames,
            streaming_hangover_frames,
        }
    }

    /// Samples per detector frame; the recorder delivers chunks of this size.
    pub fn frame_samples(&self) -> usize {
        self.detector.frame_samples()
    }

    /// Post-speech hangover tail (in detector frames) for the given policy.
    /// `Disabled` never reaches the detector, so it maps to the offline value.
    fn hangover_for(&self, policy: VadPolicy) -> usize {
        match policy {
            VadPolicy::Streaming => self.streaming_hangover_frames,
            VadPolicy::Offline | VadPolicy::Disabled => self.offline_hangover_frames,
        }
    }
}

/// Receives spectrum levels for the recording overlay.
pub type LevelCallback = Arc<dyn Fn(Vec<f32>) + Send + Sync + 'static>;
/// Receives each 16 kHz mono frame that passes the recording's VAD policy, in
/// order. Used to feed live streaming transcription as audio arrives.
pub type AudioFrameCallback = Arc<dyn Fn(&[f32]) + Send + Sync + 'static>;

/// What a finished recording hands back.
pub struct CapturedAudio {
    /// 16 kHz mono samples that passed the VAD policy.
    pub samples: Vec<f32>,
    /// Every sample received (pre-VAD) was exactly zero, e.g. a muted mic.
    /// False when no audio arrived at all.
    pub input_silent: bool,
    /// handy-voice: what the [`OnsetProbe`] answered when the speech in
    /// `samples` began. Always `None` without segmenting.
    pub onset: Option<u64>,
    /// The detector the recording borrowed, for the next one.
    pub vad: CaptureVad,
}

/// handy-voice: one utterance cut from a session recording.
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    /// 0, 1, 2, ... in recording order; dropped blips take no number.
    pub seq: u64,
    /// 16 kHz mono samples that passed the VAD policy.
    pub samples: Vec<f32>,
    /// What the [`OnsetProbe`] answered when this utterance's speech began.
    pub onset: Option<u64>,
    /// When this utterance's first speech frame arrived. `None` when not
    /// known (the words after the last pause, handed over at stop).
    pub speech_start: Option<Instant>,
    /// When its last speech frame arrived, before the pause that cut it
    /// (not the cut itself, which comes a pause later).
    pub speech_end: Option<Instant>,
    /// Why it ended. `None` when nothing cut it (the words after the last
    /// pause, handed over at stop).
    pub cut: Option<Cut>,
}

/// handy-voice: asked once per utterance, when its first speech arrives. Its
/// answer travels with the utterance's [`Segment`] (Handy records the
/// foreground window there, for the session focus guard).
pub type OnsetProbe = Arc<dyn Fn() -> Option<u64> + Send + Sync + 'static>;

/// A session recording's cutter and where its segments go.
struct Segmenting {
    segmenter: Segmenter,
    segments: mpsc::Sender<Segment>,
    next_seq: u64,
    probe: Option<OnsetProbe>,
    /// The probe's answer for the utterance being collected.
    onset: Option<u64>,
    /// When the utterance being collected began and last had speech.
    speech_start: Option<Instant>,
    last_speech: Option<Instant>,
}

/// One recording's consumer of 16 kHz mono audio from handy-recorder. Runs on
/// the recorder's delivery thread, never the real-time audio thread, so it
/// can run VAD inline. Chunks are exactly one VAD frame long.
pub struct CaptureSink {
    vad: CaptureVad,
    policy: VadPolicy,
    visualizer: AudioVisualiser,
    on_levels: LevelCallback,
    on_audio: AudioFrameCallback,
    /// Signalled on the first chunk: the device is delivering audio. Silence
    /// counts; readiness is not speech.
    ready: Option<mpsc::Sender<()>>,
    samples: Vec<f32>,
    heard_sound: bool,
    /// Session mode only: cuts `samples` into utterances while recording.
    segmenting: Option<Segmenting>,
    /// Standby only: see [`CaptureSink::quiet`].
    quiet: bool,
    /// Standby only: see [`CaptureSink::count_blips`].
    blips: Option<Arc<AtomicU64>>,
}

/// Spectrum window at 16 kHz: 32 ms, near the overlay's ~30 Hz refresh.
const VISUALIZER_WINDOW: usize = 512;
const VISUALIZER_BUCKETS: usize = 16;

impl CaptureSink {
    /// A sink for one recording. Resets the detector and applies the policy's
    /// hangover tail, so no state carries over from the previous recording.
    pub fn new(
        mut vad: CaptureVad,
        policy: VadPolicy,
        on_levels: LevelCallback,
        on_audio: AudioFrameCallback,
        ready: mpsc::Sender<()>,
    ) -> Self {
        if policy != VadPolicy::Disabled {
            let hangover = vad.hangover_for(policy);
            vad.detector.set_hangover_frames(hangover);
            vad.detector.reset();
        }
        Self {
            vad,
            policy,
            visualizer: AudioVisualiser::new(
                constants::WHISPER_SAMPLE_RATE,
                VISUALIZER_WINDOW,
                VISUALIZER_BUCKETS,
                400.0,
                4000.0,
            ),
            on_levels,
            on_audio,
            ready: Some(ready),
            samples: Vec::new(),
            heard_sound: false,
            segmenting: None,
            quiet: false,
            blips: None,
        }
    }

    /// handy-voice session mode: cut the recording into utterances as it
    /// runs and send each on `segments`. The recorder keeps running across
    /// cuts and the detector is not reset, so no audio is lost between
    /// segments. `finish` returns only what follows the last cut. `probe`, if
    /// given, is asked when each utterance's speech begins.
    pub fn with_segments(
        mut self,
        config: SegmenterConfig,
        segments: mpsc::Sender<Segment>,
        probe: Option<OnsetProbe>,
    ) -> Self {
        let frame_samples = self.vad.frame_samples();
        let timing = VadTiming {
            frame_samples,
            onset_frames: frames_for_duration_ms(VAD_ONSET_MS, frame_samples),
            hangover_frames: match self.policy {
                VadPolicy::Disabled => 0,
                policy => self.vad.hangover_for(policy),
            },
        };
        self.segmenting = Some(Segmenting {
            segmenter: Segmenter::new(config, timing),
            segments,
            next_seq: 0,
            probe,
            onset: None,
            speech_start: None,
            last_speech: None,
        });
        self
    }

    /// handy-voice standby: nobody is dictating, so nothing leaves this sink
    /// but its segments. No spectrum levels, no live audio feed, and no log
    /// line that would record when someone was talking.
    pub fn quiet(mut self) -> Self {
        self.quiet = true;
        self
    }

    /// handy-voice standby: adds 1 to `counter` for every utterance dropped as
    /// too short, which a quiet sink does not log.
    pub fn count_blips(mut self, counter: Arc<AtomicU64>) -> Self {
        self.blips = Some(counter);
        self
    }

    /// handy-voice: starts a session recording (after `with_segments`) with
    /// `samples` already heard, so an utterance that straddles the switch from
    /// standby stays in one piece. They count as speech, and `onset` is the
    /// probe's answer from when that speech began. The probe is still asked,
    /// because it also tells the session that speech was heard.
    pub fn with_seed(mut self, samples: &[f32], onset: Option<u64>) -> Self {
        for (i, frame) in samples.chunks(self.vad.frame_samples()).enumerate() {
            self.samples.extend_from_slice(frame);
            self.segment(true, frame.len());
            if i == 0 {
                if let Some(seg) = self.segmenting.as_mut() {
                    seg.onset = onset;
                }
            }
        }
        self
    }

    /// The detector, from a sink that never recorded (its start failed).
    pub fn into_vad(self) -> CaptureVad {
        self.vad
    }

    /// Hands back the recording and the detector. Logs what VAD still held
    /// back when the recording stopped.
    pub fn finish(self) -> CapturedAudio {
        // Diagnostic for audio still withheld when capture stopped; it is not
        // conclusive in either direction.
        if self.policy != VadPolicy::Disabled && !self.quiet {
            if let Some(report) = self.vad.detector.tail_report() {
                log::debug!(
                    "VAD at stop: withheld tail {} frames (~{}ms, {} voiced), in_speech={}, onset_counter={}, hangover_counter={}",
                    report.withheld_frames,
                    report.withheld_frames * self.vad.frame_samples() * 1000
                        / constants::WHISPER_SAMPLE_RATE as usize,
                    report.withheld_voiced_frames,
                    report.in_speech,
                    report.onset_counter,
                    report.hangover_counter
                );
            }
        }
        CapturedAudio {
            samples: self.samples,
            // `ready` is spent on the first chunk, so `None` means audio came.
            input_silent: self.ready.is_none() && !self.heard_sound,
            onset: self.segmenting.and_then(|seg| seg.onset),
            vad: self.vad,
        }
    }

    fn emit(samples: &mut Vec<f32>, on_audio: Option<&AudioFrameCallback>, frame: &[f32]) {
        samples.extend_from_slice(frame);
        if let Some(on_audio) = on_audio {
            on_audio(frame);
        }
    }

    /// Session mode: tell the segmenter what this frame was and, on a cut,
    /// move the collected samples out as one segment (or drop a blip).
    fn segment(&mut self, speech: bool, len: usize) {
        let Some(seg) = self.segmenting.as_mut() else {
            return;
        };
        // `len` samples were just emitted onto an empty buffer: this
        // utterance's speech begins here.
        if speech {
            let now = Instant::now();
            if self.samples.len() == len {
                seg.onset = seg.probe.as_ref().and_then(|probe| probe());
                seg.speech_start = Some(now);
            }
            seg.last_speech = Some(now);
        }
        let Some(cut) = seg.segmenter.push(speech, len) else {
            return;
        };
        let samples = std::mem::take(&mut self.samples);
        let onset = seg.onset.take();
        let speech_start = seg.speech_start.take();
        let speech_end = seg.last_speech.take();
        if !cut.keeps_audio() {
            if let Some(blips) = &self.blips {
                blips.fetch_add(1, Ordering::Relaxed);
            }
            if !self.quiet {
                log::debug!("Session: dropped a {}-sample blip", samples.len());
            }
            return;
        }
        let seq = seg.next_seq;
        seg.next_seq += 1;
        if !self.quiet {
            log::debug!(
                "Session: segment {} ({} samples, {:?})",
                seq,
                samples.len(),
                cut
            );
        }
        let sent = seg.segments.send(Segment {
            seq,
            samples,
            onset,
            speech_start,
            speech_end,
            cut: Some(cut),
        });
        if sent.is_err() && !self.quiet {
            log::warn!("Session: segment {} has no receiver; dropped", seq);
        }
    }
}

impl Sink for CaptureSink {
    fn process_chunk(&mut self, chunk: AudioChunk<'_>) {
        if let Some(ready) = self.ready.take() {
            let _ = ready.send(());
        }
        if !self.heard_sound && !chunk.is_digital_silence() {
            self.heard_sound = true;
        }

        // Mono by construction: the recorder mixes down or picks one channel.
        let real = &chunk.samples[..chunk.valid_frames];
        if !self.quiet {
            if let Some(levels) = self.visualizer.feed(real) {
                (self.on_levels)(levels);
            }
        }
        let on_audio = (!self.quiet).then_some(&self.on_audio);

        if self.policy == VadPolicy::Disabled {
            Self::emit(&mut self.samples, on_audio, real);
            self.segment(true, real.len());
            return;
        }

        // The detector needs whole frames, so the final chunk goes in with its
        // zero padding; at most one frame of silence reaches the recording.
        let (speech, len) = match self
            .vad
            .detector
            .push_frame(chunk.samples)
            .unwrap_or(VadFrame::Speech(chunk.samples))
        {
            VadFrame::Speech(frame) => {
                Self::emit(&mut self.samples, on_audio, frame);
                (true, frame.len())
            }
            VadFrame::Noise => (false, chunk.samples.len()),
        };
        self.segment(speech, len);
    }
}

#[cfg(test)]
mod tests;
