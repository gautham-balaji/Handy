//! handy-voice: hands-free session mode.
//!
//! With `session_mode_enabled` and Toggle activation, a press starts a
//! session instead of a single recording. One recording runs for the whole
//! session; its sink cuts it into utterances at pauses, and one worker thread
//! delivers each utterance, in order, through the normal pipeline
//! (`deliver_capture`: history, hook, voice rules, paste). The next press ends
//! the session and still pastes what was already said; cancel drops it.
//!
//! To the coordinator a session is one long `Recording`. Ending it is the
//! normal `Stop`, and the pipeline stays `Processing` until the worker has
//! drained, so a press during the drain is remembered exactly as today.

use crate::actions::{self, deliver_capture, DeliveryContext, FinishGuard};
use crate::audio_feedback::{play_session_sound, SoundType};
use crate::audio_toolkit::audio::{OnsetProbe, Segment};
use crate::audio_toolkit::segmenter::SegmenterConfig;
use crate::audio_toolkit::VadPolicy;
use crate::jarvis_exec::{self, ArmDeadline};
use crate::managers::audio::{
    pad_short_recording, recording_notice_code, AudioRecordingManager, SessionCapture,
};
use crate::managers::history::HistoryManager;
use crate::managers::transcription::TranscriptionManager;
use crate::notices::{self, Notice, NoticeSource};
use crate::overlay;
use crate::settings::{get_settings, AppSettings, ShortcutActivation};
use crate::shortcut;
use crate::tray::{set_tray_state, TrayIconState};
use crate::utils;
use crate::voice_rules_file;
use crate::TranscriptionCoordinator;
use log::{debug, error, info, warn};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};
use voice_rules::{Action, Control};

/// Detail of the notice raised when the focus guard holds an utterance back.
pub(crate) const FOCUS_CHANGED: &str = "The focused window changed after you started speaking, \
     so this was not pasted or sent. The text is in History.";

/// How much of the text pasted into a window is kept for spacing decisions.
const TAIL_CHARS: usize = 64;

/// How often the optional safety timer looks at the session.
const SAFETY_TIMER_TICK: Duration = Duration::from_secs(1);

// ---------------------------------------------------------------------------
// Pure decisions
// ---------------------------------------------------------------------------

/// Whether a press starts a session: session mode on and Toggle activation
/// (owner decision 7). Push-to-talk and hold-or-toggle are never sessions.
pub fn applies(settings: &AppSettings) -> bool {
    session_applies(settings.session_mode_enabled, settings.shortcut_activation)
}

fn session_applies(enabled: bool, activation: ShortcutActivation) -> bool {
    enabled && activation == ShortcutActivation::Toggle
}

fn segmenter_config(settings: &AppSettings) -> SegmenterConfig {
    SegmenterConfig {
        silence_ms: settings.session_silence_ms,
        min_speech_ms: settings.session_min_speech_ms,
        max_utterance_ms: settings.session_max_utterance_s.saturating_mul(1000),
    }
}

/// The focus guard (owner decision 10): with the guard on, paste (and press
/// Enter) only into the window that had focus when the utterance's speech
/// began. An unknown window on either side blocks: never type into a window
/// the user may not be looking at.
fn focus_allows_paste(guard: bool, at_onset: Option<u64>, now: Option<u64>) -> bool {
    if !guard {
        return true;
    }
    matches!((at_onset, now), (Some(onset), Some(now)) if onset == now)
}

/// Jarvis decision 6: keys and tab shortcuts follow the focus guard like a
/// paste, since they act on the focused window. Scrolling goes to the window
/// under the mouse and switching windows is meant to change focus, so those
/// (and "Jarvis stop") always run.
pub(crate) fn command_allowed(
    action: Action,
    guard: bool,
    at_onset: Option<u64>,
    now: Option<u64>,
) -> bool {
    match action {
        Action::Scroll { .. } | Action::SwitchWindow | Action::Stop => true,
        Action::Press(_) | Action::NewTab | Action::CloseTab => {
            focus_allows_paste(guard, at_onset, now)
        }
    }
}

/// The optional safety timeout (owner decision 3): end the session after
/// `timeout_s` with no speech. 0 is off and never fires.
fn safety_timeout_due(timeout_s: u64, last_speech: Instant, now: Instant) -> bool {
    timeout_s > 0 && now.saturating_duration_since(last_speech) >= Duration::from_secs(timeout_s)
}

/// handy-voice standby: after how long with no speech a session ends; 0 is
/// never. One started by voice may have been started by a television, so it
/// also has `standby_idle_s`, and the shorter one counts.
fn idle_timeout_s(voice: bool, safety_s: u64, standby_idle_s: u32) -> u64 {
    if !voice {
        return safety_s;
    }
    [safety_s, u64::from(standby_idle_s)]
        .into_iter()
        .filter(|s| *s > 0)
        .min()
        .unwrap_or(0)
}

/// Whether a session may press Enter after a paste. One started by voice only
/// with `standby_session_send`.
fn may_submit(voice: bool, config: &voice_rules::Config) -> bool {
    !voice || config.standby_session_send
}

/// What this session last pasted into one window since that window's last
/// submit (only its end, which is all spacing looks at).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LastPaste {
    window: Option<u64>,
    tail: String,
}

fn tail(text: &str) -> String {
    let skip = text.chars().count().saturating_sub(TAIL_CHARS);
    text.chars().skip(skip).collect()
}

/// What goes before `next` when it is pasted into `window` (owner decision
/// 9, via the engine's `utterance_separator`). Nothing in a window this
/// session has not pasted into yet.
fn prefix_for(last: Option<&LastPaste>, window: Option<u64>, next: &str) -> &'static str {
    match last {
        Some(last) if last.window == window => {
            voice_rules::utterance_separator(&last.tail, next, &voice_rules::Config::default())
        }
        _ => "",
    }
}

