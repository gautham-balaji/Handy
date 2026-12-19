use super::{
    AudioFrameCallback, CaptureSink, CaptureVad, LevelCallback, OnsetProbe, Segment, VadPolicy,
};
use crate::audio_toolkit::segmenter::{Cut, SegmenterConfig};
use crate::audio_toolkit::vad::{VadFrame, VoiceActivityDetector};
use handy_recorder::{AudioChunk, Sink};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// Keeps frames whose first sample is non-zero, and records how the sink
/// configured it.
#[derive(Default)]
struct ScriptedVad {
    frame_samples: usize,
    hangover: Arc<Mutex<Option<usize>>>,
    resets: Arc<Mutex<usize>>,
}

impl VoiceActivityDetector for ScriptedVad {
    fn push_frame<'a>(&'a mut self, frame: &'a [f32]) -> anyhow::Result<VadFrame<'a>> {
        Ok(if frame[0] != 0.0 {
            VadFrame::Speech(frame)
        } else {
            VadFrame::Noise
        })
    }

    fn frame_samples(&self) -> usize {
        self.frame_samples
    }

    fn set_hangover_frames(&mut self, frames: usize) {
        *self.hangover.lock().unwrap() = Some(frames);
    }

    fn reset(&mut self) {
        *self.resets.lock().unwrap() += 1;
    }
}

const FRAME: usize = 4;

struct Harness {
    sink: CaptureSink,
    ready: mpsc::Receiver<()>,
    fed: Arc<Mutex<Vec<f32>>>,
    hangover: Arc<Mutex<Option<usize>>>,
    resets: Arc<Mutex<usize>>,
}

fn harness(policy: VadPolicy) -> Harness {
    let vad = ScriptedVad {
        frame_samples: FRAME,
        ..Default::default()
    };
    let hangover = Arc::clone(&vad.hangover);
    let resets = Arc::clone(&vad.resets);
    let fed = Arc::new(Mutex::new(Vec::new()));
    let on_audio: AudioFrameCallback = {
        let fed = Arc::clone(&fed);
        Arc::new(move |frame: &[f32]| fed.lock().unwrap().extend_from_slice(frame))
    };
    let on_levels: LevelCallback = Arc::new(|_| {});
    let (ready_tx, ready) = mpsc::channel();
    let sink = CaptureSink::new(
        CaptureVad::new(Box::new(vad), 10, 20),
        policy,
        on_levels,
        on_audio,
        ready_tx,
    );
    Harness {
        sink,
        ready,
        fed,
        hangover,
        resets,
    }
}

fn chunk(samples: &[f32], valid_frames: usize) -> AudioChunk<'_> {
    AudioChunk {
        samples,
        sample_rate: 16_000,
        channels: 1,
        valid_frames,
    }
}

#[test]
fn readiness_fires_once_on_the_first_chunk() {
    let mut h = harness(VadPolicy::Disabled);
    assert!(h.ready.try_recv().is_err());

    h.sink.process_chunk(chunk(&[0.0; FRAME], FRAME));
    h.sink.process_chunk(chunk(&[0.0; FRAME], FRAME));

    assert!(h.ready.try_recv().is_ok());
    // The sender is gone after the first chunk, so a second signal can't come.
    assert_eq!(h.ready.try_recv(), Err(mpsc::TryRecvError::Disconnected));
}

#[test]
fn readiness_waiter_wakes_when_a_recording_ends_without_audio() {
    let h = harness(VadPolicy::Offline);
    let _ = h.sink.finish();
    assert!(h.ready.recv().is_err());
}

