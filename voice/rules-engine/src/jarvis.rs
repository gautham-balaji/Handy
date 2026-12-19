//! Jarvis voice commands: an utterance that is a wake phrase ("Jarvis", "Hey
//! Jarvis", ...) followed by one command from a fixed table controls the
//! computer instead of being pasted. This module only recognizes the command;
//! the app runs it. No I/O and no OS code.
//!
//! A command is always the whole utterance, so this is a separate function
//! from `process()`: the caller asks `parse_command` first and gives the
//! utterance to `process()` only when it returns `CommandParse::NotCommand`.
//!
//! Matching is exact on normalized words, never fuzzy, so plain dictation is
//! never taken for a command:
//!
//! 1. Normalize: lowercase; a typographic apostrophe counts as "'"; every
//!    other character that is not a letter, digit or apostrophe separates
//!    words; apostrophes at the edge of a word (quotes) are dropped.
//!    "Hey, Jarvis. Scroll down!" becomes `hey jarvis scroll down`.
//! 2. Wake: the longest wake phrase that covers the first words exactly. In a
//!    wake phrase the word `jarvis` also matches any `jarvis_name_aliases`
//!    entry. When `armed`, the wake phrase is optional.
//! 3. No wake phrase and not armed: not a command.
//! 4. With `Config::enable_control`, a trailing stop phrase is split off first,
//!    with the same boundary rule as `process()` ("Jarvis scroll down. Stop
//!    listening."). A wake phrase followed directly by a stop phrase
//!    ("Jarvis stop listening") also counts.
//! 5. One trailing `jarvis_polite_words` entry ("please") is dropped.
//! 6. What is left: nothing is `WakeOnly`; exactly one command phrase, or a
//!    press word and one key name, is `Command`; anything else is `Unmatched`
//!    when it has 1 to `jarvis_swallow_max_words` words, and not a command
//!    (normal dictation) when it has more.

use crate::{is_word_char, split_control, string_list, strings, Config, Control};
use serde_json::{Map, Value};

/// What a recognized command does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Turn the mouse wheel by this many notches: more than 0 scrolls down,
    /// less than 0 scrolls up.
    Scroll { notches: i32 },
    /// Ctrl+T.
    NewTab,
    /// Ctrl+W.
    CloseTab,
    /// Alt+Tab, released at once.
    SwitchWindow,
    /// One key from the allowlist.
    Press(KeyId),
    /// "Jarvis stop" / "Jarvis cancel": release any held keys and cancel a
    /// pending confirmation or arm. Does not end a session.
    Stop,
}

/// The keys "press <key>" may send. Fixed in code: the rules file can only
/// name them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KeyId {
    Enter,
    Escape,
    Tab,
    Space,
    Backspace,
    Delete,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
}

impl KeyId {
    /// Every key, in the order of the rules file's example.
    pub const ALL: [KeyId; 14] = [
        KeyId::Enter,
        KeyId::Escape,
        KeyId::Tab,
        KeyId::Space,
        KeyId::Backspace,
        KeyId::Delete,
        KeyId::Up,
        KeyId::Down,
        KeyId::Left,
        KeyId::Right,
        KeyId::Home,
        KeyId::End,
        KeyId::PageUp,
        KeyId::PageDown,
    ];

    /// The key's name in the rules file's `jarvis_keys`.
    pub fn id(self) -> &'static str {
        match self {
            KeyId::Enter => "enter",
            KeyId::Escape => "escape",
            KeyId::Tab => "tab",
            KeyId::Space => "space",
            KeyId::Backspace => "backspace",
            KeyId::Delete => "delete",
            KeyId::Up => "up",
            KeyId::Down => "down",
            KeyId::Left => "left",
            KeyId::Right => "right",
            KeyId::Home => "home",
            KeyId::End => "end",
            KeyId::PageUp => "page_up",
            KeyId::PageDown => "page_down",
        }
    }

    pub fn from_id(id: &str) -> Option<KeyId> {
        KeyId::ALL.into_iter().find(|k| k.id() == id)
    }
}

/// The entries of the command table (`jarvis_commands`), each mapped to its
/// spoken phrases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CommandId {
    ScrollDown,
    ScrollDownLittle,
    ScrollDownLot,
    ScrollUp,
    ScrollUpLittle,
    ScrollUpLot,
    NewTab,
    CloseTab,
    SwitchWindow,
    Stop,
}

