use voice_rules::{process, utterance_separator, Config};

fn t(input: &str) -> (String, bool) {
    let o = process(input, &Config::default());
    (o.text, o.submit)
}
fn ok(input: &str, text: &str, submit: bool) {
    assert_eq!(t(input), (text.to_string(), submit), "input: {input:?}");
}

#[test] fn plain_text_untouched() { ok("Hello there, how are you?", "Hello there, how are you?", false); }
#[test] fn empty_input() {
    ok("", "", false);
    // No rule fired, so whitespace-only input is returned unchanged (was trimmed to "").
    ok("   \n", "   \n", false);
}

// ---- new line / paragraph
#[test] fn new_line_basic() { ok("Hello. New line. How are you?", "Hello.\nHow are you?", false); }
#[test] fn new_line_with_commas() { ok("Hello, new line, how are you", "Hello\nhow are you", false); }
#[test] fn new_line_capitalizes_after_sentence() { ok("Done. new line thanks", "Done.\nThanks", false); }
#[test] fn new_line_at_end_kept() { ok("Hello new line", "Hello\n", false); }
#[test] fn new_paragraph() { ok("First part. New paragraph. Second part.", "First part.\n\nSecond part.", false); }
#[test] fn paragraph_always_capitalizes() { ok("Hi Priya, new paragraph, the meeting", "Hi Priya\n\nThe meeting", false); }
#[test] fn newline_one_word() { ok("a newline b", "a\nb", false); }
#[test] fn not_inside_words() { ok("I will renew linearly", "I will renew linearly", false); }
#[test] fn case_insensitive() { ok("One NEW LINE two", "One\ntwo", false); }

// ---- bullets
#[test] fn bullets_basic() {
    ok("Groceries. Bullet point, milk. Bullet point, eggs. Bullet point, bread.",
       "Groceries.\n- milk\n- eggs\n- bread", false);
}
#[test] fn bullets_at_start() { ok("Bullet point milk. Bullet point eggs.", "- milk\n- eggs", false); }
#[test] fn bullet_keeps_question_mark() { ok("Bullet point, why?", "- why?", false); }
#[test] fn bullet_then_paragraph() {
    ok("Bullet point one. Bullet point two. New paragraph. Done.", "- one\n- two\n\nDone.", false);
}

// ---- send
#[test] fn send_final_sentence() { ok("Sounds good. Send.", "Sounds good.", true); }
#[test] fn send_alone() { ok("Send.", "", true); ok("send", "", true); }
#[test] fn send_it_after_comma() { ok("Sounds good, send it.", "Sounds good", true); }
#[test] fn send_message_phrase() { ok("On my way. Send message.", "On my way.", true); }
#[test] fn send_it_alone() { ok("Send it", "", true); }
#[test] fn mid_sentence_send_is_not_a_command() {
    ok("I will send it.", "I will send it.", false);
    ok("Please send the report.", "Please send the report.", false);
    ok("I need to send", "I need to send", false);
}
#[test] fn glued_word_not_a_command() { ok("Please resend", "Please resend", false); }
#[test] fn send_with_formatting() {
    ok("Hi team. New line. Meeting at five. Send.", "Hi team.\nMeeting at five.", true);
}
#[test] fn send_disabled_by_flag() {
    let mut c = Config::default(); c.enable_send = false;
    let o = process("Sounds good. Send.", &c);
    assert_eq!((o.text.as_str(), o.submit), ("Sounds good. Send.", false));
}
#[test] fn unicode_safe() { ok("Café new line ünï. Send.", "Café\nünï.", true); }


// ---- changed flag / untouched when no rule fired
fn changed(input: &str) -> bool { process(input, &Config::default()).changed }

