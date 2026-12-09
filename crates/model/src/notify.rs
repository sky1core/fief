use crate::labels::{badge, program_title, tab_label};
use fief_core::protocol::{BlockKind, ProgramState, ProgramStatus, SessionId, SessionInfo};
use std::{collections::BTreeMap, path::Path};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Alert {
    Blocked(Option<BlockKind>),
    Done,
    Error,
    Attention,
}

pub(crate) fn alert(info: &SessionInfo) -> Option<Alert> {
    status_alert(info.status.as_ref()?)
}

fn status_alert(status: &ProgramStatus) -> Option<Alert> {
    match (status.state, status.seen) {
        (ProgramState::Blocked, _) => Some(Alert::Blocked(status.kind)),
        (ProgramState::Done, false) => Some(Alert::Done),
        (ProgramState::Error, false) => Some(Alert::Error),
        (ProgramState::Attention, _) => Some(Alert::Attention),
        _ => None,
    }
}

fn alert_identity(info: &SessionInfo) -> Option<(Alert, Option<&str>, Option<&str>)> {
    let status = info.status.as_ref()?;
    Some((
        status_alert(status)?,
        status.title.as_deref(),
        status.message.as_deref(),
    ))
}

#[derive(Debug, PartialEq, Eq)]
pub struct AlertChange {
    pub withdraw: bool,
    pub post: bool,
}

pub fn alert_change(
    previous: Option<&SessionInfo>,
    current: &SessionInfo,
    viewed_session: Option<&SessionId>,
) -> AlertChange {
    let previous = previous.and_then(alert_identity);
    let current_alert = alert_identity(current);
    let changed = previous != current_alert;
    AlertChange {
        withdraw: changed && previous.is_some(),
        post: changed && current_alert.is_some() && viewed_session != Some(&current.id),
    }
}

pub fn notification_fields_changed(previous: Option<&SessionInfo>, current: &SessionInfo) -> bool {
    fn fields(
        status: &ProgramStatus,
    ) -> (
        ProgramState,
        bool,
        Option<BlockKind>,
        Option<&str>,
        Option<&str>,
    ) {
        (
            status.state,
            status.seen,
            status.kind,
            status.title.as_deref(),
            status.message.as_deref(),
        )
    }
    previous.and_then(|info| info.status.as_ref()).map(fields)
        != current.status.as_ref().map(fields)
}

pub fn has_dock_badge(info: &SessionInfo) -> bool {
    alert(info).is_some()
}

pub fn badge_count(sessions: &BTreeMap<SessionId, SessionInfo>) -> usize {
    sessions
        .values()
        .filter(|info| has_dock_badge(info))
        .count()
}

pub fn notification_text(
    info: &SessionInfo,
    cwd: Option<&Path>,
    tab_name: Option<&str>,
    home: &Path,
) -> Option<(String, String)> {
    let tab_label = tab_label(cwd, tab_name, home);
    let title = match program_title(info) {
        Some(program) => format!("{tab_label} — {program}"),
        None => tab_label,
    };
    let label = badge(info).label?;
    let body = match info
        .status
        .as_ref()
        .and_then(|status| status.message.as_deref())
    {
        Some(message) => format!("{label} — {message}"),
        None => label,
    };
    Some((single_line(&title), single_line(&body)))
}

