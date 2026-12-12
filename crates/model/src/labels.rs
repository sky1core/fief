use crate::geometry::pixel_min;
use fief_core::protocol::{
    BlockKind, ExitInfo, GitHead, GitInfo, ProgramState, ProgramStatus, QuitProgram, SessionInfo,
};
use std::{
    collections::HashSet,
    mem::MaybeUninit,
    path::{Path, PathBuf},
    time::SystemTime,
};
use time::OffsetDateTime;

pub fn tilde_path(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

pub fn folder_label(path: &Path, home: &Path) -> String {
    if path == home {
        return "~".into();
    }
    match path.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => path.display().to_string(),
    }
}

pub fn tab_folder_label(cwd: Option<&Path>, home: &Path) -> String {
    cwd.map_or_else(|| "Unknown folder".into(), |path| folder_label(path, home))
}

pub fn tab_label(cwd: Option<&Path>, name: Option<&str>, home: &Path) -> String {
    match name {
        Some(name) => name.to_owned(),
        None => tab_folder_label(cwd, home),
    }
}

pub fn git_head_label(head: &GitHead) -> String {
    match head {
        GitHead::Branch(name) => name.clone(),
        GitHead::Detached(hash) => format!("@{hash}"),
    }
}

pub fn sidebar_location(info: &SessionInfo) -> (Option<&Path>, Option<&GitInfo>) {
    match &info.agent_place {
        Some(place) => (Some(&place.cwd), place.git.as_ref()),
        None => (info.cwd.as_deref(), info.git.as_ref()),
    }
}

pub fn sidebar_branch_git(info: &SessionInfo) -> Option<&GitInfo> {
    let (cwd, git) = sidebar_location(info);
    cwd?;
    let git = git?;
    if info.agent_program.is_some()
        && let Some(edited) = info
            .agent_place
            .as_ref()
            .and_then(|place| place.edited_git.as_ref())
    {
        return Some(edited);
    }
    Some(git)
}

