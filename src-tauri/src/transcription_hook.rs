//! Optional user hook: `<app data dir>/hooks/transcription` receives the text
//! about to be pasted on stdin, and its stdout is pasted instead. On Windows,
//! which can't run an extension-less file, `transcription.exe`, `.cmd`, `.bat`
//! and `.ps1` are tried first (see [`hook_names`]).

use anyhow::Context;
use log::error;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tauri::AppHandle;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// Hung hooks are killed so they can't leave the pipeline stuck in "transcribing".
const HOOK_TIMEOUT: Duration = Duration::from_secs(30);

/// Hook file names tried in order on Windows; the first that exists is run.
const WINDOWS_HOOK_NAMES: &[&str] = &[
    "transcription.exe",
    "transcription.cmd",
    "transcription.bat",
    "transcription.ps1",
    "transcription",
];

/// Hook file names tried on other platforms.
const UNIX_HOOK_NAMES: &[&str] = &["transcription"];

/// Windows: no console window flashes up while the hook runs.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn hook_names() -> &'static [&'static str] {
    if cfg!(windows) {
        WINDOWS_HOOK_NAMES
    } else {
        UNIX_HOOK_NAMES
    }
}

/// The first of `names` inside `hooks_dir` for which `is_file` holds.
fn resolve_hook(
    hooks_dir: &Path,
    names: &[&str],
    is_file: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    names
        .iter()
        .map(|name| hooks_dir.join(name))
        .find(|path| is_file(path))
}

/// The program and arguments that run `hook`. A `.ps1` script runs through
/// Windows PowerShell; anything else is spawned directly (Rust runs `.cmd`
/// and `.bat` files through `cmd.exe` itself).
fn hook_invocation(hook: &Path) -> (OsString, Vec<OsString>) {
    let is_ps1 = hook
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("ps1"));
    if is_ps1 {
        let mut args: Vec<OsString> = [
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        args.push(hook.as_os_str().to_owned());
        (OsString::from("powershell.exe"), args)
    } else {
        (hook.as_os_str().to_owned(), Vec::new())
    }
}

/// Drops one trailing newline (`\r\n` or `\n`) so `echo` output doesn't
/// submit a terminal line.
fn strip_one_trailing_newline(s: &str) -> &str {
    s.strip_suffix("\r\n")
        .or_else(|| s.strip_suffix('\n'))
        .unwrap_or(s)
}

/// Returns the hook's output, or `text` unchanged if there's no hook or it
/// fails. Dropping the future kills the hook, so callers can cancel it.
pub async fn apply(app: &AppHandle, text: String) -> String {
    if text.is_empty() {
        return text;
    }
    let Ok(dir) = crate::portable::app_data_dir(app) else {
        return text;
    };
    let Some(hook) = resolve_hook(&dir.join("hooks"), hook_names(), Path::is_file) else {
        return text;
    };

    run(&hook, &text).await.unwrap_or_else(|e| {
        error!("Transcription hook failed, using original text: {:#}", e);
        text
    })
}

