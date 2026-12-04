use crate::{
    terminal_input::CopyDecision,
    workspace::{
        Workspace,
        tabs::{PaneId, TabId},
    },
};

#[derive(Clone, Copy)]
pub enum ContextMenuTarget {
    Pane(PaneId),
    Tab(PaneId, TabId),
}

impl ContextMenuTarget {
    pub fn pane(self) -> PaneId {
        match self {
            Self::Pane(pane) | Self::Tab(pane, _) => pane,
        }
    }

    pub fn kind(self, workspace: &Workspace) -> TargetKind {
        match self {
            Self::Pane(pane) => TargetKind::Pane {
                can_split: !workspace.is_floating(pane),
            },
            Self::Tab(..) => TargetKind::Tab,
        }
    }

    pub fn exists(self, workspace: &Workspace) -> bool {
        workspace.pane(self.pane()).is_some_and(|pane| match self {
            Self::Pane(_) => true,
            Self::Tab(_, tab) => pane.tabs().iter().any(|entry| entry.id() == tab),
        })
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
    Pane { can_split: bool },
    Tab,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Copy,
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
    copy: CopyDecision,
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
    match target {
        TargetKind::Pane { can_split } => vec![
            item("Copy", Copy, copy.menu_enabled()),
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
        ],
        TargetKind::Tab => vec![
            item("Rename Tab…", RenameTab, true),
            item("Close Tab", CloseTab, true),
            item("Close Other Tabs", CloseOtherTabs, tab_count > 1),
            item("Close Pane", ClosePane, true),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal_input::copy_decision;
    use fief_core::protocol::TerminalMode;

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
                TargetKind::Pane { can_split: true },
                false,
                copy_decision(false, true, TerminalMode::empty()),
                true,
                false,
                2
            )),
            [NewTab, SplitRight, SplitDown, CloseTab, ClosePane],
        );
        assert_eq!(
            enabled(menu_items(
                TargetKind::Pane { can_split: true },
                true,
                copy_decision(true, false, TerminalMode::empty()),
                true,
                false,
                2
            )),
            [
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
    fn pane_menu_allows_copy_of_a_selection_and_disables_clear_on_the_alternate_screen() {
        use Command::*;

        assert_eq!(
            enabled(menu_items(
                TargetKind::Pane { can_split: true },
                true,
                copy_decision(true, true, TerminalMode::empty()),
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
    fn pane_menu_allows_copy_when_the_program_receives_it() {
        assert!(
            enabled(menu_items(
                TargetKind::Pane { can_split: true },
                true,
                copy_decision(
                    true,
                    false,
                    TerminalMode::MOUSE_REPORT_CLICK | TerminalMode::DISAMBIGUATE_ESC_CODES
                ),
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
                TargetKind::Pane { can_split: true },
                true,
                copy_decision(true, false, TerminalMode::empty()),
                false,
                false,
                2
            ))
            .contains(&Command::Paste)
        );
    }

    #[test]
    fn tab_menu_can_close_other_tabs_only_if_there_are_multiple_tabs() {
        use Command::*;

        assert_eq!(
            enabled(menu_items(
                TargetKind::Tab,
                false,
                copy_decision(false, false, TerminalMode::empty()),
                false,
                false,
                1
            )),
            [RenameTab, CloseTab, ClosePane],
        );
        assert_eq!(
            enabled(menu_items(
                TargetKind::Tab,
                false,
                copy_decision(false, false, TerminalMode::empty()),
                false,
                false,
                2
            )),
            [RenameTab, CloseTab, CloseOtherTabs, ClosePane],
        );
    }
}
