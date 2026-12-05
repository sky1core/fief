use base64::{
    Engine, alphabet,
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
};
use fief_core::protocol::{BlockKind, ProgramState, ProgramStatus, SessionInfo};
use fief_external::notifications::Notification;
const MAX_RECORDS: usize = 64;
const NOTIFICATION_TITLE_LIMIT: usize = 80;
const NOTIFICATION_MESSAGE_LIMIT: usize = 240;
pub(super) const REPORT_PREFIX: &[u8] = b"7501;";

const BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

fn parse_pair(pair: &[u8]) -> Option<(&[u8], &str)> {
    let split = pair.iter().position(|&byte| byte == b'=')?;
    let (key, value) = (&pair[..split], &pair[split + 1..]);
    if key.is_empty() || key.len() > 16 || !key.iter().all(u8::is_ascii_lowercase) {
        return None;
    }
    if !value
        .iter()
        .all(|&byte| byte.is_ascii_alphanumeric() || b"_.,+/=-".contains(&byte))
    {
        return None;
    }
    Some((key, std::str::from_utf8(value).ok()?))
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Record {
    id: Vec<String>,
    state: ProgramState,
    kind: Option<BlockKind>,
    progress: Option<u8>,
    app: Option<String>,
    title: Option<String>,
    message: Option<String>,
    seen: bool,
    group: Option<i32>,
}

#[derive(Debug, PartialEq)]
pub(super) enum Report {
    Clear { id: Vec<String> },
    Set(Record),
}

impl Report {
    pub(super) fn needs_foreground_group(&self) -> bool {
        matches!(self, Self::Set(record) if is_active(record))
    }
}

pub(super) fn parse_report(body: &[u8]) -> Option<Report> {
    let mut fields: Vec<(&[u8], &str)> = Vec::new();
    for pair in body.split(|&byte| byte == b':') {
        let Some((key, value)) = parse_pair(pair) else {
            continue;
        };
        fields.retain(|(existing, _)| *existing != key);
        fields.push((key, value));
    }
    let field = |name: &str| {
        fields
            .iter()
            .find(|(key, _)| *key == name.as_bytes())
            .map(|(_, value)| *value)
    };

    let state = match field("state")? {
        "idle" => Some(ProgramState::Idle),
        "working" => Some(ProgramState::Working),
        "done" => Some(ProgramState::Done),
        "blocked" => Some(ProgramState::Blocked),
        "error" => Some(ProgramState::Error),
        "clear" => None,
        _ => return None,
    };
    let id = match field("id") {
        Some(value) => parse_id(value)?,
        None => Vec::new(),
    };
    let title = match field("title") {
        Some(value) => Some(decode_text(value, 256, 192)?),
        None => None,
    };
    let message = match field("msg") {
        Some(value) => Some(decode_text(value, 2732, 2048)?),
        None => None,
    };
    let Some(state) = state else {
        return Some(Report::Clear { id });
    };
    let kind = match (state, field("kind")) {
        (ProgramState::Blocked, Some("permission")) => Some(BlockKind::Permission),
        (ProgramState::Blocked, Some("question")) => Some(BlockKind::Question),
        (ProgramState::Blocked, Some("auth")) => Some(BlockKind::Auth),
        _ => None,
    };
    let progress = field("progress")
        .filter(|_| matches!(state, ProgramState::Working | ProgramState::Blocked))
        .filter(|value| {
            (1..=3).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_digit())
        })
        .and_then(|value| value.parse::<u8>().ok())
        .filter(|progress| *progress <= 100);
    let app = field("app")
        .filter(|value| is_name(value))
        .map(str::to_owned);
    Some(Report::Set(Record {
        id,
        state,
        kind,
        progress,
        app,
        title,
        message,
        seen: false,
        group: None,
    }))
}

fn is_name(value: &str) -> bool {
    (1..=32).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.+-".contains(&byte))
}

fn parse_id(value: &str) -> Option<Vec<String>> {
    if value.len() > 128 {
        return None;
    }
    let segments: Vec<String> = value.split('/').map(str::to_owned).collect();
    (segments.len() <= 8 && segments.iter().all(|segment| is_name(segment))).then_some(segments)
}

