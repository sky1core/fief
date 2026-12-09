use super::ICON_BUTTON_SIZE;
use crate::labels::shown_badge_status;
use fief_core::protocol::{ProgramState, SessionInfo};

pub const TAB_MAX_WIDTH: f32 = 220.;
const FLOATING_MOVE_WIDTH: f32 = 32.;
const FLOATING_MOVE_MIN_WIDTH: f32 = ICON_BUTTON_SIZE;

pub struct TabRowLayout {
    pub tab_space: f32,
    pub tab_width: f32,
    pub overflowing: bool,
    pub move_width: f32,
    pub compact: bool,
}

pub fn tab_row_min_width(tab_count: usize, append_width: f32, floating: bool) -> f32 {
    let list_width = if tab_count > 1 { ICON_BUTTON_SIZE } else { 0. };
    let move_width = if floating {
        FLOATING_MOVE_MIN_WIDTH
    } else {
        0.
    };
    append_width + list_width + move_width
}

pub fn tab_row_layout(
    width: f32,
    min_tab_width: f32,
    tab_count: usize,
    append_width: f32,
    floating: bool,
) -> TabRowLayout {
    let min_tabs_width = min_tab_width * tab_count as f32;
    let available = width - append_width;
    let move_width = if floating {
        let reserve_list = tab_count > 1 && min_tabs_width > available - FLOATING_MOVE_WIDTH;
        let tab_and_list = min_tab_width + if reserve_list { ICON_BUTTON_SIZE } else { 0. };
        (available - tab_and_list).clamp(FLOATING_MOVE_MIN_WIDTH, FLOATING_MOVE_WIDTH)
    } else {
        0.
    };
    let strip_width = (available - move_width).clamp(0., TAB_MAX_WIDTH * tab_count as f32);
    let overflowing = tab_count > 1 && min_tabs_width > strip_width;
    let list_width = if overflowing { ICON_BUTTON_SIZE } else { 0. };
    let tab_space = (strip_width - list_width).max(0.);
    let tab_width = min_tab_width.min(tab_space);
    TabRowLayout {
        tab_space,
        tab_width,
        overflowing,
        move_width,
        compact: tab_width < min_tab_width,
    }
}

pub struct TabViewport {
    pub start: f32,
    pub width: f32,
}

impl TabViewport {
    pub fn hides_left(&self) -> bool {
        self.start > 0.
    }

    pub fn hides_right(&self, max_start: f32) -> bool {
        self.start < max_start
    }

    pub fn clips(&self, tab_start: f32, tab_end: f32) -> bool {
        tab_start < self.start || tab_end > self.start + self.width
    }

    pub fn reveal(&self, tab_start: f32, tab_end: f32) -> f32 {
        self.start
            .clamp((tab_end - self.width).min(tab_start), tab_start)
    }
}