/// One utterance as it reached the focused window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PastedText {
    window: Option<u64>,
    /// Exactly what was typed, separator and trailing space included.
    text: String,
    /// The submit key was pressed after it.
    submitted: bool,
}

fn pasted_text(
    text: String,
    window: Option<u64>,
    force_submit: bool,
    settings: &AppSettings,
) -> PastedText {
    // The paste layer adds this space itself (`paste_as_configured`).
    let text = if settings.append_trailing_space {
        format!("{text} ")
    } else {
        text
    };
    PastedText {
        window,
        text,
        submitted: force_submit || settings.auto_submit,
    }
}

fn after_paste(last: Option<LastPaste>, pasted: &PastedText) -> LastPaste {
    if pasted.submitted {
        // The message went out; the next utterance starts a fresh one.
        return LastPaste {
            window: pasted.window,
            tail: String::new(),
        };
    }
    let before = match last {
        Some(last) if last.window == pasted.window => last.tail,
        _ => String::new(),
    };
    LastPaste {
        window: pasted.window,
        tail: tail(&(before + &pasted.text)),
    }
}

/// What the paste thread does with one session utterance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PastePlan {
    /// The focus guard holds it back: no paste, no submit key.
    Blocked,
    Paste {
        prefix: &'static str,
    },
}

/// What happened to one session utterance, sent back to the worker.
#[derive(Debug, Default)]
pub(crate) struct SessionReport {
    pub(crate) pasted: Option<PastedText>,
    /// A notice now shows on the overlay.
    pub(crate) notice: bool,
    /// The utterance ended with a session control ("stop listening").
    pub(crate) control: Option<Control>,
    /// Jarvis: the utterance was a command that went to the executor, so the
    /// spacing memory no longer matches the window (design note 2.2).
    pub(crate) action: bool,
    /// Jarvis: a wake phrase alone; arm the next utterance for this many
    /// seconds from this one's speech end.
    pub(crate) armed: Option<u32>,
    /// Jarvis: "Jarvis stop" / "Jarvis cancel": drop the arm and any pending
    /// confirmation. The session keeps listening.
    pub(crate) stop: bool,
}

/// The voice rules for one session utterance, from `base` (the rules file
/// or the defaults): formatting and "send" follow `voice_rules_enabled`, and
/// a stop phrase ("stop listening") is always recognized, then removed from
/// the text (owner decision 2). Returns the text to paste, whether to submit,
/// and the control.
fn apply_rules(
    formatting: bool,
    text: String,
    base: &voice_rules::Config,
) -> (String, bool, Option<Control>) {
    if text.is_empty() {
        return (text, false, None);
    }
    let config = voice_rules::Config {
        enable_formatting: formatting,
        enable_control: true,
        ..base.clone()
    };
    let out = voice_rules::process(&text, &config);
    crate::voice_rules_file::log_send_miss(&out);
    if out.changed {
        // Lengths only: no transcript content in the log.
        debug!(
            "Session rules applied: submit={}, control={:?} ({} -> {} chars)",
            out.submit,
            out.control,
            text.chars().count(),
            out.text.chars().count()
        );
    }
    (out.text, out.submit, out.control)
}

/// How one session utterance's delivery differs from a normal recording's.
pub(crate) struct SessionDelivery {
    /// Foreground window when the utterance's speech began.
    onset_window: Option<u64>,
    focus_guard: bool,
    /// Whether a spoken "send" or the auto-submit setting may press Enter.
    /// "Jarvis, press enter" asks for it by name and is not affected.
    pub(crate) may_submit: bool,
    last: Option<LastPaste>,
    /// Makes the WAV name unique.
    pub(crate) file_tag: String,
    report: mpsc::Sender<SessionReport>,
}

impl SessionDelivery {
    pub(crate) fn plan(&self, text: &str, window_now: Option<u64>) -> PastePlan {
        if !focus_allows_paste(self.focus_guard, self.onset_window, window_now) {
            return PastePlan::Blocked;
        }
        PastePlan::Paste {
            prefix: prefix_for(self.last.as_ref(), window_now, text),
        }
    }

    /// [`apply_rules`]. Without `may_submit`, "send" is a word like any other.
    pub(crate) fn apply_rules(
        &self,
        formatting: bool,
        text: String,
        base: &voice_rules::Config,
    ) -> (String, bool, Option<Control>) {
        if self.may_submit {
            return apply_rules(formatting, text, base);
        }
        let base = voice_rules::Config {
            enable_send: false,
            ..base.clone()
        };
        let (text, _, control) = apply_rules(formatting, text, &base);
        (text, false, control)
    }

    /// [`pasted_text`], which must know that Enter was not pressed.
    pub(crate) fn pasted_text(
        &self,
        text: String,
        window: Option<u64>,
        force_submit: bool,
        settings: &AppSettings,
    ) -> PastedText {
        let mut pasted = pasted_text(text, window, force_submit, settings);
        pasted.submitted &= self.may_submit;
        pasted
    }

    /// Whether a Jarvis `action` may run now (decision 6).
    pub(crate) fn command_allowed(&self, action: Action, window_now: Option<u64>) -> bool {
        command_allowed(action, self.focus_guard, self.onset_window, window_now)
    }

    pub(crate) fn send(&self, report: SessionReport) {
        let _ = self.report.send(report);
    }
}

/// The worker's memory between utterances.
#[derive(Debug, Default)]
struct WorkerState {
    last: Option<LastPaste>,
    /// "Stop listening" was heard: whatever was said after it is dropped.
    stopped: bool,
    /// Jarvis: a wake phrase alone armed the next utterance (decision 1).
    arm: ArmDeadline,
    /// Jarvis v1.2: a destructive action waiting for its confirmation. Never
    /// set in v1; "Jarvis stop" clears it.
    #[allow(dead_code)] // the v1.2 confirmation; only cleared in v1
    pending_confirmation: Option<Action>,
}

/// What the worker does once an utterance is delivered.
#[derive(Debug, PartialEq, Eq)]
struct AfterDelivery {
    /// Leave the overlay alone: a notice is showing and will return to the
    /// recording pill by itself.
    notice_showing: bool,
    /// Ask the coordinator to end the session.
    end_session: bool,
}

