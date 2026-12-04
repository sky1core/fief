use crate::text_field::TextField;
use fief_model::workspace::tabs::TabId;
use gpui::{AppContext, Context, Entity, Focusable, Subscription, Window};

use super::Root;

#[derive(Default)]
pub(super) struct RenameEditor(Option<TabRename>);

struct TabRename {
    tab: TabId,
    field: Entity<TextField>,
    _blur: Subscription,
}

impl Root {
    pub(crate) fn tab_name_editor(&self, tab: TabId) -> Option<&Entity<TextField>> {
        self.tab_rename
            .0
            .as_ref()
            .filter(|edit| edit.tab == tab)
            .map(|edit| &edit.field)
    }

    pub(super) fn cancel_rename_of_closed_tab(
        &mut self,
        tab: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .tab_rename
            .0
            .as_ref()
            .is_some_and(|edit| edit.tab == tab)
        {
            self.finish_tab_rename(false, window, cx);
        }
    }

    pub(crate) fn start_tab_rename(
        &mut self,
        tab: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((pane, _)) = self.workspace.tab_location(tab) else {
            return;
        };
        if let Some(edit) = &self.tab_rename.0
            && edit.tab == tab
        {
            window.focus(&edit.field.focus_handle(cx), cx);
            return;
        }
        self.finish_tab_rename(true, window, cx);
        self.activate_tab(pane, tab, window, cx);
        let name = self
            .workspace
            .pane(pane)
            .expect("pane exists")
            .active_tab()
            .name
            .as_deref();
        let field = cx.new(|cx| TextField::new("Tab name", name.unwrap_or(""), None, window, cx));
        field.update(cx, TextField::select_all);
        let focus = field.focus_handle(cx);
        let blur = cx.on_blur(&focus, window, |root, window, cx| {
            root.finish_tab_rename(true, window, cx);
        });
        self.tab_rename.0 = Some(TabRename {
            tab,
            field,
            _blur: blur,
        });
        window.focus(&focus, cx);
        cx.notify();
    }

    pub(super) fn finish_tab_rename(
        &mut self,
        commit: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(edit) = self.tab_rename.0.take() else {
            return;
        };
        if commit
            && self
                .workspace
                .rename_tab(edit.tab, edit.field.read(cx).text())
        {
            self.save_later(cx);
        }
        if edit.field.focus_handle(cx).is_focused(window) {
            if let Some(pane) = self.workspace.focused() {
                self.focus_pane(pane, window, cx);
            } else {
                window.focus(&self.focus, cx);
            }
        }
        cx.notify();
    }
}
