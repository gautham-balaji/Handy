# Design: hands-free standby ("Hey Jarvis" starts a session)

Status: Batches 1 to 3 are implemented, off by default (`standby_enabled`). The decisions are in 12.1, and what was
built differently is in 12.4 to 12.6. **Next: the owner measures (section 8) and tries the automatic pauses.**
Based on `voice-layer` with Jarvis v1 built and manually tested.
Citations are `file:line` under `handy-upstream/src-tauri/src/` unless another root is named. Items not checked
against code or on the owner's laptop are marked **Assumption**; section 12.3 lists them all.

Related notes: `docs/design/session-mode.md` and `docs/design/owner-decisions.md` in the parent repo, and
`voice/docs/design/jarvis-commands.md` in this repo ("the Jarvis note"). "Decision N" with "(12.1)" is a decision in
this note; "owner decision N" is one in `owner-decisions.md`.

## Goal and approach

No hotkey needed. Standby keeps the microphone open while nobody dictates:

- "Hey Jarvis" starts a dictation session, exactly like the toggle hotkey does today with session mode.
- "Stop listening" ends that session and returns to standby.
- In standby, a full command such as "Jarvis, scroll down" runs directly, without starting a session.

Offline, English only, off by default, one explicit switch (`standby_enabled`).

**Stage A** (this note) reuses what exists: the Silero VAD and segmenter cut speech bursts, the already-loaded ASR
model transcribes only short bursts, and the engine's Jarvis parser decides. Idle cost is **measured** before
anything else is built on it (section 8).

**Stage B** (a dedicated always-on keyword spotter) is a possible later optimisation. This note only defines its
seam (section 7).

## 1. State machine

### 1.1 States

