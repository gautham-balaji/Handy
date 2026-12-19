//! voice-rules: deterministic rules that turn a raw dictation transcript into
//! formatted text plus an optional "submit" flag. No I/O; the one dependency,
//! serde_json, reads a rules file's text in `Config::from_json`.
//!
//! Spoken commands (case-insensitive, whole words):
//!   "new line"        -> newline
//!   "new paragraph"   -> blank line
//!   "bullet point"    -> starts a "- " list item on its own line
//!
//! Send (submit = true, phrase removed), from `Config`:
//!   - a send phrase ("send", "send it", "send message", "send that") at the
//!     end of the utterance, after a sentence break (multi-word phrases: or a
//!     comma). With `send_relaxed` (default) also with no punctuation before
//!     it ("Sounds good send"), unless the word just before it is in
//!     `send_blocked_prev` ("I need to send", "Did you send it").
//!   - a final sentence that is one of `send_final_aliases` ("Sounds good.
//!     Sent.": Parakeet often hears "send" as "sent").
//!   - a whole utterance that is one of `send_exact_aliases` ("Sent.",
//!     "Sending."): misheard lone "send"s, never matched inside longer
//!     speech. Numbers and nouns ("seven") are not defaults; a rules file can
//!     add them.
//!
//! A command word in the middle of normal speech ("I will send it
//! tomorrow.") is never a send command.
//!
//! Session control (only when `Config::enable_control` is set):
//!   "stop listening" as the whole utterance, or trailing after a sentence
//!   break or comma  -> control = Some(StopListening), phrase removed.
//!   Mid-sentence ("I will stop listening to it") is plain text.
//!
//! Replacements (`Config::replacements`, from the rules file) correct whole
//! phrases before any command is looked for, e.g. "go two" -> "go to".
//!
//! When no command fires, the input is returned exactly as given (whitespace
//! included), apart from replacements, and `Output::changed` is false unless a
//! replacement changed it.
//!
//! Session mode pastes one utterance after another; `utterance_separator`
//! says what goes between them.
//!
//! Jarvis voice commands ("Jarvis, scroll down") are recognized by a separate
//! function, `parse_command`, which the caller asks before `process()`; see
//! the `jarvis` module. `parse_standby` does the same for hands-free standby;
//! see the `standby` module.

mod jarvis;
mod standby;

pub use jarvis::{
    parse_command, Action, CommandId, CommandOutput, CommandParse, KeyId, RateLimit,
    ScrollNotches, UnmatchedPolicy,
};
pub use standby::{parse_standby, StandbyParse};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub text: String,
    pub submit: bool,
    /// True if any rule fired (new line, new paragraph, bullet point, send or
    /// a control phrase). When false, `text` is the input unchanged.
    pub changed: bool,
    /// A session command recognized in the utterance. Its phrase is removed
    /// from `text` and must never be pasted. Always `None` unless
    /// `Config::enable_control` is set.
    pub control: Option<Control>,
    /// Diagnostics: the utterance ended in a "send"-like word, but no send
    /// fired. Changes nothing else in the output. `None` while send is off.
    pub send_miss: Option<SendMiss>,
}

/// Why a "send"-like ending did not send. Carries no text, so it is safe to
/// log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendMiss {
    /// A send phrase ended the utterance, but the relaxed rule refused it
    /// because the word before it is in `send_blocked_prev`.
    PrevBlocked,
    /// A send phrase or final alias ended the utterance without the sentence
    /// break (or comma) it needs, and the relaxed rule does not apply.
    NoBreak,
    /// An exact-only alias ("sending") ended longer speech.
    NotAlone,
}

impl SendMiss {
    /// A short, stable code for logs.
    pub fn code(self) -> &'static str {
        match self {
            SendMiss::PrevBlocked => "prev_blocked",
            SendMiss::NoBreak => "no_break",
            SendMiss::NotAlone => "not_alone",
        }
    }
}