fn decode_text(value: &str, max_encoded: usize, max_decoded: usize) -> Option<String> {
    if value.len() > max_encoded {
        return None;
    }
    let bytes = BASE64.decode(value).ok()?;
    if bytes.len() > max_decoded {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    let control = |c: char| c < ' ' || ('\u{7f}'..='\u{9f}').contains(&c);
    (!text.chars().any(control)).then_some(text)
}

fn limit_notification_text(mut text: String, limit: usize) -> String {
    let mut indices = text.char_indices();
    if let Some((end, _)) = indices.nth(limit - 1)
        && indices.next().is_some()
    {
        text.truncate(end);
        text.push('…');
    }
    text
}

/// Records in the order they were last updated (oldest first).
#[derive(Default)]
pub(super) struct Statuses {
    records: Vec<Record>,
    pub(super) command_result: Option<ProgramStatus>,
    attention: Option<ProgramStatus>,
}

impl Statuses {
    pub(super) fn apply(&mut self, report: Report, group: Option<i32>) -> bool {
        match report {
            Report::Clear { id } => {
                let before = self.records.len();
                self.records.retain(|record| !record.id.starts_with(&id));
                self.records.len() != before
            }
            Report::Set(mut record) => {
                let cleared_attention =
                    record.state == ProgramState::Blocked && self.attention.take().is_some();
                record.group = group;
                if self.records.last() == Some(&record) {
                    return cleared_attention;
                }
                self.records.retain(|existing| existing.id != record.id);
                self.records.push(record);
                if self.records.len() > MAX_RECORDS {
                    self.records.remove(0);
                }
                true
            }
        }
    }

    pub(super) fn clear(&mut self) {
        self.records.clear();
        self.command_result = None;
        self.attention = None;
    }

    pub(super) fn record_bell(&mut self) -> bool {
        self.attention.is_none()
            && self.record_notification(Notification {
                title: None,
                message: None,
            })
    }

    pub(super) fn record_notification(&mut self, notification: Notification) -> bool {
        if self
            .records
            .iter()
            .any(|record| record.state == ProgramState::Blocked)
        {
            return false;
        }
        let attention = ProgramStatus {
            state: ProgramState::Attention,
            kind: None,
            app: None,
            title: notification
                .title
                .map(|title| limit_notification_text(title, NOTIFICATION_TITLE_LIMIT)),
            message: notification
                .message
                .map(|message| limit_notification_text(message, NOTIFICATION_MESSAGE_LIMIT)),
            progress: None,
            seen: false,
        };
        if self.attention.as_ref() == Some(&attention) {
            return false;
        }
        self.attention = Some(attention);
        true
    }

    pub(super) fn has_active(&self) -> bool {
        self.records.iter().any(is_active)
    }

    pub(super) fn has_working(&self) -> bool {
        self.records
            .iter()
            .any(|record| record.state == ProgramState::Working)
    }

    pub(super) fn store_in(&self, info: &mut SessionInfo) -> bool {
        let status = self.aggregate();
        let working = self.has_working() && info.exit.is_none();
        let changed = info.status != status || info.working != working;
        info.status = status;
        info.working = working;
        changed
    }

    pub(super) fn has_active_group(&self) -> bool {
        self.records
            .iter()
            .any(|record| is_active(record) && record.group.is_some())
    }

    pub(super) fn drop_active(&mut self) {
        self.records.retain(|record| !is_active(record));
    }

    pub(super) fn drop_active_of_ended(&mut self, ended: impl Fn(i32) -> bool) -> bool {
        let before = self.records.len();
        self.records
            .retain(|record| !is_active(record) || !record.group.is_some_and(&ended));
        self.records.len() != before
    }

    pub(super) fn mark_seen(&mut self) {
        self.command_result = None;
        self.attention = None;
        for record in &mut self.records {
            if matches!(record.state, ProgramState::Done | ProgramState::Error) {
                record.seen = true;
            }
        }
    }

    pub(super) fn aggregate(&self) -> Option<ProgramStatus> {
        let record = self
            .records
            .iter()
            .max_by_key(|record| rank(record.state, record.seen));
        let report = if let Some(result) = &self.command_result
            && record.is_none_or(|record| {
                rank(result.state, result.seen) >= rank(record.state, record.seen)
            }) {
            Some(result.clone())
        } else {
            record.map(|record| ProgramStatus {
                state: record.state,
                kind: record.kind,
                app: self.app(record),
                title: record.title.clone(),
                message: record.message.clone(),
                progress: record.progress,
                seen: record.seen,
            })
        };
        if let Some(attention) = &self.attention
            && report.as_ref().is_none_or(|report| {
                report.state == ProgramState::Working
                    || rank(attention.state, attention.seen) >= rank(report.state, report.seen)
            })
        {
            return Some(attention.clone());
        }
        report
    }

    fn app(&self, record: &Record) -> Option<String> {
        if record.app.is_some() {
            return record.app.clone();
        }
        (0..record.id.len()).rev().find_map(|depth| {
            let ancestor = &record.id[..depth];
            self.records
                .iter()
                .find(|other| other.id == ancestor)
                .and_then(|other| other.app.clone())
        })
    }
}

fn is_active(record: &Record) -> bool {
    matches!(record.state, ProgramState::Working | ProgramState::Blocked)
}

fn rank(state: ProgramState, seen: bool) -> u8 {
    match (state, seen) {
        (ProgramState::Blocked, _) => 7,
        (ProgramState::Working, _) => 6,
        (ProgramState::Error, false) => 5,
        (ProgramState::Done, false) => 4,
        (ProgramState::Attention, _) => 3,
        (ProgramState::Error, true) => 2,
        (ProgramState::Done, true) => 1,
        (ProgramState::Idle, _) => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::tests::info;
    use fief_core::protocol::ExitInfo;
    use fief_external::terminal::{Scanner, Sequence};

    fn scan_all(chunks: &[&[u8]]) -> Vec<(usize, usize, Sequence)> {
        let mut scanner = Scanner::new(REPORT_PREFIX);
        let mut result = Vec::new();
        for (chunk_index, chunk) in chunks.iter().enumerate() {
            let mut found = Vec::new();
            scanner.scan(chunk, &mut found, &mut Vec::new());
            result.extend(
                found
                    .into_iter()
                    .map(|(end, sequence)| (chunk_index, end, sequence)),
            );
        }
        result
    }

    fn scan_notification(osc: &[u8]) -> Notification {
        let mut found = scan_all(&[osc]);
        assert_eq!(found.len(), 1);
        let (_, _, Sequence::Notification(notification)) = found.pop().unwrap() else {
            panic!("expected a notification");
        };
        notification
    }

    const MAX_SEQUENCE_BYTES: usize = 4096;

    fn statuses(reports: &[&str]) -> Statuses {
        let mut statuses = Statuses::default();
        for report in reports {
            if let Some(report) = parse_report(report.as_bytes()) {
                statuses.apply(report, None);
            }
        }
        statuses
    }

    fn b64(text: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(text)
    }

    #[test]
    fn scanner_reports_offsets_after_terminators() {
        let bytes = b"ab\x1b]7501;state=working\x1b\\cd\x1b]7501;?\x07\x1b]133;A\x07\x1bc";
        let found = scan_all(&[bytes]);
        let first_end = b"ab\x1b]7501;state=working\x1b\\".len();
        let query_end = first_end + b"cd\x1b]7501;?\x07".len();
        let prompt_end = query_end + b"\x1b]133;A\x07".len();
        assert_eq!(
            found,
            vec![
                (
                    0,
                    first_end,
                    Sequence::ProgramStatus(b"state=working".to_vec())
                ),
                (0, query_end, Sequence::ProgramStatus(b"?".to_vec())),
                (0, prompt_end, Sequence::PromptStart),
                (0, bytes.len(), Sequence::Reset),
            ]
        );
    }

    #[test]
    fn scanner_handles_sequences_split_across_chunks() {
        let bytes = b"x\x1b]7501;state=done\x1b\\y";
        let chunks: Vec<&[u8]> = bytes.chunks(1).collect();
        let found = scan_all(&chunks);
        let terminator_chunk = bytes.len() - 2;
        assert_eq!(
            found,
            vec![(
                terminator_chunk,
                1,
                Sequence::ProgramStatus(b"state=done".to_vec())
            )]
        );
    }

    #[test]
    fn scanner_ignores_unrelated_and_oversized_sequences() {
        assert!(
            scan_all(&[b"\x1b]0;title\x07\x1b]1337;x\x1b\\\x1b]133;B\x07\x1b]133;AB\x07\x1b(c"])
                .is_empty()
        );
        assert_eq!(
            scan_all(&[b"\x1b]133;A;cl=m\x1b\\"]),
            vec![(0, 14, Sequence::PromptStart)]
        );

        let limit_body = "a".repeat(MAX_SEQUENCE_BYTES - 4 - "7501;state=done:x=".len());
        let fitting = format!("\x1b]7501;state=done:x={limit_body}\x1b\\");
        assert_eq!(fitting.len(), MAX_SEQUENCE_BYTES);
        assert_eq!(scan_all(&[fitting.as_bytes()]).len(), 1);
        let oversized = format!("\x1b]7501;state=done:x={limit_body}a\x1b\\");
        assert!(scan_all(&[oversized.as_bytes()]).is_empty());

        assert!(scan_all(&[b"\x1b]7501;state=done\x1bx"]).is_empty());
        assert!(scan_all(&[b"\x1b]7501;state=done\x18\x07"]).is_empty());
        let reset_after_abort = b"\x1b]7501;state=done\x1b\x1bc";
        assert_eq!(
            scan_all(&[reset_after_abort]),
            vec![(0, reset_after_abort.len(), Sequence::Reset)]
        );
    }

    #[test]
    fn reports_set_state_kind_progress_and_text() {
        let report = format!(
            "state=blocked:kind=question:progress=40:app=claude:title={}:msg={}",
            b64("제목"),
            b64("확인 필요")
        );
        let status = statuses(&[&report]).aggregate().unwrap();
        assert_eq!(
            status,
            ProgramStatus {
                state: ProgramState::Blocked,
                kind: Some(BlockKind::Question),
                app: Some("claude".into()),
                title: Some("제목".into()),
                message: Some("확인 필요".into()),
                progress: Some(40),
                seen: false,
            }
        );

        let working = statuses(&["state=working:kind=auth:progress=100"])
            .aggregate()
            .unwrap();
        assert_eq!(
            (working.state, working.kind, working.progress),
            (ProgramState::Working, None, Some(100))
        );
        let done = statuses(&["state=done:progress=50"]).aggregate().unwrap();
        assert_eq!((done.state, done.progress), (ProgramState::Done, None));
        let error = statuses(&["state=error:kind=permission"])
            .aggregate()
            .unwrap();
        assert_eq!((error.state, error.kind), (ProgramState::Error, None));
    }

    #[test]
    fn invalid_optional_values_become_absent() {
        for report in [
            "state=blocked:kind=other:progress=101",
            "state=blocked:progress=-1",
            "state=blocked:progress=1000",
            "state=blocked:progress=",
            "state=blocked:app=",
        ] {
            let status = statuses(&[report]).aggregate().unwrap();
            assert_eq!(
                (status.kind, status.progress, status.app),
                (None, None, None),
                "{report}"
            );
        }
    }

    #[test]
    fn malformed_reports_are_ignored() {
        assert_eq!(parse_report(b"state=attention"), None);
        let long_id = ["a"; 9].join("/");
        let wide_id = format!(
            "{}/{}/{}/{}/b",
            "a".repeat(32),
            "a".repeat(32),
            "a".repeat(32),
            "a".repeat(30)
        );
        let control = b64("a\u{1b}b");
        let c1 = b64("a\u{85}b");
        let long_title = b64(&"a".repeat(193));
        let long_message = b64(&"a".repeat(2049));
        for report in [
            "",
            "id=a",
            "state=sleeping",
            "state=done:id=",
            "state=done:id=a//b",
            "state=done:id=a,b",
            &format!("state=done:id={}", "a".repeat(33)),
            &format!("state=done:id={long_id}"),
            &format!("state=done:id={wide_id}"),
            "state=done:title=a-b_",
            "state=done:title=YQ=x",
            &format!("state=done:title={control}"),
            &format!("state=done:msg={c1}"),
            &format!("state=done:title={long_title}"),
            &format!("state=done:msg={long_message}"),
            &format!("state=done:msg={}", "A".repeat(2733)),
            "state=done:title=/w==",
        ] {
            assert_eq!(parse_report(report.as_bytes()), None, "{report}");
        }
    }

    #[test]
    fn pair_rules_skip_malformed_pairs_and_last_key_wins() {
        let status = statuses(&[
            "Bad=1:state:x y=1:state=working:veryveryverylongkey=1:state=done:title=YQ",
        ])
        .aggregate()
        .unwrap();
        assert_eq!(
            (status.state, status.title.as_deref()),
            (ProgramState::Done, Some("a"))
        );
        assert!(parse_report(b"state=done:title=YWJj").is_some());
        assert!(
            parse_report(format!("state=done:title={}", b64(&"a".repeat(192))).as_bytes())
                .is_some()
        );
        assert!(
            parse_report(format!("state=done:msg={}", b64(&"a".repeat(2048))).as_bytes()).is_some()
        );
    }

    #[test]
    fn each_report_replaces_its_record() {
        let status = statuses(&[
            "state=blocked:kind=auth:app=codex:title=YQ",
            "state=working",
        ])
        .aggregate()
        .unwrap();
        assert_eq!(
            status,
            ProgramStatus {
                state: ProgramState::Working,
                kind: None,
                app: None,
                title: None,
                message: None,
                progress: None,
                seen: false,
            }
        );
    }

    #[test]
    fn hierarchy_priority_clear_and_app_inheritance() {
        let mut records = statuses(&[
            "state=idle:app=codex",
            "state=done:id=task/1",
            "state=working:id=task/2",
        ]);
        let status = records.aggregate().unwrap();
        assert_eq!(
            (status.state, status.app.as_deref()),
            (ProgramState::Working, Some("codex"))
        );

        records.apply(parse_report(b"state=done:id=task:app=sub").unwrap(), None);
        assert_eq!(records.aggregate().unwrap().app.as_deref(), Some("sub"));

        records.apply(parse_report(b"state=blocked:id=other").unwrap(), None);
        assert_eq!(records.aggregate().unwrap().state, ProgramState::Blocked);

        records.apply(parse_report(b"state=clear:id=other").unwrap(), None);
        records.apply(parse_report(b"state=clear:id=task").unwrap(), None);
        assert_eq!(records.aggregate().unwrap().state, ProgramState::Idle);

        records.apply(parse_report(b"state=clear").unwrap(), None);
        assert_eq!(records.aggregate(), None);
    }

    #[test]
    fn unseen_results_outrank_seen_results_and_ties_prefer_recent() {
        let mut records = statuses(&["state=error:id=a", "state=done:id=b"]);
        assert_eq!(records.aggregate().unwrap().state, ProgramState::Error);
        records.mark_seen();
        let status = records.aggregate().unwrap();
        assert_eq!((status.state, status.seen), (ProgramState::Error, true));
        records.apply(parse_report(b"state=done:id=c").unwrap(), None);
        let status = records.aggregate().unwrap();
        assert_eq!((status.state, status.seen), (ProgramState::Done, false));
        records.mark_seen();
        records.apply(parse_report(b"state=error:id=a").unwrap(), None);
        assert!(!records.aggregate().unwrap().seen);

        let ties = statuses(&["state=done:id=a:app=first", "state=done:id=b:app=second"]);
        assert_eq!(ties.aggregate().unwrap().app.as_deref(), Some("second"));
    }

    #[test]
    fn notifications_limit_title_and_message_by_character_count() {
        for extra in [0, 1] {
            let title = "제".repeat(NOTIFICATION_TITLE_LIMIT + extra);
            let message = "목".repeat(NOTIFICATION_MESSAGE_LIMIT + extra);
            let expected_title = if extra == 0 {
                title.clone()
            } else {
                format!("{}…", "제".repeat(NOTIFICATION_TITLE_LIMIT - 1))
            };
            let expected_message = if extra == 0 {
                message.clone()
            } else {
                format!("{}…", "목".repeat(NOTIFICATION_MESSAGE_LIMIT - 1))
            };
            let digits = "1".repeat(NOTIFICATION_MESSAGE_LIMIT + extra);
            let expected_digits = if extra == 0 {
                digits.clone()
            } else {
                format!("{}…", "1".repeat(NOTIFICATION_MESSAGE_LIMIT - 1))
            };
            for (osc, title, message) in [
                (
                    format!("\x1b]777;notify; \t{title} ; \n{message} \x07"),
                    Some(expected_title),
                    expected_message.clone(),
                ),
                (format!("\x1b]9;\n{message}\r\x07"), None, expected_message),
                (format!("\x1b]9;{digits}\x07"), None, expected_digits),
            ] {
                let mut records = Statuses::default();
                assert!(records.record_notification(scan_notification(osc.as_bytes())));
                let notification = records.aggregate().unwrap();
                assert_eq!(
                    (notification.title, notification.message),
                    (title, Some(message))
                );
            }
        }
    }

    #[test]
    fn notifications_replace_attention_and_mark_seen_removes_it() {
        let mut records = Statuses::default();
        for (osc, title, message) in [
            (&b"\x1b]9;first\x07"[..], None, "first"),
            (b"\x1b]777;notify;title;second\x07", Some("title"), "second"),
        ] {
            assert!(records.record_notification(scan_notification(osc)));
            assert_eq!(
                records.aggregate(),
                Some(ProgramStatus {
                    state: ProgramState::Attention,
                    kind: None,
                    app: None,
                    title: title.map(str::to_owned),
                    message: Some(message.into()),
                    progress: None,
                    seen: false,
                })
            );
            assert!(!records.record_notification(scan_notification(osc)));
        }
        records.mark_seen();
        assert_eq!(records.aggregate(), None);
    }

    #[test]
    fn blocked_reports_remove_and_exclude_attention() {
        let mut records = statuses(&["state=working"]);
        assert!(records.record_bell());
        assert_eq!(records.aggregate().unwrap().state, ProgramState::Attention);

        records.apply(parse_report(b"state=blocked:id=task").unwrap(), None);
        assert_eq!(records.aggregate().unwrap().state, ProgramState::Blocked);
        assert!(!records.record_bell());
        assert!(!records.record_notification(scan_notification(b"\x1b]9;notice\x07")));

        records.apply(parse_report(b"state=clear:id=task").unwrap(), None);
        assert_eq!(records.aggregate().unwrap().state, ProgramState::Working);
    }

    #[test]
    fn non_blocked_reports_preserve_attention() {
        for (report, state) in [
            ("state=idle", ProgramState::Attention),
            ("state=working", ProgramState::Attention),
            ("state=done", ProgramState::Done),
            ("state=error", ProgramState::Error),
        ] {
            let mut records = Statuses::default();
            assert!(records.record_notification(scan_notification(b"\x1b]9;notice\x07")));
            let attention = records.aggregate();

            records.apply(parse_report(report.as_bytes()).unwrap(), None);
            assert_eq!(records.aggregate().unwrap().state, state);

            records.apply(parse_report(b"state=clear").unwrap(), None);
            assert_eq!(records.aggregate(), attention);
            records.mark_seen();
            assert_eq!(records.aggregate(), None);
        }
    }

    #[test]
    fn attention_overrides_working_with_an_unseen_result() {
        let mut records = statuses(&["state=working", "state=done:id=task"]);
        assert_eq!(records.aggregate().unwrap().state, ProgramState::Working);
        assert!(records.record_bell());
        assert_eq!(records.aggregate().unwrap().state, ProgramState::Attention);
        records.mark_seen();
        assert_eq!(records.aggregate().unwrap().state, ProgramState::Working);
    }

    #[test]
    fn working_records_persist_under_attention_and_blocked_statuses() {
        let mut records = statuses(&["state=working:id=first"]);
        assert!(records.record_bell());
        assert_eq!(records.aggregate().unwrap().state, ProgramState::Attention);
        assert!(records.has_working());

        records.apply(parse_report(b"state=blocked:id=second").unwrap(), None);
        assert_eq!(records.aggregate().unwrap().state, ProgramState::Blocked);
        assert!(records.has_working());

        records.apply(parse_report(b"state=clear:id=first").unwrap(), None);
        assert_eq!(records.aggregate().unwrap().state, ProgramState::Blocked);
        assert!(!records.has_working());
    }

    #[test]
    fn storing_status_detects_working_changes_under_attention() {
        let mut records = statuses(&["state=working:id=first"]);
        assert!(records.record_bell());
        let mut info = info();
        assert!(records.store_in(&mut info));
        assert!(info.working);
        assert_eq!(info.status.as_ref().unwrap().state, ProgramState::Attention);
        let attention = info.status.clone();

        assert!(records.apply(parse_report(b"state=clear:id=first").unwrap(), None));
        assert!(records.store_in(&mut info));
        assert_eq!(info.status, attention);
        assert!(!info.working);
    }

    #[test]
    fn storing_status_clears_working_after_exit() {
        let records = statuses(&["state=working"]);
        let mut info = info();
        assert!(records.store_in(&mut info));
        assert!(info.working);

        info.exit = Some(ExitInfo::Code(0));
        assert!(records.store_in(&mut info));
        assert!(!info.working);
    }

    #[test]
    fn unseen_record_and_command_results_outrank_attention() {
        for (report, lower_priority_report) in
            [("state=done", "state=idle"), ("state=error", "state=done")]
        {
            let mut records = statuses(&[report]);
            let record = records.aggregate().unwrap();
            assert!(records.record_bell());
            assert_eq!(records.aggregate().as_ref(), Some(&record));

            let command_result = ProgramStatus {
                title: Some("command".into()),
                ..record
            };
            records.command_result = Some(command_result.clone());
            assert_eq!(records.aggregate(), Some(command_result.clone()));

            records.apply(
                parse_report(lower_priority_report.as_bytes()).unwrap(),
                None,
            );
            assert_eq!(records.aggregate(), Some(command_result.clone()));

            records.apply(parse_report(b"state=clear").unwrap(), None);
            assert_eq!(records.aggregate(), Some(command_result));
        }
    }

    #[test]
    fn attention_outranks_seen_results_and_idle() {
        for report in ["state=done", "state=error", "state=idle"] {
            let mut records = statuses(&[report]);
            records.mark_seen();
            assert!(records.record_bell());
            assert_eq!(records.aggregate().unwrap().state, ProgramState::Attention);
        }
    }

    #[test]
    fn only_active_records_of_ended_groups_are_dropped() {
        let mut records = Statuses::default();
        for (report, group) in [
            ("state=working:id=a", Some(10)),
            ("state=blocked:id=b", Some(20)),
            ("state=done:id=c", Some(20)),
            ("state=working:id=d", None),
        ] {
            records.apply(parse_report(report.as_bytes()).unwrap(), group);
        }
        let ids = |records: &Statuses| {
            records
                .records
                .iter()
                .map(|record| record.id.join("."))
                .collect::<Vec<_>>()
        };
        assert!(records.drop_active_of_ended(|group| group == 20));
        assert_eq!(ids(&records), ["a", "c", "d"]);
        assert!(!records.drop_active_of_ended(|group| group == 20));
        assert!(records.drop_active_of_ended(|_| true));
        assert_eq!(ids(&records), ["c", "d"]);
    }

    #[test]
    fn active_records_can_be_dropped_and_records_are_bounded() {
        let mut records = statuses(&[
            "state=done:id=a",
            "state=working:id=b",
            "state=blocked:id=c",
        ]);
        assert!(records.has_active());
        records.drop_active();
        assert!(!records.has_active());
        assert_eq!(records.aggregate().unwrap().state, ProgramState::Done);

        let mut bounded = Statuses::default();
        for index in 0..=MAX_RECORDS {
            let state = if index == 0 { "blocked" } else { "idle" };
            bounded.apply(
                parse_report(format!("state={state}:id=r{index}").as_bytes()).unwrap(),
                None,
            );
        }
        assert_eq!(bounded.records.len(), MAX_RECORDS);
        assert_eq!(bounded.aggregate().unwrap().state, ProgramState::Idle);
    }
}
