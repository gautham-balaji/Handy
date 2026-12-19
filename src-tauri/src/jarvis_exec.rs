//! handy-voice: runs a Jarvis voice command that `voice_rules::parse_command`
//! recognized: scroll, new tab, close tab, switch window, press a key, stop.
//! Design: `voice/docs/design/jarvis-commands.md`, sections 1.2, 3 and 5.
//!
//! Before any input, in order: the rate limit, every modifier key released
//! (the user's own toggle hotkey included), and no elevated target window.
//! The input then goes through the same Enigo and paste lock as a paste.
//! Every modifier a chord presses is released on every exit path (success,
//! error, panic, even a release that fails or panics), and keys Enigo still
//! reports as held afterwards are released too. v1 never holds a key.
//!
//! Wired into `deliver_capture` and the session worker only while the
//! backend setting `jarvis_enabled` is on ([`command_in`] is the gate).

use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use enigo::{Axis, Direction, Enigo, Key, Keyboard, Mouse};
use tauri::AppHandle;
use voice_rules::{parse_command, Action, CommandParse, Config, Control, KeyId, RateLimit};

/// What the pipeline does with an utterance that is a Jarvis command
/// (design note 1.3). Nothing of it is ever pasted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JarvisStep {
    /// Run the action on the paste thread.
    Run(Action),
    /// A wake phrase alone: arm the next utterance, with the arm beep.
    Arm,
    /// A few unmatched words after a wake phrase: the error beep.
    Swallow,
    /// "Jarvis, stop listening": the session ends; no arm, no beep.
    Nothing,
}

/// A recognized command and what goes with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct JarvisCommand {
    pub(crate) step: JarvisStep,
    /// A trailing "stop listening" (session only): end the session after.
    pub(crate) control: Option<Control>,
    /// `jarvis_arm_seconds` from the rules file, for [`JarvisStep::Arm`].
    pub(crate) arm_seconds: u32,
}

/// The gate: the Jarvis command in the raw transcript `raw`, or `None` for
/// normal dictation. With `enabled` false neither the rules file (`config`)
/// nor the parser is touched, so every capture takes the existing path.
/// `in_session` turns on the trailing "stop listening"; `armed` means a wake
/// phrase alone came just before.
pub(crate) fn command_in(
    enabled: bool,
    raw: &str,
    config: impl FnOnce() -> std::sync::Arc<Config>,
    in_session: bool,
    armed: bool,
) -> Option<JarvisCommand> {
    if !enabled {
        return None;
    }
    let base = config();
    let cfg = Config {
        enable_control: in_session,
        ..(*base).clone()
    };
    let out = parse_command(raw, &cfg, armed);
    let step = match out.parse {
        CommandParse::NotCommand => return None,
        CommandParse::Command(action) => JarvisStep::Run(action),
        // Task 15 choice (a): the session ends anyway, so do not arm.
        CommandParse::WakeOnly if out.control.is_some() => JarvisStep::Nothing,
        CommandParse::WakeOnly => JarvisStep::Arm,
        CommandParse::Unmatched => JarvisStep::Swallow,
    };
    Some(JarvisCommand {
        step,
        control: out.control,
        arm_seconds: cfg.jarvis_arm_seconds,
    })
}

/// What the executor needs from an input backend: Enigo in the app, a
/// recorder in tests.
pub(crate) trait Injector {
    fn key(&mut self, key: Key, dir: Direction) -> Result<(), String>;
    /// Mouse-wheel notches: more than 0 scrolls down, less than 0 up.
    fn scroll(&mut self, notches: i32) -> Result<(), String>;
    /// Keys the backend still holds down.
    fn held(&mut self) -> Vec<Key> {
        Vec::new()
    }
    fn pause(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// How long a chord's modifiers stay down after its key.
const CHORD_HOLD: Duration = Duration::from_millis(20);
/// Every modifier a chord can press; "Jarvis stop" releases them all.
const MODIFIERS: [Key; 4] = [Key::Control, Key::Shift, Key::Alt, Key::Meta];
/// How long to wait for the user to let go of modifier keys.
const MODIFIER_WAIT: Duration = Duration::from_millis(500);
const MODIFIER_POLL: Duration = Duration::from_millis(10);

/// The modifier of app shortcuts (new tab, close tab): Cmd on macOS.
#[cfg(target_os = "macos")]
const SHORTCUT: Key = Key::Meta;
#[cfg(not(target_os = "macos"))]
const SHORTCUT: Key = Key::Control;

/// The modifier of the window switcher: Cmd+Tab on macOS, Alt+Tab elsewhere.
#[cfg(target_os = "macos")]
const SWITCHER: Key = Key::Meta;
#[cfg(not(target_os = "macos"))]
const SWITCHER: Key = Key::Alt;

/// A letter key. On Windows it is the virtual key code (VK_A..VK_Z equal the
/// ASCII capitals), so the chord works with any keyboard layout, as the paste
/// shortcut does.
fn letter(c: char) -> Key {
    #[cfg(target_os = "windows")]
    {
        Key::Other(u32::from(c.to_ascii_uppercase()))
    }
    #[cfg(not(target_os = "windows"))]
    {
        Key::Unicode(c)
    }
}

/// The key "press <key>" sends.
fn key_for(id: KeyId) -> Key {
    match id {
        KeyId::Enter => Key::Return,
        KeyId::Escape => Key::Escape,
        KeyId::Tab => Key::Tab,
        KeyId::Space => Key::Space,
        KeyId::Backspace => Key::Backspace,
        KeyId::Delete => Key::Delete,
        KeyId::Up => Key::UpArrow,
        KeyId::Down => Key::DownArrow,
        KeyId::Left => Key::LeftArrow,
        KeyId::Right => Key::RightArrow,
        KeyId::Home => Key::Home,
        KeyId::End => Key::End,
        KeyId::PageUp => Key::PageUp,
        KeyId::PageDown => Key::PageDown,
    }
}

/// A short code for logs.
fn action_code(action: Action) -> &'static str {
    match action {
        Action::Scroll { .. } => "scroll",
        Action::NewTab => "new_tab",
        Action::CloseTab => "close_tab",
        Action::SwitchWindow => "switch_window",
        Action::Press(_) => "press",
        Action::Stop => "stop",
    }
}

/// Sends the input for `action`, then releases any key the backend still
/// holds. Pure sequencing: no checks, no locks.
pub(crate) fn perform(inj: &mut dyn Injector, action: Action) -> Result<(), String> {
    let result = match action {
        Action::Scroll { notches } => inj.scroll(notches),
        Action::NewTab => chord(inj, &[SHORTCUT], letter('t')),
        Action::CloseTab => chord(inj, &[SHORTCUT], letter('w')),
        Action::SwitchWindow => chord(inj, &[SWITCHER], Key::Tab),
        Action::Press(id) => inj.key(key_for(id), Direction::Click),
        Action::Stop => release_all(inj, &MODIFIERS),
    };
    release_leftovers(inj);
    result
}

/// Presses `modifiers`, clicks `key`, holds briefly, releases the modifiers.
fn chord(inj: &mut dyn Injector, modifiers: &[Key], key: Key) -> Result<(), String> {
    let mut held = HeldModifiers::new(inj);
    for &modifier in modifiers {
        held.press(modifier)?;
    }
    held.inj.key(key, Direction::Click)?;
    held.inj.pause(CHORD_HOLD);
    held.release()
}

/// Modifiers pressed for a chord. Dropping it releases them in reverse order
/// whatever happened: an error, a panic, or a release that fails or panics.
struct HeldModifiers<'a> {
    inj: &'a mut dyn Injector,
    held: Vec<Key>,
}

