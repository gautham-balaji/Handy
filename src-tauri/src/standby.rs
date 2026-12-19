//! handy-voice: hands-free standby, where Handy listens for "Hey Jarvis" while
//! nobody is dictating. Design: voice/docs/design/standby-wake.md.
//!
//! This file holds only the decisions: which state standby is in
//! ([`StandbyController`]), which speech is worth transcribing ([`AsrGate`]),
//! what a transcript means ([`act_on`]) and what pauses standby
//! ([`pause_reasons`]). It opens no microphone, plays nothing and sends no
//! input; the app does that through [`StandbyHost`].
//!
//! Privacy: speech that is not a wake phrase or a command is transcribed only
//! to be discarded. Nothing here returns or logs any of its words, and
//! [`standby_log`] cannot be given text that was not written in the source.

use crate::audio_toolkit::constants::WHISPER_SAMPLE_RATE;
use crate::audio_toolkit::segmenter::{Cut, SegmenterConfig};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};
use voice_rules::{Action, Config, StandbyParse};

// ---- logging

/// The only way standby logs: a fixed code and counts, never a `String`.
pub(crate) fn standby_log(code: &'static str, numbers: &[(&'static str, u64)]) {
    log::info!("{}", standby_line(code, numbers));
}

fn standby_line(code: &'static str, numbers: &[(&'static str, u64)]) -> String {
    let mut line = format!("standby {code}");
    for (name, n) in numbers {
        line.push_str(&format!(" {name}={n}"));
    }
    line
}

// ---- what pauses standby

/// Why standby is paused. It resumes only when every reason is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PauseReason {
    /// "Jarvis, stop listening".
    Voice,
    /// The tray item.
    Tray,
    Battery,
    Locked,
    /// The computer just woke from sleep.
    Asleep,
    /// Another app is recording.
    MicBusy,
    Fullscreen,
    MicError,
    /// No wake for `standby_max_hours`.
    Timeout,
}

impl PauseReason {
    pub(crate) const ALL: [PauseReason; 9] = [
        PauseReason::Voice,
        PauseReason::Tray,
        PauseReason::Battery,
        PauseReason::Locked,
        PauseReason::Asleep,
        PauseReason::MicBusy,
        PauseReason::Fullscreen,
        PauseReason::MicError,
        PauseReason::Timeout,
    ];

    /// The user paused, so only the user resumes.
    fn is_manual(self) -> bool {
        matches!(self, PauseReason::Voice | PauseReason::Tray)
    }

    /// The log line for a pause with this reason.
    fn code(self) -> &'static str {
        match self {
            PauseReason::Voice => "state=paused reason=voice",
            PauseReason::Tray => "state=paused reason=tray",
            PauseReason::Battery => "state=paused reason=battery",
            PauseReason::Locked => "state=paused reason=locked",
            PauseReason::Asleep => "state=paused reason=asleep",
            PauseReason::MicBusy => "state=paused reason=mic_busy",
            PauseReason::Fullscreen => "state=paused reason=fullscreen",
            PauseReason::MicError => "state=paused reason=mic_error",
            PauseReason::Timeout => "state=paused reason=timeout",
        }
    }
}

/// A set of [`PauseReason`]s.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct PauseSet(u16);

impl PauseSet {
    pub(crate) fn insert(&mut self, reason: PauseReason) {
        self.0 |= 1 << reason as u16;
    }

    pub(crate) fn remove(&mut self, reason: PauseReason) {
        self.0 &= !(1 << reason as u16);
    }

    pub(crate) fn contains(self, reason: PauseReason) -> bool {
        self.0 & (1 << reason as u16) != 0
    }

    pub(crate) fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub(crate) fn iter(self) -> impl Iterator<Item = PauseReason> {
        PauseReason::ALL
            .into_iter()
            .filter(move |r| self.contains(*r))
    }
}

impl FromIterator<PauseReason> for PauseSet {
    fn from_iter<I: IntoIterator<Item = PauseReason>>(reasons: I) -> Self {
        let mut set = PauseSet::default();
        for reason in reasons {
            set.insert(reason);
        }
        set
    }
}

impl std::fmt::Debug for PauseSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}

/// What the supervisor sees at one tick.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct PauseInputs {
    pub on_battery: bool,
    pub locked: bool,
    /// From [`SleepDetector::tick`].
    pub asleep: bool,
    pub mic_busy: bool,
    pub fullscreen: bool,
    pub mic_failed: bool,
    /// Since the last wake, or since standby started or was resumed.
    pub since_wake: Duration,
}

/// The automatic reasons to pause right now. Some only count when the rules
/// file asks for them.
pub(crate) fn pause_reasons(inputs: &PauseInputs, config: &Config) -> PauseSet {
    let max_idle = Duration::from_secs(u64::from(config.standby_max_hours) * 3600);
    [
        (
            PauseReason::Battery,
            inputs.on_battery && config.standby_pause_on_battery,
        ),
        (PauseReason::Locked, inputs.locked),
        (PauseReason::Asleep, inputs.asleep),
        (
            PauseReason::MicBusy,
            inputs.mic_busy && config.standby_pause_when_mic_busy,
        ),
        (
            PauseReason::Fullscreen,
            inputs.fullscreen && config.standby_pause_fullscreen,
        ),
        (PauseReason::MicError, inputs.mic_failed),
        (
            PauseReason::Timeout,
            !max_idle.is_zero() && inputs.since_wake >= max_idle,
        ),
    ]
    .into_iter()
    .filter_map(|(reason, applies)| applies.then_some(reason))
    .collect()
}

/// A gap this long between two ticks means the computer was asleep.
const SLEEP_JUMP: Duration = Duration::from_secs(30);
/// How long the microphone gets to come back after a sleep.
const WAKE_DELAY: Duration = Duration::from_secs(3);

/// Notices a sleep from a jump in the wall clock between two ticks.
#[derive(Debug, Default)]
pub(crate) struct SleepDetector {
    last_tick: Option<SystemTime>,
    wait_until: Option<SystemTime>,
}

impl SleepDetector {
    /// True from the first tick after a sleep until `WAKE_DELAY` later.
    pub(crate) fn tick(&mut self, now: SystemTime) -> bool {
        match self
            .last_tick
            .replace(now)
            .map(|last| now.duration_since(last))
        {
            Some(Ok(gap)) if gap > SLEEP_JUMP => self.wait_until = Some(now + WAKE_DELAY),
            // The clock was set back: the old deadline means nothing now.
            Some(Err(_)) => self.wait_until = None,
            _ => {}
        }
        if self.wait_until.is_some_and(|until| now >= until) {
            self.wait_until = None;
        }
        self.wait_until.is_some()
    }
}

// ---- the state machine

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StandbyState {
    Off,
    /// The microphone is open and the indicator shows.
    Standby,
    /// A single recording, or its processing, has the microphone.
    Busy,
    /// A hands-free session has the microphone.
    Session,
    Paused(PauseSet),
}

/// Who took the microphone from standby.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Owner {
    Recording,
    Session,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StandbySound {
    On,
    Off,
}