/// Session commands: they steer the dictation session, never pasted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    /// End the hands-free session ("stop listening").
    StopListening,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Phrases that send when they end the utterance (case-insensitive).
    /// Strict rule: after a sentence break; multi-word phrases also after a
    /// comma. Relaxed rule: see `send_relaxed`.
    pub send_phrases: Vec<String>,
    /// Words that send only as the whole utterance, ignoring case, spaces and
    /// trailing punctuation ("Sent." for a misheard "send").
    pub send_exact_aliases: Vec<String>,
    /// Words that send as their own final sentence, like "send" does
    /// ("Sounds good. Sent.").
    pub send_final_aliases: Vec<String>,
    /// Also accept `send_phrases` at the end with no punctuation before them,
    /// unless the previous word is in `send_blocked_prev`.
    pub send_relaxed: bool,
    /// Lowercase words that, right before a send phrase, mark it as normal
    /// speech for the relaxed rule. Case and punctuation around the word are
    /// ignored, and a typographic apostrophe counts as "'".
    pub send_blocked_prev: Vec<String>,
    /// Remove one trailing "." from each bullet line.
    pub strip_bullet_period: bool,
    pub bullet_marker: String,
    /// Master switch for the send command.
    pub enable_send: bool,
    /// Master switch for formatting commands AND send. Off: only control
    /// phrases are checked (session mode with voice formatting turned off).
    pub enable_formatting: bool,
    /// Check for session control phrases. Off by default, so plain dictation
    /// keeps "stop listening" as text.
    pub enable_control: bool,
    /// Phrases that end a session (same boundary rule as "send it").
    pub stop_listening: Vec<String>,
    /// Whole-phrase corrections applied before any command is looked for, in
    /// order. Only with `enable_formatting`.
    pub replacements: Vec<Replacement>,
    /// Phrases that start a Jarvis command. In them the word "jarvis" also
    /// matches `jarvis_name_aliases`.
    pub jarvis_wake_phrases: Vec<String>,
    /// Other spellings of "jarvis" the recognizer produces. Empty by default.
    pub jarvis_name_aliases: Vec<String>,
    /// Words dropped once from the end of a command ("please").
    pub jarvis_polite_words: Vec<String>,
    /// How long a wake phrase alone arms the next utterance (used by the app).
    pub jarvis_arm_seconds: u32,
    pub jarvis_unmatched: UnmatchedPolicy,
    /// The most words after a wake phrase that are swallowed when they match
    /// no command; longer remainders are normal dictation.
    pub jarvis_swallow_max_words: u32,
    /// The command table. A command missing from it is not available.
    pub jarvis_commands: Vec<(CommandId, Vec<String>)>,
    /// Words that start "press <key>".
    pub jarvis_press_words: Vec<String>,
    /// Spoken names of the keys "press <key>" may send.
    pub jarvis_keys: Vec<(KeyId, Vec<String>)>,
    pub jarvis_scroll_notches: ScrollNotches,
    /// Command limits (used by the app).
    pub jarvis_rate_limit: RateLimit,
    /// How long a confirmation waits for its reply (used by the app, v1.2).
    pub jarvis_confirm_timeout_ms: u32,
    /// Replies that confirm a pending action (used by the app, v1.2).
    pub jarvis_confirm_words: Vec<String>,
    /// Whole utterances that start a session from standby. Empty: no voice
    /// starts.
    pub standby_start_phrases: Vec<String>,
    /// Whole utterances that pause standby.
    pub standby_pause_phrases: Vec<String>,
    /// Commands that may run directly in standby (checked by the app).
    pub standby_commands: Vec<CommandId>,
    /// Keys "press <key>" may send directly in standby (checked by the app).
    pub standby_keys: Vec<KeyId>,
    // The rest of the standby keys are used by the app only.
    /// Silence after speech that ends a standby utterance.
    pub standby_silence_ms: u32,
    /// Standby utterances with less voice than this are dropped.
    pub standby_min_speech_ms: u32,
    /// Longer utterances are dropped without being transcribed.
    pub standby_max_utterance_ms: u32,
    pub standby_max_transcriptions_per_min: u32,
    /// The first pause after the limit above is reached; it doubles.
    pub standby_backoff_s: u32,
    pub standby_pause_on_battery: bool,
    pub standby_pause_when_mic_busy: bool,
    pub standby_pause_fullscreen: bool,
    /// Pause after this many hours with no wake; 0 is off.
    pub standby_max_hours: u32,
    /// Allow Enter after a paste in voice-started sessions.
    pub standby_session_send: bool,
    /// End a voice-started session after this long with no speech; 0 is off.
    pub standby_session_idle_timeout_s: u32,
}

