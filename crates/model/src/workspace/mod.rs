pub mod drop_target;
pub mod floating;
pub mod focus;
pub mod persistence;
pub mod restore;
pub mod sidebar;
pub mod split;
pub mod tab_strip;
pub mod tabs;

use self::{
    floating::FloatingPane,
    focus::ZoomedPane,
    restore::Restore,
    split::Node,
    tabs::{Pane, PaneId, TabState, new_session_id},
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

const WORKSPACE_VERSION: u32 = 5;
pub const DEFAULT_FONT_SIZE: f32 = 13.0;
const MIN_FONT_SIZE: f32 = 8.0;
const MAX_FONT_SIZE: f32 = 32.0;
pub const PANE_BORDER_WIDTH: f32 = 1.0;
pub const TAB_BAR_PADDING: f32 = 4.0;
pub const TAB_BAR_GAP: f32 = 2.0;
pub const PANE_CONTROL_COUNT: usize = 2;
pub const PANE_CONTROL_BUTTON_SIZE: f32 = 19.0;
pub const PANE_CONTROL_GAP: f32 = 2.0;
pub const PANE_OVERLAY_INSET: f32 = 4.0;
pub const TAB_MIN_WIDTH: f32 = 150.0;
pub const ICON_BUTTON_SIZE: f32 = 26.;
pub const DIVIDER_THICKNESS: f32 = 4.0;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowFrame {
    pub display: String,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    #[serde(default)]
    pub fullscreen: bool,
}

impl WindowFrame {
    pub fn fits_display(&self, width: f32, height: f32) -> bool {
        self.width <= width
            && self.height <= height
            && (0.0..height).contains(&self.y)
            && self.x < width
            && self.x + self.width > 0.0
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Workspace {
    version: u32,
    root: Option<Node>,
    #[serde(default)]
    floating: Option<FloatingPane>,
    #[serde(skip)]
    zoomed: ZoomedPane,
    focused: Option<PaneId>,
    font_size: f32,
    pub sidebar_visible: bool,
    sidebar_width: f32,
    #[serde(default)]
    sidebar: sidebar::Sidebar,
    next_pane: u64,
    next_tab: u64,
    pub window: Option<WindowFrame>,
}

impl Workspace {
    pub(crate) fn new(cwd: PathBuf) -> Self {
        let mut workspace = Self {
            version: WORKSPACE_VERSION,
            root: None,
            floating: None,
            zoomed: ZoomedPane::default(),
            focused: None,
            font_size: DEFAULT_FONT_SIZE,
            sidebar_visible: true,
            sidebar_width: sidebar::DEFAULT_SIDEBAR_WIDTH,
            sidebar: sidebar::Sidebar::default(),
            next_pane: 1,
            next_tab: 1,
            window: None,
        };
        workspace.add_tab(
            None,
            new_session_id(),
            Some(Restore::shell_in(cwd)),
            TabState::Waiting,
        );
        workspace
    }

    pub fn font_size(&self) -> f32 {
        self.font_size
    }

    pub fn set_font_size(&mut self, font_size: f32) -> bool {
        let font_size = font_size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
        let changed = font_size != self.font_size;
        self.font_size = font_size;
        changed
    }

    fn allocate_pane(&mut self) -> PaneId {
        let id = PaneId(self.next_pane);
        self.next_pane += 1;
        id
    }

    pub fn panes(&self) -> Vec<&Pane> {
        let mut panes = self.split_panes();
        if let Some(floating) = &self.floating {
            panes.push(floating.pane());
        }
        panes
    }
    pub fn pane(&self, id: PaneId) -> Option<&Pane> {
        if self.is_floating(id) {
            return self.floating.as_ref().map(FloatingPane::pane);
        }
        self.root.as_ref()?.find(id)
    }

    fn pane_mut(&mut self, id: PaneId) -> Option<&mut Pane> {
        if self.is_floating(id) {
            return self.floating.as_mut().map(FloatingPane::pane_mut);
        }
        self.root.as_mut()?.find_mut(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fief_core::protocol::{ProgramState, SessionId, SessionInfo};

    #[test]
    fn font_size_stays_inside_the_range_the_layout_file_accepts() {
        let mut workspace = Workspace::new(PathBuf::from("/work"));
        for (requested, stored, changed) in [
            (DEFAULT_FONT_SIZE, DEFAULT_FONT_SIZE, false),
            (MAX_FONT_SIZE + 1.0, MAX_FONT_SIZE, true),
            (MAX_FONT_SIZE + 2.0, MAX_FONT_SIZE, false),
            (MIN_FONT_SIZE - 1.0, MIN_FONT_SIZE, true),
        ] {
            assert_eq!(workspace.set_font_size(requested), changed);
            assert_eq!(workspace.font_size(), stored);
            assert_eq!(workspace.validate(), Ok(()));
        }
    }

    #[test]
    fn window_frame_fits_only_when_its_size_and_title_bar_are_on_the_display() {
        let frame = |x, y, width, height| WindowFrame {
            display: "d".into(),
            x,
            y,
            width,
            height,
            fullscreen: false,
        };
        assert!(frame(379.0, 168.0, 1180.0, 800.0).fits_display(1600.0, 1000.0));
        assert!(frame(-200.0, 0.0, 800.0, 600.0).fits_display(1600.0, 1000.0));
        assert!(!frame(1700.0, 100.0, 800.0, 600.0).fits_display(1600.0, 1000.0));
        assert!(!frame(-900.0, 100.0, 800.0, 600.0).fits_display(1600.0, 1000.0));
        assert!(!frame(100.0, 1000.0, 800.0, 600.0).fits_display(1600.0, 1000.0));
        assert!(!frame(100.0, -10.0, 800.0, 600.0).fits_display(1600.0, 1000.0));
        assert!(!frame(0.0, 0.0, 2560.0, 1400.0).fits_display(1600.0, 1000.0));
    }

    pub(super) fn session_with_status(
        id: &str,
        created_unix_ms: u64,
        state: ProgramState,
        seen: bool,
    ) -> (SessionId, SessionInfo) {
        let id = SessionId(id.into());
        let info = SessionInfo {
            id: id.clone(),
            cwd: None,
            git: None,
            agent_place: None,
            agent_program: None,
            agent_session_id: None,
            agent: None,
            pid: 1,
            created_unix_ms,
            title: None,
            process: None,
            shell: "zsh".into(),
            status: Some(fief_core::protocol::ProgramStatus {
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
        };
        (id, info)
    }
}