#[test]
fn disabled_vad_keeps_every_real_sample_and_drops_padding() {
    let mut h = harness(VadPolicy::Disabled);
    h.sink.process_chunk(chunk(&[1.0, 0.0, 2.0, 0.0], FRAME));
    // Final chunk: one real frame, three of zero padding.
    h.sink.process_chunk(chunk(&[3.0, 0.0, 0.0, 0.0], 1));

    let expected = vec![1.0, 0.0, 2.0, 0.0, 3.0];
    assert_eq!(*h.fed.lock().unwrap(), expected);
    assert_eq!(h.sink.finish().samples, expected);
    assert_eq!(
        *h.resets.lock().unwrap(),
        0,
        "a disabled policy leaves VAD alone"
    );
}

#[test]
fn a_recording_of_only_zeros_is_silent_input() {
    let mut h = harness(VadPolicy::Offline);
    h.sink.process_chunk(chunk(&[0.0; FRAME], FRAME));
    h.sink.process_chunk(chunk(&[0.0; FRAME], FRAME));
    assert!(h.sink.finish().input_silent);
}

#[test]
fn a_recording_stopped_before_any_audio_is_not_silent_input() {
    // A quick tap that ends before the device delivers its first chunk says
    // nothing about the microphone.
    let h = harness(VadPolicy::Offline);
    assert!(!h.sink.finish().input_silent);
}

#[test]
fn sound_counts_even_when_vad_drops_it() {
    let mut h = harness(VadPolicy::Offline);
    // Noise to the detector (its first sample is zero), but not silence.
    h.sink.process_chunk(chunk(&[0.0, 0.01, 0.0, 0.0], FRAME));
    let captured = h.sink.finish();
    assert!(captured.samples.is_empty());
    assert!(!captured.input_silent);
}

#[test]
fn vad_keeps_speech_frames_only() {
    let mut h = harness(VadPolicy::Offline);
    h.sink.process_chunk(chunk(&[1.0; FRAME], FRAME));
    h.sink.process_chunk(chunk(&[0.0; FRAME], FRAME));
    h.sink.process_chunk(chunk(&[2.0; FRAME], FRAME));

    let expected = [[1.0; FRAME], [2.0; FRAME]].concat();
    assert_eq!(*h.fed.lock().unwrap(), expected);
    assert_eq!(h.sink.finish().samples, expected);
}

#[test]
fn each_recording_resets_the_detector_with_its_policys_hangover() {
    let offline = harness(VadPolicy::Offline);
    assert_eq!(*offline.hangover.lock().unwrap(), Some(10));
    assert_eq!(*offline.resets.lock().unwrap(), 1);

    let streaming = harness(VadPolicy::Streaming);
    assert_eq!(*streaming.hangover.lock().unwrap(), Some(20));
    assert_eq!(*streaming.resets.lock().unwrap(), 1);
}

#[test]
fn finish_returns_the_detector_for_the_next_recording() {
    let h = harness(VadPolicy::Offline);
    let captured = h.sink.finish();
    assert_eq!(captured.vad.frame_samples(), FRAME);
    assert_eq!(captured.vad.hangover_for(VadPolicy::Streaming), 20);
}

// handy-voice session mode. The harness detector has a 10-frame (40-sample)
// offline hangover but applies no smoothing itself; at 16 kHz, 5 ms is 80
// samples, so a 5 ms pause is 40 samples (10 frames) of `Noise` after the
// hangover the segmenter assumes.

fn session(min_speech_ms: u64) -> (Harness, mpsc::Receiver<Segment>) {
    let mut h = harness(VadPolicy::Offline);
    let (tx, rx) = mpsc::channel();
    let config = SegmenterConfig {
        silence_ms: 5,
        min_speech_ms,
        max_utterance_ms: 45_000,
    };
    h.sink = h.sink.with_segments(config, tx, None);
    (h, rx)
}

fn feed(h: &mut Harness, value: f32, frames: usize) {
    for _ in 0..frames {
        h.sink.process_chunk(chunk(&[value; FRAME], FRAME));
    }
}

fn frames_of(values: &[f32]) -> Vec<f32> {
    values.iter().flat_map(|&v| [v; FRAME]).collect()
}