/// A whole-phrase text correction: every `from` (ASCII case-insensitive, not
/// inside a longer word) becomes `to`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replacement {
    pub from: String,
    pub to: String,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            send_phrases: strings(&["send", "send it", "send message", "send that"]),
            send_exact_aliases: strings(&["send", "sent", "sending"]),
            send_final_aliases: strings(&["send", "sent"]),
            send_relaxed: true,
            send_blocked_prev: strings(DEFAULT_BLOCKED_PREV),
            strip_bullet_period: true,
            bullet_marker: "- ".into(),
            enable_send: true,
            enable_formatting: true,
            enable_control: false,
            stop_listening: vec!["stop listening".into()],
            replacements: Vec::new(),
            jarvis_wake_phrases: jarvis::default_wake_phrases(),
            jarvis_name_aliases: Vec::new(),
            jarvis_polite_words: strings(&["please"]),
            jarvis_arm_seconds: 4,
            jarvis_unmatched: UnmatchedPolicy::Swallow,
            jarvis_swallow_max_words: 4,
            jarvis_commands: jarvis::default_commands(),
            jarvis_press_words: strings(&["press", "hit"]),
            jarvis_keys: jarvis::default_keys(),
            jarvis_scroll_notches: ScrollNotches {
                little: 2,
                normal: 5,
                lot: 15,
            },
            jarvis_rate_limit: RateLimit {
                per_minute: 30,
                same_action_per_10s: 6,
                scroll_per_10s: 10,
            },
            jarvis_confirm_timeout_ms: 5000,
            jarvis_confirm_words: strings(&["yes", "confirm", "do it"]),
            standby_start_phrases: standby::default_start_phrases(),
            standby_pause_phrases: standby::default_pause_phrases(),
            standby_commands: standby::default_commands(),
            standby_keys: standby::default_keys(),
            standby_silence_ms: 800,
            standby_min_speech_ms: 300,
            standby_max_utterance_ms: 4500,
            standby_max_transcriptions_per_min: 20,
            standby_backoff_s: 60,
            standby_pause_on_battery: false,
            standby_pause_when_mic_busy: true,
            standby_pause_fullscreen: true,
            standby_max_hours: 0,
            standby_session_send: false,
            standby_session_idle_timeout_s: 300,
        }
    }
}

impl Config {
    /// Reads a rules file: a flat JSON object with any of the keys
    /// `send_exact_aliases`, `send_final_aliases`, `send_phrases`,
    /// `send_blocked_prev`, `stop_phrases` (lists of strings), `send_relaxed`
    /// (bool), `replacements` (a list of `{"from": ..., "to": ...}`) and the
    /// `jarvis_*` and `standby_*` keys (see `docs/RULES-FILE.md`).
    /// Missing keys keep their defaults and unknown keys are ignored. Invalid
    /// JSON or a key of the wrong type is an error; the message names the
    /// problem (and a line and column), never the file's values.
    pub fn from_json(json: &str) -> Result<Config, String> {
        let value: serde_json::Value =
            serde_json::from_str(json).map_err(|e| format!("invalid JSON: {e}"))?;
        let obj = value
            .as_object()
            .ok_or_else(|| "the rules file must be a JSON object".to_string())?;
        let mut cfg = Config::default();
        for (key, field) in [
            ("send_exact_aliases", &mut cfg.send_exact_aliases),
            ("send_final_aliases", &mut cfg.send_final_aliases),
            ("send_phrases", &mut cfg.send_phrases),
            ("send_blocked_prev", &mut cfg.send_blocked_prev),
            ("stop_phrases", &mut cfg.stop_listening),
        ] {
            if let Some(v) = obj.get(key) {
                *field = string_list(key, v)?;
            }
        }
        if let Some(v) = obj.get("send_relaxed") {
            cfg.send_relaxed = v
                .as_bool()
                .ok_or_else(|| "send_relaxed must be true or false".to_string())?;
        }
        if let Some(v) = obj.get("replacements") {
            cfg.replacements = replacement_list(v)?;
        }
        jarvis::read_rules_file(obj, &mut cfg)?;
        standby::read_rules_file(obj, &mut cfg)?;
        Ok(cfg)
    }
}