#[test] fn unchanged_keeps_surrounding_spaces() {
    ok("  Hello there.  ", "  Hello there.  ", false);
    ok("\tindented", "\tindented", false);
    assert!(!changed("  Hello there.  "));
}
#[test] fn unchanged_keeps_trailing_newline() {
    ok("Hello there.\n", "Hello there.\n", false);
    ok("Hello there.\r\n", "Hello there.\r\n", false);
    assert!(!changed("Hello there.\n"));
}
#[test] fn changed_false_when_no_rule_fired() {
    assert!(!changed(""));
    assert!(!changed("Hello there, how are you?"));
    assert!(!changed("I will send it."));
    assert!(!changed("Please resend"));
    assert!(!changed("I will renew linearly"));
}
#[test] fn changed_true_when_a_rule_fired() {
    assert!(changed("Hello. New line. How are you?"));
    assert!(changed("First part. New paragraph. Second part."));
    assert!(changed("Bullet point milk."));
    assert!(changed("Sounds good. Send."));
    assert!(changed("Hi team. New line. Meeting at five. Send."));
}
#[test] fn changed_text_is_still_trimmed() {
    ok("  Hello new line world  ", "Hello\nworld", false);
    ok("  Sounds good. Send.\n", "Sounds good.", true);
}
#[test] fn send_only_input() {
    for input in ["Send.", "send", " Send it. ", "Send message\n"] {
        let o = process(input, &Config::default());
        assert_eq!((o.text.as_str(), o.submit, o.changed), ("", true, true), "input: {input:?}");
    }
}
#[test] fn send_disabled_leaves_text_untouched() {
    let c = Config { enable_send: false, ..Config::default() };
    let o = process(" Sounds good. Send. ", &c);
    assert_eq!((o.text.as_str(), o.submit, o.changed), (" Sounds good. Send. ", false, false));
}

// ---- session control ("stop listening"), only with enable_control
use voice_rules::Control;

fn session_cfg() -> Config { Config { enable_control: true, ..Config::default() } }
fn ctl(input: &str) -> (String, bool, bool, Option<Control>) {
    let o = process(input, &session_cfg());
    (o.text, o.submit, o.changed, o.control)
}
const STOP: Option<Control> = Some(Control::StopListening);

#[test] fn stop_listening_alone() {
    for input in ["Stop listening.", "stop listening", "  Stop listening!  ", "Stop listening\n"] {
        assert_eq!(ctl(input), (String::new(), false, true, STOP), "input: {input:?}");
    }
}
#[test] fn stop_listening_trailing_after_sentence() {
    assert_eq!(ctl("Thanks. Stop listening."), ("Thanks.".into(), false, true, STOP));
    assert_eq!(ctl("Thanks, stop listening."), ("Thanks".into(), false, true, STOP));
    assert_eq!(ctl("All done!\nStop listening"), ("All done!".into(), false, true, STOP));
}
#[test] fn stop_listening_mid_sentence_is_text() {
    for input in ["I will stop listening to it.", "I will stop listening.", "Please don't stop listening now"] {
        assert_eq!(ctl(input), (input.to_string(), false, false, None), "input: {input:?}");
    }
}
#[test] fn stop_listening_case_insensitive() {
    assert_eq!(ctl("STOP LISTENING"), (String::new(), false, true, STOP));
    assert_eq!(ctl("Thanks. sToP LiStEnInG."), ("Thanks.".into(), false, true, STOP));
}
#[test] fn stop_listening_with_send() {
    assert_eq!(ctl("Okay. Send. Stop listening."), ("Okay.".into(), true, true, STOP));
    assert_eq!(ctl("Sounds good, send it. Stop listening."), ("Sounds good".into(), true, true, STOP));
}
#[test] fn stop_listening_with_formatting() {
    assert_eq!(ctl("Hi. New line. Bye. Stop listening."), ("Hi.\nBye.".into(), false, true, STOP));
}
#[test] fn control_off_by_default_keeps_phrase_as_text() {
    let o = process("Thanks. Stop listening.", &Config::default());
    assert_eq!((o.text.as_str(), o.submit, o.changed, o.control), ("Thanks. Stop listening.", false, false, None));
    let o = process("Stop listening.", &Config::default());
    assert_eq!((o.text.as_str(), o.changed, o.control), ("Stop listening.", false, None));
}
#[test] fn control_only_when_formatting_off() {
    let c = Config { enable_formatting: false, ..session_cfg() };
    // Control still fires; formatting and send do not.
    let o = process("Hi new line there. Send. Stop listening.", &c);
    assert_eq!((o.text.as_str(), o.submit, o.changed, o.control), ("Hi new line there. Send.", false, true, STOP));
    // Nothing fired: the input comes back untouched, whitespace included.
    let o = process("  Hi new line there. Send.  ", &c);
    assert_eq!((o.text.as_str(), o.submit, o.changed, o.control), ("  Hi new line there. Send.  ", false, false, None));
}
#[test] fn control_enabled_keeps_unchanged_invariant() {
    for input in ["  Hello there.  ", "Hello there.\n", "I will send it.", ""] {
        assert_eq!(ctl(input), (input.to_string(), false, false, None), "input: {input:?}");
    }
    // Rules that fire without control still report changed and no control.
    assert_eq!(ctl("Sounds good. Send."), ("Sounds good.".into(), true, true, None));
    assert_eq!(ctl("a newline b"), ("a\nb".into(), false, true, None));
}
#[test] fn custom_stop_phrase() {
    let c = Config { stop_listening: vec!["end session".into()], ..session_cfg() };
    let o = process("Thanks. End session.", &c);
    assert_eq!((o.text.as_str(), o.control), ("Thanks.", STOP));
    let o = process("Thanks. Stop listening.", &c);
    assert_eq!((o.text.as_str(), o.control), ("Thanks. Stop listening.", None));
}

