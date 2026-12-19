// Hands-free standby: design note voice/docs/design/standby-wake.md, sections
// 1.4, 9.2 and 10.1. The keys are at their defaults unless a test says so.
use voice_rules::StandbyParse::{
    self, Arm, Command, Discard, PauseStandby, StartSession, Unmatched,
};
use voice_rules::{
    parse_command, parse_standby, process, Action, CommandId, CommandParse, Config, KeyId,
    UnmatchedPolicy,
};

const fn scroll(notches: i32) -> StandbyParse {
    Command(Action::Scroll { notches })
}

fn check(cfg: &Config, armed: bool, cases: &[(&str, StandbyParse)]) {
    for (input, want) in cases {
        let got = parse_standby(input, cfg, armed);
        assert_eq!(got, *want, "input: {input:?}, armed: {armed}");
    }
}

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
fn start_phrases() {
    for armed in [false, true] {
        check(
            &Config::default(),
            armed,
            &[
                ("Hey Jarvis", StartSession),
                ("hey jarvis.", StartSession),
                ("Hey, Jarvis!", StartSession),
                ("Hey Jarvis please", StartSession),
                ("Jarvis start listening", StartSession),
                ("Hey Jarvis, start listening.", StartSession),
            ],
        );
    }
}

#[test]
fn a_bare_start_listening_is_opt_in() {
    let mut c = Config::default();
    check(&c, false, &[("start listening", Discard)]);
    c.standby_start_phrases.push("start listening".into());
    check(&c, false, &[("Start listening.", StartSession)]);
}

#[test]
fn pause_phrases() {
    check(
        &Config::default(),
        false,
        &[
            ("Jarvis, stop listening.", PauseStandby),
            ("Hey Jarvis stop listening", PauseStandby),
            ("Jarvis stop listening please", PauseStandby),
            // No wake word: ordinary speech.
            ("stop listening", Discard),
        ],
    );
}

// `enable_control` is for sessions: it must not eat the pause phrase or split
// a trailing "stop listening" off a command.
#[test]
fn a_session_config_parses_the_same() {
    let session = Config {
        enable_control: true,
        ..Config::default()
    };
    for cfg in [&Config::default(), &session] {
        check(
            cfg,
            false,
            &[
                ("Jarvis, stop listening.", PauseStandby),
                ("stop listening", Discard),
                ("Jarvis scroll down. Stop listening.", Unmatched),
            ],
        );
    }
}

#[test]
fn arming() {
    check(
        &Config::default(),
        false,
        &[
            ("Jarvis", Arm),
            ("OK Jarvis", Arm),
            ("Hi Jarvis.", Arm),
            ("Jarvis please", Arm),
        ],
    );
    check(
        &Config::default(),
        true,
        &[
            ("scroll down", scroll(5)),
            // A start phrase wins over the arm, and so does a pause phrase.
            ("hey jarvis", StartSession),
            ("Jarvis stop listening", PauseStandby),
            ("Jarvis", Arm),
            ("thanks", Unmatched),
            ("this is a normal sentence", Discard),
            ("", Discard),
        ],
    );
}

#[test]
fn commands() {
    check(
        &Config::default(),
        false,
        &[
            ("Jarvis scroll down", scroll(5)),
            ("Hey Jarvis scroll down", scroll(5)),
            ("Jarvis, stop.", Command(Action::Stop)),
            (
                "Jarvis press page down",
                Command(Action::Press(KeyId::PageDown)),
            ),
            // Outside the safe set, but that is the app's decision.
            ("Jarvis close tab", Command(Action::CloseTab)),
        ],
    );
}

#[test]
fn unmatched_and_discarded() {
    check(
        &Config::default(),
        false,
        &[
            ("Hey Jarvis how are you", Unmatched),
            ("Hey Jarvis what is the weather like today", Discard),
            ("Hey Jarvis, take a note: buy milk", Discard),
            ("I said hey Jarvis to my phone", Discard),
            ("Hey Travis", Discard),
            ("scroll down", Discard),
            ("", Discard),
            ("...", Discard),
        ],
    );
    let paste = Config {
        jarvis_unmatched: UnmatchedPolicy::Paste,
        ..Config::default()
    };
    // "Paste" means dictation, and standby never pastes.
    check(&paste, false, &[("Hey Jarvis how are you", Discard)]);
}