fn single_line(text: &str) -> String {
    text.replace("\r\n", "\n").replace(
        [
            '\n', '\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}',
        ],
        " ",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, state: ProgramState, seen: bool) -> SessionInfo {
        SessionInfo {
            id: SessionId(id.into()),
            cwd: None,
            git: None,
            agent_place: None,
            agent_program: None,
            agent_session_id: None,
            agent: None,
            pid: 1,
            created_unix_ms: 0,
            title: None,
            process: None,
            shell: "zsh".into(),
            status: Some(ProgramStatus {
                state,
                kind: None,
                app: None,
                title: None,
                message: None,
                progress: None,
                seen,
            }),
            working: false,
            exit: None,
            resume: None,
        }
    }

    #[test]
    fn alerts_include_blocked_unseen_results_and_attention() {
        use ProgramState::*;
        for (state, seen, expected) in [
            (Idle, false, None),
            (Working, false, None),
            (Blocked, false, Some(Alert::Blocked(None))),
            (Blocked, true, Some(Alert::Blocked(None))),
            (Done, false, Some(Alert::Done)),
            (Done, true, None),
            (Error, false, Some(Alert::Error)),
            (Error, true, None),
            (Attention, false, Some(Alert::Attention)),
        ] {
            assert_eq!(alert(&session("session", state, seen)), expected);
        }
        let mut info = session("blocked", Blocked, false);
        info.status.as_mut().unwrap().kind = Some(BlockKind::Auth);
        assert_eq!(alert(&info), Some(Alert::Blocked(Some(BlockKind::Auth))));
        info.status = None;
        assert_eq!(alert(&info), None);
    }

    #[test]
    fn only_a_changed_alert_posts_and_only_when_the_session_is_not_viewed() {
        use ProgramState::*;
        let idle = session("a", Idle, false);
        let done = session("a", Done, false);
        let error = session("a", Error, false);
        let mut permission = session("a", Blocked, false);
        permission.status.as_mut().unwrap().kind = Some(BlockKind::Permission);
        let mut question = permission.clone();
        question.status.as_mut().unwrap().kind = Some(BlockKind::Question);
        for (previous, current, viewed, post, withdraw) in [
            (None, &idle, false, false, false),
            (None, &done, false, true, false),
            (None, &done, true, false, false),
            (Some(&done), &done, false, false, false),
            (Some(&done), &idle, false, false, true),
            (Some(&done), &error, false, true, true),
            (Some(&permission), &question, false, true, true),
            (Some(&permission), &question, true, false, true),
        ] {
            assert_eq!(
                alert_change(previous, current, viewed.then_some(&current.id)),
                AlertChange { post, withdraw }
            );
        }
    }

    #[test]
    fn alert_changes_use_only_the_alert_and_program_status_text() {
        let mut previous = session("a", ProgramState::Blocked, false);
        let status = previous.status.as_mut().unwrap();
        status.kind = Some(BlockKind::Permission);
        status.title = Some("Approval".into());
        status.message = Some("Request A".into());

        let mut other_message = previous.clone();
        other_message.status.as_mut().unwrap().message = Some("Request B".into());
        let mut other_title = previous.clone();
        other_title.status.as_mut().unwrap().title = Some("Confirmation".into());
        let mut other_session_fields = previous.clone();
        other_session_fields.cwd = Some("/another/folder".into());
        other_session_fields.title = Some("Terminal title".into());
        other_session_fields.process = Some("agent".into());

        for (current, viewed_session, withdraw, post) in [
            (&previous, None, false, false),
            (&other_message, None, true, true),
            (&other_message, Some(&previous.id), true, false),
            (&other_title, None, true, true),
            (&other_session_fields, None, false, false),
        ] {
            assert_eq!(
                alert_change(Some(&previous), current, viewed_session),
                AlertChange { withdraw, post }
            );
        }
    }

    #[test]
    fn an_attention_notification_is_replaced_only_when_its_text_changes() {
        let bell = session("a", ProgramState::Attention, false);
        let cwd = Some(Path::new("/work/project"));
        assert_eq!(
            notification_text(&bell, cwd, None, Path::new("/home")),
            Some(("project".into(), "Attention".into()))
        );
        let mut notification = bell.clone();
        let status = notification.status.as_mut().unwrap();
        status.title = Some("Build".into());
        status.message = Some("Check the log".into());
        assert_eq!(
            notification_text(&notification, cwd, None, Path::new("/home")),
            Some(("project — Build".into(), "Attention — Check the log".into())),
        );

        for (previous, current, viewed, withdraw, post) in [
            (None, &bell, false, false, true),
            (Some(&bell), &notification, false, true, true),
            (Some(&notification), &notification, false, false, false),
            (Some(&bell), &notification, true, true, false),
        ] {
            assert_eq!(
                alert_change(previous, current, viewed.then_some(&current.id)),
                AlertChange { withdraw, post },
            );
        }
    }

    #[test]
    fn the_dock_badge_counts_each_alerting_session_once() {
        let mut sessions = BTreeMap::new();
        assert_eq!(badge_count(&sessions), 0);
        for info in [
            session("a", ProgramState::Blocked, true),
            session("b", ProgramState::Done, true),
            session("c", ProgramState::Error, false),
            session("d", ProgramState::Working, false),
            session("e", ProgramState::Done, false),
            session("f", ProgramState::Attention, false),
        ] {
            sessions.insert(info.id.clone(), info);
        }
        assert_eq!(badge_count(&sessions), 4);
    }

    #[test]
    fn notification_text_uses_tab_labels_and_flattens_line_breaks() {
        let mut info = session("a", ProgramState::Done, false);
        assert_eq!(
            notification_text(&info, None, None, Path::new("/home")),
            Some(("Unknown folder".into(), "Done".into()))
        );
        info.process = Some("agent-wrap".into());
        info.status.as_mut().unwrap().app = Some("claude".into());
        assert_eq!(
            notification_text(
                &info,
                Some(Path::new("/work/project")),
                None,
                Path::new("/home")
            ),
            Some(("project — agent-wrap".into(), "Done".into()))
        );
        let status = info.status.as_mut().unwrap();
        status.state = ProgramState::Blocked;
        status.kind = Some(BlockKind::Permission);
        status.title = Some("Update\r\nlockfile".into());
        status.message = Some("Review\nchanges\u{2028}first".into());
        assert_eq!(
            notification_text(
                &info,
                Some(Path::new("/work/project\nA")),
                None,
                Path::new("/home")
            ),
            Some((
                "project A — Update lockfile".into(),
                "Needs approval — Review changes first".into(),
            ))
        );
        assert_eq!(
            notification_text(
                &info,
                Some(Path::new("/work/project")),
                Some("코드 검토"),
                Path::new("/home")
            ),
            Some((
                "코드 검토 — Update lockfile".into(),
                "Needs approval — Review changes first".into(),
            ))
        );
    }
}