// Spacing between session utterances (owner decision 9).
fn sep(prev: &str, next: &str) -> &'static str { utterance_separator(prev, next, &Config::default()) }
#[test] fn separator_one_space_between_utterances() { assert_eq!(sep("Hello there.", "How are you?"), " "); }
#[test] fn separator_nothing_at_session_start() { assert_eq!(sep("", "Hello."), ""); }
#[test] fn separator_nothing_after_newline() {
    assert_eq!(sep("First line\n", "second"), "");
    assert_eq!(sep("Para.\n\n", "Next."), "");
}
#[test] fn separator_nothing_before_newline() { assert_eq!(sep("Hello.", "\nNext line"), ""); }
#[test] fn separator_bullet_starts_its_own_line() {
    assert_eq!(sep("Shopping list:", "- milk"), "\n");
    assert_eq!(sep("- milk", "- eggs"), "\n");
    assert_eq!(sep("Shopping list:\n", "- milk"), "");
}
#[test] fn separator_matches_engine_bullet_output() {
    // What the engine pastes for a spoken "bullet point" utterance.
    let next = process("bullet point eggs", &Config::default()).text;
    assert_eq!(sep("- milk", &next), "\n");
}
#[test] fn separator_custom_bullet_marker() {
    let c = Config { bullet_marker: "* ".into(), ..Config::default() };
    assert_eq!(utterance_separator("a", "* b", &c), "\n");
    assert_eq!(utterance_separator("a", "- b", &c), " ");
}
#[test] fn separator_no_double_space() {
    assert_eq!(sep("Hello. ", "World."), "");
    assert_eq!(sep("Hello.", " World."), "");
}
#[test] fn separator_nothing_for_empty_next() { assert_eq!(sep("Hello.", ""), ""); }

// ---- send robustness (task 08): misheard aliases and the relaxed trailing rule
fn check(cfg: &Config, cases: &[(&str, &str, bool)]) {
    for (input, text, submit) in cases {
        let o = process(input, cfg);
        assert_eq!((o.text.as_str(), o.submit), (*text, *submit), "input: {input:?}");
        // `changed` is true exactly when a rule fired; otherwise the input comes back as given.
        assert_eq!(o.changed, o.submit || o.text != *input, "changed for {input:?}");
    }
}
fn same(input: &str) -> (&str, &str, bool) { (input, input, false) }

