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

Everything is **off by default** and has no settings UI yet. With the settings off, Handy behaves as before.
The settings are backend-only keys in Handy's `settings_store.json`: `voice_rules_enabled`,
`session_mode_enabled`, and the session tuning keys `session_silence_ms`, `session_min_speech_ms`,
`session_max_utterance_s`, `session_safety_timeout_s` and `session_focus_guard`.

## Turn it on

Quit Handy first (tray icon, right-click, Quit), because Handy rewrites its settings file while it runs. Then,
from the root of this repository:

```powershell
powershell -ExecutionPolicy Bypass -File voice\scripts\voice-rules.ps1 -On            # formatting + "send"
powershell -ExecutionPolicy Bypass -File voice\scripts\voice-rules.ps1 -Session -On   # session mode
```

`-Off` turns either off again. The script edits `%APPDATA%\com.pais.handy\settings_store.json`, makes a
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

## Building

A clone of this fork builds the same way as Handy (see `BUILD.md`): `bun install`, then `bun tauri dev`. The
rules engine is a path dependency of `src-tauri`, so it builds with the app. To test the engine alone, run
`cargo test` in `voice/rules-engine`.

## Status

Early, for personal use. The voice rules pass their test plan in the dev build. Session mode is implemented
behind its setting, but its voice test plan has not been fully run yet.
