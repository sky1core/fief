use super::Root;
use crate::text_field::TextFieldEvent;
use crate::{
    appearance::theme,
    icons::Icon,
    text_field::TextField,
    widgets::{IconButtonStyle, icon_button},
};
use crate::{
    theme::{hsla, popover_shadow},
    working_spinner::{Layer, SpinnerOccluder},
};
use fief_core::protocol::FindStep;
use fief_core::protocol::{ClientMessage, SelectAction, SessionId};
use fief_model::find::{FindAction, PendingFinds};
use fief_model::{
    find::{FindState, FindStatus},
    workspace::{tabs::PaneId, tabs::TabState},
};
use gpui::{
    App, AppContext, ClickEvent, Context, Entity, Focusable, InteractiveElement, IntoElement,
    ParentElement, Styled, Subscription, Window, div, prelude::FluentBuilder, px,
};

struct FindBar {
    field: Entity<TextField>,
    state: FindState,
    refinement: Option<(SessionId, String)>,
    _subscription: Subscription,
}

#[derive(Default)]
pub(super) struct FindSlot(Option<FindBar>);

impl FindSlot {
    pub(super) fn switch_session(&mut self, session: &SessionId) {
        if let Some(bar) = &mut self.0 {
            if bar
                .refinement
                .as_ref()
                .is_some_and(|(pending, _)| pending != session)
            {
                bar.refinement = None;
            }
            bar.state.switch_session(session);
        }
    }

    pub(super) fn reset_result(&mut self) {
        if let Some(bar) = &mut self.0 {
            bar.state.status = FindStatus::Idle;
            bar.refinement = None;
        }
    }

    pub(super) fn visible_focus(&self, cx: &App) -> Option<gpui::FocusHandle> {
        self.0
            .as_ref()
            .filter(|bar| bar.state.visible)
            .map(|bar| bar.field.focus_handle(cx))
    }
}

#[derive(Default)]
pub(super) struct FindRequests(PendingFinds);

impl FindRequests {
    pub(super) fn clear(&mut self) {
        self.0.clear();
    }
}

impl Root {
    pub(crate) fn find_overlay(&self, id: PaneId, cx: &Context<Self>) -> Option<impl IntoElement> {
        self.panes[&id]
            .find
            .0
            .as_ref()
            .filter(|bar| bar.state.visible)
            .map(|bar| self.render_find_bar(id, bar, cx))
    }

    pub(super) fn open_find(&mut self, id: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        let view = self.panes.get_mut(&id).expect("pane has a view");
        let bar = view.find.0.get_or_insert_with(|| {
            let field = cx.new(|cx| TextField::new("Find", "", Some(Icon::Search), window, cx));
            let subscription = cx.subscribe_in(
                &field,
                window,
                move |root, _, event, window, cx| match event {
                    TextFieldEvent::Changed => root.find_in_pane(id, FindStep::Refine, cx),
                    TextFieldEvent::Focused => root.pane_did_focus(id, window, cx),
                },
            );
            FindBar {
                field,
                state: FindState::new(
                    self.workspace
                        .pane(id)
                        .expect("view has a pane")
                        .active_tab()
                        .session
                        .clone(),
                ),
                refinement: None,
                _subscription: subscription,
            }
        });
        bar.state.visible = true;
        window.focus(&bar.field.focus_handle(cx), cx);
        bar.field.update(cx, TextField::select_all);
        cx.notify();
    }

    pub(crate) fn close_find(&mut self, id: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(bar) = self
            .panes
            .get_mut(&id)
            .and_then(|view| view.find.0.as_mut())
            && bar.state.visible
        {
            bar.state.visible = false;
            self.focus_pane(id, window, cx);
        }
    }

