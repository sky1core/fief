use fief_core::protocol::ScrollRequest;
use fief_model::workspace::{split::Direction, tabs::TabIndex};
use gpui::actions;
use std::path::PathBuf;

pub(crate) const DIRECTIONS: [(Direction, &str, &str); 4] = [
    (Direction::Left, "left", "Left"),
    (Direction::Right, "right", "Right"),
    (Direction::Up, "up", "Up"),
    (Direction::Down, "down", "Down"),
];

actions!(
    fief,
    [
        SplitRight,
        SplitDown,
        NewTab,
        RenameTab,
        CommitTabName,
        CancelTabRename,
        ClearRecentFolders,
        CloseTab,
        CloseOtherTabs,
        ClosePane,
        CloseContextMenu,
        NextTab,
        PreviousTab,
        FocusNext,
        FocusPrevious,
        ZoomPane,
        ZoomPaneFromMenu,
        NextWaitingSession,
        IncreaseFont,
        DecreaseFont,
        ResetFont,
        Copy,
        Cut,
        Paste,
        SelectAll,
        Find,
        FindNext,
        FindPrevious,
        CloseFind,
        ClearBuffer,
        ToggleFullScreen,
        ToggleSidebar,
        ToggleFloatingPane,
        OpenSettings,
        ReviewCaches,
        CloseWindow,
        Minimize,
        Hide,
        HideOthers,
        ShowAll,
        Quit,
    ]
);

#[derive(Clone, Debug, PartialEq, gpui::Action)]
#[action(namespace = fief, no_json)]
pub(crate) struct SelectTab(pub(crate) TabIndex);

#[derive(Clone, Debug, PartialEq, gpui::Action)]
#[action(namespace = fief, no_json)]
pub(crate) struct NewTabInFolder(pub(crate) PathBuf);

#[derive(Clone, Debug, PartialEq, gpui::Action)]
#[action(namespace = fief, no_json)]
pub(crate) struct FocusPane(pub(crate) Direction);

#[derive(Clone, Debug, PartialEq, gpui::Action)]
#[action(namespace = fief, no_json)]
pub(crate) struct MoveTab(pub(crate) Direction);

#[derive(Clone, Debug, PartialEq, gpui::Action)]
#[action(namespace = fief, no_json)]
pub(crate) struct MoveDivider(pub(crate) Direction);

#[derive(Clone, Debug, PartialEq, gpui::Action)]
#[action(namespace = fief, no_json)]
pub(crate) struct ScrollTerminal(pub(crate) ScrollRequest);