fn string_list(key: &str, v: &serde_json::Value) -> Result<Vec<String>, String> {
    let items = v
        .as_array()
        .ok_or_else(|| format!("{key} must be a list of strings"))?;
    items
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("{key} must be a list of strings"))
        })
        .collect()
}

fn replacement_list(v: &serde_json::Value) -> Result<Vec<Replacement>, String> {
    const SHAPE: &str = "replacements must be a list of {\"from\": \"...\", \"to\": \"...\"}";
    let items = v.as_array().ok_or_else(|| SHAPE.to_string())?;
    items
        .iter()
        .map(|item| {
            let text = |k: &str| item.get(k).and_then(|x| x.as_str()).map(str::to_string);
            match (text("from"), text("to")) {
                (Some(from), Some(to)) => Ok(Replacement { from, to }),
                _ => Err(SHAPE.to_string()),
            }
        })
        .collect()
}

/// Default `Config::send_blocked_prev`: words after which a trailing "send"
/// is usually normal speech ("I need to send", "Did you send it"). A quoted
/// "word" matches `word`: punctuation around the previous word is ignored.
/// Kept compact by hand; rustfmt would put each entry on its own line.
#[rustfmt::skip]
pub const DEFAULT_BLOCKED_PREV: &[&str] = &[
    "to", "will", "would", "can", "could", "should", "shall", "must", "may", "might", "please",
    "not", "dont", "don't", "didnt", "didn't", "never", "always", "just", "let", "lets", "let's",
    "gonna", "going", "want", "need", "have", "had", "has", "did", "do", "does", "i", "you", "we",
    "they", "he", "she", "it", "me", "us", "them", "who", "the", "a", "an", "my", "your", "this",
    "that", "and", "then", "also", "or", "but", "if", "so",
    // Contractions.
    "i'll", "we'll", "you'll", "they'll", "he'll", "she'll", "it'll", "i'd", "we'd", "you'd",
    "they'd", "he'd", "she'd", "i've", "we've", "you've", "they've", "i'm", "we're", "you're",
    "they're", "can't", "cant", "won't", "wont", "shouldn't", "shouldnt", "couldn't", "couldnt",
    "wouldn't", "wouldnt", "doesn't", "doesnt", "haven't", "havent", "hasn't", "hadn't", "isn't",
    "aren't", "wasn't", "weren't", "ain't", "gotta", "wanna", "lemme",
    // Adverbs and fillers.
    "really", "probably", "already", "still", "only", "actually", "maybe", "perhaps", "usually",
    "often", "sometimes", "finally", "simply", "definitely", "certainly", "ever",
    // A button or a reported word.
    "click", "clicks", "clicked", "clicking", "hit", "hits", "hitting", "press", "presses",
    "pressed", "pressing", "tap", "taps", "tapped", "tapping", "button", "says", "said", "say",
    "called", "named", "word", "label",
];

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[derive(Clone, Copy)]
enum Cmd {
    Line,
    Para,
    Bullet,
}

