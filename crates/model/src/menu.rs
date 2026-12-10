use crate::workspace::{
    Workspace,
    tabs::{PaneId, TabId},
};

use fief_core::protocol::SessionId;

#[derive(Clone)]
pub enum ContextMenuTarget {
    Pane(PaneId),
    Tab(PaneId, TabId),
    Session(SessionId),
}

impl ContextMenuTarget {
    pub fn pane(&self) -> Option<PaneId> {
        match self {
            Self::Pane(pane) | Self::Tab(pane, _) => Some(*pane),
            Self::Session(_) => None,
        }
    }

    pub fn session<'a>(&'a self, workspace: &'a Workspace) -> Option<&'a SessionId> {
        match self {
            Self::Pane(pane) => Some(&workspace.pane(*pane)?.active_tab().session),
            Self::Tab(pane, tab) => workspace
                .pane(*pane)?
                .tabs()
                .iter()
                .find(|entry| entry.id() == *tab)
                .map(|entry| &entry.session),
            Self::Session(session) => Some(session),
        }
    }

    pub fn kind(&self, workspace: &Workspace, has_session_id: bool) -> TargetKind {
        match self {
            Self::Pane(pane) => TargetKind::Pane {
                can_split: !workspace.is_floating(*pane),
                has_session_id,
            },
            Self::Tab(..) => TargetKind::Tab { has_session_id },
            Self::Session(_) => TargetKind::Session { has_session_id },
        }
    }

    pub fn exists(&self, workspace: &Workspace, has_session_id: bool) -> bool {
        match self {
            Self::Pane(pane) => workspace.pane(*pane).is_some(),
            Self::Tab(..) => self.session(workspace).is_some(),
            Self::Session(_) => has_session_id,
        }
    }
}

#[derive(Clone, Copy)]
pub enum ClipboardKind {
    Empty,
    Text,
    Image,
}

impl ClipboardKind {
    pub fn can_paste(self, has_foreground_program: bool) -> bool {
        match self {
            Self::Empty => false,
            Self::Text => true,
            Self::Image => has_foreground_program,
        }
    }
}

#[derive(Clone, Copy)]
pub enum TargetKind {
    Pane {
        can_split: bool,
        has_session_id: bool,
    },
    Tab {
        has_session_id: bool,
    },
    Session {
        has_session_id: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Copy,
    CopySessionId,
    Paste,
    SelectAll,
    Find,
    ClearBuffer,
    NewTab,
    SplitRight,
    SplitDown,
    RenameTab,
    CloseTab,
    CloseOtherTabs,
    ClosePane,
}

pub enum Item {
    Command {
        label: &'static str,
        command: Command,
        enabled: bool,
    },
    Separator,
}

pub fn menu_items(
    target: TargetKind,
    attached: bool,
    can_paste: bool,
    alternate_screen: bool,
    tab_count: usize,
) -> Vec<Item> {
    use Command::*;

    let item = |label, command, enabled| Item::Command {
        label,
        command,
        enabled,
    };
    let copy_id = || item("Copy Session ID", CopySessionId, true);
    match target {
        TargetKind::Pane {
            can_split,
            has_session_id,
        } => {
            let mut items = vec![item("Copy", Copy, attached)];
            if has_session_id {
                items.push(copy_id());
            }
            items.extend([
                item("Paste", Paste, attached && can_paste),
                item("Select All", SelectAll, attached),
                Item::Separator,
                item("Find…", Find, attached),
                item("Clear Buffer", ClearBuffer, attached && !alternate_screen),
                Item::Separator,
                item("New Tab", NewTab, true),
                item("Split Right", SplitRight, can_split),
                item("Split Down", SplitDown, can_split),
                Item::Separator,
                item("Close Tab", CloseTab, true),
                item("Close Pane", ClosePane, true),
            ]);
            items
        }
        TargetKind::Tab { has_session_id } => {
            let mut items = vec![item("Rename Tab…", RenameTab, true)];
            if has_session_id {
                items.push(copy_id());
            }
            items.extend([
                item("Close Tab", CloseTab, true),
                item("Close Other Tabs", CloseOtherTabs, tab_count > 1),
                item("Close Pane", ClosePane, true),
            ]);
            items
        }
        TargetKind::Session { has_session_id } => {
            has_session_id.then(copy_id).into_iter().collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enabled(items: Vec<Item>) -> Vec<Command> {
        items
            .into_iter()
            .filter_map(|item| match item {
                Item::Command {
                    command,
                    enabled: true,
                    ..
                } => Some(command),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn pane_menu_requires_an_attachment_for_terminal_commands() {
        use Command::*;

        assert_eq!(
            enabled(menu_items(
                TargetKind::Pane {
                    can_split: true,
                    has_session_id: false
                },
                false,
                true,
                false,
                2
            )),
            [NewTab, SplitRight, SplitDown, CloseTab, ClosePane],
        );
        assert_eq!(
            enabled(menu_items(
                TargetKind::Pane {
                    can_split: true,
                    has_session_id: false
                },
                true,
                true,
                false,
                2
            )),
            [
                Copy,
                Paste,
                SelectAll,
                Find,
                ClearBuffer,
                NewTab,
                SplitRight,
                SplitDown,
                CloseTab,
                ClosePane
            ],
        );
    }

    #[test]
    fn pane_menu_allows_copy_and_disables_clear_on_the_alternate_screen() {
        use Command::*;

        assert_eq!(
            enabled(menu_items(
                TargetKind::Pane {
                    can_split: true,
                    has_session_id: false
                },
                true,
                true,
                true,
                2
            )),
            [
                Copy, Paste, SelectAll, Find, NewTab, SplitRight, SplitDown, CloseTab, ClosePane
            ],
        );
    }

    #[test]
    fn pane_menu_allows_copy_with_an_empty_clipboard() {
        assert!(
            enabled(menu_items(
                TargetKind::Pane {
                    can_split: true,
                    has_session_id: false
                },
                true,
                false,
                false,
                1,
            ))
            .contains(&Command::Copy)
        );
    }

    #[test]
    fn pane_menu_disables_paste_without_pasteable_clipboard_content() {
        assert!(
            !enabled(menu_items(
                TargetKind::Pane {
                    can_split: true,
                    has_session_id: false
                },
                true,
                false,
                false,
                2
            ))
            .contains(&Command::Paste)
        );
    }

    #[test]
    fn pane_menu_offers_the_session_id_only_when_known() {
        use Command::*;

        for attached in [false, true] {
            assert_eq!(
                enabled(menu_items(
                    TargetKind::Pane {
                        can_split: false,
                        has_session_id: true
                    },
                    attached,
                    false,
                    false,
                    1
                ))[..2],
                if attached {
                    [Copy, CopySessionId]
                } else {
                    [CopySessionId, NewTab]
                },
            );
        }
        assert!(
            !enabled(menu_items(
                TargetKind::Pane {
                    can_split: true,
                    has_session_id: false
                },
                true,
                true,
                false,
                1
            ))
            .contains(&CopySessionId)
        );
    }

    #[test]
    fn tab_menu_can_close_other_tabs_only_if_there_are_multiple_tabs() {
        use Command::*;

        assert_eq!(
            enabled(menu_items(
                TargetKind::Tab {
                    has_session_id: false
                },
                false,
                false,
                false,
                1
            )),
            [RenameTab, CloseTab, ClosePane],
        );
        assert_eq!(
            enabled(menu_items(
                TargetKind::Tab {
                    has_session_id: false
                },
                false,
                false,
                false,
                2
            )),
            [RenameTab, CloseTab, CloseOtherTabs, ClosePane],
        );
    }
}