impl<'a> HeldModifiers<'a> {
    fn new(inj: &'a mut dyn Injector) -> Self {
        Self {
            inj,
            held: Vec::new(),
        }
    }

    fn press(&mut self, key: Key) -> Result<(), String> {
        // Recorded first: if the press half worked, releasing a key that is
        // already up does no harm.
        self.held.push(key);
        self.inj.key(key, Direction::Press)
    }

    /// Releases now and reports the first failure; every key is still tried.
    fn release(mut self) -> Result<(), String> {
        let mut first = Ok(());
        while let Some(key) = self.held.pop() {
            if let Err(e) = release_one(self.inj, key) {
                first = first.and(Err(e));
            }
        }
        first
    }
}

impl Drop for HeldModifiers<'_> {
    fn drop(&mut self) {
        while let Some(key) = self.held.pop() {
            let _ = release_one(self.inj, key);
        }
    }
}

/// Releases one key. A panicking backend counts as a failure, so the other
/// keys are still released, and a panic during unwinding cannot abort.
fn release_one(inj: &mut dyn Injector, key: Key) -> Result<(), String> {
    catch_unwind(AssertUnwindSafe(|| inj.key(key, Direction::Release)))
        .unwrap_or_else(|_| Err("the input backend panicked releasing a key".to_string()))
}

fn release_all(inj: &mut dyn Injector, keys: &[Key]) -> Result<(), String> {
    let mut first = Ok(());
    for &key in keys {
        if let Err(e) = release_one(inj, key) {
            first = first.and(Err(e));
        }
    }
    first
}

/// Releases keys the backend still reports as held after an action.
fn release_leftovers(inj: &mut dyn Injector) {
    let left = catch_unwind(AssertUnwindSafe(|| inj.held())).unwrap_or_default();
    if left.is_empty() {
        return;
    }
    log::warn!("jarvis reason=keys_left_held count={}", left.len());
    let _ = release_all(inj, &left);
}

/// Which count an action uses for the per-10-seconds limit: all scrolls share
/// one, every other command has its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bucket {
    Scroll,
    Command(Action),
}

fn bucket(action: Action) -> Bucket {
    match action {
        Action::Scroll { .. } => Bucket::Scroll,
        other => Bucket::Command(other),
    }
}

const MINUTE: Duration = Duration::from_secs(60);
const TEN_SECONDS: Duration = Duration::from_secs(10);

/// Decision 9: at most `per_minute` commands a minute, and per 10 seconds
/// `same_action_per_10s` of one command or `scroll_per_10s` scrolls. Stop is
/// never limited. Refused commands are not counted.
#[derive(Debug, Default)]
pub(crate) struct RateLimiter {
    recent: VecDeque<(Instant, Bucket)>,
}

impl RateLimiter {
    pub(crate) const fn new() -> Self {
        Self {
            recent: VecDeque::new(),
        }
    }

    /// Whether `action` may run at `now`; if it may, it is counted.
    pub(crate) fn allow(&mut self, action: Action, now: Instant, limits: &RateLimit) -> bool {
        if action == Action::Stop {
            return true;
        }
        while let Some(&(at, _)) = self.recent.front() {
            if now.saturating_duration_since(at) < MINUTE {
                break;
            }
            self.recent.pop_front();
        }
        if self.recent.len() >= limits.per_minute as usize {
            return false;
        }
        let bucket = bucket(action);
        let limit = match bucket {
            Bucket::Scroll => limits.scroll_per_10s,
            Bucket::Command(_) => limits.same_action_per_10s,
        };
        let same = self
            .recent
            .iter()
            .filter(|(at, b)| *b == bucket && now.saturating_duration_since(*at) < TEN_SECONDS)
            .count();
        if same >= limit as usize {
            return false;
        }
        self.recent.push_back((now, bucket));
        true
    }

    /// Forgets every count, for the end of a session.
    pub(crate) fn clear(&mut self) {
        self.recent.clear();
    }
}

/// Decision 1: after a wake phrase alone, the next utterance is a command
/// without one if it starts within `jarvis_arm_seconds`. One utterance uses
/// the arm, whatever it turns out to be. Pure: every call takes the time.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ArmDeadline {
    until: Option<Instant>,
}

impl ArmDeadline {
    pub(crate) const fn new() -> Self {
        Self { until: None }
    }

    /// Arms from `at` for `seconds`: in a session `at` is when the wake
    /// phrase's speech ended; with the hotkey, when the arm beep played.
    /// Arming again replaces the deadline.
    pub(crate) fn arm(&mut self, at: Instant, seconds: u32) {
        self.until = at.checked_add(Duration::from_secs(seconds.into()));
    }

