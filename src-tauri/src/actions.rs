#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use crate::apple_intelligence;
use crate::audio_feedback::{play_feedback_sound, play_feedback_sound_blocking, SoundType};
use crate::audio_toolkit::VadPolicy;
use crate::jarvis_exec::{self, ActionOutcome, Beep, BlockReason, JarvisCommand, JarvisStep};
use crate::managers::audio::{recording_notice_code, AudioRecordingManager};
use crate::managers::history::HistoryManager;
use crate::managers::model::ModelManager;
use crate::managers::transcription::policy::{live_decode, LiveDecode, ModelTraits};
use crate::managers::transcription::StreamWorkKind;
use crate::managers::transcription::{Transcription, TranscriptionManager};
use crate::notices::{self, Notice, NoticeCode, NoticeSource};
use crate::session::{self, PastePlan, SessionDelivery, SessionReport, FOCUS_CHANGED};
use crate::settings::{get_settings, AppSettings, OverlayStyle, APPLE_INTELLIGENCE_PROVIDER_ID};
use crate::shortcut;
use crate::tray::{set_tray_state, TrayIconState};
use crate::utils::{
    self, show_processing_overlay, show_recording_overlay, show_transcribing_overlay,
};
use crate::voice_rules_file;
use crate::TranscriptionCoordinator;
use log::{debug, error, warn};
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use specta::Type;
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};
use tauri_specta::Event;
use voice_rules::Action;

/// How a dictation ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "lowercase")]
pub enum TranscriptionOutcome {
    /// The text was typed.
    Typed,
    /// Nothing was heard, so nothing was typed.
    Empty,
    /// The microphone sent only digital silence (e.g. muted).
    Silent,
    /// Transcribing or pasting failed.
    Failed,
}

/// Emitted when a dictation finishes (not on cancel); onboarding uses it to measure speed.
#[derive(Clone, Debug, Serialize, Deserialize, Type, tauri_specta::Event)]
pub struct TranscriptionCompleteEvent {
    pub outcome: TranscriptionOutcome,
    pub audio_seconds: f64,
    pub wait_seconds: f64,
}

fn emit_transcription_complete(
    app: &AppHandle,
    outcome: TranscriptionOutcome,
    sample_count: usize,
    stop_time: Instant,
) {
    let event = TranscriptionCompleteEvent {
        outcome,
        audio_seconds: sample_count as f64
            / crate::audio_toolkit::constants::WHISPER_SAMPLE_RATE as f64,
        wait_seconds: stop_time.elapsed().as_secs_f64(),
    };
    if let Err(e) = event.emit(app) {
        warn!("Failed to emit transcription complete: {e}");
    }
}

/// Nothing to type: `Silent` if the microphone sent only zeros, else `Empty`.
fn empty_outcome(input_silent: bool) -> TranscriptionOutcome {
    if input_silent {
        TranscriptionOutcome::Silent
    } else {
        TranscriptionOutcome::Empty
    }
}

/// Ends a dictation that has nothing to type. A microphone that sent only
/// digital silence (muted, or the wrong default device) gets a notice, so it
/// doesn't look like the model missed the speech (#1899).
fn finish_without_text(
    app: &AppHandle,
    input_silent: bool,
    sample_count: usize,
    stop_time: Instant,
) {
    if input_silent {
        warn!("The microphone sent only digital silence; nothing was transcribed");
        notices::raise(
            app,
            Notice::new(NoticeCode::MicrophoneSilent, NoticeSource::Dictation),
        );
    } else {
        utils::hide_recording_overlay(app);
    }
    set_tray_state(app, TrayIconState::Idle);
    emit_transcription_complete(app, empty_outcome(input_silent), sample_count, stop_time);
}

/// handy-voice: with a `config` (voice rules on), runs the `voice_rules`
/// engine (spoken formatting, trailing "send") on the text about to be
/// pasted. Returns the text to paste and whether to press the submit key
/// after it. Without one, the text passes through unchanged and nothing extra
/// is submitted.
fn apply_voice_rules(config: Option<&voice_rules::Config>, text: String) -> (String, bool) {
    let Some(config) = config else {
        return (text, false);
    };
    if text.is_empty() {
        return (text, false);
    }
    let out = voice_rules::process(&text, config);
    voice_rules_file::log_send_miss(&out);
    // `changed` is false when no rule fired; `text` is then the input as given.
    if out.changed {
        // Lengths only: no transcript content in the log.
        debug!(
            "Voice rules applied: changed={}, submit={} ({} -> {} chars)",
            out.changed,
            out.submit,
            text.chars().count(),
            out.text.chars().count()
        );
    }
    (out.text, out.submit)
}

const CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Deadline for the whole post-processing step, retries included. The HTTP
/// client only bounds connecting, so an endpoint that accepts the request and
/// never answers would otherwise hold the dictation until a proxy gives up.
const POST_PROCESS_TIMEOUT: Duration = Duration::from_secs(60);

/// handy-voice Jarvis: whether the recording that is running was armed by a
/// wake phrase alone just before (design note 2.1). Set at its start, read
/// at its stop.
static RECORDING_ARMED: AtomicBool = AtomicBool::new(false);

/// Bumped per recording session, so a late paste from an earlier session
/// doesn't reset the tray or hide the overlay of a newer one.
static RECORDING_SESSION: AtomicU64 = AtomicU64::new(0);

/// Starts a new recording session for UI ownership (see `RECORDING_SESSION`).
pub(crate) fn begin_recording_session() {
    RECORDING_SESSION.fetch_add(1, Ordering::SeqCst);
}

/// Drop guard that finishes the transcription pipeline, including immediate
/// model unloading on early exits.
pub(crate) struct FinishGuard(pub(crate) AppHandle, pub(crate) Arc<TranscriptionManager>);
impl Drop for FinishGuard {
    fn drop(&mut self) {
        self.1.maybe_unload_immediately("transcription session");
        if let Some(c) = self.0.try_state::<TranscriptionCoordinator>() {
            c.notify_processing_finished();
        }
        // The pipeline just freed its large transient buffers (captured PCM,
        // WAV copy, engine scratch); hand the cached pages back to the OS so
        // they don't sit in malloc arenas until they get swapped out (#1792).
        crate::memory::trim_freed_memory();
    }
}

/// What [`deliver_capture`] needs to finish one capture.
pub(crate) struct DeliveryContext {
    pub(crate) app: AppHandle,
    pub(crate) rm: Arc<AudioRecordingManager>,
    pub(crate) tm: Arc<TranscriptionManager>,
    pub(crate) hm: Arc<HistoryManager>,
    pub(crate) post_process: bool,
    /// Whether this capture's overlay is the streaming panel.
    pub(crate) use_streaming_overlay: bool,
    /// Cancel generation when the capture started finishing; a cancel after
    /// it abandons the delivery.
    pub(crate) cancel_generation: u64,
    /// The microphone sent only digital silence.
    pub(crate) input_silent: bool,
    pub(crate) stop_time: Instant,
    /// handy-voice: set for one utterance of a hands-free session; `None`
    /// for a normal recording, which is delivered exactly as before.
    pub(crate) session: Option<SessionDelivery>,
    /// handy-voice Jarvis: a wake phrase alone came just before, so this
    /// capture is a command even without one. Always false with Jarvis off.
    pub(crate) armed: bool,
}

