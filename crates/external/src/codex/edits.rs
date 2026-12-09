use super::{RecordKind, TranscriptLine};
use memchr::memmem;
use serde::Deserialize;
use serde_json::value::RawValue;
use std::{collections::HashMap, path::PathBuf};

pub(crate) fn edited_paths(line: &[u8]) -> Option<Vec<PathBuf>> {
    if !(memmem::find(line, b"\"item_completed\"").is_some()
        && memmem::find(line, b"\"FileChange\"").is_some()
        || memmem::find(line, b"\"patch_apply_end\"").is_some())
    {
        return None;
    }

    #[derive(Deserialize)]
    struct EditEvent<'a> {
        #[serde(rename = "type")]
        kind: EditEventKind,
        #[serde(borrow)]
        item: Option<&'a RawValue>,
        #[serde(default)]
        success: bool,
        #[serde(borrow)]
        changes: Option<&'a RawValue>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum EditEventKind {
        ItemCompleted,
        PatchApplyEnd,
    }

    #[derive(Deserialize)]
    struct Item<'a> {
        #[serde(rename = "type")]
        kind: &'a str,
        status: &'a str,
        #[serde(borrow)]
        changes: &'a RawValue,
    }

    let record: TranscriptLine<'_> = serde_json::from_slice(line).ok()?;
    if !matches!(record.kind, RecordKind::EventMsg) {
        return None;
    }
    let event: EditEvent<'_> = serde_json::from_str(record.payload?.get()).ok()?;
    let changes = match event.kind {
        EditEventKind::ItemCompleted => {
            let item: Item<'_> = serde_json::from_str(event.item?.get()).ok()?;
            if item.kind != "FileChange" || item.status != "completed" {
                return None;
            }
            item.changes
        }
        EditEventKind::PatchApplyEnd if event.success => event.changes?,
        EditEventKind::PatchApplyEnd => return None,
    };
    #[derive(Deserialize)]
    struct Change {
        move_path: Option<PathBuf>,
    }

    let changes: HashMap<PathBuf, Change> = serde_json::from_str(changes.get()).ok()?;
    Some(
        changes
            .into_iter()
            .flat_map(|(path, change)| [Some(path), change.move_path])
            .flatten()
            .filter(|path| path.is_absolute())
            .collect(),
    )
}
