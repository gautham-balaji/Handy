//! Hook-friendly CLI: reads the transcript from stdin, writes formatted text to
//! stdout (plus one trailing newline, which Handy's hook protocol strips).
//!   --json       print {"text": "...", "submit": true|false, "changed": true|false,
//!                "control": null|"stop_listening"}
//!   --no-send    ignore the send command
//!   --no-format  ignore formatting commands and send (control phrases only)
//!   --control    recognize session control phrases ("stop listening")
//! Exit code is always 0 so a bug can never block pasting.
use std::io::{Read, Write};
use voice_rules::{process, Config, Control};

fn json_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let json = args.iter().any(|a| a == "--json");
    let mut cfg = Config::default();
    if args.iter().any(|a| a == "--no-send") {
        cfg.enable_send = false;
    }
    if args.iter().any(|a| a == "--no-format") {
        cfg.enable_formatting = false;
    }
    if args.iter().any(|a| a == "--control") {
        cfg.enable_control = true;
    }
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let out = process(&input, &cfg);
    let stdout = std::io::stdout();
    let mut h = stdout.lock();
    if json {
        let _ = writeln!(
            h,
            "{{\"text\":\"{}\",\"submit\":{},\"changed\":{},\"control\":{}}}",
            json_escape(&out.text),
            out.submit,
            out.changed,
            match out.control {
                None => "null",
                Some(Control::StopListening) => "\"stop_listening\"",
            }
        );
    } else {
        let _ = writeln!(h, "{}", out.text);
    }
}