/// Delivers one finished capture: saves the WAV, transcribes, post-processes,
/// saves history, runs the hook and voice rules, then pastes on its own
/// thread. Checks for a cancel between steps. Extracted unchanged from
/// `TranscribeAction::stop` so handy-voice session segments can share it.
pub(crate) async fn deliver_capture(samples: Vec<f32>, ctx: DeliveryContext) {
    let DeliveryContext {
        app: ah,
        rm,
        tm,
        hm,
        post_process,
        use_streaming_overlay,
        cancel_generation,
        input_silent,
        stop_time,
        session: voice_session,
        armed,
    } = ctx;

    if rm.was_cancelled_since(cancel_generation) {
        debug!("Transcription operation cancelled after recording stop");
        tm.cancel_stream();
        utils::hide_recording_overlay(&ah);
        set_tray_state(&ah, TrayIconState::Idle);
        return;
    }

    if samples.is_empty() {
        debug!("Recording produced no audio samples; skipping persistence");
        // Tear down any streaming worker so its channel doesn't leak
        // and block the next start_stream.
        tm.cancel_stream();
        finish_without_text(&ah, input_silent, 0, stop_time);
    } else {
        // Save WAV concurrently with transcription
        let sample_count = samples.len();
        let file_name = match &voice_session {
            // Session utterances can end within one second of each other.
            Some(s) => format!(
                "handy-{}-{}.wav",
                chrono::Utc::now().timestamp(),
                s.file_tag
            ),
            None => format!("handy-{}.wav", chrono::Utc::now().timestamp()),
        };
        let wav_path = hm.recordings_dir().join(&file_name);
        let wav_path_for_verify = wav_path.clone();
        let samples_for_wav = samples.clone();
        let wav_handle = tauri::async_runtime::spawn_blocking(move || {
            crate::audio_toolkit::save_wav_file(&wav_path, &samples_for_wav)
        });

        // Transcribe concurrently with WAV save: the live decode's
        // result when it has one (all audio was already fed to it),
        // otherwise a batch run of the samples. A cancel is surfaced
        // as an error, so it never starts a batch run.
        let transcription_time = Instant::now();
        let transcription_result = tm.transcribe_recording(samples);

        // Await WAV save and verify
        let wav_saved = match wav_handle.await {
            Ok(Ok(())) => {
                match crate::audio_toolkit::verify_wav_file(&wav_path_for_verify, sample_count) {
                    Ok(()) => true,
                    Err(e) => {
                        error!("WAV verification failed: {}", e);
                        false
                    }
                }
            }
            Ok(Err(e)) => {
                error!("Failed to save WAV file: {}", e);
                false
            }
            Err(e) => {
                error!("WAV save task panicked: {}", e);
                false
            }
        };

        if rm.was_cancelled_since(cancel_generation) {
            debug!("Transcription operation cancelled before output handling");
            utils::hide_recording_overlay(&ah);
            set_tray_state(&ah, TrayIconState::Idle);
            return;
        }

        match transcription_result {
            Ok(Transcription {
                text: transcription,
                language,
            }) => {
                debug!(
                    "Transcription completed in {:?}: '{}'",
                    transcription_time.elapsed(),
                    utils::redact_text(&transcription)
                );

                // handy-voice Jarvis (design note 1.3): a command is found on
                // the raw transcript, before post-processing and the hook,
                // and is never pasted. With `jarvis_enabled` off this is
                // `None` and nothing below changes.
                let jarvis = jarvis_exec::command_in(
                    get_settings(&ah).jarvis_enabled,
                    &transcription,
                    || voice_rules_file::config(&ah),
                    voice_session.is_some(),
                    armed,
                );
                if let Some(command) = jarvis {
                    if rm.was_cancelled_since(cancel_generation) {
                        debug!("Transcription operation cancelled before a Jarvis command");
                        utils::hide_recording_overlay(&ah);
                        set_tray_state(&ah, TrayIconState::Idle);
                        return;
                    }
                    // History keeps the raw transcript, as for dictation.
                    if wav_saved {
                        if let Err(err) =
                            hm.save_entry(file_name, transcription, false, None, None, language)
                        {
                            error!("Failed to save history entry: {}", err);
                        }
                    }
                    deliver_jarvis(
                        command,
                        JarvisFinish {
                            app: ah,
                            rm,
                            session: voice_session,
                            cancel_generation,
                            input_silent,
                            sample_count,
                            stop_time,
                        },
                    );
                    return;
                }

                if post_process {
                    if use_streaming_overlay {
                        tm.emit_stream_working(StreamWorkKind::Polishing);
                    } else {
                        show_processing_overlay(&ah);
                    }
                }
                let Some(processed) = complete_unless_cancelled(
                    process_transcription_output(&ah, &transcription, post_process),
                    || rm.was_cancelled_since(cancel_generation),
                )
                .await
                else {
                    debug!("Transcription operation cancelled during output handling");
                    utils::hide_recording_overlay(&ah);
                    set_tray_state(&ah, TrayIconState::Idle);
                    return;
                };

                if rm.was_cancelled_since(cancel_generation) {
                    debug!("Transcription operation cancelled before paste");
                    utils::hide_recording_overlay(&ah);
                    set_tray_state(&ah, TrayIconState::Idle);
                    return;
                }

                // Save to history if WAV was saved
                if wav_saved {
                    if let Err(err) = hm.save_entry(
                        file_name,
                        transcription,
                        post_process,
                        processed.post_processed_text.clone(),
                        processed.post_process_prompt.clone(),
                        language,
                    ) {
                        error!("Failed to save history entry: {}", err);
                    }
                }

                // The user's hook only changes what gets pasted;
                // history above keeps the text as produced.
                let Some(final_text) = complete_unless_cancelled(
                    crate::transcription_hook::apply(&ah, processed.final_text),
                    || rm.was_cancelled_since(cancel_generation),
                )
                .await
                else {
                    debug!("Transcription operation cancelled during hook");
                    utils::hide_recording_overlay(&ah);
                    set_tray_state(&ah, TrayIconState::Idle);
                    return;
                };

                // handy-voice rules, like the hook, change only
                // what gets pasted; history keeps the raw text.
                let (final_text, force_submit, control) = match &voice_session {
                    // A session also listens for "stop listening", with or
                    // without voice rules.
                    Some(s) => s.apply_rules(
                        get_settings(&ah).voice_rules_enabled,
                        final_text,
                        &voice_rules_file::config(&ah),
                    ),
                    None => {
                        let config = get_settings(&ah)
                            .voice_rules_enabled
                            .then(|| voice_rules_file::config(&ah));
                        let (text, submit) = apply_voice_rules(config.as_deref(), final_text);
                        (text, submit, None)
                    }
                };

                // A lone "send" leaves no text but still submits.
                if final_text.is_empty() && !force_submit {
                    match &voice_session {
                        // The session keeps listening: no end-of-dictation UI.
                        Some(s) => s.send(SessionReport {
                            control,
                            ..SessionReport::default()
                        }),
                        None => finish_without_text(&ah, input_silent, sample_count, stop_time),
                    }
                } else {
                    let ah_clone = ah.clone();
                    let paste_time = Instant::now();
                    let post_process_failed = processed.post_process_failed;
                    let rm_for_paste = Arc::clone(&rm);
                    // Taken before the paste thread exists, and so
                    // before the next session can start.
                    let session = RECORDING_SESSION.load(Ordering::SeqCst);
                    // Off the main thread: paste sleeps between steps, and a
                    // paste into Handy's own windows needs the main thread free.
                    std::thread::Builder::new()
                        .name("paste".into())
                        .spawn(move || {
                            if rm_for_paste.was_cancelled_since(cancel_generation) {
                                debug!("Transcription operation cancelled before paste");
                                utils::hide_recording_overlay(&ah_clone);
                                set_tray_state(&ah_clone, TrayIconState::Idle);
                                return;
                            }

                            // A new session may have taken over the
                            // UI while this paste ran.
                            let owns_ui = || RECORDING_SESSION.load(Ordering::SeqCst) == session;
                            // handy-voice session: the focus guard and the
                            // space before this utterance are decided now,
                            // just before pasting.
                            let window_now = voice_session
                                .as_ref()
                                .and_then(|_| utils::foreground_window_id());
                            let plan = voice_session
                                .as_ref()
                                .map(|s| s.plan(&final_text, window_now));
                            let focus_blocked = matches!(plan, Some(PastePlan::Blocked));
                            let final_text = match plan {
                                Some(PastePlan::Paste { prefix }) if !final_text.is_empty() => {
                                    format!("{prefix}{final_text}")
                                }
                                _ => final_text,
                            };
                            let session_text = voice_session.as_ref().map(|_| final_text.clone());
                            let never_submit =
                                voice_session.as_ref().is_some_and(|s| !s.may_submit);
                            let pasted = if focus_blocked {
                                Err(FOCUS_CHANGED.to_string())
                            } else if final_text.is_empty() {
                                utils::submit_without_paste(ah_clone.clone())
                            } else if force_submit || never_submit {
                                utils::paste_with_options(
                                    final_text,
                                    ah_clone.clone(),
                                    utils::PasteOptions {
                                        force_submit,
                                        never_submit,
                                    },
                                )
                            } else {
                                utils::paste(final_text, ah_clone.clone())
                            };
                            let (outcome, notice) = match pasted {
                                Ok(utils::PasteOutcome::Pasted) => {
                                    debug!(
                                        "Text pasted successfully in {:?}",
                                        paste_time.elapsed()
                                    );
                                    // Leave a newer session's notice alone.
                                    if owns_ui() {
                                        notices::clear(&ah_clone, NoticeSource::Dictation);
                                    }
                                    let notice = post_process_failed.then(|| {
                                        Notice::new(
                                            NoticeCode::PostProcessFailed,
                                            NoticeSource::Dictation,
                                        )
                                    });
                                    (TranscriptionOutcome::Typed, notice)
                                }
                                Ok(utils::PasteOutcome::Blocked) => (
                                    TranscriptionOutcome::Failed,
                                    Some(Notice::new(
                                        NoticeCode::PasteBlockedElevated,
                                        NoticeSource::Dictation,
                                    )),
                                ),
                                Err(e) => {
                                    error!("Failed to paste transcription: {}", e);
                                    (
                                        TranscriptionOutcome::Failed,
                                        Some(Notice::new(
                                            NoticeCode::PasteFailed,
                                            NoticeSource::Dictation,
                                        )),
                                    )
                                }
                            };
                            let notice = if focus_blocked {
                                notice.map(|n| n.with_detail(FOCUS_CHANGED.to_string()))
                            } else {
                                notice
                            };
                            let raised = notice.is_some();
                            match (owns_ui(), notice) {
                                (true, Some(notice)) => notices::raise(&ah_clone, notice),
                                // A session keeps its overlay up between utterances.
                                (true, None) if voice_session.is_some() => {}
                                (true, None) => utils::hide_recording_overlay(&ah_clone),
                                (false, Some(notice)) => {
                                    notices::raise_without_overlay(&ah_clone, notice)
                                }
                                (false, None) => {}
                            }
                            if owns_ui() && voice_session.is_none() {
                                set_tray_state(&ah_clone, TrayIconState::Idle);
                            }
                            emit_transcription_complete(
                                &ah_clone,
                                outcome,
                                sample_count,
                                stop_time,
                            );
                            if let (Some(s), Some(text)) = (&voice_session, session_text) {
                                let typed = outcome == TranscriptionOutcome::Typed;
                                s.send(SessionReport {
                                    pasted: typed.then(|| {
                                        s.pasted_text(
                                            text,
                                            window_now,
                                            force_submit,
                                            &get_settings(&ah_clone),
                                        )
                                    }),
                                    notice: raised,
                                    control,
                                    ..SessionReport::default()
                                });
                            }
                        })
                        .map(|_| ())
                        .unwrap_or_else(|e| {
                            error!("Failed to start the paste thread: {:?}", e);
                            utils::hide_recording_overlay(&ah);
                            set_tray_state(&ah, TrayIconState::Idle);
                            emit_transcription_complete(
                                &ah,
                                TranscriptionOutcome::Failed,
                                sample_count,
                                stop_time,
                            );
                        });
                }
            }
            Err(err) => {
                if rm.was_cancelled_since(cancel_generation) {
                    debug!("Transcription operation cancelled after transcription error");
                    utils::hide_recording_overlay(&ah);
                    set_tray_state(&ah, TrayIconState::Idle);
                    return;
                }

                error!("Transcription failed: {}", err);
                notices::raise(
                    &ah,
                    Notice::new(NoticeCode::TranscriptionFailed, NoticeSource::Dictation)
                        .with_detail(err.to_string()),
                );
                // Save entry with empty text so user can retry
                if wav_saved {
                    if let Err(save_err) =
                        hm.save_entry(file_name, String::new(), post_process, None, None, None)
                    {
                        error!("Failed to save failed history entry: {}", save_err);
                    }
                }
                if let Some(s) = &voice_session {
                    s.send(SessionReport {
                        notice: true,
                        ..SessionReport::default()
                    });
                }
                set_tray_state(&ah, TrayIconState::Idle);
                emit_transcription_complete(
                    &ah,
                    TranscriptionOutcome::Failed,
                    sample_count,
                    stop_time,
                );
            }
        }
    }
}

