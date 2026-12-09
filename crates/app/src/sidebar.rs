use super::{
    appearance::theme,
    icons::{Icon, icon},
    root::{Root, RootRegion, SessionTooltipTarget},
    widgets::{IconButtonStyle, badge_mark, home_dir, icon_button, tooltip},
    working_spinner::{Layer, SpinnerClock, SpinnerOccluder},
};
use crate::theme::hsla;
use fief_core::{
    protocol::{AgentProgram, SessionId},
    theme::Theme,
};
use fief_model::{
    labels::{Badge, badge, git_head_label, sidebar_branch_git, sidebar_group_label},
    menu::ContextMenuTarget,
    pull_requests::PullRequestKey,
    workspace::sidebar::{
        DEFAULT_SIDEBAR_WIDTH, SidebarDropSide, SidebarEntry, SidebarGroup, SidebarGroupKey,
        SidebarItem,
    },
};
use gpui::{
    AppContext, ClickEvent, Context, Entity, EntityId, FontWeight, InteractiveElement, IntoElement,
    MouseButton, MouseDownEvent, ParentElement, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, StyledText, Subscription, WeakEntity, Window, div,
    prelude::FluentBuilder, px,
};
use std::path::{Path, PathBuf};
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
        .flex_initial()
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_ellipsis_middle()
        .child(text)
}

fn sidebar_summary_mark(state: &Badge, theme: &Theme) -> Option<gpui::Div> {
    let label = state.label.as_deref()?;
    let mark = badge_mark(state, px(16.), theme, RootRegion::Sidebar, false)?;
    Some(
        div()
            .debug_selector(|| format!("sidebar-summary-{label}"))
            .flex()
            .flex_shrink_0()
            .items_center()
            .child(mark),
    )
}

#[derive(PartialEq, Eq)]
struct SessionRow {
    drag: SessionDrag,
    branch: Option<String>,
    pull_request_key: Option<PullRequestKey>,
    pull_request: Option<u64>,
    agent: Option<AgentProgram>,
    has_tab: bool,
    has_session_id: bool,
    selected: bool,
    tooltips_shown: bool,
    badge: Badge,
}

impl SessionRow {
    fn new(
        entry: SidebarEntry<'_>,
        selected: bool,
        key: &Rc<SidebarGroupKey<'static>>,
        root: &Root,
        missing: &mut Vec<PullRequestKey>,
    ) -> Self {
        let info = entry.info;
        let git = sidebar_branch_git(info);
        let pull_request_key = git.and_then(PullRequestKey::for_git);
        let pull_request = pull_request_key.as_ref().and_then(|key| {
            if root.sidebar_pull_request_needs_lookup(key) {
                missing.push(key.clone());
            }
            root.sidebar_pull_request(key)
        });
        Self {
            drag: SessionDrag {
                id: Rc::new(info.id.clone()),
                group: key.clone(),
            },
            branch: git.map(|git| git_head_label(&git.head)),
            pull_request_key,
            pull_request,
            agent: info.agent_program,
            has_tab: entry.tab.is_some(),
            has_session_id: info.agent_session_id.is_some(),
            selected,
            tooltips_shown: !root.context_menu_open(),
            badge: Badge {
                label: None,
                ..badge(info)
            },
        }
    }

    fn element(
        &self,
        hovered: bool,
        on_hover: impl Fn(&bool, &mut Window, &mut gpui::App) + 'static,
        cx: &Context<Root>,
    ) -> impl IntoElement {
        let theme = theme(cx);
        let text_color = if self.has_tab {
            theme.text
        } else {
            theme.text_muted
        };
        let (icon_name, glyph) = match self.agent {
            Some(AgentProgram::Claude) => ("claude", Icon::Claude),
            Some(AgentProgram::Codex) => ("codex", Icon::Codex),
            None => ("shell", Icon::Shell),
        };
        let drag = self.drag.clone();
        let id = drag.id.clone();
        let select = id.clone();
        let menu_session = id.clone();
        let element_id = SharedString::from(format!("session-{id}"));
        let preview = SharedString::from(self.branch.clone().unwrap_or_default());
        let trailing = if hovered {
            Some(
                icon_button(
                    theme,
                    format!("close-session-{id}"),
                    Icon::Close,
                    IconButtonStyle::CompactRaised,
                    self.tooltips_shown.then_some(if self.has_tab {
                        "Close Tab"
                    } else {
                        "End Session"
                    }),
                    cx.listener(move |root, _: &ClickEvent, window, cx| {
                        root.request_close_session(id.as_ref().clone(), window, cx);
                    }),
                )
                .into_any_element(),
            )
        } else {
            badge_mark(&self.badge, px(16.), theme, RootRegion::Sidebar, false).map(|mark| {
                div()
                    .debug_selector(|| format!("sidebar-status-{id}"))
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(18.))
                    .flex_shrink_0()
                    .child(mark)
                    .into_any_element()
            })
        };

