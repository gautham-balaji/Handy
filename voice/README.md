# The voice layer

This fork of [Handy](https://github.com/cjpais/Handy) adds an offline, hands-free voice layer for dictation.
Handy is the offline speech-to-text app by CJ Pais, used here under the MIT License; Handy's own `LICENSE` and
copyright notices are unchanged. Everything stays on your machine: the rules are plain deterministic code, with
no LLM and no network. English only.

"handy-voice" is a placeholder name. Handy is open source, but its name, logo, icon and brand assets are not, so
the voice layer will get its own name and branding before any release.

Design notes, test plans and the project's status live in
[gautham-balaji/handy-voice](https://github.com/gautham-balaji/handy-voice).

## What it adds

- **Spoken formatting and "send"** (the rules engine in `rules-engine/`): "new line", "new paragraph" and
  "bullet point" become line breaks and bullets, and an utterance that ends in "send" pastes the rest and then
  presses Enter (the auto-submit key). Handy's history keeps the raw transcript.
- **Hands-free session mode**: one hotkey press starts a session that keeps listening; each pause of about
  1.2 s ends an utterance, which goes through the same rules and is pasted. Saying "stop listening", or
  pressing the hotkey again, ends the session.
- **Transcription hook on Windows**: Handy's transcription hook also runs on Windows, as
  `hooks\transcription.exe`, `.cmd`, `.bat` or `.ps1` in Handy's app data folder.
- **Per-paste submit**: a single paste can ask for Enter afterwards, without turning on Handy's global
  auto-submit. The "send" rule uses this.
- **"Jarvis" voice commands**: "Jarvis, scroll down" or "Jarvis, new tab" runs a small, fixed set of commands
  instead of pasting text, in a single recording and in session mode. See [Jarvis commands](#jarvis-commands).
- **Hands-free standby**: Handy listens for "Hey Jarvis" while nobody is dictating, and starts a session when it
  hears it. No hotkey needed. See [Standby](#standby).

Everything is **off by default** and has no settings UI yet. With the settings off, Handy behaves as before.
The settings are backend-only keys in Handy's `settings_store.json`: `voice_rules_enabled`,
`session_mode_enabled`, `jarvis_enabled`, `standby_enabled`, and the session tuning keys `session_silence_ms`,
`session_min_speech_ms`, `session_max_utterance_s`, `session_safety_timeout_s` and `session_focus_guard`.

## Turn it on

Quit Handy first (tray icon, right-click, Quit), because Handy rewrites its settings file while it runs. Then,
from the root of this repository:

```powershell
powershell -ExecutionPolicy Bypass -File voice\scripts\voice-rules.ps1 -On            # formatting + "send"
powershell -ExecutionPolicy Bypass -File voice\scripts\voice-rules.ps1 -Session -On   # session mode
powershell -ExecutionPolicy Bypass -File voice\scripts\voice-rules.ps1 -Jarvis -On    # Jarvis commands
powershell -ExecutionPolicy Bypass -File voice\scripts\voice-rules.ps1 -Standby -On   # standby ("Hey Jarvis")
```

`-Off` turns any of them off again. The script edits `%APPDATA%\com.pais.handy\settings_store.json`, makes a
timestamped backup next to it first, and changes no other key. Session mode only starts when the shortcut's
Activation is set to Toggle; the script warns if it is not.

## The voice-rules file

Optional. `voice-rules.json` in Handy's app data folder changes which words count as "send" and "stop
listening", and fixes phrases the model keeps mishearing. Without it, the built-in defaults apply.

- Normal install and dev build: `%APPDATA%\com.pais.handy\voice-rules.json`
- Portable install: the portable `Data` folder.

Edits apply to the next utterance, with no restart. See [docs/RULES-FILE.md](docs/RULES-FILE.md) for the
format, the defaults and a tuning checklist. `python voice\scripts\history_peek.py --last 300` prints
recent utterances from Handy's history that are worth checking when tuning; it only reads a temporary copy of
the history database.

## Jarvis commands

An utterance that **starts** with a wake phrase followed by a known command runs the command and pastes
nothing. It works in a single recording (press the hotkey, speak, press again) and in session mode.

**Safety.** Jarvis sends real keystrokes and mouse-wheel events to your desktop. It is off by default
(`jarvis_enabled`), and that setting is its only switch. Try it first only in a new Notepad window and a blank
browser tab: never in a real chat, never in a terminal, and never with unsaved work open. To abort, say "stop
listening" or press the toggle hotkey. To turn it off, quit Handy and run `voice-rules.ps1 -Jarvis -Off`.

**Turn it on.** Quit Handy, then run `voice\scripts\voice-rules.ps1 -Jarvis -On` as in
[Turn it on](#turn-it-on). The script warns that Jarvis sends real input; that is expected.

**Wake phrases:** "Jarvis", "Hey Jarvis", "Hi Jarvis", "OK Jarvis", "Okay Jarvis", "Yo Jarvis" and "What's up
Jarvis". Commas and full stops around them do not matter.

**Commands in v1:**

| Say after the wake phrase                                     | Does                                                                                                          |
| ------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------- |
| "scroll down" / "scroll up", optionally "a little" or "a lot" | Turns the mouse wheel 5 notches (2 or 15) over the window **under the mouse pointer**                         |
| "new tab", "close tab"                                        | Ctrl+T, Ctrl+W in the focused window                                                                          |
| "switch window"                                               | Alt+Tab once: back to the window used most recently                                                           |
| "press" or "hit", then a key                                  | Presses one key: enter, escape, tab, space, backspace, delete, the four arrows, home, end, page up, page down |
| "stop" or "cancel"                                            | Releases Ctrl, Shift, Alt and Win; does not end a session                                                     |

One trailing "please" is allowed ("Jarvis, new tab, please").

**What is not a command:**

- A sentence with "Jarvis" anywhere but the start is pasted as usual ("Sounds good. Jarvis new tab.").
- A wake phrase followed by up to 4 words that match no command pastes nothing and plays the error beep.
  Longer sentences ("Jarvis is my favourite character in films") are pasted as text.

**Arming.** "Jarvis" alone pastes nothing, plays the arm beep, and arms the next utterance for 4 seconds: that
one utterance can be a command without the wake phrase ("Jarvis." ... "scroll down."). With a single recording
the 4 seconds run from the arm beep to your next hotkey press; in a session, from the end of "Jarvis" to the start
of the next utterance. In a session a pause after "Jarvis" therefore still works.

**Beeps.** Both play even when Handy's audio feedback is off.

- The **arm beep** is a short tone (880 Hz, 250 ms) that does not depend on your Windows sound scheme.
- The **error beep** is the Windows "Critical Stop" sound: a command was swallowed, blocked or rate-limited.
  With the "No sounds" scheme it is silent.

With Handy's `mute_while_recording` on, a session mutes the system, and both beeps are silent until it ends.

**Built-in guards:**

- In a session, "press", "new tab" and "close tab" are dropped if the focused window changed after you started
  speaking.
- Nothing is sent to an administrator window.
- Nothing is sent while Ctrl, Shift, Alt or Win is still held down.
- Commands are rate-limited.
- Handy ignores its own hotkeys while Jarvis is sending keys, so "Jarvis press escape" does not cancel a session.

**Changing the words.** The `jarvis_*` keys in the voice-rules file set the wake phrases, the command phrases,
the key names, the scroll amounts, the arm time and the rate limits. See
[docs/RULES-FILE.md](docs/RULES-FILE.md#jarvis-voice-commands). The design is in
[docs/design/jarvis-commands.md](docs/design/jarvis-commands.md).

## Standby

In standby, Handy keeps the microphone open while nobody is dictating and waits for "Hey Jarvis". It is **off by
default** (`standby_enabled`), for Windows and English only, and still being tested.

**How it differs from a hotkey session.** A hotkey session starts when you press the hotkey and pastes everything
you say. Standby listens all the time, pastes nothing, and acts only on the phrases below. The hotkey works as
before while standby is on: it takes the microphone, and standby comes back when the dictation ends.

**Turn it on.** Quit Handy, then run these from the root of this repository. The commands in standby need Jarvis
commands to be on; "Hey Jarvis" and "Jarvis, stop listening" work without them.

```powershell
powershell -ExecutionPolicy Bypass -File voice\scripts\voice-rules.ps1 -Jarvis -On
powershell -ExecutionPolicy Bypass -File voice\scripts\voice-rules.ps1 -Standby -On
```

Standby starts the next time Handy starts. To turn it off, quit Handy and run the script with `-Standby -Off`.

**What you can say:**

| Say in standby                                          | Does                                                                          |
| ------------------------------------------------------- | ----------------------------------------------------------------------------- |
| "Hey Jarvis", or "Jarvis, start listening"              | Starts a session. **Wait for the start beep**, then dictate                   |
| "Jarvis, stop listening"                                | Pauses standby and closes the microphone, until you resume it from the tray   |
| "Jarvis, scroll down" (or up, "a little", "a lot")      | Scrolls the window under the mouse pointer                                    |
| "Jarvis, switch window"                                 | Goes back to the window used most recently                                    |
| "Jarvis, press" an arrow, page up, page down, home, end | Presses that key                                                              |
| "Jarvis, stop"                                          | Releases Ctrl, Shift, Alt and Win                                             |
| "Jarvis" alone                                          | Plays the arm beep; the next utterance can then be a command without "Jarvis" |

These are the safe set. Any other command ("Jarvis, close tab", "Jarvis, press enter") plays a low error tone and
does nothing, as does "Jarvis" followed by up to 4 words that match no command. Everything else is ignored. Each
phrase must be the whole utterance: "Hey Jarvis, take a note: buy milk" does nothing.

**A session started by voice** works like a hotkey session, and "stop listening" ends it and returns to standby. It
starts whether or not session mode is on. It differs in two ways:

- The word "send" is pasted as text and Handy's auto-submit is ignored, so no paste is followed by Enter. "Jarvis,
  press enter" does work there, like every other command.
- It ends by itself after 300 seconds with no speech.

**Privacy.** The microphone is open for as long as standby listens. Speech that is not a wake phrase or a command is
also turned into text, on this computer, to find out whether it is one, and is then discarded. Utterances longer than
4.5 seconds are dropped without that step.

- **Nothing heard in standby is saved:** no audio, no text, no history entry, and nothing goes to the transcription
  hook or to post-processing.
- **The log gets no words.** It gets codes ("standby paused", "session started") and, every 10 minutes, one line of
  counters.
- **A session is ordinary dictation,** so what you say in one is in Handy's history, as always.

**How you can tell that it listens:**

- a small "Standby" pill stays on the screen, even with Handy's overlay set to None;
- the tray shows the recording icon, with the tooltip "Standby: listening for "Hey Jarvis"";
- Windows shows its own microphone icon.

If the pill cannot be shown, standby turns off. While it is paused, the microphone is closed (unless Handy's
always-on microphone is on), the pill is gone, and the tray shows the normal icon with the tooltip "Standby paused".

**Pause and resume.** The "Standby" item in the tray menu pauses and resumes it. A pause you made, by voice or from
the tray, lasts until you click that item. With Handy's tray icon off there is nothing to click, and standby comes
back only when Handy is restarted.

Standby also pauses by itself and resumes when the cause is gone:

| Pauses                                                              | By default | Key in `voice-rules.json`     |
| ------------------------------------------------------------------- | ---------- | ----------------------------- |
| while another app records from the default microphone, as in a call | on         | `standby_pause_when_mic_busy` |
| during fullscreen games and presentations                           | on         | `standby_pause_fullscreen`    |
| on battery                                                          | off        | `standby_pause_on_battery`    |
| after a number of hours without a wake or a command                 | off        | `standby_max_hours`           |
| while the computer is locked, and briefly after sleep               | always     | none                          |
| while the microphone does not work                                  | always     | none                          |

The one after a number of hours is the exception: it lasts until you resume. The phrases, the safe set and the limits
are keys in the same file. See [docs/RULES-FILE.md](docs/RULES-FILE.md#hands-free-standby-still-being-tested).

**Sounds.** Rising tones: standby listens (again). Falling tones: you paused it, it had to stop, or the microphone
failed. The other automatic pauses are silent. One high tone is the arm beep, and one low tone means a command was
refused or not understood.

**Known limits:**

- A video or a person that says "Hey Jarvis" as a sentence of its own starts a session, and the session pastes what it
  hears into the focused window. The start beep and the overlay are the sign. Say "stop listening" or press the hotkey.
- A program that always records, such as a noise-cancelling service, keeps standby paused.
  `"standby_pause_when_mic_busy": false` turns that check off.
- A program that records from a microphone other than the default one is not noticed.
- Windows often does not report a fullscreen video in a browser as fullscreen, so standby keeps listening.
- A microphone that is muted after standby has heard a sound goes unnoticed.
- The speech model stays in memory while standby listens. What standby costs in CPU, memory and battery has not been
  measured yet: see the
  [measurement plan](docs/design/standby-wake.md#8-measurement-plan-the-point-of-stage-a).

The design is in [docs/design/standby-wake.md](docs/design/standby-wake.md).

## Building

A clone of this fork builds the same way as Handy (see `BUILD.md`): `bun install`, then `bun tauri dev`. The
rules engine is a path dependency of `src-tauri`, so it builds with the app. To test the engine alone, run
`cargo test` in `voice/rules-engine`.

## Status

Early, for personal use. The voice rules pass their test plan in the dev build. Session mode is implemented
behind its setting, but its voice test plan has not been fully run yet. Jarvis commands: implemented; manually
tested by the author on one Windows 11 laptop in single-recording and session mode; other Windows setups and
macOS/Linux untested. Standby: implemented, with unit tests; its manual test plan has not been run yet.
