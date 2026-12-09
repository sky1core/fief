use super::{ConversationFile, FileVersion, IncrementalLines};
use crate::{claude, codex};
use memchr::memmem;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

#[derive(Default)]
pub struct ConversationPlaceReader(IncrementalLines<Place>);

#[derive(Clone, Default, PartialEq, Eq)]
struct Place {
    cwd: Option<Option<PathBuf>>,
    edited_worktrees: Vec<PathBuf>,
}

impl ConversationPlaceReader {
    pub fn read(
        &mut self,
        file: &ConversationFile,
        version: FileVersion,
        mut worktree_for_edit: impl FnMut(&Path) -> Option<PathBuf>,
    ) -> Option<bool> {
        self.0
            .read(file.path(), version, |place, line, first, backwards| {
                let want_cwd = !backwards || place.cwd.is_none();
                let want_edit = !backwards || place.edited_worktrees.is_empty();
                let (cwd, edited) = match file {
                    ConversationFile::Claude(_) => {
                        let has_cwd = want_cwd && memmem::find(line, b"\"cwd\"").is_some();
                        let has_edit = want_edit
                            && memmem::find(line, b"\"toolUseResult\"").is_some()
                            && (memmem::find(line, b"\"filePath\"").is_some()
                                || memmem::find(line, b"\"notebook_path\"").is_some());
                        if !(has_cwd || has_edit) {
                            return false;
                        }
                        let Ok(record) = serde_json::from_slice::<claude::PlaceRecord<'_>>(line)
                        else {
                            return false;
                        };
                        let edited = has_edit
                            .then(|| worktree_for_edit(&record.edited_path()?))
                            .flatten()
                            .into_iter()
                            .collect();
                        let cwd = record
                            .cwd
                            .filter(|cwd| has_cwd && cwd.is_absolute())
                            .map(Some);
                        (cwd, edited)
                    }
                    ConversationFile::Codex { .. } => {
                        let cwd = if want_cwd {
                            codex::cwd_update(line)
                                .or_else(|| first.then(|| codex::session_start_cwd(line)))
                        } else {
                            None
                        };
                        let edited = if want_edit {
                            codex::edited_paths(line)
                                .into_iter()
                                .flatten()
                                .filter_map(|path| worktree_for_edit(&path))
                                .collect::<BTreeSet<_>>()
                                .into_iter()
                                .collect()
                        } else {
                            Vec::new()
                        };
                        (cwd, edited)
                    }
                };
                if let Some(cwd) = cwd {
                    place.cwd = Some(cwd);
                }
                if !edited.is_empty() {
                    place.edited_worktrees = edited;
                }
                place.cwd.is_some() && !place.edited_worktrees.is_empty()
            })
    }

    pub fn paths(&self) -> Option<(&Path, &[PathBuf])> {
        let place = self.0.value()?;
        Some((place.cwd.as_ref()?.as_deref()?, &place.edited_worktrees))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Write};
    use tempfile::NamedTempFile;

    fn read_paths(
        reader: &mut ConversationPlaceReader,
        file: &ConversationFile,
    ) -> (PathBuf, Option<PathBuf>) {
        let (cwd, edits) = read_all_paths(reader, file);
        assert!(edits.len() <= 1);
        (cwd, edits.into_iter().next())
    }

    fn read_all_paths(
        reader: &mut ConversationPlaceReader,
        file: &ConversationFile,
    ) -> (PathBuf, Vec<PathBuf>) {
        reader
            .read(file, FileVersion::read(file.path()).unwrap(), |path| {
                Some(path.to_owned())
            })
            .unwrap();
        let (cwd, edits) = reader.paths().unwrap();
        (cwd.to_owned(), edits.to_vec())
    }

    #[test]
    fn claude_uses_latest_cwd_and_only_successful_edits() {
        let mut input = NamedTempFile::new().unwrap();
        let file = ConversationFile::Claude(input.path().to_owned());
        let mut reader = ConversationPlaceReader::default();
        for line in [
            r#"{"cwd":"/start","toolUseResult":{"filePath":"/repo/written.rs","type":"create"}}"#,
            r#"{"cwd":"/latest","toolUseResult":"Edit failed"}"#,
            r#"{"toolUseResult":{"filePath":"/other/failed.rs"},"message":{"content":[{"type":"tool_result","is_error":true}]}}"#,
        ] {
            writeln!(input, "{line}").unwrap();
        }
        assert_eq!(
            read_paths(&mut reader, &file),
            ("/latest".into(), Some("/repo/written.rs".into()))
        );

        writeln!(
            input,
            r#"{{"cwd":"/src","toolUseResult":{{"filePath":"edited.rs"}}}}"#
        )
        .unwrap();
        assert_eq!(
            read_paths(&mut reader, &file),
            ("/src".into(), Some("/src/edited.rs".into()))
        );

        writeln!(
            input,
            r#"{{"toolUseResult":{{"notebook_path":"/repo/demo.ipynb","error":""}}}}"#
        )
        .unwrap();
        assert_eq!(
            read_paths(&mut reader, &file),
            ("/src".into(), Some("/repo/demo.ipynb".into()))
        );
    }

