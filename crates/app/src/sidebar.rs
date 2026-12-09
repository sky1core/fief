use super::{
    appearance::theme,
    icons::{Icon, icon},
    root::{Root, RootRegion, SessionTooltipTarget},
    widgets::{
        IconButtonStyle, badge_color, badge_mark, home_dir, icon_button, tooltip, truncated_label,
    },
    working_spinner::{Layer, SpinnerClock, SpinnerOccluder},
};
use crate::theme::hsla;
use fief_core::{
    protocol::{AgentProgram, SessionId},
    theme::Theme,
};
use fief_model::{
    labels::{Badge, badge, git_head_label, session_row_labels, sidebar_group_labels},
    workspace::sidebar::{
        DEFAULT_SIDEBAR_WIDTH, SidebarDropSide, SidebarEntry, SidebarGroup, SidebarGroupKey,
        SidebarItem,
    },
};
use gpui::{
    AppContext, ClickEvent, Context, Entity, EntityId, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Render, ScrollHandle, SharedString, StatefulInteractiveElement, Styled,
    StyledText, Subscription, WeakEntity, Window, div, prelude::FluentBuilder, px, relative,
};
use std::path::Path;
use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
};

const ROW_HEIGHT: f32 = 28.;

trait SidebarDrag: Clone + 'static {
    fn item(&self) -> SidebarItem<'_>;
    fn can_drop_on(&self, target: &Self) -> bool;
}

#[derive(Clone, PartialEq, Eq)]
struct GroupDrag(Rc<SidebarGroupKey<'static>>);

impl SidebarDrag for GroupDrag {
    fn item(&self) -> SidebarItem<'_> {
        SidebarItem::Group(&self.0)
    }

    fn can_drop_on(&self, target: &Self) -> bool {
        self.0 != target.0
    }
}

#[derive(Clone, PartialEq, Eq)]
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
        let preview = div()
            .px_2()
            .py_1()
            .max_w(px(DEFAULT_SIDEBAR_WIDTH))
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
            .child(self.0.clone());
        SpinnerOccluder::new(preview, Layer::DragPreview, None)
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
    branch_text(text).debug_selector(|| format!("sidebar-branch-{first_session}-{branch}"))
}

fn branch_text(text: StyledText) -> gpui::Div {
    div()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_ellipsis_middle()
        .child(text)
}

fn sidebar_badge(state: &Badge, selector: &'static str, theme: &Theme) -> Option<gpui::Div> {
    let color = hsla(badge_color(state, theme));
    let mark = badge_mark(state, px(16.), theme, RootRegion::Sidebar, false);
    let label = state.label.clone()?;
    Some(
        div()
            .debug_selector(|| format!("{selector}-{label}"))
            .flex()
            .items_center()
            .min_w_0()
            .gap_1()
            .whitespace_nowrap()
            .text_size(px(12.))
            .text_color(color)
            .children(mark)
            .child(truncated_label(label)),
    )
}

#[derive(PartialEq, Eq)]
struct SessionRow {
    drag: SessionDrag,
    title: String,
    secondary: Option<String>,
    edited_branch: Option<String>,
    agent: Option<AgentProgram>,
    running: bool,
    named: bool,
    has_tab: bool,
    selected: bool,
    badge: Badge,
}

impl SessionRow {
    fn new(entry: SidebarEntry<'_>, selected: bool, key: &Rc<SidebarGroupKey<'static>>) -> Self {
        let info = entry.info;
        let name = entry.tab.and_then(|tab| tab.name.as_deref());
        let (title, secondary) = session_row_labels(info, name);
        Self {
            drag: SessionDrag {
                id: Rc::new(info.id.clone()),
                group: key.clone(),
            },
            title: title.to_owned(),
            secondary,
            edited_branch: key.edited_head(info).map(git_head_label),
            agent: info.agent_program,
            running: info.process.is_some(),
            named: name.is_some(),
            has_tab: entry.tab.is_some(),
            selected,
            badge: badge(info),
        }
    }