pub fn hidden_attention<'a>(
    hidden_sessions: impl Iterator<Item = &'a SessionInfo>,
) -> Option<ProgramState> {
    hidden_sessions
        .filter_map(shown_badge_status)
        .filter_map(|status| {
            let priority = match status.state {
                ProgramState::Error => 4,
                ProgramState::Blocked => 3,
                ProgramState::Attention => 2,
                ProgramState::Done => 1,
                ProgramState::Working | ProgramState::Idle => return None,
            };
            Some((priority, status.state))
        })
        .max_by_key(|(priority, _)| *priority)
        .map(|(_, state)| state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::TAB_MIN_WIDTH;
    use fief_core::protocol::{ExitInfo, ProgramStatus, SessionId};

    #[test]
    fn docked_tab_row_reserves_the_list_only_when_tabs_overflow() {
        let layout = |width| tab_row_layout(width, TAB_MIN_WIDTH, 3, 30., false);
        assert_eq!(layout(480.).tab_space, 450.);
        assert!(!layout(480.).overflowing);
        assert_eq!(layout(479.).tab_space, 423.);
        assert!(layout(479.).overflowing);
        assert_eq!(layout(479.).tab_width, TAB_MIN_WIDTH);
        assert!(!layout(479.).compact);
        assert_eq!(layout(800.).tab_space, 3. * TAB_MAX_WIDTH);
    }

    #[test]
    fn a_tab_row_without_room_for_tabs_keeps_its_controls() {
        assert_eq!(tab_row_min_width(1, 30., false), 30.);
        let docked_min = tab_row_min_width(3, 30., false);
        assert_eq!(docked_min, 56.);
        let docked = tab_row_layout(docked_min, TAB_MIN_WIDTH, 3, 30., false);
        assert_eq!(docked.tab_space, 0.);
        assert!(docked.overflowing);

        let floating_min = tab_row_min_width(2, 28., true);
        assert_eq!(floating_min, 80.);
        let floating = tab_row_layout(floating_min, TAB_MIN_WIDTH, 2, 28., true);
        assert_eq!(floating.tab_space, 0.);
        assert_eq!(floating.move_width, 26.);
        assert!(floating.overflowing);
    }

    #[test]
    fn floating_tab_row_trades_move_space_then_uses_compact_tabs() {
        let layout = |width, count| tab_row_layout(width, TAB_MIN_WIDTH, count, 28., true);
        assert_eq!(layout(210., 1).move_width, 32.);
        let single = layout(206., 1);
        assert_eq!(single.move_width, 28.);
        assert_eq!(single.tab_width, TAB_MIN_WIDTH);
        assert!(!single.overflowing);
        assert!(!single.compact);

        let multiple = layout(206., 2);
        assert_eq!(multiple.move_width, 26.);
        assert_eq!(multiple.tab_space, 126.);
        assert_eq!(multiple.tab_width, multiple.tab_space);
        assert!(multiple.overflowing);
        assert!(multiple.compact);
    }

    #[test]
    fn viewport_edges_and_tab_reveal_follow_horizontal_scroll() {
        let mut viewport = TabViewport {
            start: 0.,
            width: 200.,
        };
        assert!(!viewport.hides_left());
        assert!(viewport.hides_right(160.));
        assert!(!viewport.clips(0., 120.));
        assert!(viewport.clips(120., 240.));
        assert_eq!(viewport.reveal(120., 240.), 40.);

        viewport.start = viewport.reveal(240., 360.);
        assert!(viewport.hides_left());
        assert!(!viewport.hides_right(160.));
        assert!(!viewport.clips(240., 360.));
        assert_eq!(viewport.reveal(240., 360.), 160.);
        assert_eq!(viewport.reveal(120., 240.), 120.);
        assert_eq!(viewport.reveal(0., 120.), 0.);
    }

    fn session(state: ProgramState, seen: bool, exit: Option<ExitInfo>) -> SessionInfo {
        SessionInfo {
            id: SessionId("tab".into()),
            cwd: None,
            git: None,
            agent_place: None,
            agent_program: None,
            agent_session_id: None,
            agent: None,
            pid: 0,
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
            exit,
            resume: None,
        }
    }

    #[test]
    fn hidden_attention_prioritizes_statuses_that_need_the_user() {
        use ProgramState::*;

        let no_attention = [
            session(Idle, false, None),
            session(Working, false, None),
            session(Done, true, None),
            session(Error, true, None),
            session(Blocked, false, Some(ExitInfo::Code(1))),
        ];
        assert_eq!(hidden_attention(no_attention.iter()), None);

        let needs_attention = [
            session(Done, false, None),
            session(Attention, true, None),
            session(Blocked, true, None),
            session(Error, false, None),
        ];
        for (index, state) in [Done, Attention, Blocked, Error].into_iter().enumerate() {
            assert_eq!(
                hidden_attention(needs_attention[..=index].iter()),
                Some(state)
            );
            assert_eq!(
                hidden_attention(needs_attention[..=index].iter().rev()),
                Some(state)
            );
        }
    }
}
