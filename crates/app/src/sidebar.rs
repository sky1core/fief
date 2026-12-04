use super::{
    appearance::theme,
    icons::{Icon, icon},
    root::{Root, SessionTooltipTarget},
    widgets::{
        IconButtonStyle, badge_color, badge_mark, home_dir, icon_button, tooltip, truncated_label,
    },
};
use crate::theme::hsla;
use fief_core::{
    protocol::{AgentProgram, SessionId},
    theme::Theme,
};
use fief_model::{
    labels::{Badge, badge, session_row_labels, sidebar_group_labels},
    workspace::sidebar::{
        SidebarDropSide, SidebarEntry, SidebarGroup, SidebarGroupKey, SidebarItem,
    },
};
use gpui::{
    AppContext, ClickEvent, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    Render, SharedString, StatefulInteractiveElement, Styled, StyledText, Window, div,
    prelude::FluentBuilder, px, relative,
};
use std::rc::Rc;

const SIDEBAR_WIDTH: f32 = 240.;
const ROW_HEIGHT: f32 = 28.;

trait SidebarDrag: Clone + 'static {
    fn item(&self) -> SidebarItem<'_>;
    fn can_drop_on(&self, target: &Self) -> bool;
}

#[derive(Clone)]
struct GroupDrag(Rc<SidebarGroupKey<'static>>);

impl SidebarDrag for GroupDrag {
    fn item(&self) -> SidebarItem<'_> {
        SidebarItem::Group(&self.0)
    }

    fn can_drop_on(&self, target: &Self) -> bool {
        self.0 != target.0
    }
}

#[derive(Clone)]
struct SessionDrag {
    id: Rc<SessionId>,
    group: Rc<SidebarGroupKey<'static>>,
}

impl SidebarDrag for SessionDrag {
    fn item(&self) -> SidebarItem<'_> {
        SidebarItem::Session(&self.id)
    }

    fn can_drop_on(&self, target: &Self) -> bool {
        self.id != target.id && self.group == target.group
    }
}

struct SidebarPreview(SharedString);

impl Render for SidebarPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        div()
            .px_2()
            .py_1()
            .max_w(px(SIDEBAR_WIDTH))
            .rounded(px(6.))
            .border_1()
            .border_color(hsla(theme.accent))
            .bg(hsla(theme.chrome))
            .font_family(".SystemUIFont")
            .text_size(px(13.))
            .text_color(hsla(theme.text))
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .child(self.0.clone())
    }
}

fn drop_zone<D: SidebarDrag>(target: D, side: SidebarDropSide, cx: &Context<Root>) -> gpui::Div {
    let accent = hsla(theme(cx).accent);
    let can_drop = target.clone();
    div()
        .absolute()
        .left_0()
        .right_0()
        .border_color(accent.opacity(0.0))
        .map(|zone| match side {
            SidebarDropSide::Before => zone.top_0().h(px(ROW_HEIGHT / 2.)).border_t_2(),
            SidebarDropSide::After => zone.top(px(ROW_HEIGHT / 2.)).bottom_0().border_b_2(),
        })
        .drag_over(move |style, source: &D, _, _| {
            if source.can_drop_on(&can_drop) {
                style.border_color(accent)
            } else {
                style
            }
        })
        .on_drop(cx.listener(move |root, source: &D, _, cx| {
            if source.can_drop_on(&target) {
                root.move_sidebar_item(source.item(), target.item(), side, cx);
            }
        }))
}

pub(super) fn sidebar_branch_label(
    first_session: &SessionId,
    branch: &str,
    text: StyledText,
) -> gpui::Div {
    div()
        .debug_selector(|| format!("sidebar-branch-{first_session}-{branch}"))
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_ellipsis_middle()
        .child(text)
}

fn sidebar_badge(state: Badge, selector: &'static str, theme: &Theme) -> Option<gpui::Div> {
    let color = hsla(badge_color(&state, theme));
    let mark = badge_mark(&state, px(16.), theme);
    let label = state.label?;
    Some(
        div()
            .debug_selector(|| format!("{selector}-{label}"))
            .flex()
            .items_center()
            .flex_shrink_0()
            .gap_1()
            .whitespace_nowrap()
            .text_size(px(12.))
            .text_color(color)
            .children(mark)
            .child(label),
    )
}

