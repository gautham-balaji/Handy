//! handy-voice: cuts one continuous session recording into utterances.
//!
//! The segmenter is a pure state machine with no I/O. The capture sink feeds it
//! one call per detector frame, after `SmoothedVad` has decided the frame:
//! `push(true, n)` for a `Speech` output of `n` samples (the onset burst carries
//! the pre-roll, so it can be longer than one frame), `push(false, n)` for a
//! dropped `Noise` frame. It answers when the samples collected so far form a
//! finished utterance.

use crate::audio_toolkit::constants::WHISPER_SAMPLE_RATE;

/// How far past `max_utterance_ms` an utterance may run while waiting for a
/// pause before it is cut mid-speech.
pub const HARD_CUT_GRACE_MS: u64 = 5_000;

/// Session timing, in the units of the `session_*` settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmenterConfig {
    /// Silence after speech that ends an utterance. Counted from the end of
    /// speech, so the detector's hangover tail is part of it.
    pub silence_ms: u64,
    /// Utterances with less voiced audio than this are dropped (clicks,
    /// coughs).
    pub min_speech_ms: u64,
    /// Past this length the utterance is cut at the next pause; past this
    /// plus [`HARD_CUT_GRACE_MS`] it is cut mid-speech.
    pub max_utterance_ms: u64,
}

impl Default for SegmenterConfig {
    fn default() -> Self {
        Self {
            silence_ms: 1200,
            min_speech_ms: 300,
            max_utterance_ms: 45_000,
        }
    }
}

/// The smoothing the detector applies, in detector frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VadTiming {
    pub frame_samples: usize,
    /// Consecutive voiced frames that start speech; all of them arrive in the
    /// onset burst.
    pub onset_frames: usize,
    /// Unvoiced frames still emitted as speech after speech ends.
    pub hangover_frames: usize,
}

/// Why the samples collected since the last cut are finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cut {
    /// Silence reached `silence_ms`: a finished utterance.
    Pause,
    /// Past `max_utterance_ms`, cut at the first pause.
    MaxLength,
    /// Past `max_utterance_ms` + [`HARD_CUT_GRACE_MS`] with no pause, cut
    /// mid-speech.
    HardCut,
    /// Silence reached `silence_ms` but the utterance held less than
    /// `min_speech_ms` of voice: drop its samples.
    Blip,
}

impl Cut {
    /// True when the samples should be transcribed, false when dropped.
    pub fn keeps_audio(self) -> bool {
        !matches!(self, Cut::Blip)
    }
}

pub struct Segmenter {
    frame_samples: usize,
    onset_samples: usize,
    hangover_samples: usize,
    /// `Noise` samples after the hangover that complete `silence_ms`.
    noise_needed: usize,
    min_speech: usize,
    max_len: usize,
    hard_len: usize,

    /// Samples emitted (speech) since the last cut.
    len: usize,
    /// Voiced samples since the last cut: speech minus the hangover tail and
    /// the pre-roll.
    voiced: usize,
    /// `Noise` samples since the last speech output.
    noise_run: usize,
    in_speech: bool,
}

fn ms_to_samples(ms: u64) -> usize {
    (ms * u64::from(WHISPER_SAMPLE_RATE) / 1000) as usize
}

impl Segmenter {
    pub fn new(config: SegmenterConfig, timing: VadTiming) -> Self {
        let frame_samples = timing.frame_samples.max(1);
        let hangover_samples = timing.hangover_frames * frame_samples;
        let max_len = ms_to_samples(config.max_utterance_ms);
        Self {
            frame_samples,
            onset_samples: timing.onset_frames.max(1) * frame_samples,
            hangover_samples,
            noise_needed: ms_to_samples(config.silence_ms).saturating_sub(hangover_samples),
            min_speech: ms_to_samples(config.min_speech_ms),
            max_len,
            hard_len: max_len + ms_to_samples(HARD_CUT_GRACE_MS),
            len: 0,
            voiced: 0,
            noise_run: 0,
            in_speech: false,
        }
    }