impl CommandId {
    /// Every command, in the order of the rules file's example.
    pub const ALL: [CommandId; 10] = [
        CommandId::ScrollDown,
        CommandId::ScrollDownLittle,
        CommandId::ScrollDownLot,
        CommandId::ScrollUp,
        CommandId::ScrollUpLittle,
        CommandId::ScrollUpLot,
        CommandId::NewTab,
        CommandId::CloseTab,
        CommandId::SwitchWindow,
        CommandId::Stop,
    ];

    /// The command's name in the rules file's `jarvis_commands`.
    pub fn id(self) -> &'static str {
        match self {
            CommandId::ScrollDown => "scroll_down",
            CommandId::ScrollDownLittle => "scroll_down_little",
            CommandId::ScrollDownLot => "scroll_down_lot",
            CommandId::ScrollUp => "scroll_up",
            CommandId::ScrollUpLittle => "scroll_up_little",
            CommandId::ScrollUpLot => "scroll_up_lot",
            CommandId::NewTab => "new_tab",
            CommandId::CloseTab => "close_tab",
            CommandId::SwitchWindow => "switch_window",
            CommandId::Stop => "stop",
        }
    }

    pub fn from_id(id: &str) -> Option<CommandId> {
        CommandId::ALL.into_iter().find(|c| c.id() == id)
    }

    /// The action this command runs, with the configured scroll amounts.
    pub fn action(self, notches: &ScrollNotches) -> Action {
        let down = |n: u32| Action::Scroll {
            notches: i32::try_from(n).unwrap_or(i32::MAX),
        };
        let up = |n: u32| Action::Scroll {
            notches: -i32::try_from(n).unwrap_or(i32::MAX),
        };
        match self {
            CommandId::ScrollDown => down(notches.normal),
            CommandId::ScrollDownLittle => down(notches.little),
            CommandId::ScrollDownLot => down(notches.lot),
            CommandId::ScrollUp => up(notches.normal),
            CommandId::ScrollUpLittle => up(notches.little),
            CommandId::ScrollUpLot => up(notches.lot),
            CommandId::NewTab => Action::NewTab,
            CommandId::CloseTab => Action::CloseTab,
            CommandId::SwitchWindow => Action::SwitchWindow,
            CommandId::Stop => Action::Stop,
        }
    }
}

/// What to do with a wake phrase followed by words that match no command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnmatchedPolicy {
    /// Up to `jarvis_swallow_max_words` words: paste nothing (the app plays
    /// the error beep). More words: normal dictation.
    Swallow,
    /// Always normal dictation.
    Paste,
}

/// Mouse-wheel notches for "a little", plain and "a lot".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollNotches {
    pub little: u32,
    pub normal: u32,
    pub lot: u32,
}

/// Command limits, enforced by the app. Scroll commands share one count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimit {
    pub per_minute: u32,
    pub same_action_per_10s: u32,
    pub scroll_per_10s: u32,
}

/// The result of `parse_command`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandParse {
    /// Normal dictation: no wake phrase (and not armed), or a remainder
    /// longer than `jarvis_swallow_max_words`. Give the utterance to
    /// `process()` as usual.
    NotCommand,
    /// A known command.
    Command(Action),
    /// The wake phrase alone: arm the next utterance, paste nothing.
    WakeOnly,
    /// A wake phrase and a few words that match nothing: paste nothing.
    Unmatched,
}

/// What `parse_command` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandOutput {
    pub parse: CommandParse,
    /// A stop phrase after the command (only with `Config::enable_control`),
    /// as in "Jarvis scroll down. Stop listening.": run the command, then end
    /// the session. Always `None` when `parse` is `NotCommand`, because
    /// `process()` then finds the stop phrase itself. With `WakeOnly`
    /// ("Jarvis, stop listening") the caller must not arm, since the session
    /// ends anyway, and must not paste the wake phrase.
    pub control: Option<Control>,
}

/// In a wake phrase, this word also matches `jarvis_name_aliases`.
const NAME: &str = "jarvis";

