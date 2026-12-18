# Design: "Jarvis" voice commands

Status: design spike, no code yet. Based on branch `voice-layer` at `143230f2` (Handy v0.10.3 main plus the
voice layer). Citations are `file:line` in this fork: `src-tauri/src/...` for the app and
`voice/rules-engine/src/lib.rs` for the engine. Anything marked **Assumption** must be checked before or
during implementation.

Goal: an utterance that starts with a wake phrase ("Jarvis", "Hey Jarvis", ...) followed by a known command
controls the computer (scroll, new tab, close tab, switch window, press a key) instead of being pasted. It works
in session mode and with the single-hotkey recording, and is offline, English-only and off by default.

## Owner decisions (requirements)

- Wake phrases: "jarvis", "hey jarvis", "hi jarvis", "okay jarvis", "ok jarvis", "yo jarvis", "what's up
  jarvis", "whats up jarvis". Mishearing aliases are an editable list in `voice-rules.json`; candidates such as
  "jervis" and "travis" are untested and off by default.
- The utterance must **start** with a wake phrase followed by a known command. "Jarvis" anywhere else stays
  text. Case and punctuation do not matter ("Hey, Jarvis." works).
- Wake phrase but no matching command: paste nothing and play an error beep. Configurable as
  `jarvis_unmatched`: `"swallow"` (default) or `"paste"`.
- The command table lives in `voice-rules.json` (phrases to actions), loaded through the existing mtime cache.
  Adding phrases needs no rebuild.
- Master switch: a new backend-only setting `jarvis_enabled`, default false.
- v1 commands: scroll down / up (optional "a lot" / "a little"), new tab (Ctrl+T), close tab (Ctrl+W), switch
  window (Alt+Tab), press `<key>` (enter, escape, tab, space, backspace, delete, the arrows, home, end, page up,
  page down).
- v1.1 (design only): open `<app>` from an allowlist, next/previous tab, back/forward, refresh, copy/paste/undo.
  v1.2: close window (Alt+F4) with spoken confirmation.
- Out of scope: clicking named UI elements, free-form requests (these need a local model).

## 1. Architecture

### 1.1 Parsing: pure, in the engine

Add a module `voice/rules-engine/src/jarvis.rs` (re-exported from `lib.rs`). It holds no OS code and no I/O and
is unit-testable like the rest of the engine.

```rust
pub enum Action {
    Scroll { notches: i32 },   // > 0 down, < 0 up (enigo's sign convention, see 3.4)
    NewTab,                    // Ctrl+T
    CloseTab,                  // Ctrl+W
    SwitchWindow,              // Alt+Tab
    Press(KeyId),              // one key from the allowlist
    Stop,                      // "jarvis stop": panic path, see 5.3
}
pub enum KeyId { Enter, Escape, Tab, Space, Backspace, Delete, Up, Down, Left, Right,
                 Home, End, PageUp, PageDown }

pub enum CommandParse {
    NotCommand,                // no wake phrase at the start: normal dictation
    Command(Action),           // wake phrase + a known command
    Unmatched,                 // wake phrase, but nothing (or nothing known) after it
}

pub struct CommandOutput {
    pub parse: CommandParse,
    /// A trailing "stop listening" (only with `Config::enable_control`), so
    /// "Jarvis scroll down. Stop listening." scrolls and then ends the session.
    pub control: Option<Control>,
}

pub fn parse_command(input: &str, cfg: &Config) -> CommandOutput;
```

I recommend a **separate function** rather than a new `Output.action` field. A command is always a whole
utterance and never mixes with dictated text, so `process()` (`lib.rs:283`) and `Output` (`lib.rs:42`) stay as
they are. The rules for "send", formatting and replacements cannot accidentally apply to a command, and
existing callers and tests are untouched. The Jarvis settings live in new fields of the existing `Config`
(`lib.rs:90`), so there is still one rules file and one cache.

Matching rules:

1. Normalize: lowercase; a curly apostrophe (U+2019) becomes `'` (as `normalize_word`, `lib.rs:472`); every other non-word character
   (`, . ! ? ; : -` and quotes) becomes a space; split on whitespace. "Hey, Jarvis. Scroll down!" becomes
   `hey jarvis scroll down`.