async fn run(hook: &Path, text: &str) -> anyhow::Result<String> {
    let (program, args) = hook_invocation(hook);
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    let mut child = command.spawn()?;

    // Write input while reading output so neither side blocks on a full pipe.
    // Write errors are ignored: a hook may exit without reading its input.
    let mut stdin = child.stdin.take().context("stdin not piped")?;
    let write = async move {
        let _ = stdin.write_all(text.as_bytes()).await;
    };
    let (_, output) = tokio::time::timeout(HOOK_TIMEOUT, async {
        tokio::join!(write, child.wait_with_output())
    })
    .await
    .context("timed out")?;
    let output = output?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    anyhow::ensure!(
        output.status.success(),
        "exited with {}: {}",
        output.status,
        stderr.trim()
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(strip_one_trailing_newline(&stdout).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve_among(names: &[&str], present: &[&str]) -> Option<String> {
        let dir = Path::new("hooks");
        let present: Vec<PathBuf> = present.iter().map(|p| dir.join(p)).collect();
        resolve_hook(dir, names, |p| present.iter().any(|q| q == p))
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
    }

    #[test]
    fn windows_resolution_prefers_exe_cmd_bat_ps1_then_bare() {
        let all = [
            "transcription",
            "transcription.ps1",
            "transcription.bat",
            "transcription.cmd",
            "transcription.exe",
        ];
        // Remove the winner each round: the next one in priority order wins.
        let expected = [
            "transcription.exe",
            "transcription.cmd",
            "transcription.bat",
            "transcription.ps1",
            "transcription",
        ];
        for (i, want) in expected.iter().enumerate() {
            let present: Vec<&str> = all
                .iter()
                .copied()
                .filter(|n| !expected[..i].contains(n))
                .collect();
            assert_eq!(
                resolve_among(WINDOWS_HOOK_NAMES, &present).as_deref(),
                Some(*want)
            );
        }
    }

    #[test]
    fn windows_resolution_finds_nothing_without_a_hook() {
        assert_eq!(resolve_among(WINDOWS_HOOK_NAMES, &[]), None);
        assert_eq!(
            resolve_among(WINDOWS_HOOK_NAMES, &["transcription.txt", "other.exe"]),
            None
        );
    }

    #[test]
    fn unix_resolution_only_uses_the_bare_name() {
        assert_eq!(
            resolve_among(UNIX_HOOK_NAMES, &["transcription.exe", "transcription.ps1"]),
            None
        );
        assert_eq!(
            resolve_among(UNIX_HOOK_NAMES, &["transcription.exe", "transcription"]).as_deref(),
            Some("transcription")
        );
    }

    #[test]
    fn platform_names_match_target() {
        if cfg!(windows) {
            assert_eq!(hook_names(), WINDOWS_HOOK_NAMES);
        } else {
            assert_eq!(hook_names(), UNIX_HOOK_NAMES);
        }
    }

    #[test]
    fn resolve_hook_checks_real_files() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            resolve_hook(dir.path(), WINDOWS_HOOK_NAMES, Path::is_file),
            None
        );
        std::fs::write(dir.path().join("transcription.ps1"), "").unwrap();
        std::fs::create_dir(dir.path().join("transcription.exe")).unwrap(); // a directory, not a hook
        assert_eq!(
            resolve_hook(dir.path(), WINDOWS_HOOK_NAMES, Path::is_file),
            Some(dir.path().join("transcription.ps1"))
        );
    }

    #[test]
    fn ps1_runs_through_powershell() {
        let hook = Path::new("hooks").join("transcription.PS1");
        let (program, args) = hook_invocation(&hook);
        assert_eq!(program, "powershell.exe");
        let expected: Vec<OsString> = [
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ]
        .iter()
        .map(OsString::from)
        .chain(std::iter::once(hook.as_os_str().to_owned()))
        .collect();
        assert_eq!(args, expected);
    }

    #[test]
    fn other_hooks_are_spawned_directly() {
        for name in ["transcription", "transcription.exe", "transcription.cmd"] {
            let hook = Path::new("hooks").join(name);
            let (program, args) = hook_invocation(&hook);
            assert_eq!(program, hook.as_os_str());
            assert!(args.is_empty());
        }
    }

    #[test]
    fn strips_exactly_one_trailing_newline() {
        assert_eq!(strip_one_trailing_newline("hi\n"), "hi");
        assert_eq!(strip_one_trailing_newline("hi\r\n"), "hi");
        assert_eq!(strip_one_trailing_newline("hi\n\n"), "hi\n");
        assert_eq!(strip_one_trailing_newline("hi\r\n\r\n"), "hi\r\n");
        assert_eq!(strip_one_trailing_newline("hi\r"), "hi\r");
        assert_eq!(strip_one_trailing_newline("hi"), "hi");
        assert_eq!(strip_one_trailing_newline(""), "");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn runs_a_cmd_hook_and_strips_its_crlf() {
        let dir = tempfile::tempdir().unwrap();
        let hook = dir.path().join("transcription.cmd");
        std::fs::write(&hook, "@echo off\r\necho from cmd\r\n").unwrap();
        assert_eq!(run(&hook, "ignored").await.unwrap(), "from cmd");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn runs_a_ps1_hook_with_utf8_text() {
        let dir = tempfile::tempdir().unwrap();
        let hook = dir.path().join("transcription.ps1");
        std::fs::write(
            &hook,
            "$utf8 = New-Object System.Text.UTF8Encoding $false\r\n\
             $text = (New-Object System.IO.StreamReader ([Console]::OpenStandardInput(), $utf8)).ReadToEnd()\r\n\
             $bytes = $utf8.GetBytes($text.ToUpper() + \"`r`n\")\r\n\
             [Console]::OpenStandardOutput().Write($bytes, 0, $bytes.Length)\r\n",
        )
        .unwrap();
        assert_eq!(run(&hook, "café ok").await.unwrap(), "CAFÉ OK");
    }
}