/// What the controller needs done. The app implements it; tests fake it.
pub(crate) trait StandbyHost {
    /// Shows the standby indicator. False when it cannot be shown.
    fn show_indicator(&mut self) -> bool;
    fn hide_indicator(&mut self);
    /// Opens the microphone for standby. False when that fails.
    fn start_listening(&mut self) -> bool;
    /// Standby no longer listens: whatever it still has queued is void. Called
    /// on every way out. After a takeover the recording has the microphone, and
    /// its stream must stay open; otherwise [`Self::release`] follows.
    fn stop_listening(&mut self);
    /// Standby is paused or off: closes the microphone (a recording that has
    /// it closes it at its end) and no longer keeps the model loaded.
    /// `unload`: the model may be unloaded right away, as nothing is using it.
    fn release(&mut self, unload: bool) {
        let _ = unload;
    }
    /// Whether standby's capture really runs. A recording that took the
    /// microphone and then failed to start leaves none.
    fn is_listening(&mut self) -> bool {
        true
    }
    /// Whether [`Self::start_listening`] failed only because a recording just
    /// took the microphone.
    fn recording_has_microphone(&mut self) -> bool {
        false
    }
    fn play(&mut self, sound: StandbySound);
    fn log(&mut self, code: &'static str);
}

/// Which state standby is in. It listens only while it is on, nothing pauses
/// it and nothing else is recording, and never without the indicator: the
/// indicator shows before the microphone opens and hides after it closes.
#[derive(Debug)]
pub(crate) struct StandbyController {
    on: bool,
    pauses: PauseSet,
    owner: Option<Owner>,
    listening: bool,
    /// It has the model and the stream, also while a recording uses them.
    holds: bool,
    /// The last state logged.
    logged: StandbyState,
}

impl StandbyController {
    pub(crate) fn new() -> Self {
        Self {
            on: false,
            pauses: PauseSet::default(),
            owner: None,
            listening: false,
            holds: false,
            logged: StandbyState::Off,
        }
    }

    pub(crate) fn state(&self) -> StandbyState {
        match self.owner {
            _ if !self.on => StandbyState::Off,
            Some(Owner::Recording) => StandbyState::Busy,
            Some(Owner::Session) => StandbyState::Session,
            None if self.pauses.is_empty() => StandbyState::Standby,
            None => StandbyState::Paused(self.pauses),
        }
    }

    /// Turns standby on. Without a loaded model or an indicator it stays off.
    pub(crate) fn enable(&mut self, host: &mut (impl StandbyHost + ?Sized), model_loaded: bool) {
        if self.on {
            return;
        }
        if !model_loaded {
            host.log("refused reason=model_not_loaded");
            return;
        }
        self.on = true;
        self.pauses = PauseSet::default();
        self.settle(host, true);
    }

    pub(crate) fn disable(&mut self, host: &mut (impl StandbyHost + ?Sized)) {
        self.on = false;
        self.settle(host, false);
    }

    /// A recording or session starts, by hotkey or by voice.
    pub(crate) fn recording_started(
        &mut self,
        owner: Owner,
        host: &mut (impl StandbyHost + ?Sized),
    ) {
        self.owner = Some(owner);
        self.settle(host, false);
    }

    /// A recording or session wanted to start and did not. If it had already
    /// taken the microphone, standby must not go on believing that it
    /// listens: it starts again, or pauses if the microphone is broken.
    pub(crate) fn start_failed(&mut self, host: &mut (impl StandbyHost + ?Sized)) {
        if self.listening && !host.is_listening() {
            self.recording_started(Owner::Recording, host);
            self.coordinator_idle(host);
        }
    }

    /// Nothing is recording or processing any more. Harmless to repeat.
    pub(crate) fn coordinator_idle(&mut self, host: &mut (impl StandbyHost + ?Sized)) {
        self.owner = None;
        self.settle(host, false);
    }

    /// The user pauses, by voice or from the tray.
    pub(crate) fn pause(&mut self, reason: PauseReason, host: &mut (impl StandbyHost + ?Sized)) {
        if !self.on {
            return;
        }
        let was_listening = self.listening;
        self.pauses.insert(reason);
        self.settle(host, false);
        if was_listening {
            host.play(StandbySound::Off);
        }
    }

    /// The supervisor's current reasons. The user's own pauses stay.
    pub(crate) fn set_auto_pauses(
        &mut self,
        reasons: PauseSet,
        host: &mut (impl StandbyHost + ?Sized),
    ) {
        if !self.on {
            return;
        }
        let was_listening = self.listening;
        let had_error = self.pauses.contains(PauseReason::MicError);
        let manual = self.pauses.iter().filter(|r| r.is_manual());
        let auto = reasons.iter().filter(|r| !r.is_manual());
        self.pauses = manual.chain(auto).collect();
        let failed = !had_error && self.pauses.contains(PauseReason::MicError);
        if had_error {
            // Already announced: a retry that fails again stays silent.
            self.settle_after_error(host);
        } else {
            self.settle(host, true);
        }
        if was_listening && failed {
            host.play(StandbySound::Off);
        }
    }

    /// The user resumes from the tray. It also retries a failed microphone
    /// and ends a `standby_max_hours` pause; the caller restarts that clock.
    pub(crate) fn resume(&mut self, host: &mut (impl StandbyHost + ?Sized)) {
        for reason in [
            PauseReason::Voice,
            PauseReason::Tray,
            PauseReason::Timeout,
            PauseReason::MicError,
        ] {
            self.pauses.remove(reason);
        }
        self.settle(host, true);
    }

    /// Opens or closes the microphone to match the state. `announce`: play
    /// the on tone if standby starts listening.
    fn settle(&mut self, host: &mut (impl StandbyHost + ?Sized), announce: bool) {
        if self.apply(host, announce) {
            host.play(StandbySound::Off);
        }
        self.log_state(host);
    }

    fn settle_after_error(&mut self, host: &mut (impl StandbyHost + ?Sized)) {
        self.apply(host, true);
        self.log_state(host);
    }

    /// Returns whether the microphone failed to open.
    fn apply(&mut self, host: &mut (impl StandbyHost + ?Sized), announce: bool) -> bool {
        let wanted = self.state() == StandbyState::Standby;
        if self.listening && !wanted {
            host.stop_listening();
            self.listening = false;
            // Before the indicator hides, so the microphone closes first.
            self.release_unless_active(host);
            host.hide_indicator();
            return false;
        }
        // Paused or turned off while a recording has the microphone.
        self.release_unless_active(host);
        if wanted == self.listening {
            return false;
        }
        if !host.show_indicator() {
            // Never listen without a visible sign.
            self.on = false;
            self.release_unless_active(host);
            host.log("refused reason=no_indicator");
            return false;
        }
        if !host.start_listening() {
            host.hide_indicator();
            if host.recording_has_microphone() {
                // Its start is about to be reported; standby is back after it.
                return false;
            }
            self.pauses.insert(PauseReason::MicError);
            self.release_unless_active(host);
            return true;
        }
        self.listening = true;
        self.holds = true;
        if announce {
            host.play(StandbySound::On);
        }
        false
    }

    /// Gives up the microphone and the model once standby is paused or off. A
    /// recording alone changes nothing: standby wants both right after it.
    fn release_unless_active(&mut self, host: &mut (impl StandbyHost + ?Sized)) {
        let active = self.on && self.pauses.is_empty();
        if self.holds && !active {
            self.holds = false;
            host.release(self.owner.is_none());
        }
    }

    /// Logs a change to standby, paused or off. Recordings and sessions have
    /// their own lines.
    fn log_state(&mut self, host: &mut (impl StandbyHost + ?Sized)) {
        let state = self.state();
        if state == self.logged {
            return;
        }
        match state {
            StandbyState::Off => host.log("state=off"),
            StandbyState::Standby => host.log("state=standby"),
            StandbyState::Paused(reasons) => reasons.iter().for_each(|r| host.log(r.code())),
            StandbyState::Busy | StandbyState::Session => {}
        }
        self.logged = state;
    }
}

// ---- the running standby, if there is one

/// The controller and what it controls, while standby is on.
struct Running {
    controller: StandbyController,
    host: Box<dyn StandbyHost + Send>,
}

/// Holds the [`Running`] standby; empty while standby is off, and then every
/// call below does nothing.
struct Slot(Mutex<Option<Running>>);

static STANDBY: Slot = Slot(Mutex::new(None));

impl Slot {
    /// Runs `f` on the running standby. Forgets it once it is off.
    fn with(&self, f: impl FnOnce(&mut StandbyController, &mut dyn StandbyHost)) {
        let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(running) = slot.as_mut() else {
            return;
        };
        f(&mut running.controller, running.host.as_mut());
        if running.controller.state() == StandbyState::Off {
            *slot = None;
        }
    }