2. Wake: the longest wake phrase that matches tokens `0..n` exactly. In a wake phrase, the token `jarvis` also
   matches any word in `jarvis_name_aliases` (empty by default), so aliases need no extra wake phrases.
3. If there is no wake at the start, return `NotCommand`. "I told Jarvis about the trip" stays text. Nothing is
   fuzzy at this step: plain dictation is never at risk from wake detection.
4. With `enable_control`, a trailing stop phrase is split off first, reusing `split_control` (`lib.rs:504`).
5. The remaining tokens must equal one command phrase **exactly**, with no extra words, or `press-word` + one
   key name (`press enter`, `hit escape`, `press page down`). Otherwise the result is `Unmatched`. One command
   per utterance; no chaining in v1.
6. Scroll amounts come from the config (`jarvis_scroll_notches`): "scroll down" uses `normal`, "... a
   little" / "a bit" use `little`, "... a lot" uses `lot`.

### 1.2 Execution: a new app module

Add `src-tauri/src/jarvis_exec.rs`. It uses the same input library as paste: **enigo 0.6.1**, through the
shared `EnigoState` (`input.rs:151`) and `clipboard::with_enigo` (`clipboard.rs:24`). `with_enigo` runs the
closure on the main thread, which macOS needs and Windows tolerates, and waits for the result.

On Windows, enigo calls `SendInput`:

- **Keys:** `Enigo::key(key, Direction)`, with each event tagged `dwExtraInfo = enigo::EVENT_MARKER` (100).
  Verified in `enigo-0.6.1/src/win/win_impl.rs`, `lib.rs:87`.
- **Wheel:** `Enigo::scroll(length, Axis::Vertical)` sends `MOUSEEVENTF_WHEEL` with
  `mouseData = -length * WHEEL_DELTA` (`win_impl.rs:218`). A positive `length` scrolls down.
- **Held keys:** enigo records held keys, and `Enigo::held()` (`win_impl.rs:508`) lists them.

Shape of the module:

```rust
/// What the executor needs from an input backend; enigo in the app, a recorder in tests.
pub(crate) trait Injector {
    fn key(&mut self, key: enigo::Key, dir: enigo::Direction) -> Result<(), String>;
    fn scroll(&mut self, notches: i32) -> Result<(), String>;
}
pub(crate) fn run(app: &AppHandle, action: Action) -> ActionOutcome;  // Done | Blocked(reason) | Failed
fn perform(inj: &mut dyn Injector, action: Action) -> Result<(), String>; // pure sequencing, tested
```

`run` takes the paste lock so a command never interleaves with a paste. `PASTE_LOCK` (`clipboard.rs:20`) is
private, so add one small `pub(crate) fn with_input<T>(app, f)` in `clipboard.rs` that takes the lock and calls
`with_enigo`. `submit_without_paste` (`clipboard.rs:948`) is the model: it takes the lock, checks
`utils::foreground_window_is_elevated()` (`utils.rs:127`), and sends keys without pasting.

### 1.3 Where it sits in `deliver_capture`, and its order relative to the hook and rules

`deliver_capture` (`actions.rs:187`) today runs these steps:

1. Transcribe, which applies Handy's custom words and filler-word removal.
2. `process_transcription_output` (`actions.rs:288`; optional LLM post-processing, up to 60 s).
3. Save history (`actions.rs:307`).
4. The user's hook (`actions.rs:322`).
5. Voice rules: `session::apply_rules` or `apply_voice_rules` (`actions.rs:336-351`).
6. Paste on a new "paste" thread (`actions.rs:373`).

**Recommendation:** detect a command on the raw transcript, right after transcription and before
post-processing. With `jarvis_enabled`, call `voice_rules::parse_command(&transcription, &config)`:

- `NotCommand`: everything continues exactly as today. With Jarvis off, the parser is never called.
- `Command` or `Unmatched`:
  - skip post-processing, so an LLM cannot reword the command and no 60 s call is made;
  - still save history (raw transcript, needed for section 6);
  - skip the hook and the voice rules;
  - go to the paste thread with a delivery of "action" or "swallow" instead of text.

**Assumption to confirm (open question 3):** commands bypass the user's hook. The hook exists to rewrite
dictated text, and a hook that wrapped or translated text would break commands.

Interaction with `submit` and `control`:

- A command never pastes, so `force_submit` stays false and the global `auto_submit` never fires. Enter is
  pressed only by "press enter", as the action itself.
- `control`: `CommandOutput.control` (a trailing "stop listening") and `Action::Stop` both become
  `SessionReport.control = Some(StopListening)`. The existing `WorkerState::on_report` (`session.rs:264`) then
  ends the session through `notify_end_session` (`transcription_coordinator.rs:763`). No new session-ending
  path is needed.

How "paste nothing" happens:

- **Executed command:** the paste thread calls `jarvis_exec::run(...)` instead of `utils::paste*`.
- **Swallowed unmatched utterance:** it takes the existing empty-text branch (`actions.rs:354`) and plays the
  error beep:
  - single recording: `finish_without_text` (`actions.rs:84`), which hides the overlay, sets the tray to Idle
    and emits `Empty`;
  - session: `SessionReport { control, .. }`.
- **`jarvis_unmatched: "paste"`:** the utterance continues as `NotCommand`, so it is pasted as dictation.

The frontend sees the existing outcomes: `Typed` for an executed command, `Empty` for a swallowed one, and
`Failed` for a blocked or failed one. A new `TranscriptionOutcome` variant would change `src/bindings.ts`.
**Assumption:** reusing the existing outcomes is acceptable.

## 2. Session mode

Flow: the segmenter cuts at the pause (1200 ms). `run_worker` (`session.rs:476`) gives each segment to
`deliver_capture` with `tauri::async_runtime::block_on` (`session.rs:525`). It then blocks on
`reported.recv()` until the paste thread reports. A command utterance takes the same route; only the step on
the paste thread differs.

**Ordering with pending text.** The worker never starts utterance N+1 until utterance N has reported, so a
command can never overtake dictation that is still being pasted. A command that arrives while earlier text is
still being delivered waits in the segment channel. It runs after that paste has finished, in the order spoken.
Nothing new is needed.

**Focus guard.** The guard (`focus_allows_paste`, `session.rs:75`; `SessionDelivery::plan`, `session.rs:225`)
blocks a paste when the foreground window changed after the utterance's speech began. Recommendation, per action:

- **Blocked if focus changed** (same rule and `FOCUS_CHANGED` notice as a paste): `press <key>`, `new tab`,
  `close tab`. These are exactly the "keys into the wrong window" cases the guard exists for, and "press enter"
  or "close tab" in the wrong window is worse than pasting text there.
- **Allowed:** `switch window`, which is meant to change focus, and `scroll`, which goes to the window under the
  mouse, not the focused one (see 3.4). `stop` is always allowed.

**Spacing state.** After a command, the session's spacing memory (`LastPaste`, `session.rs:91`) is stale: the
command may have pressed Enter or Backspace or switched windows. Add `SessionReport.action: bool`; when it is
set, `WorkerState::on_report` sets `last = None`, so the next utterance starts without a leading space. Scroll
is the one action that could keep it, but resetting it too keeps the rule simple.

**A pause right after the wake word** ("Jarvis ... scroll down") splits into two utterances: "Jarvis." (wake
only, `Unmatched`: beep) and "Scroll down." (pasted as text). This is the most likely session-mode surprise.

- **v1:** document "say it in one breath".
- **v1.1, proposed:** a wake-only utterance arms the worker for `jarvis_arm_ms` (for example 4000 ms), and the
  next utterance is parsed as a command without a wake phrase. This needs state in `WorkerState`. See open
  question 1.

## 3. Windows specifics and limits

### 3.1 SendInput through enigo

enigo's Windows backend is `SendInput`, and v1 needs nothing it lacks. Use it rather than raw `SendInput`, so
there is one input path and one lock, and macOS and Linux keep working through the same code.

### 3.2 Modifiers still held

The toggle hotkey is Left Ctrl + Left Shift. With the single-hotkey recording the command runs after the stop
press plus transcription (at least a few hundred ms later), so the keys are normally released. If they are not,
"press enter" becomes Ctrl+Shift+Enter and "new tab" becomes Ctrl+Shift+T (reopen closed tab). Safeguard:

1. Before any action, read the physical state of the Ctrl, Shift, Alt and Win keys with `GetAsyncKeyState`.
   This needs the `windows` feature `Win32_UI_Input_KeyboardAndMouse`, which is not enabled today (only the
   Cargo.toml feature list changes, not Cargo.lock).