/// A segment without its speech times, which tests compare separately.
fn untimed(segment: Segment) -> Segment {
    Segment {
        speech_start: None,
        speech_end: None,
        ..segment
    }
}

#[test]
fn segments_carry_when_their_speech_began_and_ended() {
    let (mut h, rx) = session(0);
    let before = Instant::now();
    feed(&mut h, 1.0, 2);
    let after_first = Instant::now();
    // The cut comes a pause after the speech; the end time does not.
    std::thread::sleep(Duration::from_millis(20));
    feed(&mut h, 0.0, 10);
    feed(&mut h, 2.0, 2);
    feed(&mut h, 0.0, 10);

    let segments: Vec<Segment> = rx.try_iter().collect();
    assert_eq!(segments.len(), 2);
    let times = |s: &Segment| (s.speech_start.unwrap(), s.speech_end.unwrap());
    let (start0, end0) = times(&segments[0]);
    let (start1, end1) = times(&segments[1]);
    assert!(before <= start0 && start0 <= end0);
    assert!(
        end0 <= after_first,
        "the end is the last speech, not the cut"
    );
    assert!(end0 + Duration::from_millis(20) <= start1);
    assert!(start1 <= end1);
}

#[test]
fn segments_carry_every_emitted_sample_in_order() {
    let (mut h, rx) = session(0);
    feed(&mut h, 1.0, 1);
    feed(&mut h, 2.0, 1);
    feed(&mut h, 3.0, 1);
    feed(&mut h, 0.0, 10); // pause: first cut
    feed(&mut h, 4.0, 1);
    feed(&mut h, 5.0, 1);
    feed(&mut h, 0.0, 3); // too short to cut
    feed(&mut h, 6.0, 1);
    feed(&mut h, 0.0, 10); // pause: second cut
    feed(&mut h, 7.0, 1);
    feed(&mut h, 8.0, 1); // still speaking at stop

    let segments: Vec<Segment> = rx.try_iter().map(untimed).collect();
    let remainder = h.sink.finish().samples;
    assert_eq!(
        segments,
        [
            Segment {
                seq: 0,
                samples: frames_of(&[1.0, 2.0, 3.0]),
                onset: None,
                speech_start: None,
                speech_end: None,
                cut: Some(Cut::Pause),
            },
            Segment {
                seq: 1,
                samples: frames_of(&[4.0, 5.0, 6.0]),
                onset: None,
                speech_start: None,
                speech_end: None,
                cut: Some(Cut::Pause),
            },
        ]
    );
    assert_eq!(remainder, frames_of(&[7.0, 8.0]));

    // Contiguous: the segments and the remainder are exactly what was
    // emitted, with nothing lost or repeated at a cut.
    let mut joined: Vec<f32> = segments.into_iter().flat_map(|s| s.samples).collect();
    joined.extend(remainder);
    assert_eq!(joined, *h.fed.lock().unwrap());
}

#[test]
fn a_blip_is_dropped_and_takes_no_sequence_number() {
    // 5 ms is 80 samples of voice, after the 40-sample hangover estimate.
    let (mut h, rx) = session(5);
    feed(&mut h, 1.0, 1);
    feed(&mut h, 0.0, 10);
    feed(&mut h, 2.0, 40);
    feed(&mut h, 0.0, 10);

    let segments: Vec<Segment> = rx.try_iter().map(untimed).collect();
    assert_eq!(
        segments,
        [Segment {
            seq: 0,
            samples: vec![2.0; 40 * FRAME],
            onset: None,
            speech_start: None,
            speech_end: None,
            cut: Some(Cut::Pause),
        }]
    );
    assert!(h.sink.finish().samples.is_empty());
}

#[test]
fn segmenting_never_resets_the_detector_between_cuts() {
    let (mut h, rx) = session(0);
    for _ in 0..3 {
        feed(&mut h, 1.0, 2);
        feed(&mut h, 0.0, 10);
    }
    assert_eq!(rx.try_iter().count(), 3);
    assert_eq!(*h.resets.lock().unwrap(), 1, "only the sink's own start");
}