#[test] fn send_relaxed_trailing_phrase() {
    check(&Config::default(), &[
        ("Sounds good send", "Sounds good", true),
        ("Looks good send it", "Looks good", true),
        ("On my way send message", "On my way", true),
        ("Perfect send that.", "Perfect", true),
        ("Thanks, send it.", "Thanks", true),
        ("Thanks, send.", "Thanks", true),
        ("SOUNDS GOOD SEND", "SOUNDS GOOD", true),
    ]);
}
#[test] fn send_relaxed_blocked_by_previous_word() {
    check(&Config::default(), &[
        same("I need to send."),
        same("I will send it tomorrow."),
        same("Please send it"),
        same("Don't send"),
        same("Did you send it"),
        same("I want to send"),
        same("Don\u{2019}t send"),
        same("Could you send that?"),
        same("Let's send it"),
        same("I will send it."),
        same("Remember to send!"),
        same("And then send"),
    ]);
}
#[test] fn send_exact_aliases_whole_utterance_only() {
    let cases: Vec<(&str, &str, bool)> = ["Sent.", "sent", "  Sent.  ", "Sending!", "SENDING", "Send.", "send it",
        "Send message\n"]
        .iter().map(|i| (*i, "", true)).collect();
    check(&Config::default(), &cases);
    check(&Config::default(), &[
        same("Let's meet at seven."),
        same("Call me at seven"),
        same("Meet at 7."),
        same("I am sending"),
        same("The sand is warm."),
        same("Seven seven"),
        same("That makes sense."),
        same("Sense."),
        same("  Call me at seven  "),
    ]);
}
// Task 09, owner choice A: numbers and nouns are no longer default aliases (a lone "seven" is common in
// session mode); a rules file can add them back.
#[test] fn send_exact_aliases_default_is_send_sent_sending() {
    assert_eq!(Config::default().send_exact_aliases, vec!["send", "sent", "sending"]);
    check(&Config::default(), &[same("Seven."), same("seven"), same("  Seven.  "), same("7"), same("7."),
        same("Sin."), same("Sand"), same("CENT")]);
}
#[test] fn send_exact_aliases_can_be_added_back() {
    let c = json(r#"{"send_exact_aliases": ["send", "sent", "sending", "seven", "7"]}"#);
    check(&c, &[("Seven.", "", true), ("  seven  ", "", true), ("7.", "", true),
        same("Let's meet at seven."), same("Sand")]);
}
#[test] fn send_final_aliases_after_sentence_break() {
    check(&Config::default(), &[
        ("Sounds good. Sent.", "Sounds good.", true),
        ("Sounds good! Sent", "Sounds good!", true),
        ("Done?\nSent.", "Done?", true),
        // Only after a sentence break, like "send" alone (not a comma, not glued to speech).
        same("Something else, sent."),
        same("I already sent."),
        same("It was sent"),
        // A misheard-only alias is not a final sentence.
        same("Sounds good. Seven."),
    ]);
}
#[test] fn send_glued_word_is_not_a_command() {
    check(&Config::default(), &[same("resend"), same("Please resend"), same("Okay resend it")]);
}
#[test] fn send_relaxed_with_formatting() {
    check(&Config::default(), &[
        ("Hi team new line meeting at five send", "Hi team\nmeeting at five", true),
        ("Groceries bullet point milk bullet point eggs send", "Groceries\n- milk\n- eggs", true),
        ("First part new paragraph second part send it", "First part\n\nSecond part", true),
        ("Seven new line", "Seven\n", false),
    ]);
}
#[test] fn send_relaxed_off_restores_strict_rule() {
    let strict = Config { send_relaxed: false, ..Config::default() };
    check(&strict, &[
        same("Sounds good send"),
        same("Looks good send it"),
        same("Thanks, send."),
        ("Sounds good. Send.", "Sounds good.", true),
        ("Thanks, send it.", "Thanks", true),
        ("Send.", "", true),
        ("Sent.", "", true),
        same("Seven."),
    ]);
    // With the aliases emptied too, it is the rule as it was before them.
    let old = Config { send_exact_aliases: vec![], send_final_aliases: vec![], ..strict };
    check(&old, &[
        same("Seven."),
        same("Sounds good. Sent."),
        ("Send.", "", true),
        ("Send it", "", true),
        ("On my way. Send message.", "On my way.", true),
        same("I will send it."),
    ]);
}
#[test] fn send_custom_lists() {
    let c = Config {
        send_phrases: vec!["submit".into()],
        send_exact_aliases: vec!["go".into()],
        send_final_aliases: vec![],
        send_blocked_prev: vec!["will".into()],
        ..Config::default()
    };
    check(&c, &[
        ("Looks fine submit", "Looks fine", true),
        ("Go.", "", true),
        same("I will submit"),
        same("Sounds good send"),
        same("Seven."),
    ]);
}
#[test] fn send_robustness_with_stop_listening() {
    assert_eq!(ctl("Sent. Stop listening."), (String::new(), true, true, STOP));
    assert_eq!(ctl("Seven. Stop listening."), ("Seven.".into(), false, true, STOP));
    assert_eq!(ctl("Sounds good send. Stop listening."), ("Sounds good".into(), true, true, STOP));
    assert_eq!(ctl("Sounds good. Sent. Stop listening."), ("Sounds good.".into(), true, true, STOP));
    assert_eq!(ctl("I need to send. Stop listening."), ("I need to send.".into(), false, true, STOP));
    assert_eq!(ctl("Stop listening."), (String::new(), false, true, STOP));
    assert_eq!(ctl("Sounds good send"), ("Sounds good".into(), true, true, None));
    assert_eq!(ctl("Let's meet at seven."), ("Let's meet at seven.".into(), false, false, None));
}

