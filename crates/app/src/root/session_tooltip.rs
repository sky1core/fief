use super::Root;
use crate::widgets::{home_dir, tooltip_body};
use fief_core::protocol::SessionId;
use fief_model::{
    labels::{badge, program_title, session_row_labels, session_tooltip_text, sidebar_location},
    workspace::tabs::{TabId, TabState},
};
use gpui::{AnyView, App, AppContext, Context, IntoElement, Render, WeakEntity, Window, div};

#[derive(Clone)]
pub(crate) enum SessionTooltipTarget {
    Tab(TabId),
    SidebarRow(SessionId),
}

struct SessionTooltip {
    root: WeakEntity<Root>,
    target: SessionTooltipTarget,
}

impl Root {
    pub(crate) fn session_tooltip(
        target: SessionTooltipTarget,
        cx: &Context<Self>,
    ) -> impl Fn(&mut Window, &mut App) -> AnyView + use<> {
        let root = cx.weak_entity();
        move |_, cx| {
            cx.new(|_| SessionTooltip {
                root: root.clone(),
                target: target.clone(),
            })
            .into()
        }
    }
}

impl SessionTooltip {
    fn label(&self, cx: &App) -> Option<String> {
        let root = self.root.upgrade()?;
        let root = root.read(cx);
        let home = home_dir(cx);
        match &self.target {
            SessionTooltipTarget::Tab(id) => {
                let (_, tab) = root.workspace.tabs().find(|(_, tab)| tab.id() == *id)?;
                let info = root.session_info(&tab.session);
                let cwd = tab.restore.as_ref().map(|restore| restore.cwd.as_path());
                let title =
                    info.map(|info| program_title(info).unwrap_or_else(|| info.shell.clone()));
                let status = info.map(badge);
                let state_label = match &tab.state {
                    TabState::Live => status.as_ref().and_then(|state| state.label.as_deref()),
                    TabState::Waiting | TabState::Creating => Some("Waiting for shell"),
                    TabState::Failed(_) => Some("Shell failed"),
                };
                Some(session_tooltip_text(
                    cwd,
                    home,
                    info.and_then(|info| info.git.as_ref().map(|git| &git.head)),
                    title.as_deref(),
                    state_label,
                ))
            }
            SessionTooltipTarget::SidebarRow(session) => {
                let info = root.session_info(session)?;
                let name = root
                    .workspace
                    .tabs()
                    .find(|(_, tab)| &tab.session == session)
                    .and_then(|(_, tab)| tab.name.as_deref());
                let (title, _) = session_row_labels(info, name);
                let status = badge(info);
                let (cwd, git) = sidebar_location(info);
                Some(session_tooltip_text(
                    cwd,
                    home,
                    git.map(|git| &git.head),
                    Some(title),
                    status.label.as_deref(),
                ))
            }
        }
    }
}

impl Render for SessionTooltip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
        match self.label(cx) {
            Some(label) => tooltip_body(&label, cx).into_any_element(),
            None => div().into_any_element(),
        }
    }
}