pub(crate) fn default_wake_phrases() -> Vec<String> {
    strings(&[
        "jarvis",
        "hey jarvis",
        "hi jarvis",
        "okay jarvis",
        "ok jarvis",
        "yo jarvis",
        "what's up jarvis",
        "whats up jarvis",
    ])
}

pub(crate) fn default_commands() -> Vec<(CommandId, Vec<String>)> {
    vec![
        (CommandId::ScrollDown, strings(&["scroll down"])),
        (
            CommandId::ScrollDownLittle,
            strings(&["scroll down a little", "scroll down a bit"]),
        ),
        (CommandId::ScrollDownLot, strings(&["scroll down a lot"])),
        (CommandId::ScrollUp, strings(&["scroll up"])),
        (
            CommandId::ScrollUpLittle,
            strings(&["scroll up a little", "scroll up a bit"]),
        ),
        (CommandId::ScrollUpLot, strings(&["scroll up a lot"])),
        (
            CommandId::NewTab,
            strings(&["new tab", "open a new tab", "open new tab"]),
        ),
        (
            CommandId::CloseTab,
            strings(&["close tab", "close this tab", "close the tab"]),
        ),
        (
            CommandId::SwitchWindow,
            strings(&["switch window", "switch windows", "other window"]),
        ),
        (CommandId::Stop, strings(&["stop", "cancel"])),
    ]
}

pub(crate) fn default_keys() -> Vec<(KeyId, Vec<String>)> {
    vec![
        (KeyId::Enter, strings(&["enter", "return"])),
        (KeyId::Escape, strings(&["escape", "esc"])),
        (KeyId::Tab, strings(&["tab"])),
        (KeyId::Space, strings(&["space"])),
        (KeyId::Backspace, strings(&["backspace"])),
        (KeyId::Delete, strings(&["delete"])),
        (KeyId::Up, strings(&["up", "up arrow", "arrow up"])),
        (KeyId::Down, strings(&["down", "down arrow", "arrow down"])),
        (KeyId::Left, strings(&["left", "left arrow", "arrow left"])),
        (
            KeyId::Right,
            strings(&["right", "right arrow", "arrow right"]),
        ),
        (KeyId::Home, strings(&["home"])),
        (KeyId::End, strings(&["end"])),
        (KeyId::PageUp, strings(&["page up"])),
        (KeyId::PageDown, strings(&["page down"])),
    ]
}

/// Reads the Jarvis keys of a rules file into `cfg`. Every key is optional;
/// a list or table replaces its default. A wrong type, an unknown command or
/// key name, a number out of range, or one phrase listed for two different
/// commands (or keys) is an error. Empty and punctuation-only phrases are
/// ignored. Messages never quote the file's values.
pub(crate) fn read_rules_file(obj: &Map<String, Value>, cfg: &mut Config) -> Result<(), String> {
    for (key, field) in [
        ("jarvis_wake_phrases", &mut cfg.jarvis_wake_phrases),
        ("jarvis_name_aliases", &mut cfg.jarvis_name_aliases),
        ("jarvis_polite_words", &mut cfg.jarvis_polite_words),
        ("jarvis_press_words", &mut cfg.jarvis_press_words),
        ("jarvis_confirm_words", &mut cfg.jarvis_confirm_words),
    ] {
        if let Some(v) = obj.get(key) {
            *field = string_list(key, v)?;
        }
    }
    for (key, field, max) in [
        ("jarvis_arm_seconds", &mut cfg.jarvis_arm_seconds, 60),
        (
            "jarvis_swallow_max_words",
            &mut cfg.jarvis_swallow_max_words,
            20,
        ),
        (
            "jarvis_confirm_timeout_ms",
            &mut cfg.jarvis_confirm_timeout_ms,
            60_000,
        ),
    ] {
        if let Some(v) = obj.get(key) {
            *field = whole_number(key, v, 0, max)?;
        }
    }
    if let Some(v) = obj.get("jarvis_unmatched") {
        cfg.jarvis_unmatched = match v.as_str() {
            Some("swallow") => UnmatchedPolicy::Swallow,
            Some("paste") => UnmatchedPolicy::Paste,
            _ => return Err("jarvis_unmatched must be \"swallow\" or \"paste\"".to_string()),
        };
    }
    if let Some(v) = obj.get("jarvis_commands") {
        cfg.jarvis_commands = phrase_table(
            "jarvis_commands",
            v,
            CommandId::from_id,
            &CommandId::ALL.map(CommandId::id),
        )?;
    }
    if let Some(v) = obj.get("jarvis_keys") {
        cfg.jarvis_keys =
            phrase_table("jarvis_keys", v, KeyId::from_id, &KeyId::ALL.map(KeyId::id))?;
    }
    if let Some(v) = obj.get("jarvis_scroll_notches") {
        let n = &mut cfg.jarvis_scroll_notches;
        read_numbers(
            "jarvis_scroll_notches",
            v,
            [
                ("little", &mut n.little),
                ("normal", &mut n.normal),
                ("lot", &mut n.lot),
            ],
            100,
        )?;
    }
    if let Some(v) = obj.get("jarvis_rate_limit") {
        let r = &mut cfg.jarvis_rate_limit;
        read_numbers(
            "jarvis_rate_limit",
            v,
            [
                ("per_minute", &mut r.per_minute),
                ("same_action_per_10s", &mut r.same_action_per_10s),
                ("scroll_per_10s", &mut r.scroll_per_10s),
            ],
            1000,
        )?;
    }
    check_unique("jarvis_commands", &cfg.jarvis_commands)?;
    check_unique("jarvis_keys", &cfg.jarvis_keys)
}

