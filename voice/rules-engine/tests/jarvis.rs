// Jarvis voice commands: design note voice/docs/design/jarvis-commands.md,
// section 7.1. The Jarvis keys are at their defaults unless a test says so.
use voice_rules::CommandParse::{self, Command, NotCommand, Unmatched, WakeOnly};
use voice_rules::{
    parse_command, process, Action, CommandId, Config, Control, KeyId, UnmatchedPolicy,
};

const fn scroll(notches: i32) -> CommandParse {
    Command(Action::Scroll { notches })
}

const fn press(key: KeyId) -> CommandParse {
    Command(Action::Press(key))
}

fn check(cfg: &Config, armed: bool, cases: &[(&str, CommandParse)]) {
    for (input, want) in cases {
        let out = parse_command(input, cfg, armed);
        assert_eq!(out.parse, *want, "input: {input:?}, armed: {armed}");
    }
}

fn session_cfg() -> Config {
    Config {
        enable_control: true,
        ..Config::default()
    }
}

#[test]
fn wake_and_punctuation() {
    check(
        &Config::default(),
        false,
        &[
            ("Jarvis scroll down", scroll(5)),
            ("jarvis scroll down.", scroll(5)),
            ("Hey, Jarvis. Scroll down!", scroll(5)),
            ("hey, Jarvis scroll down", scroll(5)),
            ("  JARVIS   SCROLL   DOWN  ", scroll(5)),
            ("OK Jarvis new tab", Command(Action::NewTab)),
            ("Okay Jarvis new tab", Command(Action::NewTab)),
            ("Yo Jarvis new tab", Command(Action::NewTab)),
            ("Hi Jarvis new tab", Command(Action::NewTab)),
            ("What's up Jarvis new tab", Command(Action::NewTab)),
            ("Whats up Jarvis new tab", Command(Action::NewTab)),
            ("What\u{2019}s up, Jarvis, new tab", Command(Action::NewTab)),
            ("\"Jarvis\", new tab.", Command(Action::NewTab)),
        ],
    );
}

#[test]
fn amounts_keys_and_please() {
    check(
        &Config::default(),
        false,
        &[
            ("Jarvis scroll up", scroll(-5)),
            ("Jarvis scroll up a lot", scroll(-15)),
            ("Jarvis scroll up a little", scroll(-2)),
            ("Jarvis scroll down a lot", scroll(15)),
            ("Jarvis scroll down a little", scroll(2)),
            ("Jarvis scroll down a bit", scroll(2)),
            ("Jarvis press enter", press(KeyId::Enter)),
            ("Jarvis press return", press(KeyId::Enter)),
            ("Jarvis hit escape", press(KeyId::Escape)),
            ("Jarvis press page down", press(KeyId::PageDown)),
            ("Jarvis press up arrow", press(KeyId::Up)),
            ("Jarvis press arrow left", press(KeyId::Left)),
            ("Jarvis press backspace.", press(KeyId::Backspace)),
            ("Jarvis close this tab", Command(Action::CloseTab)),
            ("Jarvis switch window", Command(Action::SwitchWindow)),
            ("Jarvis other window", Command(Action::SwitchWindow)),
            ("Jarvis scroll down please", scroll(5)),
            ("Jarvis, new tab, please.", Command(Action::NewTab)),
            ("Jarvis press page down please", press(KeyId::PageDown)),
            // Only a trailing "please", and only one.
            ("Jarvis please scroll down", Unmatched),
            ("Jarvis new tab please please", Unmatched),
        ],
    );
}

#[test]
fn wake_only_and_arming() {
    let d = Config::default();
    check(
        &d,
        false,
        &[
            ("Jarvis", WakeOnly),
            ("Hey Jarvis.", WakeOnly),
            ("Jarvis please", WakeOnly),
            ("Jarvis?", WakeOnly),
            ("scroll down", NotCommand),
        ],
    );
    check(
        &d,
        true,
        &[
            ("scroll down", scroll(5)),
            ("Scroll down, please.", scroll(5)),
            ("press enter", press(KeyId::Enter)),
            ("Jarvis new tab", Command(Action::NewTab)),
            ("Jarvis", WakeOnly),
            ("thanks", Unmatched),
            ("this is a normal sentence", NotCommand),
            // Nothing left without a wake phrase: plain dictation.
            ("please", NotCommand),
            ("", NotCommand),
        ],
    );
}

