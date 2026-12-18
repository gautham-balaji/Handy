//! handy-voice: the optional voice-rules file, `<app data dir>/voice-rules.json`.
//!
//! It overrides the engine's send words, stop phrases and replacements (see
//! docs/RULES-FILE.md in handy-voice). A missing file means the defaults. The
//! file is read again only when its modification time or size changes, so an
//! utterance costs one metadata call. An unreadable or invalid file logs one
//! warning (the error, never the file's contents) and uses the defaults until
//! the file changes.

use log::{debug, warn};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use tauri::AppHandle;
use voice_rules::Config;

pub(crate) const FILE_NAME: &str = "voice-rules.json";

/// What identifies one version of the file; `None` when it is missing.
type Stamp = Option<(SystemTime, u64)>;

struct Cached {
    path: PathBuf,
    stamp: Stamp,
    config: Arc<Config>,
}

/// The last rules file read, by path and stamp.
pub(crate) struct RulesFileCache {
    cached: Mutex<Option<Cached>>,
}

static CACHE: RulesFileCache = RulesFileCache::new();

/// The voice-rules configuration for this utterance: the rules file in the
/// (portable-aware) app data dir, or the defaults.
pub(crate) fn config(app: &AppHandle) -> Arc<Config> {
    match crate::portable::app_data_dir(app) {
        Ok(dir) => CACHE.get(&dir.join(FILE_NAME)),
        Err(_) => Arc::new(Config::default()),
    }
}

/// The diagnostics line for an utterance whose "send"-like ending did not
/// send: a reason code only, never transcript text.
fn send_miss_line(out: &voice_rules::Output) -> Option<String> {
    out.send_miss
        .map(|miss| format!("send_candidate_rejected reason={}", miss.code()))
}

/// Logs `send_miss_line` at debug level, if there is one.
pub(crate) fn log_send_miss(out: &voice_rules::Output) {
    if let Some(line) = send_miss_line(out) {
        debug!("{line}");
    }
}

fn stamp(path: &Path) -> Stamp {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// Reads and parses the file. The second value is the warning to log, if
/// any: the error's text only.
fn load(path: &Path) -> (Config, Option<String>) {
    match std::fs::read_to_string(path) {
        Ok(text) => match Config::from_json(&text) {
            Ok(config) => (config, None),
            Err(e) => (
                Config::default(),
                Some(format!("Voice rules file is invalid, using defaults: {e}")),
            ),
        },
        Err(e) if e.kind() == ErrorKind::NotFound => (Config::default(), None),
        Err(e) => (
            Config::default(),
            Some(format!(
                "Voice rules file can't be read, using defaults: {e}"
            )),
        ),
    }
}

impl RulesFileCache {
    pub(crate) const fn new() -> Self {
        Self {
            cached: Mutex::new(None),
        }
    }

    pub(crate) fn get(&self, path: &Path) -> Arc<Config> {
        let stamp = stamp(path);
        let mut cached = self.cached.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = cached.as_ref() {
            if c.path == path && c.stamp == stamp {
                return Arc::clone(&c.config);
            }
        }
        let (config, warning) = load(path);
        if let Some(warning) = warning {
            warn!("{warning}");
        }
        let config = Arc::new(config);
        *cached = Some(Cached {
            path: path.to_path_buf(),
            stamp,
            config: Arc::clone(&config),
        });
        config
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::time::Duration;

    fn write(path: &Path, text: &str, modified: SystemTime) {
        fs::write(path, text).unwrap();
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }

    #[test]
    fn send_miss_line_has_a_reason_code_and_no_text() {
        let line = |text: &str| send_miss_line(&voice_rules::process(text, &Config::default()));
        assert_eq!(
            line("I need to send my secret."),
            None,
            "the last word is not send-like"
        );
        assert_eq!(
            line("Tell my secret to send."),
            Some("send_candidate_rejected reason=prev_blocked".to_string())
        );
        assert_eq!(
            line("My secret keeps sending."),
            Some("send_candidate_rejected reason=not_alone".to_string())
        );
        assert_eq!(line("Sounds good send"), None);
    }

    #[test]
    fn missing_file_means_defaults_without_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        assert_eq!(load(&path), (Config::default(), None));
        assert_eq!(*RulesFileCache::new().get(&path), Config::default());
    }

    #[test]
    fn valid_file_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        fs::write(
            &path,
            r#"{"send_relaxed": false, "stop_phrases": ["end session"]}"#,
        )
        .unwrap();
        let config = RulesFileCache::new().get(&path);
        assert!(!config.send_relaxed);
        assert_eq!(config.stop_listening, vec!["end session".to_string()]);
        assert_eq!(config.send_phrases, Config::default().send_phrases);
    }

    #[test]
    fn invalid_file_means_defaults_and_one_warning_without_its_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        fs::write(&path, r#"{"send_phrases": ["my private phrase""#).unwrap();
        let (config, warning) = load(&path);
        assert_eq!(config, Config::default());
        let warning = warning.expect("a warning");
        assert!(warning.contains("invalid"), "{warning}");
        assert!(!warning.contains("private"), "{warning}");

        let wrong_type = dir.path().join("wrong.json");
        fs::write(&wrong_type, r#"{"send_relaxed": "my private value"}"#).unwrap();
        let warning = load(&wrong_type).1.expect("a warning");
        assert!(!warning.contains("private"), "{warning}");
    }

    #[test]
    fn file_is_read_again_only_when_it_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let t0 = SystemTime::now() - Duration::from_secs(60);
        write(&path, r#"{"send_relaxed": false}"#, t0);
        let cache = RulesFileCache::new();
        assert!(!cache.get(&path).send_relaxed);

        // Same size and time: the cached config, without reading the file.
        write(&path, r#"{"send_relaxed": true }"#, t0);
        assert!(!cache.get(&path).send_relaxed);

        // A new modification time: read again.
        write(
            &path,
            r#"{"send_relaxed": true }"#,
            t0 + Duration::from_secs(5),
        );
        assert!(cache.get(&path).send_relaxed);

        // Deleted: back to the defaults.
        write(
            &path,
            r#"{"send_phrases": []}"#,
            t0 + Duration::from_secs(10),
        );
        assert!(cache.get(&path).send_phrases.is_empty());
        fs::remove_file(&path).unwrap();
        assert_eq!(*cache.get(&path), Config::default());
    }

    #[test]
    fn another_path_is_read_on_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.json");
        let b = dir.path().join("b.json");
        let t0 = SystemTime::now() - Duration::from_secs(60);
        write(&a, r#"{"send_relaxed": false}"#, t0);
        write(&b, r#"{"send_relaxed": true }"#, t0);
        let cache = RulesFileCache::new();
        assert!(!cache.get(&a).send_relaxed);
        assert!(cache.get(&b).send_relaxed);
    }
}