    /// Feeds one detector decision. `samples` is the length of the `Speech`
    /// output, or of the dropped frame for `Noise`. Returns a cut when the
    /// samples emitted since the previous cut, this one included, are done.
    pub fn push(&mut self, speech: bool, samples: usize) -> Option<Cut> {
        if speech {
            // The first output of a speech run is the onset burst: pre-roll
            // plus the onset frames. Only the onset frames are voice.
            let voiced = if self.in_speech {
                self.frame_samples
            } else {
                self.onset_samples
            };
            self.in_speech = true;
            self.len += samples;
            self.voiced += voiced.min(samples);
            self.noise_run = 0;
            if self.len >= self.hard_len {
                return Some(self.cut(Cut::HardCut));
            }
            return None;
        }

        if self.in_speech {
            // Speech ends only after the full hangover tail, which was
            // emitted as speech but holds no voice.
            self.in_speech = false;
            self.voiced = self.voiced.saturating_sub(self.hangover_samples);
        }
        if self.len == 0 {
            // Idle: nothing collected to cut.
            return None;
        }
        // Onset frames of the next utterance arrive as `Noise` until onset
        // completes, so they count here; their audio is not lost, it comes
        // back in the next onset burst.
        self.noise_run += samples;
        if self.len >= self.max_len {
            return Some(self.cut(Cut::MaxLength));
        }
        if self.noise_run >= self.noise_needed {
            let cut = if self.voiced >= self.min_speech {
                Cut::Pause
            } else {
                Cut::Blip
            };
            return Some(self.cut(cut));
        }
        None
    }

    fn cut(&mut self, cut: Cut) -> Cut {
        self.len = 0;
        self.voiced = 0;
        self.noise_run = 0;
        cut
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_toolkit::vad::{SmoothedVad, VadFrame, VoiceActivityDetector};

    /// 10 ms frames make every duration below land on a frame edge.
    const FRAME: usize = 160;
    const FRAME_MS: u64 = 10;
    /// The real offline profile in 10 ms frames: 450 ms pre-roll and
    /// hangover, 60 ms onset.
    const PREFILL: usize = 45;
    const HANGOVER: usize = 45;
    const ONSET: usize = 6;

    /// Voiced when the frame's first sample is non-zero.
    struct Scripted;

    impl VoiceActivityDetector for Scripted {
        fn push_frame<'a>(&'a mut self, frame: &'a [f32]) -> anyhow::Result<VadFrame<'a>> {
            Ok(if frame[0] != 0.0 {
                VadFrame::Speech(frame)
            } else {
                VadFrame::Noise
            })
        }

        fn frame_samples(&self) -> usize {
            FRAME
        }
    }

    #[derive(Clone, Copy)]
    enum Part {
        Voice(u64),
        Silence(u64),
    }
    use Part::{Silence, Voice};

    /// Runs a voice/silence script through the real `SmoothedVad` and the
    /// segmenter. Returns each cut with the time (ms) at the end of the frame
    /// that caused it, plus the emitted and cut sample totals.
    fn run(config: SegmenterConfig, script: &[Part]) -> (Vec<(u64, Cut)>, usize, usize) {
        let mut vad = SmoothedVad::new(Box::new(Scripted), PREFILL, HANGOVER, ONSET);
        let mut seg = Segmenter::new(
            config,
            VadTiming {
                frame_samples: FRAME,
                onset_frames: ONSET,
                hangover_frames: HANGOVER,
            },
        );
        let voice = [1.0_f32; FRAME];
        let silence = [0.0_f32; FRAME];
        let mut cuts = Vec::new();
        let (mut emitted, mut in_cuts, mut pending) = (0, 0, 0);
        let mut t = 0;
        for part in script {
            let (frame, ms) = match *part {
                Voice(ms) => (&voice, ms),
                Silence(ms) => (&silence, ms),
            };
            for _ in 0..ms / FRAME_MS {
                t += FRAME_MS;
                let (speech, n) = match vad.push_frame(frame).unwrap() {
                    VadFrame::Speech(out) => (true, out.len()),
                    VadFrame::Noise => (false, FRAME),
                };
                if speech {
                    emitted += n;
                    pending += n;
                }
                if let Some(cut) = seg.push(speech, n) {
                    cuts.push((t, cut));
                    in_cuts += pending;
                    pending = 0;
                }
            }
        }
        (cuts, emitted, in_cuts)
    }

    /// Name, config, script, expected cuts.
    type Case<'a> = (&'a str, SegmenterConfig, &'a [Part], &'a [(u64, Cut)]);