    fn start_result(&self, started: bool, session: bool) {
        self.with(|controller, host| match (started, session) {
            (false, _) => controller.start_failed(host),
            (true, false) => controller.recording_started(Owner::Recording, host),
            (true, true) => controller.recording_started(Owner::Session, host),
        });
    }
}

/// The coordinator started a recording or session, or failed to.
pub(crate) fn start_result(started: bool, session: bool) {
    STANDBY.start_result(started, session);
}

/// The coordinator is idle: standby may listen again. Harmless to repeat.
pub(crate) fn resume_if_enabled() {
    STANDBY.with(|controller, host| controller.coordinator_idle(host));
}

// ---- which speech is transcribed

/// How standby cuts speech into utterances.
pub(crate) fn segmenter_config(config: &Config) -> SegmenterConfig {
    SegmenterConfig {
        silence_ms: u64::from(config.standby_silence_ms),
        min_speech_ms: u64::from(config.standby_min_speech_ms),
        max_utterance_ms: u64::from(config.standby_max_utterance_ms),
    }
}

/// Decides which standby audio reaches the ASR. Stage A: VAD segments plus
/// rules ([`AsrGate`]). Stage B, if it is ever needed: a keyword spotter.
pub(crate) trait WakeGate: Send {
    /// Every VAD-kept frame (16 kHz mono), on the sink's delivery thread.
    /// Must be cheap and never block. Stage A ignores it.
    fn feed(&mut self, frame: &[f32]) {
        let _ = frame;
    }
    /// A segment the sink cut. Decides what happens to it.
    fn gate(&mut self, segment: &SegmentInfo, now: Instant) -> Gate;
    /// Standby (re)started or was taken over: forget the audio heard so far.
    /// Cost limits stay, or every dictation would clear them.
    fn reset(&mut self);
}

/// A segment without its audio.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SegmentInfo {
    pub cut: Cut,
    pub samples: usize,
    /// It is the rest of an utterance that ran past the length cap: the
    /// answer of [`continues_long_speech`].
    pub continues_long_speech: bool,
    pub speech_start: Option<Instant>,
    pub speech_end: Option<Instant>,
}

/// Whether a segment whose speech began at `speech_start` is the rest of the
/// `previous` one, which was cut for its length. Speech that begins more than
/// `standby_silence_ms` after that one ended is new, whatever came before.
pub(crate) fn continues_long_speech(
    previous: Option<&SegmentInfo>,
    speech_start: Option<Instant>,
    config: &Config,
) -> bool {
    let Some(previous) = previous.filter(|p| matches!(p.cut, Cut::MaxLength | Cut::HardCut)) else {
        return false;
    };
    let silence = Duration::from_millis(u64::from(config.standby_silence_ms));
    match (previous.speech_end, speech_start) {
        (Some(end), Some(start)) => start.saturating_duration_since(end) <= silence,
        // Without both times the gap is unknown, so it counts as none.
        _ => true,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Gate {
    /// Drop it untranscribed.
    Skip(SkipReason),
    /// Run the ASR and [`act_on`] its text.
    Transcribe,
    /// The gate itself is sure: act without the ASR (Stage B).
    Heard(StandbyParse),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SkipReason {
    /// Too long for a wake phrase or command, or the rest of such speech.
    Long,
    /// It waited too long: a command must run when it was said.
    Stale,
    RateLimited,
}

/// The oldest a segment may be, from the end of its speech.
const STALE: Duration = Duration::from_millis(2000);
const MINUTE: Duration = Duration::from_secs(60);
const MAX_BACKOFF: Duration = Duration::from_secs(600);
/// This long without a backoff, the next one is short again.
const BACKOFF_MEMORY: Duration = Duration::from_secs(300);

/// Stage A: short, fresh utterances that do not continue a long one, as many
/// as the rate limit allows.
#[derive(Debug)]
pub(crate) struct AsrGate {
    max_samples: usize,
    limiter: AsrLimiter,
}

impl AsrGate {
    pub(crate) fn new(config: &Config) -> Self {
        let mut gate = Self {
            max_samples: 0,
            limiter: AsrLimiter::default(),
        };
        gate.configure(config);
        gate
    }

    /// Takes over an edited rules file, keeping the counts.
    pub(crate) fn configure(&mut self, config: &Config) {
        let cap_ms = u64::from(config.standby_max_utterance_ms);
        self.max_samples = (cap_ms * u64::from(WHISPER_SAMPLE_RATE) / 1000) as usize;
        self.limiter.per_minute = config.standby_max_transcriptions_per_min.max(1);
        self.limiter.first_backoff = Duration::from_secs(u64::from(config.standby_backoff_s));
    }

    /// Whether a wake phrase or command could have this shape.
    fn is_candidate(&self, segment: &SegmentInfo) -> bool {
        segment.cut == Cut::Pause
            && !segment.continues_long_speech
            && segment.samples <= self.max_samples
    }

    /// Which of the segments waiting in the queue, oldest first, to gate: the
    /// newest candidate. The rest are too old by now.
    pub(crate) fn newest_candidate(&self, waiting: &[SegmentInfo]) -> Option<usize> {
        waiting.iter().rposition(|s| self.is_candidate(s))
    }
}

impl WakeGate for AsrGate {
    fn gate(&mut self, segment: &SegmentInfo, now: Instant) -> Gate {
        if !self.is_candidate(segment) {
            return Gate::Skip(SkipReason::Long);
        }
        // Without an end time its age is unknown, so it counts as old.
        let fresh = segment
            .speech_end
            .is_some_and(|end| now.saturating_duration_since(end) <= STALE);
        if !fresh {
            return Gate::Skip(SkipReason::Stale);
        }
        if !self.limiter.allow(now) {
            return Gate::Skip(SkipReason::RateLimited);
        }
        Gate::Transcribe
    }

    fn reset(&mut self) {}
}

/// A token bucket that holds one minute's transcriptions. Running it dry
/// starts a backoff, which doubles while that keeps happening.
#[derive(Debug, Default)]
struct AsrLimiter {
    per_minute: u32,
    first_backoff: Duration,
    /// Time credit, at most a minute; one transcription costs its share of a
    /// minute. `None` until the first use: full.
    credit: Option<(Duration, Instant)>,
    backoff: Option<Backoff>,
}

#[derive(Debug, Clone, Copy)]
struct Backoff {
    length: Duration,
    until: Instant,
}

impl AsrLimiter {
    fn allow(&mut self, now: Instant) -> bool {
        if self.backoff.is_some_and(|b| now < b.until) {
            return false;
        }
        let credit = match self.credit {
            Some((credit, at)) => (credit + now.saturating_duration_since(at)).min(MINUTE),
            None => MINUTE,
        };
        let cost = MINUTE / self.per_minute;
        if credit >= cost {
            self.credit = Some((credit - cost, now));
            return true;
        }
        self.credit = Some((credit, now));
        let length = match self.backoff {
            Some(last) if now.saturating_duration_since(last.until) < BACKOFF_MEMORY => {
                last.length * 2
            }
            _ => self.first_backoff,
        }
        .min(MAX_BACKOFF);
        self.backoff = Some(Backoff {
            length,
            until: now + length,
        });
        false
    }
}

// ---- what a transcript means

/// What to do about one utterance. It carries none of its words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StandbyAct {
    StartSession,
    PauseStandby,
    Arm,
    Run(Action),
    /// A known command that may not run directly from standby.
    NotAllowed,
    Unmatched,
    Nothing,
}

/// Whether `action` is in the standby safe set. Two scroll commands set to
/// the same amount do the same thing, so either one allows it.
fn allowed_in_standby(action: Action, config: &Config) -> bool {
    match action {
        Action::Press(key) => config.standby_keys.contains(&key),
        action => config
            .standby_commands
            .iter()
            .any(|c| c.action(&config.jarvis_scroll_notches) == action),
    }
}

/// What the meaning of an utterance depends on.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Context<'a> {
    pub config: &'a Config,
    /// It follows a wake phrase alone closely enough.
    pub armed: bool,
    /// The `jarvis_enabled` setting. When off, only the start and pause
    /// phrases count.
    pub jarvis_on: bool,
}

fn act_on_parse(parse: StandbyParse, context: &Context) -> StandbyAct {
    match parse {
        StandbyParse::StartSession => StandbyAct::StartSession,
        StandbyParse::PauseStandby => StandbyAct::PauseStandby,
        _ if !context.jarvis_on => StandbyAct::Nothing,
        StandbyParse::Arm => StandbyAct::Arm,
        StandbyParse::Command(action) if allowed_in_standby(action, context.config) => {
            StandbyAct::Run(action)
        }
        StandbyParse::Command(_) => StandbyAct::NotAllowed,
        StandbyParse::Unmatched => StandbyAct::Unmatched,
        StandbyParse::Discard => StandbyAct::Nothing,
    }
}

/// What a standby transcript asks for.
pub(crate) fn act_on(text: &str, context: &Context) -> StandbyAct {
    act_on_parse(
        voice_rules::parse_standby(text, context.config, context.armed),
        context,
    )
}

/// One segment from gate to decision. `transcribe` runs only if the gate says
/// so (`None`: it failed), and its text is dropped here.
pub(crate) fn hear(
    segment: &SegmentInfo,
    now: Instant,
    gate: &mut impl WakeGate,
    transcribe: impl FnOnce() -> Option<String>,
    context: &Context,
    stats: &mut StandbyStats,
) -> StandbyAct {
    stats.segments += 1;
    let act = match gate.gate(segment, now) {
        Gate::Skip(reason) => {
            stats.skip(reason);
            return StandbyAct::Nothing;
        }
        Gate::Heard(parse) => act_on_parse(parse, context),
        Gate::Transcribe => {
            stats.transcribed += 1;
            transcribe().map_or(StandbyAct::Nothing, |text| act_on(&text, context))
        }
    };
    match act {
        StandbyAct::StartSession => stats.wakes += 1,
        StandbyAct::Run(_) | StandbyAct::NotAllowed => stats.commands += 1,
        StandbyAct::Unmatched => stats.unmatched += 1,
        StandbyAct::PauseStandby | StandbyAct::Arm | StandbyAct::Nothing => {}
    }
    act
}

const STATS_EVERY: Duration = Duration::from_secs(600);

/// Counts for the one aggregate line every 10 minutes. There is no line per
/// segment, so the log does not show when someone was talking.
#[derive(Debug, Default)]
pub(crate) struct StandbyStats {
    since: Option<Instant>,
    pub segments: u64,
    pub blips: u64,
    pub skipped_long: u64,
    pub skipped_stale: u64,
    pub rate_limited: u64,
    pub transcribed: u64,
    pub wakes: u64,
    pub commands: u64,
    pub unmatched: u64,
}

impl StandbyStats {
    pub(crate) fn skip(&mut self, reason: SkipReason) {
        match reason {
            SkipReason::Long => self.skipped_long += 1,
            SkipReason::Stale => self.skipped_stale += 1,
            SkipReason::RateLimited => self.rate_limited += 1,
        }
    }

    /// Moves what the standby sink counted since the last call into `blips`.
    /// The sink drops those itself, so they never come by as segments.
    pub(crate) fn take_blips(&mut self, sink_count: &AtomicU64) {
        self.blips += sink_count.swap(0, Ordering::Relaxed);
    }

    /// Logs the counts and starts over, at most every 10 minutes. The first
    /// call only starts the clock.
    pub(crate) fn log_if_due(
        &mut self,
        now: Instant,
        log: impl FnOnce(&'static str, &[(&'static str, u64)]),
    ) {
        let since = *self.since.get_or_insert(now);
        if now.saturating_duration_since(since) < STATS_EVERY {
            return;
        }
        log(
            "stats",
            &[
                ("segments", self.segments),
                ("blips", self.blips),
                ("skipped_long", self.skipped_long),
                ("skipped_stale", self.skipped_stale),
                ("rate_limited", self.rate_limited),
                ("transcribed", self.transcribed),
                ("wakes", self.wakes),
                ("commands", self.commands),
                ("unmatched", self.unmatched),
            ],
        );
        *self = Self {
            since: Some(now),
            ..Self::default()
        };
    }
}