/// handy-voice: what [`deliver_jarvis`] needs besides the command.
struct JarvisFinish {
    app: AppHandle,
    rm: Arc<AudioRecordingManager>,
    session: Option<SessionDelivery>,
    cancel_generation: u64,
    input_silent: bool,
    sample_count: usize,
    stop_time: Instant,
}

/// handy-voice: finishes a capture that is a Jarvis command (design note
/// 1.3). Runs, arms or swallows it; never pastes. The beeps
/// (`jarvis_exec::system_beep`) play whatever the audio feedback setting says.
fn deliver_jarvis(command: JarvisCommand, f: JarvisFinish) {
    let JarvisFinish {
        app,
        rm,
        session: voice_session,
        cancel_generation,
        input_silent,
        sample_count,
        stop_time,
    } = f;
    let control = command.control;
    let action = match command.step {
        JarvisStep::Run(action) => action,
        step => {
            let mut armed = None;
            match step {
                JarvisStep::Arm => {
                    // A session arms from this utterance's speech times (its
                    // worker); a single recording arms the next one from now.
                    if voice_session.is_none() {
                        jarvis_exec::arm_next_recording(command.arm_seconds);
                    }
                    armed = Some(command.arm_seconds);
                    jarvis_exec::system_beep(Beep::Armed);
                    debug!("jarvis armed");
                }
                JarvisStep::Swallow => {
                    jarvis_exec::system_beep(Beep::Error);
                    debug!("jarvis unmatched result=swallowed");
                }
                JarvisStep::Run(_) | JarvisStep::Nothing => {}
            }
            match &voice_session {
                // The session keeps listening (or ends on `control`).
                Some(s) => s.send(SessionReport {
                    control,
                    armed,
                    ..SessionReport::default()
                }),
                None => finish_without_text(&app, input_silent, sample_count, stop_time),
            }
            return;
        }
    };
    let session = RECORDING_SESSION.load(Ordering::SeqCst);
    let ah = app.clone();
    let in_session = voice_session.is_some();
    // Off the async runtime, like a paste: the input hops to the main thread.
    let spawned = std::thread::Builder::new()
        .name("jarvis".into())
        .spawn(move || {
            if rm.was_cancelled_since(cancel_generation) {
                debug!("Transcription operation cancelled before a Jarvis command");
                utils::hide_recording_overlay(&ah);
                set_tray_state(&ah, TrayIconState::Idle);
                return;
            }
            let owns_ui = || RECORDING_SESSION.load(Ordering::SeqCst) == session;
            // A session's focus guard, decided now, just before acting.
            let window_now = voice_session
                .as_ref()
                .and_then(|_| utils::foreground_window_id());
            let focus_blocked = voice_session
                .as_ref()
                .is_some_and(|s| !s.command_allowed(action, window_now));
            let (outcome, notice) = if focus_blocked {
                debug!("jarvis blocked reason=focus_changed");
                jarvis_exec::system_beep(Beep::Error);
                (
                    TranscriptionOutcome::Failed,
                    Some(
                        Notice::new(NoticeCode::PasteFailed, NoticeSource::Dictation)
                            .with_detail(FOCUS_CHANGED.to_string()),
                    ),
                )
            } else {
                command_outcome(&jarvis_exec::run(&ah, action))
            };
            let raised = notice.is_some();
            match (owns_ui(), notice) {
                (true, Some(notice)) => notices::raise(&ah, notice),
                (true, None) => {
                    notices::clear(&ah, NoticeSource::Dictation);
                    // A session keeps its overlay up between utterances.
                    if voice_session.is_none() {
                        utils::hide_recording_overlay(&ah);
                    }
                }
                (false, Some(notice)) => notices::raise_without_overlay(&ah, notice),
                (false, None) => {}
            }
            if owns_ui() && voice_session.is_none() {
                set_tray_state(&ah, TrayIconState::Idle);
            }
            emit_transcription_complete(&ah, outcome, sample_count, stop_time);
            if let Some(s) = &voice_session {
                s.send(SessionReport {
                    notice: raised,
                    control,
                    action: true,
                    stop: action == Action::Stop,
                    ..SessionReport::default()
                });
            }
        });
    if let Err(e) = spawned {
        error!("Failed to start the Jarvis thread: {:?}", e);
        // A session's worker sees the report channel close and goes on.
        if !in_session {
            utils::hide_recording_overlay(&app);
            set_tray_state(&app, TrayIconState::Idle);
        }
        emit_transcription_complete(&app, TranscriptionOutcome::Failed, sample_count, stop_time);
    }
}