    fn cfg() -> SegmenterConfig {
        SegmenterConfig::default()
    }

    #[test]
    fn default_is_the_owner_profile() {
        assert_eq!(
            cfg(),
            SegmenterConfig {
                silence_ms: 1200,
                min_speech_ms: 300,
                max_utterance_ms: 45_000,
            }
        );
    }

    #[test]
    fn cuts_by_script() {
        let short_max = SegmenterConfig {
            max_utterance_ms: 2_000,
            ..cfg()
        };
        #[rustfmt::skip]
        let table: &[Case] = &[
            ("silence alone never cuts",
                cfg(), &[Silence(5_000)], &[]),
            ("cuts at exactly 1200 ms of silence",
                cfg(), &[Voice(1_000), Silence(1_200)], &[(2_200, Cut::Pause)]),
            ("1190 ms of silence is not yet a pause",
                cfg(), &[Voice(1_000), Silence(1_190)], &[]),
            ("no cut at 1100 ms when speech resumes",
                cfg(), &[Voice(1_000), Silence(1_100), Voice(500), Silence(1_200)],
                &[(3_800, Cut::Pause)]),
            ("a 900 ms mid-sentence pause does not split",
                cfg(), &[Voice(1_500), Silence(900), Voice(1_500), Silence(1_500)],
                &[(5_100, Cut::Pause)]),
            ("two sentences split at a long pause",
                cfg(), &[Voice(1_000), Silence(2_000), Voice(800), Silence(1_200)],
                &[(2_200, Cut::Pause), (5_000, Cut::Pause)]),
            ("a 100 ms click is dropped",
                cfg(), &[Silence(500), Voice(100), Silence(2_000)], &[(1_800, Cut::Blip)]),
            ("290 ms of voice is a blip",
                cfg(), &[Voice(290), Silence(1_200)], &[(1_490, Cut::Blip)]),
            ("300 ms of voice is speech",
                cfg(), &[Voice(300), Silence(1_200)], &[(1_500, Cut::Pause)]),
            ("short bursts add up within one utterance",
                cfg(), &[Voice(200), Silence(500), Voice(200), Silence(1_200)],
                &[(2_100, Cut::Pause)]),
            ("past max, cut at the first pause",
                short_max, &[Voice(2_500), Silence(1_200)], &[(2_960, Cut::MaxLength)]),
            ("past max with no pause, hard cut after the grace",
                short_max, &[Voice(8_000), Silence(1_200)],
                &[(7_000, Cut::HardCut), (9_200, Cut::Pause)]),
        ];
        for (name, config, script, expected) in table {
            let (cuts, _, _) = run(*config, script);
            assert_eq!(cuts, *expected, "{name}");
        }
    }

    #[test]
    fn cuts_account_for_every_emitted_sample() {
        let script = [
            Voice(1_000),
            Silence(2_000),
            Voice(300),
            Silence(900),
            Voice(400),
            Silence(1_200),
        ];
        let (cuts, emitted, in_cuts) = run(cfg(), &script);
        assert_eq!(cuts.len(), 2);
        assert!(emitted > 0);
        assert_eq!(in_cuts, emitted);
    }

    #[test]
    fn silence_shorter_than_the_hangover_cuts_on_the_first_noise_frame() {
        let config = SegmenterConfig {
            silence_ms: 200,
            ..cfg()
        };
        // 450 ms hangover already exceeds 200 ms; the first `Noise` frame
        // after it ends the utterance.
        let (cuts, _, _) = run(config, &[Voice(1_000), Silence(1_000)]);
        assert_eq!(cuts, [(1_460, Cut::Pause)]);
    }

    #[test]
    fn only_blips_drop_audio() {
        assert!(Cut::Pause.keeps_audio());
        assert!(Cut::MaxLength.keeps_audio());
        assert!(Cut::HardCut.keeps_audio());
        assert!(!Cut::Blip.keeps_audio());
    }
}