// ---- rules file: Config::from_json and replacements (task 08)
use voice_rules::Replacement;

fn json(s: &str) -> Config { Config::from_json(s).unwrap_or_else(|e| panic!("{s}: {e}")) }
fn repl(from: &str, to: &str) -> Replacement { Replacement { from: from.into(), to: to.into() } }

#[test] fn from_json_empty_object_is_defaults() {
    assert_eq!(json("{}"), Config::default());
    assert_eq!(json(" { } \n"), Config::default());
}
#[test] fn from_json_overrides_only_given_keys() {
    let c = json(r#"{"send_relaxed": false, "send_exact_aliases": ["seven"]}"#);
    assert_eq!(c, Config { send_relaxed: false, send_exact_aliases: vec!["seven".into()], ..Config::default() });
    let c = json(r#"{
        "send_phrases": ["send", "submit"], "send_final_aliases": [], "send_blocked_prev": ["to"],
        "stop_phrases": ["end session"], "replacements": [{"from": "go two", "to": "go to"}]
    }"#);
    assert_eq!(c, Config {
        send_phrases: vec!["send".into(), "submit".into()],
        send_final_aliases: vec![],
        send_blocked_prev: vec!["to".into()],
        stop_listening: vec!["end session".into()],
        replacements: vec![repl("go two", "go to")],
        ..Config::default()
    });
}
#[test] fn from_json_ignores_unknown_keys() {
    assert_eq!(json(r#"{"comment": "mine", "future_key": [1, 2], "send_relaxed": true}"#), Config::default());
    // Keys the file does not offer keep their defaults even if named.
    assert_eq!(json(r#"{"enable_control": true, "bullet_marker": "* "}"#), Config::default());
}
#[test] fn from_json_rejects_invalid_files() {
    for bad in ["", "{", "not json", "[1, 2]", "\"send\"", "null", r#"{"send_relaxed": "yes"}"#,
        r#"{"send_phrases": "send"}"#, r#"{"send_phrases": ["send", 7]}"#, r#"{"stop_phrases": null}"#,
        r#"{"replacements": {"from": "a", "to": "b"}}"#, r#"{"replacements": [{"from": "a"}]}"#,
        r#"{"replacements": [{"from": "a", "to": 2}]}"#, r#"{"replacements": ["a"]}"#] {
        assert!(Config::from_json(bad).is_err(), "accepted {bad:?}");
    }
}
#[test] fn from_json_error_names_the_problem_not_the_content() {
    let e = Config::from_json(r#"{"send_phrases": "my secret phrase"}"#).unwrap_err();
    assert!(e.contains("send_phrases") && !e.contains("secret"), "{e}");
    let e = Config::from_json("{\"send_relaxed\": tru").unwrap_err();
    assert!(e.contains("line 1"), "{e}");
}
#[test] fn from_json_config_drives_the_rules() {
    let c = json(r#"{"send_relaxed": false}"#);
    assert!(!process("Sounds good send", &c).submit);
    let c = json(r#"{"stop_phrases": ["end session"]}"#);
    let c = Config { enable_control: true, ..c };
    assert_eq!(process("Thanks. End session.", &c).control, Some(voice_rules::Control::StopListening));
}

fn with_repl(list: Vec<Replacement>) -> Config { Config { replacements: list, ..Config::default() } }
#[test] fn replacements_whole_phrase_case_insensitive() {
    let c = with_repl(vec![repl("go two", "go to"), repl("gautam", "Gautham")]);
    check(&c, &[
        ("Let's go two the store", "Let's go to the store", false),
        ("GO TWO bed. Go two work.", "go to bed. go to work.", false),
        ("Hi Gautam, thanks.", "Hi Gautham, thanks.", false),
        same("Let's go twofold"),
        same("I forgo two things"),
        same("Gautama"),
    ]);
}
#[test] fn replacements_run_in_order_before_commands() {
    let c = with_repl(vec![repl("sand it", "send it"), repl("stop listing", "stop listening")]);
    check(&c, &[("Looks good. Sand it.", "Looks good.", true)]);
    let c = Config { enable_control: true, ..c };
    let o = process("Thanks. Stop listing.", &c);
    assert_eq!((o.text.as_str(), o.control), ("Thanks.", Some(voice_rules::Control::StopListening)));
    // A later replacement sees the earlier one's output.
    let c = with_repl(vec![repl("a", "b"), repl("b", "c")]);
    check(&c, &[("a b", "c c", false)]);
}
#[test] fn replacements_alone_keep_surrounding_whitespace_and_report_changed() {
    let c = with_repl(vec![repl("go two", "go to")]);
    let o = process("  go two bed \n", &c);
    assert_eq!((o.text.as_str(), o.submit, o.changed), ("  go to bed \n", false, true));
    let o = process("nothing here", &c);
    assert_eq!((o.text.as_str(), o.changed), ("nothing here", false));
}
#[test] fn replacements_edge_cases() {
    // Empty "from" is ignored; replacing with the same text changes nothing.
    check(&with_repl(vec![repl("", "x"), repl("  ", "x")]), &[same("hello there")]);
    check(&with_repl(vec![repl("hello", "hello")]), &[same("hello there")]);
    // Punctuation at the edge of a phrase needs no word boundary there.
    check(&with_repl(vec![repl("e.g.", "for example")]), &[("Fruit, e.g. apples", "Fruit, for example apples", false)]);
    // Unicode text around a match is kept intact.
    check(&with_repl(vec![repl("cafe", "café")]), &[("Ünï cafe ünï", "Ünï café ünï", false)]);
}
#[test] fn replacements_off_when_formatting_is_off() {
    let c = Config { enable_formatting: false, enable_control: true, ..with_repl(vec![repl("go two", "go to")]) };
    let o = process("go two bed", &c);
    assert_eq!((o.text.as_str(), o.changed), ("go two bed", false));
}