/// handy-voice: how a Jarvis action's result shows (design note 1.3): typed
/// when it ran, failed otherwise. An elevated window gets the paste's notice;
/// a rate limit or held modifier keys only the error beep `run` played.
fn command_outcome(outcome: &ActionOutcome) -> (TranscriptionOutcome, Option<Notice>) {
    match outcome {
        ActionOutcome::Done => (TranscriptionOutcome::Typed, None),
        ActionOutcome::Blocked(BlockReason::Elevated) => (
            TranscriptionOutcome::Failed,
            Some(Notice::new(
                NoticeCode::PasteBlockedElevated,
                NoticeSource::Dictation,
            )),
        ),
        ActionOutcome::Blocked(_) => (TranscriptionOutcome::Failed, None),
        ActionOutcome::Failed(e) => (
            TranscriptionOutcome::Failed,
            Some(
                Notice::new(NoticeCode::PasteFailed, NoticeSource::Dictation)
                    .with_detail(e.clone()),
            ),
        ),
    }
}

// Shortcut Action Trait
pub trait ShortcutAction: Send + Sync {
    fn start(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str);
    fn stop(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str);
}

// Transcribe Action
struct TranscribeAction {
    post_process: bool,
}

/// Field name for structured output JSON schema
const TRANSCRIPTION_FIELD: &str = "transcription";

/// Strip invisible Unicode characters that some LLMs may insert
fn strip_invisible_chars(s: &str) -> String {
    s.replace(['\u{200B}', '\u{200C}', '\u{200D}', '\u{FEFF}'], "")
}

/// Strip a leading `<think>...</think>` block. Some endpoints can't disable
/// reasoning, and some local servers put the reasoning text into `content`
/// instead of a separate field — without this the user would get the model's
/// chain of thought pasted along with the cleaned transcription.
fn strip_think_block(s: &str) -> &str {
    if let Some(rest) = s.trim_start().strip_prefix("<think>") {
        if let Some(end) = rest.find("</think>") {
            return rest[end + "</think>".len()..].trim_start();
        }
    }
    s
}

/// Build a system prompt from the user's prompt template.
/// Removes `${output}` placeholder since the transcription is sent as the user message.
fn build_system_prompt(prompt_template: &str) -> String {
    prompt_template.replace("${output}", "").trim().to_string()
}

/// Returns `true` when a transcription has no meaningful content to
/// post-process (empty or whitespace-only). Used to skip the post-processing
/// LLM call when nothing was actually transcribed, which would otherwise make
/// the model reply with an error message such as "you need to provide the
/// transcription".
fn is_blank_transcription(transcription: &str) -> bool {
    transcription.trim().is_empty()
}

fn non_blank_post_processed_text(text: String) -> Option<String> {
    if is_blank_transcription(&text) {
        warn!(
            "Post-processing returned an empty response. Falling back to original transcription."
        );
        None
    } else {
        Some(text)
    }
}

async fn complete_unless_cancelled<F, C>(operation: F, is_cancelled: C) -> Option<F::Output>
where
    F: Future,
    C: Fn() -> bool,
{
    tokio::pin!(operation);

    loop {
        if is_cancelled() {
            return None;
        }

        if let Ok(result) =
            tokio::time::timeout(CANCELLATION_POLL_INTERVAL, operation.as_mut()).await
        {
            return Some(result);
        }
    }
}

fn should_use_streaming_overlay(style: OverlayStyle, is_streaming: bool) -> bool {
    style == OverlayStyle::Live && is_streaming
}

/// What became of a transcription's post-processing.
#[derive(Debug, PartialEq, Eq)]
enum PostProcessOutcome {
    /// There was no speech to process.
    Skipped,
    Done(String),
    /// The user asked for it, but it couldn't run or produced nothing, so the
    /// transcript goes out as it is.
    Failed,
}