    /// Whether an utterance whose speech (or recording) starts at `start` is
    /// armed. Uses the arm up either way.
    pub(crate) fn take(&mut self, start: Instant) -> bool {
        self.until.take().is_some_and(|until| start <= until)
    }

    /// Drops the arm ("Jarvis stop", end of session).
    pub(crate) fn clear(&mut self) {
        self.until = None;
    }
}

/// Polls `any_down` until it reports no key down, sleeping `step` between
/// polls, for at most `timeout`. `true` when the keys were released.
fn wait_until_released(
    mut any_down: impl FnMut() -> bool,
    mut sleep: impl FnMut(Duration),
    timeout: Duration,
    step: Duration,
) -> bool {
    let mut waited = Duration::ZERO;
    loop {
        if !any_down() {
            return true;
        }
        if waited >= timeout {
            return false;
        }
        sleep(step);
        waited += step;
    }
}

/// Whether Ctrl, Shift, Alt or a Windows key is physically down, read with
/// `GetAsyncKeyState`. Always `false` on other platforms.
fn modifiers_down() -> bool {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            GetAsyncKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
        };
        [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN]
            .iter()
            // SAFETY: GetAsyncKeyState only reads the key state; the high bit
            // (a negative value) means the key is down.
            .any(|vk| unsafe { GetAsyncKeyState(i32::from(vk.0)) } < 0)
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Why an action was not run. Codes only: safe to log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockReason {
    RateLimited,
    ModifiersHeld,
    Elevated,
    /// Said in standby, and not in the standby safe set.
    NotAllowed,
}

impl BlockReason {
    pub(crate) fn code(self) -> &'static str {
        match self {
            BlockReason::RateLimited => "rate_limited",
            BlockReason::ModifiersHeld => "modifiers_held",
            BlockReason::Elevated => "elevated",
            BlockReason::NotAllowed => "not_allowed",
        }
    }
}

/// The system state the checks read; faked in tests.
trait Checks {
    /// Waits briefly for every modifier key to be released.
    fn modifiers_released(&mut self) -> bool;
    /// Whether the focused window drops our keystrokes.
    fn foreground_elevated(&mut self) -> bool;
    /// Whether the window under the mouse pointer drops our wheel events.
    fn cursor_window_elevated(&mut self) -> bool;
}

struct SystemChecks;

impl Checks for SystemChecks {
    fn modifiers_released(&mut self) -> bool {
        wait_until_released(
            modifiers_down,
            std::thread::sleep,
            MODIFIER_WAIT,
            MODIFIER_POLL,
        )
    }

    fn foreground_elevated(&mut self) -> bool {
        crate::utils::foreground_window_is_elevated()
    }

    fn cursor_window_elevated(&mut self) -> bool {
        crate::utils::window_under_cursor_is_elevated()
    }
}

/// The checks before an action, in order: rate limit, modifiers released,
/// target not elevated (the wheel goes to the window under the pointer, keys
/// to the focused one). Stop skips them all: it only releases keys.
fn preflight(
    action: Action,
    checks: &mut dyn Checks,
    limiter: &mut RateLimiter,
    limits: &RateLimit,
    now: Instant,
) -> Result<(), BlockReason> {
    if action == Action::Stop {
        return Ok(());
    }
    if !limiter.allow(action, now, limits) {
        return Err(BlockReason::RateLimited);
    }
    if !checks.modifiers_released() {
        return Err(BlockReason::ModifiersHeld);
    }
    let elevated = match action {
        Action::Scroll { .. } => checks.cursor_window_elevated(),
        _ => checks.foreground_elevated(),
    };
    if elevated {
        return Err(BlockReason::Elevated);
    }
    Ok(())
}

/// Who asked for an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// A dictation or a session.
    Dictation,
    /// Standby, where nobody is dictating (standby note 6.3).
    Standby,
}

impl Origin {
    /// A command from standby is counted apart: the end of a session, which
    /// resets the other counts, must not free it.
    fn limiter(self) -> &'static Mutex<RateLimiter> {
        match self {
            Origin::Dictation => &LIMITER,
            Origin::Standby => &STANDBY_LIMITER,
        }
    }

    fn error_beep(self) -> Beep {
        match self {
            Origin::Dictation => Beep::Error,
            Origin::Standby => Beep::StandbyError,
        }
    }

    /// [`preflight`], after the standby safe set for a command from standby.
    fn preflight(
        self,
        action: Action,
        checks: &mut dyn Checks,
        limiter: &mut RateLimiter,
        config: &Config,
        now: Instant,
    ) -> Result<(), BlockReason> {
        if self == Origin::Standby && !crate::standby::allowed_in_standby(action, config) {
            return Err(BlockReason::NotAllowed);
        }
        preflight(action, checks, limiter, &config.jarvis_rate_limit, now)
    }
}

/// What [`run`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ActionOutcome {
    Done,
    Blocked(BlockReason),
    Failed(String),
}

static LIMITER: Mutex<RateLimiter> = Mutex::new(RateLimiter::new());
/// The counts of commands run from standby. Never reset.
static STANDBY_LIMITER: Mutex<RateLimiter> = Mutex::new(RateLimiter::new());

/// Forgets the command counts, when a session ends (section 5.5).
pub(crate) fn reset_rate_limit() {
    LIMITER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
}

/// The single-hotkey arm (section 2.1): set when a wake phrase alone is
/// heard, used by the next recording that starts in time.
static RECORDING_ARM: Mutex<ArmDeadline> = Mutex::new(ArmDeadline::new());

/// Arms the next recording for `seconds` from now (the arm beep).
pub(crate) fn arm_next_recording(seconds: u32) {
    RECORDING_ARM
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .arm(Instant::now(), seconds);
}

/// Whether a recording started at `start` is armed; uses the arm up.
pub(crate) fn take_recording_arm(start: Instant) -> bool {
    RECORDING_ARM
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take(start)
}

