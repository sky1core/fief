use super::TitleThreadId;
use crate::conversation;
use serde::Deserialize;
use std::{
    collections::HashMap,
    fs::{self, Metadata},
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    time::SystemTime,
};

const ACTION_REQUIRED: [&str; 2] = ["[ ! ] Action Required | ", "[ . ] Action Required | "];
const ACTIVITY_MARKERS: &str = "●⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏";
const MAX_TITLE_CHARS: usize = 240;
const TRUNCATION_MARKER: &str = "...";

#[derive(Clone, Copy)]
pub struct DefaultTitle<'a>(&'a str);

impl<'a> DefaultTitle<'a> {
    pub fn parse(title: &'a str) -> Option<Self> {
        if title.chars().nth(MAX_TITLE_CHARS - 1).is_some() {
            return None;
        }
        let title = Self(title);
        title.splits().next()?;
        Some(title)
    }

    pub fn splits(self) -> impl Iterator<Item = (&'a str, &'a str)> {
        bodies(self.0).flat_map(name_and_project)
    }
}

fn bodies(title: &str) -> impl Iterator<Item = &str> {
    let after_activity = std::iter::successors(Some(title), |text| {
        let marker = text.chars().next()?;
        ACTIVITY_MARKERS
            .contains(marker)
            .then(|| text[marker.len_utf8()..].strip_prefix(' '))
            .flatten()
    });
    after_activity.flat_map(|body| {
        let after_prefix = ACTION_REQUIRED
            .iter()
            .find_map(|prefix| body.strip_prefix(prefix));
        std::iter::once(body).chain(after_prefix)
    })
}

fn name_and_project(body: &str) -> impl Iterator<Item = (&str, &str)> {
    body.match_indices('|').filter_map(move |(at, _)| {
        let name = match at {
            0 => "",
            _ => body[..at].strip_suffix(' ')?,
        };
        let project = match &body[at + 1..] {
            "" => "",
            rest => rest
                .strip_prefix(' ')
                .filter(|project| !project.is_empty())?,
        };
        Some((name, project))
    })
}

pub fn may_show_project(cwd: &Path, project: &str) -> bool {
    cwd.ancestors().filter_map(Path::file_name).any(|name| {
        let label = sanitize_label(&name.to_string_lossy());
        label == project
            || truncated_prefix(project).is_some_and(|prefix| label.starts_with(prefix))
    })
}

fn truncated_prefix(shown: &str) -> Option<&str> {
    shown.strip_suffix(TRUNCATION_MARKER).map(str::trim_end)
}

fn sanitize_label(text: &str) -> String {
    let mut label = String::new();
    let mut space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            space = !label.is_empty();
            continue;
        }
        let cloud_selector = ch == '\u{FE0F}' && !space && label.ends_with('☁');
        if !cloud_selector
            && (ch.is_control()
                || matches!(ch,
                '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{180E}' | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FE00}'..='\u{FE0F}'
                | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}' | '\u{1BCA0}'..='\u{1BCA3}'
                | '\u{E0100}'..='\u{E01EF}'))
        {
            continue;
        }
        if space {
            label.push(' ');
            space = false;
        }
        label.push(ch);
    }
    label
}

pub fn session_index_path(home: &Path) -> PathBuf {
    home.join("session_index.jsonl")
}

#[derive(Debug, Default, PartialEq)]
pub struct ThreadLabels(HashMap<String, Vec<String>>);

