use crate::actions::{
    CancelTabRename, ClearBuffer, ClearRecentFolders, CloseFind, CloseOtherTabs, ClosePane,
    CloseTab, CommitTabName, Copy, DecreaseFont, Find, FindNext, FindPrevious, FocusNext,
    FocusPane, FocusPrevious, IncreaseFont, Minimize, MoveDivider, MoveTab, NewTab, NewTabInFolder,
    NextTab, NextWaitingSession, Paste, PreviousTab, RenameTab, ResetFont, ScrollTerminal,
    SelectAll, SelectTab, SplitDown, SplitRight, ToggleFloatingPane, ToggleFullScreen,
    ToggleSidebar, ZoomPane, ZoomPaneFromMenu,
};
use fief_core::protocol::FindStep;
use fief_model::workspace::{self, split::Axis};
use gpui::{Context, InteractiveElement};

use super::Root;

impl Root {
    pub(super) fn bind_workspace_actions(
        workspace: gpui::Stateful<gpui::Div>,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        workspace
            .on_action(|_: &Minimize, window, _| window.minimize_window())
            .on_action(|_: &ToggleFullScreen, window, _| window.toggle_fullscreen())
            .on_action(cx.listener(|root, _: &SplitRight, window, cx| {
                root.split(root.workspace.focused(), Axis::Horizontal, window, cx)
            }))
            .on_action(cx.listener(|root, _: &SplitDown, window, cx| {
                root.split(root.workspace.focused(), Axis::Vertical, window, cx)
            }))
            .on_action(cx.listener(|root, _: &ToggleFloatingPane, window, cx| {
                root.toggle_floating_pane(window, cx);
            }))
            .on_action(cx.listener(|root, _: &NewTab, window, cx| {
                root.new_tab(root.workspace.focused(), window, cx);
            }))
            .on_action(cx.listener(|root, action: &NewTabInFolder, window, cx| {
                root.new_tab_in_folder(root.workspace.focused(), action.0.clone(), window, cx);
            }))
            .on_action(cx.listener(|root, _: &ClearRecentFolders, _, cx| {
                root.clear_recent_folders(cx);
            }))
            .on_action(cx.listener(|root, _: &RenameTab, window, cx| {
                if let Some(tab) = root.workspace.focused_tab() {
                    root.start_tab_rename(tab.id(), window, cx);
                }
            }))
            .on_action(cx.listener(|root, _: &CommitTabName, window, cx| {
                root.finish_tab_rename(true, window, cx);
            }))
            .on_action(cx.listener(|root, _: &CancelTabRename, window, cx| {
                root.finish_tab_rename(false, window, cx);
            }))
            .on_action(cx.listener(|root, _: &CloseTab, window, cx| {
                if let Some(id) = root.workspace.focused()
                    && let Some(tab) = root.workspace.focused_tab()
                {
                    root.request_close_tab(id, tab.id(), window, cx);
                }
            }))
            .on_action(cx.listener(|root, _: &CloseOtherTabs, window, cx| {
                if let Some(id) = root.workspace.focused()
                    && let Some(tab) = root.workspace.focused_tab()
                {
                    root.request_close_pane_tabs(id, Some(tab.id()), window, cx);
                }
            }))
            .on_action(cx.listener(|root, _: &ClosePane, window, cx| {
                if let Some(id) = root.workspace.focused() {
                    root.request_close_pane_tabs(id, None, window, cx);
                }
            }))
            .on_action(cx.listener(|root, _: &NextTab, window, cx| {
                root.step_tab(true, window, cx);
            }))
            .on_action(cx.listener(|root, _: &PreviousTab, window, cx| {
                root.step_tab(false, window, cx);
            }))
            .on_action(cx.listener(|root, action: &SelectTab, window, cx| {
                root.select_tab(action.0, window, cx);
            }))
            .on_action(cx.listener(|root, _: &FocusNext, window, cx| {
                root.step_pane_focus(true, window, cx);
            }))
            .on_action(cx.listener(|root, _: &FocusPrevious, window, cx| {
                root.step_pane_focus(false, window, cx);
            }))
            .on_action(cx.listener(|root, action: &FocusPane, window, cx| {
                root.focus_direction(action.0, window, cx)
            }))
            .on_action(cx.listener(|root, _: &ZoomPane, window, cx| {
                root.toggle_focused_pane_zoom(window, cx);
            }))
            .on_action(cx.listener(|root, _: &ZoomPaneFromMenu, window, cx| {
                root.toggle_focused_pane_zoom(window, cx);
            }))
            .on_action(cx.listener(|root, action: &MoveTab, window, cx| {
                root.move_tab_direction(action.0, window, cx)
            }))
            .on_action(
                cx.listener(|root, action: &MoveDivider, _, cx| root.move_divider(action.0, cx)),
            )
            .on_action(cx.listener(|root, _: &NextWaitingSession, window, cx| {
                root.jump_to_next_waiting_session(window, cx)
            }))
            .on_action(cx.listener(|root, _: &IncreaseFont, _, cx| {
                root.set_font_size(root.workspace.font_size() + 1.0, cx)
            }))
            .on_action(cx.listener(|root, _: &DecreaseFont, _, cx| {
                root.set_font_size(root.workspace.font_size() - 1.0, cx)
            }))
            .on_action(cx.listener(|root, _: &ResetFont, _, cx| {
                root.set_font_size(workspace::DEFAULT_FONT_SIZE, cx)
            }))
            .on_action(cx.listener(|root, _: &Find, window, cx| {
                if let Some(id) = root.workspace.focused() {
                    root.open_find(id, window, cx);
                }
            }))
            .on_action(cx.listener(|root, _: &FindNext, _, cx| {
                if let Some(id) = root.workspace.focused() {
                    root.find_in_pane(id, FindStep::Older, cx);
                }
            }))
            .on_action(cx.listener(|root, _: &FindPrevious, _, cx| {
                if let Some(id) = root.workspace.focused() {
                    root.find_in_pane(id, FindStep::Newer, cx);
                }
            }))
            .on_action(cx.listener(|root, _: &CloseFind, window, cx| {
                if let Some(id) = root.workspace.focused() {
                    root.close_find(id, window, cx);
                }
            }))
            .on_action(cx.listener(|root, _: &Copy, _, cx| {
                if let Some(pane) = root.workspace.focused().and_then(|id| root.panes.get(&id)) {
                    pane.terminal.update(cx, |terminal, _| terminal.copy());
                }
            }))
            .on_action(cx.listener(|root, _: &SelectAll, _, cx| {
                if let Some(pane) = root.workspace.focused().and_then(|id| root.panes.get(&id)) {
                    pane.terminal
                        .update(cx, |terminal, _| terminal.select_all());
                }
            }))
            .on_action(cx.listener(|root, _: &ClearBuffer, _, cx| {
                if let Some(pane) = root.workspace.focused().and_then(|id| root.panes.get(&id)) {
                    pane.terminal
                        .update(cx, |terminal, _| terminal.clear_above_cursor());
                }
            }))
            .on_action(cx.listener(|root, action: &ScrollTerminal, _, cx| {
                if let Some(pane) = root.workspace.focused().and_then(|id| root.panes.get(&id)) {
                    pane.terminal
                        .update(cx, |terminal, _| terminal.scroll_primary_screen(action.0));
                }
            }))
            .on_action(cx.listener(|root, _: &Paste, _, cx| {
                if let Some(id) = root.workspace.focused() {
                    root.paste_into_pane(id, cx);
                }
            }))
            .on_action(cx.listener(|root, _: &ToggleSidebar, _, cx| {
                root.toggle_sidebar(cx);
            }))
    }
}