        div()
            .id(element_id.clone())
            .debug_selector(|| element_id.to_string())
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
            .on_hover(on_hover)
            .when(self.tooltips_shown, |row| {
                row.tooltip(Root::session_tooltip(
                    SessionTooltipTarget::SidebarRow(select.as_ref().clone()),
                    cx,
                ))
            })
            .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                root.select_session(select.as_ref().clone(), window, cx);
            }))
            .when(self.has_session_id, |row| {
                row.on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |root, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        root.open_context_menu(
                            ContextMenuTarget::Session(menu_session.as_ref().clone()),
                            event.position,
                            window,
                            cx,
                        );
                    }),
                )
            })
            .on_drag(drag.clone(), move |_, _, _, cx| {
                cx.new(|_| SidebarPreview(preview.clone()))
            })
            .child(
                div()
                    .debug_selector(|| format!("sidebar-icon-{}-{icon_name}", drag.id))
                    .size(px(16.))
                    .flex_shrink_0()
                    .child(icon(glyph, px(16.), text_color)),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .text_color(hsla(text_color))
                    .when_some(self.branch.as_deref(), |labels, branch| {
                        labels.child(sidebar_branch_label(
                            &drag.id,
                            branch,
                            StyledText::new(branch.to_owned()),
                        ))
                    })
                    .when_some(self.pull_request, |labels, number| {
                        labels.child(
                            div()
                                .debug_selector(|| format!("sidebar-pr-{}-{number}", drag.id))
                                .flex_shrink_0()
                                .pl_1()
                                .whitespace_nowrap()
                                .child(format!("#{number}")),
                        )
                    }),
            )
            .child(drop_zone(drag.clone(), SidebarDropSide::Before, cx))
            .child(drop_zone(drag, SidebarDropSide::After, cx))
            .children(trailing)
    }
}

#[derive(PartialEq, Eq)]
struct GroupHeader {
    drag: GroupDrag,
    first: SessionId,
    name: String,
    path: Option<PathBuf>,
    tooltips_shown: bool,
    collapsed: Option<(usize, Option<Badge>)>,
}

impl GroupHeader {
    fn new(group: &SidebarGroup<'_>, drag: GroupDrag, home: &Path, tooltips_shown: bool) -> Self {
        let first = group.entries[0].info;
        let name = sidebar_group_label(first, home);
        Self {
            drag,
            first: first.id.clone(),
            name,
            path: group.display_path().map(Path::to_path_buf),
            tooltips_shown,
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
        let tooltip_text = [
            self.path.as_ref().map(|path| path.display().to_string()),
            self.collapsed
                .as_ref()
                .and_then(|(_, badge)| badge.as_ref()?.label.clone()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n");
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
            .when(self.tooltips_shown && !tooltip_text.is_empty(), |header| {
                header.tooltip(tooltip(tooltip_text))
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
                    .debug_selector(|| format!("sidebar-location-{first}-{name}"))
                    .flex_1()
                    .min_w_0()
                    .font_weight(FontWeight::SEMIBOLD)
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(name),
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
                            .and_then(|badge| sidebar_summary_mark(badge, theme)),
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
    hovered: bool,
}

impl Render for SidebarRow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        SpinnerClock::clear_view(cx.entity_id(), window, cx);
        let on_hover = cx.listener(|row, hovered: &bool, _, cx| {
            if row.hovered != *hovered {
                row.hovered = *hovered;
                cx.notify();
            }
        });
        self.root.upgrade().map_or_else(
            || div().into_any_element(),
            |root| {
                root.update(cx, |_, cx| match &self.content {
                    RowContent::Session(row) => {
                        row.element(self.hovered, on_hover, cx).into_any_element()
                    }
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
                hovered: false,
            })
        }
    }

    pub(crate) fn set_pull_request(
        &self,
        key: &PullRequestKey,
        number: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        for row in self.sessions.values() {
            if matches!(&row.read(cx).content, RowContent::Session(session)
                if session.pull_request_key.as_ref() == Some(key) && session.pull_request != number)
            {
                row.update(cx, |row, cx| {
                    if let RowContent::Session(session) = &mut row.content {
                        session.pull_request = number;
                        cx.notify();
                    }
                });
            }
        }
    }

    fn update_rows(&mut self, root: &Entity<Root>, cx: &mut Context<Self>) {
        let mut missing = Vec::new();
        let groups = {
            let root = root.read(cx);
            let focused = root.focused_tab_session();
            root.sidebar_groups()
                .into_iter()
                .map(|group| {
                    let key = Rc::new(group.key.to_owned_key());
                    let header = GroupHeader::new(
                        &group,
                        GroupDrag(key.clone()),
                        home_dir(cx),
                        !root.context_menu_open(),
                    );
                    let rows = if group.collapsed {
                        Vec::new()
                    } else {
                        group
                            .entries
                            .into_iter()
                            .map(|entry| {
                                let selected = focused == Some(&entry.info.id);
                                SessionRow::new(entry, selected, &key, root, &mut missing)
                            })
                            .collect()
                    };
                    (key, header, rows)
                })
                .collect::<Vec<_>>()
        };
        if !missing.is_empty() {
            root.update(cx, |root, cx| {
                root.lookup_sidebar_pull_requests(missing, cx);
            });
        }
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