impl ThreadLabels {
    pub fn ids_for<'a>(&'a self, shown: &'a str) -> impl Iterator<Item = &'a String> {
        let exact = self.0.get(shown).into_iter().flatten();
        let truncated = truncated_prefix(shown).into_iter().flat_map(move |prefix| {
            self.0
                .iter()
                .filter(move |(label, _)| label.starts_with(prefix))
                .flat_map(|(_, ids)| ids)
        });
        exact.chain(truncated)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SessionIndexVersion {
    length: u64,
    modified: SystemTime,
}

impl SessionIndexVersion {
    pub fn read(path: &Path) -> Option<Self> {
        Self::from_metadata(&fs::metadata(path).ok()?)
    }

    fn from_metadata(metadata: &Metadata) -> Option<Self> {
        metadata.is_file().then_some(Self {
            length: metadata.len(),
            modified: metadata.modified().ok()?,
        })
    }

    pub fn thread_labels(self, path: &Path) -> Option<ThreadLabels> {
        let file = conversation::open(path)?;
        if Self::from_metadata(&file.metadata().ok()?)? != self {
            return None;
        }
        let labels = read_thread_labels((&file).take(self.length))?;
        (Self::from_metadata(&file.metadata().ok()?)? == self).then_some(labels)
    }
}

fn read_thread_labels(reader: impl Read) -> Option<ThreadLabels> {
    #[derive(Deserialize)]
    struct Entry {
        id: String,
        thread_name: String,
        #[serde(rename = "updated_at")]
        _updated_at: String,
    }

    let mut labels_by_id = HashMap::new();
    let mut input = BufReader::new(reader);
    let mut line = Vec::new();
    while input.read_until(b'\n', &mut line).ok()? != 0 {
        if let Ok(entry) = serde_json::from_slice::<Entry>(&line)
            && TitleThreadId::full(&entry.id).is_some()
        {
            if entry.thread_name.trim().is_empty() {
                labels_by_id.remove(&entry.id);
            } else {
                labels_by_id.insert(entry.id, sanitize_label(&entry.thread_name));
            }
        }
        line.clear();
    }
    let mut ids_by_label = HashMap::<_, Vec<_>>::new();
    for (id, label) in labels_by_id {
        ids_by_label.entry(label).or_default().push(id);
    }
    Some(ThreadLabels(ids_by_label))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex::tests::{Scratch, THREAD_ID};

    #[test]
    fn labels_keep_whole_names_in_the_form_codex_shows() {
        assert_eq!(
            sanitize_label("  한글\t \u{202E}\x1b\u{200D}이름\n"),
            "한글 이름"
        );
        assert_eq!(sanitize_label("\u{200B}\x07"), "");
        assert_eq!(sanitize_label("☁\u{FE0F} 이름"), "☁\u{FE0F} 이름");
        assert_eq!(sanitize_label("☁ \u{FE0F}이름\u{FE0F}"), "☁ 이름");
    }

    #[test]
    fn a_cut_name_counts_every_thread_it_can_start() {
        let labels = ThreadLabels(HashMap::from([
            ("긴 이름 하나".to_owned(), vec!["a".to_owned()]),
            ("긴 이름 둘".to_owned(), vec!["b".to_owned()]),
            ("긴 이름...".to_owned(), vec!["c".to_owned()]),
            ("짧은".to_owned(), vec!["d".to_owned()]),
        ]));
        let ids = |shown| {
            let mut ids: Vec<_> = labels.ids_for(shown).cloned().collect();
            ids.sort();
            ids
        };
        assert_eq!(ids("긴 이름 하나"), ["a"]);
        assert_eq!(ids("긴 이름 ..."), ["a", "b", "c"]);
        assert_eq!(ids("긴 이름..."), ["a", "b", "c", "c"]);
        assert_eq!(ids("긴 이름 하..."), ["a"]);
        assert_eq!(ids("짧은"), ["d"]);
        assert!(ids("짧").is_empty());

        let cwd = Path::new("/work/긴 프로젝트 이름/sub");
        assert!(may_show_project(cwd, "긴 프로젝트 이름"));
        assert!(may_show_project(cwd, "긴 프로젝트 ..."));
        assert!(!may_show_project(cwd, "긴 프로젝트"));
        assert!(!may_show_project(cwd, "다른 ..."));
    }

    #[test]
    fn default_titles_list_every_reading_codex_can_produce() {
        let readings = |title| {
            DefaultTitle::parse(title)
                .map(|title| title.splits().collect::<Vec<_>>())
                .unwrap_or_default()
        };
        for title in [
            "Reply OK | proj",
            "⠼ Reply OK | proj",
            "● Reply OK | proj",
            "● ⠋ Reply OK | proj",
            "[ ! ] Action Required | Reply OK | proj",
            "● [ . ] Action Required | Reply OK | proj",
        ] {
            assert!(readings(title).contains(&("Reply OK", "proj")), "{title}");
        }
        assert_eq!(
            readings("● ⠋ Reply OK | proj"),
            [
                ("● ⠋ Reply OK", "proj"),
                ("⠋ Reply OK", "proj"),
                ("Reply OK", "proj")
            ],
        );
        assert_eq!(
            readings("[ ! ] Action Required | Task | proj"),
            [
                ("[ ! ] Action Required", "Task | proj"),
                ("[ ! ] Action Required | Task", "proj"),
                ("Task", "proj")
            ],
        );
        assert_eq!(
            readings("Bug | Reply OK | proj"),
            [("Bug", "Reply OK | proj"), ("Bug | Reply OK", "proj")],
        );
        assert_eq!(
            readings("[ ! ] Action Required | proj"),
            [("[ ! ] Action Required", "proj")],
        );
        assert_eq!(
            readings("Task | | proj"),
            [("Task", "| proj"), ("Task |", "proj")],
        );
        assert_eq!(readings("⠋ | proj"), [("⠋", "proj"), ("", "proj")]);
        assert_eq!(
            readings("Task | proj |"),
            [("Task", "proj |"), ("Task | proj", "")]
        );
        assert_eq!(readings("|"), [("", "")]);
        assert!(DefaultTitle::parse("| ").is_none());
        assert!(DefaultTitle::parse("proj").is_none());
        assert!(DefaultTitle::parse("Reply OK | ").is_none());
        let longest = format!("{} | proj", "a".repeat(MAX_TITLE_CHARS - 8));
        assert_eq!(readings(&longest).len(), 1);
        assert!(DefaultTitle::parse(&format!("a{longest}")).is_none());
    }

    #[test]
    fn latest_valid_index_entry_per_id_wins_in_file_order() {
        let home = Scratch::new();
        let path = session_index_path(&home.0);
        let unnamed = "019abcde-f012-7abc-8def-0123456789ac";
        let bare_prefix = "019abcde-f012-7abc-8def-0123456789ad";
        let contents = format!(
            "{{\"id\":\"{THREAD_ID}\",\"thread_name\":\"old\",\"updated_at\":\"2026-10-01\"}}\n\
             {{\"id\":\"{unnamed}\",\"thread_name\":\"old\",\"updated_at\":\"2026-10-01\"}}\n\
             {{\"id\":\"{THREAD_ID}\",\"thread_name\":\" 새\\t 제목 \",\"updated_at\":\"2026-09-01\"}}\n\
             {{\"id\":\"{unnamed}\",\"thread_name\":\"\\u200b\",\"updated_at\":\"2026-09-01\"}}\n\
             {{\"id\":\"{bare_prefix}\",\"thread_name\":\"old\",\"updated_at\":\"2026-10-01\"}}\n\
             {{\"id\":\"{bare_prefix}\",\"thread_name\":\"[ ! ] Action Required\",\"updated_at\":\"2026-10-02\"}}\n\
             {{\"id\":\"{THREAD_ID}\",\"thread_name\":\"invalid\"}}\n"
        );
        let mut contents = contents.into_bytes();
        contents.extend_from_slice(b"\xff\n{\"id\":");
        fs::write(&path, contents).unwrap();
        let labels = SessionIndexVersion::read(&path)
            .unwrap()
            .thread_labels(&path)
            .unwrap();
        assert_eq!(
            labels.0,
            HashMap::from([
                ("새 제목".to_owned(), vec![THREAD_ID.to_owned()]),
                (
                    "[ ! ] Action Required".to_owned(),
                    vec![bare_prefix.to_owned()]
                ),
                (String::new(), vec![unnamed.to_owned()]),
            ])
        );
    }
}