async fn post_process_transcription(
    settings: &AppSettings,
    transcription: &str,
) -> PostProcessOutcome {
    if is_blank_transcription(transcription) {
        debug!("Post-processing skipped because the transcription is empty");
        return PostProcessOutcome::Skipped;
    }

    let provider = match settings.active_post_process_provider().cloned() {
        Some(provider) => provider,
        None => {
            debug!("Post-processing enabled but no provider is selected");
            return PostProcessOutcome::Failed;
        }
    };

    let model = settings
        .post_process_models
        .get(&provider.id)
        .cloned()
        .unwrap_or_default();

    if model.trim().is_empty() {
        debug!(
            "Post-processing skipped because provider '{}' has no model configured",
            provider.id
        );
        return PostProcessOutcome::Failed;
    }

    let selected_prompt_id = match &settings.post_process_selected_prompt_id {
        Some(id) => id.clone(),
        None => {
            debug!("Post-processing skipped because no prompt is selected");
            return PostProcessOutcome::Failed;
        }
    };

    let prompt = match settings
        .post_process_prompts
        .iter()
        .find(|prompt| prompt.id == selected_prompt_id)
    {
        Some(prompt) => prompt.prompt.clone(),
        None => {
            debug!(
                "Post-processing skipped because prompt '{}' was not found",
                selected_prompt_id
            );
            return PostProcessOutcome::Failed;
        }
    };

    if prompt.trim().is_empty() {
        debug!("Post-processing skipped because the selected prompt is empty");
        return PostProcessOutcome::Failed;
    }

    debug!(
        "Starting LLM post-processing with provider '{}' (model: {})",
        provider.id, model
    );

    let api_key = settings
        .post_process_api_keys
        .get(&provider.id)
        .cloned()
        .unwrap_or_default();

    // Ask these providers to skip reasoning/thinking — post-processing rarely
    // benefits from it and it adds seconds of latency. llm_client picks the
    // field the endpoint understands and retries without it if rejected.
    let disable_reasoning = matches!(provider.id.as_str(), "custom" | "openrouter");

    if provider.supports_structured_output {
        debug!("Using structured outputs for provider '{}'", provider.id);

        let system_prompt = build_system_prompt(&prompt);
        let user_content = transcription.to_string();

        // Handle Apple Intelligence separately since it uses native Swift APIs
        if provider.id == APPLE_INTELLIGENCE_PROVIDER_ID {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            {
                if !apple_intelligence::check_apple_intelligence_availability() {
                    debug!(
                        "Apple Intelligence selected but not currently available on this device"
                    );
                    return PostProcessOutcome::Failed;
                }

                let token_limit = model.trim().parse::<i32>().unwrap_or(0);
                return match apple_intelligence::process_text_with_system_prompt(
                    &system_prompt,
                    &user_content,
                    token_limit,
                ) {
                    Ok(result) => {
                        if result.trim().is_empty() {
                            debug!("Apple Intelligence returned an empty response");
                            PostProcessOutcome::Failed
                        } else {
                            let result = strip_invisible_chars(&result);
                            debug!(
                                "Apple Intelligence post-processing succeeded. Output length: {} chars",
                                result.len()
                            );
                            PostProcessOutcome::Done(result)
                        }
                    }
                    Err(err) => {
                        error!("Apple Intelligence post-processing failed: {}", err);
                        PostProcessOutcome::Failed
                    }
                };
            }

            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            {
                debug!("Apple Intelligence provider selected on unsupported platform");
                return PostProcessOutcome::Failed;
            }
        }

        // Define JSON schema for transcription output
        let json_schema = serde_json::json!({
            "type": "object",
            "properties": {
                (TRANSCRIPTION_FIELD): {
                    "type": "string",
                    "description": "The cleaned and processed transcription text"
                }
            },
            "required": [TRANSCRIPTION_FIELD],
            "additionalProperties": false
        });

        match crate::llm_client::send_chat_completion_with_schema(
            &provider,
            api_key.clone(),
            &model,
            user_content,
            Some(system_prompt),
            Some(json_schema),
            disable_reasoning,
        )
        .await
        {
            Ok(Some(content)) => {
                // Parse the JSON response to extract the transcription field
                let content = strip_think_block(&content);
                match serde_json::from_str::<serde_json::Value>(content) {
                    Ok(json) => {
                        if let Some(transcription_value) =
                            json.get(TRANSCRIPTION_FIELD).and_then(|t| t.as_str())
                        {
                            let result = strip_invisible_chars(transcription_value);
                            debug!(
                                "Structured output post-processing succeeded for provider '{}'. Output length: {} chars",
                                provider.id,
                                result.len()
                            );
                            return PostProcessOutcome::Done(result);
                        } else {
                            error!("Structured output response missing 'transcription' field");
                            return PostProcessOutcome::Done(strip_invisible_chars(content));
                        }
                    }
                    Err(e) => {
                        error!(
                            "Failed to parse structured output JSON: {}. Returning raw content.",
                            e
                        );
                        return PostProcessOutcome::Done(strip_invisible_chars(content));
                    }
                }
            }
            Ok(None) => {
                error!("LLM API response has no content");
                return PostProcessOutcome::Failed;
            }
            Err(e) => {
                warn!(
                    "Structured output failed for provider '{}': {}. Falling back to legacy mode.",
                    provider.id, e
                );
                // Fall through to legacy mode below
            }
        }
    }

    // Legacy mode: Replace ${output} variable in the prompt with the actual text
    let processed_prompt = prompt.replace("${output}", transcription);
    debug!("Processed prompt length: {} chars", processed_prompt.len());

    match crate::llm_client::send_chat_completion(
        &provider,
        api_key,
        &model,
        processed_prompt,
        disable_reasoning,
    )
    .await
    {
        Ok(Some(content)) => {
            let content = strip_invisible_chars(strip_think_block(&content));
            debug!(
                "LLM post-processing succeeded for provider '{}'. Output length: {} chars",
                provider.id,
                content.len()
            );
            PostProcessOutcome::Done(content)
        }
        Ok(None) => {
            error!("LLM API response has no content");
            PostProcessOutcome::Failed
        }
        Err(e) => {
            error!(
                "LLM post-processing failed for provider '{}': {}. Falling back to original transcription.",
                provider.id,
                e
            );
            PostProcessOutcome::Failed
        }
    }
}

pub(crate) struct ProcessedTranscription {
    pub final_text: String,
    pub post_processed_text: Option<String>,
    pub post_process_prompt: Option<String>,
    /// `final_text` is the bare transcript because post-processing failed.
    pub post_process_failed: bool,
}

pub(crate) async fn process_transcription_output(
    app: &AppHandle,
    transcription: &str,
    post_process: bool,
) -> ProcessedTranscription {
    let settings = get_settings(app);
    let mut final_text = transcription.to_string();
    let mut post_processed_text: Option<String> = None;
    let mut post_process_prompt: Option<String> = None;
    let mut post_process_failed = false;

    if post_process {
        // A reply that's blank once cleaned is no better than none.
        let outcome = match tokio::time::timeout(
            POST_PROCESS_TIMEOUT,
            post_process_transcription(&settings, &final_text),
        )
        .await
        {
            Ok(PostProcessOutcome::Done(text)) => non_blank_post_processed_text(text)
                .map_or(PostProcessOutcome::Failed, PostProcessOutcome::Done),
            Ok(outcome) => outcome,
            Err(_) => {
                warn!(
                    "Post-processing timed out after {:?}; pasting the original transcription",
                    POST_PROCESS_TIMEOUT
                );
                PostProcessOutcome::Failed
            }
        };
        match outcome {
            PostProcessOutcome::Skipped => {}
            PostProcessOutcome::Failed => post_process_failed = true,
            PostProcessOutcome::Done(processed_text) => {
                post_processed_text = Some(processed_text.clone());
                final_text = processed_text;

                if let Some(prompt_id) = &settings.post_process_selected_prompt_id {
                    if let Some(prompt) = settings
                        .post_process_prompts
                        .iter()
                        .find(|prompt| &prompt.id == prompt_id)
                    {
                        post_process_prompt = Some(prompt.prompt.clone());
                    }
                }
            }
        }
    }

    ProcessedTranscription {
        final_text,
        post_processed_text,
        post_process_prompt,
        post_process_failed,
    }
}

/// Starts loading the ASR and VAD models, in parallel and in the background.
/// False, after telling the user why, if nothing can transcribe a recording:
/// then don't open the mic.
pub(crate) fn prepare_to_record(app: &AppHandle) -> bool {
    let tm = app.state::<Arc<TranscriptionManager>>();
    let rm = app.state::<Arc<AudioRecordingManager>>();

    // An empty selection has nothing to load; the check below says so.
    let selected_model = get_settings(app).selected_model;
    let load_started = !selected_model.is_empty() && tm.initiate_model_load(true);
    let rm_clone = Arc::clone(&rm);
    std::thread::spawn(move || {
        if let Err(e) = rm_clone.preload_vad() {
            debug!("VAD pre-load failed: {}", e);
        }
    });

    // A load started above reports its own failure; one already running
    // doesn't.
    if !tm.is_model_loaded() {
        if selected_model.is_empty() {
            warn!("Not starting recording: no model is selected");
            tm.raise_no_model_selected();
            return false;
        }
        if let Err(e) = app
            .state::<Arc<ModelManager>>()
            .get_model_path(&selected_model)
        {
            warn!("Not starting recording: no model can transcribe it ({})", e);
            if !load_started {
                tm.raise_model_load_failed(&selected_model, &e);
            }
            return false;
        }
    }
    true
}

