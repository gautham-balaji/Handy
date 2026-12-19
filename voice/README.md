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

Everything is **off by default** and has no settings UI yet. With the settings off, Handy behaves as before.
The settings are backend-only keys in Handy's `settings_store.json`: `voice_rules_enabled`,
`session_mode_enabled`, `jarvis_enabled`, and the session tuning keys `session_silence_ms`,
`session_min_speech_ms`, `session_max_utterance_s`, `session_safety_timeout_s` and `session_focus_guard`.

## Turn it on

Quit Handy first (tray icon, right-click, Quit), because Handy rewrites its settings file while it runs. Then,
from the root of this repository:

```powershell
powershell -ExecutionPolicy Bypass -File voice\scripts\voice-rules.ps1 -On            # formatting + "send"
powershell -ExecutionPolicy Bypass -File voice\scripts\voice-rules.ps1 -Session -On   # session mode
powershell -ExecutionPolicy Bypass -File voice\scripts\voice-rules.ps1 -Jarvis -On    # Jarvis commands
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

## Building

A clone of this fork builds the same way as Handy (see `BUILD.md`): `bun install`, then `bun tauri dev`. The
rules engine is a path dependency of `src-tauri`, so it builds with the app. To test the engine alone, run
`cargo test` in `voice/rules-engine`.

## Status

Early, for personal use. The voice rules pass their test plan in the dev build. Session mode is implemented
behind its setting, but its voice test plan has not been fully run yet. Jarvis commands: implemented; manually
tested by the author on one Windows 11 laptop in single-recording and session mode; other Windows setups and
macOS/Linux untested.