pub(crate) fn whole_number(key: &str, v: &Value, min: u32, max: u32) -> Result<u32, String> {
    v.as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| (min..=max).contains(n))
        .ok_or_else(|| format!("{key} must be a whole number from {min} to {max}"))
}

/// An object of named whole numbers from 1 to `max`; a missing name keeps its
/// value and an unknown name is ignored, like the file's top-level keys.
fn read_numbers<const N: usize>(
    key: &str,
    v: &Value,
    fields: [(&str, &mut u32); N],
    max: u32,
) -> Result<(), String> {
    let obj = v
        .as_object()
        .ok_or_else(|| format!("{key} must be an object of whole numbers"))?;
    for (name, field) in fields {
        if let Some(n) = obj.get(name) {
            *field = whole_number(&format!("{key}.{name}"), n, 1, max)?;
        }
    }
    Ok(())
}

/// An object that maps each name (`from_id`) to a list of phrases, sorted in
/// the names' order so a file's key order does not matter.
fn phrase_table<T: Copy + Ord>(
    key: &str,
    v: &Value,
    from_id: fn(&str) -> Option<T>,
    names: &[&str],
) -> Result<Vec<(T, Vec<String>)>, String> {
    let obj = v
        .as_object()
        .ok_or_else(|| format!("{key} must be an object of phrase lists"))?;
    let mut table = Vec::new();
    for (name, phrases) in obj {
        let id = from_id(name)
            .ok_or_else(|| format!("{key} has an unknown name; allowed: {}", names.join(", ")))?;
        table.push((id, string_list(&format!("{key}.{name}"), phrases)?));
    }
    table.sort_by_key(|(id, _)| *id);
    Ok(table)
}

/// Fails when one phrase (after normalizing) belongs to two different names.
fn check_unique<T: Copy + Eq>(key: &str, table: &[(T, Vec<String>)]) -> Result<(), String> {
    let mut seen: Vec<(Vec<String>, T)> = Vec::new();
    for (id, phrases) in table {
        for phrase in phrases {
            let w = words(phrase);
            if w.is_empty() {
                continue;
            }
            match seen.iter().find(|(s, _)| *s == w) {
                Some((_, other)) if other != id => {
                    return Err(format!(
                        "{key} lists the same phrase under two different names"
                    ));
                }
                Some(_) => {}
                None => seen.push((w, *id)),
            }
        }
    }
    Ok(())
}

