//! Shared shortcut event handling logic
//!
//! This module contains the common logic for handling shortcut events,
//! used by both the Tauri and handy-keys implementations.

use log::{debug, warn};
use std::sync::Arc;
use tauri::{AppHandle, Manager};

use crate::actions::ACTION_MAP;
use crate::managers::audio::AudioRecordingManager;
use crate::settings::get_settings;
use crate::transcription_coordinator::is_transcribe_binding;
use crate::TranscriptionCoordinator;

/// handy-voice: whether a hotkey event at `now_ms` comes while Jarvis injects
/// keys (until `until_ms`, see `jarvis_exec`) and must be ignored, so an
/// injected Escape cannot cancel a live session. Only presses are ignored: a
/// release on its own starts nothing, and dropping a real one could leave
/// push-to-talk recording. A deadline further away than the cap is ignored
/// too, so the window can never stay open.
fn ignore_own_injection(now_ms: u64, until_ms: u64, is_pressed: bool) -> bool {
    let cap = crate::jarvis_exec::duration_ms(crate::jarvis_exec::HOTKEY_GUARD_MAX);
    is_pressed && now_ms < until_ms && until_ms - now_ms <= cap
}

/// Handle a shortcut event from either implementation.
///
/// This function contains the shared logic for:
/// - Looking up the action in ACTION_MAP
/// - Handling the cancel binding (only fires when recording)
/// - Routing transcribe bindings to the coordinator, which applies the
///   configured activation mode (toggle / push-to-talk / hold-or-toggle)
///
/// # Arguments
/// * `app` - The Tauri app handle
/// * `binding_id` - The ID of the binding (e.g., "transcribe", "cancel")
/// * `hotkey_string` - The string representation of the hotkey
/// * `is_pressed` - Whether this is a key press (true) or release (false)
pub fn handle_shortcut_event(
    app: &AppHandle,
    binding_id: &str,
    hotkey_string: &str,
    is_pressed: bool,
) {
    let until = crate::jarvis_exec::ignore_hotkeys_until_ms();
    if ignore_own_injection(crate::jarvis_exec::guard_clock_ms(), until, is_pressed) {
        debug!("shortcut_ignored reason=own_injection binding={binding_id}");
        return;
    }

    let settings = get_settings(app);

    // Transcribe bindings are handled by the coordinator.
    if is_transcribe_binding(binding_id) {
        if let Some(coordinator) = app.try_state::<TranscriptionCoordinator>() {
            coordinator.send_input(
                binding_id,
                hotkey_string,
                is_pressed,
                settings.shortcut_activation,
                std::time::Duration::from_millis(settings.hold_threshold_ms),
            );
        } else {
            warn!("TranscriptionCoordinator is not initialized");
        }
        return;
    }

    let Some(action) = ACTION_MAP.get(binding_id) else {
        warn!(
            "No action defined in ACTION_MAP for shortcut ID '{}'. Shortcut: '{}', Pressed: {}",
            binding_id, hotkey_string, is_pressed
        );
        return;
    };

    // Cancel binding: only fires when recording and key is pressed
    if binding_id == "cancel" {
        let audio_manager = app.state::<Arc<AudioRecordingManager>>();
        if audio_manager.is_recording() && is_pressed {
            action.start(app, binding_id, hotkey_string);
        }
        return;
    }

    // Remaining bindings (e.g. "test") use simple start/stop on press/release.
    if is_pressed {
        action.start(app, binding_id, hotkey_string);
    } else {
        action.stop(app, binding_id, hotkey_string);
    }
}

#[cfg(test)]
mod tests {
    use super::ignore_own_injection;

    const CAP: u64 = 2000;

    #[test]
    fn hotkeys_work_when_nothing_is_injected() {
        // The guard starts closed (0) and is closed again after a window.
        for now in [0, 1, 150, 5_000, u64::MAX] {
            for pressed in [true, false] {
                assert!(!ignore_own_injection(now, 0, pressed));
            }
        }
        assert!(!ignore_own_injection(1_150, 1_150, true));
        assert!(!ignore_own_injection(9_000, 1_150, true));
    }

    #[test]
    fn presses_during_an_injection_are_ignored() {
        assert!(ignore_own_injection(1_000, 1_150, true));
        assert!(ignore_own_injection(1_149, 1_150, true));
        assert!(ignore_own_injection(0, CAP, true));
        // Releases always pass, so push-to-talk never misses one.
        assert!(!ignore_own_injection(1_000, 1_150, false));
    }

    #[test]
    fn the_window_cannot_stay_open() {
        use crate::jarvis_exec::{duration_ms, HOTKEY_GUARD_MAX};
        assert_eq!(CAP, duration_ms(HOTKEY_GUARD_MAX));
        // A deadline beyond the cap, however it got there, is not honoured.
        assert!(!ignore_own_injection(0, CAP + 1, true));
        assert!(!ignore_own_injection(1_000, u64::MAX, true));
        assert!(!ignore_own_injection(0, u64::MAX, true));
    }
}
