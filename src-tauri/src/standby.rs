//! handy-voice: hands-free standby, where Handy listens for "Hey Jarvis" while
//! nobody is dictating. Design: voice/docs/design/standby-wake.md.
//!
//! This file holds the decisions and the worker that carries them out
//! ([`Worker`]). The decisions: which state standby is in
//! ([`StandbyController`]), which speech is worth transcribing ([`AsrGate`]),
//! what a transcript means ([`act_on`]) and what pauses standby
//! ([`pause_reasons`]). Those open no microphone, play nothing and send no
//! input; the app does that through [`StandbyHost`] and [`WorkerHost`]. The
//! [`Supervisor`] asks the computer about battery, lock, sleep, calls and
//! fullscreen apps through [`Probe`], and looks after a dead microphone.
//!
//! Privacy: speech that is not a wake phrase or a command is transcribed only
//! to be discarded. Nothing here returns or logs any of its words, and
//! [`standby_log`] cannot be given text that was not written in the source.

use crate::audio_toolkit::audio::Segment;
use crate::audio_toolkit::constants::WHISPER_SAMPLE_RATE;
use crate::audio_toolkit::segmenter::{Cut, SegmenterConfig};
use crate::jarvis_exec::{self, ArmDeadline, Beep};
use crate::managers::audio::{
    mic_is_busy, pad_short_recording, AudioRecordingManager, CaptureSessions, StandbyCapture,
    StandbyMicrophone,
};
use crate::managers::transcription::TranscriptionManager;
use crate::overlay;
use crate::session;
use crate::settings::get_settings;
use crate::tray::{self, StandbyTray};
use crate::utils;
use crate::voice_rules_file;
use crate::TranscriptionCoordinator;
use std::cell::Cell;
use std::io::Write;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, Once, PoisonError};
use std::time::{Duration, Instant, SystemTime};
use tauri::{AppHandle, Manager};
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

thread_local! {
    static DISCREET: Cell<bool> = const { Cell::new(false) };
}

/// Whether this thread is inside [`discreetly`].
pub(crate) fn is_discreet() -> bool {
    DISCREET.try_with(Cell::get).unwrap_or(false)
}

/// Runs `work`, which handles words heard in standby. A crash message can
/// quote them (a slicing error does), so on this thread and until `work` is
/// done, the panic hook prints only where it crashed.
pub(crate) fn discreetly<T>(work: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            DISCREET.set(self.0);
        }
    }
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let usual = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if !is_discreet() {
                return usual(info);
            }
            if let Some(at) = info.location() {
                let _ = writeln!(std::io::stderr(), "standby crashed at {at}");
            }
        }));
    });
    let _restore = Restore(DISCREET.replace(true));
    work()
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

// ---- the indicator

/// Whether the user can see that standby listens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shown {
    /// Asked for; the tray or the overlay has not answered yet.
    Pending,
    /// Both show it.
    Yes,
    /// It failed to show, or is gone.
    No,
}

/// What the tray and the overlay said about the indicator asked for last. Each
/// shows its part on the main thread and answers when it did or could not;
/// nobody waits for them. An answer to an earlier request counts for nothing.
#[derive(Debug, Default)]
struct Indicator {
    request: u64,
    tray: Option<bool>,
    pill: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Tray,
    Pill,
}

impl Indicator {
    /// A new request, unanswered. Never 0.
    fn ask(&mut self) -> u64 {
        self.forget();
        self.request
    }

    fn forget(&mut self) {
        *self = Self {
            request: self.request + 1,
            ..Self::default()
        };
    }

    fn state(&self) -> Shown {
        match (self.tray, self.pill) {
            (Some(false), _) | (_, Some(false)) => Shown::No,
            (Some(true), Some(true)) => Shown::Yes,
            _ => Shown::Pending,
        }
    }

    /// Notes an answer. Returns whether it changed [`Self::state`].
    fn answer(&mut self, request: u64, part: Part, shows: bool) -> bool {
        if request != self.request {
            return false;
        }
        let before = self.state();
        *match part {
            Part::Tray => &mut self.tray,
            Part::Pill => &mut self.pill,
        } = Some(shows);
        self.state() != before
    }
}

static INDICATOR: Mutex<Indicator> = Mutex::new(Indicator {
    request: 0,
    tray: None,
    pill: None,
});

fn indicator() -> MutexGuard<'static, Indicator> {
    INDICATOR.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The tray shows the standby state of `request`, or failed to.
pub(crate) fn tray_answers(app: &AppHandle, request: u64, shows: bool) {
    answer(app, request, Part::Tray, shows);
}

/// The overlay shows the standby pill of `request`, or failed to.
pub(crate) fn pill_answers(app: &AppHandle, request: u64, shows: bool) {
    answer(app, request, Part::Pill, shows);
}

/// Runs on the main thread, so it must not touch [`STANDBY`], whose lock is
/// held while the microphone opens. The coordinator's thread looks instead:
/// after every command it lets standby listen, or stop without an indicator.
fn answer(app: &AppHandle, request: u64, part: Part, shows: bool) {
    if !indicator().answer(request, part, shows) {
        return;
    }
    if let Some(coordinator) = app.try_state::<TranscriptionCoordinator>() {
        coordinator.notify_standby_ready();
    }
}

// ---- the state machine

/// What the tray's "Standby" item says. Recordings do not change it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Presence {
    Off,
    On,
    Paused,
}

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
    /// Asks for the standby indicator. False while it does not show;
    /// [`Self::indicator`] says whether it still may. Returns at once.
    fn show_indicator(&mut self) -> bool;
    fn hide_indicator(&mut self);
    /// What became of the indicator. When it changes, the controller is
    /// settled again.
    fn indicator(&mut self) -> Shown {
        Shown::Yes
    }
    /// Standby was turned on, off, paused or resumed.
    fn presence(&mut self, presence: Presence) {
        let _ = presence;
    }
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
    /// How the microphone does, or why it did not open; `None`: can't tell.
    /// Called with standby's lock held, so it may only read flags.
    fn microphone(&mut self) -> Option<StandbyMicrophone> {
        None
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
    /// The indicator was asked for and does not show yet, so the microphone
    /// is still closed. Holds whether to play the on tone once it opens.
    waiting: Option<bool>,
    /// The supervisor tries a failed microphone again. The failure had its
    /// tone, so there is no other until the microphone proves to work.
    quiet: bool,
    /// It has the model and the stream, also while a recording uses them.
    holds: bool,
    /// The last state logged.
    logged: StandbyState,
    /// The last presence the host was told.
    told: Option<Presence>,
}

impl StandbyController {
    pub(crate) fn new() -> Self {
        Self {
            on: false,
            pauses: PauseSet::default(),
            owner: None,
            listening: false,
            waiting: None,
            quiet: false,
            holds: false,
            logged: StandbyState::Off,
            told: None,
        }
    }

