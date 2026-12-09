use super::{Rollout, cwd_update, session_start_cwd};
use crate::conversation::IncrementalLines;
use std::path::{Path, PathBuf};

#[derive(Default)]
pub struct RolloutCwd(IncrementalLines<Option<PathBuf>>);

impl RolloutCwd {
    pub fn read(&mut self, rollout: &Rollout) -> Option<&Path> {
        self.0
            .read(&rollout.path, rollout.version?, |cwd, line, first, _| {
                if let Some(updated) = cwd_update(line) {
                    *cwd = updated;
                    true
                } else {
                    if first {
                        *cwd = session_start_cwd(line);
                    }
                    false
                }
            })?;
        self.0.value()?.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex::tests::{Scratch, THREAD_ID, write_rollout};
    use crate::conversation::FileVersion;
    use serde_json::json;
    use std::{fs, io::Write};

    fn rollout(path: &Path) -> Rollout {
        Rollout {
            path: path.to_owned(),
            version: Some(FileVersion::read(path).unwrap()),
            id: Some(THREAD_ID.into()),
        }
    }

    #[test]
    fn finds_cwd_beyond_a_megabyte_on_first_read_and_on_append() {
        let home = Scratch::new();
        let path = home.0.join("rollout.jsonl");
        let turn = json!({"type": "turn_context", "payload": {"cwd": "/turn"}});
        let output = json!({"type": "response_item", "payload": "x".repeat(1024 * 1024)});
        write_rollout(&path, Path::new("/start"), &[turn, output.clone()]);
        let mut tracker = RolloutCwd::default();
        assert_eq!(tracker.read(&rollout(&path)), Some(Path::new("/turn")));

        let settings = json!({"type": "event_msg", "payload": {
            "type": "thread_settings_applied", "thread_settings": {"cwd": "/settings"}
        }});
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file, "{settings}\n{output}").unwrap();
        assert_eq!(tracker.read(&rollout(&path)), Some(Path::new("/settings")));
    }

    #[test]
    fn uses_session_meta_when_there_is_no_cwd_update() {
        let home = Scratch::new();
        let path = home.0.join("rollout.jsonl");
        write_rollout(&path, Path::new("/start"), &[]);
        let mut tracker = RolloutCwd::default();
        assert_eq!(tracker.read(&rollout(&path)), Some(Path::new("/start")));
    }

    #[test]
    fn rescans_after_replacement_or_truncation() {
        let home = Scratch::new();
        let path = home.0.join("rollout.jsonl");
        let replacement = home.0.join("replacement.jsonl");
        let old_turn = json!({"type": "turn_context", "payload": {"cwd": "/old"}});
        let new_turn = json!({"type": "turn_context", "payload": {"cwd": "/new"}});
        write_rollout(&path, Path::new("/start"), &[old_turn]);
        let mut tracker = RolloutCwd::default();
        assert_eq!(tracker.read(&rollout(&path)), Some(Path::new("/old")));

        write_rollout(&replacement, Path::new("/start"), &[new_turn]);
        fs::rename(replacement, &path).unwrap();
        assert_eq!(tracker.read(&rollout(&path)), Some(Path::new("/new")));

        write_rollout(&path, Path::new("/start"), &[]);
        assert_eq!(tracker.read(&rollout(&path)), Some(Path::new("/start")));
    }

    #[test]
    fn waits_for_the_newline_before_applying_an_appended_record() {
        let home = Scratch::new();
        let path = home.0.join("rollout.jsonl");
        write_rollout(&path, Path::new("/start"), &[]);
        let mut tracker = RolloutCwd::default();
        assert_eq!(tracker.read(&rollout(&path)), Some(Path::new("/start")));

        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        write!(
            file,
            "{}",
            json!({"type": "turn_context", "payload": {"cwd": "/turn"}})
        )
        .unwrap();
        assert_eq!(tracker.read(&rollout(&path)), Some(Path::new("/start")));
        assert_eq!(tracker.read(&rollout(&path)), Some(Path::new("/start")));
        writeln!(file).unwrap();
        assert_eq!(tracker.read(&rollout(&path)), Some(Path::new("/turn")));
    }
}