    fn element(&self, cx: &Context<Root>) -> impl IntoElement {
        let theme = theme(cx);
        let title_color = if self.running || self.named {
            theme.text
        } else {
            theme.text_muted
        };
        let agent_icon = match self.agent {
            Some(AgentProgram::Claude) => Some(("claude", Icon::Claude)),
            Some(AgentProgram::Codex) => Some(("codex", Icon::Codex)),
            None => None,
        };
        let drag = self.drag.clone();
        let id = drag.id.clone();
        let select = id.clone();
        let element_id = SharedString::from(format!("session-{id}"));
        let preview = SharedString::from(self.title.clone());
        let labels = div()
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap_1()
            .overflow_hidden()
            .when(self.agent.is_none() || self.named, |labels| {
                labels.child(
                    div()
                        .flex()
                        .max_w_full()
                        .flex_shrink_0()
                        .text_color(hsla(title_color))
                        .when(self.running, |label| label.font_weight(FontWeight::MEDIUM))
                        .child(truncated_label(self.title.clone())),
                )
            })
            .when_some(self.secondary.clone(), |labels, secondary| {
                labels.child(
                    div()
                        .flex()
                        .min_w_0()
                        .text_size(px(12.))
                        .text_color(hsla(theme.text_muted))
                        .child(truncated_label(secondary)),
                )
            });
        div()
            .id(element_id.clone())
            .debug_selector(|| element_id.to_string())
            .group(element_id.clone())
            .relative()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap_1()
            .pl(px(19.))
            .pr_2()
            .w_full()
            .h(px(ROW_HEIGHT))
            .rounded(px(6.))
            .text_size(px(13.))
            .when(self.selected, |row| row.bg(hsla(theme.selected)))
            .hover(|row| row.bg(hsla(theme.raised)))
            .tooltip(Root::session_tooltip(
                SessionTooltipTarget::SidebarRow(id.as_ref().clone()),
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
                    slot.debug_selector(|| format!("sidebar-agent-{id}-{name}"))
                        .child(icon(glyph, px(16.), theme.text_secondary))
                },
            ))
            .child(labels)
            .when_some(self.edited_branch.as_ref(), |row, branch| {
                row.child(
                    branch_text(StyledText::new(branch.clone()))
                        .debug_selector(|| format!("sidebar-edited-branch-{id}-{branch}"))
                        .flex_initial()
                        .max_w(relative(0.4))
                        .text_size(px(12.))
                        .text_color(hsla(theme.text_muted)),
                )
            })
            .children(sidebar_badge(&self.badge, "sidebar-status", theme))
            .when(!self.has_tab, |row| {
                row.child(
                    div()
                        .debug_selector(|| format!("sidebar-no-tab-{id}"))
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
                    format!("close-session-{id}"),
                    Icon::Close,
                    IconButtonStyle::CompactRaised,
                    Some(if self.has_tab {
                        "Close Tab"
                    } else {
                        "End Session"
                    }),
                    cx.listener(move |root, _: &ClickEvent, window, cx| {
                        root.request_close_session(id.as_ref().clone(), window, cx);
                    }),
                )
                .opacity(0.0)
                .group_hover(element_id, |style| style.opacity(1.0)),
            )
    }
}

#[derive(PartialEq, Eq)]
struct GroupHeader {
    drag: GroupDrag,
    first: SessionId,
    name: String,
    branch: Option<String>,
    collapsed: Option<(usize, Option<Badge>)>,
}

impl GroupHeader {
    fn new(group: &SidebarGroup<'_>, drag: GroupDrag, home: &Path) -> Self {
        let first = group.entries[0].info;
        let (name, branch) = sidebar_group_labels(first, home);
        Self {
            drag,
            first: first.id.clone(),
            name,
            branch,
            collapsed: group
                .collapsed
                .then(|| (group.entries.len(), group.summary_badge())),
        }
    }