/// Section 3.3: handy-keys does not filter injected input, so Handy's own
/// hotkeys see the keys Jarvis sends (an injected Escape would cancel a live
/// session). Until this time, in ms on [`guard_clock_ms`], the shortcut
/// handler ignores hotkey presses; 0 means not at all.
static IGNORE_HOTKEYS_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
/// The longest the hotkey guard can stay open, whatever a caller asks.
pub(crate) const HOTKEY_GUARD_MAX: Duration = Duration::from_secs(2);
/// How long the guard stays open after the last injected key, for the
/// keyboard hook to deliver it.
const HOTKEY_GUARD_TAIL: Duration = Duration::from_millis(150);

/// A monotonic clock for the hotkey guard, in ms since its first use.
pub(crate) fn guard_clock_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let elapsed = START.get_or_init(Instant::now).elapsed();
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

pub(crate) fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// The guard's end for a window of `duration` from `now_ms`, never more than
/// [`HOTKEY_GUARD_MAX`] away.
fn guard_until(now_ms: u64, duration: Duration) -> u64 {
    now_ms.saturating_add(duration_ms(duration.min(HOTKEY_GUARD_MAX)))
}

/// Ignores Handy's hotkey presses from now for `duration` (capped), replacing
/// any earlier window.
fn ignore_hotkeys_for(duration: Duration) {
    let until = guard_until(guard_clock_ms(), duration);
    IGNORE_HOTKEYS_UNTIL_MS.store(until, Ordering::SeqCst);
}

/// Until when hotkey presses are ignored (see [`IGNORE_HOTKEYS_UNTIL_MS`]).
pub(crate) fn ignore_hotkeys_until_ms() -> u64 {
    IGNORE_HOTKEYS_UNTIL_MS.load(Ordering::SeqCst)
}

/// Runs `action`: the checks, then the input under the paste lock. Plays the
/// error beep when the action is blocked or fails. Call from a worker
/// thread, never the main thread.
pub(crate) fn run(app: &AppHandle, action: Action) -> ActionOutcome {
    run_for(Origin::Dictation, app, action)
}

/// [`run`] for a command heard in standby: only one in the standby safe set,
/// with the standby error tone.
pub(crate) fn run_from_standby(app: &AppHandle, action: Action) -> ActionOutcome {
    run_for(Origin::Standby, app, action)
}

/// A command standby heard and will not run: the code and the error tone.
pub(crate) fn refuse_in_standby(code: &'static str) {
    log::debug!("jarvis blocked reason={code}");
    system_beep(Beep::StandbyError);
}

fn run_for(origin: Origin, app: &AppHandle, action: Action) -> ActionOutcome {
    let config = crate::voice_rules_file::config(app);
    let checked = {
        let mut limiter = origin
            .limiter()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        origin.preflight(
            action,
            &mut SystemChecks,
            &mut limiter,
            &config,
            Instant::now(),
        )
    };
    if let Err(reason) = checked {
        log::debug!(
            "jarvis action={} blocked reason={}",
            action_code(action),
            reason.code()
        );
        system_beep(origin.error_beep());
        return ActionOutcome::Blocked(reason);
    }
    let result = crate::clipboard::with_input(app, move |enigo| {
        // Opened under the paste lock, right before the first key, and cut
        // to a short tail after the last; the cap closes it even on a panic.
        ignore_hotkeys_for(HOTKEY_GUARD_MAX);
        let result = perform(&mut EnigoInjector(enigo), action);
        ignore_hotkeys_for(HOTKEY_GUARD_TAIL);
        result
    });
    match result {
        Ok(()) => {
            log::debug!("jarvis action={} result=done", action_code(action));
            ActionOutcome::Done
        }
        Err(e) => {
            log::warn!("jarvis action={} result=failed: {e}", action_code(action));
            system_beep(origin.error_beep());
            ActionOutcome::Failed(e)
        }
    }
}

/// The real backend: the shared Enigo (`SendInput` on Windows).
struct EnigoInjector<'a>(&'a mut Enigo);

impl Injector for EnigoInjector<'_> {
    fn key(&mut self, key: Key, dir: Direction) -> Result<(), String> {
        self.0
            .key(key, dir)
            .map_err(|e| format!("Failed to send a key: {e}"))
    }

    fn scroll(&mut self, notches: i32) -> Result<(), String> {
        self.0
            .scroll(notches, Axis::Vertical)
            .map_err(|e| format!("Failed to scroll: {e}"))
    }

    fn held(&mut self) -> Vec<Key> {
        self.0.held().0
    }
}

/// The beeps Jarvis plays (decision 4): no new asset, and played even when
/// Handy's audio feedback is off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Beep {
    /// The "Critical Stop" system sound: swallowed, blocked, rate-limited or
    /// cancelled.
    Error,
    /// A short tone: a wake phrase alone armed the next utterance.
    Armed,
    /// The "Asterisk" system sound: a destructive action waits for
    /// confirmation (v1.2).
    #[allow(dead_code)] // the v1.2 confirmation; not used in v1
    Confirm,
    /// A rising chirp: standby listens (again).
    StandbyOn,
    /// A falling chirp: standby stopped listening.
    StandbyOff,
    /// A low tone: standby heard a command it cannot or may not run.
    StandbyError,
}

/// The arm tone. Some sound schemes give "Default Beep" no sound, so the arm
/// beep is a tone instead, whatever the scheme says.
const ARM_TONE_HZ: u32 = 880;
const ARM_TONE_MS: u32 = 250; // 90 ms was inaudible: a waking audio device clips the start

/// The standby tones (standby note 1.5), each at least 200 ms in all for the
/// same reason.
const CHIRP_LOW_HZ: u32 = 523;
const CHIRP_HIGH_HZ: u32 = 784;
const CHIRP_PART_MS: u32 = 150;
const STANDBY_ERROR_HZ: u32 = 330;
const STANDBY_ERROR_MS: u32 = 400;

/// What a `Beep` sounds like.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BeepSound {
    /// A system sound through `MessageBeep`, as the user's sound scheme sets it.
    CriticalStop,
    Asterisk,
    /// A tone through Win32 `Beep`, which does not depend on the sound scheme.
    Tone {
        hz: u32,
        ms: u32,
    },
    /// Two such tones in a row, each `part_ms` long.
    Chirp {
        hz: [u32; 2],
        part_ms: u32,
    },
}