const COMMANDS: &[(&str, Cmd)] = &[
    ("new paragraph", Cmd::Para),
    ("new line", Cmd::Line),
    ("newline", Cmd::Line),
    ("bullet point", Cmd::Bullet),
];

/// What to paste before `next` when it follows `prev` in a hands-free
/// session. `prev` is the text pasted since the last submit ("" at the start of
/// a session or right after one). Returns one space between utterances, except:
/// nothing at the start, around an existing newline or space, or when `next`
/// is empty; a newline when `next` starts a bullet item, so the item gets its
/// own line as it would inside one utterance.
pub fn utterance_separator(prev: &str, next: &str, cfg: &Config) -> &'static str {
    if prev.is_empty() || next.is_empty() || prev.ends_with('\n') {
        return "";
    }
    if !cfg.bullet_marker.is_empty() && next.starts_with(cfg.bullet_marker.as_str()) {
        return "\n";
    }
    if prev.ends_with(char::is_whitespace) || next.starts_with(char::is_whitespace) {
        return "";
    }
    " "
}

pub fn process(input: &str, cfg: &Config) -> Output {
    let replaced = if cfg.enable_formatting {
        apply_replacements(input, &cfg.replacements)
    } else {
        None
    };
    let source = replaced.as_deref().unwrap_or(input);
    let (rest, control) = if cfg.enable_control {
        split_control(source.trim(), cfg)
    } else {
        (source.trim().to_string(), None)
    };
    let (body, submit, send_miss) = if cfg.enable_formatting && cfg.enable_send {
        match split_send(&rest, cfg) {
            SendCheck::Sent(body) => (body, true, None),
            SendCheck::NotSent(miss) => (rest, false, miss),
        }
    } else {
        (rest, false, None)
    };
    let (text, formatted) = if cfg.enable_formatting {
        format_body(&body, cfg)
    } else {
        (body, false)
    };
    if !submit && !formatted && control.is_none() {
        // No command fired: leave the text as given, whitespace included
        // (with any replacements made).
        return Output {
            text: source.to_string(),
            submit: false,
            changed: replaced.is_some(),
            control: None,
            send_miss,
        };
    }
    Output {
        text,
        submit,
        changed: true,
        control,
        send_miss,
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '\''
}

/// Applies `list` in order; `None` when the text did not change.
fn apply_replacements(text: &str, list: &[Replacement]) -> Option<String> {
    let mut out: Option<String> = None;
    for r in list {
        let from = r.from.trim();
        if from.is_empty() {
            continue;
        }
        if let Some(next) = replace_phrase(out.as_deref().unwrap_or(text), from, &r.to) {
            out = Some(next);
        }
    }
    out.filter(|o| o != text)
}

/// Replaces every whole-phrase `from` in `text`: ASCII case-insensitive, and
/// where the phrase starts or ends with a word character, not glued to a
/// neighbouring word. `None` when there is no match.
fn replace_phrase(text: &str, from: &str, to: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let needle = from.to_ascii_lowercase();
    let word_start = needle.starts_with(is_word_char);
    let word_end = needle.ends_with(is_word_char);
    let mut out = String::new();
    let mut copied = 0;
    let mut i = 0;
    while let Some(pos) = lower[i..].find(&needle) {
        let start = i + pos;
        let end = start + needle.len();
        let ok_before = !word_start || !lower[..start].ends_with(is_word_char);
        let ok_after = !word_end || !lower[end..].starts_with(is_word_char);
        if ok_before && ok_after {
            out.push_str(&text[copied..start]);
            out.push_str(to);
            copied = end;
            i = end;
        } else {
            i = start + lower[start..].chars().next().map_or(1, char::len_utf8);
        }
    }
    if copied == 0 {
        return None;
    }
    out.push_str(&text[copied..]);
    Some(out)
}

/// How a trailing send candidate may follow the speech before it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SendKind {
    /// A `send_phrases` entry: strict or relaxed rule.
    Phrase,
    /// A `send_final_aliases` entry: its own final sentence only.
    FinalAlias,
}