#[test]
fn a_closed_segment_channel_does_not_stop_the_recording() {
    let (mut h, rx) = session(0);
    drop(rx);
    feed(&mut h, 1.0, 2);
    feed(&mut h, 0.0, 10);
    feed(&mut h, 2.0, 1);
    assert_eq!(h.sink.finish().samples, vec![2.0; FRAME]);
}

#[test]
fn without_segments_a_long_pause_does_not_cut() {
    let mut h = harness(VadPolicy::Offline);
    feed(&mut h, 1.0, 2);
    feed(&mut h, 0.0, 100);
    feed(&mut h, 2.0, 1);
    assert_eq!(h.sink.finish().samples, frames_of(&[1.0, 1.0, 2.0]));
}

#[test]
fn each_segment_carries_the_probe_answer_from_its_own_onset() {
    let mut h = harness(VadPolicy::Offline);
    let (tx, rx) = mpsc::channel();
    let asked = Arc::new(Mutex::new(0u64));
    let probe: OnsetProbe = {
        let asked = Arc::clone(&asked);
        Arc::new(move || {
            let mut n = asked.lock().unwrap();
            *n += 1;
            Some(*n * 10)
        })
    };
    let config = SegmenterConfig {
        silence_ms: 5,
        min_speech_ms: 5,
        max_utterance_ms: 45_000,
    };
    h.sink = h.sink.with_segments(config, tx, Some(probe));

    feed(&mut h, 1.0, 40); // utterance: probe answers 10
    feed(&mut h, 0.0, 3);
    feed(&mut h, 1.0, 5); // same utterance: not asked again
    feed(&mut h, 0.0, 10);
    feed(&mut h, 2.0, 1); // blip: probe answers 20, then dropped
    feed(&mut h, 0.0, 10);
    feed(&mut h, 3.0, 40); // utterance: probe answers 30
    feed(&mut h, 0.0, 10);

    let onsets: Vec<_> = rx.try_iter().map(|s| (s.seq, s.onset)).collect();
    assert_eq!(onsets, [(0, Some(10)), (1, Some(30))]);
    assert_eq!(*asked.lock().unwrap(), 3);
}

// handy-voice standby.

/// 5 ms of silence cuts, and 25 ms (400 samples, 100 frames) is the length
/// cap. The hard cut comes 5 s (20,000 frames) later.
fn capped(max_utterance_ms: u64) -> (Harness, mpsc::Receiver<Segment>) {
    let mut h = harness(VadPolicy::Offline);
    let (tx, rx) = mpsc::channel();
    let config = SegmenterConfig {
        silence_ms: 5,
        min_speech_ms: 0,
        max_utterance_ms,
    };
    h.sink = h.sink.with_segments(config, tx, None);
    (h, rx)
}

#[test]
fn segments_carry_their_cut() {
    let (mut h, rx) = capped(25);
    feed(&mut h, 1.0, 2);
    feed(&mut h, 0.0, 10); // a pause
    feed(&mut h, 2.0, 101);
    feed(&mut h, 0.0, 1); // the first silence past the cap
    feed(&mut h, 3.0, 20_100); // no silence at all

    let cuts: Vec<_> = rx.try_iter().map(|s| (s.seq, s.cut)).collect();
    assert_eq!(
        cuts,
        [
            (0, Some(Cut::Pause)),
            (1, Some(Cut::MaxLength)),
            (2, Some(Cut::HardCut)),
        ]
    );
}

/// Keeps the log lines of the threads that ask for it. Lines from other
/// tests' threads are dropped unformatted.
struct ThreadLog;

thread_local! {
    static LINES: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

impl log::Log for ThreadLog {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        LINES.with_borrow_mut(|lines| {
            if let Some(lines) = lines {
                lines.push(record.args().to_string());
            }
        });
    }

    fn flush(&self) {}
}