#[test]
fn aliases_count_in_start_and_pause_phrases() {
    let c = json(r#"{"jarvis_name_aliases": ["travis"]}"#);
    check(
        &c,
        false,
        &[
            ("Hey Travis", StartSession),
            ("Travis, stop listening", PauseStandby),
            ("Travis", Arm),
            ("Hey Jarvis", StartSession),
        ],
    );
}

#[test]
fn empty_lists_and_empty_phrases() {
    let c = json(r#"{"standby_start_phrases": []}"#);
    check(
        &c,
        false,
        &[
            ("Hey Jarvis", Arm),
            ("Jarvis start listening", Unmatched),
            ("Jarvis stop listening", PauseStandby),
        ],
    );
    // Empty and punctuation-only phrases never match, and are in no conflict.
    let c = json(r#"{"standby_start_phrases": ["", "..."], "standby_pause_phrases": ["", "!"]}"#);
    check(
        &c,
        false,
        &[
            ("", Discard),
            ("...", Discard),
            ("please", Discard),
            ("Jarvis stop listening", Unmatched),
        ],
    );
}

#[test]
fn a_phrase_that_ends_in_a_polite_word_still_matches() {
    let c = json(r#"{"standby_start_phrases": ["listen please"]}"#);
    check(
        &c,
        false,
        &[("Listen, please.", StartSession), ("listen", Discard)],
    );
}

#[test]
fn defaults() {
    let d = Config::default();
    assert_eq!(
        d.standby_commands,
        [
            CommandId::ScrollDown,
            CommandId::ScrollDownLittle,
            CommandId::ScrollDownLot,
            CommandId::ScrollUp,
            CommandId::ScrollUpLittle,
            CommandId::ScrollUpLot,
            CommandId::SwitchWindow,
            CommandId::Stop,
        ]
    );
    for key in [
        KeyId::Enter,
        KeyId::Escape,
        KeyId::Tab,
        KeyId::Space,
        KeyId::Backspace,
        KeyId::Delete,
    ] {
        assert!(!d.standby_keys.contains(&key), "{key:?}");
    }
    assert_eq!(d.standby_keys.len(), 8);
    assert_eq!(
        (
            d.standby_silence_ms,
            d.standby_min_speech_ms,
            d.standby_max_utterance_ms
        ),
        (800, 300, 4500)
    );
    assert_eq!(
        (d.standby_max_transcriptions_per_min, d.standby_backoff_s),
        (20, 60)
    );
    assert!(!d.standby_pause_on_battery);
    assert!(d.standby_pause_when_mic_busy);
    assert!(d.standby_pause_fullscreen);
    assert_eq!(d.standby_max_hours, 0);
    assert!(!d.standby_session_send);
    assert_eq!(d.standby_session_idle_timeout_s, 300);
}

#[test]
fn an_old_file_gets_the_defaults() {
    assert_eq!(json("{}"), Config::default());
    // Unknown keys are ignored: the file can never turn standby on.
    assert_eq!(json(r#"{"standby_enabled": true}"#), Config::default());
    let old = json(r#"{"jarvis_arm_seconds": 6}"#);
    assert_eq!(
        old,
        Config {
            jarvis_arm_seconds: 6,
            ..Config::default()
        }
    );
}

#[test]
fn file_reads_every_key() {
    let c = json(
        r#"{
        "standby_start_phrases": ["computer"],
        "standby_pause_phrases": ["go to sleep"],
        "standby_commands": ["stop", "new_tab", "stop"],
        "standby_keys": ["space", "enter"],
        "standby_silence_ms": 700,
        "standby_min_speech_ms": 200,
        "standby_max_utterance_ms": 6000,
        "standby_max_transcriptions_per_min": 10,
        "standby_backoff_s": 30,
        "standby_pause_on_battery": true,
        "standby_pause_when_mic_busy": false,
        "standby_pause_fullscreen": false,
        "standby_max_hours": 8,
        "standby_session_send": true,
        "standby_session_idle_timeout_s": 0
    }"#,
    );
    let want = Config {
        standby_start_phrases: vec!["computer".into()],
        standby_pause_phrases: vec!["go to sleep".into()],
        // Sorted, without repeats.
        standby_commands: vec![CommandId::NewTab, CommandId::Stop],
        standby_keys: vec![KeyId::Enter, KeyId::Space],
        standby_silence_ms: 700,
        standby_min_speech_ms: 200,
        standby_max_utterance_ms: 6000,
        standby_max_transcriptions_per_min: 10,
        standby_backoff_s: 30,
        standby_pause_on_battery: true,
        standby_pause_when_mic_busy: false,
        standby_pause_fullscreen: false,
        standby_max_hours: 8,
        standby_session_send: true,
        standby_session_idle_timeout_s: 0,
        ..Config::default()
    };
    assert_eq!(c, want);
    check(
        &c,
        false,
        &[
            ("Computer.", StartSession),
            ("Go to sleep.", PauseStandby),
            ("Hey Jarvis", Arm),
        ],
    );
}

#[test]
fn numbers_out_of_range_are_errors() {
    for (key, min, max) in [
        ("standby_silence_ms", 500, 5000),
        ("standby_min_speech_ms", 0, 1000),
        ("standby_max_utterance_ms", 1000, 15_000),
        ("standby_max_transcriptions_per_min", 1, 60),
        ("standby_backoff_s", 1, 600),
        ("standby_max_hours", 0, 168),
        ("standby_session_idle_timeout_s", 0, 86_400),
    ] {
        for ok in [min, max] {
            json(&format!("{{\"{key}\": {ok}}}"));
        }
        let want = format!("{key} must be a whole number from {min} to {max}");
        for bad in [
            (min - 1).to_string(),
            (max + 1).to_string(),
            "\"1\"".to_string(),
            "700.5".to_string(),
            "true".to_string(),
        ] {
            assert_eq!(json_err(&format!("{{\"{key}\": {bad}}}")), want, "{bad}");
        }
    }
}

#[test]
fn wrong_types_and_unknown_names_are_errors() {
    for key in [
        "standby_pause_on_battery",
        "standby_pause_when_mic_busy",
        "standby_pause_fullscreen",
        "standby_session_send",
    ] {
        for bad in ["1", "\"yes\"", "null"] {
            let e = json_err(&format!("{{\"{key}\": {bad}}}"));
            assert_eq!(e, format!("{key} must be true or false"));
        }
    }
    for key in [
        "standby_start_phrases",
        "standby_pause_phrases",
        "standby_commands",
        "standby_keys",
    ] {
        for bad in ["\"stop\"", "[1]", "{\"stop\": true}"] {
            let e = json_err(&format!("{{\"{key}\": {bad}}}"));
            assert_eq!(e, format!("{key} must be a list of strings"));
        }
    }
    for key in ["standby_commands", "standby_keys"] {
        let e = json_err(&format!("{{\"{key}\": [\"secret_name\"]}}"));
        assert!(
            e.starts_with(&format!("{key} has an unknown name; allowed: ")),
            "{e}"
        );
        assert!(!e.contains("secret"), "never the file's values: {e}");
    }
}

#[test]
fn one_phrase_in_both_lists_is_an_error() {
    for s in [
        r#"{"standby_start_phrases": ["secret words"], "standby_pause_phrases": ["Secret, words!"]}"#,
        // Against the other list's defaults, too.
        r#"{"standby_start_phrases": ["jarvis stop listening"]}"#,
        r#"{"standby_pause_phrases": ["hey jarvis"]}"#,
    ] {
        assert_eq!(
            json_err(s),
            "standby_start_phrases and standby_pause_phrases list the same phrase",
            "{s}"
        );
    }
    // Twice in one list is harmless.
    json(r#"{"standby_start_phrases": ["hey jarvis", "Hey Jarvis."]}"#);
}

#[test]
fn dictation_and_commands_ignore_the_standby_keys() {
    let c = json(
        r#"{"standby_start_phrases": ["take a note"], "standby_commands": [], "standby_keys": []}"#,
    );
    for cfg in [&Config::default(), &c] {
        for input in ["Hey Jarvis", "Take a note.", "Jarvis start listening"] {
            let out = process(input, cfg);
            assert_eq!((out.text.as_str(), out.changed), (input, false));
        }
        assert_eq!(
            parse_command("Hey Jarvis", cfg, false).parse,
            CommandParse::WakeOnly
        );
        assert_eq!(
            parse_command("Jarvis close tab", cfg, false).parse,
            CommandParse::Command(Action::CloseTab)
        );
    }
}