    #[test]
    fn codex_uses_completed_edits_including_moves_and_legacy_patches() {
        let mut input = NamedTempFile::new().unwrap();
        let file = ConversationFile::Codex {
            path: input.path().to_owned(),
            thread_id: None,
        };
        let mut reader = ConversationPlaceReader::default();
        for line in [
            r#"{"type":"session_meta","payload":{"id":"test","cwd":"/start","originator":"codex_cli_rs"}}"#,
            r#"{"type":"event_msg","payload":{"type":"patch_apply_end","success":true,"changes":{"/repo/legacy.rs":{"type":"add"}}}}"#,
            r#"{"type":"event_msg","payload":{"type":"patch_apply_end","success":false,"changes":{"/wrong/failed.rs":{"type":"add"}}}}"#,
        ] {
            writeln!(input, "{line}").unwrap();
        }
        assert_eq!(
            read_paths(&mut reader, &file),
            ("/start".into(), Some("/repo/legacy.rs".into()))
        );
        for line in [
            r#"{"type":"turn_context","payload":{"cwd":"/turn"}}"#,
            r#"{"type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":{"cwd":"/settings"}}}"#,
            r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"FileChange","status":"completed","changes":{"/repo/old.rs":{"type":"update","move_path":"/moved/new.rs"}}}}}"#,
            r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"FileChange","status":"failed","changes":{"/wrong/failed.rs":{"type":"add"}}}}}"#,
            r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"CommandExecution","status":"completed","command":"cd /elsewhere && git status"}}}"#,
        ] {
            writeln!(input, "{line}").unwrap();
        }
        assert_eq!(
            read_all_paths(&mut reader, &file),
            (
                "/settings".into(),
                vec!["/moved/new.rs".into(), "/repo/old.rs".into()]
            )
        );
        writeln!(
            input,
            r#"{{"type":"event_msg","payload":{{"type":"item_completed","item":{{"type":"FileChange","status":"completed","changes":{{"/b/one.rs":{{"type":"update"}},"/a/two.rs":{{"type":"update"}}}}}}}}}}"#
        )
        .unwrap();
        assert_eq!(
            read_all_paths(&mut reader, &file),
            (
                "/settings".into(),
                vec!["/a/two.rs".into(), "/b/one.rs".into()]
            )
        );
    }

    #[test]
    fn scans_past_a_megabyte_waits_for_complete_lines_and_rescans_a_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let file = ConversationFile::Claude(path.clone());
        let mut reader = ConversationPlaceReader::default();
        let mut input = fs::File::create(&path).unwrap();
        writeln!(
            input,
            r#"{{"cwd":"/old","toolUseResult":{{"filePath":"/repo/written.rs"}}}}"#
        )
        .unwrap();
        writeln!(
            input,
            r#"{{"type":"output","text":"{}"}}"#,
            "x".repeat(1024 * 1024)
        )
        .unwrap();
        assert_eq!(
            read_paths(&mut reader, &file),
            ("/old".into(), Some("/repo/written.rs".into()))
        );

        write!(
            input,
            r#"{{"cwd":"/new","toolUseResult":{{"filePath":"/repo/edited.rs"}}}}"#
        )
        .unwrap();
        assert_eq!(
            read_paths(&mut reader, &file),
            ("/old".into(), Some("/repo/written.rs".into()))
        );
        writeln!(input).unwrap();
        assert_eq!(
            read_paths(&mut reader, &file),
            ("/new".into(), Some("/repo/edited.rs".into()))
        );

        let replacement = dir.path().join("replacement.jsonl");
        fs::write(&replacement, "{\"cwd\":\"/replacement\"}\n").unwrap();
        fs::rename(replacement, path).unwrap();
        assert_eq!(
            read_paths(&mut reader, &file),
            ("/replacement".into(), None)
        );
    }
}