// Every test is pure: no audio, no input and no sound.
#[cfg(test)]
mod tests {
    use super::*;
    use voice_rules::{CommandId, KeyId};
    use PauseReason::*;

    /// Records what the controller asked for, and checks the invariant that
    /// the microphone is never open without the indicator.
    #[derive(Default)]
    struct FakeHost {
        no_indicator: bool,
        no_microphone: bool,
        shown: bool,
        open: bool,
        /// A recording took the microphone, then did not start.
        lost: bool,
        /// A recording has the microphone.
        taken: bool,
        released: Vec<bool>,
        calls: Vec<&'static str>,
        sounds: Vec<StandbySound>,
        log: Vec<&'static str>,
    }

    impl StandbyHost for FakeHost {
        fn show_indicator(&mut self) -> bool {
            self.calls.push("show");
            self.shown = !self.no_indicator;
            self.shown
        }
        fn hide_indicator(&mut self) {
            assert!(!self.open, "hidden while the microphone is open");
            self.calls.push("hide");
            self.shown = false;
        }
        fn start_listening(&mut self) -> bool {
            assert!(self.shown, "opened without the indicator");
            assert!(!self.open, "opened twice");
            self.calls.push("open");
            self.open = !self.no_microphone && !self.taken;
            self.lost = false;
            self.open
        }
        fn release(&mut self, unload: bool) {
            assert!(!self.open, "still listening");
            self.released.push(unload);
        }
        fn is_listening(&mut self) -> bool {
            self.open && !self.lost
        }
        fn recording_has_microphone(&mut self) -> bool {
            self.taken
        }
        fn stop_listening(&mut self) {
            self.calls.push("close");
            self.open = false;
        }
        fn play(&mut self, sound: StandbySound) {
            self.sounds.push(sound);
        }
        fn log(&mut self, code: &'static str) {
            self.log.push(code);
        }
    }

    impl FakeHost {
        fn sounds(&mut self) -> Vec<StandbySound> {
            std::mem::take(&mut self.sounds)
        }
    }

    fn set(reasons: &[PauseReason]) -> PauseSet {
        reasons.iter().copied().collect()
    }

    fn paused(reasons: &[PauseReason]) -> StandbyState {
        StandbyState::Paused(set(reasons))
    }

    /// A controller in Standby, with a host that has recorded nothing yet.
    fn listening() -> (StandbyController, FakeHost) {
        let mut host = FakeHost::default();
        let mut c = StandbyController::new();
        c.enable(&mut host, true);
        assert_eq!(c.state(), StandbyState::Standby);
        (
            c,
            FakeHost {
                shown: host.shown,
                open: host.open,
                ..FakeHost::default()
            },
        )
    }

    #[test]
    fn enabling_shows_the_indicator_then_opens_the_microphone() {
        let mut host = FakeHost::default();
        let mut c = StandbyController::new();
        assert_eq!(c.state(), StandbyState::Off);
        c.enable(&mut host, true);
        assert_eq!(c.state(), StandbyState::Standby);
        assert_eq!(host.calls, ["show", "open"]);
        assert_eq!(host.sounds(), [StandbySound::On]);
        assert_eq!(host.log, ["state=standby"]);
        c.enable(&mut host, true);
        assert_eq!(host.calls.len(), 2, "already on");
    }

    #[test]
    fn without_a_model_or_an_indicator_it_stays_off() {
        let mut host = FakeHost::default();
        let mut c = StandbyController::new();
        c.enable(&mut host, false);
        assert_eq!(c.state(), StandbyState::Off);
        assert!(host.calls.is_empty());
        assert_eq!(host.log, ["refused reason=model_not_loaded"]);

        let mut host = FakeHost {
            no_indicator: true,
            ..FakeHost::default()
        };
        c.enable(&mut host, true);
        assert_eq!(c.state(), StandbyState::Off);
        assert_eq!(host.calls, ["show"], "the microphone never opened");
        assert!(host.sounds.is_empty());
        assert_eq!(host.log, ["refused reason=no_indicator"]);
    }

