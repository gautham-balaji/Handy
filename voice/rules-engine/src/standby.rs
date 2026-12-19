//! What an utterance means in hands-free standby, when nobody is dictating:
//! "Hey Jarvis" starts a session, "Jarvis, stop listening" pauses standby, and
//! a full Jarvis command runs directly. Everything else is discarded. This
//! module only recognizes; the app acts. No I/O and no OS code.
//!
//! Matching is the exact word matching of the `jarvis` module:
//!
//! 1. A `standby_start_phrases` or `standby_pause_phrases` entry must be the
//!    **whole** utterance, apart from one trailing `jarvis_polite_words` entry.
//!    The word `jarvis` in it also matches any `jarvis_name_aliases` entry.
//!    These win over an arm and over a wake phrase alone.
//! 2. Otherwise `parse_command` decides, without its session stop phrases.
//!    What it calls dictation is discarded, because standby never pastes.

use crate::jarvis::{is_whole, longest_suffix, whole_number, words};
use crate::{parse_command, string_list, strings, Action, CommandId, CommandParse, Config, KeyId};
use serde_json::{Map, Value};

/// The result of `parse_standby`. It never carries any of the words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StandbyParse {
    /// A start phrase ("Hey Jarvis"): start a dictation session.
    StartSession,
    /// A pause phrase ("Jarvis, stop listening"): close the microphone.
    PauseStandby,
    /// Another wake phrase alone ("Jarvis"): arm the next utterance.
    Arm,
    /// A known command. The app still checks it against `standby_commands`
    /// and `standby_keys`.
    Command(Action),
    /// A wake phrase (or an arm) and a few words that match nothing.
    Unmatched,
    /// Not meant for Handy: forget it.
    Discard,
}

pub(crate) fn default_start_phrases() -> Vec<String> {
    strings(&[
        "hey jarvis",
        "jarvis start listening",
        "hey jarvis start listening",
    ])
}

pub(crate) fn default_pause_phrases() -> Vec<String> {
    strings(&["jarvis stop listening", "hey jarvis stop listening"])
}

/// The safe set: nothing here closes, sends or edits anything. In the order of
/// `CommandId::ALL`, as a rules file's list is sorted.
pub(crate) fn default_commands() -> Vec<CommandId> {
    vec![
        CommandId::ScrollDown,
        CommandId::ScrollDownLittle,
        CommandId::ScrollDownLot,
        CommandId::ScrollUp,
        CommandId::ScrollUpLittle,
        CommandId::ScrollUpLot,
        CommandId::SwitchWindow,
        CommandId::Stop,
    ]
}

pub(crate) fn default_keys() -> Vec<KeyId> {
    vec![
        KeyId::Up,
        KeyId::Down,
        KeyId::Left,
        KeyId::Right,
        KeyId::Home,
        KeyId::End,
        KeyId::PageUp,
        KeyId::PageDown,
    ]
}