2. Poll for up to 500 ms for them to be released.
3. If any is still down, do nothing: log `reason=modifiers_held` and play the error beep.

### 3.3 Handy sees its own injected keys

This is the most important finding. `handy-keys` 0.3.5 installs a `WH_KEYBOARD_LL` hook. Its
`keyboard_hook_proc` (`handy-keys-0.3.5/src/platform/windows/listener.rs:536`) checks `LLKHF_EXTENDED` and its
own menu-mask `dwExtraInfo`, but never `LLKHF_INJECTED` or enigo's marker. So Handy's own shortcuts see the keys
we inject:

- **Escape:** in session mode the recording stays live, so `handle_shortcut_event` (`shortcut/handler.rs:62`)
  fires the cancel binding (`escape` by default) on a press. "Jarvis press escape" would **cancel the session**.
- **Ctrl+Shift:** a synthetic Ctrl+Shift chord (v1.1 previous tab, Ctrl+Shift+Tab) may look like the toggle
  hotkey. **Assumption to verify:** whether enigo's generic `VK_CONTROL` maps to Left Ctrl in `vk_to_modifier`,
  and whether a modifier-only hotkey fires when another key was pressed in between.

Fix, in our code, not in `handy-keys`: `jarvis_exec` sets an "injecting until" deadline (an `AtomicU64`, now
plus the action plus 150 ms). `handle_shortcut_event` returns early while it is set, logging
`shortcut_ignored reason=own_injection`. This also covers the existing Ctrl+V of a paste. Because the guard
cannot tell a real key press from ours, a real hotkey press in those few hundred ms is also dropped; that is
acceptable.

### 3.4 Alt+Tab, the wheel, UIPI and store apps

**Alt+Tab** is sent as Alt down, Tab click, Alt up. A quick release switches to the most recently used window,
which is the intended "switch window". Holding Alt would leave the switcher open, so never hold it. Windows'
foreground lock does not apply, because the shell does the switching.
**Assumption:** this works from Handy's main thread while the overlay is showing. The overlay must not count as
a window in the switch order; verify it is a tool window.

**The wheel** goes to the window **under the mouse pointer**, not the focused one. This is the Windows 10+
default, "Scroll inactive windows when I hover over them". Usually that is what the user is looking at, but not
always.

- One notch is `WHEEL_DELTA` = 120, which the system turns into `SPI_GETWHEELSCROLLLINES` lines (3 by default).
- Default amounts: `little` 2, `normal` 5, `lot` 15 notches. **Assumption: tune by hand.**
- Direction: "down" is a positive enigo `length` (a negative wheel delta).
- Option `jarvis_scroll_method: "wheel" | "keys"`: `keys` sends Down or PageDown to the focused window instead.
  Default `wheel`.

**UIPI:** `SendInput` into an elevated (admin) window is silently dropped. Check
`utils::foreground_window_is_elevated()` first, as `paste_with_options` (`clipboard.rs:922`) does. If it is
elevated, do nothing: `reason=elevated`, error beep, and the existing `PasteBlockedElevated` notice.

- The wheel goes to the window under the mouse, which can be elevated even when the focused window is not.
- **Assumption:** checking the window under the cursor (`WindowFromPoint`) is a v1.1 refinement.
- Nothing can reach the secure desktop (UAC prompt, lock screen).

**UWP and store apps** (Calculator, WhatsApp desktop, Settings) take injected keys like any window. Some games
and anti-cheat software ignore injected input. **Assumption: verify on the owner's test apps.**

### 3.5 Stuck keys and key repeat

- **No holds:** v1 never holds a key. Every key is a click, and every chord is press modifiers, click the key,
  release modifiers, with no sleep except a fixed 20 ms hold for chords.
- **Release even on error:** the existing helpers (`input.rs:179`, `clipboard.rs:834`) return early with `?`
  when a later call fails, which leaves a pressed modifier down. `jarvis_exec` instead wraps every chord in a
  guard. The guard records each modifier it pressed and releases them in `Drop`, on success, on error and on
  panic.
- **Leftover keys:** after each action, check `Enigo::held()`. If anything is still held, release it and log
  `reason=keys_left_held`.
- **Panic path:** `Action::Stop` releases Ctrl, Shift, Alt and Win unconditionally.