    #[test]
    fn a_recording_takes_over_and_standby_returns_at_idle() {
        for (owner, state) in [
            (Owner::Recording, StandbyState::Busy),
            (Owner::Session, StandbyState::Session),
        ] {
            let (mut c, mut host) = listening();
            c.recording_started(owner, &mut host);
            assert_eq!(c.state(), state);
            assert_eq!(host.calls, ["close", "hide"]);
            c.coordinator_idle(&mut host);
            assert_eq!(c.state(), StandbyState::Standby);
            assert_eq!(host.calls, ["close", "hide", "show", "open"]);
            // Idempotent: the coordinator calls it after every command.
            c.coordinator_idle(&mut host);
            assert_eq!(host.calls.len(), 4);
            assert!(host.sounds.is_empty(), "no extra tone either way");
        }
    }

    #[test]
    fn a_manual_pause_lasts_until_the_user_resumes() {
        for reason in [Voice, Tray] {
            let (mut c, mut host) = listening();
            c.pause(reason, &mut host);
            assert_eq!(c.state(), paused(&[reason]));
            assert_eq!(host.calls, ["close", "hide"]);
            assert_eq!(host.sounds(), [StandbySound::Off]);
            // Neither the supervisor nor a dictation resumes it.
            c.set_auto_pauses(set(&[]), &mut host);
            c.recording_started(Owner::Recording, &mut host);
            assert_eq!(c.state(), StandbyState::Busy);
            c.coordinator_idle(&mut host);
            assert_eq!(c.state(), paused(&[reason]));
            assert!(!host.open);
            c.resume(&mut host);
            assert_eq!(c.state(), StandbyState::Standby);
            assert_eq!(host.sounds(), [StandbySound::On]);
        }
    }

    #[test]
    fn auto_pauses_are_silent_and_resume_when_every_reason_is_gone() {
        for reason in [Battery, Locked, Asleep, MicBusy, Fullscreen, Timeout] {
            let (mut c, mut host) = listening();
            c.set_auto_pauses(set(&[reason]), &mut host);
            assert_eq!(c.state(), paused(&[reason]));
            assert!(!host.open && host.sounds.is_empty());
            c.set_auto_pauses(set(&[reason, Locked]), &mut host);
            c.set_auto_pauses(set(&[Locked]), &mut host);
            assert_eq!(c.state(), paused(&[Locked]));
            c.set_auto_pauses(set(&[]), &mut host);
            assert_eq!(c.state(), StandbyState::Standby);
            assert_eq!(host.sounds(), [StandbySound::On]);
        }
    }

    #[test]
    fn a_manual_pause_and_an_auto_pause_must_both_end() {
        let (mut c, mut host) = listening();
        c.pause(Voice, &mut host);
        c.set_auto_pauses(set(&[Battery]), &mut host);
        assert_eq!(c.state(), paused(&[Voice, Battery]));
        host.sounds();
        c.resume(&mut host);
        assert_eq!(c.state(), paused(&[Battery]));
        assert!(host.sounds.is_empty(), "still paused");
        c.set_auto_pauses(set(&[]), &mut host);
        assert_eq!(c.state(), StandbyState::Standby);
        // The supervisor cannot set the user's reasons.
        c.set_auto_pauses(set(&[Voice, Tray]), &mut host);
        assert_eq!(c.state(), StandbyState::Standby);
    }

    #[test]
    fn reasons_that_come_up_while_recording_pause_at_idle() {
        let (mut c, mut host) = listening();
        c.recording_started(Owner::Session, &mut host);
        c.set_auto_pauses(set(&[Battery]), &mut host);
        assert_eq!(c.state(), StandbyState::Session, "the session goes on");
        c.coordinator_idle(&mut host);
        assert_eq!(c.state(), paused(&[Battery]));
        assert!(!host.open && host.sounds.is_empty());
    }

    #[test]
    fn a_dead_microphone_pauses_with_one_tone() {
        let (mut c, mut host) = listening();
        c.set_auto_pauses(set(&[MicError]), &mut host);
        assert_eq!(c.state(), paused(&[MicError]));
        assert_eq!(host.sounds(), [StandbySound::Off]);
        // A retry that fails again is silent; one that works is not.
        host.no_microphone = true;
        c.set_auto_pauses(set(&[]), &mut host);
        assert_eq!(c.state(), paused(&[MicError]));
        assert!(!host.shown && host.sounds.is_empty());
        host.no_microphone = false;
        c.set_auto_pauses(set(&[]), &mut host);
        assert_eq!(c.state(), StandbyState::Standby);
        assert_eq!(host.sounds(), [StandbySound::On]);
    }

    #[test]
    fn a_microphone_that_does_not_open_pauses() {
        let mut host = FakeHost {
            no_microphone: true,
            ..FakeHost::default()
        };
        let mut c = StandbyController::new();
        c.enable(&mut host, true);
        assert_eq!(c.state(), paused(&[MicError]));
        assert_eq!(host.calls, ["show", "open", "hide"]);
        assert_eq!(host.sounds(), [StandbySound::Off]);
        // The user's resume tries again, and says when it fails again.
        c.resume(&mut host);
        assert_eq!(c.state(), paused(&[MicError]));
        assert_eq!(host.sounds(), [StandbySound::Off]);
        host.no_microphone = false;
        c.resume(&mut host);
        assert_eq!(c.state(), StandbyState::Standby);
    }

    #[test]
    fn turning_it_off_works_from_every_state() {
        let (mut c, mut host) = listening();
        c.disable(&mut host);
        assert_eq!(c.state(), StandbyState::Off);
        assert_eq!(host.calls, ["close", "hide"]);
        assert!(host.sounds.is_empty());

        let (mut c, mut host) = listening();
        c.recording_started(Owner::Recording, &mut host);
        c.disable(&mut host);
        c.coordinator_idle(&mut host);
        assert_eq!(c.state(), StandbyState::Off);

        let (mut c, mut host) = listening();
        c.pause(Voice, &mut host);
        c.disable(&mut host);
        host.sounds();
        // Off ignores everything but being turned on, which starts afresh.
        c.pause(Tray, &mut host);
        c.set_auto_pauses(set(&[Battery]), &mut host);
        c.resume(&mut host);
        assert_eq!(c.state(), StandbyState::Off);
        assert!(!host.open && host.sounds.is_empty());
        c.enable(&mut host, true);
        assert_eq!(c.state(), StandbyState::Standby);
    }

    #[test]
    fn enabling_during_a_recording_waits_for_idle() {
        let mut host = FakeHost::default();
        let mut c = StandbyController::new();
        c.recording_started(Owner::Recording, &mut host);
        c.enable(&mut host, true);
        assert_eq!(c.state(), StandbyState::Busy);
        assert!(host.calls.is_empty());
        c.coordinator_idle(&mut host);
        assert_eq!(c.state(), StandbyState::Standby);
    }

    // ---- giving the microphone up and getting it back

    #[test]
    fn a_takeover_keeps_the_stream_and_the_model() {
        for owner in [Owner::Recording, Owner::Session] {
            let (mut c, mut host) = listening();
            c.recording_started(owner, &mut host);
            c.coordinator_idle(&mut host);
            assert_eq!(c.state(), StandbyState::Standby);
            assert!(host.released.is_empty(), "{owner:?}");
        }
    }

    #[test]
    fn pausing_or_turning_off_releases_both_once() {
        let actions: [fn(&mut StandbyController, &mut FakeHost); 4] = [
            |c, host| c.pause(Voice, host),
            |c, host| c.pause(Tray, host),
            |c, host| c.set_auto_pauses(set(&[Locked]), host),
            |c, host| c.disable(host),
        ];
        for act in actions {
            let (mut c, mut host) = listening();
            act(&mut c, &mut host);
            act(&mut c, &mut host);
            assert_eq!(host.released, [true]);
            // During a recording too, but then the model is in use.
            for owner in [Owner::Recording, Owner::Session] {
                let (mut c, mut host) = listening();
                c.recording_started(owner, &mut host);
                act(&mut c, &mut host);
                assert_eq!(host.released, [false]);
                c.coordinator_idle(&mut host);
                assert_eq!(host.released, [false]);
                assert!(!host.open);
            }
        }
    }