impl ShortcutAction for TranscribeAction {
    fn start(&self, app: &AppHandle, binding_id: &str, _shortcut_str: &str) {
        let start_time = Instant::now();
        debug!("TranscribeAction::start called for binding: {}", binding_id);

        let tm = app.state::<Arc<TranscriptionManager>>();
        let rm = app.state::<Arc<AudioRecordingManager>>();

        let kickoff_started = Instant::now();
        if !prepare_to_record(app) {
            return;
        }
        let kickoff_elapsed = kickoff_started.elapsed();

        // handy-voice: with session mode on and Toggle activation, this press
        // starts a hands-free session instead of a single recording.
        if session::applies(&get_settings(app)) {
            session::start(app, binding_id, self.post_process);
            debug!(
                "TranscribeAction::start (session) completed in {:?}",
                start_time.elapsed()
            );
            return;
        }

        let binding_id = binding_id.to_string();
        RECORDING_SESSION.fetch_add(1, Ordering::SeqCst);
        let tray_started = Instant::now();
        set_tray_state(app, TrayIconState::Recording);
        let tray_elapsed = tray_started.elapsed();

        // Get the microphone mode to determine audio feedback timing
        let plan_started = Instant::now();
        let settings = get_settings(app);
        // handy-voice Jarvis (design note 2.1): a wake phrase alone in the
        // last recording arms this one if it starts in time. Always false,
        // and the arm never read, with Jarvis off.
        let armed = settings.jarvis_enabled && jarvis_exec::take_recording_arm(start_time);
        RECORDING_ARMED.store(armed, Ordering::SeqCst);
        let is_always_on = settings.always_on_microphone;

        let selected_model_info = app
            .state::<Arc<ModelManager>>()
            .get_model_info(&settings.selected_model);

        // Use the app-facing model capability as the single pre-recording source
        // for live streaming decisions. Unknown support is represented as false
        // until the model registry is updated by discovery or runtime load.
        let model_supports_streaming = selected_model_info
            .as_ref()
            .map(|m| m.supports_streaming)
            .unwrap_or(false);
        let vad_policy = if !settings.vad_enabled {
            VadPolicy::Disabled
        } else if model_supports_streaming {
            VadPolicy::Streaming
        } else {
            VadPolicy::Offline
        };
        // Before the model loads, whether it keeps its accuracy on long audio
        // is unknown, so assume not: the worker decides again with the loaded
        // model, and a wrong guess costs only an idle worker.
        let expected_model = ModelTraits {
            streaming: model_supports_streaming,
            long_form: false,
        };
        if live_decode(expected_model, settings.long_form_chunking) != LiveDecode::None {
            tm.start_stream();
        }
        let plan_elapsed = plan_started.elapsed();

        // Sizing the overlay follows the same advertised capability. A model that
        // doesn't stream (or whose capability is not known yet) gets the compact
        // pill instead of an oversized transparent live window.
        let overlay_started = Instant::now();
        match settings.overlay_style {
            OverlayStyle::Live if model_supports_streaming => utils::show_streaming_overlay(app),
            OverlayStyle::Live | OverlayStyle::Minimal => show_recording_overlay(app),
            OverlayStyle::None => {} // show_overlay_state no-ops on None anyway
        }
        // Everything above runs before capture can begin, so each span here is
        // added keypress->capture latency.
        debug!(
            "start-path pre-recording steps: model_kickoff={:?} tray={:?} settings+stream_plan={:?} overlay={:?}",
            kickoff_elapsed,
            tray_elapsed,
            plan_elapsed,
            overlay_started.elapsed()
        );
        debug!("Microphone mode - always_on: {}", is_always_on);

        let mut recording_error: Option<anyhow::Error> = None;
        let recording_start_time = Instant::now();
        match rm.try_start_recording(&binding_id, vad_policy) {
            Ok(readiness) => {
                debug!(
                    "Recording request accepted in {:?}; waiting for first microphone samples",
                    recording_start_time.elapsed()
                );
                let generation = readiness.generation();
                let app_clone = app.clone();
                let rm_clone = Arc::clone(&rm);
                std::thread::spawn(move || {
                    if !readiness.wait() {
                        debug!("Microphone readiness wait ended without receiving samples");
                        return;
                    }

                    // Development-only preview hook for evaluating the brief
                    // arming animation on hardware that normally starts too fast
                    // to make it visible.
                    #[cfg(debug_assertions)]
                    if let Ok(delay_ms) = std::env::var("HANDY_DEBUG_MIC_READY_DELAY_MS")
                        .unwrap_or_default()
                        .parse::<u64>()
                    {
                        let delay_ms = delay_ms.min(10_000);
                        if delay_ms > 0 {
                            debug!("Delaying microphone-ready cue by {delay_ms}ms for UI preview");
                            std::thread::sleep(Duration::from_millis(delay_ms));
                        }
                    }

                    if !rm_clone.is_recording_readiness_current(generation) {
                        debug!("Microphone became ready for an inactive recording");
                        return;
                    }

                    debug!("Microphone is receiving samples; recording is ready");
                    utils::emit_recording_ready(&app_clone);

                    // The start chime is a readiness cue, so it must follow the
                    // first real input callback rather than Stream::play() or a
                    // fixed delay. The helper returns immediately when feedback
                    // is disabled; mute still follows the same readiness point.
                    if rm_clone.is_recording_readiness_current(generation) {
                        play_feedback_sound_blocking(&app_clone, SoundType::Start);
                    }
                    if rm_clone.is_recording_readiness_current(generation) {
                        rm_clone.apply_mute();
                    }
                });
            }
            Err(e) => {
                debug!("Failed to start recording: {}", e);
                recording_error = Some(e);
            }
        }

        if recording_error.is_none() {
            // Dynamically register the cancel shortcut in a separate task to avoid deadlock
            shortcut::register_cancel_shortcut(app);
        } else {
            // Starting failed (for example due to blocked microphone permissions).
            // Revert UI state so we don't stay stuck in the recording overlay.
            tm.cancel_stream();
            set_tray_state(app, TrayIconState::Idle);
            if let Some(err) = recording_error {
                notices::raise(
                    app,
                    Notice::new(recording_notice_code(&err), NoticeSource::Dictation)
                        .with_detail(format!("{err:#}")),
                );
            }
        }

        debug!(
            "TranscribeAction::start completed in {:?}",
            start_time.elapsed()
        );
    }

    fn stop(&self, app: &AppHandle, binding_id: &str, _shortcut_str: &str) {
        // handy-voice: a live hands-free session ends here; otherwise this is
        // the normal single-recording stop below.
        if session::stop_if_live(app) {
            return;
        }

        // Prevent a slow microphone from emitting a ready event or start chime
        // after the user has already requested stop.
        app.state::<Arc<AudioRecordingManager>>()
            .invalidate_recording_readiness();

        // Unregister the cancel shortcut when transcription stops
        shortcut::unregister_cancel_shortcut(app);

        let stop_time = Instant::now();
        debug!("TranscribeAction::stop called for binding: {}", binding_id);

        let ah = app.clone();
        let rm = Arc::clone(&app.state::<Arc<AudioRecordingManager>>());
        let tm = Arc::clone(&app.state::<Arc<TranscriptionManager>>());
        let hm = Arc::clone(&app.state::<Arc<HistoryManager>>());

        set_tray_state(app, TrayIconState::Transcribing);
        // Stop should give immediate visual feedback. Live streaming can keep
        // the larger panel, but it still switches from listening to a working
        // spinner while the stream finalizes. Non-streaming paths use the
        // compact transcribing pill (None no-ops in show_*).
        let style = get_settings(app).overlay_style;
        // Capture this before finalizing the stream so every later working state
        // targets the same overlay that was shown for this transcription.
        let use_streaming_overlay = should_use_streaming_overlay(style, tm.is_streaming());
        if use_streaming_overlay {
            tm.emit_stream_working(StreamWorkKind::Transcribing);
        } else {
            show_transcribing_overlay(app);
        }

        // Unmute before playing audio feedback so the stop sound is audible
        rm.remove_mute();

        // Play audio feedback for recording stop
        play_feedback_sound(app, SoundType::Stop);

        let binding_id = binding_id.to_string(); // Clone binding_id for the async task
        let post_process = self.post_process;
        let cancel_generation = rm.cancel_generation();
        let armed = RECORDING_ARMED.swap(false, Ordering::SeqCst);

        tauri::async_runtime::spawn(async move {
            let _guard = FinishGuard(ah.clone(), Arc::clone(&tm));
            debug!(
                "Starting async transcription task for binding: {}",
                binding_id
            );

            let stop_recording_time = Instant::now();
            if let Some(samples) = rm.stop_recording(&binding_id, cancel_generation) {
                // Read now: by the time transcribing ends, another take may
                // have replaced it.
                let input_silent = rm.last_input_silent();
                debug!(
                    "Recording stopped and samples retrieved in {:?}, sample count: {}",
                    stop_recording_time.elapsed(),
                    samples.len()
                );

                deliver_capture(
                    samples,
                    DeliveryContext {
                        app: ah.clone(),
                        rm: Arc::clone(&rm),
                        tm: Arc::clone(&tm),
                        hm: Arc::clone(&hm),
                        post_process,
                        use_streaming_overlay,
                        cancel_generation,
                        input_silent,
                        stop_time,
                        session: None,
                        armed,
                    },
                )
                .await;
            } else {
                debug!("No samples retrieved from recording stop");
                // Tear down any streaming worker so its channel doesn't leak.
                tm.cancel_stream();
                utils::hide_recording_overlay(&ah);
                set_tray_state(&ah, TrayIconState::Idle);
                if !rm.was_cancelled_since(cancel_generation) {
                    emit_transcription_complete(&ah, TranscriptionOutcome::Empty, 0, stop_time);
                }
            }
        });

        debug!(
            "TranscribeAction::stop completed in {:?}",
            stop_time.elapsed()
        );
    }
}