// The complete example in docs/RULES-FILE.md is exactly the defaults; its replacements example parses.
fn doc_json_blocks() -> Vec<&'static str> {
    include_str!("../../docs/RULES-FILE.md").split("```json").skip(1)
        .map(|rest| rest.split("```").next().unwrap()).collect()
}
#[test] fn rules_file_doc_example_is_the_defaults() {
    let blocks = doc_json_blocks();
    assert_eq!(blocks.len(), 6);
    assert_eq!(json(blocks[0]), Config::default());
    assert!(blocks[0].contains("\"jarvis_commands\"") && blocks[0].contains("\"jarvis_rate_limit\""));
    // The "mishearing a lone send" example adds seven and 7 back.
    assert!(process("Seven.", &json(blocks[1])).submit);
    let c = json(blocks[2]);
    assert_eq!(c.replacements, vec![repl("gautam", "Gautham"), repl("stop listing", "stop listening")]);
    let c = Config { enable_control: true, ..c };
    assert_eq!(process("Thanks. Stop listing.", &c).control, Some(voice_rules::Control::StopListening));
    // The Jarvis examples: an alias and a smaller command table; then pasting unmatched words.
    use voice_rules::{parse_command, Action, CommandParse};
    let c = json(blocks[3]);
    assert_eq!(parse_command("Hey Jervis, fresh tab.", &c, false).parse, CommandParse::Command(Action::NewTab));
    assert_eq!(parse_command("Jarvis cancel", &c, false).parse, CommandParse::Command(Action::Stop));
    assert_eq!(parse_command("Jarvis scroll down", &c, false).parse, CommandParse::Unmatched);
    assert_eq!(parse_command("Jarvis press entre", &json(blocks[4]), false).parse, CommandParse::NotCommand);
    // The standby example: a bare start phrase, and one more direct command.
    use voice_rules::{parse_standby, CommandId, StandbyParse};
    let c = json(blocks[5]);
    assert_eq!(parse_standby("Start listening.", &c, false), StandbyParse::StartSession);
    assert_eq!(parse_standby("Hey Jarvis", &c, false), StandbyParse::StartSession);
    let mut commands = Config::default().standby_commands;
    commands.push(CommandId::NewTab);
    commands.sort();
    assert_eq!(c.standby_commands, commands);
}