#[test]
fn unmatched_and_the_word_limit() {
    check(
        &Config::default(),
        false,
        &[
            ("Jarvis press entre", Unmatched),
            ("Jarvis press f4", Unmatched),
            ("Jarvis press", Unmatched),
            ("Jarvis scroll down new tab", Unmatched),
            ("Jarvis is my friend", Unmatched),
            ("Jarvis open the door please", Unmatched),
            // Five words or more after the wake phrase: normal dictation.
            ("Jarvis scroll down and new tab", NotCommand),
            ("Jarvis open the pod bay doors", NotCommand),
            ("Jarvis is my favourite character in films", NotCommand),
        ],
    );
    let two = Config {
        jarvis_swallow_max_words: 2,
        ..Config::default()
    };
    check(
        &two,
        false,
        &[
            ("Jarvis press entre", Unmatched),
            ("Jarvis press entre now", NotCommand),
        ],
    );
    let paste = Config {
        jarvis_unmatched: UnmatchedPolicy::Paste,
        ..Config::default()
    };
    check(
        &paste,
        false,
        &[
            ("Jarvis press entre", NotCommand),
            ("Jarvis", WakeOnly),
            ("Jarvis new tab", Command(Action::NewTab)),
        ],
    );
}

#[test]
fn not_a_command() {
    check(
        &Config::default(),
        false,
        &[
            ("I told Jarvis about the trip", NotCommand),
            ("Sounds good. Jarvis new tab.", NotCommand),
            ("Hey Travis new tab", NotCommand),
            ("Jarvisscroll down", NotCommand),
            ("Jarvis's car is red", NotCommand),
            ("Scroll down", NotCommand),
            ("Hey", NotCommand),
            ("", NotCommand),
            ("   ", NotCommand),
        ],
    );
}

#[test]
fn name_aliases() {
    let c = Config {
        jarvis_name_aliases: vec!["travis".into(), "Jar Vis".into(), "".into()],
        ..Config::default()
    };
    check(
        &c,
        false,
        &[
            ("Hey Travis new tab", Command(Action::NewTab)),
            ("Travis scroll down", scroll(5)),
            ("Jar vis scroll down", scroll(5)),
            ("Jarvis scroll down", scroll(5)),
            ("I told Travis about the trip", NotCommand),
        ],
    );
}

// Decide-and-document (b): the longest wake phrase wins, whatever the list
// order, so "hey" is never left over as a stray word.
#[test]
fn longest_wake_phrase_wins() {
    check(
        &Config::default(),
        false,
        &[
            ("hey jarvis scroll down", scroll(5)),
            ("what's up jarvis scroll down", scroll(5)),
        ],
    );
    let reordered = Config {
        jarvis_wake_phrases: vec!["jarvis".into(), "hey".into(), "hey jarvis".into()],
        ..Config::default()
    };
    check(
        &reordered,
        false,
        &[
            ("hey jarvis scroll down", scroll(5)),
            ("hey scroll down", scroll(5)),
        ],
    );
}

#[test]
fn trailing_stop_listening() {
    let s = session_cfg();
    let out = parse_command("Jarvis scroll down. Stop listening.", &s, false);
    assert_eq!(out.parse, scroll(5));
    assert_eq!(out.control, Some(Control::StopListening));
    let out = parse_command("Jarvis, new tab, please. Stop listening.", &s, false);
    assert_eq!(out.parse, Command(Action::NewTab));
    assert_eq!(out.control, Some(Control::StopListening));
    // Without enable_control "stop listening" is two more unmatched words.
    let out = parse_command(
        "Jarvis scroll down. Stop listening.",
        &Config::default(),
        false,
    );
    assert_eq!((out.parse, out.control), (Unmatched, None));
    // A command alone carries no control.
    assert_eq!(parse_command("Jarvis new tab", &s, false).control, None);
}

// Decide-and-document (a): the stop phrase is split off, leaving the wake
// phrase alone. The caller must not arm (the session ends) and pastes nothing.
#[test]
fn wake_then_stop_listening() {
    let s = session_cfg();
    for input in [
        "Jarvis stop listening",
        "Jarvis, stop listening.",
        "Hey Jarvis. Stop listening.",
        "Jarvis stop listening please",
    ] {
        let out = parse_command(input, &s, false);
        assert_eq!(out.parse, WakeOnly, "input: {input:?}");
        assert_eq!(
            out.control,
            Some(Control::StopListening),
            "input: {input:?}"
        );
    }
    // Not in a session: two unmatched words, no control.
    let out = parse_command("Jarvis stop listening", &Config::default(), false);
    assert_eq!((out.parse, out.control), (Unmatched, None));
    // Armed, no wake phrase: plain dictation, and process() ends the session.
    let out = parse_command("Stop listening.", &s, true);
    assert_eq!((out.parse, out.control), (NotCommand, None));
    assert_eq!(
        process("Stop listening.", &s).control,
        Some(Control::StopListening)
    );
}