    #[test]
    fn a_takeover_that_fails_is_noticed() {
        // It had taken the microphone: standby opens it again, silently.
        let (mut c, mut host) = listening();
        host.lost = true;
        c.start_failed(&mut host);
        assert_eq!(c.state(), StandbyState::Standby);
        assert_eq!(host.calls, ["close", "hide", "show", "open"]);
        assert!(host.is_listening() && host.sounds.is_empty());

        // The microphone is broken: paused, not deaf.
        let (mut c, mut host) = listening();
        host.lost = true;
        host.no_microphone = true;
        c.start_failed(&mut host);
        assert_eq!(c.state(), paused(&[MicError]));
        assert!(!host.shown);
        assert_eq!(host.sounds(), [StandbySound::Off]);
        assert_eq!(host.released, [true]);

        // It never got that far (no model): standby just goes on.
        let (mut c, mut host) = listening();
        c.start_failed(&mut host);
        assert_eq!(c.state(), StandbyState::Standby);
        assert!(host.calls.is_empty());
    }

    #[test]
    fn a_recording_that_wins_the_race_for_the_microphone_is_no_error() {
        let (mut c, mut host) = listening();
        c.pause(Tray, &mut host);
        host.sounds();
        host.taken = true;
        c.resume(&mut host);
        assert!(host.sounds.is_empty() && !host.shown);
        c.recording_started(Owner::Recording, &mut host);
        assert_eq!(c.state(), StandbyState::Busy);
        host.taken = false;
        c.coordinator_idle(&mut host);
        assert_eq!(c.state(), StandbyState::Standby);
        assert!(host.open && host.shown);
    }

    /// A host the test can still look at once the slot has it.
    #[derive(Clone, Default)]
    struct SharedHost(std::sync::Arc<Mutex<FakeHost>>);