// ---- diagnostics: why a "send"-like ending did not send (reason codes only)
use voice_rules::SendMiss;

fn miss(cfg: &Config, input: &str) -> Option<&'static str> { process(input, cfg).send_miss.map(SendMiss::code) }

#[test] fn send_miss_reason_codes() {
    let d = Config::default();
    let cases: &[(&str, Option<&str>)] = &[
        ("I need to send.", Some("prev_blocked")),
        ("Did you send it", Some("prev_blocked")),
        ("Please send that.", Some("prev_blocked")),
        ("Something else, sent.", Some("no_break")),
        ("I already sent.", Some("no_break")),
        ("I am sending", Some("not_alone")),
        ("It keeps sending.", Some("not_alone")),
        // Not send-like with the default aliases (task 09).
        ("Let's meet at seven.", None),
        ("Meet at 7", None),
        ("Sounds good. Seven.", None),
        // Sent, or no send-like last word: nothing to report.
        ("Sounds good send", None),
        ("Seven.", None),
        ("Sounds good. Sent.", None),
        ("Hello there.", None),
        ("Please resend", None),
        ("I will send it tomorrow.", None),
        ("That makes sense.", None),
        ("", None),
    ];
    for (input, want) in cases {
        assert_eq!(miss(&d, input), *want, "input: {input:?}");
    }
}
#[test] fn send_miss_not_alone_for_an_added_alias() {
    let c = json(r#"{"send_exact_aliases": ["seven"]}"#);
    assert_eq!(miss(&c, "Let's meet at seven."), Some("not_alone"));
    assert_eq!(miss(&c, "Seven."), None);
}
#[test] fn send_miss_strict_rule_reports_no_break() {
    let strict = Config { send_relaxed: false, ..Config::default() };
    assert_eq!(miss(&strict, "Sounds good send"), Some("no_break"));
    assert_eq!(miss(&strict, "I need to send"), Some("no_break"));
    assert_eq!(miss(&strict, "Thanks, send it."), None);
    // Stuck to punctuation with no space: no break, not a blocked word.
    assert_eq!(miss(&Config::default(), "Sounds good,send"), Some("no_break"));
}
#[test] fn send_miss_only_when_send_is_on() {
    for c in [Config { enable_send: false, ..Config::default() }, Config { enable_formatting: false, ..session_cfg() }] {
        assert_eq!(miss(&c, "I need to send."), None);
        assert_eq!(miss(&c, "Let's meet at seven."), None);
    }
}
#[test] fn send_miss_sees_text_after_control_and_replacements() {
    assert_eq!(process("I need to send. Stop listening.", &session_cfg()).send_miss.map(SendMiss::code), Some("prev_blocked"));
    let c = Config { replacements: vec![repl("sand", "send")], ..Config::default() };
    assert_eq!(miss(&c, "I want to sand"), Some("prev_blocked"));
}
#[test] fn send_miss_does_not_change_the_output() {
    let o = process("  I need to send.  ", &Config::default());
    assert_eq!((o.text.as_str(), o.submit, o.changed), ("  I need to send.  ", false, false));
}
#[test] fn send_miss_codes_are_stable() {
    assert_eq!(SendMiss::PrevBlocked.code(), "prev_blocked");
    assert_eq!(SendMiss::NoBreak.code(), "no_break");
    assert_eq!(SendMiss::NotAlone.code(), "not_alone");
}