## 4. Config schema

Backend-only setting (in `settings.rs`, next to `voice_rules_enabled` at `settings.rs:578`):

- `jarvis_enabled: bool`, `#[serde(default)]` false. It is the only switch that turns commands on, and the rules
  file cannot. A file that someone else edited can change phrases but never enable injection. It is set by a new
  `-Jarvis` switch in `voice/scripts/voice-rules.ps1`, like `-Session`.
- It is independent of `voice_rules_enabled`: commands work with formatting off.

New optional keys in `voice-rules.json`:

- Every key is optional; a missing key keeps its default.
- **Unknown keys:** ignored, as today. So old files load unchanged, and an older build ignores the new keys.
- **Wrong types:** a wrong type, an unknown action id or an unknown key id is an error. Following today's rule
  (`Config::from_json`, `lib.rs:161`; `voice_rules_file::load`), the whole file then falls back to the defaults
  with one warning.
- **Action and key ids** are fixed in code. The file can only map spoken phrases to them, so it cannot invent a
  chord such as Ctrl+Alt+Del.

<!-- prettier-ignore -->
```json
{
  "jarvis_wake_phrases": ["jarvis", "hey jarvis", "hi jarvis", "okay jarvis", "ok jarvis", "yo jarvis",
                          "what's up jarvis", "whats up jarvis"],
  "jarvis_name_aliases": [],
  "jarvis_unmatched": "swallow",
  "jarvis_commands": {
    "scroll_down": ["scroll down"],
    "scroll_down_little": ["scroll down a little", "scroll down a bit"],
    "scroll_down_lot": ["scroll down a lot"],
    "scroll_up": ["scroll up"],
    "scroll_up_little": ["scroll up a little", "scroll up a bit"],
    "scroll_up_lot": ["scroll up a lot"],
    "new_tab": ["new tab", "open a new tab", "open new tab"],
    "close_tab": ["close tab", "close this tab", "close the tab"],
    "switch_window": ["switch window", "switch windows", "other window"],
    "stop": ["stop", "cancel"]
  },
  "jarvis_press_words": ["press", "hit"],
  "jarvis_keys": {
    "enter": ["enter", "return"], "escape": ["escape", "esc"], "tab": ["tab"], "space": ["space"],
    "backspace": ["backspace"], "delete": ["delete"], "up": ["up", "up arrow", "arrow up"],
    "down": ["down", "down arrow", "arrow down"], "left": ["left", "left arrow", "arrow left"],
    "right": ["right", "right arrow", "arrow right"], "home": ["home"], "end": ["end"],
    "page_up": ["page up"], "page_down": ["page down"]
  },
  "jarvis_scroll_notches": {"little": 2, "normal": 5, "lot": 15},
  "jarvis_scroll_method": "wheel",
  "jarvis_rate_limit": {"per_minute": 30, "same_action_per_10s": 6},
  "jarvis_confirm_timeout_ms": 5000,
  "jarvis_confirm_words": ["yes", "confirm", "do it"]
}
```

Notes:

- **Aliases:** "jervis", "travis", "service" and "jarvis's" are candidates only, untested. They stay out of the
  defaults and go into `jarvis_name_aliases` only after section 6 shows they occur.
- **Lists replace defaults:** each list replaces its default, as `send_phrases` does today. A command missing
  from `jarvis_commands` is simply not available, which is the way to turn one off.
- **v1.2 keys:** `jarvis_confirm_*` are read but unused until v1.2. The v1.1 `jarvis_apps`
  (`{"notepad": "C:\\Windows\\notepad.exe", "whatsapp": "shell:AppsFolder\\<AppUserModelID>"}`) is not part of
  v1.

## 5. Safety model

1. **Allowlist only.** Actions and keys are a closed set in code; the file maps phrases to them. v1.1 apps
   launch only from `jarvis_apps`:
   - start each with `std::process::Command::new(path)`, or `explorer.exe shell:AppsFolder\<AUMID>` for store
     apps;
   - never pass any spoken text as an argument and never use a shell string.

   The rules file is user-writable, but so is everything else this user can run, so it is no escalation. The
   doc still says to review `jarvis_apps` like a script.

