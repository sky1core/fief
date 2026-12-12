mod clipboard;
mod close;
mod construction;
mod context_menu;
#[cfg(target_os = "macos")]
mod disk_space;
mod drag;
mod find;
mod host_connection;
mod host_events;
mod layout;
mod notifications;
mod pane_lifecycle;
mod persistence;
mod pull_requests;
mod quit;
mod rename;
mod render;
mod session_tooltip;
mod status_line;
mod title_bar;
mod workspace_actions;

use self::clipboard::Clipboard;
use self::close::CloseRequests;
use self::context_menu::ContextMenu;
#[cfg(target_os = "macos")]
use self::disk_space::DiskSpace;
use self::drag::DragState;
use self::find::{FindRequests, FindSlot};
use self::host_connection::HostConnect;
use self::host_events::HostSessions;
use self::notifications::Notifications;
use self::persistence::LayoutPersistence;
use self::quit::QuitFlow;
use self::rename::RenameEditor;
pub(super) use self::session_tooltip::SessionTooltipTarget;
use self::title_bar::TitleBar;
use super::{client::HostChannel, terminal_view::TerminalPane};
use fief_core::protocol::SessionId;
use fief_model::workspace::{Workspace, focus::PaneFocus, tabs::PaneId};
use gpui::{Entity, FocusHandle, ScrollHandle, Subscription};
use std::{collections::HashMap, rc::Rc};

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub(super) enum RootRegion {
    Sidebar,
    TabBar(PaneId),
    PaneControls(PaneId),
    TabList,
    StatusLine,
}

pub(super) struct Root {
    shared: Rc<HostChannel>,
    workspace: Workspace,
    window_visible: bool,
    panes: HashMap<PaneId, PaneView>,
    shown_sessions: HashMap<SessionId, PaneId>,
    sidebar: Entity<crate::sidebar::Sidebar>,
    pull_requests: fief_model::pull_requests::PullRequestCache,
    status_line: Entity<render::RootRegionView>,
    host_sessions: HostSessions,
    notifications: Notifications,
    closing: CloseRequests,
    pane_focus: PaneFocus,
    dragging: DragState,
    last_response: Option<status_line::LastResponse>,
    status_labels: status_line::StatusLabels,
    #[cfg(target_os = "macos")]
    disk_space: DiskSpace,
    title_bar: TitleBar,
    connection: HostConnect,
    quit: QuitFlow,
    clipboard: Clipboard,
    find_requests: FindRequests,
    notice: Option<String>,
    persistence: LayoutPersistence,
    tab_rename: RenameEditor,
    focus: FocusHandle,
    menu: ContextMenu,
    _subscriptions: Vec<Subscription>,
}

struct PaneView {
    terminal: Entity<TerminalPane>,
    shown_session: Option<SessionId>,
    tab_bar: Entity<render::RootRegionView>,
    controls: Option<Entity<render::RootRegionView>>,
    tab_scroll: ScrollHandle,
    reveal_active_tab: bool,
    find: FindSlot,
    _subscription: Subscription,
}