| State       | Microphone                                                | What runs                                                   | Indicator                                              |
| ----------- | --------------------------------------------------------- | ----------------------------------------------------------- | ------------------------------------------------------ |
| **Off**     | as today (on demand)                                      | nothing new                                                 | as today                                               |
| **Standby** | open, standby sink                                        | VAD + segmenter; ASR only on candidate bursts (section 2)   | standby pill + tray "standby" + Windows mic icon       |
| **Busy**    | a normal recording owns it                                | a single recording or its processing (hotkey)               | as today (recording / transcribing)                    |
| **Session** | a session recording owns it                               | the existing session worker (`session.rs:553-635`)          | as today (session overlay, start and end beeps)        |
| **Paused**  | **closed** (unless the user's own `always_on_microphone`) | nothing; the supervisor (4.4) waits for the reason to clear | tray "standby paused" only; no overlay (mic is closed) |

Busy and Session are the existing coordinator stages `Recording`/`Processing` (`transcription_coordinator.rs:155-159`).
Standby adds no coordinator stage: **standby owns the microphone only while the coordinator is `Idle`**. This one
invariant keeps every existing path unchanged:

- Any recording start takes the microphone from standby first (2.4).
- Standby resumes when the coordinator is `Idle` again (after `FinishGuard` sends `ProcessingFinished`,
  `actions.rs:156-168`, `transcription_coordinator.rs:542-556`).

Paused carries a set of reasons: `Voice`, `Tray`, `Battery`, `Locked`, `Asleep`, `MicBusy`, `Fullscreen`,
`MicError`, `Timeout`. Standby resumes only when the set is empty.

### 1.2 Transitions

| From               | Trigger                                                                                              | To              | Feedback                                                                                         |
| ------------------ | ---------------------------------------------------------------------------------------------------- | --------------- | ------------------------------------------------------------------------------------------------ |
| Off                | Handy starts with `standby_enabled`, model loaded, indicator shown                                   | Standby         | standby-on tone (1.5), standby pill, tray state                                                  |
| Off                | model fails to load, or the overlay window is missing                                                | Off             | existing model-load notice; log `standby refused reason=...`; never listen without the indicator |
| Standby            | toggle hotkey press                                                                                  | Busy or Session | as today; the standby pill is replaced by the recording overlay                                  |
| Standby            | "Hey Jarvis" (a start phrase, 1.4)                                                                   | Session         | the session's own start beep and overlay (`session.rs:468-485`), as with the hotkey              |
| Standby            | "Jarvis, scroll down" (wake + allowed command)                                                       | Standby         | the action; no sound on success; error tone (1.5) when blocked                                   |
| Standby            | "Jarvis" alone, with `jarvis_enabled` on                                                             | Standby (armed) | arm tone (1.5)                                                                                   |
| Standby            | "Jarvis, stop listening" (a pause phrase)                                                            | Paused(Voice)   | standby-off tone (1.5); pill hides; mic closes; tray "standby paused"                            |
| Standby            | lock / sleep / other app records / fullscreen / mic error / battery (only if turned on)              | Paused(reason)  | standby-off tone only for `MicError` (with the existing notice); silent for the others           |
| Busy               | pipeline drained (`ProcessingFinished`), coordinator `Idle`                                          | Standby         | standby pill returns; no tone                                                                    |
| Session            | "stop listening", hotkey press, idle timeout (6.2: 300 s if voice-started, else only if set), cancel | Standby         | the session's end beep (as today), then the standby pill; no extra tone                          |
| Paused(auto)       | every auto reason cleared, coordinator `Idle`                                                        | Standby         | standby-on tone                                                                                  |
| Paused(Voice/Tray) | tray "Resume standby"                                                                                | Standby         | standby-on tone                                                                                  |
| any                | `standby_enabled` set false (tray item, settings UI later; script needs Handy closed)                | Off             | pill hides, mic closes, tray as today                                                            |

`Paused(Voice)` and `Paused(Tray)` stay paused until the user resumes; a restart of Handy starts in Standby again
(the pause is runtime state, not a setting). With the tray icon off (`show_tray_icon` false or `--no-tray`,
`tray.rs:800-801`) there is nothing to resume from, so a restart is the only way back. The README must say so.

### 1.3 The toggle hotkey

**The hotkey works exactly as today in every state**, and standby is turned on and off separately.

- **Standby:** a press starts what it starts today: a session with `session_mode_enabled` and Toggle activation
  (`session.rs:56-62`, `actions.rs:1186-1187`), otherwise a single recording. When it finishes, standby resumes.
- **Session (voice- or hotkey-started):** a press ends the session as today (`actions.rs:1345`), then standby
  resumes.
- **Paused / Off:** as today.

Turning standby on and off is separate from the hotkey:

- the persisted switch `standby_enabled` (script `-Standby`, later the settings page);
- a tray check item "Standby" (pause and resume at runtime);
- "Jarvis, stop listening" to pause by voice.

A dedicated hotkey binding (`toggle_standby`, unbound by default) is possible later. It needs frontend work for
the binding UI, so it is not in v1.

### 1.4 Phrase table

| Utterance (whole utterance, after the v1 normalisation)  | In Standby                                                         | In a Session (unchanged from v1)                           |
| -------------------------------------------------------- | ------------------------------------------------------------------ | ---------------------------------------------------------- |
| "Hey Jarvis"                                             | **start a session**                                                | wake phrase alone: arm the next utterance                  |
| "Jarvis, start listening", "Hey Jarvis, start listening" | start a session                                                    | Unmatched (2 words): error beep, nothing pasted            |
| "Jarvis" alone (also "OK Jarvis", "Hi Jarvis", ...)      | **arm** the next standby utterance                                 | arm                                                        |
| "Jarvis, scroll down" (wake + command)                   | run it, if in the standby safe set (6.3)                           | run it                                                     |
| armed, then "scroll down"                                | run it (safe set)                                                  | run it                                                     |
| "Jarvis, stop listening"                                 | **pause standby** (mic closes)                                     | Jarvis note 1.1 step 4: ends the session (back to Standby) |
| "stop listening" (no wake)                               | discard                                                            | ends the session                                           |
| "Jarvis, stop" / "Jarvis, cancel"                        | release modifiers (v1 `Stop`)                                      | release modifiers                                          |
| wake + 1 to 4 unmatched words                            | error tone (1.5), discard                                          | error beep, nothing pasted                                 |
| anything else                                            | **discard** (never pasted, never stored)                           | dictation as today                                         |
| "start listening" (no wake)                              | discard by default; opt-in by adding it to `standby_start_phrases` | dictation                                                  |

**Rule (decision 1, 12.1): "Jarvis" alone only arms, in every state. "Hey Jarvis" starts a session, from Standby.**
Inside a session there is nothing to start, so "Hey Jarvis" arms there as in v1.

Arming needs `jarvis_enabled`, as in v1 (`session.rs:327`, `actions.rs:293-296`). With Jarvis commands off, "Jarvis"
alone, commands and unmatched words are discarded silently in Standby. Start and pause phrases work either way.

Why not let "Jarvis" alone start a session:

- **The arming conflict.** In a session, "Jarvis" alone arms (Jarvis note 2.1). The fix for a pause after the wake
  word ("Jarvis ... scroll down") depends on that. If "Jarvis" alone started a session from Standby, the same
  words would scroll in a session but, from Standby, open a session and **paste** "Scroll down." into the focused
  window. The meaning would depend on invisible state.
- **Session start is the riskiest standby action.** A session pastes whatever it hears into the focused window,
  including a TV's speech. It deserves the stronger, two-word phrase. "Jarvis" alone is common in films and
  videos (Marvel's JARVIS), so it must never do more than arm.

Considered and rejected: arming the first utterance after a voice start, so that "Hey Jarvis ... scroll down"
scrolls. That would also swallow a short first dictation ("Hey Jarvis ... buy milk" is 2 unmatched words). The rule
stays simple: "Hey Jarvis" means dictate; for a command, say "Jarvis, scroll down" or "Jarvis ... scroll down".

A start phrase must be the **whole** utterance. "Hey Jarvis, take a note: buy milk" is a wake phrase with 5 unmatched
words, so it is NotCommand and is discarded in Standby. The UX rule, shown in the README: say "Hey Jarvis", wait for
the start beep, then speak. Section 2.4 keeps words spoken a little early.

### 1.5 Sounds

**Every sound must last at least about 200 ms, or be a short chirp of at least that total length.** The owner's
laptop clips the start of a sound while the audio device wakes: a 90 ms Win32 `Beep` was inaudible there, and a
300 ms one was loud.

| Sound                | Proposed                                             | Length     | Today                                                                      |
| -------------------- | ---------------------------------------------------- | ---------- | -------------------------------------------------------------------------- |
| Arm                  | 880 Hz, steady                                       | 250 ms     | in the code since the arm tone fix (`jarvis_exec.rs:643-644`)              |
| Session start        | the theme's start sound, as today (`session.rs:479`) | 560-580 ms | unchanged: marimba about 580 ms, pop about 562 ms                          |
| Session end          | the theme's stop sound, as today (`session.rs:660`)  | 530-790 ms | unchanged: marimba about 788 ms, pop about 529 ms                          |
| Standby on / resumed | rising chirp, 523 Hz then 784 Hz                     | 2 x 150 ms | new                                                                        |
| Standby off / paused | falling chirp, 784 Hz then 523 Hz                    | 2 x 150 ms | new                                                                        |
| Error (in standby)   | 330 Hz, steady                                       | 400 ms     | v1 plays the Windows "Critical Stop" sound (`MessageBeep`), length unknown |

- **The arm tone** was 90 ms in the code until the arm tone fix (880 Hz, 250 ms). A unit test keeps it at 200 ms or more.
- **The error tone** is new for standby only. `MessageBeep` plays whatever the user's sound scheme sets, which can be
  short or silent. Sessions and single recordings keep the v1 sound, because nothing may change while
  `standby_enabled` is false (section 11). `jarvis_exec::run` plays the v1 error sound itself
  (`jarvis_exec.rs:581`, `:599`), so it must be told when a command came from standby.
- **A custom sound theme** can be any length; Handy does not check it.
- All tones play on their own thread, as the arm tone does. A chirp is two `Beep` calls in a row on one thread.
- **Assumption:** a pure tone from the laptop speakers is not taken for speech by Silero while the standby
  microphone is open. If it is, the segment is discarded, but it must not use up the arm. Manual test: 10.3 case 3.

## 2. Audio path in standby

### 2.1 Reusing the session recording without a session

Today a session is one long recording whose `CaptureSink` cuts utterances (`sink.rs:179-204`, `:245-291`) with the
pure `Segmenter` (`audio_toolkit/segmenter.rs`). They go to a worker over an unbounded `mpsc` channel
(`session.rs:433`, `:553`). Standby uses the same sink in segmenting mode, with its own config, receiver and
worker.

The audio manager allows one sink at a time: `start_recording` refuses unless `RecordingState::Idle`
(`managers/audio.rs:1186-1189`). Proposed changes in `managers/audio.rs`:

- **A new state `RecordingState::Standby`** (`:364-368`). `set_state` derives `recording_active` from
  `Recording | Stopping` only (`:1150-1159`), so `is_recording()` (`:1461-1468`) stays **false** in standby.
  - The coordinator's start check (`transcription_coordinator.rs:806-808`) and the UI polls are unchanged.
  - The model idle watcher, which keeps the model alive only while `is_recording()`
    (`managers/transcription.rs:332-340`), needs its own hold (4.1).
- **`start_standby(capture: StandbyCapture)` and `stop_standby()`:**
  - They open the stream like `start_recording` (`:1203`) and lend the VAD (`:853-876`).
  - They start a sink built with `with_segments(standby_config, tx, probe)` plus a new `quiet` flag (2.6).
  - `stop_standby` uses `collect_recording` (`:1083-1119`) to get the detector back. It never bumps
    `cancel_generation` (unlike `cancel_recording`, `:1471-1501`).
- **The stream stays open while standby is active**, as `MicrophoneMode::AlwaysOn` keeps it (`:371-374`, `:650-687`).
  Otherwise `stop_recording` closes it in on-demand mode after every dictation (`:1442-1448`), and standby would
  reopen it each time (hundreds of ms; Bluetooth longer). Paused closes it unless the user's own
  `always_on_microphone` is on (`settings.rs:442-443`).
- **The takeover:** `start_recording` accepts `Standby` as well as `Idle`. It stops the standby sink first, under
  the same `state` lock, so a hotkey press and a standby transition cannot race (2.4).

Considered and rejected: re-routing one sink between a standby consumer and a session consumer without stopping
it. It avoids the stop/start gap, but `session::start`/`stop_if_live` (`session.rs:421-521`, `:647-711`) would no
longer own their recording. The coordinator would need a recording stage with no recorder start. The change is
much larger for a gap of a few tens of ms (**Assumption**, 2.4).

### 2.2 Standby segmenter config

| Key                        | Default | Why                                                                                                                                                                                                                                                                                                                                                                                |
| -------------------------- | ------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `standby_silence_ms`       | 800     | Cut latency for commands and wakes. Session mode uses 1200 (owner decision 1); standby can be shorter because wake utterances are short. It must stay above the 450 ms offline hangover (`vad/mod.rs:6`). It is also long enough that continuous background speech (pauses of 300-700 ms between sentences) merges into long segments, which the cap rejects without transcribing. |
| `standby_min_speech_ms`    | 300     | Same as `session_min_speech_ms`: clicks and coughs become `Cut::Blip` and are dropped (`segmenter.rs:61-63`).                                                                                                                                                                                                                                                                      |
| `standby_max_utterance_ms` | 4500    | The length cap (2.3). Used as the segmenter's `max_utterance_ms`.                                                                                                                                                                                                                                                                                                                  |

VAD backend and threshold stay as configured (Silero 0.3 by default, `managers/audio.rs:23`, `settings.rs:347`).
The policy is `VadPolicy::Offline`, the 450 ms hangover the segmenter counts on, as sessions use (`session.rs:451-452`).

### 2.3 The length cap and which segments are candidates

Wake and command utterances are short:

- "Hey Jarvis" is about 0.6-0.8 s.
- The longest default command phrase is "What's up Jarvis, press page down please", 7 words. At a slow 2.5 words
  per second that is 2.8 s.
- Add the 450 ms pre-roll and the 450 ms hangover the sink keeps (`vad/mod.rs:5-6`): 3.7 s of samples.

A cap of **4.5 s of samples** leaves a margin for slow speakers. Anything longer is not a wake or command
utterance. The cap is configurable for users who add longer phrases.

A segment is a **candidate**, and only then transcribed, when all of these hold:

1. **It was cut by `Cut::Pause`** (`segmenter.rs:53-64`), not `MaxLength` or `HardCut`. Those mean it ran past the
   cap; it is dropped untranscribed. `Segment` carries the cut as `cut: Option<Cut>` (12.4).
2. **It does not continue a long utterance.** A segment that follows a `MaxLength`/`HardCut` cut is dropped only if it
   begins within `standby_silence_ms` (800 ms) of the previous segment's `speech_end`.
   - Then it is the rest of the long utterance. The wake phrase must start the utterance (Jarvis note decision 8), so
     it is dropped too.
   - If it begins later, it **is** a candidate: the owner talked, then was quiet, then said "Hey Jarvis".
   - The first segment since standby started, and one that follows a `Pause` cut, continue nothing.
   - The gate takes the answer as a boolean, `continues_long_speech`. The worker (Batch 2) computes it from the gap
     between the previous `speech_end` and this `speech_start`.
   - `speech_end` includes the detector's 450 ms hangover, so the pause the owner must leave after long speech is about
     1.2 s.
3. **It is fresh:** it is picked up within `STANDBY_STALE_MS` = 2000 ms of its `speech_end` (`sink.rs:95-97`). A
   command must run when it was said, not 10 s later behind a queue.
4. **The rate limit allows it** (4.3).

Samples up to `max_utterance_ms` + `HARD_CUT_GRACE_MS` (5 s, `segmenter.rs:14`) can sit in memory before a long
segment is dropped. That is at most 9.5 s x 16 kHz x 4 bytes = 608 KB, never written anywhere.

### 2.4 Pre-roll and the handover after "Hey Jarvis"

- **Within an utterance:** the smoothed VAD keeps 450 ms of pre-roll at each speech onset (`vad/mod.rs:5`). It is
  not reset between segments of one recording (`sink.rs:174-178`). The first syllable of "Hey" is kept.
- **Between "Hey Jarvis" and the session:** the wake segment is cut 800 ms after speech ends. It takes about
  0.3 s to transcribe (**Assumption**), then the coordinator starts the session.
  - Words the user starts saying in that window are in the standby sink's buffer, not yet cut.
  - The takeover (2.1) gets them from `finish()` (`sink.rs:213-236`) and **seeds the session sink** with them: the
    session's first segment starts with those samples, and its segmenter is told they were speech.
  - So an utterance that straddles the switch arrives whole, as one segment, rather than split mid-word.
- **The gap.** Between `recorder.stop()` and the next `recorder.start()`, handy-recorder consumes and discards
  idle audio (`handy-recorder-0.1.2/src/capture/delivery.rs:29-36`). The gap is the time of one stop/start on an
  open stream: **Assumption: tens of ms**, to be measured with the debug log timestamps.
- **The hotkey takeover never seeds.** Pre-press standby audio was not meant for dictation; it is dropped, exactly
  as today, where nothing before the press is recorded.
- **The session's new sink resets its detector** (`sink.rs:141-154`), so the session starts with an empty pre-roll.
  The seed covers what was said before the switch.

### 2.5 What the standby worker does with each segment

One thread, `voice-standby`, receives segments in order:

1. **Drop it unless the controller is in Standby.** A segment that raced a takeover or pause is dropped.
2. **Drain the channel and keep only the newest candidate.** Older ones are stale by definition while the model
   was busy (2.6).
3. **Gate** it (2.3, 4.3). If it is skipped, count the reason (3.2) and drop it.
4. **Transcribe** it with `tm.transcribe_discreet(pad_short_recording(samples))`, a new method (3.1).
   `pad_short_recording` pads clips under 1 s to 1.25 s, as every recording is (`managers/audio.rs:342-351`).
5. **Parse** it with `voice_rules::parse_standby(&text, &config, armed)` (engine, section 9), which returns one of
   `StartSession`, `PauseStandby`, `Arm`, `Command(Action)`, `Unmatched` or `Discard`.
6. **Act:**
   - `StartSession`: `coordinator.notify_voice_start()` (2.7).
   - `Command(a)`: run it only if `jarvis_enabled` is on, `a` is in the standby safe set (6.3), and the per-action focus
     policy allows it. The policy is `command_allowed` with the onset window from the sink's probe, as sessions do
     (`session.rs:87-94`, `sink.rs:100-103`). The action runs through `jarvis_exec::run` on a `jarvis` thread, as
     `deliver_jarvis` does (`actions.rs:614`); the v1 rate limiter and preflight apply.
   - `Arm`: only with `jarvis_enabled` on; arm from `speech_end` for `jarvis_arm_seconds`, measured on speech times
     as in sessions (`session.rs:327-357`).
   - `PauseStandby`: pause with reason `Voice`.
   - `Unmatched`: the error tone (1.5), only with `jarvis_enabled` on.
   - `Discard`: nothing.
7. **Drop the text and the samples** (end of scope). Neither is copied anywhere (section 3).

The worker never calls `deliver_capture` (`actions.rs:197`). That path saves a WAV before it transcribes
(`:229-243`), writes history (`:309-316`, `:358-370`), runs the user's hook (`:374-384`, an external program that
receives the text) and may post-process through an LLM endpoint (`:332-349`). None of that may see standby audio.

### 2.6 Audio that arrives while the model is busy

- The sink runs on handy-recorder's delivery thread and only sends `Segment`s on an unbounded channel
  (`sink.rs:278-290`). A slow transcription never stalls capture.
- The recorder's ring holds 2 s (`handy-recorder-0.1.2/src/capture/engine.rs:32`). Only a stalled delivery thread
  could overflow it, and VAD runs inline there as it does today.
- The worker handles one segment at a time. While it is busy, new segments queue. Step 2 then drops all but the
  newest, and the freshness rule (2.3 item 3) drops that one too if it waited more than 2 s.
- So a burst of background speech costs at most one transcription per rate-limit token (4.3), not one per segment.

### 2.7 Voice start in the coordinator

Add `Command::VoiceStart` next to `Command::EndSession` (`transcription_coordinator.rs:210-222`). On the coordinator
thread:

- **Ignored unless `Stage::Idle`.** Log `standby voice_start ignored stage=...` (codes only).
- **In `Idle`:** `begin_recording("transcribe", "voice", now, locked = true)` (`:570-583`), so the session is a
  locked recording, as a toggle session is.
  - The resulting `Effect::Start` gains `voice: bool`.
  - `run_effect` (`:776-796`) calls a new `session::start_voice(app, "transcribe")` instead of going through
    `ACTION_MAP`. A voice start is always a session, whatever `session_mode_enabled` and the activation say
    (decision 2, 12.1). It must not go through `session::applies` (`actions.rs:1186`), which requires both.
  - `post_process` is false: the plain "transcribe" binding.
- **Every later step is the existing session path:** `EndSession` on "stop listening"
  (`transcription_coordinator.rs:667-675`, `session.rs:616-621`), the hotkey ending it as a locked recording
  (`:530-540`), and cancel (`utils.rs:287-295`).
- **The idle hook.** After every command it handles, the coordinator thread checks `stage == Idle` with no pending
  press. Then it calls `standby::resume_if_enabled(&app)`, which is idempotent: a no-op if already in Standby,
  Paused, or Off.
  - Starting and resuming standby therefore happen on one thread, after the pipeline drained.
  - **Assumption:** a press of a PushToTalk or HoldOrToggle binding during a voice-started (locked) session ends it
    as a toggle press would. `on_input` treats a locked recording as not hold-to-talk (`:302-318`). A coordinator
    unit test must pin this down.

## 3. Privacy

### 3.1 The rule

**In standby, speech that is not a wake or command utterance is transcribed only to be discarded.**

- **Nothing stored or logged:** no transcript and no audio of a non-wake segment is stored, logged at any level
  (debug included), put in history, sent to the hook or post-processing, or shown in the UI.
- **Wake and command utterances:** these may be logged only as codes, for example
  `standby wake result=session_started` or `jarvis action=scroll result=done` (the existing v1 lines, Jarvis note
  5.4). Never their text.

**Why:**

- Standby hears everything said near the laptop: calls, conversations, a TV.
- The user did not ask for any of it to be written down. A wake word is consent for what follows it, not for what
  came before.
- Anything on disk (WAV files, `history.db`, `handy.log`) outlives the moment and can be read by any program
  running as the user.

**Where the existing code would leak, and what standby must do instead:**

| Leak in the existing path                                                                                                | Standby instead                                                                                           |
| ------------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------- |
| `deliver_capture` saves the WAV before transcribing (`actions.rs:229-243`) and writes history (`:309-316`, `:358-370`)   | never called from standby (2.5)                                                                           |
| `deliver_capture` logs `Transcription completed ... '{text}'` at debug (`actions.rs:285-289`)                            | not called                                                                                                |
| `TranscriptionManager::complete` logs `Transcription result: {text}` at **info** (`managers/transcription.rs:1058-1061`) | new `transcribe_discreet`: same decode, no text log, no per-run info lines, no `maybe_unload_immediately` |
| `utils::redact_text` returns the **full text in debug builds** (`utils.rs:17-23`), and the dev build is a debug build    | standby code never formats text into a log line, redacted or not                                          |
| the file log target writes to `handy.log` in the log dir, 500 kB, one rotation kept (`lib.rs:860-894`)                   | so any debug line above would reach disk; hence "no text at any level"                                    |
| per-segment debug lines in the sink (`sink.rs:267`, `:272-277`)                                                          | the sink's `quiet` flag suppresses them                                                                   |
| per-run `Transcription language: ...` info line (`managers/transcription.rs:1153-1157`)                                  | suppressed in discreet mode                                                                               |

Language detection does not run for English-only use. `finish_text` (custom words, filler words) runs in memory and
is kept, so standby and dictation hear the same words.

### 3.2 Logging allowed in standby

- **State changes:** `standby state=standby|paused reason=...|off`.
- **Wakes and commands:** `standby wake result=session_started|ignored` and the v1 `jarvis ...` lines.
- **One aggregate line every 10 minutes, numbers only:**
  `standby stats segments=N blips=N skipped_long=N skipped_stale=N rate_limited=N transcribed=N wakes=N commands=N unmatched=N`.
  There is no per-segment line, so the log does not record when someone was talking.

**Structural guarantee:**

- The standby worker logs through one function, `standby_log(code: &'static str, numbers: &[(&'static str, u64)])`,
  which cannot take a `String`.
- The worker's type holds no `HistoryManager` and no WAV writer, so it cannot store anything.

### 3.3 What is saved when a session starts

- The "Hey Jarvis" utterance itself is a control phrase: **not saved** (no WAV, no history), only the code line.
- The session it starts is a normal session: each utterance goes to history with its WAV, exactly as a hotkey
  session (`session.rs:553-635`). The user asked to dictate.
- Direct commands in standby: **not saved either** (decision 9, 12.1). v1 saves a command's raw text in
  history for mishearing data (Jarvis note 6), but standby commands should not grow history at all. The aggregate
  counters show how often wakes or commands go wrong.

### 3.4 What the user sees while standby is on

The user must never be listened to without a visible sign. **Invariant: the controller shows the indicator before
it starts the standby sink and hides it only after the sink has stopped.** If the indicator cannot be shown (no
`recording_overlay` window), standby does not start.

- **Overlay:** a new, small, persistent "standby" pill state, shown even with `overlay_style` None, as the session
  overlay is (`overlay.rs:826-849`, owner decision 12).
  - It needs a frontend change: the `OverlayState` union and its rendering in `src/overlay/RecordingOverlay.tsx`
    (`:20-22`), plus one i18n label in every locale (`bun run check:translations`).
  - **Assumption:** the overlay, a tool window, can stay up for hours without taking focus or being covered.
- **Tray:** a new `TrayIconState::Standby` (`tray.rs:41-45`, icon map `:216-238`).
  - It must not count as busy. `is_busy()` is `self != Idle` (`tray.rs:50-52`), and `dictation_in_progress`
    (`tray.rs:247-250`) uses it to hold back file transcription jobs, which would then wait for as long as
    standby is on.
  - It needs new icon files; until then it reuses the recording icons (decision 11, 12.1). Tooltip: "Standby:
    listening for 'Hey Jarvis'".
  - A tray check item "Standby" (the menu already builds `CheckMenuItem`s, `tray.rs:484`, `:726`) pauses and
    resumes. Its string needs a key in every locale.
- **Windows' own microphone-in-use icon** shows while the stream is open. **Assumption:** on Windows 11 it is shown
  in the taskbar corner and not hidden in the overflow.
- **With the tray icon off,** the pill and the Windows icon are the only signs.
- **Paused** closes the stream, so the Windows icon goes away. The pill hides; the tray says "standby paused".

## 4. Cost control

### 4.1 The model stays loaded in standby

- **Wake latency needs a loaded model.** A load of the 0.6B Parakeet model takes seconds (**Assumption**). With a
  load on every wake, the wake would be useless.
- **So standby holds the model**, like `session_hold` (`managers/transcription.rs:279`, `:507-521`, `:797-799`).
  Standby sets a new `standby_hold` and clears it when Paused or Off.
  - The idle watcher (`:307-376`) must treat the hold like a recording and keep `last_activity` fresh (`:332-340`);
    today only `is_recording()` and `job_active()` do.
  - `maybe_unload_immediately` must also respect the hold (`:511`).
  - The user's `model_unload_timeout` (default 5 minutes, `settings.rs:154`) applies again as soon as standby
    pauses. The idle watcher skips the "immediately" setting (`:328-330`), so entering Paused must release the hold
    and then call `maybe_unload_immediately`.
  - The hold does not stop an unload the user asks for: the tray item (`lib.rs:324`), the settings button
    (`commands/transcription.rs:57`) or deleting the model (`commands/models.rs:128`). If the model is gone when a
    candidate arrives, the worker starts a load, as a recording does, and drops that candidate.
- **RAM cost:** the model is resident for as long as standby is active. The current model's files are 477-731 MB
  (`session-mode.md` 1.3); **Assumption:** about 0.6-1.0 GB resident.
  - On this laptop, 83-85% RAM is used with the owner's usual apps open. That is the cost to measure (section 8).
    Standby's own buffers are under 1 MB (2.3).
  - The alternative, unloading after N idle minutes and reloading on the first candidate, trades RAM for a
    multi-second first wake. The owner chose to keep it loaded (decision 8, 12.1).

### 4.2 VAD, the sink and the floor cost

The floor cost of standby, with nobody speaking:

- the recorder and resampler;
- Silero VAD on 1 CPU thread for every 32 ms frame (`managers/audio.rs:451-474`, `session-mode.md` 1.2);
- the segmenter.

This is the same as an idle session today, except for two things standby turns off with the sink's `quiet` flag:

- **The overlay visualizer:** an FFT per chunk and a `levels` event to the webview about 30 times a second
  (`sink.rs:304-307`, `overlay.rs:874`). Hours of these events also grow WebKit memory, per the comment at
  `overlay.rs:875-880`.
- **The `on_audio` feed** to the stream router (`sink.rs:238-241`). With no live stream it is idle, but it is
  skipped anyway.

If the floor cost is too high (section 8), cheaper VAD options before Stage B:

- Earshot (pure Rust, 16 ms frames, `managers/audio.rs:469-472`) as standby's backend;
- a higher Silero threshold for standby only (0.5 instead of 0.3), so music and distant speech start fewer
  segments.

### 4.3 Transcription rate limit and backoff

Continuous speech (a TV, a call on speakers) is mostly rejected by the cap (2.2, 2.3) without any ASR. What gets
through is bounded by a token bucket:

- `standby_max_transcriptions_per_min` = 20 (one every 3 s on average). Each transcription of a 4.5 s clip is
  short (**Assumption:** 0.2-0.5 s on this CPU), so 20 a minute keeps the model busy for at most
  4-10 s of every minute (7-17% of the time).
- **When the bucket is empty, back off:** skip all candidates for `standby_backoff_s` = 60 and count
  `rate_limited`.
  - The backoff doubles while the bucket keeps running out (60, 120, 240 s, capped at 600 s).
  - It resets after 5 minutes with no backoff.
  - A wake said during a backoff is missed. The user can still press the hotkey; the tray tooltip could say
    "standby throttled" (later).
- The v1 command rate limits (30 a minute, 6 of the same per 10 s, scroll 10 per 10 s; Jarvis note 5.5) still apply
  to actions on top of this.

### 4.4 Battery, lock, sleep, device changes: the supervisor

A `standby-supervisor` thread ticks every 5 s while `standby_enabled`. It computes the auto pause reasons with a
pure function `pause_reasons(inputs) -> Set<Reason>`, which is unit-tested, and the controller applies the
difference. Polling is chosen over window-message notifications: it needs no HWND or message loop, and 5 s is fast
enough for every reason below.

| Reason       | Detection                                                                                                                                                                                                                                                                                                               | `windows` feature                                              | Enabled today?                     |
| ------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------- | ---------------------------------- |
| `Battery`    | `GetSystemPowerStatus`: `ACLineStatus == 0`. Only when `standby_pause_on_battery` (default **false** until the idle battery cost is measured; decision 7).                                                                                                                                                              | `Win32_System_Power`                                           | no; add it (Cargo.toml `:117-133`) |
| `Locked`     | `WTSQuerySessionInformationW(WTS_CURRENT_SESSION, WTSSessionInfoEx)`, `SessionFlags == WTS_SESSIONSTATE_LOCK`. Always on, not a setting: nobody to dictate for. **Assumption:** the flag is reported correctly on Windows 11.                                                                                           | `Win32_System_RemoteDesktop`                                   | no; add it                         |
| `Asleep`     | A wall-clock jump: the tick sees more than 30 s between two `SystemTime` readings 5 s apart. On resume: stop the standby sink, rebuild the stream, wait 3 s, resume. Optional later: `PowerRegisterSuspendResumeNotification` (callback, no HWND).                                                                      | none (or `Win32_System_Power`)                                 | -                                  |
| `MicBusy`    | Another process has an **active** capture session on the default capture endpoint (4.5). Only when `standby_pause_when_mic_busy` (default **true**).                                                                                                                                                                    | `Win32_Media_Audio` (implied by `Win32_Media_Audio_Endpoints`) | yes                                |
| `Fullscreen` | `SHQueryUserNotificationState` returns `QUNS_RUNNING_D3D_FULL_SCREEN` or `QUNS_PRESENTATION_MODE`. Only when `standby_pause_fullscreen` (default **true**).                                                                                                                                                             | `Win32_UI_Shell`                                               | no; add it                         |
| `MicError`   | The recorder's failure flag (`managers/audio.rs:537-546`): today the stream is rebuilt only on the next start (`:931-944`), so standby would sit on a dead stream. The tick checks it and rebuilds with backoff 2, 5, 30, 60 s; after 3 failures, pause with the existing notice (`recording_notice_code`, `:433-444`). | none                                                           | -                                  |
| `Timeout`    | No wake for `standby_max_hours` (default **0 = off**; decision 6).                                                                                                                                                                                                                                                      | none                                                           | -                                  |

Device changes:

- A selected microphone that disappears fails the stream: `MicError`, then reopen. The reopen falls back to the
  default device (`managers/audio.rs:774-778`, `:789-804`).
- **Assumption:** a running stream opened on the system default does not follow a change of the default device. It
  keeps the old device until it fails. The supervisor can compare the default device id every tick and rebuild on a
  change (later, if the manual test shows it matters).

Adding a feature to the existing `windows` dependency does not change Cargo.lock (it did not for
`Win32_UI_Input_KeyboardAndMouse` in Jarvis v1). The implementation still stops if it does.

**`mute_while_recording`:** standby **never** calls `apply_mute` (`managers/audio.rs:887-908`); it would mute the
system for hours. A session started from standby mutes and unmutes as today (`session.rs:482`, `:659`).

### 4.5 Another app using the microphone

Windows shares the capture device. Handy and Teams, Zoom or a browser call can record at the same time, so there
is no error to notice. The concerns are privacy (standby transcribing the user's call) and false triggers (remote
voices on speakers). **Standby pauses while another app records** (on by default, decision 7).

Two ways to detect it:

1. **Core Audio sessions (recommended):**
   - Get `IMMDeviceEnumerator::GetDefaultAudioEndpoint(eCapture)`, then `Activate` an `IAudioSessionManager2` and
     `GetSessionEnumerator`.
   - For each `IAudioSessionControl2`, check `GetState() == AudioSessionStateActive` and
     `GetProcessId() != std::process::id()`.
   - This is documented API, in `Win32_Media_Audio`, already enabled through `Win32_Media_Audio_Endpoints` (checked
     in `windows-0.61.3/Cargo.toml:476`). COM is already used for the mute (`managers/audio.rs:26`).
   - Cost: about 150 lines plus a unit-tested decision function, polled every 5 s (a few COM calls).
   - **Assumption:** browser and Teams captures appear there as active sessions with the right PID. Some apps
     capture from a non-default device, so a later version could enumerate all capture endpoints.
2. **Registry ConsentStore:**
   - Under `HKCU\Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone`, each
     app subkey (and `NonPackaged\<path with #>`) has `LastUsedTimeStart` and `LastUsedTimeStop`. An app is
     recording while Stop is 0 or older than Start.
   - `winreg` is already a dependency (`Cargo.toml:134`, used in `tray.rs:200-203`).
   - It is undocumented (**Assumption** on the exact semantics), and Handy's own entry must be excluded. Use it only
     if option 1 misses an app.

Other conflicts:

- **Exclusive mode:** an app that takes the device in exclusive mode makes Handy's stream fail, which is `MicError`
  above. **Assumption:** handy-recorder reports it as a failure rather than delivering silence.
- **Fullscreen games:** pause (the `Fullscreen` reason): games are noisy, need the CPU, and a stray keystroke there
  is bad. **Assumption:** borderless-windowed games are reported as `QUNS_BUSY` or not at all, so they are missed;
  the tray pause covers them.
- **Windows microphone privacy blocks Handy:**
  - **Assumption:** either the open fails with `PermissionDenied`, which is `NoticeCode::MicPermissionDenied`
    (`managers/audio.rs:438`), or the stream delivers digital silence, which the sink already detects as
    `input_silent` (`sink.rs:230-235`).
  - Either way: `MicError` with that notice, once, and no retry loop. The supervisor tries again every 5 minutes or
    when the user picks "Resume standby".

## 5. Conflicts with Jarvis v1 and session mode

- **Arming:** as in 1.4. Standby has its own arm (from `speech_end`, like sessions). It is cleared on every
  takeover, so an arm never crosses into a session.
- **Focus guard:**
  - Direct commands in standby use the per-action policy of Jarvis note decision 6, with the onset window from the
    sink's probe.
  - A voice-started session uses the session focus guard as today (`session.rs:76-81`, `:587`).
  - The session's first, seeded segment carries the standby probe's onset window.
- **The hotkey guard** (Jarvis note 3.3, `shortcut/handler.rs:22`, `:47`) covers commands run from standby, too:
  they go through `jarvis_exec::run`.
- **The cancel shortcut** is registered only while recording (`session.rs:519`, `:655`). Escape is never grabbed in
  standby.
- **The Jarvis rate-limit counts** reset when a session ends (`session.rs:630-633`). Standby keeps one rolling
  limiter and does not reset it on each session end, or a TV could alternate a session and commands to escape it.

## 6. Safety

### 6.1 Realistic false-trigger paths

1. **Media:** films, YouTube, podcasts. "Jarvis" is a famous fictional AI, and Iron Man clips contain lines that
   literally start "Jarvis, ...". This is the main path.
2. **Calls on speakers:** a remote participant says "hey Jarvis" or talks about this app.
3. **The user's own conversation:** talking about the app, or about a person named Jarvis.
4. **Mishearing:** a similar word heard as "Jarvis". Aliases are empty by default (Jarvis note 6), so "Travis" and
   "service" do not count.
5. **The worst case is a false session start, not a command:** the session then pastes whatever the TV says into
   the focused window. A TV sentence that ends in "send" would also press Enter in a chat (task 01's send rule).

### 6.2 Mitigations

Already in v1:

- the wake phrase must start the utterance (decision 8);
- 1-4 unmatched words are swallowed and longer ones are NotCommand (discarded in standby);
- the per-action focus policy;
- the v1 command rate limits;
- the hotkey guard.

New for standby:

1. **A session starts only on a whole-utterance start phrase** ("Hey Jarvis"), never on "Jarvis" alone (1.4).
2. **A standby safe set** (6.3) limits direct commands by default.
3. **No "send" in voice-started sessions** by default (`standby_session_send` false; decision 4). Nothing presses
   Enter after a paste:
   - the trailing-send rule is off (the engine's `enable_send`, which `session::apply_rules` must set), so a spoken
     "send" is pasted as a word;
   - Handy's own `auto_submit` setting is ignored for these sessions. Today it presses Enter after every paste,
     whatever the rules say (`clipboard.rs:989`), so the paste options need a "never submit" flag.
   - With `standby_session_send` true, both work as in a hotkey session. Hotkey sessions are unchanged.
4. **An idle timeout of 300 s for voice-started sessions** (`standby_session_idle_timeout_s`; decision 5). After
   300 s with no speech, the session ends with its end beep and returns to standby.
   - It reuses the session safety timer (`session.rs:525-549`) with its own value. If `session_safety_timeout_s` is
     also set, the shorter of the two applies. Hotkey sessions keep only `session_safety_timeout_s` (default 0, off).
   - It does not end a false session that keeps hearing speech: every speech onset restarts the count
     (`session.rs:384-389`). A TV is covered by the other mitigations, not by this one.
5. **Auto-pause while another app records, while locked, and in fullscreen** (4.4, 4.5).
6. **The start beep and the overlay** on every voice start (`session.rs:468-485`), so a false start is noticed.
7. **The 6.1 risks get a manual test** (10.3) with a real video before standby is used day to day.
8. **Risky commands get a spoken confirmation**, once the v1.2 confirmation (Jarvis note 5.2) exists. Until then,
   they are simply not in the safe set.

### 6.3 The standby safe set (default)

Allowed by default:

- the six scroll commands (they go to the window under the mouse);
- `switch_window`;
- `stop`;
- `press` with `up`, `down`, `left`, `right`, `page_up`, `page_down`, `home`, `end`.

Not allowed by default, because each is destructive or sends something in some app:

- `new_tab`, `close_tab`;
- `press` with `enter`, `escape`, `tab`, `space`, `backspace`, `delete`.

A blocked command gives the error tone and logs `jarvis blocked reason=not_allowed`. The Jarvis note lists that
code (5.4), but the `BlockReason` enum does not have it yet (`jarvis_exec.rs:406-410`); commit 8 adds it. The set
is configurable (`standby_commands`, `standby_keys`, section 9). Inside a session every v1 command stays allowed,
as today.

### 6.4 Off by default

All of these are off by default:

- `standby_enabled` (the one switch);
- `jarvis_enabled` (still required for any keystroke; standby with Jarvis off only starts sessions);
- risky standby commands;
- a bare "start listening";
- `jarvis_name_aliases`;
- "send" in voice-started sessions;
- `standby_max_hours` (0);
- `standby_pause_on_battery`, until the battery measurement (8.2).

On by default once standby is enabled: the pauses for another app recording and for fullscreen, and the 300 s
timeout for voice-started sessions.

## 7. The seam for a future keyword spotter (Stage B)

### 7.1 The trait

```rust
/// Decides which standby audio reaches the ASR. Stage A: VAD segments plus
/// rules (`AsrGate`). Stage B: a keyword spotter (`SpotterGate`).
pub(crate) trait WakeGate: Send {
    /// Every VAD-kept frame (16 kHz mono), on the sink's delivery thread.
    /// Must be cheap and never block. Stage A ignores it.
    fn feed(&mut self, frame: &[f32]) {
        let _ = frame;
    }
    /// A segment the sink cut. Decides what happens to it.
    fn gate(&mut self, segment: &SegmentInfo, now: Instant) -> Gate;
    /// Standby (re)started or was taken over: forget the audio heard so far.
    /// The rate limit and its backoff stay (12.4).
    fn reset(&mut self);
}

pub(crate) struct SegmentInfo {
    pub cut: Cut,
    pub samples: usize,
    /// The rest of an utterance that ran past the length cap (2.3).
    pub continues_long_speech: bool,
    pub speech_start: Option<Instant>,
    pub speech_end: Option<Instant>,
}

pub(crate) enum Gate {
    /// Drop it untranscribed, with a counter reason.
    Skip(SkipReason),
    /// Run the ASR and `parse_standby` (Stage A's only positive answer).
    Transcribe,
    /// The spotter alone is sure: act without the ASR (Stage B, for example
    /// "hey jarvis" -> StartSession). Commands still go through Transcribe,
    /// because the spotter only finds the wake word, not the command.
    Heard(StandbyParse),
}
```

**Data flow:**

1. The sink calls `feed` per frame.
2. On a cut, the sink sends the segment to the worker.
3. The worker calls `gate` with its info.
4. On `Transcribe`, the worker runs `transcribe_discreet` and `parse_standby`; on `Heard`, it acts directly.

Everything after the gate (2.5 step 6) is shared.

- **Stage A, `AsrGate`:** implements `gate` as the 2.3 rules plus the 4.3 bucket.
- **Stage B, `SpotterGate`:** runs the spotter in `feed`. Its `gate` returns `Transcribe` only for segments in
  which the spotter fired, so ASR runs almost never; or it returns `Heard(StartSession)` for a start keyword.
- **Placement of `feed`:** it runs on the delivery thread. A spotter that is not cheap per frame must buffer and
  run on its own thread, or the 2 s ring (2.6) could overflow.

### 7.2 Candidate spotters (license facts verified from their public pages on 2026-12-19)

| Spotter      | License (verified)                                                                                                                                  | Runtime / build                                                                                                                                     | Fit                                                                                                                                                                                                                                                                                                                                 |
| ------------ | --------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| openWakeWord | Code Apache-2.0. "All of the included pre-trained models are licensed under the Creative Commons Attribution-NonCommercial-ShareAlike 4.0" (README) | ONNX runtime on Windows (no TFLite there), Python-first                                                                                             | The pre-trained models **cannot be bundled** in an MIT app (non-commercial and share-alike). Custom models are trained on synthetic speech plus negative datasets with "unknown or restrictive licensing" per the README, so a trained model's license is unclear (**Assumption**: ask a lawyer before shipping one). English only. |
| Rustpotter   | Apache-2.0 (crates.io, version 3.0.2, last updated 2023-10-01)                                                                                      | Pure Rust per the crate; the README lists Windows prebuilt binaries for the CLI and Java bindings, but no platform statement for the library itself | Personal "wakeword references" are built from 3-8 WAV recordings of the user, so a **setup wizard** could record a personal one, with nothing to distribute. The README says it "is not intended to be a production-grade tool". **Assumption:** builds on Windows MSVC; robustness unknown.                                        |
| sherpa-onnx  | Apache-2.0 (repository); keyword spotting supported; Windows x64, x86 and arm64 supported                                                           | ONNX runtime (a large native dependency)                                                                                                            | Open-vocabulary keywords, so "hey jarvis" with no training. The pre-trained KWS model license is not stated on the page (**Assumption**: check each model card). Heavy for a 16 GB laptop with Handy's own native stack.                                                                                                            |
| Porcupine    | Repository Apache-2.0, but needs an AccessKey from the Picovoice Console                                                                            | Native SDK, Windows x86_64 and arm64                                                                                                                | An account and key conflict with "offline, open source, no sign-up". Not recommended.                                                                                                                                                                                                                                               |

Ruled out by the session-mode note: none that needs a cloud service.

### 7.3 Shipping a wake model to other users

- **Recording a personal one (Rustpotter-style):** a setup wizard records the user saying "hey Jarvis" 3-8 times.
  Nothing is distributed, so there is no model-license problem, and it adapts to the user's voice and microphone.
  It needs a wizard UI, storage for the reference, and a fallback (Stage A) when it misses. Its accuracy with
  other speakers, the TV for example, is by design worse, which helps against false triggers.
- **Bundling a pre-trained model:** it needs a model whose weights are under a license compatible with MIT
  redistribution and whose training data is cleanly licensed. openWakeWord's included models fail that test.
  Training one ourselves needs a clean dataset, which is a project of its own.
- **Recommendation:** Stage A ships first. If measurements force Stage B, prototype a personal Rustpotter
  reference behind the `WakeGate` seam. A bundled model only comes with a verified license.

## 8. Measurement plan (the point of Stage A)

**Hardware:** i7-1355U (10 cores, 12 threads), 16 GB RAM (15.7 GB usable), Intel Iris Xe, Windows 11.

**Measure the release build** for the acceptance numbers. The dev build is a debug build, and its Rust code (VAD
glue, sink, segmenter) is slower (**Assumption:** the gap matters for the floor cost). Dev-build numbers are an
upper bound.

### 8.1 The script (`voice/scripts/standby-cost.ps1`, built-in tools only)

It already exists, in its own commit ahead of the plan in section 11, and needs no standby code. The floor can be
measured on a plain Handy session now.

```
powershell -ExecutionPolicy Bypass -File voice\scripts\standby-cost.ps1 -Label silence -Minutes 10 -IntervalSeconds 5
```

**Sampling,** every `IntervalSeconds` for `Minutes`:

- **Handy CPU %:** from the change in `TotalProcessorTime`, as a percentage of the whole machine and of one core.
- **Handy memory:** `WorkingSet64` and `PrivateMemorySize64` in MB.
- **System CPU %:** `Get-Counter '\Processor(_Total)\% Processor Time'` (English counter name; skipped if it fails).
- **Battery:** charge % and whether the laptop is plugged in, from `Win32_Battery`.

**Output:** a CSV in `%TEMP%` (path printed) and a summary with min, average, p95 and max of each value. It reads
only: no settings, no history, nothing about audio.

**Not counted:** Handy's webview processes (`msedgewebview2.exe`), which draw the overlay. Compare "System CPU"
between runs to see them.

**Runs, 10 minutes each,** with standby on (or, for the baseline, Handy idle with the model loaded and standby off),
Notepad focused, the laptop plugged in:

- **(a) silence:** a quiet room.
- **(b) continuous background speech:** a podcast at normal listening volume from the laptop speakers.
- **(c) intermittent speech:** the owner says one normal sentence every 30 s, plus "Jarvis, scroll down" every
  2 minutes.

Also record, from the console's code lines: wakes, commands, `rate_limited`, and the 10-minute stats line.

**Available now, before any standby code:** measure (a) with an idle hotkey session in a new Notepad window.
This is the floor cost (recorder plus VAD plus segmenter, plus the visualizer standby will turn off). It is the
SESSION-TEST-PLAN idle case 27, made longer.

### 8.2 Battery

1. Charge to at least 90%. Fix the screen brightness. Keep the same apps open, Wi-Fi on, no video.
2. Set "Screen and sleep on battery" to Never by hand for the test, and restore it afterwards. The script does not
   change power settings.
3. Unplug, with standby **off**, for 60 minutes. Record the % drop.
4. Charge to the same level again, then repeat with standby **on**. `standby_pause_on_battery` must be false, which is
   the default.
5. Run `powercfg /batteryreport /output "%TEMP%\battery-report.html"` afterwards. Its "Recent usage" and "Battery
   usage" tables show the drain for both periods.

The owner then decides whether `standby_pause_on_battery` should be on by default (decision 7).

### 8.3 Acceptance thresholds (proposed; the owner may change them)

The summary's "average" is the mean used here. The 60 s window in (b) is read from the CSV.

| Case             | Threshold                                                                                                              |
| ---------------- | ---------------------------------------------------------------------------------------------------------------------- |
| (a) silence      | Handy CPU mean <= 1% of the machine, p95 <= 2%. Working set within +50 MB of the baseline (model loaded, standby off). |
| (b) podcast      | CPU mean <= 4%, no 60 s window above 10%. Transcriptions <= 20 per minute. 0 session starts, 0 commands.               |
| (c) intermittent | CPU mean <= 2%. Every "Jarvis, scroll down" works.                                                                     |
| RAM              | Model resident permanently: total Handy working set <= 1.2 GB (**Assumption**: the model is ~0.6-1.0 GB).              |
| Battery          | Standby costs <= 1.5 percentage points per hour more than standby off.                                                 |
| Wake latency     | End of "Hey Jarvis" to the session start beep: p90 <= 1.5 s (800 ms silence + ASR).                                    |

**If a threshold is missed,** in this order:

1. **(a) is high:**
   - check that the `quiet` sink really skips the visualizer;
   - switch standby's VAD to Earshot;
   - then consider Stage B (the floor is VAD, not ASR).
2. **(b) is high:**
   - a higher standby VAD threshold;
   - a shorter cap (3.5 s);
   - a smaller bucket (10 a minute) and a longer backoff;
   - pause while media plays (**Assumption:** detectable through render-endpoint sessions; not designed here).
3. **RAM is too high:** ask the owner to revisit decision 8 (unload while idle, with a slow first wake), or a
   smaller model for standby only (`moonshine-streaming-tiny`, MIT, 50 MB, `session-mode.md` 1.3). Two resident
   models need their own measurement.
4. **Battery is too high:** turn `standby_pause_on_battery` on by default, and stop there.
5. **Everything is too high:** Stage B behind `WakeGate` (section 7).

## 9. Config and settings

### 9.1 App setting (backend-only, `settings.rs`, next to `jarvis_enabled` at `:588`)

| Key               | Default | Meaning                                                                                                    |
| ----------------- | ------- | ---------------------------------------------------------------------------------------------------------- |
| `standby_enabled` | `false` | The one switch: Handy listens for "Hey Jarvis" while idle. Commands in standby also need `jarvis_enabled`. |

It is only one setting, because every new setting changes `bindings.ts` (11.4). Everything else lives in the
voice-rules file: hot-reloaded on the next utterance, validated by the engine, and readable without a restart
(`voice_rules_file.rs:38-43`).

### 9.2 Voice-rules file keys (`voice-rules.json`, engine `Config`; documented in `voice/docs/RULES-FILE.md`)

| Key                                  | Default                                                                                                                               | Meaning                                                                                                        |
| ------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------- |
| `standby_start_phrases`              | `["hey jarvis", "jarvis start listening", "hey jarvis start listening"]`                                                              | Whole utterances that start a session from standby. An empty list disables voice starts.                       |
| `standby_pause_phrases`              | `["jarvis stop listening", "hey jarvis stop listening"]`                                                                              | Whole utterances that pause standby.                                                                           |
| `standby_commands`                   | `["scroll_down", "scroll_down_little", "scroll_down_lot", "scroll_up", "scroll_up_little", "scroll_up_lot", "switch_window", "stop"]` | Commands allowed directly in standby (6.3).                                                                    |
| `standby_keys`                       | `["up", "down", "left", "right", "page_up", "page_down", "home", "end"]`                                                              | Keys `press` may send directly in standby.                                                                     |
| `standby_silence_ms`                 | `800`                                                                                                                                 | 2.2.                                                                                                           |
| `standby_min_speech_ms`              | `300`                                                                                                                                 | 2.2.                                                                                                           |
| `standby_max_utterance_ms`           | `4500`                                                                                                                                | The length cap (2.3).                                                                                          |
| `standby_max_transcriptions_per_min` | `20`                                                                                                                                  | 4.3.                                                                                                           |
| `standby_backoff_s`                  | `60`                                                                                                                                  | 4.3; doubles up to 600.                                                                                        |
| `standby_pause_on_battery`           | `false`                                                                                                                               | 4.4. To be decided again after the battery measurement (8.2).                                                  |
| `standby_pause_when_mic_busy`        | `true`                                                                                                                                | 4.5.                                                                                                           |
| `standby_pause_fullscreen`           | `true`                                                                                                                                | 4.4.                                                                                                           |
| `standby_max_hours`                  | `0` (off)                                                                                                                             | Pause standby after this many hours with no wake.                                                              |
| `standby_session_send`               | `false`                                                                                                                               | Allow Enter after a paste in voice-started sessions: the trailing "send" rule and Handy's `auto_submit` (6.2). |
| `standby_session_idle_timeout_s`     | `300`                                                                                                                                 | End a voice-started session after this long with no speech (6.2). `0` turns it off.                            |

**Backward compatibility:** an old rules file without these keys loads with the defaults, as the Jarvis keys did.
Wrong types and unknown command or key names are errors with the existing messages.

The engine reads and validates the keys. Like `jarvis_rate_limit`, the timing and pause keys are used by the app,
not by the engine's parser.

### 9.3 The script switch

`voice-rules.ps1 -Standby -On|-Off`, like `-Session` and `-Jarvis`:

- It refuses while handy.exe runs, makes a timestamped backup, and changes only `standby_enabled`.
- It is mutually exclusive with `-Session`/`-Jarvis` in one call.
- **With `-On`, it warns:**
  - the microphone stays open while Handy is idle, and Windows shows its mic icon;
  - read the standby test plan first;
  - commands in standby also need `-Jarvis -On`;
  - how to turn standby off.

### 9.4 A future settings page

A "Voice layer" section:

- the Standby switch;
- the three pause checkboxes;
- the start phrases (an editable list);
- the safe-set checkboxes;
- a link to the test plan.

The tray check item stays the quick runtime pause.

## 10. Test plan

### 10.1 Engine unit tests (`voice/rules-engine/tests/standby.rs`)

**Starting and pausing:**

- "Hey Jarvis", "hey jarvis.", "Hey, Jarvis!" and "Hey Jarvis please" give StartSession.
- "Jarvis start listening" gives StartSession.
- "start listening" alone gives Discard, and StartSession once the phrase is added.
- "Jarvis, stop listening." and "Hey Jarvis stop listening" give PauseStandby.
- "stop listening" gives Discard.

**Arming, commands and discards:**

- "Jarvis" and "OK Jarvis" give Arm.
- Armed, "scroll down" gives Command(Scroll +5).
- Armed, "hey jarvis" gives StartSession (a start phrase wins over the arm).
- "Jarvis scroll down" and "Hey Jarvis scroll down" give Command(Scroll +5).
- "Jarvis close tab" gives Command(CloseTab); the app, not the engine, applies the safe set.
- "Hey Jarvis how are you" gives Unmatched.
- "Hey Jarvis what is the weather like today" and "I said hey Jarvis to my phone" give Discard.
- "Hey Travis" gives Discard, and StartSession once "travis" is an alias.

**Config:**

- With an empty `standby_start_phrases`, "Hey Jarvis" gives Arm and "Jarvis start listening" gives Unmatched.
- An old file loads with the defaults; wrong types are errors.
- `process()` and `parse_command` output are unchanged for every existing test.

### 10.2 App tests with fakes (no audio, no input, no sound)

- **Controller state machine** (`standby.rs`, pure `StandbyController`):
  - every row of 1.2;
  - the reason set (resume only when empty; Voice and Tray need an explicit resume);
  - the indicator invariant: a fake indicator that fails keeps the state Off;
  - takeover from Standby and resume at `Idle`.
- **Gate (`AsrGate`):**
  - `MaxLength`/`HardCut` are skipped;
  - a segment that begins within 800 ms of a long one is skipped; one that begins later is a candidate;
  - over the cap is skipped;
  - stale (2.1 s) is skipped;
  - the bucket and backoff doubling and reset;
  - only the newest of a queue is kept.
- **Privacy:**
  - a `FakeTranscriber` returns "my secret words" for a non-wake segment, and a `FakeLog` records every
    `standby_log` call;
  - assert that no logged code or number contains or derives from the text;
  - the worker type has no history or WAV capability (compile-level: no such field);
  - assert the sink's `quiet` flag emits no levels events and no per-segment debug lines (sink tests with the
    existing fake-VAD harness).
- **Commands in standby:**
  - the safe set filter (close tab blocked, scroll allowed);
  - `jarvis_enabled` off means Arm, Command and Unmatched do nothing, but start and pause phrases still work;
  - the focus policy for `press`.
- **Voice-started sessions:**
  - with `standby_session_send` false nothing submits, even with `auto_submit` on; with it true, as a hotkey session;
  - the timeout is 300 s by default; the shorter of it and `session_safety_timeout_s` applies; a hotkey session uses
    only `session_safety_timeout_s`.
- **Indicators and sounds:**
  - `TrayIconState::Standby` is not busy;
  - every standby tone lasts at least 200 ms in total.
- **Coordinator** (`transcription_coordinator.rs` tests, next to the `EndSession` tests):
  - `VoiceStart` in Idle starts a locked recording;
  - in Recording or Processing it is ignored;
  - a hotkey press ends a voice-started session for each activation mode (pins 2.7's Assumption);
  - the idle hook fires once per return to Idle.
- **Audio manager pure parts:**
  - `RecordingState::Standby` is not in `recording_active`;
  - `start_recording` from Standby is allowed and from Recording still refused;
  - a seeded session sink counts the seed as speech.
- **Supervisor:** `pause_reasons` for each input combination; the sleep detector on a wall-clock jump.
- **Settings:** `standby_enabled` is false by default and an old settings file reads it as false (like
  `jarvis_enabled`, `settings.rs:1632-1647`).

### 10.3 Manual test plan (parent repo, `docs/STANDBY-TEST-PLAN.md`, written at the end of Batch 3)

**Safety rules:**

- Only a new Notepad window and a blank browser tab, never a real chat, never a terminal, never unsaved work.
- One hand near the mouse.
- Abort: say "Jarvis, stop listening", use the tray "Standby" item, or press the hotkey.
- Turn it off with Handy closed: `voice-rules.ps1 -Standby -Off`.

**Cases:**

1. **Enable and check the indicators:** the pill, the tray tooltip and the Windows mic icon are all visible. Set
   overlay None: the pill still shows.
2. **Start and end a session:** "Hey Jarvis", wait for the beep, dictate into Notepad, then "Stop listening"; back
   to the standby pill. Repeat, starting to speak 0.5 s before the beep: the first word is kept (2.4).
3. **Direct commands:** "Jarvis, scroll down" over a long page; "Jarvis" ... "scroll down"; "Jarvis, close tab"
   gives the error tone and the tab stays; with Jarvis off, nothing happens. Every tone is clearly audible, and the
   arm tone does not use up the arm.
4. **The hotkey from standby:** a single recording and a hotkey session; both return to standby.
5. **"Jarvis, stop listening":** standby-off tone, paused, the mic icon goes away. "Hey Jarvis" does nothing now. The
   tray's "Resume standby" brings back the pill and the standby-on tone.
6. **False triggers:** a 10-minute podcast at normal volume with Notepad focused. Record CPU (8.1 b), session
   starts and commands; expected 0 and 0.
7. **A video that says "Jarvis" and "hey Jarvis":** an Iron Man clip compilation in a blank tab, Notepad focused.
   Record what happens; any session start must show its beep and overlay, and nothing must be sent.
8. **A call:** a browser call test page or Teams test call gives Paused(MicBusy); ending the call resumes.
9. **Lock:** Win+L gives Paused; unlock resumes.
10. **Sleep:** sleep and resume; standby comes back within about 10 s and works.
11. **Battery:** by default, unplugging changes nothing. With `standby_pause_on_battery` true, unplugging gives Paused
    and plugging in resumes.
12. **Fullscreen:** a fullscreen video or game gives Paused.
13. **Microphone:**
    - unplug the USB microphone or headset: `MicError`, then fallback or notice;
    - turn Windows mic privacy off for desktop apps: the notice, with no retry storm.
14. **Off means off:** `standby_enabled` false gives no mic icon while idle, and dictation behaves as before.
15. **The voice-session timeout:** "Hey Jarvis", then silence. After about 300 s the end beep plays and the standby
    pill returns. A hotkey session left silent for the same time stays open.
16. **No send:** in a voice-started session in Notepad, "buy milk send" pastes the words and adds no new line.

## 11. Implementation plan

Eleven commits in three batches, in the style of Jarvis note section 8. Each commit compiles and passes its tests
on its own. Batch 2 ends in a build the owner can measure (section 8). Batch 3 starts only if the measurements
pass, or after the owner decides how to tune.

**Global stop conditions (every commit), stop and report if:**

- any file outside the commit's list must change, especially handy-keys, handy-recorder, transcribe-cpp or
  vendored crates;
- Cargo.lock changes;
- a build would recompile native transcribe-cpp;
- an existing test changes its result;
- with `standby_enabled` false anything behaves differently;
- a test would need real audio or real input.

### Batch 1: pure, no OS code (commits 1-4): done

1. **`feat(engine): parse standby phrases and the standby rules-file keys`**
   - Files: `voice/rules-engine/src/jarvis.rs` (or a new `standby.rs` module), `src/lib.rs` (`Config` fields and
     defaults), `tests/standby.rs`, `tests/rules.rs` (its check of the examples in the doc, which gained one),
     `voice/docs/RULES-FILE.md`.
   - Tests: 10.1. Engine total = 107 + new.
   - Stop if: an existing engine test's output changes.
2. **`feat: segments carry their cut, and a quiet sink mode`**
   - Files: `audio_toolkit/audio/sink.rs`, `audio_toolkit/audio/sink/tests.rs`, `session.rs` (one line: `cut: None`
     for the words left over at stop).
   - Changes: `Segment.cut`; a `quiet` flag that skips the visualizer, levels, `on_audio` and the per-segment
     debug lines; `with_seed(samples, onset)`.
   - Tests: new sink tests. Existing sink tests only gain the new field in literals; their results are unchanged.
3. **`feat: standby controller, gate and supervisor decisions`**
   - Files: new `src-tauri/src/standby.rs` (pure parts only: `StandbyController`, `AsrGate`, `WakeGate` trait,
     `pause_reasons`, `standby_log`), `lib.rs` (`mod standby;`).
   - Tests: 10.2 controller, gate and supervisor decisions.
   - The allows `#[allow(dead_code)] // wired in batch 2` are listed in the report.
4. **`feat: backend-only standby_enabled setting, off by default`**
   - Files: `settings.rs`, `src/bindings.ts` (11.4).
   - Tests: the settings default and old-file tests.
   - Stop if: `src/bindings.ts` is dirty when the commit starts; ask the owner (11.4).

### Batch 2: wiring, behind `standby_enabled` (commits 5-9): done

Deviations are in 12.5.

5. **`feat: discreet transcription and a standby model hold`**
   - Files: `managers/transcription.rs` (`transcribe_discreet`, `standby_hold` in the idle watcher and in
     `maybe_unload_immediately`).
   - Tests: the hold decision as a pure function.
   - Stop if: the existing `complete` log lines change for normal transcriptions.
6. **`feat: a standby capture in the audio manager`**
   - Files: `managers/audio.rs` (`RecordingState::Standby`, `start_standby`/`stop_standby`, takeover in
     `start_recording` with an optional seed, stream kept open while standby is active).
   - Tests: 10.2 audio-manager pure parts.
   - Stop if: `is_recording()` would change for any existing caller, or the takeover needs a change in
     handy-recorder.
7. **`feat: start a session by voice`**
   - Files: `transcription_coordinator.rs` (`Command::VoiceStart`, `Effect::Start.voice`, the idle hook),
     `session.rs` (`start_voice` with the seed, the send option and the idle timeout), `clipboard.rs` and `actions.rs`
     (the "never submit" paste option, 6.2).
   - Tests: the coordinator and voice-started session tests in 10.2.
   - Stop if: an existing coordinator, session or clipboard test changes.
8. **`feat: the standby worker and its indicators`**
   - Files:
     - `standby.rs` (the worker: gate, discreet ASR, `parse_standby`, act);
     - `lib.rs` (start at boot when enabled);
     - `tray.rs` (`TrayIconState::Standby`, the tooltip and the check item);
     - `overlay.rs` (a standby overlay flag);
     - `src/overlay/RecordingOverlay.tsx` (the standby pill);
     - `src/i18n/locales/*/translation.json` (the pill label and the tray strings);
     - `jarvis_exec.rs` (the standby tones of 1.5, the safe-set check, `BlockReason::NotAllowed`).
   - Tests: 10.2 privacy, commands in standby, indicators and sounds; `bun run check:translations`; `bun run lint`.
   - Stop if: a new frontend event or notice code is needed beyond the overlay state.
9. **`feat(scripts): add a -Standby switch to voice-rules.ps1`**
   - Files: `voice/scripts/voice-rules.ps1`. The cost script is already committed (8.1).
   - Tests: parse check with 0 errors, and a run against a fake settings file only.
   - **The owner measures here** (section 8), with no auto-pause built yet, and then decides the battery default.

### Batch 3: the environment (commits 10-11): done

10. **`feat: pause standby on battery, lock, sleep, a busy mic and fullscreen`**
    - Files: `standby.rs` (the supervisor thread), `src-tauri/Cargo.toml` (the `windows` features
      `Win32_System_Power`, `Win32_System_RemoteDesktop`, `Win32_UI_Shell`), and a small Core Audio helper in
      `managers/audio.rs` or `utils.rs`.
    - Tests: `pause_reasons` already from commit 3; new tests for the Core Audio decision function.
    - Stop if: Cargo.lock changes.
11. **`docs: standby in the voice-layer README and the rules-file doc`**
    - Files: `voice/README.md`, `voice/docs/RULES-FILE.md`, this note's status line.
    - The parent repo's test plan is a separate commit there.

### 11.4 The `bindings.ts` procedure (commit 4)

`src/bindings.ts` is generated by tauri-specta when the app runs in debug. A copy regenerated on Windows differs from
the committed file in noise:

- the `isLaptop` doc comment, where the Windows stub's comment replaces the macOS one;
- the joining of setting fields on one line (`session_mode_enabled?: boolean; jarvis_enabled?: boolean;`).

**Never commit that noise:**

1. **Before the step, the owner discards it** with `git checkout -- src/bindings.ts`. The task never does this itself:
   if `git status` shows the file as modified when it starts, it stops and asks.
2. **Hand-edit the committed version:** add `standby_enabled?: boolean;` on its own line after the
   `jarvis_enabled` field, with the doc comment exactly as specta writes it for `jarvis_enabled` (copy its shape).
3. **Check:** `git diff -- src/bindings.ts` must show only the added field lines, and `isLaptop` must be untouched.
4. **Do not run the app to regenerate.** The owner's next dev run regenerates it; the committed field must match
   what specta writes, apart from the known noise.

### 11.5 Effort estimate (the cost script is done and not counted)

- Batch 1: about 1-1.5 days of agent work. The engine and the pure state machine are the bulk of the tests.
- Batch 2: about 3-4 days. Commit 6 (the audio-manager takeover) and commit 8 (the worker plus the frontend and i18n
  indicators) carry the risk.
- Batch 3: about 1.5-2 days, plus the owner's manual test plan (half a day) and the measurement runs (about
  2 hours, plus 2 hours of battery runs).
- In this project's task sizes, roughly 5-6 task prompts like tasks 15-17.

## 12. Decisions, risks and assumptions

### 12.1 Decisions (the owner, 2026-12-19)

1. **"Hey Jarvis" starts a session, and "Jarvis" alone only arms, in every state:** yes (1.4).
2. **A voice start always gives a session,** whatever `session_mode_enabled` and the activation mode say: yes (2.7).
   The hotkey keeps its own settings.
3. **Direct commands in standby are limited to the safe set:** yes (6.3). That is scroll, switch window, arrows, page up
   and down, home, end and stop. New and close tab, Enter, Escape and the editing keys come only by config.
4. **"Send" (Enter after the paste) is off in voice-started sessions** by default, with `standby_session_send` to turn
   it on: yes (6.2).
5. **The idle timeout for voice-started sessions is 300 seconds** (6.2). It plays the end beep and returns to standby.
   Hotkey sessions are unchanged, with no default timeout.
6. **Pausing standby after N hours without a wake:** off by default, configurable with `standby_max_hours` (4.4).
7. **Auto-pause defaults** (4.4, 4.5): another app using the microphone **on**; fullscreen or presentation **on**; on
   battery **off**, until the owner has measured the idle battery cost after Batch 2 (8.2) and decides again.
8. **The model stays loaded while in Standby.** While Paused, unloading follows the user's setting: yes (4.1).
9. **Standby saves nothing:** only codes and the 10-minute counters: yes (section 3). The cost is that
   `history_peek.py` section D does not see standby mishearings.
10. **"Jarvis, stop listening" pauses standby by voice,** and the tray resumes it: yes (1.2). It fails closed: a false
    trigger only turns listening off.
11. **The standby indicator is persistent even with overlay None,** plus the tray state: yes (3.4). It reuses the
    recording tray icons until new ones exist.
12. **A bare "start listening" as a start phrase:** off by default (1.4).

Also decided: every sound lasts at least about 200 ms or is a short chirp (1.5), and the owner discards the
`bindings.ts` noise before commit 4 (11.4).

### 12.2 Top 5 risks

1. **A false session start from media or a call** pastes someone else's speech into the focused window and, with
   "send", could press Enter in a chat.
   - Mitigations: the whole-utterance "Hey Jarvis" rule, no send in voice-started sessions, the auto-pause while
     another app records (from Batch 3), the focus guard, the beep and overlay, and the video test (10.3 case 7).
2. **A privacy leak through an existing logging or storage path.** The debug-build transcript logs
   (`managers/transcription.rs:1058-1061`, `actions.rs:285-289`, with `redact_text` passing text through in debug,
   `utils.rs:17-23`), the WAV saved before transcription (`actions.rs:229-243`) and the hook all leak if standby
   code ever reuses `deliver_capture` or `complete`.
   - Mitigations: a separate discreet path, a log function that cannot take text, a worker with no storage
     capability, and the privacy tests.
3. **Idle cost too high on this laptop:** Silero VAD every 32 ms, the resident model (RAM at 83-85% with the
   owner's apps), and ASR on bursts during background speech.
   - Mitigations: the quiet sink, the cap and the skip rules, the bucket and backoff, and measurement before Batch 3,
     with the battery pause (off by default) and Stage B as the exits.
4. **Microphone handover races** between standby, a hotkey recording and a voice start: lost words at the switch,
   "Already recording" errors, or a coordinator left Busy.
   - Mitigations: the takeover inside the audio manager under its state lock, every transition on the coordinator
     thread, the idle hook idempotent, and the coordinator and audio-manager tests.
5. **Recognition quality on short clips:** "hey Jarvis" misheard (missed wakes) or ordinary words heard as
   "Jarvis" (false wakes); the 1.25 s padding of short clips; Parakeet hallucinating on noise or music.
   - Mitigations: aliases stay manual, the safe set, and the measurement of wakes in 8.1 (c) and false triggers in
     8.1 (b) and 10.3.

### 12.3 Assumptions to verify on the owner's laptop

1. The Windows 11 microphone-in-use icon shows in the taskbar corner (not hidden in the overflow) while standby
   holds the stream.
2. The current model (Parakeet Unified English 0.6B) is about 0.6-1.0 GB resident.
3. Transcribing a clip of 4.5 s or less takes about 0.2-0.5 s on the i7-1355U (CPU/Iris Xe), and a model load
   takes seconds.
4. Silero VAD running continuously costs about 1% of the machine or less; Earshot costs less.
5. The release build is noticeably cheaper than the dev (debug) build for the floor cost.
6. A recorder stop and start on an open stream loses only tens of ms of audio (the 2.4 gap).
7. A running stream does not follow a change of the default input device; it keeps the old device until it fails.
8. After sleep and resume, the stream fails or goes silent, and the wall-clock-jump check catches the resume.
9. `WTSQuerySessionInformationW` with `WTSSessionInfoEx` reports `WTS_SESSIONSTATE_LOCK` correctly on Windows 11.
10. Core Audio session enumeration on the default capture endpoint shows Teams' and the browser's active captures
    with their process ids.
11. The ConsentStore registry values mean "in use" when `LastUsedTimeStop` is 0 or older than `LastUsedTimeStart`
    (only if option 2 of 4.5 is needed).
12. With Windows microphone privacy off for desktop apps, the open fails with `PermissionDenied` or the stream
    delivers digital silence.
13. An app taking the microphone in exclusive mode makes handy-recorder report a failure, not silence.
14. `SHQueryUserNotificationState` reports fullscreen games and presentations. Borderless-windowed games are not
    reported.
15. The overlay, a tool window, can show a persistent pill for hours without taking focus or being covered.
16. A voice-started locked recording is ended by a PushToTalk or HoldOrToggle press as a toggle press would end it
    (2.7). This is also pinned by a coordinator test.
17. Parakeet transcribes a padded "hey Jarvis" clip reliably and does not produce "Jarvis" from noise or music.
18. Adding the `windows` features `Win32_System_Power`, `Win32_System_RemoteDesktop` and `Win32_UI_Shell` does not
    change Cargo.lock.
19. A trained openWakeWord model's license is unclear because of its training data. Ask before shipping one.
20. Rustpotter builds on Windows MSVC, and the license of sherpa-onnx's KWS models is per model card.
21. Silero does not take the arm, standby or error tones from the laptop speakers for speech (1.5).

### 12.4 Batch 1 deviations (decided 2026-12-19)

Where Batch 1 differs from this note, or had to fill a gap in it, the code as built is the decision.

**Types and interfaces:**

- **`Segment.cut` is `Option<Cut>`:** nothing cut the words left over when a recording stops. `session.rs` builds that
  one segment, so it got one line (`cut: None`).
- **`with_seed` also takes the window** in which the seed speech began. The session's focus guard needs it (section 5).
- **The gate's reset keeps the rate limit and the backoff.** Otherwise every dictation would clear them.
- **`blips` in the stats line stays 0** until the sink reports the blips it drops and the worker counts them (Batch 2).

**Number ranges in the rules file.** A value outside its range is an error, as for the other keys:

| Key                                  | Range        |
| ------------------------------------ | ------------ |
| `standby_silence_ms`                 | 500 - 5000   |
| `standby_min_speech_ms`              | 0 - 1000     |
| `standby_max_utterance_ms`           | 1000 - 15000 |
| `standby_max_transcriptions_per_min` | 1 - 60       |
| `standby_backoff_s`                  | 1 - 600      |
| `standby_max_hours`                  | 0 - 168      |
| `standby_session_idle_timeout_s`     | 0 - 86400    |

**Behaviour:**

- Pausing from the tray plays the standby-off tone, as pausing by voice does. Turning standby off is silent.
- A dead microphone plays its tone once, not on every retry.
- The `standby_max_hours` clock restarts when the user resumes.
- "Jarvis scroll down. Stop listening." in standby is `Unmatched`: there is no session to end.

### 12.5 Batch 2 deviations and decisions (2026-12-19)

Where Batch 2 differs from this note, or had to fill a gap in it, the code as built is the decision.

**The indicator (3.4):**

- **Standby asks for the indicator and waits for both answers before the microphone opens.** The tray answers once
  its icon and menu are applied, and the overlay once its page has drawn the pill. Nothing waits for the main thread:
  the answers come back through the coordinator. Standby therefore listens again a moment after a dictation ends, not
  at the same instant.
- **If either part fails, at the start or later, standby turns off** with the standby-off tone and logs
  `refused reason=no_indicator`. The page gets about 21 s to draw the pill, because it may still be loading when Handy
  starts. While listening, the worker also checks every 5 s that the overlay window exists.
- **With the tray icon off,** only the pill must show. Windows refuses to change a hidden icon.
- **The pill hides while paused** (1.1). It shows "Standby" and a dot that does not move, so that drawing it costs
  nothing, and it has no cancel button.
- **A late hide brings the pill back instead of hiding it.** A paste that outlives its dictation, or the end of a
  session, cannot take it down. In the same way, a late `Idle` does not change the tray while standby listens.
- **A notice covers the pill for its 4 seconds.** The tray still shows standby. If standby is only about to listen, it
  waits for the notice to end.
- **The pill's window takes the mouse clicks in its area,** as the recording overlay does, and now for hours. The
  area is 266 x 50 points at the overlay position.

**The tray:**

- **The check item "Standby" exists only while `standby_enabled` is true.** Checked means on, also during a dictation.
  There is no separate "Resume standby" item: clicking the unchecked item resumes, also after "Jarvis, stop listening".
- **If standby is off because it could not start or had to stop,** clicking the item tries again.
- **The icon is the recording icon** (decision 11), and the tooltip tells them apart. Paused shows the normal icon with
  the tooltip "Standby paused".

**Starting and stopping:**

- `standby_enabled` starts standby only when Handy starts. The setting can only change in the settings file, and the
  script refuses to edit that while Handy runs.
- Quitting Handy closes the microphone first, but waits no longer than 1 s for it.
- A crash of the standby worker turns standby off. The crash message prints only where it happened, never what it
  says, because it could contain heard words.

**Listening:**

- A dictation that takes the microphone from standby keeps the stream and the model, so nothing is reopened after it.
- A result that comes more than 4 s after the end of the utterance is dropped, for example when a file transcription
  held the model.
- A sound without words does not use up the arm (1.4).
- The timing keys in `voice-rules.json` (`standby_silence_ms` and the like) apply the next time standby starts to
  listen, not at once.

**Known limits:**

- **"Jarvis, press enter" still works in a session started by voice.** Only the spoken "send" and `auto_submit` are
  off there (6.2). Every v1 command stays allowed in a session (6.3).
- **A very short voice-started session can lose its words to the focus guard.** If the words began in standby (the
  seed of 2.4) and the session is stopped before its first pause, the session does not know which window was focused
  when they began. The guard then treats that as a focus change and does not paste them. Pausing before stopping
  avoids it.

**The script (9.3):** `-Standby -On` does not turn on Jarvis commands. It warns when they are off and says how to turn
them on.

### 12.6 Batch 3 deviations and decisions (2026-12-20)

As in 12.5, the code as built is the decision. Nothing here has run on a real computer yet: the tests use fakes, so
assumptions 7-10 and 12-14 of 12.3 are still open.

**When the supervisor runs (4.4):**

- Its thread starts when standby turns on and ends when it turns off, so it does not exist while `standby_enabled`
  is false. If it cannot start or crashes, standby turns off.
- It asks the computer before it takes standby's lock, never while holding it. It only asks what the settings make a
  reason to pause. A question that fails counts as "no".

**Pausing and resuming:**

- **Automatic pauses are silent** (1.5), and the return plays the standby-on tone. Only a failed microphone plays
  the standby-off tone.
- **Battery, lock, a busy microphone and fullscreen count from the second look in a row,** so one flicker changes
  nothing. A pause therefore begins 5 to 10 s after its cause, and ends within 5 s of it. What is already so when
  standby starts counts at the first look.
- **During a dictation nothing changes, in the tray either.** A reason that is still there when it ends pauses
  standby then. One that came and went is forgotten.
- **A click on the tray item does what the item shows.** It ends a `standby_max_hours` pause and tries a failed
  microphone at once. The other automatic pauses end only with their cause.

**Sleep:** the first tick after a sleep closes the microphone, and the one 3 s later opens it. With Handy's
"always-on microphone" the stream stays open and is rebuilt only if it reported a failure.

**A failed microphone:**

- Standby pauses at once, with the tone, and tries again after 2, 5 and 30 s. If the third try fails too, the notice
  comes, and from then on it tries every 5 minutes. **The 60 s step of 4.4 is not used,** because the notice comes
  after three failures.
- The tries are silent. The standby-on tone comes when the microphone delivers sound again, and the notice goes.
- It only tries while nothing else pauses standby. A click on the tray item tries at once and starts the count over.
- A microphone counts as recovered after 60 s of work.
- As for a dictation, if the selected microphone is gone, the default one is used and becomes the selected one.

**A blocked microphone (4.5):**

- If Windows refuses, the notice comes at once, followed by a try every 5 minutes.
- **Digital silence counts only if not one sample was different from zero for 60 s since standby started** (10 s for
  each later try). Some drivers with noise suppression deliver zeros between words, so silence after the first sound
  means nothing. A microphone that is muted or blocked later, without its stream failing, therefore goes unnoticed.
- Its notice is "Microphone Is Silent", not "Microphone Access Denied": silence does not say which of the two it is.

**`standby_max_hours`** counts from the last start, wake, voice command or resume by the user. Dictations by hotkey
do not count.

**Known limits:**

- Any program that keeps a capture session active, such as a noise-cancelling service, pauses standby for as long as
  it runs. `"standby_pause_when_mic_busy": false` turns that check off.
- A program that records from a microphone other than the default one is missed.
- Fullscreen video in a browser is often not reported as fullscreen by Windows.