2. **Destructive actions need confirmation (v1.2).** Close window (Alt+F4) goes through a confirmation state:
   - "Jarvis close window" plays a confirm beep and stores `{action, window, deadline}`;
   - the next utterance within `jarvis_confirm_timeout_ms` that is exactly a confirm word runs it, but only if
     the foreground window is still the same one;
   - anything else cancels it and plays a cancel beep. That utterance is consumed, not pasted (open question).

   In session mode this state lives in `WorkerState`. With the single hotkey it is a short-lived static,
   checked by the next recording. Close tab stays unconfirmed in v1: Ctrl+Shift+T reopens it.

3. **Panic and stop:**
   - "Jarvis stop" (and "Jarvis cancel") releases all modifiers and, in a session, ends it through
     `StopListening`;
   - "stop listening", the toggle hotkey and the real Escape cancel keep working as today;
   - v1 has no long-running actions, so there is nothing else to interrupt.
4. **Logging, at debug level, with codes only** (like `send_candidate_rejected`, `voice_rules_file.rs:47`):
   - `jarvis action=new_tab result=done`;
   - `jarvis unmatched reason=no_command|wake_only`;
   - `jarvis blocked reason=focus_changed|elevated|modifiers_held|rate_limited|not_allowed`;
   - `shortcut_ignored reason=own_injection`.

   Never the transcript, only action ids and reason codes.

5. **Rate limit:** at most `per_minute` actions, and at most `same_action_per_10s` of one action. Over the
   limit, the command is swallowed with the error beep and `reason=rate_limited`. This guards against a TV or a
   video saying "Jarvis scroll down" in a loop. The counters reset when a session ends.
6. **Off by default everywhere:** `jarvis_enabled` false; no aliases; `"swallow"` only matters once enabled.

**Error beep.** The only sounds today are `SoundType::Start` and `Stop` (`audio_feedback.rs:13`). Two options:

- **a)** add `SoundType::Error`, which needs a new sound file in `src-tauri/resources`;
- **b)** call the Windows `MessageBeep(MB_ICONHAND)`, which needs no asset and follows the system's sound
  scheme. **Assumption:** which `windows` crate feature exposes it, `Win32_System_Diagnostics_Debug` or
  `Win32_UI_WindowsAndMessaging`; to verify.

Recommendation: b) for v1. Play it even when Handy's audio feedback is off (open question 4). With
`mute_while_recording` on (off by default), a session mutes the output and the beep may not be heard.

## 6. Mishearing plan

**Collecting data.** History keeps the raw transcript of every utterance, including swallowed commands, because
history is saved before the command branch. Extend `voice/scripts/history_peek.py` with a section D, "wake-like
starts":

- **What it lists:** utterances whose first one to three words match
  `^(hey|hi|ok|okay|yo|what'?s up)?\W*(jarvis|jervis|travis|javis|jarvas|service|davis|harvest|garvis)\b`
  (ignoring case and punctuation);
- **What it prints:** only the first eight words and a count per spelling;
- **Its selftest:** gets these cases.

**What we do with it:**

- **Manual only:** the owner reads section D and adds a spelling to `jarvis_name_aliases` by hand, only if it
  is not a word or name they dictate. "travis" is a real name, so it fails that test for most people. Nothing is
  ever learned or added automatically.
- **Commands misheard after a correct wake** ("Jarvis scroll town") show up as `reason=no_command` in the log.
  The fix is to add the phrase to that command's list.

An alternative, not recommended by default: put "Jarvis" in Handy's custom words. `apply_custom_words`
(`audio_toolkit/text.rs:151`) fuzzily corrects similar words (Soundex-based) in all dictation, so "Travis"
would become "Jarvis" everywhere. It is an experiment for the owner, not a default.

## 7. Test plan

### 7.1 Engine unit tests (`voice/rules-engine/tests/rules.rs`, with Jarvis on in the config)

**Wake and punctuation:**

- "Jarvis scroll down" gives Scroll(+5).
- "jarvis scroll down." gives the same.
- "Hey, Jarvis. Scroll down!" gives Scroll(+5).
- "hey, Jarvis scroll down" gives Scroll(+5).
- "OK Jarvis new tab", "Okay Jarvis new tab", "Yo Jarvis new tab", "Hi Jarvis new tab", "What's up Jarvis new
  tab", "Whats up Jarvis new tab" and "What's up, Jarvis, new tab" written with a curly apostrophe (U+2019) all give NewTab.