#[test]
fn not_command_never_carries_control() {
    let s = session_cfg();
    for input in [
        "Sounds good. Stop listening.",
        "Jarvis is my favourite character in films. Stop listening.",
        "Stop listening",
    ] {
        let out = parse_command(input, &s, false);
        assert_eq!(
            (out.parse, out.control),
            (NotCommand, None),
            "input: {input:?}"
        );
    }
    // Mid-sentence it is not a stop phrase: the remainder is just long.
    let out = parse_command("Jarvis I will stop listening to it now", &s, false);
    assert_eq!((out.parse, out.control), (NotCommand, None));
}

#[test]
fn stop_and_cancel() {
    for armed in [false, true] {
        check(
            &session_cfg(),
            armed,
            &[
                ("Jarvis stop", Command(Action::Stop)),
                ("Jarvis cancel", Command(Action::Stop)),
                ("Jarvis, stop!", Command(Action::Stop)),
            ],
        );
    }
}

#[test]
fn edited_tables() {
    // A command missing from the table is not available.
    let mut c = Config::default();
    c.jarvis_commands
        .retain(|(_, phrases)| !phrases.contains(&"new tab".to_string()));
    check(&c, false, &[("Jarvis new tab", Unmatched)]);
    // Empty and punctuation-only phrases never match.
    let mut c = Config::default();
    for (_, names) in &mut c.jarvis_keys {
        names.push("".into());
        names.push("...".into());
    }
    c.jarvis_press_words.push("".into());
    c.jarvis_polite_words.push("!".into());
    check(
        &c,
        false,
        &[
            ("Jarvis press", Unmatched),
            ("Jarvis press enter", press(KeyId::Enter)),
            ("Jarvis enter", Unmatched),
        ],
    );
    // No press words: no keys.
    let c = Config {
        jarvis_press_words: Vec::new(),
        ..Config::default()
    };
    check(&c, false, &[("Jarvis press enter", Unmatched)]);
    // Scroll amounts follow the table.
    let mut c = Config::default();
    c.jarvis_scroll_notches.lot = 30;
    check(&c, false, &[("Jarvis scroll up a lot", scroll(-30))]);
}

#[test]
fn process_is_unchanged_by_jarvis() {
    for input in ["Jarvis new tab", "Hey Jarvis, scroll down.", "Jarvis"] {
        let out = process(input, &Config::default());
        assert_eq!(
            (out.text.as_str(), out.submit, out.changed),
            (input, false, false)
        );
    }
}

#[test]
fn defaults() {
    let d = Config::default();
    assert_eq!(d.jarvis_arm_seconds, 4);
    assert_eq!(d.jarvis_swallow_max_words, 4);
    assert_eq!(d.jarvis_unmatched, UnmatchedPolicy::Swallow);
    assert!(d.jarvis_name_aliases.is_empty());
    let n = d.jarvis_scroll_notches;
    assert_eq!((n.little, n.normal, n.lot), (2, 5, 15));
    let r = d.jarvis_rate_limit;
    assert_eq!(
        (r.per_minute, r.same_action_per_10s, r.scroll_per_10s),
        (30, 6, 10)
    );
    assert_eq!(d.jarvis_confirm_timeout_ms, 5000);
    // Every command and key is in the default tables, once.
    let ids: Vec<_> = d.jarvis_commands.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids, voice_rules::CommandId::ALL);
    let keys: Vec<_> = d.jarvis_keys.iter().map(|(id, _)| *id).collect();
    assert_eq!(keys, KeyId::ALL);
}

#[test]
fn ids_round_trip() {
    for id in voice_rules::CommandId::ALL {
        assert_eq!(voice_rules::CommandId::from_id(id.id()), Some(id));
    }
    for key in KeyId::ALL {
        assert_eq!(KeyId::from_id(key.id()), Some(key));
    }
    assert_eq!(KeyId::from_id("f4"), None);
    assert_eq!(voice_rules::CommandId::from_id("close_window"), None);
}

// ---- the Jarvis keys in a rules file (Config::from_json)

fn json(s: &str) -> Config {
    Config::from_json(s).unwrap_or_else(|e| panic!("{s}: {e}"))
}

fn json_err(s: &str) -> String {
    match Config::from_json(s) {
        Ok(_) => panic!("expected an error: {s}"),
        Err(e) => e,
    }
}

