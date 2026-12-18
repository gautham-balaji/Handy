// Jarvis voice commands: design note voice/docs/design/jarvis-commands.md,
// section 7.1. The Jarvis keys are at their defaults unless a test says so.
use voice_rules::CommandParse::{self, Command, NotCommand, Unmatched, WakeOnly};
use voice_rules::{parse_command, process, Action, Config, Control, KeyId, UnmatchedPolicy};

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