**Amounts and keys:**

- "Jarvis scroll up a lot" gives Scroll(-15).
- "Jarvis scroll down a little" and "... a bit" give Scroll(+2).
- "Jarvis press enter" gives Press(Enter).
- "Jarvis hit escape" gives Press(Escape).
- "Jarvis press page down" gives Press(PageDown).
- "Jarvis press up arrow" gives Press(Up).

**Unmatched:**

- "Jarvis" alone and "Hey Jarvis." give Unmatched (`wake_only`).
- "Jarvis press entre" and "Jarvis press f4" (not allowed) give Unmatched.
- "Jarvis scroll down please", "Jarvis scroll down and new tab" and "Jarvis open the pod bay doors" give
  Unmatched.

**Not a command:**

- "I told Jarvis about the trip" gives NotCommand.
- "Hey Travis new tab" gives NotCommand while `jarvis_name_aliases` is empty, and NewTab once it lists
  "travis".
- "Jarvisscroll down" gives NotCommand (no word boundary).
- "Scroll down" without a wake gives NotCommand.
- "Hello. Jarvis new tab" gives NotCommand, because the wake is not at the start (v1).

**Control and config:**

- "Jarvis scroll down. Stop listening." gives Scroll(+5) with `control = StopListening` when `enable_control`
  is set, and Unmatched when it is not.
- "Jarvis stop" and "Jarvis cancel" give Stop.
- From a config file: an added phrase works; a removed command is Unmatched; an unknown action id or a wrong
  type is an error.
- An old rules file with no Jarvis keys loads with the Jarvis defaults.
- `process()` output is unchanged for all existing tests.

### 7.2 App tests with a fake injector (`jarvis_exec.rs`, `RecordingInjector` implementing `Injector`)

- **Chords:** `perform(NewTab)` records exactly Ctrl down, T click, Ctrl up. Close tab and switch window record
  the analogous sequences.
- **Wheel:** `perform(Scroll(+5))` records `scroll(5)`; up records a negative value.
- **Release on failure:** a recorder that fails on the second call (T) still sees Ctrl up afterwards. The guard
  releases on error, and on panic in a `catch_unwind` test.
- **Pure decisions:**
  - the rate limiter allows N, then blocks, then allows again after the window passes;
  - the modifiers-held decision;
  - the focus policy per action (focus changed blocks Press, NewTab and CloseTab, but not SwitchWindow, Scroll
    or Stop);
  - the injection guard window in `shortcut/handler.rs`, as a pure function of the deadline and now.
- **Settings and session state:**
  - `jarvis_enabled` is false by default (next to the existing `voice_rules_are_off_by_default`);
  - `WorkerState` resets `last` after an action report;
  - Stop ends the session once.

### 7.3 Manual test plan (owner; dev build; Jarvis on)

**Safety rules for every step:**

- Use Notepad and a **new, throwaway** browser tab with a long page. Never a real chat, never a terminal,
  never an editor holding unsaved work.
- Keep the mouse over the test window, since the wheel follows the pointer.

**Order** (stop at the first surprise):

1. **Single hotkey, Notepad:** "Jarvis scroll down", "Jarvis scroll up a lot". Expected: it scrolls; nothing is
   pasted.
2. **Browser:** "Jarvis new tab", then "Jarvis close tab" on that new tab only.
3. **Switch window:** "Jarvis switch window" with two Notepad windows open.
4. **Keys in Notepad:** "Jarvis press enter", "... backspace", "... home", "... page down".
5. **Unmatched:** "Jarvis" alone and "Jarvis open the pod bay doors". Expected: an error beep, nothing pasted,
   and the text is in history.
6. **Plain text:** "I told Jarvis about the trip". Expected: pasted as text.
7. **Session mode:** repeat 1, 2 and 4. Then "Jarvis press escape": the session must **not** cancel (the 3.3
   guard). Then "Jarvis stop": the session ends.
8. **Elevated window:** run Notepad as administrator, then "Jarvis press enter". Expected: nothing happens, an
   error beep, and the elevated notice.
9. **After everything:** type normally in Notepad and check that Ctrl, Shift and Alt are not stuck. Check that
   the toggle hotkey still works.

## 8. Implementation plan

