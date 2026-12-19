# Design: "Jarvis" voice commands

Status: final design, owner decisions recorded (see [Decisions](#decisions)); no code yet. Based on branch
`voice-layer` before any Jarvis code (Handy v0.10.3 main plus the voice layer). Citations are `file:line` in this fork:
`src-tauri/src/...` for the app and `voice/rules-engine/src/lib.rs` for the engine. Anything marked
**Assumption** must be checked during implementation.

Goal: an utterance that starts with a wake phrase ("Jarvis", "Hey Jarvis", ...) followed by a known command
controls the computer (scroll, new tab, close tab, switch window, press a key) instead of being pasted. It works
in session mode and with the single-hotkey recording, and is offline, English-only and off by default.

## Requirements

- Wake phrases: "jarvis", "hey jarvis", "hi jarvis", "okay jarvis", "ok jarvis", "yo jarvis", "what's up
  jarvis", "whats up jarvis". Mishearing aliases are an editable list in `voice-rules.json`; candidates such as
  "jervis" and "travis" are untested and off by default.
- A command is the **whole utterance**: a wake phrase at the start, then a known command, optionally followed by
  "please". "Jarvis" anywhere else stays text, including after a sentence break ("Sounds good. Jarvis new
  tab."). Case and punctuation do not matter ("Hey, Jarvis." works).
- "Jarvis" alone arms the next utterance as a command for about 4 s (configurable), with a beep.
- A wake phrase followed by words that match no command:
  - up to 4 words (configurable): paste nothing and play the error beep;
  - 5 words or more: paste the utterance as normal text.
- The command table lives in `voice-rules.json` (phrases to actions), loaded through the existing mtime cache.
  Adding phrases needs no rebuild.
- Master switch: a new backend-only setting `jarvis_enabled`, default false.
- v1 commands: scroll down / up (plus "a little" / "a lot"), new tab (Ctrl+T), close tab (Ctrl+W), switch
  window (Alt+Tab), press `<key>` (enter, escape, tab, space, backspace, delete, the arrows, home, end, page up,
  page down), and "Jarvis stop" / "Jarvis cancel".
- v1.1 (design only): open `<app>` from an allowlist, next/previous tab, back/forward, refresh, copy/paste/undo.
  v1.2: close window (Alt+F4) with spoken confirmation.
- Out of scope: clicking named UI elements, free-form requests (these need a local model).

## 1. Architecture

### 1.1 Parsing: pure, in the engine

A new module `voice/rules-engine/src/jarvis.rs`, re-exported from `lib.rs`. It holds no OS code and no I/O and
is unit-tested like the rest of the engine.

```rust
pub enum Action {
    Scroll { notches: i32 },   // > 0 down, < 0 up (enigo's sign convention, see 3.4)
    NewTab,                    // Ctrl+T
    CloseTab,                  // Ctrl+W
    SwitchWindow,              // Alt+Tab
    Press(KeyId),              // one key from the allowlist
    Stop,                      // "jarvis stop" / "jarvis cancel": see 5.3
}
pub enum KeyId { Enter, Escape, Tab, Space, Backspace, Delete, Up, Down, Left, Right,
                 Home, End, PageUp, PageDown }

pub enum CommandParse {
    NotCommand,                // normal dictation: no wake (and not armed), or a long unmatched remainder
    Command(Action),           // a known command
    WakeOnly,                  // the wake phrase alone: arm the next utterance (2)
    Unmatched,                 // 1..=jarvis_swallow_max_words words that match nothing: swallow + error beep
}

pub struct CommandOutput {
    pub parse: CommandParse,
    /// A trailing "stop listening" (only with `Config::enable_control`), so
    /// "Jarvis scroll down. Stop listening." scrolls and then ends the session.
    pub control: Option<Control>,
}

/// `armed`: this utterance follows a wake-only one within `jarvis_arm_seconds`,
/// so it is a command even without a wake phrase.
pub fn parse_command(input: &str, cfg: &Config, armed: bool) -> CommandOutput;
```

The parser is a **separate function**, not a new `Output.action` field. A command is always a whole utterance
and never mixes with dictated text, so `process()` (`lib.rs:283`) and `Output` (`lib.rs:42`) stay as they are.
The rules for "send", formatting and replacements cannot apply to a command, and existing callers and tests
are untouched. The Jarvis settings are new fields of the existing `Config` (`lib.rs:90`), so there is still one
rules file and one cache.

Matching rules:

1. **Normalize:** lowercase; a curly apostrophe (U+2019) becomes `'` (as `normalize_word`, `lib.rs:472`);
   every other non-word character (`, . ! ? ; : -` and quotes) becomes a space; split on whitespace.
   "Hey, Jarvis. Scroll down!" becomes `hey jarvis scroll down`.
2. **Wake:** the longest wake phrase that matches tokens `0..n` exactly. In a wake phrase, the token `jarvis`
   also matches any word in `jarvis_name_aliases` (empty by default), so aliases need no extra wake phrases.
   When `armed`, the wake phrase is optional: the remainder is the whole utterance, or what follows a wake
   phrase if there is one.
3. **No wake and not armed:** `NotCommand`. "I told Jarvis about the trip" and "Sounds good. Jarvis new tab."
   stay text. Nothing is fuzzy at this step, so plain dictation is never at risk from wake detection.
4. **Trailing control:** with `enable_control` (session mode), a trailing stop phrase is split off first,
   reusing `split_control` (`lib.rs:504`).
5. **Trailing politeness:** one trailing word from `jarvis_polite_words` (default `["please"]`) is dropped.
6. **Remainder:**
   - no words: `WakeOnly`;
   - exactly one command phrase, or `press-word` + one key name (`press enter`, `hit escape`, `press page down`):
     `Command(...)`;
   - anything else, with 1 to `jarvis_swallow_max_words` (default 4) words: `Unmatched` (or `NotCommand` with
     `jarvis_unmatched: "paste"`);
   - anything else, with more words: `NotCommand`. The utterance is then pasted as normal dictation.

   One command per utterance; no chaining. Words are counted after steps 4 and 5.

7. **Scroll amounts** come from `jarvis_scroll_notches`: "scroll down" uses `normal`; "... a little" and
   "... a bit" use `little`; "... a lot" uses `lot`.

### 1.2 Execution: a new app module

A new `src-tauri/src/jarvis_exec.rs`. It uses the same input library as paste: **enigo 0.6.1**, through the
shared `EnigoState` (`input.rs:151`) and `clipboard::with_enigo` (`clipboard.rs:24`). `with_enigo` runs the
closure on the main thread, which macOS needs and Windows tolerates, and waits for the result.

On Windows, enigo calls `SendInput`:

- **Keys:** `Enigo::key(key, Direction)`, with each event tagged `dwExtraInfo = enigo::EVENT_MARKER` (100).
  Verified in `enigo-0.6.1/src/win/win_impl.rs`, `lib.rs:87`.
- **Wheel:** `Enigo::scroll(length, Axis::Vertical)` sends `MOUSEEVENTF_WHEEL` with
  `mouseData = -length * WHEEL_DELTA` (`win_impl.rs:218`). A positive `length` scrolls down.
- **Held keys:** enigo records held keys, and `Enigo::held()` (`win_impl.rs:508`) lists them.

```rust
/// What the executor needs from an input backend; enigo in the app, a recorder in tests.
pub(crate) trait Injector {
    fn key(&mut self, key: enigo::Key, dir: enigo::Direction) -> Result<(), String>;
    fn scroll(&mut self, notches: i32) -> Result<(), String>;
}
pub(crate) fn run(app: &AppHandle, action: Action) -> ActionOutcome;  // Done | Blocked(reason) | Failed
fn perform(inj: &mut dyn Injector, action: Action) -> Result<(), String>; // pure sequencing, tested
pub(crate) fn system_beep(kind: Beep);                               // Error | Armed | Confirm (5.6)
```

The module also holds:

- the rate limiter (5.5);
- the single-hotkey arm deadline (2.1) and the v1.2 pending confirmation (5.2);
- the "injecting until" deadline for the hotkey guard (3.3).

`run` takes the paste lock, so a command never interleaves with a paste. `PASTE_LOCK` (`clipboard.rs:20`) is
private, so `clipboard.rs` gets one small `pub(crate) fn with_input<T>(app, f)` that takes the lock and calls
`with_enigo`. `submit_without_paste` (`clipboard.rs:948`) is the model: it takes the lock, checks
`utils::foreground_window_is_elevated()` (`utils.rs:127`), and sends a key without pasting.

### 1.3 Where it sits in `deliver_capture`, and its order relative to the hook and rules

`deliver_capture` (`actions.rs:187`) today runs these steps:

1. Transcribe, which applies Handy's custom words and filler-word removal.
2. `process_transcription_output` (`actions.rs:288`; optional LLM post-processing, up to 60 s).
3. Save history (`actions.rs:307`).
4. The user's hook (`actions.rs:322`).
5. Voice rules: `session::apply_rules` or `apply_voice_rules` (`actions.rs:336-351`).
6. Paste on a new "paste" thread (`actions.rs:373`).

**Detection runs on the raw transcript, right after transcription and before post-processing** (decision 3).
With `jarvis_enabled`, call `voice_rules::parse_command(&transcription, &config, armed)`:

- `NotCommand`: everything continues exactly as today, including post-processing, the hook and the rules.
  This is also the path for a long unmatched remainder. With Jarvis off, the parser is never called.
- `Command`, `WakeOnly` or `Unmatched`:
  - skip post-processing (no LLM rewording, no 60 s call) and skip the hook and the voice rules;
  - still save history (raw transcript, needed for section 6);
  - go to the paste thread with a delivery of "action", "arm" or "swallow" instead of text.

Interaction with `submit` and `control`:

- A command never pastes, so `force_submit` stays false and the global `auto_submit` never fires. Enter is
  pressed only by "press enter", as the action itself.
- `control`: `CommandOutput.control` (a trailing "stop listening") becomes
  `SessionReport.control = Some(StopListening)`. The existing `WorkerState::on_report` (`session.rs:264`) then
  ends the session through `notify_end_session` (`transcription_coordinator.rs:763`). `Action::Stop` does
  **not** end the session (decision 11); only "stop listening", the hotkey and the real Escape do.

How "paste nothing" happens:

- **Executed command:** the paste thread calls `jarvis_exec::run(...)` instead of `utils::paste*`.
- **Wake only:** set the arm deadline, play `Beep::Armed`, and take the empty-text branch below.
- **Swallowed unmatched utterance:** play `Beep::Error` and take the existing empty-text branch
  (`actions.rs:354`):
  - single recording: `finish_without_text` (`actions.rs:84`), which hides the overlay, sets the tray to Idle
    and emits `Empty`;
  - session: `SessionReport { control, .. }`.

The frontend sees the existing outcomes: `Typed` for an executed command, `Empty` for an arm or a swallowed
utterance, and `Failed` for a blocked or failed one. No new `TranscriptionOutcome` variant, so this step does
not change `src/bindings.ts`.

## 2. Session mode and arming

Flow: the segmenter cuts at the pause (1200 ms). `run_worker` (`session.rs:476`) gives each segment to
`deliver_capture` with `tauri::async_runtime::block_on` (`session.rs:525`). It then blocks on
`reported.recv()` until the paste thread reports. A command utterance takes the same route; only the step on
the paste thread differs.

### 2.1 Arming (decision 1)

"Jarvis" alone (`WakeOnly`) arms the next utterance for `jarvis_arm_seconds` (default 4). The armed utterance
is parsed with `armed = true` (1.1), so "scroll down" alone is a command. An arm is used by exactly one
utterance, whatever that utterance turns out to be. It expires silently. Saying "Jarvis" again while armed
re-arms it.

This is also the fix for a pause after the wake word: "Jarvis ... scroll down" spoken with a pause of 1.2 s or
more is cut into "Jarvis." (arms) and "Scroll down." (runs as a command).

The time base differs by mode:

- **Session:** the next segment is armed if its speech **began** within `jarvis_arm_seconds` after the
  wake-only segment's speech **ended**. The arm beep plays only once the worker has transcribed "Jarvis.", which
  may be after the user has already started the command, so the window is measured on speech times, not on the
  beep. `Segment` (`audio_toolkit/audio/sink.rs:84`) has no timestamps today, only `seq`, `samples` and the
  onset window id, so Batch 2 adds `speech_start` and `speech_end` (`Instant`s set by the sink). The arm state
  lives in `WorkerState`.
- **Single hotkey:** the next recording is armed if it **starts** (hotkey press) within `jarvis_arm_seconds` of
  the arm beep. The deadline is a static in `jarvis_exec.rs`, read at recording start and carried in
  `DeliveryContext` as `armed: bool`.

An armed utterance that matches no command follows the same remainder rule: up to 4 words are swallowed with
the error beep, and longer ones are pasted as text.

**Assumption:** the arm beep from the speakers may reach the microphone at the start of the next utterance.
Parakeet should ignore a short tone; verify in the manual test.

### 2.2 Ordering, focus guard and spacing

**Ordering with pending text.** The worker never starts utterance N+1 until utterance N has reported, so a
command can never overtake dictation that is still being pasted. A command that arrives while earlier text is
still being delivered waits in the segment channel. It runs after that paste has finished, in the order spoken.

**Focus guard (decision 6).** The guard (`focus_allows_paste`, `session.rs:75`; `SessionDelivery::plan`,
`session.rs:225`) blocks a paste when the foreground window changed after the utterance's speech began. Per
action:

- **Blocked if focus changed** (same rule and `FOCUS_CHANGED` notice as a paste): `press <key>`, `new tab`,
  `close tab`.
- **Allowed:** `switch window`, which is meant to change focus; `scroll`, which goes to the window under the
  mouse (3.4); and `stop`.

**Spacing state.** After a command, the session's spacing memory (`LastPaste`, `session.rs:91`) is stale: the
command may have pressed Enter or Backspace or switched windows. `SessionReport` gets `action: bool`; when it
is set, `WorkerState::on_report` sets `last = None`, so the next utterance starts without a leading space.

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

### 3.3 Handy sees its own injected keys: the hotkey guard (decision 13)

`handy-keys` 0.3.5 installs a `WH_KEYBOARD_LL` hook. Its `keyboard_hook_proc`
(`handy-keys-0.3.5/src/platform/windows/listener.rs:536`) checks `LLKHF_EXTENDED` and its own menu-mask
`dwExtraInfo`, but never `LLKHF_INJECTED` or enigo's marker. So Handy's own shortcuts see the keys we inject:

- **Escape:** in session mode the recording stays live, so `handle_shortcut_event` (`shortcut/handler.rs:62`)
  fires the cancel binding (`escape` by default) on a press. Without a guard, "Jarvis press escape" would
  **cancel the session**.
- **Ctrl+Shift:** a synthetic Ctrl+Shift chord (v1.1 previous tab, Ctrl+Shift+Tab) may look like the toggle
  hotkey. **Assumption to verify:** whether enigo's generic `VK_CONTROL` maps to Left Ctrl in `vk_to_modifier`,
  and whether a modifier-only hotkey fires when another key was pressed in between.

**The guard**, in our code, not in `handy-keys`:

- `jarvis_exec` sets an "injecting until" deadline (an `AtomicU64`, now plus the action plus 150 ms).
- `handle_shortcut_event` (`shortcut/handler.rs:29`) returns early while it is set, logging
  `shortcut_ignored reason=own_injection`.
- The decision is a pure function of the deadline and the current time, with its own unit test.
- It also covers the existing Ctrl+V of a paste.
- A real hotkey press in those few hundred ms is dropped too; accepted.

### 3.4 Scrolling, Alt+Tab, UIPI and store apps

**Scrolling (decision 5)** uses the wheel, which goes to the window **under the mouse pointer**, not the
focused one. This is the Windows 10+ default, "Scroll inactive windows when I hover over them".

- One notch is `WHEEL_DELTA` = 120, which the system turns into `SPI_GETWHEELSCROLLLINES` lines (3 by default).
- Amounts: `little` 2, `normal` 5, `lot` 15 notches, configurable in `jarvis_scroll_notches`, to be tuned later.
- Direction: "down" is a positive enigo `length` (a negative wheel delta).
- There is no key-based scroll mode.

**Alt+Tab** is sent as Alt down, Tab click, Alt up. A quick release switches to the most recently used window,
which is the intended "switch window". Holding Alt would leave the switcher open, so never hold it. Windows'
foreground lock does not apply, because the shell does the switching.
**Assumption:** this works from Handy's main thread while the overlay is showing, and the overlay is skipped by
Alt+Tab (it should be a tool window); verify.

**UIPI:** `SendInput` into an elevated (admin) window is silently dropped. So check first, and if the target is
elevated do nothing: `reason=elevated`, the error beep, and the existing `PasteBlockedElevated` notice.

- **Keys:** the target is the foreground window, checked with `utils::foreground_window_is_elevated()`, as
  `paste_with_options` (`clipboard.rs:922`) does.
- **Wheel:** the target is the window under the cursor, so check it with a new `window_under_cursor_is_elevated`
  in `utils.rs` (`GetCursorPos` + `WindowFromPoint`, same elevation test).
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
- **"Jarvis stop" / "Jarvis cancel":** release Ctrl, Shift, Alt and Win unconditionally (5.3).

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
  "jarvis_polite_words": ["please"],
  "jarvis_arm_seconds": 4,
  "jarvis_unmatched": "swallow",
  "jarvis_swallow_max_words": 4,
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
  "jarvis_rate_limit": {"per_minute": 30, "same_action_per_10s": 6, "scroll_per_10s": 10},
  "jarvis_confirm_timeout_ms": 5000,
  "jarvis_confirm_words": ["yes", "confirm", "do it"]
}
```

Notes:

- **`jarvis_unmatched`:**
  - `"swallow"` (default) applies the word limit `jarvis_swallow_max_words`;
  - `"paste"` pastes every unmatched utterance as text.
  - A wake phrase alone always arms, in both modes.
- **Aliases:** "jervis", "travis", "service" and "jarvis's" are candidates only, untested. They stay out of the
  defaults and go into `jarvis_name_aliases` only after section 6 shows they occur.
- **Lists replace defaults:** each list replaces its default, as `send_phrases` does today. A command missing
  from `jarvis_commands` is simply not available, which is the way to turn one off.
- **v1.2 keys:** `jarvis_confirm_*` are read but unused until v1.2. The v1.1 `jarvis_apps`
  (`{"notepad": "C:\\Windows\\notepad.exe", "whatsapp": "shell:AppsFolder\\<AppUserModelID>"}`) is not part of
  v1.

## 5. Safety model

### 5.1 Allowlist only

Actions and keys are a closed set in code; the file maps phrases to them. v1.1 apps launch only from
`jarvis_apps`:

- start each with `std::process::Command::new(path)`, or `explorer.exe shell:AppsFolder\<AUMID>` for store
  apps;
- never pass any spoken text as an argument and never use a shell string.

The rules file is user-writable, but so is everything else this user can run, so it is no escalation. The doc
still says to review `jarvis_apps` like a script.

### 5.2 Confirmation for destructive actions (v1.2, decision 10)

"Jarvis close window" (Alt+F4) does not run at once:

1. It plays `Beep::Confirm` and stores a pending confirmation `{action, window, deadline}`, with the deadline at
   `jarvis_confirm_timeout_ms`.
2. The next utterance within the deadline is the reply.
   - If it is exactly a confirm word (`jarvis_confirm_words`; a wake phrase and "please" are allowed around it),
     the action runs, but only if the foreground window is still the stored one. Otherwise it is cancelled.
   - Any other reply drops the pending action and cancels it, with the error beep. That reply is consumed and
     **never pasted** as dictation, however long it is.
3. Running out of time cancels silently. "Jarvis stop" / "Jarvis cancel" also cancel it (5.3).

In session mode the pending confirmation lives in `WorkerState`. With the single hotkey it is a static in
`jarvis_exec.rs`, and the reply is the next recording. Close tab stays unconfirmed: Ctrl+Shift+T reopens it.

### 5.3 Stop and panic (decision 11)

- **"Jarvis stop" / "Jarvis cancel"** (`Action::Stop`):
  - releases Ctrl, Shift, Alt and Win unconditionally;
  - cancels a pending confirmation and clears an arm.

  It does **not** end a session. It is exempt from the focus guard and the rate limit, so it always runs, and it
  plays no beep.

- **"stop listening"** still ends the session, as today, even inside a command utterance (1.1, step 4).
- **The toggle hotkey and the real Escape** cancel as today. The 3.3 guard only ignores hotkey events during
  our own injection.
- v1 has no long-running actions, so there is nothing else to interrupt.

### 5.4 Logging

At debug level, with codes only (like `send_candidate_rejected`, `voice_rules_file.rs:47`), never the
transcript:

- `jarvis action=new_tab result=done`;
- `jarvis armed` and `jarvis arm_expired`;
- `jarvis unmatched words=<n> result=swallowed|pasted`;
- `jarvis blocked reason=focus_changed|elevated|modifiers_held|rate_limited|not_allowed`;
- `jarvis confirm result=done|cancelled|timeout|window_changed` (v1.2);
- `shortcut_ignored reason=own_injection`.

### 5.5 Rate limit (decision 9)

- At most 30 commands per minute.
- At most 6 of the same command per 10 s.
- Scroll: the six scroll commands share one count and may repeat up to 10 times per 10 s. They still count
  towards the 30 per minute.
- `Stop` is exempt.
- Over a limit, the command is not run: error beep, `reason=rate_limited`.
- This guards against a TV or a video saying "Jarvis scroll down" in a loop.
- The counts are in memory; a session's counts reset when it ends.

### 5.6 Beeps (decisions 1 and 4)

None needs a new asset, and all play even when Handy's audio feedback is off.

- `Beep::Error` is the system sound `MB_ICONHAND` ("Critical Stop") through `MessageBeep`: swallowed, blocked,
  rate-limited or cancelled.
- `Beep::Armed` is a short tone, 880 Hz for 250 ms, through Win32 `Beep`: the wake phrase alone. At 90 ms it was
  inaudible on the owner's laptop, because the audio device clips the start of a sound while it wakes.
- `Beep::Confirm` is the system sound `MB_ICONASTERISK` ("Asterisk") through `MessageBeep`, for v1.2.

**Why the arm beep is a tone.** It first used `MB_OK` ("Default Beep"). In the manual test that sound was
silent, because the owner's sound scheme assigns no sound to "Default Beep"; "Critical Stop" was heard.
Other users can have the same scheme. Win32 `Beep` does not read the sound scheme; since Windows 7 it plays on
the default output device.

- `Beep` blocks for the tone's length, so `system_beep` plays it on a short thread of its own and returns at
  once.
- `Beep` and `MessageBeep` are both in the `windows` feature `Win32_System_Diagnostics_Debug`; `MessageBeep`
  also needs `Win32_UI_WindowsAndMessaging` for its style constants. Both features were already on.
- What each `Beep` sounds like is a pure function (`beep_sound`) with its own unit test, so tests play no
  sound.

With the "No sounds" scheme the error and confirm beeps are silent; the arm tone still plays.

**Known gap:** with Handy's `mute_while_recording` on (off by default), a session mutes the default output
device (`managers/audio.rs`, `apply_mute` calls `IAudioEndpointVolume::SetMute`). The beeps are then silent
during the session. With the single hotkey, Handy unmutes at stop, before the command runs.

### 5.7 Off by default everywhere

`jarvis_enabled` is false, and there are no aliases.

## 6. Mishearing plan

**Collecting data.** History keeps the raw transcript of every utterance, including swallowed and armed ones,
because history is saved before the command branch. Extend `voice/scripts/history_peek.py` with a section D,
"wake-like starts":

- **What it lists:** utterances whose first one to three words match
  `^(hey|hi|ok|okay|yo|what'?s up)?\W*(jarvis|jervis|travis|javis|jarvas|service|davis|harvest|garvis)\b`
  (ignoring case and punctuation);
- **What it prints:** only the first eight words and a count per spelling;
- **Its selftest:** gets these cases.

**What we do with it:**

- **Manual only:** the owner reads section D and adds a spelling to `jarvis_name_aliases` by hand, only if it
  is not a word or name they dictate. "travis" is a real name, so it fails that test for most people. Nothing is
  ever learned or added automatically.
- **Commands misheard after a correct wake** ("Jarvis scroll town") show up as `jarvis unmatched` in the log.
  The fix is to add the phrase to that command's list.

An alternative, not recommended by default: put "Jarvis" in Handy's custom words. `apply_custom_words`
(`audio_toolkit/text.rs:151`) fuzzily corrects similar words (Soundex-based) in all dictation, so "Travis"
would become "Jarvis" everywhere. It is an experiment for the owner, not a default.

## 7. Test plan

### 7.1 Engine unit tests (`voice/rules-engine/tests/jarvis.rs`, Jarvis keys at their defaults)

**Wake and punctuation:**

- "Jarvis scroll down" gives Scroll(+5).
- "jarvis scroll down." gives the same.
- "Hey, Jarvis. Scroll down!" gives Scroll(+5).
- "hey, Jarvis scroll down" gives Scroll(+5).
- "OK Jarvis new tab", "Okay Jarvis new tab", "Yo Jarvis new tab", "Hi Jarvis new tab", "What's up Jarvis new
  tab", "Whats up Jarvis new tab" and "What's up, Jarvis, new tab" written with a curly apostrophe (U+2019) all
  give NewTab.

**Amounts, keys and "please":**

- "Jarvis scroll up a lot" gives Scroll(-15).
- "Jarvis scroll down a little" and "... a bit" give Scroll(+2).
- "Jarvis press enter" gives Press(Enter).
- "Jarvis hit escape" gives Press(Escape).
- "Jarvis press page down" gives Press(PageDown).
- "Jarvis press up arrow" gives Press(Up).
- "Jarvis scroll down please" and "Jarvis, new tab, please." give the command.
- "Jarvis please scroll down" (a leading "please") gives Unmatched.

**Wake only and arming:**

- "Jarvis" alone and "Hey Jarvis." give WakeOnly.
- "Jarvis please" gives WakeOnly.
- With `armed = true`:
  - "scroll down" gives Scroll(+5);
  - "Jarvis new tab" gives NewTab;
  - "thanks" gives Unmatched;
  - "this is a normal sentence" (5 words) gives NotCommand.
- With `armed = false`, "scroll down" gives NotCommand.

**Unmatched and the word limit:**

- Unmatched (1 to 4 words after the wake):
  - "Jarvis press entre";
  - "Jarvis press f4" (not allowed);
  - "Jarvis scroll down and new tab";
  - "Jarvis is my friend".
- NotCommand (5 or more words):
  - "Jarvis open the pod bay doors";
  - "Jarvis is my favourite character in films".
- With `jarvis_swallow_max_words: 2`, "Jarvis press entre now" (3 words) gives NotCommand.
- With `jarvis_unmatched: "paste"`, "Jarvis press entre" gives NotCommand, and "Jarvis" alone still gives
  WakeOnly.

**Not a command:**

- "I told Jarvis about the trip" gives NotCommand.
- "Sounds good. Jarvis new tab." gives NotCommand (decision 8).
- "Hey Travis new tab" gives NotCommand while `jarvis_name_aliases` is empty, and NewTab once it lists
  "travis".
- "Jarvisscroll down" gives NotCommand (no word boundary).
- "Scroll down" (not armed) gives NotCommand.

**Control, stop and config:**

- "Jarvis scroll down. Stop listening." gives Scroll(+5) with `control = StopListening` when `enable_control`
  is set. Without it, "stop listening" counts as 2 words of an unmatched remainder (Unmatched).
- "Jarvis stop" and "Jarvis cancel" give Stop.
- From a config file:
  - an added phrase works;
  - a removed command gives Unmatched;
  - an unknown action id or a wrong type is an error.
- An old rules file with no Jarvis keys loads with the Jarvis defaults.
- `process()` output is unchanged for all existing tests in `tests/rules.rs`.

### 7.2 App tests with a fake injector (`jarvis_exec.rs`, `RecordingInjector` implementing `Injector`)

- **Chords:** `perform(NewTab)` records exactly Ctrl down, T click, Ctrl up. Close tab and switch window record
  the analogous sequences.
- **Wheel:** `perform(Scroll(+5))` records `scroll(5)`; up records a negative value.
- **Release on failure:** a recorder that fails on the second call (T) still sees Ctrl up afterwards. The guard
  releases on error, and on panic in a `catch_unwind` test.
- **Stop:** `perform(Stop)` releases all four modifiers.
- **Rate limiter:**
  - the 7th identical command in 10 s is blocked, but the 7th to 10th scroll are allowed and the 11th is
    blocked;
  - the 31st command in a minute is blocked;
  - Stop is never blocked;
  - commands are allowed again once the window has passed.
- **Arm windows:**
  - session: speech start minus previous speech end, against `jarvis_arm_seconds`;
  - single hotkey: recording start against the deadline.
- **Pure decisions:**
  - the modifiers-held decision;
  - the focus policy per action;
  - the hotkey guard window in `shortcut/handler.rs`.
- **Settings and session state:**
  - `jarvis_enabled` is false by default (next to the existing `voice_rules_are_off_by_default_and_stored_flag_is_read`);
  - `WorkerState` resets `last` after an action report;
  - an arm is used by exactly one utterance;
  - `Stop` does not end the session, and a trailing "stop listening" does.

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
4. **Keys in Notepad:** "Jarvis press enter", "... backspace", "... home", "... page down please".
5. **Arming:** "Jarvis" alone gives the arm beep; then within 4 s, "scroll down" scrolls. "Jarvis", then wait
   5 s, then "scroll down": it is pasted as text.
6. **Unmatched:**
   - "Jarvis open the door" gives the error beep, nothing pasted, and the text is in history;
   - "Jarvis is my favourite character in films" is pasted as text.
7. **Plain text:** "I told Jarvis about the trip" and "Sounds good. Jarvis new tab." are pasted as text.
8. **Session mode:**
   - repeat 1, 2, 4 and 5;
   - "Jarvis" with a pause, then "scroll down" (arming across the cut);
   - "Jarvis press escape": the session must **not** cancel (the 3.3 guard);
   - "Jarvis stop": the session keeps listening;
   - "stop listening": the session ends.
9. **Rate limit:** in a session, "Jarvis new tab" seven times quickly (in a throwaway browser window): the 7th
   gives the error beep.
10. **Elevated window:** run Notepad as administrator, then "Jarvis press enter". Expected: nothing happens, an
    error beep, and the elevated notice.
11. **After everything:** type normally in Notepad and check that Ctrl, Shift and Alt are not stuck. Check that
    the toggle hotkey still works.

## 8. Implementation plan

Nine commits in two batches. Each commit compiles and passes its tests alone. Batch 2 starts only after the
owner has reviewed Batch 1.

### Batch 1: pure, no OS code (commits 1-2)

1. **`feat(engine): parse a Jarvis wake phrase and the v1 command table`**
   - New `voice/rules-engine/src/jarvis.rs`: `Action`, `KeyId`, `CommandParse`, `CommandOutput` and
     `parse_command`.
   - `voice/rules-engine/src/lib.rs`: `mod jarvis`, the re-exports, and the new `Config` fields with their
     defaults.
   - New `voice/rules-engine/tests/jarvis.rs`: the 7.1 parser cases.
2. **`feat(engine): read the Jarvis keys from the rules file`**
   - `voice/rules-engine/src/lib.rs`: `Config::from_json` reads the section 4 keys.
   - `voice/rules-engine/tests/jarvis.rs`: the config cases.
   - `voice/rules-engine/tests/rules.rs`: the doc-sync test (`rules_file_doc_example_is_the_defaults`) follows
     the new example blocks.
   - `voice/docs/RULES-FILE.md`: a Jarvis section, and the complete example with the Jarvis defaults.

**Tests that must pass:**

- `cargo test` in `voice/rules-engine`: the existing 85, unchanged, plus the new Jarvis tests.
- `cargo clippy` there: no new warnings (7 today).
- New code is formatted as rustfmt would, without running `cargo fmt` on the engine (its older code is not
  rustfmt-clean).
- Prettier check on `voice/docs`.
- `cargo test --lib` in `src-tauri`: still 417 passed, 20 ignored. The app builds with the new `Config` fields
  through `..Default::default()` and `..base.clone()`.
- `src-tauri/Cargo.lock` is unchanged.

**Stop and report if:**

- an existing engine test changes result;
- `process()` or `Output` would have to change;
- a new dependency is needed;
- `src-tauri` no longer compiles without an app change;
- a 7.1 case cannot be met without fuzzy matching;
- the doc example cannot equal the defaults.

---

**Batch boundary.** Batch 1 changes only `voice/rules-engine/` and `voice/docs/`, and nothing in the app uses
`parse_command` yet. Stop here for the owner's review.

---

### Batch 2: execution and wiring (commits 3-9)

3. **`feat: backend-only jarvis_enabled setting, off by default`**
   - `src-tauri/src/settings.rs`: the field, its default and its test.
   - `src/bindings.ts`: one line, `jarvis_enabled?: boolean;`, next to `session_mode_enabled`, following the
     **bindings procedure** below.
4. **`feat: Jarvis action executor with a fake-injector test seam`**
   - New `src-tauri/src/jarvis_exec.rs`: `Injector`, the enigo implementation, the release guard, the
     held-modifier wait, the rate limiter, the arm deadline, `system_beep` and the 7.2 tests.
   - `src-tauri/src/lib.rs`: `mod jarvis_exec;`.
   - `src-tauri/src/clipboard.rs`: `with_input`.
   - `src-tauri/src/utils.rs`: `window_under_cursor_is_elevated`.
   - `src-tauri/Cargo.toml`: `windows` features `Win32_UI_Input_KeyboardAndMouse`, plus the `MessageBeep`
     feature if it is not already enabled.
5. **`feat: ignore Handy's own hotkeys while Jarvis injects keys`**
   - `src-tauri/src/shortcut/handler.rs`: the guard in `handle_shortcut_event` and its pure-function test.
6. **`feat: run Jarvis commands from a single recording`**
   - `src-tauri/src/actions.rs`: in `deliver_capture`, detection before post-processing, history still saved,
     execute / arm / swallow on the paste thread, and the beeps.
   - Also `DeliveryContext.armed`, and reading the arm deadline in `TranscribeAction::start`.
7. **`feat: Jarvis commands in session mode`**
   - `src-tauri/src/audio_toolkit/audio/sink.rs`: `Segment.speech_start` and `speech_end`, plus their tests.
   - `src-tauri/src/session.rs`:
     - arm and pending-confirmation state in `WorkerState`;
     - `SessionReport.action`;
     - the per-action focus policy;
     - `Stop` and a trailing stop phrase, with the `WorkerState` tests.
8. **`feat(scripts): -Jarvis switch and wake-like starts in the history peek`**
   - `voice/scripts/voice-rules.ps1`: `-Jarvis`.
   - `voice/scripts/history_peek.py`: section D and its selftest cases.
9. **`docs: Jarvis in the voice-layer README and a manual test plan`**
   - In the fork: `voice/README.md`.
   - In the parent repo, as separate commits:
     - `docs/JARVIS-TEST-PLAN.md` (section 7.3);
     - `patches/` refreshed with `scripts/export-patches.ps1`.

**Bindings procedure (decision 12).** `src/bindings.ts` is regenerated only when a debug build of the app runs
(`lib.rs:840-846`, the specta export), and implementation tasks never run `bun tauri dev`. So for commit 3:

1. Stash the owner's uncommitted `src/bindings.ts` change alone, with a named stash
   (`git stash push -m "owner bindings.ts before jarvis" -- src/bindings.ts`).
2. Add the one generated line by hand, in specta's format.
3. Commit, then tell the owner the stash name. The owner drops or restores it; the task never pops it.
4. The owner's next dev run regenerates the file; it should not differ.

**Tests that must pass:**

- `cargo test --lib` in `src-tauri`: the 417 existing tests still pass, plus the new ones, with 20 ignored.
- `cargo fmt --check` in `src-tauri`.
- `cargo clippy` in `src-tauri`: no new warnings against today's baseline.
- `cargo test` in `voice/rules-engine`: the Batch 1 total, unchanged.
- `python voice\scripts\history_peek.py --selftest`.
- Prettier check on `voice/` and `README.md`.
- `voice-rules.ps1`: a parse check only, never run against the real settings.
- `src-tauri/Cargo.lock` is unchanged: features are not recorded in the lock file.
- Then the owner's manual test plan (7.3).

**Stop and report if:**

- `src/bindings.ts` would need more than the one new line;
- any file outside the list above must change, in particular `handy-keys`, enigo or a vendored crate;
- `Cargo.lock` changes;
- a build starts recompiling transcribe-cpp (the native code): skip that run and report instead;
- an existing test changes result;
- the manual test shows a stuck key, a session cancelled by "Jarvis press escape", or any keystroke reaching
  a window other than the intended one. In that case, also turn Jarvis off (`-Jarvis -Off`).

v1.1, later and separate: open `<app>`, next/previous tab, back/forward, refresh, copy/paste/undo. v1.2: close
window with confirmation (5.2).

**Effort estimate (v1):**

- Batch 1: about 1 day;
- Batch 2: about 3-4 days;
- the owner's manual test: about half a day.

## Decisions

The owner's answers to the design's open questions, and where this note applies them.

1. **"Jarvis" alone** arms the next utterance as a command for about 4 s (`jarvis_arm_seconds`), with a beep.
   This also covers a pause after "Jarvis" in session mode. See 1.1 (`WakeOnly`, `armed`) and 2.1.
   - **Code note:** `Segment` has no timestamps today, so Batch 2 adds them (2.1).
2. **A wake phrase followed by unmatched words** is swallowed with the error beep only if the remainder is up to
   4 words (`jarvis_swallow_max_words`). Longer remainders are pasted as normal text. See 1.1, step 6.
3. **Commands bypass** LLM post-processing and the user's transcription hook. See 1.3.
4. **Error beep:** the Windows system sound, no new asset, played even when audio feedback is off. See 5.6.
   - **Code note:** with `mute_while_recording` on, the beep is silent during a session (5.6).
5. **Scrolling** uses the wheel on the window under the mouse. Notches: a little 2, normal 5, a lot 15,
   configurable and to be tuned later. See 3.4.
6. **Focus guard:** block press, new tab and close tab when focus changed since the utterance started; allow
   scroll and switch window. See 2.2.
7. **A trailing "please"** is allowed (`jarvis_polite_words`). See 1.1, step 5.
8. **Commands after a sentence break** stay plain text in v1; a command must be the whole utterance. See 1.1,
   step 3. A trailing "stop listening" after a command is still honoured, because it is a session control, not
   part of the command (1.1, step 4).
9. **Rate limit:** 30 commands per minute and 6 of the same command per 10 s. Scroll may repeat up to 10 times
   per 10 s; the six scroll commands share one count. See 5.5.
10. **Confirmation replies (v1.2):** any reply that is not a confirm word drops the pending action and cancels
    it; it is never pasted as dictation. See 5.2.
11. **Stop phrase:** "Jarvis stop" and "Jarvis cancel" release any held keys and cancel a pending confirmation;
    "stop listening" still ends the session. See 5.3.
12. **`src/bindings.ts`** is not touched now. The step that changes it stashes the owner's uncommitted change
    first and says so. See the bindings procedure in section 8.
13. **The hotkey guard** (ignore Handy's own hotkeys while we inject keys) is accepted: commit 5, with a test.
    See 3.3.