/// The log lines `run` writes on this thread.
fn logged(run: impl FnOnce()) -> Vec<String> {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        log::set_logger(&ThreadLog).expect("no other test installs a logger");
        log::set_max_level(log::LevelFilter::Debug);
    });
    LINES.set(Some(Vec::new()));
    run();
    LINES.take().unwrap_or_default()
}

/// What one sink gave its callbacks, its segments and its log for the same
/// audio: an utterance, a blip, an utterance with no receiver, and a rest.
fn outputs(quiet: bool) -> (usize, usize, Vec<Segment>, Vec<f32>, Vec<String>) {
    let levels = Arc::new(Mutex::new(0usize));
    let fed = Arc::new(Mutex::new(0usize));
    let on_levels: LevelCallback = {
        let levels = Arc::clone(&levels);
        Arc::new(move |_| *levels.lock().unwrap() += 1)
    };
    let on_audio: AudioFrameCallback = {
        let fed = Arc::clone(&fed);
        Arc::new(move |frame: &[f32]| *fed.lock().unwrap() += frame.len())
    };
    let vad = ScriptedVad {
        frame_samples: FRAME,
        ..Default::default()
    };
    let (tx, rx) = mpsc::channel();
    let (ready, _waiter) = mpsc::channel();
    let config = SegmenterConfig {
        silence_ms: 5,
        min_speech_ms: 5,
        max_utterance_ms: 45_000,
    };
    let vad = CaptureVad::new(Box::new(vad), 10, 20);
    let sink = CaptureSink::new(vad, VadPolicy::Offline, on_levels, on_audio, ready);
    let mut sink = sink.with_segments(config, tx, None);
    if quiet {
        sink = sink.quiet();
    }
    let feed = |sink: &mut CaptureSink, value: f32, frames: usize| {
        for _ in 0..frames {
            sink.process_chunk(chunk(&[value; FRAME], FRAME));
        }
    };
    let mut segments = Vec::new();
    let mut rest = Vec::new();
    let lines = logged(|| {
        feed(&mut sink, 1.0, 200);
        feed(&mut sink, 0.0, 10);
        feed(&mut sink, 2.0, 1);
        feed(&mut sink, 0.0, 10);
        segments = rx.try_iter().map(untimed).collect();
        drop(rx);
        feed(&mut sink, 3.0, 200);
        feed(&mut sink, 0.0, 10);
        feed(&mut sink, 4.0, 3);
        rest = sink.finish().samples;
    });
    let (levels, fed) = (*levels.lock().unwrap(), *fed.lock().unwrap());
    (levels, fed, segments, rest, lines)
}

#[test]
fn a_quiet_sink_gives_out_only_its_segments() {
    let (levels, fed, segments, rest, lines) = outputs(false);
    assert!(levels > 0, "the visualizer runs");
    assert_eq!(fed, 404 * FRAME);
    assert_eq!(
        lines.len(),
        4,
        "segment, blip, segment, no receiver: {lines:?}"
    );

    let quiet = outputs(true);
    assert_eq!((quiet.0, quiet.1), (0, 0), "no levels and no live audio");
    assert_eq!(quiet.4, Vec::<String>::new(), "no log lines");
    assert_eq!((quiet.2, quiet.3), (segments, rest), "the same audio");
}

#[test]
fn a_quiet_sink_still_reports_readiness_and_silence() {
    let mut h = harness(VadPolicy::Offline);
    h.sink = h.sink.quiet();
    feed(&mut h, 0.0, 2);
    assert!(h.ready.try_recv().is_ok());
    assert!(h.sink.finish().input_silent);
}

