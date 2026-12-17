use crate::audio_toolkit::audio::output_device_name;
use crate::settings::SoundTheme;
use crate::settings::{self, AppSettings};
use log::{debug, error, warn};
use rodio::cpal::traits::HostTrait;
use rodio::DeviceSinkBuilder;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::thread;
use tauri::{AppHandle, Manager};

pub enum SoundType {
    Start,
    Stop,
}

fn resolve_sound_path(
    app: &AppHandle,
    settings: &AppSettings,
    sound_type: SoundType,
) -> Option<PathBuf> {
    let sound_file = get_sound_path(settings, sound_type);
    let base_dir = get_sound_base_dir(settings);
    match base_dir {
        tauri::path::BaseDirectory::AppData => {
            crate::portable::resolve_app_data(app, &sound_file).ok()
        }
        _ => app.path().resolve(&sound_file, base_dir).ok(),
    }
}

fn get_sound_path(settings: &AppSettings, sound_type: SoundType) -> String {
    match (settings.sound_theme, sound_type) {
        (SoundTheme::Custom, SoundType::Start) => "custom_start.wav".to_string(),
        (SoundTheme::Custom, SoundType::Stop) => "custom_stop.wav".to_string(),
        (_, SoundType::Start) => settings.sound_theme.to_start_path(),
        (_, SoundType::Stop) => settings.sound_theme.to_stop_path(),
    }
}

fn get_sound_base_dir(settings: &AppSettings) -> tauri::path::BaseDirectory {
    match settings.sound_theme {
        SoundTheme::Custom => tauri::path::BaseDirectory::AppData,
        _ => tauri::path::BaseDirectory::Resource,
    }
}

/// Whether a start/stop sound plays: when audio feedback is on, or always for
/// a handy-voice session's start and end beeps, which are the mic-is-live cue
/// (owner decision 12).
fn feedback_plays(audio_feedback: bool, session_cue: bool) -> bool {
    audio_feedback || session_cue
}

pub fn play_feedback_sound(app: &AppHandle, sound_type: SoundType) {
    let settings = settings::get_settings(app);
    if !feedback_plays(settings.audio_feedback, false) {
        return;
    }
    if let Some(path) = resolve_sound_path(app, &settings, sound_type) {
        play_sound_async(app, path);
    }
}

pub fn play_feedback_sound_blocking(app: &AppHandle, sound_type: SoundType) {
    let settings = settings::get_settings(app);
    if !feedback_plays(settings.audio_feedback, false) {
        return;
    }
    if let Some(path) = resolve_sound_path(app, &settings, sound_type) {
        play_sound_blocking(app, &path);
    }
}

/// handy-voice: a session's start (`Start`) or end (`Stop`) beep, played
/// even when audio feedback is off. Never used per utterance.
#[allow(dead_code)] // called by the session worker in the next commit
pub fn play_session_sound(app: &AppHandle, sound_type: SoundType, blocking: bool) {
    let settings = settings::get_settings(app);
    if !feedback_plays(settings.audio_feedback, true) {
        return;
    }
    if let Some(path) = resolve_sound_path(app, &settings, sound_type) {
        if blocking {
            play_sound_blocking(app, &path);
        } else {
            play_sound_async(app, path);
        }
    }
}

pub fn play_test_sound(app: &AppHandle, sound_type: SoundType) {
    let settings = settings::get_settings(app);
    if let Some(path) = resolve_sound_path(app, &settings, sound_type) {
        play_sound_blocking(app, &path);
    }
}

fn play_sound_async(app: &AppHandle, path: PathBuf) {
    let app_handle = app.clone();
    thread::spawn(move || {
        if let Err(e) = play_sound_at_path(&app_handle, path.as_path()) {
            error!("Failed to play sound '{}': {}", path.display(), e);
        }
    });
}

fn play_sound_blocking(app: &AppHandle, path: &Path) {
    if let Err(e) = play_sound_at_path(app, path) {
        error!("Failed to play sound '{}': {}", path.display(), e);
    }
}

fn play_sound_at_path(app: &AppHandle, path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let settings = settings::get_settings(app);
    let volume = settings.audio_feedback_volume;
    let selected_device = settings.selected_output_device.clone();
    play_audio_file(path, selected_device, volume)
}

fn play_audio_file(
    path: &std::path::Path,
    selected_device: Option<String>,
    volume: f32,
) -> Result<(), Box<dyn std::error::Error>> {
    let sink_builder = if let Some(device_name) = selected_device {
        if device_name == "Default" {
            debug!("Using default device");
            DeviceSinkBuilder::from_default_device()?
        } else {
            let host = crate::audio_toolkit::get_cpal_host();
            let found_device = host
                .output_devices()?
                .find(|device| output_device_name(device).as_deref() == Some(&device_name));

            match found_device {
                Some(device) => DeviceSinkBuilder::from_device(device)?,
                None => {
                    warn!("Device '{}' not found, using default device", device_name);
                    DeviceSinkBuilder::from_default_device()?
                }
            }
        }
    } else {
        debug!("Using default device");
        DeviceSinkBuilder::from_default_device()?
    };

    // rodio defaults to a fixed 2048-frame buffer, which some Bluetooth
    // outputs reject (#2524).
    let device_sink = sink_builder
        .with_buffer_size(rodio::cpal::BufferSize::Default)
        .open_stream()?;
    let mixer = device_sink.mixer();

    let file = File::open(path)?;
    let buf_reader = BufReader::new(file);

    let player = rodio::play(mixer, buf_reader)?;
    player.set_volume(volume);
    player.sleep_until_end();

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_beeps_play_even_with_audio_feedback_off() {
        assert!(!feedback_plays(false, false));
        assert!(feedback_plays(true, false));
        assert!(feedback_plays(false, true));
        assert!(feedback_plays(true, true));
    }

    /// The session's end beep must sound different from its start beep.
    #[test]
    fn start_and_end_beeps_are_different_sounds() {
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        for theme in [SoundTheme::Marimba, SoundTheme::Pop, SoundTheme::Custom] {
            let settings = AppSettings {
                sound_theme: theme,
                ..settings::get_default_settings()
            };
            let start = get_sound_path(&settings, SoundType::Start);
            let stop = get_sound_path(&settings, SoundType::Stop);
            assert_ne!(start, stop, "{theme:?}");
            if theme != SoundTheme::Custom {
                let start = std::fs::read(base.join(&start)).unwrap();
                let stop = std::fs::read(base.join(&stop)).unwrap();
                assert_ne!(start, stop, "{theme:?}: bundled files differ");
            }
        }
    }
}