impl Root {
    fn session_row(
        &self,
        entry: SidebarEntry<'_>,
        selected: bool,
        key: &Rc<SidebarGroupKey<'static>>,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = theme(cx);
        let info = entry.info;
        let has_tab = entry.tab.is_some();
        let name = entry.tab.and_then(|tab| tab.name.as_deref());
        let running = info.process.is_some();
        let (title, secondary) = session_row_labels(info, name);
        let title_color = if running || name.is_some() {
            theme.text
        } else {
            theme.text_muted
        };
        let agent_icon = match info.agent_program {
            Some(AgentProgram::Claude) => Some(("claude", Icon::Claude)),
            Some(AgentProgram::Codex) => Some(("codex", Icon::Codex)),
            None => None,
        };
        let id = Rc::new(info.id.clone());
        let drag = SessionDrag {
            id: id.clone(),
            group: key.clone(),
        };
        let select = id.clone();
        let element_id = SharedString::from(format!("session-{}", info.id));
        let preview = SharedString::from(title.to_owned());
        div()
            .id(element_id.clone())
            .debug_selector(|| element_id.to_string())
            .group(element_id.clone())
            .relative()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap_1()
            .mx_1()
            .pl(px(19.))
            .pr_2()
            .h(px(ROW_HEIGHT))
            .rounded(px(6.))
            .text_size(px(13.))
            .when(selected, |row| row.bg(hsla(theme.selected)))
            .hover(|row| row.bg(hsla(theme.raised)))
            .tooltip(Self::session_tooltip(
                SessionTooltipTarget::SidebarRow(info.id.clone()),
                cx,
            ))
            .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                root.select_session(select.as_ref().clone(), window, cx);
            }))
            .on_drag(drag.clone(), move |_, _, _, cx| {
                cx.new(|_| SidebarPreview(preview.clone()))
            })
            .child(div().size(px(16.)).flex_shrink_0().when_some(
                agent_icon,
                |slot, (name, glyph)| {
                    slot.debug_selector(|| format!("sidebar-agent-{}-{name}", info.id))
                        .child(icon(glyph, px(16.), theme.text_secondary))
                },
            ))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_1()
                    .overflow_hidden()
                    .child(
                        div()
                            .flex()
                            .max_w_full()
                            .flex_shrink_0()
                            .text_color(hsla(title_color))
                            .when(running, |label| label.font_weight(FontWeight::MEDIUM))
                            .child(truncated_label(title.to_owned())),
                    )
                    .when_some(secondary, |labels, secondary| {
                        labels.child(
                            div()
                                .flex()
                                .min_w_0()
                                .text_size(px(12.))
                                .text_color(hsla(theme.text_muted))
                                .child(truncated_label(secondary)),
                        )
                    }),
            )
            .children(sidebar_badge(badge(info), "sidebar-status", theme))
            .when(!has_tab, |row| {
                row.child(
                    div()
                        .debug_selector(|| format!("sidebar-no-tab-{}", info.id))
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_size(px(11.))
                        .text_color(hsla(theme.text_muted))
                        .child("No tab"),
                )
            })
            .child(drop_zone(drag.clone(), SidebarDropSide::Before, cx))
            .child(drop_zone(drag, SidebarDropSide::After, cx))
            .child(
                icon_button(
                    theme,
                    format!("close-session-{}", info.id),
                    Icon::Close,
                    IconButtonStyle::CompactRaised,
                    Some(if has_tab { "Close Tab" } else { "End Session" }),
                    cx.listener(move |root, _: &ClickEvent, window, cx| {
                        root.request_close_session(id.as_ref().clone(), window, cx);
                    }),
                )
                .opacity(0.0)
                .group_hover(element_id, |style| style.opacity(1.0)),
            )
    }

    fn sidebar_group(
        &self,
        group: SidebarGroup<'_>,
        focused: Option<&SessionId>,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let theme = theme(cx);
        let first = group.entries[0].info;
        let (name, branch) = sidebar_group_labels(first, home_dir(cx));
        let key = Rc::new(group.key.to_owned_key());
        let group_drag = GroupDrag(key.clone());
        let click_key = key.clone();
        let preview = SharedString::from(name.clone());
        let element_id = SharedString::from(format!("sidebar-group-{}", first.id));
        let count = group.entries.len();
        let header = div()
            .id(element_id.clone())
            .debug_selector(|| element_id.to_string())
            .flex()
            .items_center()
            .flex_shrink_0()
            .h(px(ROW_HEIGHT))
            .mx_1()
            .px_2()
            .gap_1()
            .rounded(px(6.))
            .text_size(px(12.))
            .text_color(hsla(theme.text_secondary))
            .hover(|row| row.bg(hsla(theme.raised)))
            .when_some(group.key.path(), |header, path| {
                header.tooltip(tooltip(path.display().to_string()))
            })
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.toggle_sidebar_group(&click_key, cx);
            }))
            .on_drag(group_drag.clone(), move |_, _, _, cx| {
                cx.new(|_| SidebarPreview(preview.clone()))
            })
            .child(icon(
                if group.collapsed {
                    Icon::ChevronRight
                } else {
                    Icon::ChevronDown
                },
                px(12.),
                theme.text_muted,
            ))
            .child(
                div()
                    .debug_selector(|| format!("sidebar-location-line-{}", first.id))
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_1()
                    .overflow_hidden()
                    .child(
                        div()
                            .debug_selector(|| format!("sidebar-location-{}-{name}", first.id))
                            .max_w(relative(if branch.is_some() { 0.6 } else { 1.0 }))
                            .flex_shrink_0()
                            .font_weight(FontWeight::SEMIBOLD)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(name),
                    )
                    .when_some(branch, |line, branch| {
                        let label = sidebar_branch_label(
                            &first.id,
                            &branch,
                            StyledText::new(branch.clone()),
                        );
                        line.child(icon(Icon::GitBranch, px(12.), theme.text_muted))
                            .child(label)
                    }),
            )
            .when(group.collapsed, |header| {
                header
                    .child(
                        div()
                            .debug_selector(|| format!("sidebar-count-{}-{count}", first.id))
                            .flex_shrink_0()
                            .text_color(hsla(theme.text_muted))
                            .child(count.to_string()),
                    )
                    .children(
                        group
                            .summary_badge()
                            .and_then(|badge| sidebar_badge(badge, "sidebar-summary", theme)),
                    )
            });
        div()
            .relative()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .child(header)
            .when(!group.collapsed, |container| {
                container.children(group.entries.into_iter().map(|entry| {
                    let selected = focused == Some(&entry.info.id);
                    self.session_row(entry, selected, &key, cx)
                }))
            })
            .child(drop_zone(group_drag.clone(), SidebarDropSide::Before, cx))
            .child(drop_zone(group_drag, SidebarDropSide::After, cx))
    }

    pub(super) fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        let groups = self.sidebar_groups();
        let focused = self.focused_tab_session();
        let list = div()
            .id("sessions")
            .debug_selector(|| "sidebar-sessions".into())
            .flex()
            .flex_col()
            .flex_1()
            .overflow_y_scroll()
            .pb_2()
            .when(groups.is_empty(), |list| {
                list.child(
                    div()
                        .px_3()
                        .pt_3()
                        .text_size(px(12.))
                        .text_color(hsla(theme.text_muted))
                        .child("No sessions are running."),
                )
            })
            .children(
                groups
                    .into_iter()
                    .map(|group| self.sidebar_group(group, focused, cx)),
            );
        div()
            .w(px(SIDEBAR_WIDTH))
            .flex_shrink_0()
            .h_full()
            .flex()
            .flex_col()
            .pt_2()
            .bg(hsla(theme.chrome))
            .border_r_1()
            .border_color(hsla(theme.border))
            .child(list)
    }
}