#[test]
fn old_rules_file_gets_the_jarvis_defaults() {
    assert_eq!(json("{}"), Config::default());
    let c = json(r#"{"send_phrases": ["send"], "stop_phrases": ["stop listening"]}"#);
    assert_eq!(c.jarvis_commands, Config::default().jarvis_commands);
    assert_eq!(
        parse_command("Jarvis new tab", &c, false).parse,
        Command(Action::NewTab)
    );
}

#[test]
fn jarvis_enabled_is_not_a_rules_file_key() {
    // Unknown keys are ignored: the file can never turn commands on.
    assert_eq!(json(r#"{"jarvis_enabled": true}"#), Config::default());
}

#[test]
fn file_reads_every_key() {
    let c = json(
        r#"{
        "jarvis_wake_phrases": ["computer"],
        "jarvis_name_aliases": ["jervis"],
        "jarvis_polite_words": ["thanks"],
        "jarvis_arm_seconds": 6,
        "jarvis_unmatched": "paste",
        "jarvis_swallow_max_words": 2,
        "jarvis_commands": {"stop": ["halt"], "new_tab": ["new tab", "fresh tab"]},
        "jarvis_press_words": ["tap"],
        "jarvis_keys": {"enter": ["go"]},
        "jarvis_scroll_notches": {"lot": 20},
        "jarvis_rate_limit": {"scroll_per_10s": 12, "something_else": 1},
        "jarvis_confirm_timeout_ms": 3000,
        "jarvis_confirm_words": ["sure"]
    }"#,
    );
    assert_eq!(c.jarvis_wake_phrases, ["computer"]);
    assert_eq!(c.jarvis_name_aliases, ["jervis"]);
    assert_eq!(c.jarvis_polite_words, ["thanks"]);
    assert_eq!(c.jarvis_arm_seconds, 6);
    assert_eq!(c.jarvis_unmatched, UnmatchedPolicy::Paste);
    assert_eq!(c.jarvis_swallow_max_words, 2);
    // Sorted by command, whatever the file's order; the table is replaced.
    assert_eq!(
        c.jarvis_commands,
        vec![
            (
                CommandId::NewTab,
                vec!["new tab".to_string(), "fresh tab".to_string()]
            ),
            (CommandId::Stop, vec!["halt".to_string()]),
        ]
    );
    assert_eq!(c.jarvis_press_words, ["tap"]);
    assert_eq!(c.jarvis_keys, vec![(KeyId::Enter, vec!["go".to_string()])]);
    let n = c.jarvis_scroll_notches;
    assert_eq!((n.little, n.normal, n.lot), (2, 5, 20));
    let r = c.jarvis_rate_limit;
    assert_eq!(
        (r.per_minute, r.same_action_per_10s, r.scroll_per_10s),
        (30, 6, 12)
    );
    assert_eq!(c.jarvis_confirm_timeout_ms, 3000);
    assert_eq!(c.jarvis_confirm_words, ["sure"]);
    check(
        &c,
        false,
        &[
            ("Computer, fresh tab, thanks.", Command(Action::NewTab)),
            ("Computer halt", Command(Action::Stop)),
            ("Computer tap go", press(KeyId::Enter)),
            ("Computer press enter", NotCommand),
            ("Computer scroll down", NotCommand),
            ("Computer", WakeOnly),
            ("Jarvis new tab", NotCommand),
        ],
    );
}

#[test]
fn file_phrases_added_and_removed() {
    let c = json(r#"{"jarvis_commands": {"new_tab": ["new tab", "fresh tab"]}}"#);
    check(
        &c,
        false,
        &[
            ("Jarvis fresh tab", Command(Action::NewTab)),
            ("Jarvis new tab", Command(Action::NewTab)),
            ("Jarvis scroll down", Unmatched),
            ("Jarvis stop", Unmatched),
        ],
    );
    let c = json(r#"{"jarvis_name_aliases": ["travis"]}"#);
    check(
        &c,
        false,
        &[("Hey Travis new tab", Command(Action::NewTab))],
    );
}

#[test]
fn file_errors() {
    for (s, want) in [
        (
            r#"{"jarvis_wake_phrases": "jarvis"}"#,
            "jarvis_wake_phrases must be a list of strings",
        ),
        (
            r#"{"jarvis_polite_words": [1]}"#,
            "jarvis_polite_words must be a list of strings",
        ),
        (
            r#"{"jarvis_commands": ["new tab"]}"#,
            "jarvis_commands must be an object",
        ),
        (
            r#"{"jarvis_commands": {"close_window": ["close window"]}}"#,
            "jarvis_commands has an unknown name",
        ),
        (
            r#"{"jarvis_commands": {"new_tab": "new tab"}}"#,
            "jarvis_commands.new_tab must be a list of strings",
        ),
        (
            r#"{"jarvis_keys": {"f4": ["f four"]}}"#,
            "jarvis_keys has an unknown name",
        ),
        (
            r#"{"jarvis_keys": {"enter": [true]}}"#,
            "jarvis_keys.enter must be a list of strings",
        ),
        (
            r#"{"jarvis_unmatched": "drop"}"#,
            "jarvis_unmatched must be",
        ),
        (r#"{"jarvis_unmatched": true}"#, "jarvis_unmatched must be"),
        (
            r#"{"jarvis_arm_seconds": "4"}"#,
            "jarvis_arm_seconds must be a whole number from 0 to 60",
        ),
        (
            r#"{"jarvis_arm_seconds": 2.5}"#,
            "jarvis_arm_seconds must be a whole number",
        ),
        (
            r#"{"jarvis_arm_seconds": 61}"#,
            "jarvis_arm_seconds must be a whole number",
        ),
        (
            r#"{"jarvis_swallow_max_words": -1}"#,
            "jarvis_swallow_max_words must be a whole number",
        ),
        (
            r#"{"jarvis_confirm_timeout_ms": 60001}"#,
            "jarvis_confirm_timeout_ms must be",
        ),
        (
            r#"{"jarvis_scroll_notches": 5}"#,
            "jarvis_scroll_notches must be an object",
        ),
        (
            r#"{"jarvis_scroll_notches": {"lot": 0}}"#,
            "jarvis_scroll_notches.lot must be a whole number from 1 to 100",
        ),
        (
            r#"{"jarvis_scroll_notches": {"lot": 101}}"#,
            "jarvis_scroll_notches.lot must be",
        ),
        (
            r#"{"jarvis_rate_limit": {"per_minute": "30"}}"#,
            "jarvis_rate_limit.per_minute must be",
        ),
    ] {
        let e = json_err(s);
        assert!(e.contains(want), "{s}: {e}");
    }
    // The message names the problem, never the file's values.
    let e = json_err(r#"{"jarvis_commands": {"secret_name": ["secret phrase"]}}"#);
    assert!(!e.contains("secret"), "{e}");
}

// Decide-and-document (c): one phrase for two different commands (or keys) is
// an error, so the whole file falls back to the defaults. Repeating a phrase
// within one command is harmless.
#[test]
fn file_duplicate_phrases() {
    for s in [
        r#"{"jarvis_commands": {"new_tab": ["new tab"], "close_tab": ["new tab"]}}"#,
        r#"{"jarvis_commands": {"new_tab": ["New Tab!"], "close_tab": ["new tab"]}}"#,
        r#"{"jarvis_commands": {"stop": ["stop", "halt"], "close_tab": ["halt."]}}"#,
        r#"{"jarvis_keys": {"enter": ["go"], "space": ["go"]}}"#,
    ] {
        let e = json_err(s);
        assert!(
            e.contains("same phrase under two different names"),
            "{s}: {e}"
        );
        assert!(
            !e.contains("tab") && !e.contains("halt") && !e.contains("go\""),
            "{e}"
        );
    }
    let c = json(r#"{"jarvis_commands": {"new_tab": ["new tab", "New tab."]}}"#);
    check(&c, false, &[("Jarvis new tab", Command(Action::NewTab))]);
    // The defaults have no duplicates.
    assert!(Config::from_json("{}").is_ok());
}

// Decide-and-document (d): empty and punctuation-only phrases are ignored,
// with no error, and never match.
#[test]
fn file_empty_phrases_are_ignored() {
    let c = json(
        r#"{
        "jarvis_wake_phrases": ["", "...", "jarvis"],
        "jarvis_name_aliases": ["", "?"],
        "jarvis_polite_words": ["", "please"],
        "jarvis_press_words": ["", "press"],
        "jarvis_commands": {"new_tab": ["", "!!", "new tab"], "close_tab": ["", "--"]},
        "jarvis_keys": {"enter": ["", "enter"], "space": [""]}
    }"#,
    );
    check(
        &c,
        false,
        &[
            ("Jarvis new tab", Command(Action::NewTab)),
            ("Jarvis press enter", press(KeyId::Enter)),
            ("Jarvis press", Unmatched),
            ("Jarvis", WakeOnly),
            ("new tab", NotCommand),
            ("", NotCommand),
            ("...", NotCommand),
        ],
    );
    check(&c, true, &[("", NotCommand), ("press", Unmatched)]);
}