    fn element(&self, cx: &Context<Root>) -> impl IntoElement {
        let theme = theme(cx);
        let click_key = self.drag.0.clone();
        let preview = SharedString::from(self.name.clone());
        let element_id = SharedString::from(format!("sidebar-group-{}", self.first));
        let first = &self.first;
        let name = self.name.clone();
        let branch = self.branch.clone();
        div()
            .id(element_id.clone())
            .debug_selector(|| element_id.to_string())
            .flex()
            .items_center()
            .flex_shrink_0()
            .w_full()
            .h(px(ROW_HEIGHT))
            .px_2()
            .gap_1()
            .rounded(px(6.))
            .text_size(px(12.))
            .text_color(hsla(theme.text_secondary))
            .hover(|row| row.bg(hsla(theme.raised)))
            .when_some(self.drag.0.path(), |header, path| {
                header.tooltip(tooltip(path.display().to_string()))
            })
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.toggle_sidebar_group(&click_key, cx);
            }))
            .on_drag(self.drag.clone(), move |_, _, _, cx| {
                cx.new(|_| SidebarPreview(preview.clone()))
            })
            .child(icon(
                if self.collapsed.is_some() {
                    Icon::ChevronRight
                } else {
                    Icon::ChevronDown
                },
                px(12.),
                theme.text_muted,
            ))
            .child(
                div()
                    .debug_selector(|| format!("sidebar-location-line-{}", first))
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_1()
                    .overflow_hidden()
                    .child(
                        div()
                            .debug_selector(|| format!("sidebar-location-{}-{name}", first))
                            .max_w(relative(if branch.is_some() { 0.6 } else { 1.0 }))
                            .flex_shrink_0()
                            .font_weight(FontWeight::SEMIBOLD)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(name),
                    )
                    .when_some(branch, |line, branch| {
                        let label =
                            sidebar_branch_label(first, &branch, StyledText::new(branch.clone()));
                        line.child(icon(Icon::GitBranch, px(12.), theme.text_muted))
                            .child(label)
                    }),
            )
            .when_some(self.collapsed.as_ref(), |header, (count, badge)| {
                header
                    .child(
                        div()
                            .debug_selector(|| format!("sidebar-count-{}-{count}", first))
                            .flex_shrink_0()
                            .text_color(hsla(theme.text_muted))
                            .child(count.to_string()),
                    )
                    .children(
                        badge
                            .as_ref()
                            .and_then(|badge| sidebar_badge(badge, "sidebar-summary", theme)),
                    )
            })
    }
}

#[derive(PartialEq, Eq)]
enum RowContent {
    Session(SessionRow),
    Group(GroupHeader),
}

struct SidebarRow {
    root: WeakEntity<Root>,
    content: RowContent,
}

impl Render for SidebarRow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        SpinnerClock::clear_view(cx.entity_id(), window, cx);
        self.root.upgrade().map_or_else(
            || div().into_any_element(),
            |root| {
                root.update(cx, |_, cx| match &self.content {
                    RowContent::Session(row) => row.element(cx).into_any_element(),
                    RowContent::Group(header) => header.element(cx).into_any_element(),
                })
            },
        )
    }
}

struct SidebarSection {
    drag: GroupDrag,
    header: Entity<SidebarRow>,
    rows: Vec<Entity<SidebarRow>>,
}

pub(crate) struct Sidebar {
    root: WeakEntity<Root>,
    sections: Vec<SidebarSection>,
    sessions: HashMap<Rc<SessionId>, Entity<SidebarRow>>,
    groups: HashMap<Rc<SidebarGroupKey<'static>>, Entity<SidebarRow>>,
    mounted: HashSet<EntityId>,
    scroll: ScrollHandle,
    theme: Option<&'static Theme>,
    _subscription: Subscription,
}

impl Sidebar {
    pub(crate) fn new(cx: &mut Context<Root>) -> Entity<Self> {
        let root = cx.entity();
        cx.new(|cx| Self {
            root: root.downgrade(),
            sections: Vec::new(),
            sessions: HashMap::new(),
            groups: HashMap::new(),
            mounted: HashSet::new(),
            scroll: ScrollHandle::new(),
            theme: None,
            _subscription: cx.observe(&root, |sidebar: &mut Self, root, cx| {
                let view = root.read(cx);
                if view.is_window_visible() && view.should_render_sidebar() {
                    sidebar.update_rows(&root, cx);
                    cx.notify();
                }
            }),
        })
    }

    pub(crate) fn reset_scroll(&self) {
        self.scroll.set_offset(Default::default());
    }

