use crate::actions::{
    ClearBuffer, ClearRecentFolders, CloseOtherTabs, ClosePane, CloseTab, Copy, Cut, DIRECTIONS,
    DecreaseFont, Find, FindNext, FindPrevious, FocusNext, FocusPane, FocusPrevious, Hide,
    HideOthers, IncreaseFont, Minimize, MoveDivider, MoveTab, NewTab, NewTabInFolder, NextTab,
    NextWaitingSession, OpenSettings, Paste, PreviousTab, Quit, RenameTab, ResetFont, ReviewCaches,
    ScrollTerminal, SelectAll, ShowAll, SplitDown, SplitRight, ToggleFloatingPane, ToggleSidebar,
    ZoomPaneFromMenu,
};
use crate::widgets::home_dir;
use fief_core::protocol::ScrollRequest;
use fief_model::labels::tilde_path;
use gpui::{App, Menu, MenuItem, OsAction};
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
use crate::actions::OpenFiefTrash;

pub(super) fn set_menus(folders: &[PathBuf], cx: &App) {
    cx.set_menus(application_menus(folders, home_dir(cx)));
}

pub(super) fn application_menus(folders: &[PathBuf], home: &Path) -> [Menu; 5] {
    let recent = Menu::new("New Tab in Recent Folder").items(
        folders
            .iter()
            .map(|folder| {
                MenuItem::action(tilde_path(folder, home), NewTabInFolder(folder.clone()))
            })
            .chain([
                MenuItem::separator(),
                MenuItem::action("Clear Recent Folders", ClearRecentFolders),
            ]),
    );
    [
        Menu::new("Fief").items([
            MenuItem::action("Settings…", OpenSettings),
            MenuItem::action("Review Caches…", ReviewCaches),
            #[cfg(target_os = "macos")]
            MenuItem::action("Fief Trash…", OpenFiefTrash),
            MenuItem::separator(),
            MenuItem::action("Hide Fief", Hide),
            MenuItem::action("Hide Others", HideOthers),
            MenuItem::action("Show All", ShowAll),
            MenuItem::separator(),
            MenuItem::action("Quit Fief", Quit),
        ]),
        Menu::new("Shell").items([
            MenuItem::action("New Tab", NewTab),
            MenuItem::submenu(recent).disabled(folders.is_empty()),
            MenuItem::action("Split Right", SplitRight),
            MenuItem::action("Split Down", SplitDown),
            MenuItem::separator(),
            MenuItem::action("Rename Tab…", RenameTab),
            MenuItem::action("Close Tab", CloseTab),
            MenuItem::action("Close Other Tabs", CloseOtherTabs),
            MenuItem::action("Close Pane", ClosePane),
        ]),
        Menu::new("Edit").items([
            MenuItem::os_action("Cut", Cut, OsAction::Cut),
            MenuItem::os_action("Copy", Copy, OsAction::Copy),
            MenuItem::os_action("Paste", Paste, OsAction::Paste),
            MenuItem::os_action("Select All", SelectAll, OsAction::SelectAll),
            MenuItem::separator(),
            MenuItem::action("Find…", Find),
            MenuItem::action("Find Next", FindNext),
            MenuItem::action("Find Previous", FindPrevious),
            MenuItem::separator(),
            MenuItem::action("Clear Buffer", ClearBuffer),
        ]),
        Menu::new("View").items(
            [
                MenuItem::action("Toggle Sidebar", ToggleSidebar),
                MenuItem::action("Toggle Floating Pane", ToggleFloatingPane),
                MenuItem::separator(),
                MenuItem::action("Bigger Text", IncreaseFont),
                MenuItem::action("Smaller Text", DecreaseFont),
                MenuItem::action("Actual Size", ResetFont),
                MenuItem::separator(),
                MenuItem::action("Scroll Page Up", ScrollTerminal(ScrollRequest::PageUp)),
                MenuItem::action("Scroll Page Down", ScrollTerminal(ScrollRequest::PageDown)),
                MenuItem::action("Scroll to Top", ScrollTerminal(ScrollRequest::Top)),
                MenuItem::action("Scroll to Bottom", ScrollTerminal(ScrollRequest::Bottom)),
                MenuItem::separator(),
                MenuItem::action("Next Tab", NextTab),
                MenuItem::action("Previous Tab", PreviousTab),
                MenuItem::action("Next Pane", FocusNext),
                MenuItem::action("Previous Pane", FocusPrevious),
                MenuItem::separator(),
                MenuItem::action("Next Waiting Session", NextWaitingSession),
                MenuItem::action("Zoom Pane", ZoomPaneFromMenu),
                MenuItem::separator(),
            ]
            .into_iter()
            .chain(DIRECTIONS.map(|(direction, _, name)| {
                MenuItem::action(format!("Focus Pane {name}"), FocusPane(direction))
            }))
            .chain([MenuItem::separator()])
            .chain(DIRECTIONS.map(|(direction, _, name)| {
                MenuItem::action(format!("Move Tab {name}"), MoveTab(direction))
            }))
            .chain([MenuItem::separator()])
            .chain(DIRECTIONS.map(|(direction, _, name)| {
                MenuItem::action(format!("Move Divider {name}"), MoveDivider(direction))
            }))
            .chain([MenuItem::separator()]),
        ),
        Menu::new("Window").items([MenuItem::action("Minimize", Minimize)]),
    ]
}