/// Recognizes a Jarvis command. `armed`: this utterance follows a wake phrase
/// alone (`WakeOnly`) closely enough that it is a command even without a wake
/// phrase; the caller keeps that state and its time limit. Does not look at
/// `jarvis_enabled` (an app setting): the caller only asks when it is on.
pub fn parse_command(input: &str, cfg: &Config, armed: bool) -> CommandOutput {
    let not_command = CommandOutput {
        parse: CommandParse::NotCommand,
        control: None,
    };
    let trimmed = input.trim();
    let (text, mut control) = if cfg.enable_control {
        split_control(trimmed, cfg)
    } else {
        (trimmed.to_string(), None)
    };
    let all = words(&text);
    let wake = wake_len(&all, cfg);
    if wake.is_none() && !armed {
        return not_command;
    }
    let mut rest = &all[wake.unwrap_or(0)..];
    if let Some(polite) = longest_suffix(rest, &cfg.jarvis_polite_words) {
        rest = &rest[..rest.len() - polite];
    }
    if cfg.enable_control
        && control.is_none()
        && !rest.is_empty()
        && cfg.stop_listening.iter().any(|p| words(p) == rest)
    {
        control = Some(Control::StopListening);
        rest = &[];
    }
    let parse = if rest.is_empty() {
        if wake.is_none() {
            // Armed, but nothing but a stop phrase or "please" was said.
            return not_command;
        }
        CommandParse::WakeOnly
    } else if let Some(action) = match_action(rest, cfg) {
        CommandParse::Command(action)
    } else if cfg.jarvis_unmatched == UnmatchedPolicy::Swallow
        && rest.len() <= cfg.jarvis_swallow_max_words as usize
    {
        CommandParse::Unmatched
    } else {
        return not_command;
    };
    CommandOutput { parse, control }
}

/// The words of `text` for matching (step 1 of the module doc).
pub(crate) fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .replace('\u{2019}', "'")
        .split(|c: char| !is_word_char(c))
        .map(|w| w.trim_matches('\''))
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// What the word `jarvis` in a phrase matches: itself and every alias.
fn names(cfg: &Config) -> Vec<Vec<String>> {
    std::iter::once(vec![NAME.to_string()])
        .chain(cfg.jarvis_name_aliases.iter().map(|a| words(a)))
        .filter(|n| !n.is_empty())
        .collect()
}

/// Whether `phrase` covers all of `input`, with `jarvis` in it matching any
/// alias. An empty phrase never does.
pub(crate) fn is_whole(phrase: &str, input: &[String], cfg: &Config) -> bool {
    let pattern = words(phrase);
    !pattern.is_empty() && prefix_lens(&pattern, input, &names(cfg)).contains(&input.len())
}

/// How many of the first `input` words the longest matching wake phrase
/// covers, if any.
fn wake_len(input: &[String], cfg: &Config) -> Option<usize> {
    let names = names(cfg);
    cfg.jarvis_wake_phrases
        .iter()
        .map(|p| words(p))
        .filter(|p| !p.is_empty())
        .flat_map(|p| prefix_lens(&p, input, &names))
        .max()
}

/// The lengths of every start of `input` that `pattern` matches, where the
/// pattern word `jarvis` stands for any of `names`.
fn prefix_lens(pattern: &[String], input: &[String], names: &[Vec<String>]) -> Vec<usize> {
    let mut ends = vec![0];
    for word in pattern {
        let mut next = Vec::new();
        for &at in &ends {
            if word == NAME {
                for name in names {
                    if input[at..].starts_with(name) {
                        next.push(at + name.len());
                    }
                }
            } else if input.get(at) == Some(word) {
                next.push(at + 1);
            }
        }
        ends = next;
    }
    ends
}

/// The word count of the longest phrase in `phrases` that ends `rest`.
pub(crate) fn longest_suffix(rest: &[String], phrases: &[String]) -> Option<usize> {
    phrases
        .iter()
        .map(|p| words(p))
        .filter(|p| !p.is_empty() && rest.ends_with(p))
        .map(|p| p.len())
        .max()
}

/// The action `rest` names exactly: a command phrase, or a press word and a
/// key name.
fn match_action(rest: &[String], cfg: &Config) -> Option<Action> {
    for (id, phrases) in &cfg.jarvis_commands {
        if phrases.iter().any(|p| words(p) == rest) {
            return Some(id.action(&cfg.jarvis_scroll_notches));
        }
    }
    for press in &cfg.jarvis_press_words {
        let press = words(press);
        if press.is_empty() || !rest.starts_with(&press) {
            continue;
        }
        let key = &rest[press.len()..];
        if key.is_empty() {
            continue;
        }
        for (id, names) in &cfg.jarvis_keys {
            if names.iter().any(|n| words(n) == key) {
                return Some(Action::Press(*id));
            }
        }
    }
    None
}