    fn row(
        &self,
        previous: Option<Entity<SidebarRow>>,
        content: RowContent,
        theme_changed: bool,
        cx: &mut Context<Self>,
    ) -> Entity<SidebarRow> {
        if let Some(row) = previous {
            if theme_changed || row.read(cx).content != content {
                row.update(cx, |row, cx| {
                    row.content = content;
                    cx.notify();
                });
            }
            row
        } else {
            cx.new(|_| SidebarRow {
                root: self.root.clone(),
                content,
            })
        }
    }

    fn update_rows(&mut self, root: &Entity<Root>, cx: &mut Context<Self>) {
        let groups = {
            let root = root.read(cx);
            let focused = root.focused_tab_session();
            root.sidebar_groups()
                .into_iter()
                .map(|group| {
                    let key = Rc::new(group.key.to_owned_key());
                    let header = GroupHeader::new(&group, GroupDrag(key.clone()), home_dir(cx));
                    let rows = if group.collapsed {
                        Vec::new()
                    } else {
                        group
                            .entries
                            .into_iter()
                            .map(|entry| {
                                let selected = focused == Some(&entry.info.id);
                                SessionRow::new(entry, selected, &key)
                            })
                            .collect()
                    };
                    (key, header, rows)
                })
                .collect::<Vec<_>>()
        };
        let current_theme = theme(cx);
        let theme_changed = !self
            .theme
            .is_some_and(|previous| std::ptr::eq(previous, current_theme));
        self.theme = Some(current_theme);
        let mut old_sessions = std::mem::take(&mut self.sessions);
        let mut old_groups = std::mem::take(&mut self.groups);
        self.mounted.clear();
        self.sections.clear();
        for (key, header, sessions) in groups {
            let drag = header.drag.clone();
            let header = self.row(
                old_groups.remove(&key),
                RowContent::Group(header),
                theme_changed,
                cx,
            );
            self.mounted.insert(header.entity_id());
            self.groups.insert(key, header.clone());
            let mut rows = Vec::new();
            for session in sessions {
                let id = session.drag.id.clone();
                let row = self.row(
                    old_sessions.remove(&id),
                    RowContent::Session(session),
                    theme_changed,
                    cx,
                );
                self.mounted.insert(row.entity_id());
                self.sessions.insert(id, row.clone());
                rows.push(row);
            }
            self.sections.push(SidebarSection { drag, header, rows });
        }
    }
}

impl Render for Sidebar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        SpinnerClock::retain_views(window, cx, |region, view| {
            region != RootRegion::Sidebar || self.mounted.contains(&view)
        });
        let root = self.root.upgrade();
        let theme = theme(cx);
        let row_style = div()
            .mx_1()
            .h(px(ROW_HEIGHT))
            .flex_shrink_0()
            .style()
            .clone();
        let sections = root.map(|root| {
            root.update(cx, |_, cx| {
                let cached_view = SpinnerClock::cache_views(window, cx);
                self.sections
                    .iter()
                    .map(|section| {
                        div()
                            .relative()
                            .flex()
                            .flex_col()
                            .flex_shrink_0()
                            .child(cached_view(section.header.clone(), row_style.clone()))
                            .children(
                                section
                                    .rows
                                    .iter()
                                    .map(|row| cached_view(row.clone(), row_style.clone())),
                            )
                            .child(drop_zone(section.drag.clone(), SidebarDropSide::Before, cx))
                            .child(drop_zone(section.drag.clone(), SidebarDropSide::After, cx))
                    })
                    .collect::<Vec<_>>()
            })
        });
        let list = div()
            .id("sessions")
            .debug_selector(|| "sidebar-sessions".into())
            .flex()
            .flex_col()
            .flex_1()
            .track_scroll(&self.scroll)
            .overflow_y_scroll()
            .pb_2()
            .when(self.sections.is_empty(), |list| {
                list.child(
                    div()
                        .px_3()
                        .pt_3()
                        .text_size(px(12.))
                        .text_color(hsla(theme.text_muted))
                        .child("No sessions are running."),
                )
            })
            .children(sections.into_iter().flatten());
        div()
            .size_full()
            .flex()
            .flex_col()
            .pt_2()
            .bg(hsla(theme.chrome))
            .border_r_1()
            .border_color(hsla(theme.border))
            .child(list)
    }
}
