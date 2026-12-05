use super::Root;
use fief_core::protocol::SessionId;
use fief_external::terminal_input::ShellPathSyntax;
use fief_model::{terminal_input::shell_path_syntax, workspace::tabs::PaneId};
use gpui::{App, ClipboardItem, Context, ExternalPaths, Window};

#[derive(Default)]
pub(super) struct Clipboard {
    buffer: String,
}

impl Clipboard {
    pub(super) fn disconnected(&mut self) {
        self.buffer = String::new();
    }

    pub(super) fn receive_part(&mut self, text: &str, last: bool, cx: &mut App) {
        self.buffer.push_str(text);
        if last {
            let text = std::mem::take(&mut self.buffer);
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }
}

impl Root {
    pub(super) fn session_path_syntax(&self, session: &SessionId) -> ShellPathSyntax {
        shell_path_syntax(self.session_info(session))
    }

    pub(crate) fn paste_dropped_paths(
        &mut self,
        id: PaneId,
        paths: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_pane(id, window, cx);
        if let Some(pane) = self.panes.get(&id) {
            pane.terminal.update(cx, |terminal, _| {
                terminal.paste_paths(paths.paths(), |session| self.session_path_syntax(session));
            });
        }
    }

    pub(super) fn paste_into_pane(&self, id: PaneId, cx: &mut Context<Self>) {
        if let Some(item) = cx.read_from_clipboard()
            && let Some(pane) = self.panes.get(&id)
        {
            pane.terminal.update(cx, |terminal, _| {
                terminal
                    .paste_clipboard(item.entries(), |session| self.session_path_syntax(session));
            });
        }
    }
}