// Cancel Action
struct CancelAction;

impl ShortcutAction for CancelAction {
    fn start(&self, app: &AppHandle, _binding_id: &str, _shortcut_str: &str) {
        utils::cancel_current_operation(app);
    }

    fn stop(&self, _app: &AppHandle, _binding_id: &str, _shortcut_str: &str) {
        // Nothing to do on stop for cancel
    }
}

// Test Action
struct TestAction;

impl ShortcutAction for TestAction {
    fn start(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str) {
        log::info!(
            "Shortcut ID '{}': Started - {} (App: {})", // Changed "Pressed" to "Started" for consistency
            binding_id,
            shortcut_str,
            app.package_info().name
        );
    }

    fn stop(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str) {
        log::info!(
            "Shortcut ID '{}': Stopped - {} (App: {})", // Changed "Released" to "Stopped" for consistency
            binding_id,
            shortcut_str,
            app.package_info().name
        );
    }
}

// Static Action Map
pub static ACTION_MAP: Lazy<HashMap<String, Arc<dyn ShortcutAction>>> = Lazy::new(|| {
    let mut map = HashMap::new();
    map.insert(
        "transcribe".to_string(),
        Arc::new(TranscribeAction {
            post_process: false,
        }) as Arc<dyn ShortcutAction>,
    );
    map.insert(
        "transcribe_with_post_process".to_string(),
        Arc::new(TranscribeAction { post_process: true }) as Arc<dyn ShortcutAction>,
    );
    map.insert(
        "cancel".to_string(),
        Arc::new(CancelAction) as Arc<dyn ShortcutAction>,
    );
    map.insert(
        "test".to_string(),
        Arc::new(TestAction) as Arc<dyn ShortcutAction>,
    );
    map
});

#[cfg(test)]
mod tests {
    use super::{
        apply_voice_rules, command_outcome, complete_unless_cancelled, is_blank_transcription,
        non_blank_post_processed_text, post_process_transcription, should_use_streaming_overlay,
        strip_invisible_chars, strip_think_block, PostProcessOutcome,
    };
    use crate::settings::{get_default_settings, AppSettings, OverlayStyle};
    use std::future;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    fn rules(enabled: bool, text: &str) -> (String, bool) {
        let config = voice_rules::Config::default();
        apply_voice_rules(enabled.then_some(&config), text.to_string())
    }

    // ---- handy-voice Jarvis: the gate and the branches of deliver_capture.
    use super::TranscriptionOutcome;
    use crate::jarvis_exec::{
        command_in, ActionOutcome, ArmDeadline, BlockReason, JarvisCommand, JarvisStep,
    };
    use crate::notices::NoticeCode;
    use voice_rules::{Action, Config};

    fn defaults() -> Arc<Config> {
        Arc::new(Config::default())
    }

    /// What `deliver_capture` does with one single-recording transcript.
    fn single(text: &str, armed: bool) -> Option<JarvisCommand> {
        command_in(true, text, defaults, false, armed)
    }

    fn step(text: &str, armed: bool) -> Option<JarvisStep> {
        single(text, armed).map(|c| c.step)
    }

    #[test]
    fn jarvis_off_takes_no_jarvis_path() {
        // With jarvis_enabled false the rules file is not even read, and every
        // transcript goes down the existing paste path unchanged.
        for text in [
            "Jarvis new tab",
            "Jarvis",
            "Hey Jarvis, scroll down.",
            "Jarvis open the door",
            "Jarvis stop listening",
            "scroll down",
            "Sounds good. Send.",
        ] {
            for (in_session, armed) in [(false, false), (false, true), (true, false), (true, true)]
            {
                let command = command_in(
                    false,
                    text,
                    || panic!("the rules file was read with Jarvis off"),
                    in_session,
                    armed,
                );
                assert_eq!(command, None, "{text:?}");
            }
        }
    }