/// Reads the standby keys of a rules file into `cfg`. Every key is optional; a
/// list replaces its default. A wrong type, a number out of range, an unknown
/// command or key name, or one phrase in both the start and the pause list is
/// an error. Messages never quote the file's values.
pub(crate) fn read_rules_file(obj: &Map<String, Value>, cfg: &mut Config) -> Result<(), String> {
    for (key, field) in [
        ("standby_start_phrases", &mut cfg.standby_start_phrases),
        ("standby_pause_phrases", &mut cfg.standby_pause_phrases),
    ] {
        if let Some(v) = obj.get(key) {
            *field = string_list(key, v)?;
        }
    }
    if let Some(v) = obj.get("standby_commands") {
        cfg.standby_commands = name_list(
            "standby_commands",
            v,
            CommandId::from_id,
            &CommandId::ALL.map(CommandId::id),
        )?;
    }
    if let Some(v) = obj.get("standby_keys") {
        cfg.standby_keys = name_list(
            "standby_keys",
            v,
            KeyId::from_id,
            &KeyId::ALL.map(KeyId::id),
        )?;
    }
    for (key, field, min, max) in [
        // Above the voice detector's 450 ms hangover, which is part of it.
        ("standby_silence_ms", &mut cfg.standby_silence_ms, 500, 5000),
        (
            "standby_min_speech_ms",
            &mut cfg.standby_min_speech_ms,
            0,
            1000,
        ),
        (
            "standby_max_utterance_ms",
            &mut cfg.standby_max_utterance_ms,
            1000,
            15_000,
        ),
        (
            "standby_max_transcriptions_per_min",
            &mut cfg.standby_max_transcriptions_per_min,
            1,
            60,
        ),
        ("standby_backoff_s", &mut cfg.standby_backoff_s, 1, 600),
        ("standby_max_hours", &mut cfg.standby_max_hours, 0, 168),
        (
            "standby_session_idle_timeout_s",
            &mut cfg.standby_session_idle_timeout_s,
            0,
            86_400,
        ),
    ] {
        if let Some(v) = obj.get(key) {
            *field = whole_number(key, v, min, max)?;
        }
    }
    for (key, field) in [
        (
            "standby_pause_on_battery",
            &mut cfg.standby_pause_on_battery,
        ),
        (
            "standby_pause_when_mic_busy",
            &mut cfg.standby_pause_when_mic_busy,
        ),
        (
            "standby_pause_fullscreen",
            &mut cfg.standby_pause_fullscreen,
        ),
        ("standby_session_send", &mut cfg.standby_session_send),
    ] {
        if let Some(v) = obj.get(key) {
            *field = v
                .as_bool()
                .ok_or_else(|| format!("{key} must be true or false"))?;
        }
    }
    let pause: Vec<_> = cfg.standby_pause_phrases.iter().map(|p| words(p)).collect();
    let in_both = |p: &String| {
        let w = words(p);
        !w.is_empty() && pause.contains(&w)
    };
    if cfg.standby_start_phrases.iter().any(in_both) {
        return Err(
            "standby_start_phrases and standby_pause_phrases list the same phrase".to_string(),
        );
    }
    Ok(())
}

/// A list of known names, sorted and without repeats, so a file's order does
/// not matter.
fn name_list<T: Copy + Ord>(
    key: &str,
    v: &Value,
    from_id: fn(&str) -> Option<T>,
    names: &[&str],
) -> Result<Vec<T>, String> {
    let mut list = string_list(key, v)?
        .iter()
        .map(|name| from_id(name))
        .collect::<Option<Vec<T>>>()
        .ok_or_else(|| format!("{key} has an unknown name; allowed: {}", names.join(", ")))?;
    list.sort();
    list.dedup();
    Ok(list)
}

/// What `input` means in standby. `armed`: it follows a wake phrase alone
/// (`Arm`) closely enough to be a command without one; the caller keeps that
/// state and its time limit. Does not look at `standby_enabled` or
/// `jarvis_enabled` (app settings): with Jarvis commands off, the caller
/// ignores `Arm`, `Command` and `Unmatched`.
pub fn parse_standby(input: &str, cfg: &Config, armed: bool) -> StandbyParse {
    let all = words(input);
    let polite = longest_suffix(&all, &cfg.jarvis_polite_words).unwrap_or(0);
    let plain = &all[..all.len() - polite];
    let heard = |phrases: &[String]| {
        phrases
            .iter()
            .any(|p| is_whole(p, &all, cfg) || is_whole(p, plain, cfg))
    };
    if heard(&cfg.standby_start_phrases) {
        return StandbyParse::StartSession;
    }
    if heard(&cfg.standby_pause_phrases) {
        return StandbyParse::PauseStandby;
    }
    // There is no session to end here, so "stop listening" is two plain words.
    let cfg = Config {
        enable_control: false,
        ..cfg.clone()
    };
    match parse_command(input, &cfg, armed).parse {
        CommandParse::WakeOnly => StandbyParse::Arm,
        CommandParse::Command(action) => StandbyParse::Command(action),
        CommandParse::Unmatched => StandbyParse::Unmatched,
        CommandParse::NotCommand => StandbyParse::Discard,
    }
}