    fn presence(&self) -> Presence {
        // An automatic pause that comes up during a dictation begins after it.
        let later = self.owner.is_some()
            && self.told == Some(Presence::On)
            && !self.pauses.iter().any(PauseReason::is_manual);
        match (self.on, self.pauses.is_empty() || later) {
            (false, _) => Presence::Off,
            (true, true) => Presence::On,
            (true, false) => Presence::Paused,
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
        self.quiet = false;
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

    fn auto_pauses(&self) -> PauseSet {
        self.pauses.iter().filter(|r| !r.is_manual()).collect()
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
        if was_listening && failed && !self.quiet {
            host.play(StandbySound::Off);
        }
    }

    fn microphone_failed(&self) -> bool {
        self.pauses.contains(PauseReason::MicError)
    }

    /// Opens a failed microphone again, if nothing else is in the way. Makes
    /// no sound either way: [`Self::confirm_microphone`] does once it works.
    fn retry_microphone(&mut self, host: &mut (impl StandbyHost + ?Sized)) {
        self.quiet = true;
        self.pauses.remove(PauseReason::MicError);
        self.settle(host, false);
    }

    /// The microphone delivers sound: after a retry, the on tone says so.
    fn confirm_microphone(&mut self, host: &mut (impl StandbyHost + ?Sized)) {
        if self.listening && std::mem::take(&mut self.quiet) {
            host.play(StandbySound::On);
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
        self.quiet = false;
        self.settle(host, true);
    }

    /// The tray item: pauses standby, or ends the pause, whichever it shows.
    pub(crate) fn toggle(&mut self, host: &mut (impl StandbyHost + ?Sized)) {
        if self.presence() == Presence::Paused {
            self.resume(host);
        } else {
            self.pause(PauseReason::Tray, host);
        }
    }

    /// Stops listening if the indicator is gone.
    pub(crate) fn check_indicator(&mut self, host: &mut (impl StandbyHost + ?Sized)) {
        if self.listening {
            self.settle(host, false);
        }
    }

    /// Runs `change` with standby's microphone closed, then listens again (as
    /// soon as the indicator is back). If a recording has the microphone,
    /// `change` deals with that itself.
    fn around_microphone_change<T>(
        &mut self,
        host: &mut (impl StandbyHost + ?Sized),
        change: impl FnOnce() -> T,
    ) -> T {
        if !self.listening {
            return change();
        }
        host.stop_listening();
        self.listening = false;
        self.holds = false;
        // Not unloaded: standby needs the model again in a moment.
        host.release(false);
        host.hide_indicator();
        let result = change();
        self.settle(host, false);
        result
    }

    /// Opens or closes the microphone to match the state. `announce`: play
    /// the on tone if standby starts listening.
    fn settle(&mut self, host: &mut (impl StandbyHost + ?Sized), announce: bool) {
        if self.apply(host, announce) && !self.quiet {
            host.play(StandbySound::Off);
        }
        self.tell(host);
    }

    fn settle_after_error(&mut self, host: &mut (impl StandbyHost + ?Sized)) {
        self.apply(host, true);
        self.tell(host);
    }

    fn tell(&mut self, host: &mut (impl StandbyHost + ?Sized)) {
        let presence = self.presence();
        if self.told != Some(presence) {
            self.told = Some(presence);
            host.presence(presence);
        }
        self.log_state(host);
    }

    /// Returns whether the microphone failed to open.
    fn apply(&mut self, host: &mut (impl StandbyHost + ?Sized), announce: bool) -> bool {
        let wanted = self.state() == StandbyState::Standby;
        if !wanted && self.waiting.take().is_some() {
            host.hide_indicator();
        }
        if self.listening && wanted && host.indicator() == Shown::No {
            host.stop_listening();
            self.listening = false;
            self.lose_indicator(host);
            return false;
        }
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
        // Never listen without a visible sign.
        let waited = self.waiting.take();
        let announce = announce || waited == Some(true);
        if !host.show_indicator() {
            if host.indicator() == Shown::Pending {
                self.waiting = Some(announce);
            } else if waited.is_some() {
                self.lose_indicator(host);
            } else {
                self.on = false;
                self.release_unless_active(host);
                host.log("refused reason=no_indicator");
            }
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
            self.quiet = false;
            host.play(StandbySound::On);
        }
        false
    }

    /// The indicator did not come up, or is gone: standby goes off, and the
    /// tone says so because nothing on the screen can.
    fn lose_indicator(&mut self, host: &mut (impl StandbyHost + ?Sized)) {
        self.on = false;
        self.release_unless_active(host);
        host.hide_indicator();
        host.log("refused reason=no_indicator");
        host.play(StandbySound::Off);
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
        if state == self.logged || self.waiting.is_some() {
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
    /// Which run of the worker belongs to it.
    run: u64,
    controller: StandbyController,
    host: Box<dyn StandbyHost + Send>,
    supervisor: Supervisor,
}

/// Holds the [`Running`] standby; empty while standby is off, and then every
/// call below does nothing.
struct Slot(Mutex<Option<Running>>);

static STANDBY: Slot = Slot(Mutex::new(None));

impl Slot {
    fn lock(&self) -> MutexGuard<'_, Option<Running>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `f` on the running standby. Forgets it once it is off.
    fn with(&self, f: impl FnOnce(&mut StandbyController, &mut dyn StandbyHost)) {
        self.with_any(None, f);
    }

    /// [`Self::with`], only if it is still the one `run` belongs to.
    fn with_run(&self, run: u64, f: impl FnOnce(&mut StandbyController, &mut dyn StandbyHost)) {
        self.with_any(Some(run), f);
    }

    fn with_any(
        &self,
        run: Option<u64>,
        f: impl FnOnce(&mut StandbyController, &mut dyn StandbyHost),
    ) {
        let mut slot = self.lock();
        let Some(running) = slot.as_mut() else {
            return;
        };
        if run.is_some_and(|run| run != running.run) {
            return;
        }
        f(&mut running.controller, running.host.as_mut());
        if running.controller.state() == StandbyState::Off {
            *slot = None;
        }
    }

    /// Pauses or resumes. False if nothing runs.
    fn toggle(&self) -> bool {
        let mut slot = self.lock();
        let Some(running) = slot.as_mut() else {
            return false;
        };
        if running.controller.presence() == Presence::Paused {
            running.supervisor.resumed(Instant::now());
        }
        running.controller.toggle(running.host.as_mut());
        if running.controller.state() == StandbyState::Off {
            *slot = None;
        }
        true
    }

    /// Standby was used just now: its `standby_max_hours` start over.
    fn used(&self, run: u64, now: Instant) {
        if let Some(running) = self.lock().as_mut().filter(|r| r.run == run) {
            running.supervisor.last_use = now;
        }
    }

    /// Applies one look at the computer. `None`: standby is off, or another
    /// `run` has taken over, so its supervisor is done.
    fn supervise(&self, run: u64, seen: &Seen, config: &Config, now: Instant) -> Option<Next> {
        let mut slot = self.lock();
        let running = slot.as_mut().filter(|r| r.run == run)?;
        let next = running.supervisor.tick(
            seen,
            config,
            now,
            &mut running.controller,
            running.host.as_mut(),
        );
        if running.controller.state() == StandbyState::Off {
            *slot = None;
            return None;
        }
        Some(next)
    }

    fn around_microphone_change<T>(&self, change: impl FnOnce() -> T) -> T {
        let mut slot = self.lock();
        match slot.as_mut() {
            Some(running) => running
                .controller
                .around_microphone_change(running.host.as_mut(), change),
            None => {
                drop(slot);
                change()
            }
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

// ---- the supervisor

/// How long the supervisor waits before each try to open a failed microphone.
/// When the last try fails too, it says so with a notice.
const MIC_RETRIES: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(30),
];
/// From then on it tries this often, without a sound.
const MIC_RETRY_LATER: Duration = Duration::from_secs(300);
/// A microphone that works this long has recovered: the next failure counts as
/// the first.
const MIC_RECOVERED: Duration = Duration::from_secs(60);
/// Nothing but zeros for this long since standby started, and the microphone
/// is blocked or muted. Some drivers with noise suppression are silent between
/// words, so it is no short time, and it ends for good with the first sound.
const SILENT_FOR: Duration = Duration::from_secs(60);
/// The same for a try after that, so the microphone is not open for long.
const SILENT_AGAIN_FOR: Duration = Duration::from_secs(10);

/// What the supervisor asks the computer. Tests fake it. Never called with
/// standby's lock held, as the answers can take a while.
trait Probe {
    fn now(&self) -> Instant;
    /// The wall clock, which a sleep moves on.
    fn wall(&self) -> SystemTime;
    fn config(&self) -> Arc<Config>;
    fn on_battery(&mut self) -> bool;
    fn locked(&mut self) -> bool;
    /// Whether another program records.
    fn mic_busy(&mut self) -> bool;
    fn fullscreen(&mut self) -> bool;
    /// Tells the user about a microphone that standby gave up on, or
    /// ([`StandbyMicrophone::Works`]) takes that back.
    fn report(&mut self, microphone: StandbyMicrophone);
}

/// One look at the computer.
#[derive(Debug, Clone, Copy)]
struct Seen {
    wall: SystemTime,
    on_battery: bool,
    locked: bool,
    mic_busy: bool,
    fullscreen: bool,
}

/// Asks only what `config` makes a reason to pause.
fn look(probe: &mut impl Probe, config: &Config) -> Seen {
    Seen {
        on_battery: config.standby_pause_on_battery && probe.on_battery(),
        locked: probe.locked(),
        mic_busy: config.standby_pause_when_mic_busy && probe.mic_busy(),
        fullscreen: config.standby_pause_fullscreen && probe.fullscreen(),
        wall: probe.wall(),
    }
}

/// What one tick leaves to do without the lock.
#[derive(Debug, PartialEq, Eq)]
struct Next {
    wait: Duration,
    report: Option<StandbyMicrophone>,
}

/// How standby's microphone has been doing.
#[derive(Debug, Default)]
struct MicWatch {
    /// In a row, the one that started it included.
    failures: usize,
    /// When to open it again. Set exactly while it counts as failed.
    retry_at: Option<Instant>,
    works_since: Option<Instant>,
    silent_since: Option<Instant>,
    /// It delivered sound, so silence is no sign of trouble any more.
    heard: bool,
    was_silent: bool,
    /// This row of failures had its notice.
    reported: bool,
    /// A notice was raised and not taken back.
    notice_up: bool,
}

impl MicWatch {
    /// Judges the microphone while standby listens. Returns what is wrong.
    fn trouble(
        &mut self,
        microphone: Option<StandbyMicrophone>,
        now: Instant,
    ) -> Option<StandbyMicrophone> {
        if microphone != Some(StandbyMicrophone::Works) {
            self.works_since = None;
        }
        if microphone != Some(StandbyMicrophone::Silent) {
            self.silent_since = None;
        }
        match microphone? {
            StandbyMicrophone::Works => {
                self.heard = true;
                let since = *self.works_since.get_or_insert(now);
                if now.saturating_duration_since(since) >= MIC_RECOVERED {
                    self.failures = 0;
                    self.was_silent = false;
                    self.reported = false;
                }
                None
            }
            StandbyMicrophone::Silent => {
                let limit = if self.was_silent {
                    SILENT_AGAIN_FOR
                } else {
                    SILENT_FOR
                };
                let since = *self.silent_since.get_or_insert(now);
                (!self.heard && now.saturating_duration_since(since) >= limit)
                    .then_some(StandbyMicrophone::Silent)
            }
            broken => Some(broken),
        }
    }

    /// Plans the next try. Returns what to tell the user, if it is time to.
    fn failed(&mut self, trouble: StandbyMicrophone, now: Instant) -> Option<StandbyMicrophone> {
        self.failures += 1;
        self.works_since = None;
        self.silent_since = None;
        self.heard = false;
        self.was_silent = trouble == StandbyMicrophone::Silent;
        // Trying again soon does not help against a privacy setting.
        let soon = (trouble == StandbyMicrophone::Failed)
            .then(|| MIC_RETRIES.get(self.failures - 1))
            .flatten();
        self.retry_at = Some(now + soon.copied().unwrap_or(MIC_RETRY_LATER));
        if soon.is_some() || self.reported {
            return None;
        }
        self.reported = true;
        self.notice_up = true;
        Some(trouble)
    }
}

/// Decides every few seconds whether something about the computer pauses
/// standby, and tries a failed microphone again. Lives in [`Running`], so it
/// takes turns with clicks and wakes; its thread ([`run_supervisor`]) only
/// looks and waits.
struct Supervisor {
    sleep: SleepDetector,
    /// The reasons of the last look.
    last: PauseSet,
    /// The last wake or command, or when the user last turned standby on.
    last_use: Instant,
    mic: MicWatch,
    /// Never sent to: dropping it, with standby, ends the thread.
    _running: mpsc::Sender<()>,
}

impl Supervisor {
    /// The receiver is for the thread, and closes when standby ends.
    fn new(now: Instant) -> (Self, mpsc::Receiver<()>) {
        let (running, stopped) = mpsc::channel();
        let supervisor = Self {
            sleep: SleepDetector::default(),
            // What is already so when standby starts counts at once.
            last: PauseReason::ALL.into_iter().collect(),
            last_use: now,
            mic: MicWatch::default(),
            _running: running,
        };
        (supervisor, stopped)
    }

    /// The user resumed: the clock and the tries start over.
    fn resumed(&mut self, now: Instant) {
        self.last_use = now;
        self.mic = MicWatch {
            heard: self.mic.heard,
            notice_up: self.mic.notice_up,
            ..MicWatch::default()
        };
    }

    fn tick(
        &mut self,
        seen: &Seen,
        config: &Config,
        now: Instant,
        controller: &mut StandbyController,
        host: &mut (impl StandbyHost + ?Sized),
    ) -> Next {
        let asleep = self.sleep.tick(seen.wall);
        let mut report = None;

        let mut mic_failed = controller.microphone_failed();
        let trouble = if !mic_failed {
            self.mic.retry_at = None;
            // A stream that a sleep broke is rebuilt after it anyway.
            let microphone = (controller.listening && !asleep)
                .then(|| host.microphone())
                .flatten();
            if microphone == Some(StandbyMicrophone::Works) {
                controller.confirm_microphone(host);
                if std::mem::take(&mut self.mic.notice_up) {
                    report = microphone;
                }
            }
            self.mic.trouble(microphone, now)
        } else if self.mic.retry_at.is_none() {
            // It did not open, and nobody has planned a try yet.
            Some(why_not_open(host))
        } else {
            None
        };
        if let Some(trouble) = trouble {
            mic_failed = true;
            report = self.mic.failed(trouble, now).or(report);
        }

        let reasons = pause_reasons(
            &PauseInputs {
                on_battery: seen.on_battery,
                locked: seen.locked,
                asleep,
                mic_busy: seen.mic_busy,
                fullscreen: seen.fullscreen,
                mic_failed,
                since_wake: now.saturating_duration_since(self.last_use),
            },
            config,
        );
        let last = std::mem::replace(&mut self.last, reasons);
        let reasons = reasons
            .iter()
            .filter(|r| !needs_second_look(*r) || last.contains(*r))
            .collect();
        // Only a change: settling again could announce a return that has its
        // own rules, such as the silent one after a dictation.
        if controller.auto_pauses() != reasons {
            controller.set_auto_pauses(reasons, host);
        }

        let only_the_mic = controller.state()
            == StandbyState::Paused([PauseReason::MicError].into_iter().collect());
        if only_the_mic && self.mic.retry_at.is_some_and(|at| now >= at) {
            self.mic.retry_at = None;
            controller.retry_microphone(host);
            if controller.microphone_failed() {
                report = self.mic.failed(why_not_open(host), now).or(report);
            }
        }

        let retry_in = self
            .mic
            .retry_at
            .map(|at| at.saturating_duration_since(now))
            // Due, but something else pauses standby as well.
            .filter(|wait| !wait.is_zero());
        let usual = if asleep { WAKE_DELAY } else { TICK };
        Next {
            wait: retry_in.map_or(usual, |wait| wait.min(usual)),
            report,
        }
    }
}

/// These can flicker, so they count from the second look in a row. They are
/// over with the first look that does not see them.
fn needs_second_look(reason: PauseReason) -> bool {
    matches!(
        reason,
        PauseReason::Battery | PauseReason::Locked | PauseReason::MicBusy | PauseReason::Fullscreen
    )
}

fn why_not_open(host: &mut (impl StandbyHost + ?Sized)) -> StandbyMicrophone {
    match host.microphone() {
        Some(StandbyMicrophone::Blocked) => StandbyMicrophone::Blocked,
        _ => StandbyMicrophone::Failed,
    }
}

/// The supervisor's thread, until standby ends.
fn run_supervisor(slot: &Slot, run: u64, probe: &mut impl Probe, stopped: &mpsc::Receiver<()>) {
    loop {
        let config = probe.config();
        let seen = look(probe, &config);
        let Some(next) = slot.supervise(run, &seen, &config, probe.now()) else {
            return;
        };
        if let Some(microphone) = next.report {
            probe.report(microphone);
        }
        if stopped.recv_timeout(next.wait) != Err(RecvTimeoutError::Timeout) {
            return;
        }
    }
}

/// The real [`Probe`]. Made on the supervisor's thread, for COM.
struct AppProbe {
    app: AppHandle,
    sessions: CaptureSessions,
    /// The check for other recording programs failed, and the log says so.
    mic_check_failed: bool,
}

impl Probe for AppProbe {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn wall(&self) -> SystemTime {
        SystemTime::now()
    }

    fn config(&self) -> Arc<Config> {
        voice_rules_file::config(&self.app)
    }

    fn on_battery(&mut self) -> bool {
        computer::on_battery()
    }

    fn locked(&mut self) -> bool {
        computer::locked()
    }

    fn mic_busy(&mut self) -> bool {
        match self.sessions.list() {
            Ok(sessions) => mic_is_busy(&sessions, std::process::id()),
            Err(code) => {
                if !std::mem::replace(&mut self.mic_check_failed, true) {
                    standby_log("mic_busy_check_failed", &[("code", u64::from(code))]);
                }
                false
            }
        }
    }

    fn fullscreen(&mut self) -> bool {
        computer::fullscreen()
    }

    fn report(&mut self, microphone: StandbyMicrophone) {
        self.app
            .state::<Arc<AudioRecordingManager>>()
            .report_standby_microphone(microphone);
    }
}

/// Questions to Windows. A question that fails is a "no", so standby goes on.
#[cfg(target_os = "windows")]
mod computer {
    use windows::core::PWSTR;
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    use windows::Win32::System::RemoteDesktop::{
        WTSFreeMemory, WTSQuerySessionInformationW, WTSSessionInfoEx, WTSINFOEXW,
        WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK,
    };
    use windows::Win32::UI::Shell::{
        SHQueryUserNotificationState, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
    };

    pub(super) fn on_battery() -> bool {
        let mut status = SYSTEM_POWER_STATUS::default();
        // 0: unplugged, 1: plugged in, 255: unknown.
        unsafe { GetSystemPowerStatus(&mut status) }.is_ok() && status.ACLineStatus == 0
    }

    pub(super) fn locked() -> bool {
        let mut info = PWSTR::null();
        let mut bytes = 0u32;
        let asked = unsafe {
            WTSQuerySessionInformationW(
                None,
                WTS_CURRENT_SESSION,
                WTSSessionInfoEx,
                &mut info,
                &mut bytes,
            )
        };
        if asked.is_err() || info.is_null() {
            return false;
        }
        // SAFETY: Windows filled `info` with `bytes` bytes, and the level says
        // which part of the union they are.
        unsafe {
            let locked = bytes as usize >= size_of::<WTSINFOEXW>() && {
                let info = info.0.cast::<WTSINFOEXW>().read_unaligned();
                info.Level == 1
                    && info.Data.WTSInfoExLevel1.SessionFlags as u32 == WTS_SESSIONSTATE_LOCK
            };
            WTSFreeMemory(info.0.cast());
            locked
        }
    }

    pub(super) fn fullscreen() -> bool {
        unsafe { SHQueryUserNotificationState() }.is_ok_and(|state| {
            state == QUNS_RUNNING_D3D_FULL_SCREEN || state == QUNS_PRESENTATION_MODE
        })
    }
}

/// Not asked outside Windows yet.
#[cfg(not(target_os = "windows"))]
mod computer {
    pub(super) fn on_battery() -> bool {
        false
    }

    pub(super) fn locked() -> bool {
        false
    }

    pub(super) fn fullscreen() -> bool {
        false
    }
}

/// Starts the thread of [`run_supervisor`]. Only [`ready`] does. A crash turns
/// standby off: an open microphone that nobody looks after must not happen.
fn spawn_supervisor(app: &AppHandle, run: u64, stopped: mpsc::Receiver<()>) -> bool {
    let app = app.clone();
    std::thread::Builder::new()
        .name("standby-supervisor".into())
        .spawn(move || {
            let ended = catch_unwind(AssertUnwindSafe(|| {
                let mut probe = AppProbe {
                    app,
                    sessions: CaptureSessions::new(),
                    mic_check_failed: false,
                };
                run_supervisor(&STANDBY, run, &mut probe, &stopped);
            }));
            if ended.is_err() {
                standby_log("supervisor_crashed", &[]);
                STANDBY.with_run(run, |controller, host| controller.disable(host));
            }
        })
        .is_ok()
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
    #[allow(dead_code)] // for a keyword spotter, stage B
    fn feed(&mut self, frame: &[f32]) {
        let _ = frame;
    }
    /// A segment the sink cut. Decides what happens to it.
    fn gate(&mut self, segment: &SegmentInfo, now: Instant) -> Gate;
    /// Standby (re)started or was taken over: forget the audio heard so far.
    /// Cost limits stay, or every dictation would clear them.
    #[allow(dead_code)] // for a keyword spotter, stage B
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
    #[allow(dead_code)] // for a keyword spotter, stage B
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
pub(crate) fn allowed_in_standby(action: Action, config: &Config) -> bool {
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

    /// Counts a segment that waited behind a newer one, or that could not be
    /// a wake phrase or a command at all.
    fn pass_over(&mut self, candidate: bool) {
        self.segments += 1;
        self.skip(if candidate {
            SkipReason::Stale
        } else {
            SkipReason::Long
        });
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

// ---- the worker

/// How often the worker looks up when nobody speaks: whether standby is still
/// turned on, and whether the counts are due.
const TICK: Duration = Duration::from_secs(5);
/// An utterance is not acted on later than this after it ended, however long
/// its transcription had to wait (a file job may be using the model).
const TOO_LATE: Duration = Duration::from_millis(4000);

/// One stretch of listening, from when standby got the microphone until it
/// gave it up. `segments` closes then.
struct Capture {
    id: u64,
    segments: mpsc::Receiver<Segment>,
    /// The utterances the sink dropped as too short.
    blips: Arc<AtomicU64>,
}

/// What the worker needs from the app; tests fake it. There is nothing here
/// to store speech or text with, and `log` takes no text.
trait WorkerHost {
    fn now(&self) -> Instant;
    /// The `standby_enabled` setting.
    fn enabled(&self) -> bool;
    /// Makes sure the indicator is still there.
    fn check_indicator(&mut self) {}
    /// The `jarvis_enabled` setting.
    fn jarvis_on(&self) -> bool;
    fn config(&self) -> Arc<Config>;
    /// Whether standby still listens with this [`Capture`], so what it heard
    /// counts.
    fn is_current(&self, capture: u64) -> bool;
    /// The words in a clip, without a trace. `None` when that failed.
    fn transcribe(&mut self, samples: Vec<f32>) -> Option<String>;
    fn start_session(&mut self);
    fn pause(&mut self);
    /// Runs a command of the safe set, if the focus policy allows it in the
    /// window that was focused (`onset`) when it was said.
    fn run(&mut self, action: Action, onset: Option<u64>);
    /// A command that is not in the safe set.
    fn refuse(&mut self);
    fn beep(&mut self, beep: Beep);
    fn log(&mut self, code: &'static str, numbers: &[(&'static str, u64)]);
}

/// What an utterance depends on from before it. It ends with its [`Capture`],
/// so an arm never reaches into a session or past one.
#[derive(Default)]
struct Earlier {
    last: Option<SegmentInfo>,
    arm: ArmDeadline,
}

/// Turns what standby hears into actions, one utterance at a time.
struct Worker {
    gate: AsrGate,
    stats: StandbyStats,
}

impl Worker {
    fn new() -> Self {
        Self {
            gate: AsrGate::new(&Config::default()),
            stats: StandbyStats::default(),
        }
    }

    /// Works until standby is turned off.
    fn run(&mut self, captures: &mpsc::Receiver<Capture>, host: &mut impl WorkerHost) {
        while self.tick(host) {
            match captures.recv_timeout(TICK) {
                Ok(capture) => self.listen(&capture, host),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    /// One [`Capture`], until the microphone goes to something else.
    fn listen(&mut self, capture: &Capture, host: &mut impl WorkerHost) {
        let mut earlier = Earlier::default();
        while self.tick(host) {
            let next = capture.segments.recv_timeout(TICK);
            self.stats.take_blips(&capture.blips);
            match next {
                Ok(segment) => self.on_speech(segment, capture, &mut earlier, host),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    /// Whether standby is still turned on. Logs the counts when they are due.
    fn tick(&mut self, host: &mut impl WorkerHost) -> bool {
        self.stats
            .log_if_due(host.now(), |code, numbers| host.log(code, numbers));
        host.check_indicator();
        host.enabled()
    }

    /// `first` and whatever else waits. Only the newest utterance that could
    /// be a wake phrase or a command is transcribed, and its words are gone
    /// when this returns.
    fn on_speech(
        &mut self,
        first: Segment,
        capture: &Capture,
        earlier: &mut Earlier,
        host: &mut impl WorkerHost,
    ) {
        let mut waiting = vec![first];
        waiting.extend(capture.segments.try_iter());
        if !host.is_current(capture.id) {
            return;
        }
        let config = host.config();
        self.gate.configure(&config);
        let infos: Vec<SegmentInfo> = waiting
            .iter()
            .map(|segment| {
                let last = earlier.last.as_ref();
                let info = SegmentInfo {
                    // Not cut at a pause, as far as anyone knows.
                    cut: segment.cut.unwrap_or(Cut::HardCut),
                    samples: segment.samples.len(),
                    continues_long_speech: continues_long_speech(
                        last,
                        segment.speech_start,
                        &config,
                    ),
                    speech_start: segment.speech_start,
                    speech_end: segment.speech_end,
                };
                earlier.last = Some(info);
                info
            })
            .collect();
        let newest = self.gate.newest_candidate(&infos);
        for (i, info) in infos.iter().enumerate() {
            if Some(i) != newest {
                self.stats.pass_over(self.gate.is_candidate(info));
            }
        }
        let Some(newest) = newest else {
            // Someone went on talking after the wake phrase.
            earlier.arm.clear();
            return;
        };
        let info = infos[newest];
        let Segment { samples, onset, .. } = waiting.swap_remove(newest);
        drop(waiting);

        let jarvis_on = host.jarvis_on();
        let arm = earlier.arm;
        let armed = match info.speech_start {
            Some(start) if jarvis_on => earlier.arm.take(start),
            _ => {
                earlier.arm.clear();
                false
            }
        };
        let mut heard_words = false;
        let act = hear(
            &info,
            host.now(),
            &mut self.gate,
            || {
                let text = host.transcribe(pad_short_recording(samples));
                heard_words = text.as_ref().is_some_and(|t| !t.trim().is_empty());
                text
            },
            &Context {
                config: &config,
                armed,
                jarvis_on,
            },
            &mut self.stats,
        );
        if !heard_words {
            // A noise, such as Handy's own tone, does not use the arm up.
            earlier.arm = arm;
        }

        // The transcription took a while: a hotkey may have come first.
        let now = host.now();
        if !host.enabled() || !host.is_current(capture.id) {
            return;
        }
        let ended = info.speech_end.unwrap_or(now);
        if now.saturating_duration_since(ended) > TOO_LATE {
            return;
        }
        match act {
            StandbyAct::StartSession => host.start_session(),
            StandbyAct::PauseStandby => host.pause(),
            StandbyAct::Arm => {
                earlier.arm.arm(ended, config.jarvis_arm_seconds);
                host.beep(Beep::Armed);
            }
            StandbyAct::Run(action) => host.run(action, onset),
            StandbyAct::NotAllowed => host.refuse(),
            StandbyAct::Unmatched => host.beep(Beep::StandbyError),
            StandbyAct::Nothing => {}
        }
    }
}

// ---- the app's side

/// The real [`StandbyHost`].
struct AppHost {
    app: AppHandle,
    /// Hands each [`Capture`] to the worker.
    captures: mpsc::Sender<Capture>,
    /// The id of the capture that listens now; 0: none.
    current: Arc<AtomicU64>,
    last_id: u64,
    /// The request for the indicator, while it should show.
    shows: Option<u64>,
    presence: Presence,
}

impl AppHost {
    /// Records what the tray and the overlay should show, and has another
    /// thread see to it. This one holds standby's lock, which the main thread
    /// may be waiting for, so it must not wait for the main thread. It may
    /// also be the main thread, which must not wait for the managers the tray
    /// menu asks.
    fn post_indicator(&self) {
        tray::want_standby(&self.app, tray_state(self.shows, self.presence));
        overlay::want_standby_pill(self.shows);
        let app = self.app.clone();
        let spawned = std::thread::Builder::new()
            .name("standby-indicator".into())
            .spawn(move || {
                tray::sync_tray(&app);
                overlay::sync_standby_pill(&app);
            });
        if let (Err(_), Some(request)) = (spawned, self.shows) {
            tray_answers(&self.app, request, false);
        }
    }

    fn recorder(&self) -> Arc<AudioRecordingManager> {
        Arc::clone(&self.app.state::<Arc<AudioRecordingManager>>())
    }

    fn model(&self) -> Arc<TranscriptionManager> {
        Arc::clone(&self.app.state::<Arc<TranscriptionManager>>())
    }
}

impl StandbyHost for AppHost {
    fn show_indicator(&mut self) -> bool {
        if self.shows.is_none() {
            self.shows = Some(indicator().ask());
            self.post_indicator();
        }
        self.indicator() == Shown::Yes
    }

    fn hide_indicator(&mut self) {
        if self.shows.take().is_some() {
            indicator().forget();
            self.post_indicator();
        }
    }

    fn indicator(&mut self) -> Shown {
        let state = indicator().state();
        if state == Shown::Yes && !overlay::has_window(&self.app) {
            return Shown::No;
        }
        state
    }

    fn presence(&mut self, presence: Presence) {
        self.presence = presence;
        self.post_indicator();
    }

    fn start_listening(&mut self) -> bool {
        let config = voice_rules_file::config(&self.app);
        let (segments, received) = mpsc::channel();
        let blips = Arc::new(AtomicU64::new(0));
        let capture = StandbyCapture {
            config: segmenter_config(&config),
            segments,
            probe: Some(Arc::new(utils::foreground_window_id)),
            blips: Arc::clone(&blips),
        };
        if self.recorder().start_standby(capture).is_err() {
            self.log("microphone_failed");
            return false;
        }
        self.model().set_standby_hold(true);
        self.last_id += 1;
        self.current.store(self.last_id, Ordering::SeqCst);
        let listening = self.captures.send(Capture {
            id: self.last_id,
            segments: received,
            blips,
        });
        if listening.is_err() {
            // No worker: nothing may listen.
            self.stop_listening();
            self.release(true);
            return false;
        }
        true
    }

    fn stop_listening(&mut self) {
        self.current.store(0, Ordering::SeqCst);
    }

    fn release(&mut self, unload: bool) {
        let recorder = self.recorder();
        recorder.stop_standby();
        let model = self.model();
        model.set_standby_hold(false);
        // A recording that just began needs the model; its end unloads it.
        if unload && !recorder.is_recording() {
            model.maybe_unload_immediately("standby");
        }
    }

    fn is_listening(&mut self) -> bool {
        self.recorder().standby_is_listening()
    }

    fn recording_has_microphone(&mut self) -> bool {
        self.recorder().is_recording()
    }

    fn microphone(&mut self) -> Option<StandbyMicrophone> {
        self.recorder().standby_microphone()
    }

    fn play(&mut self, sound: StandbySound) {
        jarvis_exec::system_beep(match sound {
            StandbySound::On => Beep::StandbyOn,
            StandbySound::Off => Beep::StandbyOff,
        });
    }

    fn log(&mut self, code: &'static str) {
        standby_log(code, &[]);
    }
}

/// The tray's standby state, while `shows` is the indicator's request.
fn tray_state(shows: Option<u64>, presence: Presence) -> StandbyTray {
    match (shows, presence) {
        (Some(request), _) => StandbyTray::Listening(request),
        (None, Presence::On) => StandbyTray::On,
        (None, Presence::Paused) => StandbyTray::Paused,
        (None, Presence::Off) => StandbyTray::Off,
    }
}

/// The real [`WorkerHost`].
struct AppWorker {
    app: AppHandle,
    run: u64,
    current: Arc<AtomicU64>,
    /// The last transcription failed and the log says so.
    failing: bool,
}

impl AppWorker {
    /// Says once that standby hears nothing for now. One line each time would
    /// show when someone was talking.
    fn failed(&mut self, code: &'static str) -> Option<String> {
        if !self.failing {
            standby_log(code, &[]);
        }
        self.failing = true;
        None
    }
}

impl WorkerHost for AppWorker {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn enabled(&self) -> bool {
        is_enabled(&self.app)
    }

    fn check_indicator(&mut self) {
        STANDBY.with_run(self.run, |controller, host| {
            controller.check_indicator(host)
        });
    }

    fn jarvis_on(&self) -> bool {
        get_settings(&self.app).jarvis_enabled
    }

    fn config(&self) -> Arc<Config> {
        voice_rules_file::config(&self.app)
    }

    fn is_current(&self, capture: u64) -> bool {
        // A recording takes the microphone before anyone is told.
        self.current.load(Ordering::SeqCst) == capture
            && !self
                .app
                .state::<Arc<AudioRecordingManager>>()
                .is_recording()
    }

    fn transcribe(&mut self, samples: Vec<f32>) -> Option<String> {
        let model = Arc::clone(&self.app.state::<Arc<TranscriptionManager>>());
        if !model.is_model_loaded() {
            // Unloaded by the user. Load it for next time, as a recording
            // does; by then these words are too old.
            model.initiate_model_load(!self.failing);
            return self.failed("model_not_loaded");
        }
        match model.transcribe_discreet(samples) {
            Ok(text) => {
                self.failing = false;
                Some(text)
            }
            Err(_) => self.failed("transcription_failed"),
        }
    }

    fn start_session(&mut self) {
        STANDBY.used(self.run, Instant::now());
        if let Some(coordinator) = self.app.try_state::<TranscriptionCoordinator>() {
            coordinator.notify_voice_start();
        }
    }

    fn pause(&mut self) {
        STANDBY.with_run(self.run, |controller, host| {
            controller.pause(PauseReason::Voice, host)
        });
    }

    fn run(&mut self, action: Action, onset: Option<u64>) {
        STANDBY.used(self.run, Instant::now());
        let app = self.app.clone();
        // Input hops to the main thread; the worker does not wait for it.
        let spawned = std::thread::Builder::new()
            .name("jarvis".into())
            .spawn(move || {
                let guard = get_settings(&app).session_focus_guard && cfg!(target_os = "windows");
                let focused = utils::foreground_window_id();
                if session::command_allowed(action, guard, onset, focused) {
                    let _ = jarvis_exec::run_from_standby(&app, action);
                } else {
                    jarvis_exec::refuse_in_standby("focus_changed");
                }
            });
        if spawned.is_err() {
            standby_log("command_thread_failed", &[]);
        }
    }

    fn refuse(&mut self) {
        jarvis_exec::refuse_in_standby(jarvis_exec::BlockReason::NotAllowed.code());
    }

    fn beep(&mut self, beep: Beep) {
        jarvis_exec::system_beep(beep);
    }

    fn log(&mut self, code: &'static str, numbers: &[(&'static str, u64)]) {
        standby_log(code, numbers);
    }
}

/// The one place that reads the `standby_enabled` setting.
fn is_enabled(app: &AppHandle) -> bool {
    get_settings(app).standby_enabled
}

/// What starting Handy does about standby: nothing, unless `enabled`.
fn at_boot(enabled: bool, start: impl FnOnce()) {
    if enabled {
        start();
    }
}

/// Handy starts. The setting is read here and by the tray's "Standby" item. It
/// can only change in the settings file, which Handy must be closed for.
pub(crate) fn start_at_boot(app: &AppHandle) {
    at_boot(is_enabled(app), || start(app));
}

/// How long quitting waits for standby to close the microphone.
const EXIT_WAIT: Duration = Duration::from_secs(1);

/// Runs `stop` on its own thread and waits for it, but no longer than `limit`.
/// Returns whether it finished.
fn stop_within(limit: Duration, stop: impl FnOnce() + Send + 'static) -> bool {
    let (done, stopped) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("standby-stop".into())
        .spawn(move || {
            stop();
            let _ = done.send(());
        });
    spawned.is_ok() && stopped.recv_timeout(limit).is_ok()
}

/// Handy quits: closes the microphone. One that hangs while it opens must not
/// keep Handy from quitting; it closes with the process.
pub(crate) fn stop_at_exit(app: &AppHandle) {
    if is_enabled(app) && !stop_within(EXIT_WAIT, stop) {
        standby_log("stop_timed_out", &[]);
    }
}

/// [`start`] asked for standby, and [`ready`] has not run yet.
static STARTING: AtomicBool = AtomicBool::new(false);

/// Turns standby on, if the setting says so: loads the model, then has the
/// coordinator call [`ready`]. Returns at once.
fn start(app: &AppHandle) {
    if !is_enabled(app) {
        return;
    }
    let app = app.clone();
    let spawned = std::thread::Builder::new()
        .name("voice-standby-start".into())
        .spawn(move || {
            let model = Arc::clone(&app.state::<Arc<TranscriptionManager>>());
            if !get_settings(&app).selected_model.is_empty() {
                model.initiate_model_load(true);
                model.wait_for_model_load();
            }
            STARTING.store(true, Ordering::SeqCst);
            if let Some(coordinator) = app.try_state::<TranscriptionCoordinator>() {
                coordinator.notify_standby_ready();
            }
        });
    if spawned.is_err() {
        standby_log("refused reason=no_worker", &[]);
    }
}

/// Starts the worker and turns the controller on, if [`start`] asked for it
/// (the other caller is [`answer`]). On the coordinator's thread; `busy`:
/// something is recording or processing, so standby waits for its end.
pub(crate) fn ready(app: &AppHandle, busy: bool) {
    static RUNS: AtomicU64 = AtomicU64::new(0);
    if !STARTING.swap(false, Ordering::SeqCst) {
        return;
    }
    let mut slot = STANDBY.lock();
    if slot.is_some() || !is_enabled(app) {
        return;
    }
    let run = RUNS.fetch_add(1, Ordering::SeqCst) + 1;
    let (captures, received) = mpsc::channel();
    let current = Arc::new(AtomicU64::new(0));
    let worker = AppWorker {
        app: app.clone(),
        run,
        current: Arc::clone(&current),
        failing: false,
    };
    let spawned = std::thread::Builder::new()
        .name("voice-standby".into())
        .spawn(move || run_worker(worker, received));
    if spawned.is_err() {
        standby_log("refused reason=no_worker", &[]);
        return;
    }
    let mut host = AppHost {
        app: app.clone(),
        captures,
        current,
        last_id: 0,
        shows: None,
        presence: Presence::Off,
    };
    let mut controller = StandbyController::new();
    if busy {
        controller.recording_started(Owner::Recording, &mut host);
    }
    let loaded = host.model().is_model_loaded();
    controller.enable(&mut host, loaded);
    // If it refused, dropping the host ends the worker.
    if controller.state() == StandbyState::Off {
        return;
    }
    let (supervisor, stopped) = Supervisor::new(Instant::now());
    // Its first look waits for the lock this thread holds.
    if !spawn_supervisor(app, run, stopped) {
        standby_log("refused reason=no_supervisor", &[]);
        controller.disable(&mut host);
        return;
    }
    *slot = Some(Running {
        run,
        controller,
        host: Box::new(host),
        supervisor,
    });
}

/// The worker's thread. However it ends, standby ends with it: an open
/// microphone with nobody behind it is the one thing that must not happen.
fn run_worker(mut host: AppWorker, captures: mpsc::Receiver<Capture>) {
    let run = host.run;
    let ended = discreetly(|| {
        catch_unwind(AssertUnwindSafe(|| {
            Worker::new().run(&captures, &mut host);
        }))
    });
    if ended.is_err() {
        standby_log("worker_crashed", &[]);
    }
    STANDBY.with_run(run, |controller, host| controller.disable(host));
}

/// Turns standby off now and releases the microphone and the model. Does not
/// change the setting.
fn stop() {
    STANDBY.with(|controller, host| controller.disable(host));
}

/// The tray's "Standby" item was clicked: pauses standby, or resumes it after
/// a pause from the tray or by voice. If standby is off because it could not
/// start or had to stop, tries again. Returns at once: the main thread calls.
pub(crate) fn tray_clicked(app: &AppHandle) {
    let app = app.clone();
    let spawned = std::thread::Builder::new()
        .name("standby-tray".into())
        .spawn(move || {
            if !STANDBY.toggle() {
                start(&app);
            }
            // The click flipped the item's check mark, whatever came of it.
            tray::rebuild_tray_menu(&app);
        });
    if spawned.is_err() {
        standby_log("tray_thread_failed", &[]);
    }
}

/// Runs `change`, which reopens the microphone or refuses while it is in use,
/// with standby's microphone closed. Standby is back as soon as its indicator
/// is. Not while the caller holds one of the recorder's locks.
pub(crate) fn around_microphone_change<T>(change: impl FnOnce() -> T) -> T {
    STANDBY.around_microphone_change(change)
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
        /// The tray and the overlay have not answered yet.
        pending: bool,
        /// The indicator went away after it showed.
        vanished: bool,
        mic: Option<StandbyMicrophone>,
        told: Vec<Presence>,
        released: Vec<bool>,
        calls: Vec<&'static str>,
        sounds: Vec<StandbySound>,
        log: Vec<&'static str>,
    }

    impl StandbyHost for FakeHost {
        fn show_indicator(&mut self) -> bool {
            self.calls.push("show");
            self.shown = !self.no_indicator && !self.pending;
            self.shown
        }
        fn indicator(&mut self) -> Shown {
            if self.no_indicator || self.vanished {
                Shown::No
            } else if self.pending {
                Shown::Pending
            } else {
                Shown::Yes
            }
        }
        fn presence(&mut self, presence: Presence) {
            self.told.push(presence);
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
        fn microphone(&mut self) -> Option<StandbyMicrophone> {
            self.mic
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

    // ---- the indicator

    #[test]
    fn the_microphone_waits_until_the_indicator_shows() {
        let mut host = FakeHost {
            pending: true,
            ..FakeHost::default()
        };
        let mut c = StandbyController::new();
        c.enable(&mut host, true);
        c.coordinator_idle(&mut host);
        assert_eq!(host.calls, ["show", "show"], "asked, not opened");
        assert!(host.sounds.is_empty() && host.log.is_empty());
        host.pending = false;
        c.coordinator_idle(&mut host);
        assert!(host.open && host.shown);
        assert_eq!(host.sounds(), [StandbySound::On], "only now");
        assert_eq!(host.log, ["state=standby"]);

        // After a dictation it waits again, and comes back without a tone.
        c.recording_started(Owner::Recording, &mut host);
        host.pending = true;
        c.coordinator_idle(&mut host);
        assert!(!host.open);
        host.pending = false;
        c.coordinator_idle(&mut host);
        assert!(host.open && host.sounds.is_empty());
    }

    #[test]
    fn an_indicator_that_fails_to_come_up_turns_standby_off_with_the_tone() {
        let mut host = FakeHost {
            pending: true,
            ..FakeHost::default()
        };
        let mut c = StandbyController::new();
        c.enable(&mut host, true);
        host.no_indicator = true;
        c.coordinator_idle(&mut host);
        assert_eq!(c.state(), StandbyState::Off);
        assert_eq!(host.calls, ["show", "show", "hide"], "never opened");
        assert_eq!(host.sounds(), [StandbySound::Off]);
        assert_eq!(host.log, ["refused reason=no_indicator"]);
        assert_eq!(host.told, [Presence::On, Presence::Off]);
    }

    #[test]
    fn a_lost_indicator_stops_the_listening() {
        type Look = fn(&mut StandbyController, &mut FakeHost);
        let looks: [Look; 2] = [
            |c, host| c.coordinator_idle(host),
            |c, host| c.check_indicator(host),
        ];
        for look in looks {
            let (mut c, mut host) = listening();
            look(&mut c, &mut host);
            assert!(host.open && host.calls.is_empty(), "nothing is wrong");
            host.vanished = true;
            look(&mut c, &mut host);
            assert_eq!(c.state(), StandbyState::Off);
            assert_eq!(host.calls, ["close", "hide"]);
            assert_eq!(host.released, [true]);
            assert_eq!(host.sounds(), [StandbySound::Off]);
            assert_eq!(host.log, ["refused reason=no_indicator", "state=off"]);
            c.coordinator_idle(&mut host);
            c.resume(&mut host);
            assert!(!host.open, "it stays off");
        }
    }

    #[test]
    fn an_indicator_nobody_needs_any_more_is_taken_back() {
        let acts: [fn(&mut StandbyController, &mut FakeHost); 3] = [
            |c, host| c.recording_started(Owner::Session, host),
            |c, host| c.pause(Tray, host),
            |c, host| c.disable(host),
        ];
        for act in acts {
            let mut host = FakeHost {
                pending: true,
                ..FakeHost::default()
            };
            let mut c = StandbyController::new();
            c.enable(&mut host, true);
            act(&mut c, &mut host);
            assert_eq!(host.calls, ["show", "hide"]);
            assert!(host.sounds.is_empty(), "it never listened");
        }
    }

    #[test]
    fn the_tray_item_pauses_and_resumes() {
        let (mut c, mut host) = listening();
        c.toggle(&mut host);
        assert_eq!(c.state(), paused(&[Tray]));
        assert_eq!(host.sounds(), [StandbySound::Off]);
        c.toggle(&mut host);
        assert_eq!(c.state(), StandbyState::Standby);
        assert_eq!(host.sounds(), [StandbySound::On]);
        // Also after "Jarvis, stop listening".
        c.pause(Voice, &mut host);
        c.toggle(&mut host);
        assert_eq!(c.state(), StandbyState::Standby);
        assert_eq!(
            host.told,
            [
                Presence::Paused,
                Presence::On,
                Presence::Paused,
                Presence::On
            ]
        );
        // During a dictation it shows at once and counts when that ends.
        c.recording_started(Owner::Recording, &mut host);
        host.told.clear();
        c.toggle(&mut host);
        assert_eq!(host.told, [Presence::Paused]);
        c.coordinator_idle(&mut host);
        assert!(!host.open);

        assert!(!Slot(Mutex::new(None)).toggle(), "nothing runs");
    }

    #[test]
    fn the_tray_says_what_standby_does() {
        let request = Some(4);
        for presence in [Presence::Off, Presence::On, Presence::Paused] {
            assert_eq!(tray_state(request, presence), StandbyTray::Listening(4));
        }
        assert_eq!(tray_state(None, Presence::Off), StandbyTray::Off);
        assert_eq!(tray_state(None, Presence::On), StandbyTray::On);
        assert_eq!(tray_state(None, Presence::Paused), StandbyTray::Paused);
    }

    #[test]
    fn the_indicator_shows_once_the_tray_and_the_pill_do() {
        let mut i = Indicator::default();
        let first = i.ask();
        assert_ne!(first, 0, "0 means no request");
        assert_eq!(i.state(), Shown::Pending);
        assert!(!i.answer(first, Part::Tray, true), "still pending");
        assert!(i.answer(first, Part::Pill, true));
        assert_eq!(i.state(), Shown::Yes);
        assert!(!i.answer(first, Part::Pill, true), "nothing new");
        // Either one can fail, also later.
        assert!(i.answer(first, Part::Tray, false));
        assert_eq!(i.state(), Shown::No);

        // An answer to an earlier request says nothing about this one.
        let second = i.ask();
        assert!(!i.answer(first, Part::Tray, true));
        assert!(!i.answer(first, Part::Pill, true));
        assert_eq!(i.state(), Shown::Pending);
        assert!(i.answer(second, Part::Pill, false), "one is enough");
        assert_eq!(i.state(), Shown::No);
        i.forget();
        assert!(!i.answer(second, Part::Tray, true));
        assert_eq!(i.state(), Shown::Pending);
    }

    /// Posts its requests like [`AppHost`], to a main thread the test plays.
    struct PostingHost {
        main_thread: mpsc::Sender<u64>,
        indicator: Arc<Mutex<Indicator>>,
        shows: bool,
        open: Arc<AtomicBool>,
    }

    impl StandbyHost for PostingHost {
        fn show_indicator(&mut self) -> bool {
            if !self.shows {
                self.shows = true;
                let request = self.indicator.lock().unwrap().ask();
                self.main_thread.send(request).unwrap();
            }
            self.indicator() == Shown::Yes
        }
        fn indicator(&mut self) -> Shown {
            self.indicator.lock().unwrap().state()
        }
        fn hide_indicator(&mut self) {
            self.shows = false;
            self.indicator.lock().unwrap().forget();
        }
        fn start_listening(&mut self) -> bool {
            self.open.store(true, Ordering::SeqCst);
            true
        }
        fn stop_listening(&mut self) {
            self.open.store(false, Ordering::SeqCst);
        }
        fn play(&mut self, _: StandbySound) {}
        fn log(&mut self, _: &'static str) {}
    }

    #[test]
    fn showing_the_indicator_never_waits_for_the_main_thread() {
        let (main_thread, requests) = mpsc::channel();
        let indicator = Arc::new(Mutex::new(Indicator::default()));
        let open = Arc::new(AtomicBool::new(false));
        let slot = Arc::new(Slot(Mutex::new(Some(Running {
            run: 1,
            controller: StandbyController::new(),
            host: Box::new(PostingHost {
                main_thread,
                indicator: Arc::clone(&indicator),
                shows: false,
                open: Arc::clone(&open),
            }),
            supervisor: Supervisor::new(Instant::now()).0,
        }))));
        // This main thread gets to a request only once standby's lock is free,
        // so waiting for it with the lock held would never end.
        let (answered, answers) = mpsc::channel();
        let its_slot = Arc::clone(&slot);
        let its_indicator = Arc::clone(&indicator);
        std::thread::spawn(move || {
            for request in requests {
                drop(its_slot.lock());
                let mut indicator = its_indicator.lock().unwrap();
                indicator.answer(request, Part::Tray, true);
                indicator.answer(request, Part::Pill, true);
                answered.send(()).unwrap();
            }
        });
        let its_slot = Arc::clone(&slot);
        let (returned, returns) = mpsc::channel();
        std::thread::spawn(move || {
            its_slot.with(|c, host| c.enable(host, true));
            returned.send(()).unwrap();
        });
        let soon = Duration::from_secs(10);
        returns.recv_timeout(soon).expect("it waited");
        answers.recv_timeout(soon).expect("no answer");
        slot.with(|c, host| c.coordinator_idle(host));
        assert!(open.load(Ordering::SeqCst), "listens once it shows");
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
        fn microphone(&mut self) -> Option<StandbyMicrophone> {
            self.get().microphone()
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
        host.get().sounds.clear();
        let running = Running {
            run: 1,
            controller,
            host: Box::new(host.clone()),
            supervisor: Supervisor::new(Instant::now()).0,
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
    fn standby_starts_at_boot_only_when_enabled() {
        at_boot(false, || panic!("nothing may start"));
        let mut asked = 0;
        at_boot(true, || asked += 1);
        assert_eq!(asked, 1);
    }

    #[test]
    fn quitting_closes_the_microphone_and_waits_only_so_long() {
        let (slot, host) = running();
        assert!(stop_within(Duration::from_secs(10), move || {
            slot.with(|c, host| c.disable(host));
        }));
        assert!(!host.get().open && host.get().sounds.is_empty());

        let (_hold, never) = mpsc::channel::<()>();
        assert!(!stop_within(Duration::from_millis(20), move || {
            let _ = never.recv();
        }));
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

    const ON: StandbySound = StandbySound::On;
    const OFF: StandbySound = StandbySound::Off;

    /// The supervisor of a standby that listens, with a computer to change
    /// between its ticks.
    struct Watched {
        c: StandbyController,
        host: FakeHost,
        supervisor: Supervisor,
        now: Instant,
        config: Config,
        seen: Seen,
        wait: Duration,
    }

    impl Watched {
        /// Two ticks in, with nothing wrong.
        fn new() -> Self {
            let (c, mut host) = listening();
            host.mic = Some(StandbyMicrophone::Works);
            let now = Instant::now();
            let mut w = Self {
                c,
                host,
                supervisor: Supervisor::new(now).0,
                now,
                config: Config {
                    standby_pause_on_battery: true,
                    ..Config::default()
                },
                seen: Seen {
                    wall: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000),
                    on_battery: false,
                    locked: false,
                    mic_busy: false,
                    fullscreen: false,
                },
                wait: Duration::ZERO,
            };
            assert_eq!(w.tick(), None);
            assert_eq!(w.tick(), None);
            assert!(w.host.calls.is_empty() && w.host.sounds.is_empty());
            w
        }

        /// The next tick, when the last one asked for it. Returns its report.
        fn tick(&mut self) -> Option<StandbyMicrophone> {
            self.now += self.wait;
            self.seen.wall += self.wait;
            let next = self.supervisor.tick(
                &self.seen,
                &self.config,
                self.now,
                &mut self.c,
                &mut self.host,
            );
            assert!(next.wait > Duration::ZERO && next.wait <= TICK);
            self.wait = next.wait;
            next.report
        }

        fn ticks_for(&mut self, seconds: u64) -> Vec<StandbyMicrophone> {
            let end = self.now + Duration::from_secs(seconds);
            let mut reports = Vec::new();
            while self.now + self.wait <= end {
                reports.extend(self.tick());
            }
            reports
        }

        /// Ticks until the microphone is opened again; returns how long after
        /// `since` that was, in seconds.
        fn until_retry(&mut self, since: Instant) -> u64 {
            self.host.calls.clear();
            while !self.host.calls.contains(&"open") {
                assert_eq!(self.host.sounds(), [], "a retry is silent");
                self.tick();
            }
            (self.now - since).as_secs()
        }

        fn change(&mut self, reason: PauseReason, on: bool) {
            *match reason {
                Battery => &mut self.seen.on_battery,
                Locked => &mut self.seen.locked,
                MicBusy => &mut self.seen.mic_busy,
                Fullscreen => &mut self.seen.fullscreen,
                _ => panic!("not something the computer says"),
            } = on;
        }
    }

    const LOOKED_AT: [PauseReason; 4] = [Battery, Locked, MicBusy, Fullscreen];

    #[test]
    fn the_supervisor_pauses_from_the_second_look_and_resumes_with_the_first() {
        for reason in LOOKED_AT {
            let mut w = Watched::new();
            w.change(reason, true);
            w.tick();
            assert_eq!(w.c.state(), StandbyState::Standby, "{reason:?}: one look");
            w.tick();
            assert_eq!(w.c.state(), paused(&[reason]));
            assert!(!w.host.open && !w.host.shown);
            assert_eq!(w.host.told, [Presence::Paused]);
            w.ticks_for(600);
            assert_eq!(w.host.calls, ["close", "hide"], "{reason:?}: once");
            assert!(w.host.sounds.is_empty(), "{reason:?}: silent");
            assert_eq!(w.host.log, [reason.code()]);

            w.change(reason, false);
            w.tick();
            assert!(w.host.open && w.host.shown);
            w.ticks_for(60);
            assert_eq!(w.host.sounds(), [ON], "{reason:?}: once");
            assert_eq!(w.host.told, [Presence::Paused, Presence::On]);
        }
    }

    #[test]
    fn a_reason_that_flickers_changes_nothing() {
        for reason in LOOKED_AT {
            let mut w = Watched::new();
            for i in 0..20 {
                w.change(reason, i % 2 == 0);
                w.tick();
            }
            assert!(w.host.calls.is_empty() && w.host.sounds.is_empty());
        }
    }

    #[test]
    fn what_is_already_so_when_standby_starts_counts_at_once() {
        let mut w = Watched::new();
        w.supervisor = Supervisor::new(w.now).0;
        w.change(Locked, true);
        w.tick();
        assert_eq!(w.c.state(), paused(&[Locked]));
    }

    /// Answers every question with yes, and notes what was asked.
    struct YesProbe {
        config: Config,
        asked: Vec<&'static str>,
        reports: Vec<StandbyMicrophone>,
        /// Runs while the supervisor asks.
        meanwhile: Box<dyn FnMut()>,
    }

    impl YesProbe {
        fn new(config: Config) -> Self {
            Self {
                config,
                asked: Vec::new(),
                reports: Vec::new(),
                meanwhile: Box::new(|| ()),
            }
        }

        fn yes(&mut self, question: &'static str) -> bool {
            self.asked.push(question);
            (self.meanwhile)();
            true
        }
    }

    impl Probe for YesProbe {
        fn now(&self) -> Instant {
            Instant::now()
        }
        fn wall(&self) -> SystemTime {
            SystemTime::UNIX_EPOCH
        }
        fn config(&self) -> Arc<Config> {
            Arc::new(self.config.clone())
        }
        fn on_battery(&mut self) -> bool {
            self.yes("battery")
        }
        fn locked(&mut self) -> bool {
            self.yes("locked")
        }
        fn mic_busy(&mut self) -> bool {
            self.yes("mic_busy")
        }
        fn fullscreen(&mut self) -> bool {
            self.yes("fullscreen")
        }
        fn report(&mut self, microphone: StandbyMicrophone) {
            self.reports.push(microphone);
        }
    }

    #[test]
    fn the_settings_decide_what_is_even_asked() {
        for bits in 0u32..8 {
            let on = |i: u32| bits & (1 << i) != 0;
            let config = Config {
                standby_pause_on_battery: on(0),
                standby_pause_when_mic_busy: on(1),
                standby_pause_fullscreen: on(2),
                ..Config::default()
            };
            let mut probe = YesProbe::new(config.clone());
            let seen = look(&mut probe, &config);
            assert_eq!(
                (seen.on_battery, seen.mic_busy, seen.fullscreen),
                (on(0), on(1), on(2))
            );
            assert!(seen.locked, "always");
            assert_eq!(probe.asked.len(), 1 + bits.count_ones() as usize);
        }
    }

    #[test]
    fn the_users_pause_survives_everything_automatic() {
        for manual in [Voice, Tray] {
            let mut w = Watched::new();
            w.c.pause(manual, &mut w.host);
            assert_eq!(w.host.sounds(), [OFF]);
            for reason in LOOKED_AT {
                w.change(reason, true);
                w.ticks_for(20);
                assert_eq!(w.c.state(), paused(&[manual, reason]));
                w.change(reason, false);
                w.ticks_for(20);
                assert_eq!(w.c.state(), paused(&[manual]), "{reason:?} ended");
            }
            // A sleep, and the timeout.
            w.seen.wall += Duration::from_secs(3600);
            w.ticks_for(20);
            assert_eq!(w.c.state(), paused(&[manual]));
            w.config.standby_max_hours = 1;
            w.ticks_for(3700);
            assert_eq!(w.c.state(), paused(&[manual, Timeout]));
            w.config.standby_max_hours = 0;
            w.ticks_for(20);
            // A dictation in between, and a microphone that comes and goes.
            w.c.recording_started(Owner::Recording, &mut w.host);
            w.ticks_for(20);
            w.c.coordinator_idle(&mut w.host);
            for mic in [StandbyMicrophone::Failed, StandbyMicrophone::Works] {
                w.host.mic = Some(mic);
                w.ticks_for(700);
            }
            assert_eq!(w.c.state(), paused(&[manual]));
            assert!(!w.host.open && w.host.sounds.is_empty());

            w.c.resume(&mut w.host);
            assert_eq!(w.c.state(), StandbyState::Standby);
            assert_eq!(w.host.sounds(), [ON]);
        }
    }

    #[test]
    fn a_dead_microphone_is_opened_again_after_2_5_and_30_s_then_every_5_minutes() {
        let mut w = Watched::new();
        w.host.mic = Some(StandbyMicrophone::Failed);
        w.host.no_microphone = true;
        assert_eq!(w.tick(), None, "not worth a notice yet");
        assert_eq!(w.c.state(), paused(&[MicError]));
        assert_eq!(w.host.sounds(), [OFF]);
        let mut failed = w.now;
        for (n, seconds) in [2, 5, 30].into_iter().enumerate() {
            assert_eq!(w.until_retry(failed), seconds);
            assert_eq!(w.supervisor.mic.notice_up, n == 2, "after the third");
            failed = w.now;
        }
        for _ in 0..5 {
            assert_eq!(w.until_retry(failed), 300);
            failed = w.now;
        }
        assert_eq!(w.ticks_for(3600), [], "one notice only");
        assert_eq!(w.host.sounds(), [], "one tone only");

        // Plugged in again: back by itself, and the notice goes.
        w.host.no_microphone = false;
        w.host.mic = Some(StandbyMicrophone::Works);
        assert_eq!(w.ticks_for(310), [StandbyMicrophone::Works]);
        assert_eq!(w.c.state(), StandbyState::Standby);
        assert_eq!(w.host.sounds(), [ON]);
        assert_eq!(w.ticks_for(600), []);
        assert_eq!(w.host.sounds(), []);
        assert_eq!(w.supervisor.mic.failures, 0);
    }

    #[test]
    fn three_failed_tries_give_one_notice() {
        let mut w = Watched::new();
        w.host.mic = Some(StandbyMicrophone::Failed);
        w.host.no_microphone = true;
        assert_eq!(w.ticks_for(3600), [StandbyMicrophone::Failed]);
    }

    #[test]
    fn a_short_failure_needs_no_notice() {
        let mut w = Watched::new();
        w.host.mic = Some(StandbyMicrophone::Failed);
        w.tick();
        assert!(!w.host.open);
        w.host.mic = Some(StandbyMicrophone::Works);
        assert_eq!(w.ticks_for(120), []);
        assert!(w.host.open);
        assert_eq!(w.host.sounds(), [OFF, ON]);
    }

    #[test]
    fn a_microphone_that_opens_and_dies_again_counts_on() {
        let mut w = Watched::new();
        // It opens each time, and is dead at the next look.
        w.host.mic = Some(StandbyMicrophone::Failed);
        assert_eq!(w.ticks_for(1800), [StandbyMicrophone::Failed]);
        assert_eq!(w.host.sounds(), [OFF]);
    }

    #[test]
    fn a_blocked_microphone_is_reported_once_and_not_tried_again_soon() {
        let mut w = Watched::new();
        w.host.no_microphone = true;
        w.host.mic = Some(StandbyMicrophone::Blocked);
        assert_eq!(w.tick(), Some(StandbyMicrophone::Blocked));
        assert_eq!(w.host.sounds(), [OFF]);
        let failed = w.now;
        assert_eq!(w.until_retry(failed), 300);
        assert_eq!(w.ticks_for(3600), []);
        assert_eq!(w.host.sounds(), []);
        // The user resumes: that is announced, and reported again.
        w.supervisor.resumed(w.now);
        w.c.resume(&mut w.host);
        assert_eq!(w.host.sounds(), [OFF]);
        assert_eq!(w.tick(), Some(StandbyMicrophone::Blocked));
        assert_eq!(w.ticks_for(3600), []);
    }

    #[test]
    fn a_standby_that_could_not_open_the_microphone_at_first_tries_again() {
        let mut w = Watched::new();
        let mut host = FakeHost {
            no_microphone: true,
            ..FakeHost::default()
        };
        w.c = StandbyController::new();
        w.c.enable(&mut host, true);
        assert_eq!(host.sounds(), [OFF]);
        w.host = host;
        w.supervisor = Supervisor::new(w.now).0;
        assert_eq!(w.tick(), None);
        let failed = w.now;
        assert_eq!(w.until_retry(failed), 2);
    }

    #[test]
    fn digital_silence_since_the_start_is_a_blocked_microphone() {
        let mut w = Watched::new();
        w.supervisor = Supervisor::new(w.now).0;
        w.host.mic = Some(StandbyMicrophone::Silent);
        assert_eq!(w.ticks_for(60), []);
        assert!(w.host.open, "it gets a minute");
        assert_eq!(w.ticks_for(10), [StandbyMicrophone::Silent]);
        assert_eq!(w.c.state(), paused(&[MicError]));
        assert_eq!(w.host.sounds(), [OFF]);
        // Each later try listens for 10 s only, and says nothing.
        let failed = w.now;
        assert!((290..=300).contains(&w.until_retry(failed)));
        let opened = w.now;
        while w.host.open {
            w.tick();
        }
        assert!((w.now - opened).as_secs() <= 15);
        assert_eq!(w.ticks_for(3600), []);
        assert_eq!(w.host.sounds(), []);
        // Unblocked.
        w.host.mic = Some(StandbyMicrophone::Works);
        assert_eq!(w.ticks_for(310), [StandbyMicrophone::Works]);
        assert_eq!(w.host.sounds(), [ON]);
    }

    #[test]
    fn a_quiet_room_is_not_a_blocked_microphone() {
        // Noise suppression can deliver zeros for hours between two words.
        let mut w = Watched::new();
        w.host.mic = Some(StandbyMicrophone::Silent);
        assert_eq!(w.ticks_for(7200), []);
        // Nor after a pause and the user's resume.
        w.c.pause(Tray, &mut w.host);
        w.supervisor.resumed(w.now);
        w.c.resume(&mut w.host);
        assert_eq!(w.ticks_for(7200), []);
        assert!(w.host.open);
    }

    #[test]
    fn a_retry_is_silent_also_when_it_waits_for_the_indicator() {
        let mut w = Watched::new();
        w.host.mic = Some(StandbyMicrophone::Failed);
        w.host.no_microphone = true;
        w.tick();
        w.host.sounds();
        w.host.pending = true;
        w.tick();
        assert!(w.c.waiting.is_some());
        w.host.pending = false;
        w.c.coordinator_idle(&mut w.host);
        assert_eq!(w.c.state(), paused(&[MicError]));
        assert_eq!(w.host.sounds(), []);
        assert_eq!(w.supervisor.mic.failures, 1);
        w.tick();
        assert_eq!(w.supervisor.mic.failures, 2);
    }

    #[test]
    fn a_failed_microphone_waits_until_nothing_else_pauses() {
        let mut w = Watched::new();
        w.host.mic = Some(StandbyMicrophone::Failed);
        w.tick();
        w.change(Locked, true);
        w.host.calls.clear();
        // Due while locked; `tick` checks that it does not spin.
        w.supervisor.last.insert(Locked);
        w.ticks_for(60);
        assert_eq!(w.c.state(), paused(&[Locked, MicError]));
        assert!(w.host.calls.is_empty());
        w.host.mic = Some(StandbyMicrophone::Works);
        w.change(Locked, false);
        w.ticks_for(10);
        assert_eq!(w.c.state(), StandbyState::Standby);
    }

    #[test]
    fn after_a_sleep_the_stream_is_rebuilt_three_seconds_later() {
        let mut w = Watched::new();
        w.seen.wall += Duration::from_secs(8 * 3600);
        // The sleep broke the stream. That is no microphone error.
        w.host.mic = Some(StandbyMicrophone::Failed);
        assert_eq!(w.tick(), None);
        assert_eq!(w.c.state(), paused(&[Asleep]));
        assert_eq!(w.host.calls, ["close", "hide"]);
        assert_eq!(w.wait, Duration::from_secs(3));
        w.host.mic = Some(StandbyMicrophone::Works);
        w.tick();
        assert_eq!(w.c.state(), StandbyState::Standby);
        assert_eq!(w.host.calls, ["close", "hide", "show", "open"]);
        assert_eq!(w.host.sounds(), [ON]);
        assert_eq!(w.host.released, [true]);
    }

    #[test]
    fn nothing_automatic_happens_during_a_dictation() {
        for owner in [Owner::Recording, Owner::Session] {
            for reason in LOOKED_AT {
                let mut w = Watched::new();
                w.c.recording_started(owner, &mut w.host);
                w.host.calls.clear();
                let busy = w.c.state();
                // It comes and goes: as if it had never been.
                w.change(reason, true);
                w.ticks_for(60);
                assert_eq!(w.c.state(), busy);
                w.change(reason, false);
                w.tick();
                assert!(w.host.calls.is_empty() && w.host.told.is_empty());
                // It stays: the pause begins when the dictation is over.
                w.change(reason, true);
                w.host.mic = Some(StandbyMicrophone::Failed);
                w.ticks_for(60);
                assert_eq!(w.c.state(), busy);
                assert!(w.host.told.is_empty());
                w.c.coordinator_idle(&mut w.host);
                assert_eq!(w.c.state(), paused(&[reason]));
                assert_eq!(w.host.told, [Presence::Paused]);
                assert!(w.host.calls.is_empty() && w.host.sounds.is_empty());
            }
        }
    }

    #[test]
    fn the_tray_item_does_what_it_shows_during_a_dictation() {
        let mut w = Watched::new();
        w.c.recording_started(Owner::Recording, &mut w.host);
        w.change(Battery, true);
        w.ticks_for(20);
        // It still shows "on", so the click pauses.
        w.c.toggle(&mut w.host);
        assert_eq!(w.host.told, [Presence::Paused]);
        w.change(Battery, false);
        w.ticks_for(20);
        w.c.coordinator_idle(&mut w.host);
        assert_eq!(w.c.state(), paused(&[Tray]));

        // Already paused before the dictation: it goes on showing that.
        let mut w = Watched::new();
        w.change(Battery, true);
        w.ticks_for(20);
        w.c.recording_started(Owner::Recording, &mut w.host);
        w.c.coordinator_idle(&mut w.host);
        assert_eq!(w.host.told, [Presence::Paused]);
    }

    #[test]
    fn a_tick_does_not_announce_the_return_after_a_dictation() {
        let mut w = Watched::new();
        w.c.recording_started(Owner::Recording, &mut w.host);
        w.host.pending = true;
        w.c.coordinator_idle(&mut w.host);
        w.ticks_for(10);
        w.host.pending = false;
        w.c.coordinator_idle(&mut w.host);
        assert!(w.host.open && w.host.sounds.is_empty());
    }

    #[test]
    fn hours_without_use_pause_standby_until_the_user_resumes() {
        let mut w = Watched::new();
        assert_eq!(w.ticks_for(100_000), [], "off by default");
        assert!(w.host.open);
        w.supervisor.last_use = w.now;
        w.config.standby_max_hours = 1;
        w.ticks_for(3590);
        assert!(w.host.open);
        w.ticks_for(10);
        assert_eq!(w.c.state(), paused(&[Timeout]));
        assert!(w.host.sounds.is_empty());
        w.ticks_for(60);
        assert!(!w.host.open);
        // The clock starts over, so it does not pause again at once.
        w.supervisor.resumed(w.now);
        w.c.toggle(&mut w.host);
        assert_eq!(w.host.sounds(), [ON]);
        w.ticks_for(3590);
        assert!(w.host.open);
        w.ticks_for(10);
        assert_eq!(w.c.state(), paused(&[Timeout]));
    }

    #[test]
    fn clicks_and_wakes_restart_the_clock() {
        let (slot, _) = running();
        let long_ago = |slot: &Slot| {
            let now = Instant::now();
            let mut slot = slot.lock();
            let supervisor = &mut slot.as_mut().unwrap().supervisor;
            supervisor.last_use = now - Duration::from_secs(60);
            supervisor.mic.failures = 4;
            supervisor.last_use
        };
        let last_use = |slot: &Slot| slot.lock().as_ref().unwrap().supervisor.last_use;

        let before = long_ago(&slot);
        slot.used(99, Instant::now());
        assert_eq!(last_use(&slot), before, "another run");
        slot.used(1, Instant::now());
        assert!(last_use(&slot) > before);

        let before = long_ago(&slot);
        assert!(slot.toggle());
        assert_eq!(last_use(&slot), before, "a pause does not");
        assert!(slot.toggle());
        assert!(last_use(&slot) > before);
        assert_eq!(slot.lock().as_ref().unwrap().supervisor.mic.failures, 0);
    }

    #[test]
    fn the_supervisor_ends_with_standby() {
        // Off: one look, and it is done.
        let mut probe = YesProbe::new(Config::default());
        let (_open, stopped) = mpsc::channel();
        run_supervisor(&Slot(Mutex::new(None)), 1, &mut probe, &stopped);
        assert_eq!(probe.asked.len(), 3);
        // Another run has taken over.
        let (slot, host) = running();
        run_supervisor(&slot, 99, &mut probe, &stopped);
        assert!(host.get().calls.is_empty());

        // Turned off while it waits for its next look.
        let (slot, host) = running();
        let (supervisor, stopped) = Supervisor::new(Instant::now());
        slot.lock().as_mut().unwrap().supervisor = supervisor;
        let slot = Arc::new(slot);
        let its_slot = Arc::clone(&slot);
        let (done, ended) = mpsc::channel();
        std::thread::spawn(move || {
            let mut probe = YesProbe::new(Config::default());
            run_supervisor(&its_slot, 1, &mut probe, &stopped);
            done.send(()).unwrap();
        });
        let began = Instant::now();
        while host.get().open {
            assert!(began.elapsed() < Duration::from_secs(5), "never paused");
            std::thread::yield_now();
        }
        assert!(ended.try_recv().is_err(), "it goes on while paused");
        slot.with(|c, host| c.disable(host));
        // Well before the tick it waits for.
        assert_eq!(ended.recv_timeout(TICK / 2), Ok(()));
    }

    #[test]
    fn the_computer_is_asked_without_the_lock() {
        let (slot, _) = running();
        let slot = Arc::new(slot);
        let its_slot = Arc::clone(&slot);
        let mut probe = YesProbe::new(Config {
            standby_pause_on_battery: true,
            ..Config::default()
        });
        probe.meanwhile = Box::new(move || assert!(its_slot.0.try_lock().is_ok()));
        // Its sender is gone, so it ends after the first look.
        let (_, stopped) = mpsc::channel();
        run_supervisor(&slot, 1, &mut probe, &stopped);
        assert_eq!(probe.asked, ["battery", "locked", "mic_busy", "fullscreen"]);
        slot.with(|c, _| assert_eq!(c.state(), paused(&[Battery, Locked, MicBusy, Fullscreen])));
    }

    /// Codes are `&'static str`, so this only shows that none is new.
    #[test]
    fn the_supervisor_logs_codes_only() {
        let mut w = Watched::new();
        w.config.standby_max_hours = 1;
        for reason in LOOKED_AT {
            w.change(reason, true);
            w.ticks_for(20);
            w.change(reason, false);
            w.ticks_for(20);
        }
        w.ticks_for(4000);
        w.supervisor.resumed(w.now);
        w.c.resume(&mut w.host);
        w.seen.wall += Duration::from_secs(60);
        w.ticks_for(20);
        w.host.mic = Some(StandbyMicrophone::Failed);
        w.ticks_for(600);
        let mut lines = w.host.log.clone();
        lines.sort_unstable();
        lines.dedup();
        let mut want: Vec<_> = [
            Battery, Locked, Asleep, MicBusy, Fullscreen, MicError, Timeout,
        ]
        .map(PauseReason::code)
        .into();
        want.push("state=standby");
        want.sort_unstable();
        assert_eq!(lines, want);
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

    // ---- the worker

    const SECRET: &str = "xylophone";

    /// What the worker did, in order; commands and tones as their debug text.
    struct FakeApp {
        now: Instant,
        enabled: bool,
        jarvis_on: bool,
        config: Config,
        current: u64,
        /// What the next transcriptions return.
        texts: std::collections::VecDeque<Option<String>>,
        /// How long each takes.
        transcription: Duration,
        /// A hotkey takes the microphone during the next one.
        taken_meanwhile: bool,
        transcribed: usize,
        did: Vec<String>,
        log: Vec<String>,
    }

    impl FakeApp {
        fn new() -> Self {
            Self {
                now: Instant::now(),
                enabled: true,
                jarvis_on: true,
                config: Config::default(),
                current: 1,
                texts: Default::default(),
                transcription: Duration::from_millis(300),
                taken_meanwhile: false,
                transcribed: 0,
                did: Vec::new(),
                log: Vec::new(),
            }
        }

        fn did(&mut self) -> Vec<String> {
            std::mem::take(&mut self.did)
        }
    }

    impl WorkerHost for FakeApp {
        fn now(&self) -> Instant {
            self.now
        }
        fn enabled(&self) -> bool {
            self.enabled
        }
        fn jarvis_on(&self) -> bool {
            self.jarvis_on
        }
        fn config(&self) -> Arc<Config> {
            Arc::new(self.config.clone())
        }
        fn is_current(&self, capture: u64) -> bool {
            self.current == capture
        }
        fn transcribe(&mut self, _: Vec<f32>) -> Option<String> {
            self.transcribed += 1;
            self.now += self.transcription;
            if std::mem::take(&mut self.taken_meanwhile) {
                self.current = 0;
            }
            self.texts.pop_front().expect("not expected to transcribe")
        }
        fn start_session(&mut self) {
            self.did.push("session".into());
        }
        fn pause(&mut self) {
            self.did.push("pause".into());
            self.current = 0;
        }
        fn run(&mut self, action: Action, onset: Option<u64>) {
            self.did.push(format!("{action:?} in {onset:?}"));
        }
        fn refuse(&mut self) {
            self.did.push("refused".into());
        }
        fn beep(&mut self, beep: Beep) {
            self.did.push(format!("{beep:?}"));
        }
        fn log(&mut self, code: &'static str, numbers: &[(&'static str, u64)]) {
            self.log.push(standby_line(code, numbers));
        }
    }

    /// One second of speech that ended at `end`.
    fn speech(end: Instant) -> Segment {
        Segment {
            seq: 0,
            samples: vec![0.1; 16_000],
            onset: Some(7),
            speech_start: end.checked_sub(Duration::from_secs(1)),
            speech_end: Some(end),
            cut: Some(Cut::Pause),
        }
    }

    /// A worker listening to one capture, and the other end of it.
    struct Rig {
        worker: Worker,
        app: FakeApp,
        capture: Capture,
        sink: mpsc::Sender<Segment>,
        earlier: Earlier,
    }

    fn capture(id: u64) -> (mpsc::Sender<Segment>, Capture) {
        let (sink, segments) = mpsc::channel();
        let blips = Arc::new(AtomicU64::new(0));
        (
            sink,
            Capture {
                id,
                segments,
                blips,
            },
        )
    }

    impl Rig {
        fn new() -> Self {
            let (sink, capture) = capture(1);
            Self {
                worker: Worker::new(),
                app: FakeApp::new(),
                capture,
                sink,
                earlier: Earlier::default(),
            }
        }

        fn hear(&mut self, segment: Segment) -> Vec<String> {
            self.worker
                .on_speech(segment, &self.capture, &mut self.earlier, &mut self.app);
            self.app.did()
        }

        /// Someone says `text` in a second, after two seconds of silence; the
        /// segment comes 800 ms after its end.
        fn say(&mut self, text: &str) -> Vec<String> {
            let end = self.app.now + Duration::from_secs(3);
            self.app.now = end + Duration::from_millis(800);
            self.app.texts = [Some(text.to_string())].into();
            self.hear(speech(end))
        }
    }

    #[test]
    fn what_standby_does_with_each_phrase() {
        let mut rig = Rig::new();
        for (text, want) in [
            ("Hey Jarvis.", "session"),
            ("Jarvis, scroll down.", "Scroll { notches: 5 } in Some(7)"),
            ("Jarvis, press page down.", "Press(PageDown) in Some(7)"),
            ("Jarvis, close tab.", "refused"),
            ("Jarvis, press enter.", "refused"),
            ("Jarvis, send.", "StandbyError"),
            ("Jarvis, open the door.", "StandbyError"),
            ("Jarvis.", "Armed"),
            ("Scroll down.", "Scroll { notches: 5 } in Some(7)"),
        ] {
            assert_eq!(rig.say(text), [want], "{text}");
        }
        for text in [
            "Scroll down.",
            "Stop listening.",
            "Send.",
            "I told Jarvis to scroll down.",
            "",
        ] {
            assert!(rig.say(text).is_empty(), "{text}");
        }
        assert_eq!(rig.say("Jarvis, stop listening."), ["pause"]);
        assert!(rig.app.log.is_empty(), "no line per utterance");
    }

    #[test]
    fn with_jarvis_off_the_worker_only_starts_and_pauses() {
        let mut rig = Rig::new();
        rig.app.jarvis_on = false;
        for text in [
            "Jarvis.",
            "Scroll down.",
            "Jarvis scroll down.",
            "Jarvis uh",
        ] {
            assert!(rig.say(text).is_empty(), "{text}");
        }
        assert_eq!(rig.say("Hey Jarvis."), ["session"]);
        assert_eq!(rig.say("Jarvis, stop listening."), ["pause"]);
    }

    #[test]
    fn an_edited_rules_file_counts_at_once() {
        let mut rig = Rig::new();
        assert_eq!(rig.say("Jarvis, close tab."), ["refused"]);
        rig.app.config.standby_commands = vec![CommandId::CloseTab];
        assert_eq!(rig.say("Jarvis, close tab."), ["CloseTab in Some(7)"]);
    }

    #[test]
    fn an_arm_lasts_for_one_utterance_and_not_for_long() {
        let mut rig = Rig::new();
        assert_eq!(rig.say("Jarvis."), ["Armed"]);
        // The worker's own tone, heard by the microphone, uses nothing up.
        assert!(rig.say("").is_empty());
        rig.app.now -= Duration::from_millis(3500);
        assert_eq!(rig.say("Switch window."), ["SwitchWindow in Some(7)"]);
        assert!(rig.say("Switch window.").is_empty(), "used up");

        assert_eq!(rig.say("Jarvis."), ["Armed"]);
        rig.app.now += Duration::from_secs(4);
        assert!(rig.say("Switch window.").is_empty(), "too late");

        // Not into the next capture, after a session or a dictation.
        assert_eq!(rig.say("Jarvis."), ["Armed"]);
        rig.earlier = Earlier::default();
        assert!(rig.say("Switch window.").is_empty());
    }

    #[test]
    fn only_the_newest_utterance_of_a_queue_is_transcribed() {
        let mut rig = Rig::new();
        let end = rig.app.now;
        let at = |ms| end + Duration::from_millis(ms);
        rig.sink.send(speech(at(1900))).unwrap();
        rig.app.now = at(2700);
        rig.app.texts = [Some("Hey Jarvis".to_string())].into();
        assert_eq!(rig.hear(speech(at(0))), ["session"]);
        assert_eq!(rig.app.transcribed, 1);
        let stats = &rig.worker.stats;
        assert_eq!((stats.segments, stats.skipped_stale), (2, 1));
    }

    #[test]
    fn the_rest_of_long_speech_is_not_transcribed() {
        let mut rig = Rig::new();
        let t0 = rig.app.now;
        let at = |ms| t0 + Duration::from_millis(ms);
        let long = Segment {
            cut: Some(Cut::MaxLength),
            samples: vec![0.1; 80_000],
            ..speech(at(5_000))
        };
        rig.app.now = at(5_100);
        assert!(rig.hear(long.clone()).is_empty());
        // 300 ms later: the same sentence.
        let rest = Segment {
            speech_start: Some(at(5_300)),
            ..speech(at(6_000))
        };
        rig.app.now = at(6_800);
        assert!(rig.hear(rest.clone()).is_empty());
        // An unknown gap after long speech counts as none.
        rig.hear(long.clone());
        let undated = Segment {
            speech_start: None,
            ..rest.clone()
        };
        assert!(rig.hear(undated).is_empty());
        assert_eq!(rig.app.transcribed, 0);
        assert_eq!(rig.worker.stats.skipped_long, 4);
        // A pause of more than 800 ms makes it new.
        rig.hear(long);
        rig.app.texts = [Some("Hey Jarvis".to_string())].into();
        let wake = Segment {
            speech_start: Some(at(5_900)),
            ..speech(at(6_600))
        };
        rig.app.now = at(7_400);
        assert_eq!(rig.hear(wake), ["session"]);
    }

    #[test]
    fn old_speech_is_dropped_before_and_after_transcribing() {
        let mut rig = Rig::new();
        let t0 = rig.app.now;
        rig.app.now = t0 + Duration::from_millis(2100);
        assert!(rig.hear(speech(t0)).is_empty());
        assert_eq!(rig.app.transcribed, 0);
        // The model was busy with a file for a while.
        rig.app.transcription = Duration::from_secs(5);
        assert!(rig.say("Jarvis, scroll down.").is_empty());
        assert_eq!(rig.app.transcribed, 1);
    }

    #[test]
    fn nothing_heard_before_a_takeover_is_acted_on() {
        let mut rig = Rig::new();
        rig.app.taken_meanwhile = true;
        assert!(
            rig.say("Hey Jarvis.").is_empty(),
            "taken while transcribing"
        );
        assert!(rig.say("Hey Jarvis.").is_empty(), "taken before");
        assert_eq!(rig.app.transcribed, 1);
    }

    #[test]
    fn the_rate_limit_and_its_backoff_hold_in_the_worker() {
        let mut rig = Rig::new();
        let t0 = rig.app.now;
        rig.app.transcription = Duration::ZERO;
        // Utterances that all come at `s` seconds; how many were transcribed.
        let burst = |rig: &mut Rig, s: u64| {
            let before = rig.app.transcribed;
            rig.app.now = t0 + Duration::from_secs(s);
            for _ in 0..30 {
                rig.app.texts = [Some("nothing for you".to_string())].into();
                rig.hear(speech(rig.app.now));
            }
            rig.app.transcribed - before
        };
        assert_eq!(burst(&mut rig, 0), 20);
        assert_eq!(burst(&mut rig, 59), 0, "backing off");
        assert_eq!(burst(&mut rig, 60), 20);
        assert_eq!(burst(&mut rig, 60 + 119), 0, "twice as long");
        assert_eq!(burst(&mut rig, 60 + 120), 20);
        assert_eq!(rig.worker.stats.rate_limited, 10 + 30 + 10 + 30 + 10);
        // Even a wake phrase waits for the end of the backoff.
        assert!(rig.say("Hey Jarvis.").is_empty());
        rig.app.now = t0 + Duration::from_secs(180 + 240);
        assert_eq!(rig.say("Hey Jarvis."), ["session"]);
    }

    /// Sends the captures through [`Worker::run`], which returns when there
    /// will be no more.
    fn run_through(app: &mut FakeApp, captures: Vec<Capture>) -> Worker {
        let (send, received) = mpsc::channel();
        for capture in captures {
            send.send(capture).unwrap();
        }
        drop(send);
        let mut worker = Worker::new();
        worker.run(&received, app);
        worker
    }

    #[test]
    fn the_worker_goes_from_one_capture_to_the_next() {
        let mut app = FakeApp::new();
        app.current = 2;
        app.texts = [Some("Hey Jarvis".to_string())].into();
        let (old_sink, old) = capture(1);
        let (sink, new) = capture(2);
        old.blips.store(2, Ordering::Relaxed);
        new.blips.store(3, Ordering::Relaxed);
        old_sink.send(speech(app.now)).unwrap();
        sink.send(speech(app.now)).unwrap();
        drop((old_sink, sink));
        let worker = run_through(&mut app, vec![old, new]);
        assert_eq!(app.did(), ["session"], "only the current one counts");
        assert_eq!(worker.stats.blips, 5, "what the sink dropped");
    }

    #[test]
    fn turning_the_setting_off_stops_the_worker() {
        let mut app = FakeApp::new();
        app.enabled = false;
        let (sink, one) = capture(1);
        sink.send(speech(app.now)).unwrap();
        let (send, received) = mpsc::channel();
        send.send(one).unwrap();
        // Returns although both channels stay open.
        Worker::new().run(&received, &mut app);
        assert!(app.did().is_empty());
        assert_eq!(app.transcribed, 0);
    }

    // ---- privacy of the worker

    #[test]
    fn the_worker_leaves_no_trace_of_the_words() {
        let mut app = FakeApp::new();
        let t0 = app.now;
        let texts = [
            format!("{SECRET} is what I told them"),
            format!("Jarvis {SECRET}"),
            format!("Jarvis scroll down {SECRET}"),
            format!("Hey Jarvis my {SECRET} is a very long story indeed"),
            format!("Jarvis stop listening {SECRET}"),
            SECRET.repeat(300),
        ];
        let (sink, one) = capture(1);
        app.texts = texts.iter().cloned().map(Some).collect();
        let (send, received) = mpsc::channel();
        send.send(one).unwrap();
        let mut worker = Worker::new();
        worker.stats.log_if_due(t0, |_, _| panic!("not due"));
        {
            let one = received.recv().unwrap();
            let mut earlier = Earlier::default();
            for _ in &texts {
                let now = app.now;
                worker.on_speech(speech(now), &one, &mut earlier, &mut app);
            }
        }
        drop((sink, send));
        assert!(app.texts.is_empty(), "every text was heard");
        app.now = t0 + STATS_EVERY;
        worker.run(&received, &mut app);
        let trace = format!("{:?} {:?}", app.did, app.log);
        assert!(!trace.to_lowercase().contains(SECRET), "{trace}");
        assert_eq!(app.did, vec!["StandbyError"; 3]);
        assert_eq!(
            app.log,
            [
                "standby stats segments=6 blips=0 skipped_long=0 skipped_stale=0 rate_limited=0 \
                 transcribed=6 wakes=0 commands=0 unmatched=3"
            ]
        );
    }

    /// The code that hears speech in standby must not be able to keep it.
    #[test]
    fn standby_has_nothing_to_store_or_send_words_with() {
        let source = include_str!("standby.rs");
        let source = source.split("\nmod tests {").next().unwrap();
        for banned in [
            "HistoryManager",
            "deliver_capture",
            "save_wav",
            "std::fs",
            "File::",
            "transcription_hook",
            "post_process",
            ".emit(",
            "notices::",
            "println!",
            "redact_text",
            ".transcribe_recording(",
        ] {
            assert!(!source.contains(banned), "{banned}");
        }
        assert_eq!(source.matches("log::").count(), 1, "only standby_log logs");
    }

    #[test]
    fn a_crash_on_the_worker_prints_no_words_and_the_mark_ends_with_it() {
        assert!(!is_discreet());
        let crashed = discreetly(|| {
            assert!(is_discreet());
            catch_unwind(|| discreetly(|| panic!("{SECRET}")))
        });
        assert!(crashed.is_err());
        assert!(!is_discreet(), "only for that work");
        let elsewhere = discreetly(|| std::thread::spawn(is_discreet).join().unwrap());
        assert!(!elsewhere, "only on that thread");
    }

    #[test]
    fn a_microphone_setting_changes_with_standby_closed() {
        let (slot, host) = running();
        let answer = slot.around_microphone_change(|| {
            assert!(!host.get().open && !host.get().shown);
            42
        });
        assert_eq!(answer, 42);
        assert!(host.get().open && host.get().shown, "back again");
        assert!(host.get().sounds.is_empty());
        assert_eq!(host.get().released, [false], "the model stays");

        // The new microphone does not open: paused, not deaf.
        slot.around_microphone_change(|| host.get().no_microphone = true);
        assert_eq!(host.get().sounds(), [StandbySound::Off]);
        slot.with(|c, _| assert_eq!(c.state(), paused(&[MicError])));

        // During a dictation, and paused, standby has nothing to close.
        let (slot, host) = running();
        slot.start_result(true, false);
        host.get().calls.clear();
        slot.around_microphone_change(|| ());
        assert!(host.get().calls.is_empty());

        // Off: just the change, without holding anything up.
        let off = Slot(Mutex::new(None));
        off.around_microphone_change(|| assert!(off.0.try_lock().is_ok()));
    }

    #[test]
    fn an_old_worker_cannot_turn_off_a_new_standby() {
        let (slot, _) = running();
        slot.with_run(99, |_, _| panic!("another run"));
        slot.with_run(1, |c, host| c.disable(host));
        assert!(slot.0.lock().unwrap().is_none());
    }
}