fn beep_sound(kind: Beep) -> BeepSound {
    match kind {
        Beep::Error => BeepSound::CriticalStop,
        Beep::Armed => BeepSound::Tone {
            hz: ARM_TONE_HZ,
            ms: ARM_TONE_MS,
        },
        Beep::Confirm => BeepSound::Asterisk,
        Beep::StandbyOn => BeepSound::Chirp {
            hz: [CHIRP_LOW_HZ, CHIRP_HIGH_HZ],
            part_ms: CHIRP_PART_MS,
        },
        Beep::StandbyOff => BeepSound::Chirp {
            hz: [CHIRP_HIGH_HZ, CHIRP_LOW_HZ],
            part_ms: CHIRP_PART_MS,
        },
        Beep::StandbyError => BeepSound::Tone {
            hz: STANDBY_ERROR_HZ,
            ms: STANDBY_ERROR_MS,
        },
    }
}

/// Plays `kind` and returns at once. The system sounds are silent with the
/// "No sounds" scheme; the tone plays on the default output device, so it is
/// silent while that device is muted. Silent on other platforms.
pub(crate) fn system_beep(kind: Beep) {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::System::Diagnostics::Debug::MessageBeep;
        use windows::Win32::UI::WindowsAndMessaging::{MB_ICONASTERISK, MB_ICONHAND};
        let style = match beep_sound(kind) {
            BeepSound::CriticalStop => MB_ICONHAND,
            BeepSound::Asterisk => MB_ICONASTERISK,
            BeepSound::Tone { hz, ms } => return play_tones(vec![hz], ms),
            BeepSound::Chirp { hz, part_ms } => return play_tones(hz.to_vec(), part_ms),
        };
        // SAFETY: MessageBeep only queues a system sound and returns.
        if let Err(e) = unsafe { MessageBeep(style) } {
            log::debug!("MessageBeep failed: {e}");
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = beep_sound(kind);
    }
}

/// Plays tones of `ms` each, one after the other. Win32 `Beep` blocks for the
/// tone's length, so they get their own short thread instead of holding up
/// the caller.
#[cfg(target_os = "windows")]
fn play_tones(hz: Vec<u32>, ms: u32) {
    use windows::Win32::System::Diagnostics::Debug::Beep as Tone;
    let spawned = std::thread::Builder::new()
        .name("jarvis-beep".into())
        .spawn(move || {
            for hz in hz {
                // SAFETY: Beep takes two integers and returns.
                if let Err(e) = unsafe { Tone(hz, ms) } {
                    log::debug!("Beep failed: {e}");
                }
            }
        });
    if let Err(e) = spawned {
        log::debug!("beep thread failed to start: {e}");
    }
}