// ---- task 09: larger default send_blocked_prev (false sends from the task 08 report)
fn both_apostrophes(s: &str) -> [String; 2] { [s.to_string(), s.replace('\'', "\u{2019}")] }

#[test] fn send_blocked_prev_hardened_defaults() {
    for input in ["We can't send", "Okay I'll send it", "I'd send it", "Click send", "Hit send", "Press send",
        "Tap send", "The button says send", "I probably send it", "It's already send", "I never send it"] {
        for s in both_apostrophes(input) {
            check(&Config::default(), &[same(&s)]);
        }
    }
}
#[test] fn send_blocked_prev_more_cases() {
    for input in ["We won't send", "They shouldn't send it", "I'm gonna send", "We wanna send it", "Lemme send",
        "You've gotta send", "I'll actually send it", "Maybe send", "It usually send", "We finally send that",
        "Clicked send", "Tapping send", "Pressing send message", "The label send", "It's called send",
        "Type the \"word\" send", "Isn't send", "Ain't send", "Let's send it"] {
        for s in both_apostrophes(input) {
            check(&Config::default(), &[same(&s)]);
        }
    }
}
#[test] fn send_relaxed_still_fires_after_ordinary_words() {
    check(&Config::default(), &[
        ("Sounds good send", "Sounds good", true),
        ("Looks great send it", "Looks great", true),
        ("All done send", "All done", true),
        ("Thanks, send it.", "Thanks", true),
        ("Okay send it", "Okay", true),
        ("Okay, I'll be there send", "Okay, I'll be there", true),
    ]);
    // The strict rule never needs the blocklist.
    check(&Config::default(), &[("I'll do it. Send.", "I'll do it.", true), ("Click it. Send it.", "Click it.", true)]);
}
#[test] fn send_blocked_prev_keeps_the_original_list_without_duplicates() {
    let list = Config::default().send_blocked_prev;
    let original = ["to", "will", "would", "can", "could", "should", "shall", "must", "may", "might", "please",
        "not", "dont", "don't", "didnt", "didn't", "never", "always", "just", "let", "lets", "let's", "gonna",
        "going", "want", "need", "have", "had", "has", "did", "do", "does", "i", "you", "we", "they", "he", "she",
        "it", "me", "us", "them", "who", "the", "a", "an", "my", "your", "this", "that", "and", "then", "also",
        "or", "but", "if", "so"];
    assert_eq!(&list[..original.len()], &original[..]);
    let mut sorted = list.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), list.len(), "duplicate entries");
    assert!(list.iter().all(|w| *w == w.to_lowercase() && !w.contains('\u{2019}')));
}