    pub(super) fn find_in_pane(&mut self, id: PaneId, step: FindStep, cx: &mut Context<Self>) {
        let Some(bar) = self
            .panes
            .get_mut(&id)
            .and_then(|view| view.find.0.as_mut())
        else {
            return;
        };
        let was_visible = bar.state.visible;
        let showed_no_match =
            was_visible && bar.state.status == (FindStatus::Result { found: false });
        let query = bar.field.read(cx).text();
        let live_session = self
            .shared
            .sessions_listed()
            .then(|| self.workspace.pane(id).map(|pane| pane.active_tab()))
            .flatten()
            .filter(|tab| tab.state == TabState::Live && !self.closing.contains(&tab.session))
            .map(|tab| &tab.session);
        match bar.state.search(query, step, live_session) {
            FindAction::Skip => return,
            FindAction::Redraw => bar.refinement = None,
            FindAction::ClearSelection { session } => {
                bar.refinement = None;
                self.shared.send(ClientMessage::Select {
                    session,
                    action: SelectAction::Clear,
                });
            }
            FindAction::Search { session } if step == FindStep::Refine => {
                if bar
                    .refinement
                    .replace((session, query.to_owned()))
                    .is_none()
                {
                    let root = cx.weak_entity();
                    cx.defer(move |cx| {
                        let _ = root.update(cx, |root, _| root.send_pending_refinement(id));
                    });
                }
            }
            FindAction::Search { session } => {
                let query = query.to_owned();
                let redraw = was_visible != bar.state.visible || showed_no_match;
                self.send_pending_refinement(id);
                self.send_find(id, session, query, step);
                if redraw {
                    cx.notify();
                }
                return;
            }
        }
        if was_visible != bar.state.visible || showed_no_match {
            cx.notify();
        }
    }

    fn send_pending_refinement(&mut self, id: PaneId) {
        if let Some((session, query)) = self
            .panes
            .get_mut(&id)
            .and_then(|view| view.find.0.as_mut())
            .and_then(|bar| bar.refinement.take())
            && !self.closing.contains(&session)
        {
            self.send_find(id, session, query, FindStep::Refine);
        }
    }

    fn send_find(&mut self, id: PaneId, session: SessionId, query: String, step: FindStep) {
        self.find_requests.0.request(session.clone(), id);
        self.shared.send(ClientMessage::Find {
            session,
            query,
            step,
        });
    }

    pub(super) fn apply_find_result(
        &mut self,
        session: &SessionId,
        found: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.find_requests.0.complete(session) else {
            return;
        };
        if let Some(bar) = self
            .panes
            .get_mut(&id)
            .and_then(|view| view.find.0.as_mut())
            && bar.refinement.is_none()
            && bar.state.apply_result(session, found)
            && !found
            && bar.state.visible
        {
            cx.notify();
        }
    }

    fn render_find_bar(&self, id: PaneId, bar: &FindBar, cx: &Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        let not_found = bar.state.status == (FindStatus::Result { found: false })
            && !bar.field.read(cx).text().is_empty();
        let on_step = |step| {
            let focus = bar.field.focus_handle(cx);
            cx.listener(move |root, _: &ClickEvent, window, cx| {
                if !root.pane_is_focused(id) {
                    window.focus(&focus, cx);
                }
                root.find_in_pane(id, step, cx);
            })
        };
        let layer = if self.is_floating_pane(id) {
            Layer::FloatingFind
        } else {
            Layer::SplitFind
        };
        let bar = div()
            .debug_selector(|| format!("find-bar-{}", id.0))
            .w_full()
            .max_w(px(320.))
            .occlude()
            .when(self.is_floating_pane(id), |bar| {
                bar.on_drop(Self::floating_pane_drop_listener(id, cx))
            })
            .overflow_hidden()
            .key_context("FindBar")
            .flex()
            .items_center()
            .gap_1()
            .p_1()
            .rounded(px(8.))
            .border_1()
            .border_color(hsla(theme.border_strong))
            .shadow(popover_shadow(theme))
            .bg(hsla(theme.raised))
            .text_size(px(12.))
            .child(div().flex_1().min_w(px(88.)).child(bar.field.clone()))
            .when(not_found, |bar| {
                bar.child(
                    div()
                        .debug_selector(|| format!("find-not-found-{}", id.0))
                        .min_w_0()
                        .truncate()
                        .text_color(hsla(theme.error))
                        .child("Not found"),
                )
            })
            .child(icon_button(
                theme,
                format!("find-next-{}", id.0),
                Icon::ChevronUp,
                IconButtonStyle::Raised,
                Some("Find Next  ⌘G"),
                on_step(FindStep::Older),
            ))
            .child(icon_button(
                theme,
                format!("find-previous-{}", id.0),
                Icon::ChevronDown,
                IconButtonStyle::Raised,
                Some("Find Previous  ⇧⌘G"),
                on_step(FindStep::Newer),
            ))
            .child(icon_button(
                theme,
                format!("find-close-{}", id.0),
                Icon::Close,
                IconButtonStyle::Raised,
                Some("Close Find  Esc"),
                cx.listener(move |root, _: &ClickEvent, window, cx| {
                    root.close_find(id, window, cx)
                }),
            ));
        SpinnerOccluder::new(bar, layer, None)
    }
}