    impl SharedHost {
        fn get(&self) -> std::sync::MutexGuard<'_, FakeHost> {
            self.0.lock().unwrap()
        }
    }

    impl StandbyHost for SharedHost {
        fn show_indicator(&mut self) -> bool {
            self.get().show_indicator()
        }
        fn hide_indicator(&mut self) {
            self.get().hide_indicator();
        }
        fn start_listening(&mut self) -> bool {
            self.get().start_listening()
        }
        fn stop_listening(&mut self) {
            self.get().stop_listening();
        }
        fn release(&mut self, unload: bool) {
            self.get().release(unload);
        }
        fn is_listening(&mut self) -> bool {
            self.get().is_listening()
        }
        fn recording_has_microphone(&mut self) -> bool {
            self.get().recording_has_microphone()
        }
        fn play(&mut self, sound: StandbySound) {
            self.get().play(sound);
        }
        fn log(&mut self, code: &'static str) {
            self.get().log(code);
        }
    }

    /// A slot with standby listening, as the coordinator's hooks find it.
    fn running() -> (Slot, SharedHost) {
        let host = SharedHost::default();
        let mut controller = StandbyController::new();
        controller.enable(&mut *host.get(), true);
        host.get().calls.clear();
        let running = Running {
            controller,
            host: Box::new(host.clone()),
        };
        (Slot(Mutex::new(Some(running))), host)
    }

    #[test]
    fn the_coordinator_hooks_follow_a_recording() {
        let (slot, host) = running();
        let idle = || slot.with(|c, host| c.coordinator_idle(host));
        idle();
        assert!(host.get().calls.is_empty(), "already listening");
        for session in [false, true] {
            slot.start_result(true, session);
            assert!(!host.get().open);
            idle();
            idle();
            let calls = std::mem::take(&mut host.get().calls);
            assert_eq!(calls, ["close", "hide", "show", "open"]);
        }
        // Not started, after the takeover: told all the same.
        host.get().lost = true;
        slot.start_result(false, false);
        assert!(host.get().is_listening());
    }

    #[test]
    fn the_coordinator_hooks_do_nothing_while_standby_is_off() {
        let empty = Slot(Mutex::new(None));
        empty.start_result(true, true);
        empty.start_result(false, false);
        empty.with(|_, _| panic!("nothing runs"));
        assert!(STANDBY.0.lock().unwrap().is_none(), "nothing starts it");

        let (slot, host) = running();
        slot.with(|c, host| c.disable(host));
        assert!(slot.0.lock().unwrap().is_none());
        slot.with(|_, _| panic!("off"));
        assert!(!host.get().open);
    }

    #[test]
    fn the_state_log_has_one_line_per_reason() {
        let (mut c, mut host) = listening();
        c.set_auto_pauses(set(&[Locked, Battery]), &mut host);
        c.set_auto_pauses(set(&[Locked, Battery]), &mut host);
        c.set_auto_pauses(set(&[]), &mut host);
        c.disable(&mut host);
        assert_eq!(
            host.log,
            [
                "state=paused reason=battery",
                "state=paused reason=locked",
                "state=standby",
                "state=off",
            ]
        );
    }

    // ---- the supervisor

    #[test]
    fn pause_reasons_for_every_combination() {
        for bits in 0u32..128 {
            let on = |i: u32| bits & (1 << i) != 0;
            let inputs = PauseInputs {
                on_battery: on(0),
                locked: on(1),
                asleep: on(2),
                mic_busy: on(3),
                fullscreen: on(4),
                mic_failed: on(5),
                since_wake: Duration::from_secs(if on(6) { 7200 } else { 7199 }),
            };
            let all = Config {
                standby_pause_on_battery: true,
                standby_max_hours: 2,
                ..Config::default()
            };
            let reasons = [
                Battery, Locked, Asleep, MicBusy, Fullscreen, MicError, Timeout,
            ];
            let want: PauseSet = reasons
                .into_iter()
                .zip(0..)
                .filter_map(|(r, i)| on(i).then_some(r))
                .collect();
            assert_eq!(pause_reasons(&inputs, &all), want, "{inputs:?}");

            // Turned off in the file, only these three can still pause.
            let none = Config {
                standby_pause_when_mic_busy: false,
                standby_pause_fullscreen: false,
                ..Config::default()
            };
            let want: PauseSet = want
                .iter()
                .filter(|r| matches!(r, Locked | Asleep | MicError))
                .collect();
            assert_eq!(pause_reasons(&inputs, &none), want, "{inputs:?}");
        }
    }

    #[test]
    fn default_pause_reasons() {
        let all = PauseInputs {
            on_battery: true,
            locked: true,
            asleep: true,
            mic_busy: true,
            fullscreen: true,
            mic_failed: true,
            since_wake: Duration::from_secs(1_000_000),
        };
        assert_eq!(
            pause_reasons(&all, &Config::default()),
            set(&[Locked, Asleep, MicBusy, Fullscreen, MicError]),
            "no battery pause and no timeout by default"
        );
    }

    #[test]
    fn a_wall_clock_jump_is_a_sleep() {
        let t = |s: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 + s);
        let mut d = SleepDetector::default();
        assert!(!d.tick(t(0)), "nothing to compare with yet");
        assert!(!d.tick(t(5)));
        assert!(!d.tick(t(35)), "30 s is a slow tick, not a sleep");
        assert!(d.tick(t(66)));
        assert!(d.tick(t(68)), "the microphone gets 3 s");
        assert!(!d.tick(t(69)));
        assert!(!d.tick(t(74)));
        // The clock set back during the wait ends it.
        assert!(d.tick(t(200)));
        assert!(!d.tick(t(100)));
        assert!(!d.tick(t(105)));
    }

    // ---- the gate

    const CAP: usize = 72_000; // 4.5 s

    fn heard_at(end: Instant) -> SegmentInfo {
        SegmentInfo {
            cut: Cut::Pause,
            samples: 16_000,
            continues_long_speech: false,
            speech_start: Some(end),
            speech_end: Some(end),
        }
    }

    fn skip(reason: SkipReason) -> Gate {
        Gate::Skip(reason)
    }

    #[test]
    fn only_short_fresh_utterances_after_a_silence_are_transcribed() {
        let t0 = Instant::now();
        let mut g = AsrGate::new(&Config::default());
        let ok = heard_at(t0);
        assert_eq!(g.gate(&ok, t0), Gate::Transcribe);
        for (segment, what) in [
            (
                SegmentInfo {
                    cut: Cut::MaxLength,
                    ..ok
                },
                "past the cap",
            ),
            (
                SegmentInfo {
                    cut: Cut::HardCut,
                    ..ok
                },
                "cut mid-speech",
            ),
            (
                SegmentInfo {
                    cut: Cut::Blip,
                    ..ok
                },
                "a blip",
            ),
            (
                SegmentInfo {
                    continues_long_speech: true,
                    ..ok
                },
                "the rest of one",
            ),
            (
                SegmentInfo {
                    samples: CAP + 1,
                    ..ok
                },
                "over the cap",
            ),
        ] {
            assert_eq!(g.gate(&segment, t0), skip(SkipReason::Long), "{what}");
        }
        let at_cap = SegmentInfo { samples: CAP, ..ok };
        assert_eq!(g.gate(&at_cap, t0), Gate::Transcribe);

        let late = |ms| t0 + Duration::from_millis(ms);
        assert_eq!(g.gate(&ok, late(2000)), Gate::Transcribe);
        assert_eq!(g.gate(&ok, late(2100)), skip(SkipReason::Stale));
        let undated = SegmentInfo {
            speech_end: None,
            ..ok
        };
        assert_eq!(g.gate(&undated, t0), skip(SkipReason::Stale));
    }

    /// What the gate says about a wake-length segment that begins `gap_ms`
    /// after a `cut` segment ended (`None`: nothing came before it).
    fn after(previous: Option<(Cut, u64)>) -> Gate {
        let config = Config::default();
        let t0 = Instant::now();
        let long = previous.map(|(cut, _)| SegmentInfo {
            cut,
            samples: CAP + 1,
            ..heard_at(t0)
        });
        let start = t0 + Duration::from_millis(previous.map_or(0, |(_, gap_ms)| gap_ms));
        let wake = SegmentInfo {
            speech_end: Some(start + Duration::from_millis(700)),
            continues_long_speech: continues_long_speech(long.as_ref(), Some(start), &config),
            ..heard_at(start)
        };
        let picked_up = start + Duration::from_millis(1500);
        let mut g = AsrGate::new(&config);
        assert_eq!(
            g.newest_candidate(&[wake]).is_some(),
            g.gate(&wake, picked_up) == Gate::Transcribe,
            "the queue and the gate agree"
        );
        AsrGate::new(&config).gate(&wake, picked_up)
    }

    #[test]
    fn a_wake_after_long_speech_and_a_silence_is_a_candidate() {
        for cut in [Cut::MaxLength, Cut::HardCut] {
            assert_eq!(after(Some((cut, 60_000))), Gate::Transcribe, "{cut:?}");
            assert_eq!(after(Some((cut, 801))), Gate::Transcribe, "{cut:?}");
        }
    }

    #[test]
    fn the_rest_of_long_speech_is_dropped() {
        for cut in [Cut::MaxLength, Cut::HardCut] {
            for gap_ms in [0, 300, 800] {
                let gate = after(Some((cut, gap_ms)));
                assert_eq!(gate, skip(SkipReason::Long), "{cut:?} {gap_ms}");
            }
        }
        // An unknown gap counts as none.
        let long = SegmentInfo {
            cut: Cut::HardCut,
            speech_end: None,
            ..heard_at(Instant::now())
        };
        let now = Some(Instant::now());
        assert!(continues_long_speech(Some(&long), now, &Config::default()));
    }

    #[test]
    fn the_first_segment_and_one_after_a_pause_continue_nothing() {
        assert_eq!(after(None), Gate::Transcribe);
        assert_eq!(after(Some((Cut::Pause, 300))), Gate::Transcribe);
    }

    #[test]
    fn the_newest_candidate_of_a_queue_is_kept() {
        let g = AsrGate::new(&Config::default());
        let ok = heard_at(Instant::now());
        let long = SegmentInfo {
            cut: Cut::MaxLength,
            ..ok
        };
        assert_eq!(g.newest_candidate(&[ok]), Some(0));
        assert_eq!(g.newest_candidate(&[ok, ok, ok]), Some(2));
        assert_eq!(g.newest_candidate(&[ok, ok, long]), Some(1));
        assert_eq!(g.newest_candidate(&[long]), None);
        assert_eq!(g.newest_candidate(&[]), None);
    }

    /// Gates a fresh segment `s` seconds after `t0`.
    fn ask(g: &mut AsrGate, t0: Instant, s: u64) -> Gate {
        let now = t0 + Duration::from_secs(s);
        g.gate(&heard_at(now), now)
    }

    /// Asks at `s` until the gate refuses; how many it let through.
    fn drain(g: &mut AsrGate, t0: Instant, s: u64) -> usize {
        (0..100)
            .take_while(|_| ask(g, t0, s) == Gate::Transcribe)
            .count()
    }

    #[test]
    fn the_bucket_allows_twenty_a_minute() {
        let t0 = Instant::now();
        let mut g = AsrGate::new(&Config::default());
        // One every 3 s never runs dry.
        for i in 0..100 {
            assert_eq!(ask(&mut g, t0, i * 3), Gate::Transcribe, "{i}");
        }
        let mut g = AsrGate::new(&Config::default());
        assert_eq!(drain(&mut g, t0, 0), 20);
    }

    #[test]
    fn the_backoff_doubles_to_ten_minutes_and_resets() {
        let t0 = Instant::now();
        let limited = skip(SkipReason::RateLimited);
        let mut g = AsrGate::new(&Config::default());
        let mut at = 0;
        for length in [60, 120, 240, 480, 600, 600] {
            assert_eq!(drain(&mut g, t0, at), 20, "full again at {at}");
            assert_eq!(ask(&mut g, t0, at + length - 1), limited, "{length}");
            at += length;
        }
        // Just under five minutes after a backoff it still counts ...
        at += 299;
        assert_eq!(drain(&mut g, t0, at), 20);
        assert_eq!(ask(&mut g, t0, at + 599), limited);
        // ... and five minutes after one, the next is short again.
        at += 600 + 300;
        assert_eq!(drain(&mut g, t0, at), 20);
        assert_eq!(ask(&mut g, t0, at + 59), limited);
        assert_eq!(ask(&mut g, t0, at + 60), Gate::Transcribe);
    }

    #[test]
    fn skipped_segments_use_no_tokens_and_a_reset_frees_none() {
        let t0 = Instant::now();
        let mut g = AsrGate::new(&Config::default());
        let long = SegmentInfo {
            cut: Cut::MaxLength,
            ..heard_at(t0)
        };
        for _ in 0..50 {
            g.gate(&long, t0);
        }
        assert_eq!(drain(&mut g, t0, 0), 20);
        g.reset();
        assert_eq!(ask(&mut g, t0, 1), skip(SkipReason::RateLimited));
    }

    #[test]
    fn an_edited_file_changes_the_limits_at_once() {
        let t0 = Instant::now();
        let mut g = AsrGate::new(&Config::default());
        g.configure(&Config {
            standby_max_utterance_ms: 1000,
            standby_max_transcriptions_per_min: 2,
            standby_backoff_s: 10,
            ..Config::default()
        });
        assert_eq!(drain(&mut g, t0, 0), 2);
        assert_eq!(ask(&mut g, t0, 9), skip(SkipReason::RateLimited));
        let over = SegmentInfo {
            samples: 16_001,
            ..heard_at(t0)
        };
        assert_eq!(g.gate(&over, t0), skip(SkipReason::Long));
    }

    #[test]
    fn standby_cuts_with_its_own_timing() {
        let c = segmenter_config(&Config::default());
        assert_eq!(
            (c.silence_ms, c.min_speech_ms, c.max_utterance_ms),
            (800, 300, 4500)
        );
    }

    // ---- what a transcript means

    fn context(config: &Config, armed: bool, jarvis_on: bool) -> Context<'_> {
        Context {
            config,
            armed,
            jarvis_on,
        }
    }

    #[test]
    fn the_safe_set_limits_direct_commands() {
        let d = Config::default();
        let act_on = |text, config, armed| act_on(text, &context(config, armed, true));
        for (text, want) in [
            ("Hey Jarvis", StandbyAct::StartSession),
            ("Jarvis, stop listening", StandbyAct::PauseStandby),
            ("Jarvis", StandbyAct::Arm),
            (
                "Jarvis scroll down",
                StandbyAct::Run(Action::Scroll { notches: 5 }),
            ),
            (
                "Jarvis press page up",
                StandbyAct::Run(Action::Press(KeyId::PageUp)),
            ),
            (
                "Jarvis switch window",
                StandbyAct::Run(Action::SwitchWindow),
            ),
            ("Jarvis stop", StandbyAct::Run(Action::Stop)),
            ("Jarvis close tab", StandbyAct::NotAllowed),
            ("Jarvis new tab", StandbyAct::NotAllowed),
            ("Jarvis press enter", StandbyAct::NotAllowed),
            ("Jarvis open the door", StandbyAct::Unmatched),
            ("scroll down", StandbyAct::Nothing),
        ] {
            assert_eq!(act_on(text, &d, false), want, "{text}");
        }
        assert_eq!(
            act_on("scroll down", &d, true),
            StandbyAct::Run(Action::Scroll { notches: 5 }),
            "armed"
        );
        let edited = Config {
            standby_commands: vec![CommandId::NewTab],
            standby_keys: vec![KeyId::Enter],
            ..Config::default()
        };
        for (text, want) in [
            ("Jarvis new tab", StandbyAct::Run(Action::NewTab)),
            (
                "Jarvis press enter",
                StandbyAct::Run(Action::Press(KeyId::Enter)),
            ),
            ("Jarvis scroll down", StandbyAct::NotAllowed),
            ("Jarvis press up", StandbyAct::NotAllowed),
        ] {
            assert_eq!(act_on(text, &edited, false), want, "{text}");
        }
    }

    #[test]
    fn with_jarvis_off_only_start_and_pause_phrases_count() {
        let d = Config::default();
        for (text, want) in [
            ("Hey Jarvis", StandbyAct::StartSession),
            ("Jarvis, stop listening", StandbyAct::PauseStandby),
            ("Jarvis", StandbyAct::Nothing),
            ("Jarvis scroll down", StandbyAct::Nothing),
            ("Jarvis close tab", StandbyAct::Nothing),
            ("Jarvis open the door", StandbyAct::Nothing),
        ] {
            assert_eq!(act_on(text, &context(&d, false, false)), want, "{text}");
        }
    }

    // ---- privacy

    /// Everything that comes out of standby for these transcripts: each
    /// decision, and every log line of the 10 minutes.
    fn trace(texts: &[&str]) -> (Vec<String>, Vec<String>) {
        let t0 = Instant::now();
        let mut gate = AsrGate::new(&Config::default());
        let mut stats = StandbyStats::default();
        let mut lines = Vec::new();
        let mut acts = Vec::new();
        stats.log_if_due(t0, |_, _| panic!("not due yet"));
        for text in texts {
            let act = hear(
                &heard_at(t0),
                t0,
                &mut gate,
                || Some(text.to_string()),
                &context(&Config::default(), false, true),
                &mut stats,
            );
            acts.push(format!("{act:?}"));
        }
        stats.log_if_due(t0 + STATS_EVERY, |code, numbers| {
            lines.push(standby_line(code, numbers));
        });
        (acts, lines)
    }

    #[test]
    fn no_words_reach_the_log_or_a_result() {
        let (acts, lines) = trace(&["my secret words", "call me at five five five"]);
        assert_eq!(acts, ["Nothing", "Nothing"]);
        assert_eq!(
            lines,
            [
                "standby stats segments=2 blips=0 skipped_long=0 skipped_stale=0 rate_limited=0 \
                 transcribed=2 wakes=0 commands=0 unmatched=0"
            ]
        );
        // Nothing derives from the words either: other speech of another
        // length leaves exactly the same trace.
        let other = trace(&["no", &"something much longer than that ".repeat(20)]);
        assert_eq!(other, (acts, lines));
        // Words after the wake phrase stay out, too.
        let (acts, lines) = trace(&["Jarvis my secret words"]);
        assert_eq!(acts, ["Unmatched"]);
        assert!(!lines[0].contains("secret"));
    }

    #[test]
    fn skipped_speech_is_never_transcribed() {
        let t0 = Instant::now();
        let mut gate = AsrGate::new(&Config::default());
        let mut stats = StandbyStats::default();
        let long = SegmentInfo {
            cut: Cut::HardCut,
            ..heard_at(t0)
        };
        for (segment, now) in [(long, t0), (heard_at(t0), t0 + Duration::from_secs(3))] {
            let act = hear(
                &segment,
                now,
                &mut gate,
                || panic!("transcribed"),
                &context(&Config::default(), true, true),
                &mut stats,
            );
            assert_eq!(act, StandbyAct::Nothing);
        }
        assert_eq!(
            (stats.segments, stats.skipped_long, stats.skipped_stale),
            (2, 1, 1)
        );
        assert_eq!(stats.transcribed, 0);
    }

    #[test]
    fn the_counts_start_over_after_each_line() {
        let t0 = Instant::now();
        let texts = [
            "Hey Jarvis",
            "Jarvis scroll down",
            "Jarvis close tab",
            "Jarvis uh",
        ];
        let (_, lines) = trace(&texts);
        assert!(
            lines[0].ends_with("transcribed=4 wakes=1 commands=2 unmatched=1"),
            "{lines:?}"
        );
        let mut stats = StandbyStats::default();
        stats.log_if_due(t0, |_, _| panic!("the first call starts the clock"));
        stats.segments = 3;
        let at = |s| t0 + Duration::from_secs(s);
        stats.log_if_due(at(599), |_, _| panic!("too early"));
        let mut seen = Vec::new();
        stats.log_if_due(at(600), |_, n| seen.push(n[0]));
        stats.log_if_due(at(601), |_, _| panic!("too early again"));
        stats.log_if_due(at(1200), |_, n| seen.push(n[0]));
        assert_eq!(seen, [("segments", 3), ("segments", 0)]);
    }

    #[test]
    fn the_stats_line_counts_the_blips_the_sink_dropped() {
        let t0 = Instant::now();
        let sink = AtomicU64::new(2);
        let mut stats = StandbyStats::default();
        stats.log_if_due(t0, |_, _| panic!("the first call starts the clock"));
        stats.take_blips(&sink);
        sink.fetch_add(3, Ordering::Relaxed);
        stats.take_blips(&sink);
        stats.take_blips(&sink); // each counts once
        let mut line = String::new();
        stats.log_if_due(t0 + STATS_EVERY, |code, n| line = standby_line(code, n));
        assert!(
            line.starts_with("standby stats segments=0 blips=5 "),
            "{line}"
        );
        assert_eq!(stats.blips, 0);
    }

    #[test]
    fn a_gate_that_is_sure_needs_no_transcript() {
        struct Spotter;
        impl WakeGate for Spotter {
            fn gate(&mut self, _: &SegmentInfo, _: Instant) -> Gate {
                Gate::Heard(StandbyParse::StartSession)
            }
            fn reset(&mut self) {}
        }
        let t0 = Instant::now();
        let mut stats = StandbyStats::default();
        let act = hear(
            &heard_at(t0),
            t0,
            &mut Spotter,
            || panic!("transcribed"),
            &context(&Config::default(), false, false),
            &mut stats,
        );
        assert_eq!(act, StandbyAct::StartSession);
        assert_eq!((stats.wakes, stats.transcribed), (1, 0));
    }
}