impl WorkerState {
    /// Whether the next utterance is still delivered.
    fn accepts(&self) -> bool {
        !self.stopped
    }

    /// `None`: the delivery ended without a report (cancelled).
    fn on_report(&mut self, report: Option<SessionReport>) -> AfterDelivery {
        let Some(report) = report else {
            return AfterDelivery {
                notice_showing: false,
                end_session: false,
            };
        };
        if let Some(pasted) = &report.pasted {
            self.last = Some(after_paste(self.last.take(), pasted));
        }
        if report.action {
            // A command may have pressed keys or switched windows.
            self.last = None;
        }
        // The text before "stop listening" was pasted above; now end, once.
        let end_session = report.control == Some(Control::StopListening) && !self.stopped;
        self.stopped |= end_session;
        AfterDelivery {
            notice_showing: report.notice,
            end_session,
        }
    }
}

impl WorkerState {
    /// Jarvis: whether the next utterance, whose speech began at
    /// `speech_start`, is armed (design note 2.1: measured on speech times,
    /// not on when the worker got to it). Uses the arm up. Never armed with
    /// Jarvis off, and not without a start time.
    fn take_arm(&mut self, jarvis_on: bool, speech_start: Option<Instant>) -> bool {
        if !jarvis_on {
            return false;
        }
        match speech_start {
            Some(start) => self.arm.take(start),
            None => {
                self.arm.clear();
                false
            }
        }
    }

    /// [`Self::on_report`], plus the Jarvis state: `speech_end` is when the
    /// delivered utterance's speech ended, the start of an arm it asks for.
    fn on_report_at(
        &mut self,
        report: Option<SessionReport>,
        speech_end: Option<Instant>,
    ) -> AfterDelivery {
        if let Some(report) = &report {
            if report.stop {
                self.arm.clear();
                self.pending_confirmation = None;
            }
            if let Some(seconds) = report.armed {
                self.arm
                    .arm(speech_end.unwrap_or_else(Instant::now), seconds);
            }
        }
        self.on_report(report)
    }
}

// ---------------------------------------------------------------------------
// The live session
// ---------------------------------------------------------------------------

/// State shared between a session's worker, its timer and its stop path.
struct Shared {
    /// The microphone is still recording for this session.
    listening: AtomicBool,
    /// The last delivery left a notice on the overlay.
    notice_showing: AtomicBool,
    /// When speech last began or an utterance last ended.
    last_speech: Mutex<Instant>,
}

impl Shared {
    fn new() -> Self {
        Self {
            listening: AtomicBool::new(true),
            notice_showing: AtomicBool::new(false),
            last_speech: Mutex::new(Instant::now()),
        }
    }

    fn heard_speech(&self) {
        *self
            .last_speech
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }

    fn last_speech(&self) -> Instant {
        *self
            .last_speech
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

struct LiveSession {
    id: u64,
    binding_id: String,
    /// Queues the final words at stop; the sink holds the other sender.
    segments: mpsc::Sender<Segment>,
    worker: JoinHandle<()>,
    /// Foreground window at the latest speech onset, for the final words.
    latest_onset: Arc<Mutex<Option<u64>>>,
    shared: Arc<Shared>,
    cancel_generation: u64,
}

static LIVE: Mutex<Option<LiveSession>> = Mutex::new(None);
static SESSION_IDS: AtomicU64 = AtomicU64::new(0);

fn live() -> MutexGuard<'static, Option<LiveSession>> {
    LIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Starts a session: overlay and start beep (whatever the overlay and audio
/// feedback settings say), one recording with offline VAD and segmenting,
/// and the worker. Runs on the coordinator thread as the `Start` effect.
pub fn start(app: &AppHandle, binding_id: &str, post_process: bool) {
    start_session(app, binding_id, post_process, false);
}

/// handy-voice standby: "Hey Jarvis" starts a session, whatever the session
/// and activation settings say. What was said while it was starting becomes
/// its first words. Unless the rules file says otherwise, it never presses
/// Enter after a paste, and it ends after a while without speech. Never
/// post-processed. Runs on the coordinator thread.
pub fn start_voice(app: &AppHandle, binding_id: &str) {
    if actions::prepare_to_record(app) {
        start_session(app, binding_id, false, true);
    }
}

fn start_session(app: &AppHandle, binding_id: &str, post_process: bool, voice: bool) {
    let rm = Arc::clone(&app.state::<Arc<AudioRecordingManager>>());
    let tm = Arc::clone(&app.state::<Arc<TranscriptionManager>>());
    let settings = get_settings(app);

    actions::begin_recording_session();
    set_tray_state(app, TrayIconState::Recording);
    // Keep the model loaded between utterances even with "unload immediately".
    tm.set_session_hold(true);
    overlay::set_session_overlay(true);
    utils::show_recording_overlay(app);

    let (segments, received) = mpsc::channel();
    let latest_onset = Arc::new(Mutex::new(None));
    let shared = Arc::new(Shared::new());
    let probe: OnsetProbe = {
        let latest = Arc::clone(&latest_onset);
        let shared = Arc::clone(&shared);
        Arc::new(move || {
            shared.heard_speech();
            let window = utils::foreground_window_id();
            *latest.lock().unwrap_or_else(PoisonError::into_inner) = window;
            window
        })
    };
    let capture = SessionCapture {
        config: segmenter_config(&settings),
        segments: segments.clone(),
        probe: Some(probe),
    };
    // Offline VAD: its short hangover is what the segmenter's silence counts on.
    let started = if voice {
        rm.try_start_voice_session_recording(binding_id, VadPolicy::Offline, capture)
    } else {
        rm.try_start_session_recording(binding_id, VadPolicy::Offline, capture)
    };
    let readiness = match started {
        Ok(readiness) => readiness,
        Err(err) => {
            warn!("Session did not start: {err:#}");
            tm.set_session_hold(false);
            overlay::set_session_overlay(false);
            set_tray_state(app, TrayIconState::Idle);
            notices::raise(
                app,
                Notice::new(recording_notice_code(&err), NoticeSource::Dictation)
                    .with_detail(format!("{err:#}")),
            );
            return;
        }
    };

    // Start beep on the first real audio, as a normal recording's chime.
    let generation = readiness.generation();
    {
        let app = app.clone();
        let rm = Arc::clone(&rm);
        std::thread::spawn(move || {
            if !readiness.wait() || !rm.is_recording_readiness_current(generation) {
                return;
            }
            utils::emit_recording_ready(&app);
            if rm.is_recording_readiness_current(generation) {
                play_session_sound(&app, SoundType::Start, true);
            }
            if rm.is_recording_readiness_current(generation) {
                rm.apply_mute();
            }
        });
    }

    let id = SESSION_IDS.fetch_add(1, Ordering::SeqCst) + 1;
    let cancel_generation = rm.cancel_generation();
    let worker = {
        let app = app.clone();
        let shared = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("voice-session".into())
            .spawn(move || {
                run_worker(
                    app,
                    id,
                    received,
                    post_process,
                    voice,
                    cancel_generation,
                    shared,
                )
            })
    };
    let worker = match worker {
        Ok(worker) => worker,
        Err(e) => {
            error!("Failed to start the session worker: {e:?}");
            rm.cancel_recording();
            tm.set_session_hold(false);
            overlay::set_session_overlay(false);
            utils::hide_recording_overlay(app);
            set_tray_state(app, TrayIconState::Idle);
            return;
        }
    };

    let timeout_s = if voice {
        let standby_idle_s = voice_rules_file::config(app).standby_session_idle_timeout_s;
        idle_timeout_s(true, settings.session_safety_timeout_s, standby_idle_s)
    } else {
        settings.session_safety_timeout_s
    };
    spawn_safety_timer(app, id, timeout_s, &shared);
    *live() = Some(LiveSession {
        id,
        binding_id: binding_id.to_string(),
        segments,
        worker,
        latest_onset,
        shared,
        cancel_generation,
    });
    shortcut::register_cancel_shortcut(app);
    info!("Session {id} listening");
}

/// Off by default. When set, ends the session through `EndSession` after
/// `timeout_s` with no speech; the stop path plays the end beep.
fn spawn_safety_timer(app: &AppHandle, id: u64, timeout_s: u64, shared: &Arc<Shared>) {
    if timeout_s == 0 {
        return;
    }
    let app = app.clone();
    let shared = Arc::clone(shared);
    let spawned = std::thread::Builder::new()
        .name("voice-session-timer".into())
        .spawn(move || loop {
            std::thread::sleep(SAFETY_TIMER_TICK);
            if !shared.listening.load(Ordering::SeqCst) {
                return;
            }
            if safety_timeout_due(timeout_s, shared.last_speech(), Instant::now()) {
                info!("Session {id}: no speech for {timeout_s}s; ending it");
                if let Some(coordinator) = app.try_state::<TranscriptionCoordinator>() {
                    coordinator.notify_end_session(id);
                }
                return;
            }
        });
    if let Err(e) = spawned {
        warn!("Session {id}: safety timer did not start: {e:?}");
    }
}

/// Delivers the session's utterances one at a time, in the order they were
/// spoken. Each paste finishes before the next utterance starts.
fn run_worker(
    app: AppHandle,
    id: u64,
    received: mpsc::Receiver<Segment>,
    post_process: bool,
    voice: bool,
    cancel_generation: u64,
    shared: Arc<Shared>,
) {
    let rm = Arc::clone(&app.state::<Arc<AudioRecordingManager>>());
    let tm = Arc::clone(&app.state::<Arc<TranscriptionManager>>());
    let hm = Arc::clone(&app.state::<Arc<HistoryManager>>());
    let mut state = WorkerState::default();
    let mut delivered = 0u64;

    for segment in received {
        if rm.was_cancelled_since(cancel_generation) {
            debug!("Session {id}: cancelled; dropping an utterance");
            continue;
        }
        if !state.accepts() {
            debug!("Session {id}: dropping speech after \"stop listening\"");
            continue;
        }
        delivered += 1;
        shared.heard_speech();
        let settings = get_settings(&app);
        let armed = state.take_arm(settings.jarvis_enabled, segment.speech_start);
        let speech_end = segment.speech_end;
        set_tray_state(&app, TrayIconState::Transcribing);
        utils::show_transcribing_overlay(&app);

        let (report, reported) = mpsc::channel();
        let delivery = SessionDelivery {
            onset_window: segment.onset,
            focus_guard: settings.session_focus_guard && cfg!(target_os = "windows"),
            may_submit: !voice || may_submit(voice, &voice_rules_file::config(&app)),
            last: state.last.clone(),
            file_tag: format!("s{id}-{delivered}"),
            report,
        };
        let ctx = DeliveryContext {
            app: app.clone(),
            rm: Arc::clone(&rm),
            tm: Arc::clone(&tm),
            hm: Arc::clone(&hm),
            post_process,
            use_streaming_overlay: false,
            cancel_generation,
            input_silent: false,
            stop_time: Instant::now(),
            session: Some(delivery),
            armed,
        };
        tauri::async_runtime::block_on(deliver_capture(pad_short_recording(segment.samples), ctx));
        // Blocks until the paste thread reports (or the delivery ended
        // without one), so pastes never overlap or reorder.
        let after = state.on_report_at(reported.recv().ok(), speech_end);
        shared
            .notice_showing
            .store(after.notice_showing, Ordering::SeqCst);

        if rm.was_cancelled_since(cancel_generation) {
            continue;
        }
        if after.end_session {
            info!("Session {id}: \"stop listening\" heard");
            if let Some(coordinator) = app.try_state::<TranscriptionCoordinator>() {
                coordinator.notify_end_session(id);
            }
            continue;
        }
        if shared.listening.load(Ordering::SeqCst) {
            set_tray_state(&app, TrayIconState::Recording);
            if !after.notice_showing {
                utils::show_recording_overlay(&app);
            }
        }
    }
    if get_settings(&app).jarvis_enabled {
        // A session's Jarvis command counts end with it (section 5.5).
        jarvis_exec::reset_rate_limit();
    }
    debug!("Session {id}: worker finished after {delivered} utterances");
}

/// Whether session `id` is the live one. Asked on the coordinator thread,
/// where sessions start and stop.
pub fn is_live(id: u64) -> bool {
    live().as_ref().is_some_and(|session| session.id == id)
}

/// Whether a session is live.
pub fn is_running() -> bool {
    live().is_some()
}

/// Ends the live session, if there is one, as the `Stop` effect: the
/// microphone goes off now with the end beep, and the words already said
/// are still pasted, in order, before the pipeline is finished (owner
/// decision 8). Returns false when no session is live.
pub fn stop_if_live(app: &AppHandle) -> bool {
    let Some(session) = live().take() else {
        return false;
    };
    let rm = Arc::clone(&app.state::<Arc<AudioRecordingManager>>());
    let tm = Arc::clone(&app.state::<Arc<TranscriptionManager>>());

    rm.invalidate_recording_readiness();
    shortcut::unregister_cancel_shortcut(app);
    session.shared.listening.store(false, Ordering::SeqCst);
    set_tray_state(app, TrayIconState::Transcribing);
    utils::show_transcribing_overlay(app);
    rm.remove_mute();
    play_session_sound(app, SoundType::Stop, false);
    info!("Session {} stopping", session.id);

    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        // Dropped last: unloads the model if set to, and tells the
        // coordinator the pipeline is idle again.
        let _guard = FinishGuard(app.clone(), Arc::clone(&tm));
        let LiveSession {
            id,
            binding_id,
            segments,
            worker,
            latest_onset,
            shared,
            cancel_generation,
        } = session;

        // The words after the last pause, queued behind the utterances
        // already cut. Stopping also drops the sink's sender.
        if let Some(samples) = rm.stop_recording(&binding_id, cancel_generation) {
            if !samples.is_empty() {
                let onset = *latest_onset.lock().unwrap_or_else(PoisonError::into_inner);
                let _ = segments.send(Segment {
                    seq: u64::MAX,
                    samples,
                    onset,
                    speech_start: None,
                    speech_end: None,
                    cut: None,
                });
            }
        }
        drop(segments);
        if tauri::async_runtime::spawn_blocking(move || worker.join())
            .await
            .is_err()
        {
            warn!("Session {id}: worker did not finish cleanly");
        }

        tm.set_session_hold(false);
        overlay::set_session_overlay(false);
        if !shared.notice_showing.load(Ordering::SeqCst)
            || rm.was_cancelled_since(cancel_generation)
        {
            utils::hide_recording_overlay(&app);
        }
        set_tray_state(&app, TrayIconState::Idle);
        info!("Session {id} ended");
    });
    true
}

/// Drops the live session, if there is one, on cancel: end beep, nothing
/// more pasted. The caller cancels the recording, which bumps the cancel
/// generation every delivery checks and closes the sink's sender.
pub fn cancel(app: &AppHandle) {
    let Some(session) = live().take() else {
        return;
    };
    session.shared.listening.store(false, Ordering::SeqCst);
    app.state::<Arc<TranscriptionManager>>()
        .set_session_hold(false);
    overlay::set_session_overlay(false);
    play_session_sound(app, SoundType::Stop, false);
    info!("Session {} cancelled", session.id);
    // Dropping it releases the stop-path sender and detaches the worker,
    // which skips whatever is still queued and exits.
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::get_default_settings;

    const A: Option<u64> = Some(1);
    const B: Option<u64> = Some(2);

    #[test]
    fn sessions_start_only_with_toggle_activation() {
        use ShortcutActivation::*;
        assert!(session_applies(true, Toggle));
        assert!(!session_applies(true, PushToTalk));
        assert!(!session_applies(true, HoldOrToggle));
        assert!(!session_applies(false, Toggle));
        assert!(!applies(&get_default_settings()), "off by default");
    }

    #[test]
    fn segmenter_follows_the_session_settings() {
        let settings = AppSettings {
            session_silence_ms: 900,
            session_min_speech_ms: 200,
            session_max_utterance_s: 30,
            ..get_default_settings()
        };
        assert_eq!(
            segmenter_config(&settings),
            SegmenterConfig {
                silence_ms: 900,
                min_speech_ms: 200,
                max_utterance_ms: 30_000,
            }
        );
        assert_eq!(
            segmenter_config(&get_default_settings()),
            SegmenterConfig::default()
        );
    }

    #[test]
    fn focus_guard_pastes_only_into_the_window_speech_began_in() {
        assert!(focus_allows_paste(true, A, A));
        assert!(!focus_allows_paste(true, A, B), "focus moved");
        assert!(!focus_allows_paste(true, None, A), "unknown at onset");
        assert!(!focus_allows_paste(true, A, None), "unknown now");
        assert!(!focus_allows_paste(true, None, None));
        assert!(focus_allows_paste(false, A, B), "guard off");
        assert!(focus_allows_paste(false, None, None));
    }

    fn delivery(focus_guard: bool, onset: Option<u64>, last: Option<LastPaste>) -> SessionDelivery {
        SessionDelivery {
            onset_window: onset,
            focus_guard,
            may_submit: true,
            last,
            file_tag: "s1-1".into(),
            report: mpsc::channel().0,
        }
    }

    fn last(window: Option<u64>, tail: &str) -> Option<LastPaste> {
        Some(LastPaste {
            window,
            tail: tail.into(),
        })
    }

    #[test]
    fn a_blocked_utterance_is_neither_pasted_nor_submitted() {
        assert_eq!(delivery(true, A, None).plan("Hi.", B), PastePlan::Blocked);
        assert_eq!(delivery(true, A, None).plan("", B), PastePlan::Blocked);
        assert_eq!(
            delivery(false, A, last(B, "Hi.")).plan("There.", B),
            PastePlan::Paste { prefix: " " }
        );
    }

    #[test]
    fn spacing_follows_what_this_window_already_got() {
        let plan = |last, now, text| delivery(true, now, last).plan(text, now);
        assert_eq!(plan(None, A, "Hello."), PastePlan::Paste { prefix: "" });
        assert_eq!(
            plan(last(A, "Hello."), A, "How are you?"),
            PastePlan::Paste { prefix: " " }
        );
        assert_eq!(
            plan(last(A, "List:"), A, "- milk"),
            PastePlan::Paste { prefix: "\n" }
        );
        assert_eq!(
            plan(last(A, ""), A, "Next message."),
            PastePlan::Paste { prefix: "" },
            "after a submit"
        );
        assert_eq!(
            plan(last(B, "Hello."), A, "Other window."),
            PastePlan::Paste { prefix: "" },
            "another window starts fresh"
        );
    }

    #[test]
    fn pasted_text_records_the_trailing_space_and_submit() {
        let mut settings = get_default_settings();
        assert_eq!(
            pasted_text("Hi.".into(), A, false, &settings),
            PastedText {
                window: A,
                text: "Hi.".into(),
                submitted: false,
            }
        );
        assert!(pasted_text("Hi.".into(), A, true, &settings).submitted);
        settings.append_trailing_space = true;
        settings.auto_submit = true;
        assert_eq!(
            pasted_text("Hi.".into(), A, false, &settings),
            PastedText {
                window: A,
                text: "Hi. ".into(),
                submitted: true,
            }
        );
    }

    fn pasted(window: Option<u64>, text: &str, submitted: bool) -> PastedText {
        PastedText {
            window,
            text: text.into(),
            submitted,
        }
    }

    #[test]
    fn after_paste_tracks_one_window_until_its_submit() {
        let first = after_paste(None, &pasted(A, "Hello.", false));
        assert_eq!(first, last(A, "Hello.").unwrap());
        let second = after_paste(Some(first), &pasted(A, " World.", false));
        assert_eq!(second, last(A, "Hello. World.").unwrap());
        let sent = after_paste(Some(second.clone()), &pasted(A, " Send it", true));
        assert_eq!(sent, last(A, "").unwrap());
        let other = after_paste(Some(second), &pasted(B, "Elsewhere.", false));
        assert_eq!(other, last(B, "Elsewhere.").unwrap());
    }

    #[test]
    fn after_paste_keeps_only_the_tail() {
        let long = "x".repeat(200) + "end.";
        let kept = after_paste(None, &pasted(A, &long, false));
        assert_eq!(kept.tail.chars().count(), TAIL_CHARS);
        assert!(kept.tail.ends_with("end."));
    }

    #[test]
    fn worker_spacing_carries_from_one_utterance_to_the_next() {
        let mut state = WorkerState::default();
        let after = state.on_report(Some(SessionReport {
            pasted: Some(pasted(A, "One.", false)),
            ..SessionReport::default()
        }));
        assert_eq!(
            after,
            AfterDelivery {
                notice_showing: false,
                end_session: false,
            }
        );
        assert_eq!(state.last, last(A, "One."));

        // Blocked by the focus guard: nothing reached a window, a notice shows.
        let after = state.on_report(Some(SessionReport {
            notice: true,
            ..SessionReport::default()
        }));
        assert!(after.notice_showing);
        assert_eq!(state.last, last(A, "One."), "unchanged");

        // A cancelled delivery reports nothing.
        assert!(!state.on_report(None).notice_showing);
        assert_eq!(state.last, last(A, "One."));
    }

    const STOP: Option<Control> = Some(Control::StopListening);

    /// The session rules with the default config (no rules file).
    fn rules(formatting: bool, text: String) -> (String, bool, Option<Control>) {
        apply_rules(formatting, text, &voice_rules::Config::default())
    }

    #[test]
    fn session_rules_use_the_rules_file_config() {
        let base = voice_rules::Config::from_json(
            r#"{"stop_phrases": ["end session"], "send_relaxed": false}"#,
        )
        .unwrap();
        // The control-only check (voice rules off) hears the file's stop phrase.
        assert_eq!(
            apply_rules(false, "Thanks. End session.".into(), &base),
            ("Thanks.".into(), false, STOP)
        );
        assert_eq!(
            apply_rules(false, "Thanks. Stop listening.".into(), &base),
            ("Thanks. Stop listening.".into(), false, None)
        );
        assert_eq!(
            apply_rules(true, "Sounds good send".into(), &base),
            ("Sounds good send".into(), false, None)
        );
        assert_eq!(
            rules(true, "Sounds good send".into()),
            ("Sounds good".into(), true, None)
        );
    }

    #[test]
    fn stop_listening_is_heard_with_voice_rules_off() {
        assert_eq!(
            rules(false, "Thanks. Stop listening.".into()),
            ("Thanks.".into(), false, STOP)
        );
        assert_eq!(
            rules(false, "Stop listening.".into()),
            (String::new(), false, STOP)
        );
        // Rules off: no formatting, no send.
        assert_eq!(
            rules(false, "Okay. Send.".into()),
            ("Okay. Send.".into(), false, None)
        );
    }

    #[test]
    fn stop_listening_with_voice_rules_on_keeps_formatting_and_send() {
        assert_eq!(
            rules(true, "Okay. Send. Stop listening.".into()),
            ("Okay.".into(), true, STOP)
        );
        assert_eq!(
            rules(true, "Hello new line world".into()),
            ("Hello\nworld".into(), false, None)
        );
    }

    #[test]
    fn stop_listening_mid_sentence_is_plain_text() {
        for formatting in [false, true] {
            let text = "I will stop listening to music.";
            assert_eq!(
                rules(formatting, text.into()),
                (text.into(), false, None),
                "formatting={formatting}"
            );
        }
        assert_eq!(rules(true, String::new()), (String::new(), false, None));
    }

    #[test]
    fn stop_listening_ends_the_session_once_after_its_text_is_pasted() {
        let mut state = WorkerState::default();
        assert!(state.accepts());
        let after = state.on_report(Some(SessionReport {
            pasted: Some(pasted(A, "Thanks.", false)),
            control: STOP,
            ..SessionReport::default()
        }));
        assert!(after.end_session);
        assert_eq!(state.last, last(A, "Thanks."), "its text was pasted first");
        assert!(!state.accepts(), "speech after it is dropped");
        let again = state.on_report(Some(SessionReport {
            control: STOP,
            ..SessionReport::default()
        }));
        assert!(!again.end_session, "asks only once");
    }

    #[test]
    fn a_bare_stop_listening_pastes_nothing_and_ends() {
        let mut state = WorkerState::default();
        let after = state.on_report(Some(SessionReport {
            control: STOP,
            ..SessionReport::default()
        }));
        assert!(after.end_session);
        assert_eq!(state.last, None);
    }

    // ---- Jarvis in session mode

    #[test]
    fn jarvis_focus_policy_per_action() {
        use voice_rules::KeyId;
        let focus_bound = [
            Action::Press(KeyId::Enter),
            Action::NewTab,
            Action::CloseTab,
        ];
        let free = [
            Action::Scroll { notches: 5 },
            Action::SwitchWindow,
            Action::Stop,
        ];
        for action in focus_bound {
            assert!(command_allowed(action, true, A, A), "{action:?}");
            assert!(!command_allowed(action, true, A, B), "{action:?}");
            assert!(!command_allowed(action, true, None, A), "{action:?}");
            assert!(
                command_allowed(action, false, A, B),
                "guard off: {action:?}"
            );
        }
        for action in free {
            assert!(command_allowed(action, true, A, B), "{action:?}");
            assert!(command_allowed(action, true, None, None), "{action:?}");
        }
        let d = delivery(true, A, None);
        assert!(!d.command_allowed(Action::NewTab, B));
        assert!(d.command_allowed(Action::Scroll { notches: -5 }, B));
    }

    #[test]
    fn jarvis_off_the_worker_never_arms() {
        let t0 = Instant::now();
        let mut state = WorkerState::default();
        state.arm.arm(t0, 4);
        assert!(!state.take_arm(false, Some(t0)), "Jarvis off");
        // Untouched: the same arm still works once Jarvis is on.
        assert!(state.take_arm(true, Some(t0)));
        // A report without Jarvis fields does exactly what on_report does.
        let mut plain = WorkerState::default();
        let mut timed = WorkerState::default();
        for report in [
            SessionReport {
                pasted: Some(pasted(A, "One.", false)),
                ..SessionReport::default()
            },
            SessionReport {
                control: STOP,
                ..SessionReport::default()
            },
        ] {
            let copy = SessionReport {
                pasted: report.pasted.clone(),
                notice: report.notice,
                control: report.control,
                ..SessionReport::default()
            };
            assert_eq!(
                plain.on_report(Some(report)),
                timed.on_report_at(Some(copy), Some(t0))
            );
            assert_eq!(plain.last, timed.last);
            assert_eq!(plain.stopped, timed.stopped);
        }
        assert!(!timed.take_arm(true, Some(t0)), "nothing armed");
    }

    #[test]
    fn jarvis_arm_is_measured_on_speech_times() {
        let t0 = Instant::now();
        let secs = |s: u64| t0 + Duration::from_secs(s);
        let mut state = WorkerState::default();
        // "Jarvis." ended at t0; the worker reports it whenever it likes.
        let after = state.on_report_at(
            Some(SessionReport {
                armed: Some(4),
                ..SessionReport::default()
            }),
            Some(t0),
        );
        assert!(!after.end_session);
        // "Scroll down." began 3 s after "Jarvis." ended: armed, once.
        assert!(state.take_arm(true, Some(secs(3))));
        assert!(!state.take_arm(true, Some(secs(3))));
        // Began 5 s after: not armed (pasted as text).
        state.on_report_at(
            Some(SessionReport {
                armed: Some(4),
                ..SessionReport::default()
            }),
            Some(t0),
        );
        assert!(!state.take_arm(true, Some(secs(5))));
        // No start time (the words handed over at stop): not armed.
        state.on_report_at(
            Some(SessionReport {
                armed: Some(4),
                ..SessionReport::default()
            }),
            Some(t0),
        );
        assert!(!state.take_arm(true, None));
        assert!(!state.take_arm(true, Some(t0)), "and the arm is gone");
    }

    #[test]
    fn jarvis_stop_clears_the_arm_and_confirmation_but_keeps_listening() {
        let t0 = Instant::now();
        let mut state = WorkerState::default();
        state.arm.arm(t0, 4);
        state.pending_confirmation = Some(Action::NewTab);
        let after = state.on_report_at(
            Some(SessionReport {
                action: true,
                stop: true,
                ..SessionReport::default()
            }),
            Some(t0),
        );
        assert!(!after.end_session, "Jarvis stop does not end the session");
        assert!(state.accepts());
        assert_eq!(state.pending_confirmation, None);
        assert!(!state.take_arm(true, Some(t0)));
    }

    #[test]
    fn jarvis_command_resets_spacing() {
        let mut state = WorkerState::default();
        state.on_report(Some(SessionReport {
            pasted: Some(pasted(A, "One.", false)),
            ..SessionReport::default()
        }));
        assert_eq!(state.last, last(A, "One."));
        let after = state.on_report_at(
            Some(SessionReport {
                action: true,
                ..SessionReport::default()
            }),
            None,
        );
        assert!(!after.end_session);
        assert_eq!(
            state.last, None,
            "the next utterance starts without a space"
        );
    }

    #[test]
    fn jarvis_command_then_stop_listening_ends_the_session() {
        let mut state = WorkerState::default();
        let after = state.on_report_at(
            Some(SessionReport {
                action: true,
                control: STOP,
                ..SessionReport::default()
            }),
            None,
        );
        assert!(after.end_session);
        assert!(!state.accepts());
        // "Jarvis, stop listening": ends, and does not arm.
        let t0 = Instant::now();
        let mut state = WorkerState::default();
        let after = state.on_report_at(
            Some(SessionReport {
                control: STOP,
                ..SessionReport::default()
            }),
            Some(t0),
        );
        assert!(after.end_session);
        assert!(!state.take_arm(true, Some(t0)));
    }

    // handy-voice standby: sessions started by voice.

    /// One utterance of a voice-started session, with this rules file.
    fn voice_delivery(config: &voice_rules::Config) -> SessionDelivery {
        SessionDelivery {
            may_submit: may_submit(true, config),
            ..delivery(true, A, None)
        }
    }

    #[test]
    fn a_voice_session_pastes_but_never_submits() {
        let config = voice_rules::Config::default();
        let d = voice_delivery(&config);
        for text in ["Sounds good send", "Send.", "Hello there."] {
            let (pasted, submit, control) = d.apply_rules(true, text.into(), &config);
            assert_eq!((pasted.as_str(), submit, control), (text, false, None));
        }
        // Not through Handy's own auto-submit either.
        let settings = AppSettings {
            auto_submit: true,
            ..get_default_settings()
        };
        for force_submit in [false, true] {
            let pasted = d.pasted_text("Hi.".into(), A, force_submit, &settings);
            assert!(!pasted.submitted);
            assert!(pasted.text.starts_with("Hi."), "still pasted");
        }
        // "Stop listening" ends it as always.
        assert_eq!(
            d.apply_rules(true, "Thanks. Stop listening.".into(), &config),
            ("Thanks.".into(), false, Some(Control::StopListening))
        );
    }

    #[test]
    fn jarvis_send_in_a_voice_session_submits_nothing() {
        let config = Arc::new(voice_rules::Config::default());
        // After a wake phrase or an arm it is no command, and it is swallowed
        // before any paste.
        for (text, armed) in [("Jarvis send", false), ("Send.", true)] {
            let command =
                jarvis_exec::command_in(true, text, || Arc::clone(&config), true, armed).unwrap();
            assert_eq!(command.step, jarvis_exec::JarvisStep::Swallow, "{text}");
        }
    }

    #[test]
    fn send_works_as_usual_when_allowed_or_in_a_hotkey_session() {
        let off = voice_rules::Config::default();
        let on = voice_rules::Config {
            standby_session_send: true,
            ..voice_rules::Config::default()
        };
        let settings = AppSettings {
            auto_submit: true,
            ..get_default_settings()
        };
        let hotkey = SessionDelivery {
            may_submit: may_submit(false, &off),
            ..delivery(true, A, None)
        };
        for d in [voice_delivery(&on), hotkey] {
            assert_eq!(
                d.apply_rules(true, "Sounds good send".into(), &on),
                ("Sounds good".into(), true, None)
            );
            assert!(d.pasted_text("Hi.".into(), A, false, &settings).submitted);
        }
    }

    #[test]
    fn the_idle_timeout_is_for_voice_sessions_only() {
        let default = voice_rules::Config::default().standby_session_idle_timeout_s;
        assert_eq!(default, 300);
        assert_eq!(idle_timeout_s(true, 0, default), 300);
        assert_eq!(idle_timeout_s(true, 120, default), 120, "the shorter one");
        assert_eq!(idle_timeout_s(true, 900, default), 300);
        assert_eq!(idle_timeout_s(true, 900, 0), 900);
        assert_eq!(idle_timeout_s(true, 0, 0), 0, "off");
        for safety in [0, 120, 900] {
            assert_eq!(idle_timeout_s(false, safety, default), safety);
        }
    }

    #[test]
    fn speech_restarts_the_idle_timeout_of_a_voice_session() {
        let timeout = idle_timeout_s(true, 0, 300);
        let s = Duration::from_secs;
        let shared = Shared::new();
        let started = shared.last_speech();
        assert!(!safety_timeout_due(timeout, started, started + s(299)));
        assert!(safety_timeout_due(timeout, started, started + s(300)));
        std::thread::sleep(Duration::from_millis(5));
        shared.heard_speech();
        let spoke = shared.last_speech();
        assert!(!safety_timeout_due(timeout, spoke, started + s(300)));
        assert!(safety_timeout_due(timeout, spoke, spoke + s(300)));
        // A hotkey session of any length goes on.
        let hotkey = idle_timeout_s(false, 0, 300);
        assert!(!safety_timeout_due(hotkey, started, started + s(100_000)));
    }

    #[test]
    fn safety_timeout_off_never_fires() {
        let t0 = Instant::now();
        let much_later = t0 + Duration::from_secs(30 * 24 * 3600);
        assert!(!safety_timeout_due(0, t0, much_later));
        assert_eq!(get_default_settings().session_safety_timeout_s, 0);
    }

    #[test]
    fn safety_timeout_fires_after_that_long_without_speech() {
        let t0 = Instant::now();
        let s = Duration::from_secs;
        assert!(!safety_timeout_due(600, t0, t0 + s(599)));
        assert!(safety_timeout_due(600, t0, t0 + s(600)));
        assert!(safety_timeout_due(600, t0, t0 + s(601)));
        // Speech later than now (clock read in a different order) never fires.
        assert!(!safety_timeout_due(600, t0 + s(10), t0));
    }

    #[test]
    fn speech_restarts_the_safety_timeout() {
        let shared = Shared::new();
        let before = shared.last_speech();
        std::thread::sleep(Duration::from_millis(5));
        shared.heard_speech();
        let after = shared.last_speech();
        assert!(after > before);
        assert!(!safety_timeout_due(
            1,
            after,
            after + Duration::from_millis(999)
        ));
    }
}
