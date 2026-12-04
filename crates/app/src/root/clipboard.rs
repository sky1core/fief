use super::Root;
use fief_external::terminal_input::{ShellPathSyntax, paths_for_paste};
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
    pub(super) fn pane_path_syntax(&self, id: PaneId, cx: &App) -> ShellPathSyntax {
        let session = self
            .panes
            .get(&id)
            .and_then(|pane| pane.terminal.read(cx).input_session())
            .and_then(|session| self.session_info(session));
        shell_path_syntax(session)
    }

    pub(crate) fn paste_dropped_paths(
        &mut self,
        id: PaneId,
        paths: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_pane(id, window, cx);
        if let Some(text) = paths_for_paste(paths.paths(), self.pane_path_syntax(id, cx))
            && let Some(pane) = self.panes.get(&id)
        {
            pane.terminal.update(cx, |pane, cx| pane.paste(&text, cx));
        }
    }

    pub(super) fn paste_into_pane(&self, id: PaneId, cx: &mut Context<Self>) {
        if let Some(item) = cx.read_from_clipboard()
            && let Some(pane) = self.panes.get(&id)
        {
            let syntax = self.pane_path_syntax(id, cx);
            pane.terminal.update(cx, |terminal, cx| {
                terminal.paste_clipboard(item.entries(), syntax, cx);
            });
        }
    }
}