enum SendCheck {
    /// Send fired; the text before the phrase.
    Sent(String),
    /// No send, and why if the ending looked like one.
    NotSent(Option<SendMiss>),
}

fn split_send(s: &str, cfg: &Config) -> SendCheck {
    let trimmed = s.trim_end_matches(|c: char| c.is_whitespace() || ".!?,;:".contains(c));
    let whole = trimmed.trim_start();
    if cfg
        .send_exact_aliases
        .iter()
        .any(|a| !a.trim().is_empty() && whole.eq_ignore_ascii_case(a.trim()))
    {
        return SendCheck::Sent(String::new());
    }
    let lower = trimmed.to_ascii_lowercase();

    let mut candidates: Vec<(String, SendKind)> = Vec::new();
    for p in &cfg.send_phrases {
        candidates.push((p.trim().to_ascii_lowercase(), SendKind::Phrase));
    }
    for p in &cfg.send_final_aliases {
        candidates.push((p.trim().to_ascii_lowercase(), SendKind::FinalAlias));
    }
    candidates.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));

    // The longest candidate that ended the utterance and was refused.
    let mut miss = None;
    for (p, kind) in candidates {
        if p.is_empty() || !lower.ends_with(&p) {
            continue;
        }
        let before = &trimmed[..lower.len() - p.len()];
        let strict = phrase_boundary_ok(before, kind == SendKind::Phrase && p.contains(' '));
        let relaxed =
            kind == SendKind::Phrase && cfg.send_relaxed && relaxed_boundary_ok(before, cfg);
        if strict || relaxed {
            return SendCheck::Sent(body_before(before));
        }
        if miss.is_none() && ends_word(before) {
            let relaxed_tried = kind == SendKind::Phrase && cfg.send_relaxed;
            miss = Some(if relaxed_tried && before.ends_with(char::is_whitespace) {
                SendMiss::PrevBlocked
            } else {
                SendMiss::NoBreak
            });
        }
    }
    if miss.is_none() {
        let ends_with_alias = cfg.send_exact_aliases.iter().any(|a| {
            let a = a.trim().to_ascii_lowercase();
            !a.is_empty() && lower.ends_with(&a) && ends_word(&trimmed[..lower.len() - a.len()])
        });
        if ends_with_alias {
            miss = Some(SendMiss::NotAlone);
        }
    }
    SendCheck::NotSent(miss)
}

/// Whether a word may start right after `before` (not glued, as in "resend").
fn ends_word(before: &str) -> bool {
    !before.ends_with(is_word_char)
}

/// The relaxed rule: a send phrase right after a word ("Sounds good send"),
/// unless that word is in `send_blocked_prev`.
fn relaxed_boundary_ok(before: &str, cfg: &Config) -> bool {
    if !before.ends_with(char::is_whitespace) {
        return false; // glued to the previous word, e.g. "resend"
    }
    let prev = match before.split_whitespace().last() {
        Some(word) => normalize_word(word),
        None => return true,
    };
    !cfg.send_blocked_prev
        .iter()
        .any(|b| normalize_word(b) == prev)
}

/// A word for comparison: lowercase, typographic apostrophe as "'", and no
/// punctuation around it (a curly "Don't," -> "don't").
fn normalize_word(word: &str) -> String {
    word.replace('\u{2019}', "'")
        .trim_matches(|c: char| !is_word_char(c))
        .to_lowercase()
}

/// Whether a command phrase that follows `before` starts its own sentence
/// (or clause, when `comma_ok`), rather than ending normal speech.
fn phrase_boundary_ok(before: &str, comma_ok: bool) -> bool {
    if before.trim().is_empty() || before.ends_with('\n') {
        true
    } else if !before.ends_with(char::is_whitespace) {
        false // glued to the previous word, e.g. "resend"
    } else {
        match before.trim_end().chars().last() {
            Some('.') | Some('!') | Some('?') => true,
            Some(',') | Some(';') => comma_ok,
            _ => false,
        }
    }
}