pub fn sidebar_row_text<'a>(info: &'a SessionInfo, home: &Path) -> (String, Option<&'a GitInfo>) {
    if let Some(git) = sidebar_branch_git(info) {
        return (git_head_label(&git.head), Some(git));
    }
    let text = match sidebar_location(info).0 {
        Some(path) => tilde_path(path, home),
        None => "Unknown folder".into(),
    };
    (text, None)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Badge {
    pub mark: Option<BadgeMark>,
    pub color_state: Option<ProgramState>,
    pub label: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadgeMark {
    Square,
    Alert,
    Check,
    Error,
    Bell,
}

pub(crate) fn shown_badge_status(info: &SessionInfo) -> Option<&ProgramStatus> {
    let status = info.status.as_ref()?;
    (info.exit.is_none()
        && match status.state {
            ProgramState::Idle => false,
            ProgramState::Done | ProgramState::Error => !status.seen,
            ProgramState::Blocked | ProgramState::Working | ProgramState::Attention => true,
        })
    .then_some(status)
}

pub fn badge(info: &SessionInfo) -> Badge {
    if let Some(exit) = &info.exit {
        let label = match exit {
            ExitInfo::Code(code) => format!("Exited ({code})"),
            ExitInfo::Signal(signal) => format!("Killed (signal {signal})"),
        };
        return Badge {
            mark: Some(BadgeMark::Square),
            color_state: None,
            label: Some(label),
        };
    }
    let Some(status) = shown_badge_status(info) else {
        return Badge::default();
    };
    status_badge(status)
}

pub(crate) fn status_badge(status: &ProgramStatus) -> Badge {
    match status.state {
        ProgramState::Blocked => Badge {
            mark: Some(BadgeMark::Alert),
            color_state: Some(ProgramState::Blocked),
            label: Some(
                match status.kind {
                    Some(BlockKind::Permission) => "Needs approval",
                    Some(BlockKind::Question) => "Needs answer",
                    Some(BlockKind::Auth) => "Needs sign-in",
                    None => "Needs input",
                }
                .into(),
            ),
        },
        ProgramState::Working => Badge {
            mark: None,
            color_state: Some(ProgramState::Working),
            label: Some(match status.progress {
                Some(progress) => format!("Working {progress}%"),
                None => "Working".into(),
            }),
        },
        ProgramState::Done => Badge {
            mark: Some(BadgeMark::Check),
            color_state: Some(ProgramState::Done),
            label: Some("Done".into()),
        },
        ProgramState::Error => Badge {
            mark: Some(BadgeMark::Error),
            color_state: Some(ProgramState::Error),
            label: Some("Error".into()),
        },
        ProgramState::Attention => Badge {
            mark: Some(BadgeMark::Bell),
            color_state: Some(ProgramState::Attention),
            label: Some("Attention".into()),
        },
        ProgramState::Idle => Badge::default(),
    }
}

pub fn program_title(info: &SessionInfo) -> Option<String> {
    reported_program_title(info)
        .map(str::to_owned)
        .or_else(|| info.process.clone())
        .or_else(|| info.status.as_ref().and_then(|status| status.app.clone()))
}

fn reported_program_title(info: &SessionInfo) -> Option<&str> {
    info.status
        .as_ref()
        .and_then(|status| status.title.as_deref())
        .or_else(|| info.title.as_deref().filter(|title| !title.is_empty()))
}

pub fn label_widths(primary: f32, secondary: f32, available: f32, gap: f32) -> (f32, f32) {
    let secondary = pixel_min(secondary, available);
    let gap = if secondary > 0. { gap } else { 0. };
    let primary = pixel_min(primary, (available - secondary - gap).max(0.));
    (primary, secondary)
}

pub fn tab_list_label_widths(primary: f32, secondary: f32, available: f32, gap: f32) -> (f32, f32) {
    if primary == 0. || secondary == 0. {
        return label_widths(primary, secondary, available, gap);
    }
    let space = (available - gap).max(0.);
    let primary = primary.min(space - secondary.min(space / 2.));
    (primary, secondary.min(space - primary))
}

pub fn session_tooltip_text(
    cwd: Option<&Path>,
    home: &Path,
    git_head: Option<&GitHead>,
    title: Option<&str>,
    state_label: Option<&str>,
) -> String {
    let path = cwd.map(|path| tilde_path(path, home));
    let branch = git_head.map(git_head_label);
    [path.as_deref(), branch.as_deref(), title, state_label]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn context_label(tokens: u64, window: Option<u64>) -> String {
    let count = if tokens < 1_000 {
        tokens.to_string()
    } else if tokens < 1_000_000 {
        format!("{}k", (tokens as f64 / 1_000.).round())
    } else {
        format!("{:.1}M", tokens as f64 / 1_000_000.)
    };
    match window.filter(|&size| size > 0) {
        Some(size) => format!(
            "{count} ({}%)",
            (100. * tokens as f64 / size as f64).round()
        ),
        None => count,
    }
}

pub fn last_response_elapsed_label(response_unix_ms: i64, now: SystemTime) -> String {
    let now_ms = OffsetDateTime::from(now)
        .unix_timestamp_nanos()
        .div_euclid(1_000_000);
    let elapsed_minutes = (now_ms - i128::from(response_unix_ms)) / 60_000;
    match elapsed_minutes {
        ..=0 => "just now".into(),
        1..=59 => format!("{elapsed_minutes}m ago"),
        _ => format!("{}h {}m ago", elapsed_minutes / 60, elapsed_minutes % 60),
    }
}

pub fn last_response_tooltip(response_unix_ms: i64, now: SystemTime) -> Option<String> {
    let response = local_time(i128::from(response_unix_ms).div_euclid(1_000))?;
    let now = local_time(i128::from(OffsetDateTime::from(now).unix_timestamp()))?;
    Some(format_last_response_tooltip(&response, &now))
}

fn format_last_response_tooltip(response: &libc::tm, now: &libc::tm) -> String {
    let hour = response.tm_hour;
    let minute = response.tm_min;
    if (response.tm_year, response.tm_yday) == (now.tm_year, now.tm_yday) {
        format!("Last response at {hour:02}:{minute:02}")
    } else {
        let year = response.tm_year + 1900;
        let month = response.tm_mon + 1;
        let day = response.tm_mday;
        format!("Last response at {hour:02}:{minute:02} ({year:04}-{month:02}-{day:02})")
    }
}

pub fn trash_put_time_label(put_at: SystemTime) -> Option<String> {
    let put = local_time(i128::from(OffsetDateTime::from(put_at).unix_timestamp()))?;
    Some(format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        put.tm_year + 1900,
        put.tm_mon + 1,
        put.tm_mday,
        put.tm_hour,
        put.tm_min
    ))
}

fn local_time(unix_seconds: i128) -> Option<libc::tm> {
    let seconds = libc::time_t::try_from(unix_seconds).ok()?;
    let mut local = MaybeUninit::<libc::tm>::uninit();
    if unsafe { libc::localtime_r(&seconds, local.as_mut_ptr()) }.is_null() {
        return None;
    }
    Some(unsafe { local.assume_init() })
}

#[derive(Debug, PartialEq, Eq)]
pub struct DiskSpaceLabel {
    pub text: String,
    pub low_space: bool,
}

#[derive(Default)]
pub struct LowSpaceNotifications(HashSet<PathBuf>);

impl LowSpaceNotifications {
    pub fn observe(&mut self, volume: PathBuf, low_space: bool) -> bool {
        if low_space {
            self.0.insert(volume)
        } else {
            self.0.remove(&volume);
            false
        }
    }
}

pub fn disk_space_label(bytes: u64, text: String) -> DiskSpaceLabel {
    DiskSpaceLabel {
        text,
        low_space: bytes < 10_000_000_000,
    }
}

pub fn quit_program_label(entry: &QuitProgram, home: &Path) -> String {
    let cwd = match &entry.cwd {
        Some(cwd) => tilde_path(cwd, home),
        None => "folder unavailable".into(),
    };
    format!("{} ({cwd})", entry.program)
}

pub fn sidebar_tooltip_text(
    info: &SessionInfo,
    tab: Option<&crate::workspace::tabs::Tab>,
    home: &Path,
    pr_number: Option<u64>,
) -> String {
    let name = tab.and_then(|tab| tab.name.as_deref());
    let program = info.process.as_deref().unwrap_or(&info.shell);
    let title =
        program_title(info).filter(|title| title != program && Some(title.as_str()) != name);
    let status = badge(info);
    let (cwd, _) = sidebar_location(info);
    let path = cwd.map(|path| tilde_path(path, home));
    let branch = sidebar_branch_git(info).map(|git| {
        let branch = git_head_label(&git.head);
        match pr_number {
            Some(number) => format!("{branch} #{number}"),
            None => branch,
        }
    });
    [
        name,
        (Some(program) != name).then_some(program),
        title.as_deref(),
        status.label.as_deref(),
        path.as_deref(),
        branch.as_deref(),
        tab.is_none().then_some("No tab"),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use fief_core::protocol::{GitInfo, ProgramStatus, SessionId};
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn last_response_age_uses_whole_minutes_and_clamps_future_times() {
        let now = UNIX_EPOCH + Duration::from_secs(10_000);
        for (age_ms, label) in [
            (-90_000, "just now"),
            (0, "just now"),
            (59_999, "just now"),
            (60_000, "1m ago"),
            (3_599_999, "59m ago"),
            (3_600_000, "1h 0m ago"),
            (3_900_000, "1h 5m ago"),
        ] {
            assert_eq!(last_response_elapsed_label(10_000_000 - age_ms, now), label);
        }
    }

    #[test]
    fn last_response_tooltip_adds_the_local_date_on_other_days() {
        let response = 1_735_689_600;
        let now = UNIX_EPOCH + Duration::from_secs(response);
        let local = local_time(i128::from(response)).unwrap();
        let clock = format!("{:02}:{:02}", local.tm_hour, local.tm_min);
        let date = format!(
            "{:04}-{:02}-{:02}",
            local.tm_year + 1900,
            local.tm_mon + 1,
            local.tm_mday
        );
        let response_ms = i64::try_from(response).unwrap() * 1_000;
        assert_eq!(
            last_response_tooltip(response_ms, now),
            Some(format!("Last response at {clock}"))
        );
        assert_eq!(
            last_response_tooltip(response_ms, now + Duration::from_secs(2 * 86_400)),
            Some(format!("Last response at {clock} ({date})"))
        );
    }

    fn session() -> SessionInfo {
        SessionInfo {
            id: SessionId("session".into()),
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
            status: None,
            working: false,
            exit: None,
            resume: None,
        }
    }

    #[test]
    fn sidebar_rows_show_the_branch_or_the_home_relative_folder() {
        let mut info = session();
        let home = Path::new("/fixture-home");
        for (cwd, label) in [
            (None, "Unknown folder"),
            (Some("/fixture-home"), "~"),
            (Some("/fixture-home/notes"), "~/notes"),
            (Some("/tmp/x"), "/tmp/x"),
        ] {
            info.cwd = cwd.map(Into::into);
            assert_eq!(sidebar_row_text(&info, home), (label.into(), None));
        }

        info.cwd = Some(home.join("web/src"));
        info.git = Some(GitInfo {
            root: "/project".into(),
            repository: "/project/.git".into(),
            repo: "web".into(),
            worktree: None,
            head: GitHead::Branch("feature/ui".into()),
        });
        assert_eq!(
            sidebar_row_text(&info, home),
            ("feature/ui".into(), info.git.as_ref())
        );

        info.git.as_mut().unwrap().head = GitHead::Detached("123abcd".into());
        let (text, git) = sidebar_row_text(&info, home);
        assert_eq!(text, "@123abcd");
        assert!(crate::pull_requests::PullRequestKey::for_git(git.unwrap()).is_none());

        info.cwd = None;
        assert_eq!(
            sidebar_row_text(&info, home),
            ("Unknown folder".into(), None)
        );
    }

    #[test]
    fn sidebar_tooltip_preserves_the_tab_program_status_path_and_edited_branch() {
        use crate::workspace::Workspace;
        use fief_core::protocol::{AgentPlace, AgentProgram};

        let git = |root: &str, branch: &str| GitInfo {
            root: root.into(),
            repository: "/fixture-home/project/.git".into(),
            repo: "project".into(),
            worktree: None,
            head: GitHead::Branch(branch.into()),
        };
        let mut info = session();
        info.agent_program = Some(AgentProgram::Claude);
        info.agent_place = Some(AgentPlace {
            cwd: "/fixture-home/project/src".into(),
            git: Some(git("/fixture-home/project", "main")),
            edited_git: Some(git("/fixture-home/linked", "feature/ui")),
        });
        info.process = Some("claude2".into());
        info.title = Some("Update sidebar".into());
        info.status = Some(ProgramStatus {
            state: ProgramState::Working,
            kind: None,
            app: None,
            title: None,
            message: None,
            progress: Some(42),
            seen: false,
        });
        let mut workspace = Workspace::new("/fixture-home/project".into());
        workspace.rename_tab(workspace.focused_tab().unwrap().id(), "Custom tab");
        let home = Path::new("/fixture-home");
        assert_eq!(
            sidebar_tooltip_text(&info, workspace.focused_tab(), home, Some(4321)),
            "Custom tab\nclaude2\nUpdate sidebar\nWorking 42%\n~/project/src\nfeature/ui #4321"
        );
        assert_eq!(
            sidebar_tooltip_text(&info, None, home, None),
            "claude2\nUpdate sidebar\nWorking 42%\n~/project/src\nfeature/ui\nNo tab"
        );
        assert_eq!(
            sidebar_branch_git(&info).unwrap().root,
            Path::new("/fixture-home/linked")
        );
        assert_eq!(
            sidebar_row_text(&info, home),
            (
                "feature/ui".into(),
                info.agent_place.as_ref().unwrap().edited_git.as_ref()
            )
        );
        info.agent_place.as_mut().unwrap().git = None;
        assert_eq!(
            sidebar_row_text(&info, home),
            ("~/project/src".into(), None)
        );
    }

    #[test]
    fn low_space_notifies_once_per_volume_until_it_recovers() {
        let mut notifications = LowSpaceNotifications::default();
        assert!(notifications.observe("/".into(), true));
        assert!(notifications.observe("/mnt/external".into(), true));
        assert!(!notifications.observe("/".into(), true));
        assert!(!notifications.observe("/".into(), false));
        assert!(!notifications.observe("/mnt/external".into(), true));
        assert!(notifications.observe("/".into(), true));
    }

    #[test]
    fn disk_space_warning_uses_the_unrounded_ten_gigabyte_threshold() {
        let below = disk_space_label(9_999_999_999, "10 GB free".into());
        let at_threshold = disk_space_label(10_000_000_000, "10 GB free".into());
        assert_eq!(below.text, at_threshold.text);
        assert!(below.low_space);
        assert!(!at_threshold.low_space);
        assert!(!disk_space_label(1_000_000_000_000, "1 TB free".into()).low_space);
    }

    #[test]
    fn idle_and_seen_completion_have_the_same_badge_as_no_status() {
        let mut info = session();
        let no_status = badge(&info);
        assert!(
            no_status.mark.is_none()
                && no_status.color_state.is_none()
                && no_status.label.is_none()
        );

        for (state, seen) in [
            (ProgramState::Done, true),
            (ProgramState::Error, true),
            (ProgramState::Idle, false),
            (ProgramState::Idle, true),
        ] {
            info.status = Some(ProgramStatus {
                state,
                kind: None,
                app: Some("codex".into()),
                title: None,
                message: None,
                progress: None,
                seen,
            });
            assert_eq!(badge(&info), no_status);
        }

        for (state, mark, label) in [
            (ProgramState::Done, BadgeMark::Check, "Done"),
            (ProgramState::Error, BadgeMark::Error, "Error"),
        ] {
            let status = info.status.as_mut().unwrap();
            status.state = state;
            status.seen = false;
            assert_eq!(
                badge(&info),
                Badge {
                    mark: Some(mark),
                    color_state: Some(state),
                    label: Some(label.into()),
                }
            );
        }
    }

    #[test]
    fn tab_label_uses_the_space_left_by_the_program_and_gap() {
        assert_eq!(label_widths(30., 20., 54., 4.), (30., 20.));
        assert_eq!(label_widths(98., 50., 84., 4.), (30., 50.));
        assert_eq!(label_widths(98., 50., 55., 4.), (1., 50.));
    }

    #[test]
    fn a_single_visible_label_does_not_pay_for_the_gap() {
        assert_eq!(label_widths(98., 50., 54., 4.), (0., 50.));
        assert_eq!(label_widths(98., 50., 52., 4.), (0., 50.));
        assert_eq!(label_widths(98., 50., 35., 4.), (0., 35.));
        assert_eq!(label_widths(98., 0., 35., 4.), (35., 0.));
        assert_eq!(label_widths(0., 50., 50., 4.), (0., 50.));
        assert_eq!(label_widths(98., 50., 0., 4.), (0., 0.));
    }

    #[test]
    fn tab_list_shares_space_between_both_labels() {
        assert_eq!(tab_list_label_widths(30., 20., 84., 4.), (30., 20.));
        assert_eq!(tab_list_label_widths(98., 50., 84., 4.), (40., 40.));
        assert_eq!(tab_list_label_widths(98., 50., 85., 4.), (40.5, 40.5));
        assert_eq!(tab_list_label_widths(30., 98., 84., 4.), (30., 50.));
        assert_eq!(tab_list_label_widths(98., 30., 84., 4.), (50., 30.));
    }

    #[test]
    fn tab_list_does_not_reserve_a_gap_for_a_missing_label() {
        assert_eq!(tab_list_label_widths(98., 0., 84., 4.), (84., 0.));
        assert_eq!(tab_list_label_widths(0., 98., 84., 4.), (0., 84.));
        assert_eq!(tab_list_label_widths(98., 98., 0., 4.), (0., 0.));
    }
}