// Every test uses `RecordingInjector` or fakes: none sends real input.
#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Event {
        Key(Key, Direction),
        Scroll(i32),
        Pause(Duration),
    }

    /// Records every call; can fail or panic on the n-th call. `down` models
    /// which keys a real keyboard would now hold.
    #[derive(Default)]
    struct RecordingInjector {
        events: Vec<Event>,
        down: Vec<Key>,
        calls: usize,
        fail_on: Option<usize>,
        panic_on: Option<usize>,
        /// Returned once by `held()`, like keys Enigo still reports.
        leftover: Vec<Key>,
    }

    impl RecordingInjector {
        fn failing_on(n: usize) -> Self {
            Self {
                fail_on: Some(n),
                ..Self::default()
            }
        }

        fn panicking_on(n: usize) -> Self {
            Self {
                panic_on: Some(n),
                ..Self::default()
            }
        }
    }

    impl Injector for RecordingInjector {
        fn key(&mut self, key: Key, dir: Direction) -> Result<(), String> {
            let n = self.calls;
            self.calls += 1;
            self.events.push(Event::Key(key, dir));
            if self.panic_on == Some(n) {
                panic!("test panic in the input backend");
            }
            if self.fail_on == Some(n) {
                return Err("test failure".to_string());
            }
            match dir {
                Direction::Press => {
                    if !self.down.contains(&key) {
                        self.down.push(key);
                    }
                }
                Direction::Release => self.down.retain(|k| *k != key),
                Direction::Click => {}
            }
            Ok(())
        }

        fn scroll(&mut self, notches: i32) -> Result<(), String> {
            self.calls += 1;
            self.events.push(Event::Scroll(notches));
            Ok(())
        }

        fn held(&mut self) -> Vec<Key> {
            std::mem::take(&mut self.leftover)
        }

        fn pause(&mut self, duration: Duration) {
            self.events.push(Event::Pause(duration));
        }
    }

    use Direction::{Click, Press, Release};

    fn k(key: Key, dir: Direction) -> Event {
        Event::Key(key, dir)
    }

    fn chord_events(modifier: Key, key: Key) -> Vec<Event> {
        vec![
            k(modifier, Press),
            k(key, Click),
            Event::Pause(CHORD_HOLD),
            k(modifier, Release),
        ]
    }

    fn performed(action: Action) -> RecordingInjector {
        let mut rec = RecordingInjector::default();
        perform(&mut rec, action).unwrap();
        rec
    }

    #[test]
    fn chords_press_click_and_release() {
        assert_eq!(
            performed(Action::NewTab).events,
            chord_events(SHORTCUT, letter('t'))
        );
        assert_eq!(
            performed(Action::CloseTab).events,
            chord_events(SHORTCUT, letter('w'))
        );
        assert_eq!(
            performed(Action::SwitchWindow).events,
            chord_events(SWITCHER, Key::Tab)
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_chords_use_layout_independent_keys() {
        assert_eq!(SHORTCUT, Key::Control);
        assert_eq!(SWITCHER, Key::Alt);
        assert_eq!(letter('t'), Key::Other(0x54)); // VK_T
        assert_eq!(letter('w'), Key::Other(0x57)); // VK_W
    }

    #[test]
    fn scroll_signs_follow_the_parse() {
        let cfg = voice_rules::Config::default();
        for (input, notches) in [
            ("Jarvis scroll down", 5),
            ("Jarvis scroll up", -5),
            ("Jarvis scroll down a little", 2),
            ("Jarvis scroll up a lot", -15),
        ] {
            let voice_rules::CommandParse::Command(action) =
                voice_rules::parse_command(input, &cfg, false).parse
            else {
                panic!("not a command: {input}");
            };
            assert_eq!(performed(action).events, vec![Event::Scroll(notches)]);
        }
    }

    #[test]
    fn press_maps_every_key_to_one_click() {
        let mut keys = Vec::new();
        for id in KeyId::ALL {
            let rec = performed(Action::Press(id));
            assert_eq!(rec.events, vec![k(key_for(id), Click)], "{id:?}");
            keys.push(key_for(id));
        }
        assert_eq!(key_for(KeyId::Enter), Key::Return);
        assert_eq!(key_for(KeyId::Escape), Key::Escape);
        assert_eq!(key_for(KeyId::PageDown), Key::PageDown);
        assert_eq!(key_for(KeyId::Up), Key::UpArrow);
        for (i, key) in keys.iter().enumerate() {
            assert!(!keys[i + 1..].contains(key), "two key names share {key:?}");
        }
        assert!(keys.iter().all(|key| !MODIFIERS.contains(key)));
    }

    #[test]
    fn no_action_leaves_a_key_down() {
        let mut actions = vec![
            Action::Scroll { notches: 5 },
            Action::NewTab,
            Action::CloseTab,
            Action::SwitchWindow,
            Action::Stop,
        ];
        actions.extend(KeyId::ALL.map(Action::Press));
        for action in actions {
            assert!(performed(action).down.is_empty(), "{action:?}");
        }
    }

    #[test]
    fn modifier_released_when_the_key_fails() {
        // Calls: 0 Ctrl down, 1 T click (fails), 2 Ctrl up.
        let mut rec = RecordingInjector::failing_on(1);
        assert!(perform(&mut rec, Action::NewTab).is_err());
        assert_eq!(rec.events.last(), Some(&k(SHORTCUT, Release)));
        assert!(rec.down.is_empty());
    }

    #[test]
    fn modifier_released_when_its_press_fails() {
        let mut rec = RecordingInjector::failing_on(0);
        assert!(perform(&mut rec, Action::SwitchWindow).is_err());
        assert_eq!(rec.events, vec![k(SWITCHER, Press), k(SWITCHER, Release)]);
    }

    #[test]
    fn modifier_released_when_the_backend_panics() {
        let mut rec = RecordingInjector::panicking_on(1);
        let result = catch_unwind(AssertUnwindSafe(|| perform(&mut rec, Action::CloseTab)));
        assert!(result.is_err());
        assert_eq!(rec.events.last(), Some(&k(SHORTCUT, Release)));
        assert!(rec.down.is_empty());
    }

    #[test]
    fn a_failing_or_panicking_release_does_not_stop_the_others() {
        for mut rec in [
            RecordingInjector::failing_on(2),
            RecordingInjector::panicking_on(2),
        ] {
            {
                let mut held = HeldModifiers::new(&mut rec);
                held.press(Key::Control).unwrap();
                held.press(Key::Shift).unwrap();
                // Dropped here: Shift's release (call 2) fails or panics.
            }
            assert_eq!(
                rec.events[2..],
                [k(Key::Shift, Release), k(Key::Control, Release)]
            );
            assert_eq!(rec.down, vec![Key::Shift]);
        }
        // The explicit release reports the failure after trying every key.
        let mut rec = RecordingInjector::failing_on(2);
        let mut held = HeldModifiers::new(&mut rec);
        held.press(Key::Control).unwrap();
        held.press(Key::Alt).unwrap();
        assert!(held.release().is_err());
        assert_eq!(rec.events.last(), Some(&k(Key::Control, Release)));
    }

    #[test]
    fn stop_releases_every_modifier() {
        let rec = performed(Action::Stop);
        assert_eq!(rec.events, MODIFIERS.map(|m| k(m, Release)).to_vec());
        // Even when one release fails, the rest are sent.
        let mut rec = RecordingInjector::failing_on(0);
        assert!(perform(&mut rec, Action::Stop).is_err());
        assert_eq!(rec.events.len(), MODIFIERS.len());
    }

    #[test]
    fn keys_still_held_afterwards_are_released() {
        let mut rec = RecordingInjector {
            leftover: vec![Key::Shift],
            ..RecordingInjector::default()
        };
        perform(&mut rec, Action::Press(KeyId::Enter)).unwrap();
        assert_eq!(
            rec.events,
            vec![k(Key::Return, Click), k(Key::Shift, Release)]
        );
    }

    fn limits() -> RateLimit {
        voice_rules::Config::default().jarvis_rate_limit
    }

    #[test]
    fn rate_limit_same_command() {
        let (mut rl, t0, l) = (RateLimiter::new(), Instant::now(), limits());
        for i in 0..6 {
            assert!(rl.allow(Action::NewTab, t0 + Duration::from_secs(i), &l));
        }
        assert!(!rl.allow(Action::NewTab, t0 + Duration::from_secs(6), &l));
        // Other commands have their own count.
        assert!(rl.allow(Action::CloseTab, t0 + Duration::from_secs(6), &l));
        assert!(rl.allow(Action::Press(KeyId::Enter), t0 + Duration::from_secs(6), &l));
        // Allowed again once the first ones are 10 seconds old.
        assert!(rl.allow(Action::NewTab, t0 + Duration::from_secs(10), &l));
    }

    #[test]
    fn rate_limit_scrolls_share_a_bigger_count() {
        let (mut rl, t0, l) = (RateLimiter::new(), Instant::now(), limits());
        for i in 0..10 {
            let notches = if i % 2 == 0 { 5 } else { -15 };
            assert!(rl.allow(Action::Scroll { notches }, t0, &l), "scroll {i}");
        }
        assert!(!rl.allow(Action::Scroll { notches: 2 }, t0, &l));
        assert!(rl.allow(Action::NewTab, t0, &l));
    }

    #[test]
    fn rate_limit_per_minute_and_stop() {
        let (mut rl, t0, l) = (RateLimiter::new(), Instant::now(), limits());
        let mut at = t0;
        for i in 0..30 {
            // Spread out so no 10-second limit applies.
            assert!(rl.allow(Action::Press(KeyId::Down), at, &l), "command {i}");
            at += Duration::from_millis(1900);
        }
        assert!(!rl.allow(Action::Scroll { notches: 5 }, at, &l));
        // Stop is never limited, and not counted.
        for _ in 0..50 {
            assert!(rl.allow(Action::Stop, at, &l));
        }
        // A minute after the first command, one slot is free again.
        assert!(rl.allow(Action::Scroll { notches: 5 }, t0 + MINUTE, &l));
        assert!(!rl.allow(Action::Scroll { notches: 5 }, t0 + MINUTE, &l));
        rl.clear();
        assert!(rl.allow(Action::Scroll { notches: 5 }, t0 + MINUTE, &l));
    }

    #[test]
    fn arm_deadline() {
        let t0 = Instant::now();
        let secs = |s: u64| t0 + Duration::from_secs(s);
        let mut arm = ArmDeadline::default();
        assert!(!arm.take(t0));
        arm.arm(t0, 4);
        assert!(arm.take(secs(4)));
        // Used up by one utterance.
        assert!(!arm.take(secs(4)));
        arm.arm(t0, 4);
        assert!(!arm.take(secs(5)));
        assert!(!arm.take(secs(1)), "an expired arm is gone");
        // Arming again replaces the deadline.
        arm.arm(t0, 4);
        arm.arm(secs(3), 4);
        assert!(arm.take(secs(7)));
        arm.arm(t0, 4);
        arm.clear();
        assert!(!arm.take(t0));
        arm.arm(t0, 0);
        assert!(arm.take(t0));
    }

    #[test]
    fn waits_for_modifiers_then_gives_up() {
        let step = Duration::from_millis(10);
        let timeout = Duration::from_millis(500);
        // Already released: no sleep at all.
        let mut slept = Vec::new();
        assert!(wait_until_released(
            || false,
            |d| slept.push(d),
            timeout,
            step
        ));
        assert!(slept.is_empty());
        // Released after three polls.
        let mut polls = 0;
        let mut slept = Vec::new();
        let down = || {
            polls += 1;
            polls <= 3
        };
        assert!(wait_until_released(down, |d| slept.push(d), timeout, step));
        assert_eq!(slept.len(), 3);
        // Never released: refuses after the timeout, with bounded polling.
        let mut slept = Vec::new();
        assert!(!wait_until_released(
            || true,
            |d| slept.push(d),
            timeout,
            step
        ));
        assert_eq!(slept.iter().sum::<Duration>(), timeout);
    }

    #[derive(Default)]
    struct FakeChecks {
        modifiers_down: bool,
        foreground_elevated: bool,
        cursor_elevated: bool,
        asked: Vec<&'static str>,
    }

    impl Checks for FakeChecks {
        fn modifiers_released(&mut self) -> bool {
            self.asked.push("modifiers");
            !self.modifiers_down
        }

        fn foreground_elevated(&mut self) -> bool {
            self.asked.push("foreground");
            self.foreground_elevated
        }

        fn cursor_window_elevated(&mut self) -> bool {
            self.asked.push("cursor");
            self.cursor_elevated
        }
    }

    fn check(action: Action, checks: &mut FakeChecks) -> Result<(), BlockReason> {
        preflight(
            action,
            checks,
            &mut RateLimiter::new(),
            &limits(),
            Instant::now(),
        )
    }

    #[test]
    fn elevated_targets_are_refused() {
        let mut fg = FakeChecks {
            foreground_elevated: true,
            ..FakeChecks::default()
        };
        for action in [
            Action::NewTab,
            Action::CloseTab,
            Action::SwitchWindow,
            Action::Press(KeyId::Enter),
        ] {
            assert_eq!(check(action, &mut fg), Err(BlockReason::Elevated));
        }
        // The wheel goes to the window under the pointer, not the focused one.
        assert_eq!(check(Action::Scroll { notches: 5 }, &mut fg), Ok(()));
        let mut cursor = FakeChecks {
            cursor_elevated: true,
            ..FakeChecks::default()
        };
        assert_eq!(
            check(Action::Scroll { notches: -5 }, &mut cursor),
            Err(BlockReason::Elevated)
        );
        assert_eq!(check(Action::NewTab, &mut cursor), Ok(()));
    }

    #[test]
    fn held_modifiers_refuse_every_action_but_stop() {
        let mut c = FakeChecks {
            modifiers_down: true,
            ..FakeChecks::default()
        };
        for action in [
            Action::Scroll { notches: 5 },
            Action::NewTab,
            Action::Press(KeyId::Enter),
        ] {
            assert_eq!(check(action, &mut c), Err(BlockReason::ModifiersHeld));
        }
        assert_eq!(check(Action::Stop, &mut c), Ok(()));
    }

    #[test]
    fn preflight_order_and_stop() {
        // Stop asks nothing and is never limited.
        let mut c = FakeChecks {
            modifiers_down: true,
            foreground_elevated: true,
            cursor_elevated: true,
            ..FakeChecks::default()
        };
        assert_eq!(check(Action::Stop, &mut c), Ok(()));
        assert!(c.asked.is_empty());
        // A rate-limited command reads no system state.
        let (mut rl, now, l) = (RateLimiter::new(), Instant::now(), limits());
        for _ in 0..6 {
            assert!(rl.allow(Action::NewTab, now, &l));
        }
        let mut c = FakeChecks::default();
        let blocked = preflight(Action::NewTab, &mut c, &mut rl, &l, now);
        assert_eq!(blocked, Err(BlockReason::RateLimited));
        assert!(c.asked.is_empty());
        // Otherwise: modifiers first, then the one target that matters.
        let mut c = FakeChecks::default();
        assert_eq!(check(Action::Press(KeyId::Tab), &mut c), Ok(()));
        assert_eq!(c.asked, ["modifiers", "foreground"]);
        let mut c = FakeChecks::default();
        assert_eq!(check(Action::Scroll { notches: 5 }, &mut c), Ok(()));
        assert_eq!(c.asked, ["modifiers", "cursor"]);
    }

    #[test]
    fn a_parsed_command_sends_only_its_own_input() {
        // Nothing is pasted for a command: no Ctrl+V, no typed text.
        let cfg = || std::sync::Arc::new(Config::default());
        for text in [
            "Jarvis new tab",
            "Jarvis close tab",
            "Jarvis switch window",
            "Jarvis press enter",
            "Jarvis scroll down",
            "Jarvis stop",
        ] {
            let command = command_in(true, text, cfg, false, false).unwrap();
            let JarvisStep::Run(action) = command.step else {
                panic!("not an action: {text}");
            };
            let rec = performed(action);
            for event in &rec.events {
                if let Event::Key(key, _) = event {
                    assert!(!matches!(key, Key::Unicode(_)), "{text}: typed text");
                    assert_ne!(*key, letter('v'), "{text}: a paste");
                }
            }
            assert!(rec.down.is_empty(), "{text}");
        }
    }

    #[test]
    fn hotkey_guard_window_is_capped() {
        assert_eq!(guard_until(1000, Duration::from_millis(150)), 1150);
        assert_eq!(guard_until(1000, Duration::from_secs(3600)), 3000);
        assert_eq!(guard_until(u64::MAX - 5, HOTKEY_GUARD_MAX), u64::MAX);
        assert!(HOTKEY_GUARD_TAIL < HOTKEY_GUARD_MAX);
        // The real setter honours the cap too. No other test, and nothing at
        // runtime yet, touches the guard; it is closed again afterwards.
        ignore_hotkeys_for(Duration::from_secs(3600));
        let left = ignore_hotkeys_until_ms().saturating_sub(guard_clock_ms());
        assert!(left <= duration_ms(HOTKEY_GUARD_MAX), "{left} ms");
        IGNORE_HOTKEYS_UNTIL_MS.store(0, Ordering::SeqCst);
    }

    #[test]
    fn codes_are_stable() {
        assert_eq!(BlockReason::RateLimited.code(), "rate_limited");
        assert_eq!(BlockReason::ModifiersHeld.code(), "modifiers_held");
        assert_eq!(BlockReason::Elevated.code(), "elevated");
        assert_eq!(action_code(Action::Press(KeyId::Enter)), "press");
        assert_eq!(action_code(Action::Scroll { notches: -2 }), "scroll");
    }

    // Commands from standby.

    #[test]
    fn standby_runs_only_its_safe_set() {
        let config = Config::default();
        let now = Instant::now();
        let check = |origin: Origin, action, c: &mut FakeChecks| {
            origin.preflight(action, c, &mut RateLimiter::new(), &config, now)
        };
        for action in [
            Action::NewTab,
            Action::CloseTab,
            Action::Press(KeyId::Enter),
            Action::Press(KeyId::Escape),
            Action::Press(KeyId::Backspace),
        ] {
            let mut c = FakeChecks::default();
            assert_eq!(
                check(Origin::Standby, action, &mut c),
                Err(BlockReason::NotAllowed)
            );
            assert!(c.asked.is_empty(), "refused before anything else");
            assert_eq!(check(Origin::Dictation, action, &mut c), Ok(()));
        }
        for action in [
            Action::Scroll { notches: 5 },
            Action::SwitchWindow,
            Action::Press(KeyId::PageDown),
            Action::Stop,
        ] {
            assert_eq!(
                check(Origin::Standby, action, &mut FakeChecks::default()),
                Ok(())
            );
        }
        // The other checks still apply to what is allowed.
        let mut elevated = FakeChecks {
            foreground_elevated: true,
            ..FakeChecks::default()
        };
        assert_eq!(
            check(Origin::Standby, Action::SwitchWindow, &mut elevated),
            Err(BlockReason::Elevated)
        );
        assert_eq!(BlockReason::NotAllowed.code(), "not_allowed");
    }

    #[test]
    fn the_end_of_a_session_does_not_free_standby_commands() {
        let limits = limits();
        let now = Instant::now();
        let standby = || {
            let mut limiter = Origin::Standby.limiter().lock().unwrap();
            limiter.allow(Action::SwitchWindow, now, &limits)
        };
        // No other test touches these counts.
        while standby() {}
        reset_rate_limit();
        assert!(!standby());
    }

    #[test]
    fn every_standby_tone_is_long_enough_to_hear() {
        let length = |beep| match beep_sound(beep) {
            BeepSound::Tone { ms, .. } => ms,
            BeepSound::Chirp { hz, part_ms } => part_ms * hz.len() as u32,
            sound => panic!("depends on the sound scheme: {sound:?}"),
        };
        for beep in [
            Beep::Armed,
            Beep::StandbyOn,
            Beep::StandbyOff,
            Beep::StandbyError,
        ] {
            assert!(length(beep) >= 200, "{beep:?}");
        }
        let chirp = |beep| match beep_sound(beep) {
            BeepSound::Chirp { hz, .. } => hz,
            sound => panic!("not a chirp: {sound:?}"),
        };
        assert_eq!(chirp(Beep::StandbyOn), [523, 784], "rising");
        assert_eq!(chirp(Beep::StandbyOff), [784, 523], "falling");
        assert_eq!(Origin::Standby.error_beep(), Beep::StandbyError);
        assert_eq!(Origin::Dictation.error_beep(), Beep::Error);
    }

    /// The arm beep is a short tone, not "Default Beep", which some sound
    /// schemes leave silent. The error beep stays "Critical Stop". Pure: no
    /// sound is played.
    #[test]
    fn arm_beep_is_a_tone_whatever_the_sound_scheme() {
        let BeepSound::Tone { hz, ms } = beep_sound(Beep::Armed) else {
            panic!("the arm beep must be a tone");
        };
        assert_eq!(hz, 880);
        assert!(ms >= 200, "{ms} ms is too short to hear");
        assert_eq!(beep_sound(Beep::Error), BeepSound::CriticalStop);
        assert_eq!(beep_sound(Beep::Confirm), BeepSound::Asterisk);
    }
}