    #[test]
    fn single_recording_jarvis_branches() {
        assert_eq!(
            step("Jarvis new tab", false),
            Some(JarvisStep::Run(Action::NewTab))
        );
        assert_eq!(
            step("Hey Jarvis, scroll down please.", false),
            Some(JarvisStep::Run(Action::Scroll { notches: 5 }))
        );
        assert_eq!(step("Jarvis.", false), Some(JarvisStep::Arm));
        assert_eq!(
            step("Jarvis open the door", false),
            Some(JarvisStep::Swallow)
        );
        // Normal dictation: the existing path, post-processing and hook included.
        for text in [
            "I told Jarvis about the trip",
            "Sounds good. Jarvis new tab.",
            "Jarvis is my favourite character in films",
            "scroll down",
        ] {
            assert_eq!(step(text, false), None, "{text:?}");
        }
        // A single recording has no session control: two unmatched words.
        let stop = single("Jarvis stop listening", false).unwrap();
        assert_eq!((stop.step, stop.control), (JarvisStep::Swallow, None));
        // The arm length comes from the rules file.
        let c = Arc::new(Config::from_json(r#"{"jarvis_arm_seconds": 7}"#).unwrap());
        let arm = command_in(true, "Jarvis", move || c, false, false).unwrap();
        assert_eq!((arm.step, arm.arm_seconds), (JarvisStep::Arm, 7));
        assert_eq!(single("Jarvis", false).unwrap().arm_seconds, 4);
    }

    #[test]
    fn jarvis_alone_arms_the_next_recording_until_it_expires() {
        let t0 = std::time::Instant::now();
        let secs = |s: u64| t0 + Duration::from_secs(s);
        let arm = single("Jarvis", false).unwrap();
        assert_eq!(arm.step, JarvisStep::Arm);
        // The next recording starts 3 s after the arm beep: a command.
        let mut deadline = ArmDeadline::new();
        deadline.arm(t0, arm.arm_seconds);
        let armed = deadline.take(secs(3));
        assert!(armed);
        assert_eq!(
            step("scroll down", armed),
            Some(JarvisStep::Run(Action::Scroll { notches: 5 }))
        );
        // One recording uses the arm: the one after is dictation again.
        assert_eq!(step("scroll down", deadline.take(secs(4))), None);
        // Started 6 s after the beep: expired, so pasted as text.
        deadline.arm(t0, arm.arm_seconds);
        let armed = deadline.take(secs(6));
        assert!(!armed);
        assert_eq!(step("scroll down", armed), None);
        // Armed but long: still dictation; armed and a few odd words: swallowed.
        assert_eq!(step("this is a normal sentence", true), None);
        assert_eq!(step("thanks", true), Some(JarvisStep::Swallow));
    }

    #[test]
    fn session_jarvis_branches() {
        use voice_rules::Control;
        let session = |text: &str| command_in(true, text, defaults, true, false).unwrap();
        // A trailing "stop listening" after a command still ends the session.
        let c = session("Jarvis scroll down. Stop listening.");
        assert_eq!(c.step, JarvisStep::Run(Action::Scroll { notches: 5 }));
        assert_eq!(c.control, Some(Control::StopListening));
        // "Jarvis, stop listening": ends the session, no arm, nothing pasted.
        let c = session("Jarvis stop listening");
        assert_eq!(
            (c.step, c.control),
            (JarvisStep::Nothing, Some(Control::StopListening))
        );
        // "Jarvis stop" is a command; it does not end the session.
        let c = session("Jarvis stop");
        assert_eq!((c.step, c.control), (JarvisStep::Run(Action::Stop), None));
        assert_eq!(session("Jarvis cancel").step, JarvisStep::Run(Action::Stop));
        // Plain dictation, with its stop phrase, stays on the existing path.
        assert_eq!(
            command_in(true, "Sounds good. Stop listening.", defaults, true, false),
            None
        );
    }

    #[test]
    fn jarvis_command_outcomes() {
        assert_eq!(
            command_outcome(&ActionOutcome::Done),
            (TranscriptionOutcome::Typed, None)
        );
        let (outcome, notice) = command_outcome(&ActionOutcome::Blocked(BlockReason::Elevated));
        assert_eq!(outcome, TranscriptionOutcome::Failed);
        assert_eq!(
            notice.map(|n| n.code),
            Some(NoticeCode::PasteBlockedElevated)
        );
        for reason in [BlockReason::RateLimited, BlockReason::ModifiersHeld] {
            assert_eq!(
                command_outcome(&ActionOutcome::Blocked(reason)),
                (TranscriptionOutcome::Failed, None)
            );
        }
        let (outcome, notice) = command_outcome(&ActionOutcome::Failed("x".into()));
        assert_eq!(outcome, TranscriptionOutcome::Failed);
        assert_eq!(notice.map(|n| n.code), Some(NoticeCode::PasteFailed));
    }

    #[test]
    fn voice_rules_disabled_pass_text_through() {
        for text in ["Sounds good. Send.", "Hello new line world", "Send.", ""] {
            assert_eq!(rules(false, text), (text.to_string(), false), "{text:?}");
        }
    }

    #[test]
    fn voice_rules_format_and_submit_when_enabled() {
        assert_eq!(
            rules(true, "Hello there, how are you?"),
            ("Hello there, how are you?".to_string(), false)
        );
        assert_eq!(
            rules(true, "Hello. New line. How are you?"),
            ("Hello.\nHow are you?".to_string(), false)
        );
        assert_eq!(
            rules(true, "Sounds good. Send."),
            ("Sounds good.".to_string(), true)
        );
    }

    #[test]
    fn voice_rules_use_the_given_config() {
        let strict = voice_rules::Config {
            send_relaxed: false,
            ..voice_rules::Config::default()
        };
        assert_eq!(
            apply_voice_rules(Some(&strict), "Sounds good send".to_string()),
            ("Sounds good send".to_string(), false)
        );
        assert_eq!(
            rules(true, "Sounds good send"),
            ("Sounds good".to_string(), true)
        );
    }

    #[test]
    fn voice_rules_lone_send_submits_without_text() {
        assert_eq!(rules(true, "Send."), (String::new(), true));
        assert_eq!(rules(true, ""), (String::new(), false));
    }

    #[test]
    fn voice_rules_leave_text_untouched_when_no_rule_fires() {
        for text in [" Hello there. ", "Hello there.\n", "I will send it."] {
            assert_eq!(rules(true, text), (text.to_string(), false), "{text:?}");
        }
    }

    /// Settings that run unstructured post-processing against `base_url`.
    fn post_process_settings(base_url: &str) -> AppSettings {
        let mut settings = get_default_settings();
        let provider = settings
            .post_process_providers
            .iter_mut()
            .find(|provider| provider.id == settings.post_process_provider_id)
            .expect("the default provider exists");
        provider.base_url = base_url.to_string();
        provider.supports_structured_output = false;
        let provider_id = provider.id.clone();
        settings
            .post_process_models
            .insert(provider_id, "model".to_string());
        settings.post_process_selected_prompt_id =
            settings.post_process_prompts.first().map(|p| p.id.clone());
        settings
    }

    /// Answers one chat completion request with `body`, and returns its URL.
    fn serve_once(body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 8192];
            let _ = stream.read(&mut request);
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        format!("http://{address}")
    }

    fn run_post_process(settings: &AppSettings, transcription: &str) -> PostProcessOutcome {
        tauri::async_runtime::block_on(post_process_transcription(settings, transcription))
    }

    #[test]
    fn blank_speech_is_skipped_but_missing_setup_failed() {
        let settings = post_process_settings("http://127.0.0.1:1");
        assert_eq!(
            run_post_process(&settings, "  "),
            PostProcessOutcome::Skipped
        );

        let mut settings = post_process_settings("http://127.0.0.1:1");
        settings.post_process_models.clear();
        assert_eq!(
            run_post_process(&settings, "hello"),
            PostProcessOutcome::Failed
        );
    }

    #[test]
    fn a_post_processing_reply_is_done() {
        let url = serve_once(r#"{"choices":[{"message":{"content":"polished"}}]}"#);
        assert_eq!(
            run_post_process(&post_process_settings(&url), "hello"),
            PostProcessOutcome::Done("polished".to_string())
        );
    }

    #[test]
    fn a_post_processing_reply_with_no_content_failed() {
        let url = serve_once(r#"{"choices":[]}"#);
        assert_eq!(
            run_post_process(&post_process_settings(&url), "hello"),
            PostProcessOutcome::Failed
        );
    }

    #[test]
    fn blank_transcription_is_detected() {
        assert!(is_blank_transcription(""));
        assert!(is_blank_transcription("   "));
        assert!(is_blank_transcription("\t\n  \r\n"));
    }

    #[test]
    fn non_blank_transcription_is_kept() {
        assert!(!is_blank_transcription("hello"));
        assert!(!is_blank_transcription("  hello  "));
    }

    #[test]
    fn blank_post_processed_text_is_rejected() {
        for text in ["", "   ", "\t\n\r\n", "\u{00A0}\u{2003}"] {
            assert_eq!(non_blank_post_processed_text(text.to_string()), None);
        }
    }

    #[test]
    fn cleaned_empty_post_processed_text_is_rejected() {
        for text in [
            "\u{200B}\u{200C}\u{200D}\u{FEFF}",
            "<think>reasoning only</think>",
            "<think>reasoning only</think>\n\u{200B} ",
        ] {
            let text = strip_invisible_chars(strip_think_block(text));
            assert_eq!(non_blank_post_processed_text(text), None);
        }
    }

    #[test]
    fn non_blank_post_processed_text_is_preserved() {
        for text in ["Cleaned text.", "  정리된 문장입니다.\n", "0"] {
            assert_eq!(
                non_blank_post_processed_text(text.to_string()),
                Some(text.to_string())
            );
        }
    }

    #[test]
    fn completed_operation_returns_its_output() {
        let result = tauri::async_runtime::block_on(complete_unless_cancelled(
            future::ready("done"),
            || false,
        ));

        assert_eq!(result, Some("done"));
    }

    #[test]
    fn pending_operation_stops_after_cancellation() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_for_thread = Arc::clone(&cancelled);
        let cancel_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            cancelled_for_thread.store(true, Ordering::Release);
        });

        let result = tauri::async_runtime::block_on(complete_unless_cancelled(
            future::pending::<()>(),
            || cancelled.load(Ordering::Acquire),
        ));

        cancel_thread.join().unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn leading_think_block_is_stripped() {
        assert_eq!(
            strip_think_block("<think>pondering...</think>Cleaned text."),
            "Cleaned text."
        );
        assert_eq!(
            strip_think_block("  \n<think>multi\nline</think>\n  Cleaned text."),
            "Cleaned text."
        );
    }

    #[test]
    fn content_without_think_block_is_unchanged() {
        assert_eq!(strip_think_block("Cleaned text."), "Cleaned text.");
        assert_eq!(
            strip_think_block("Mentions <think> mid-sentence."),
            "Mentions <think> mid-sentence."
        );
        // Unclosed block: leave untouched rather than guess
        assert_eq!(
            strip_think_block("<think>never closed"),
            "<think>never closed"
        );
    }

    #[test]
    fn live_overlay_uses_streaming_states_only_for_streaming_models() {
        assert!(should_use_streaming_overlay(OverlayStyle::Live, true));
        assert!(!should_use_streaming_overlay(OverlayStyle::Live, false));
        assert!(!should_use_streaming_overlay(OverlayStyle::Minimal, true));
        assert!(!should_use_streaming_overlay(OverlayStyle::None, true));
    }
}