#[test]
fn dropped_blips_are_counted_and_nothing_else_is() {
    let (mut h, rx) = session(5);
    let blips = Arc::new(AtomicU64::new(0));
    h.sink = h.sink.quiet().count_blips(Arc::clone(&blips));
    for frames in [1, 40, 1, 2] {
        feed(&mut h, 1.0, frames);
        feed(&mut h, 0.0, 10);
    }
    feed(&mut h, 1.0, 1); // still open at stop
    assert_eq!(rx.try_iter().count(), 1);
    h.sink.finish();
    assert_eq!(blips.load(Ordering::Relaxed), 3);
}

#[test]
fn words_left_at_stop_carry_the_probe_answer() {
    let (mut h, _rx, _) = seeded(&[]);
    feed(&mut h, 1.0, 40);
    feed(&mut h, 0.0, 10);
    feed(&mut h, 2.0, 1);
    let left = h.sink.finish();
    assert_eq!((left.samples, left.onset), (vec![2.0; FRAME], Some(7)));

    // Nothing left, so no window either.
    let (mut h, _rx, _) = seeded(&[]);
    feed(&mut h, 1.0, 40);
    feed(&mut h, 0.0, 10);
    let left = h.sink.finish();
    assert_eq!((left.samples, left.onset), (Vec::new(), None));
}

/// A session sink with a 5 ms minimum of voice, whose probe answers 7.
fn seeded(seed: &[f32]) -> (Harness, mpsc::Receiver<Segment>, Arc<Mutex<usize>>) {
    let mut h = harness(VadPolicy::Offline);
    let (tx, rx) = mpsc::channel();
    let asked = Arc::new(Mutex::new(0));
    let probe: OnsetProbe = {
        let asked = Arc::clone(&asked);
        Arc::new(move || {
            *asked.lock().unwrap() += 1;
            Some(7)
        })
    };
    let config = SegmenterConfig {
        silence_ms: 5,
        min_speech_ms: 5,
        max_utterance_ms: 45_000,
    };
    let sink = h.sink.with_segments(config, tx, Some(probe));
    h.sink = sink.with_seed(seed, Some(3));
    (h, rx, asked)
}

#[test]
fn a_seed_starts_the_first_segment_and_keeps_its_own_onset() {
    let seed = vec![9.0; 30 * FRAME + 1]; // not whole frames
    let (mut h, rx, asked) = seeded(&seed);
    assert_eq!(*asked.lock().unwrap(), 1, "the session hears the seed");
    feed(&mut h, 1.0, 5);
    feed(&mut h, 0.0, 10);
    feed(&mut h, 2.0, 40);
    feed(&mut h, 0.0, 10);

    let segments: Vec<Segment> = rx.try_iter().collect();
    assert_eq!(segments.len(), 2);
    assert_eq!(segments[0].samples, [seed, vec![1.0; 5 * FRAME]].concat());
    assert_eq!(segments[0].onset, Some(3), "from standby, not the probe");
    assert!(segments[0].speech_start <= segments[0].speech_end);
    assert!(segments[0].speech_start.is_some());
    assert_eq!(segments[1].samples, vec![2.0; 40 * FRAME]);
    assert_eq!(segments[1].onset, Some(7));
    assert!(h.sink.finish().samples.is_empty());
}

#[test]
fn a_seed_counts_as_speech() {
    // 30 frames of voice and 10 that stand for the hangover: enough alone.
    let (mut h, rx, _) = seeded(&[9.0; 40 * FRAME]);
    feed(&mut h, 0.0, 10);
    assert_eq!(rx.try_iter().count(), 1, "kept with no further speech");
}

#[test]
fn an_empty_seed_changes_nothing() {
    let (mut h, rx, asked) = seeded(&[]);
    assert_eq!(*asked.lock().unwrap(), 0);
    feed(&mut h, 1.0, 40);
    feed(&mut h, 0.0, 10);
    let segments: Vec<_> = rx.try_iter().map(|s| (s.samples.len(), s.onset)).collect();
    assert_eq!(segments, [(40 * FRAME, Some(7))]);
}