Each commit compiles and passes its tests alone. The order is engine, execution module, wiring, then
config/docs.

1. **`feat(engine): parse a Jarvis wake phrase and the v1 command table`.** Adds `jarvis.rs`, `Action`,
   `KeyId`, `parse_command`, the defaults in `Config`, and the 7.1 tests. No app change.
2. **`feat(engine): read the Jarvis keys from the rules file`.** Extends `Config::from_json` and its tests.
   `voice/docs/RULES-FILE.md` gets the Jarvis section, and its doc-sync test is extended.
3. **`feat: backend-only jarvis_enabled setting, off by default`.** Changes `settings.rs` and its test.
   **Note:** `AppSettings` is exported to TypeScript, so this regenerates `src/bindings.ts`, where the owner
   has an uncommitted change (open question 9).
4. **`feat: Jarvis action executor with a fake-injector test seam`.**
   - Adds `jarvis_exec.rs`: `Injector`, the enigo implementation, the release guard, the held-modifier wait,
     the elevated check and the rate limiter.
   - Adds `with_input` to `clipboard.rs`.
   - Enables the `windows` feature `Win32_UI_Input_KeyboardAndMouse`.
   - Includes the 7.2 tests.
5. **`feat: ignore Handy's own hotkeys while Jarvis injects keys`.** A deadline check in
   `shortcut/handler.rs::handle_shortcut_event`, with a test.
6. **`feat: run Jarvis commands from a single recording`.** In `deliver_capture`: detection before
   post-processing, history still saved, execute or swallow on the paste thread, the error beep.
7. **`feat: Jarvis commands in session mode`.**
   - Adds `SessionReport.action` and the spacing reset.
   - Adds the focus policy per action.
   - Stop and a trailing stop phrase end the session.
   - Includes the `WorkerState` tests.
8. **`feat(scripts): -Jarvis switch for voice-rules.ps1`** and the section D (wake-like starts) in
   `history_peek.py`, with selftest cases.
9. **`docs: Jarvis in the voice-layer README and a manual test plan`.** Also refreshes `patches/` in the parent
   repo.

v1.1, later and separate: open `<app>`, next/previous tab, back/forward, refresh, copy/paste/undo, the
"arm the next utterance" option, and the cursor-window elevation check. v1.2: close window with confirmation.

**Effort estimate (v1):**

- engine (1-2): about 1 day;
- executor and guard (4-5): about 1.5 days;
- wiring (6-7): about 1.5 days;
- setting, scripts and docs (3, 8, 9): about 0.5 day;
- the owner's manual test: about half a day.

In total, about 4-5 focused days, or 6-8 task prompts.

## Open questions for the owner

1. **"Jarvis" alone:** swallow and beep (v1), or arm the next utterance as a command for about 4 s (proposed
   v1.1)? This also fixes "Jarvis ... scroll down" spoken with a pause.
2. **Dictation that begins with "Jarvis" is swallowed** with the default `"swallow"`: "Jarvis is my favourite
   character". It stays in history but is not pasted. Accept that, or swallow only short remainders (for
   example up to 4 words) and paste longer ones as text?
3. **Commands skip LLM post-processing and the user's transcription hook.** OK?
4. **Error beep:** the Windows system sound (`MessageBeep`), or a new Handy sound file? Play it even when audio
   feedback is off?
5. **Scrolling:** wheel (the window under the mouse) or keys (the focused window) by default? Are 2/5/15
   notches right for "a little", normal and "a lot"?
6. **Focus guard:** block press, new tab and close tab when focus changed, but allow scroll and switch window.
   Agree?
7. **Politeness words:** allow a trailing "please" ("Jarvis scroll down please")? v1 treats it as unmatched.
8. **Mid-utterance commands:** a command after a sentence break ("Sounds good. Jarvis new tab.")? v1 keeps that
   as text.
9. **`src/bindings.ts`:** commit 3 regenerates it, so please commit or stash your local change to it before
   then.
10. **Rate limit:** are 30 per minute and 6 of the same action per 10 s right?
11. **v1.2 confirmation:** should a reply that is not a confirm word be dropped (proposed) or pasted as normal
    dictation?
12. **Stop words:** is "Jarvis stop" / "Jarvis cancel" the right panic phrase? With the single hotkey it only
    releases keys.