/// The text before a removed trailing command, without the clause separator.
fn body_before(before: &str) -> String {
    before
        .trim_end()
        .trim_end_matches(|c| c == ',' || c == ';')
        .to_string()
}

/// A trailing session-control phrase: the whole utterance, or after a
/// sentence break or comma. Returns the text before it and the control.
fn split_control(s: &str, cfg: &Config) -> (String, Option<Control>) {
    let trimmed = s.trim_end_matches(|c: char| c.is_whitespace() || ".!?,;:".contains(c));
    let lower = trimmed.to_ascii_lowercase();
    for p in &cfg.stop_listening {
        let p_lower = p.to_ascii_lowercase();
        if p_lower.is_empty() || !lower.ends_with(&p_lower) {
            continue;
        }
        let before = &trimmed[..lower.len() - p_lower.len()];
        if phrase_boundary_ok(before, true) {
            return (body_before(before), Some(Control::StopListening));
        }
    }
    (s.to_string(), None)
}

fn match_cmd(lower: &str, i: usize) -> Option<(usize, Cmd)> {
    // word boundary before
    if i > 0 {
        let prev = lower[..i].chars().last().unwrap();
        if is_word_char(prev) {
            return None;
        }
    }
    for (phrase, cmd) in COMMANDS {
        if lower[i..].starts_with(phrase) {
            let end = i + phrase.len();
            let ok_after = lower[end..].chars().next().map_or(true, |c| !is_word_char(c));
            if ok_after {
                return Some((phrase.len(), *cmd));
            }
        }
    }
    None
}

/// Applies the formatting commands; the flag says whether any command fired.
fn format_body(body: &str, cfg: &Config) -> (String, bool) {
    let lower = body.to_ascii_lowercase();
    let mut out = String::new();
    let mut i = 0;
    let mut cap_next = false;
    let mut fired = false;

    while i < body.len() {
        if let Some((len, cmd)) = match_cmd(&lower, i) {
            fired = true;
            // drop spoken-pause spaces and a stray comma/semicolon before the command
            while out.ends_with(|c: char| c == ' ' || c == '\t' || c == ',' || c == ';') {
                out.pop();
            }
            let ended_sentence = out.ends_with(|c: char| c == '.' || c == '!' || c == '?');
            // swallow punctuation/space right after the command
            let mut j = i + len;
            while let Some(c) = body[j..].chars().next() {
                if c == ' ' || c == '\t' || c == ',' || c == '.' || c == ';' || c == ':' {
                    j += c.len_utf8();
                } else {
                    break;
                }
            }
            match cmd {
                Cmd::Line => {
                    out.push('\n');
                    cap_next = ended_sentence;
                }
                Cmd::Para => {
                    while out.ends_with(' ') {
                        out.pop();
                    }
                    if !out.is_empty() {
                        while !out.ends_with("\n\n") {
                            out.push('\n');
                        }
                    }
                    cap_next = true; // a new paragraph always starts a sentence
                }
                Cmd::Bullet => {
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str(&cfg.bullet_marker);
                    cap_next = false;
                }
            }
            i = j;
            continue;
        }
        let c = body[i..].chars().next().unwrap();
        if cap_next && c.is_alphabetic() {
            out.extend(c.to_uppercase());
            cap_next = false;
        } else {
            if !c.is_whitespace() {
                cap_next = false;
            }
            out.push(c);
        }
        i += c.len_utf8();
    }

    let out = out.trim_end_matches(|c| c == ' ' || c == '\t').to_string();
    let out = if cfg.strip_bullet_period { strip_bullet_periods(&out, &cfg.bullet_marker) } else { out };
    (out.trim_start_matches(|c| c == ' ' || c == '\t').to_string(), fired)
}

fn strip_bullet_periods(s: &str, marker: &str) -> String {
    s.split('\n')
        .map(|line| {
            if line.starts_with(marker.trim_end()) && line.ends_with('.') && !line.ends_with("..") {
                &line[..line.len() - 1]
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}
