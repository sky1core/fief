use super::{
    appearance::theme,
    geometry::{model_point, model_rect},
    icons::{Icon, icon},
    root::{Root, RootRegion, SessionTooltipTarget},
    widgets::{
        IconButtonStyle, SessionLabelSizing, action_button, badge_mark, button_box, home_dir,
        icon_button, status_color, tab_title,
    },
};
use crate::geometry::{
    FLOATING_INNER_RADIUS, FLOATING_RADIUS, FLOATING_RESIZE_EDGE, PANE_BORDER, TAB_BAR_HEIGHT,
};
use crate::preferences::start_folder;
use crate::theme::{hsla, popover_shadow};
use fief_core::{
    protocol::{AgentProgram, ExitInfo},
    theme::Theme,
};
use fief_model::{
    labels::{Badge, badge, tab_label, tilde_path},
    menu::ContextMenuTarget,
    workspace::{
        ICON_BUTTON_SIZE, PANE_CONTROL_COUNT, TAB_BAR_GAP, TAB_BAR_PADDING, TAB_MIN_WIDTH,
        drop_target::TabBarDrop,
        drop_target::pane_drop_side,
        split::Axis,
        split::Direction,
        tab_strip::{
            TAB_MAX_WIDTH, TabViewport, hidden_attention, tab_row_layout, tab_row_min_width,
        },
        tabs::{Pane, PaneId, Tab, TabId, TabState},
    },
};
use gpui::{
    AnyElement, App, AppContext, Bounds, ClickEvent, Context, Entity, ExternalPaths, FontWeight,
    Hsla, InteractiveElement, IntoElement, MouseButton, MouseDownEvent, ParentElement, Pixels,
    Render, ScrollHandle, SharedString, Size, StatefulInteractiveElement, Styled, WeakEntity,
    Window, canvas, div, linear_color_stop, linear_gradient, point, prelude::FluentBuilder, px,
    size,
};

use crate::{
    text_field::TextField,
    working_spinner::{HorizontalGradient, Layer, SpinnerClock, SpinnerOccluder},
};
use std::{cell::Cell, collections::HashMap, rc::Rc};

const TAB_DROP_BORDER: f32 = 2.0;
const TAB_FADE_WIDTH: f32 = 14.0;

fn tab_edge_fade(id: PaneId, color: Hsla, left: bool) -> gpui::Div {
    div()
        .debug_selector(|| format!("tab-fade-{}-{}", if left { "left" } else { "right" }, id.0))
        .absolute()
        .top_0()
        .h_full()
        .bg(linear_gradient(
            if left { 90. } else { 270. },
            linear_color_stop(color, 0.),
            linear_color_stop(color.opacity(0.), 1.),
        ))
}

fn tab_background(theme: &Theme, active: bool) -> Hsla {
    hsla(if active {
        theme.terminal_background
    } else {
        theme.tab_strip
    })
}

struct TabPreview {
    label: String,
    program: Option<String>,
    agent: Option<AgentProgram>,
}

impl Render for TabPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        let preview = div()
            .debug_selector(|| "tab-drag-preview".into())
            .flex()
            .items_center()
            .max_w(px(TAB_MAX_WIDTH))
            .h(px(TAB_BAR_HEIGHT))
            .px_3()
            .rounded(px(6.))
            .border_1()
            .border_color(hsla(theme.accent))
            .bg(hsla(theme.chrome))
            .font_family(".SystemUIFont")
            .text_size(px(13.))
            .text_color(hsla(theme.text))
            .child(
                tab_title(
                    self.label.clone(),
                    self.program.clone(),
                    self.agent,
                    theme.text_secondary,
                    px(13.),
                    SessionLabelSizing::ProgramFirst,
                    || "tab-drag-preview-agent".into(),
                )
                .min_w_0(),
            );
        SpinnerOccluder::new(preview, Layer::DragPreview, None)
    }
}

fn tab_bar_drop_target(
    drop: TabBarDrop,
    element: gpui::Stateful<gpui::Div>,
    cx: &Context<Root>,
) -> gpui::Stateful<gpui::Div> {
    let theme = theme(cx);
    let root = cx.weak_entity();
    element
        .border_l(px(TAB_DROP_BORDER))
        .border_color(hsla(theme.border).opacity(0.0))
        .drag_over(move |style, &tab: &TabId, _, cx| {
            let valid = root
                .upgrade()
                .is_some_and(|root| root.read(cx).can_drop_on_tab_bar(tab, drop));
            if valid {
                style.border_color(hsla(theme.accent))
            } else {
                style
            }
        })
        .on_drop(cx.listener(move |root, &tab: &TabId, window, cx| {
            root.drop_on_tab_bar(tab, drop, window, cx);
        }))
}

#[derive(PartialEq, Eq)]
struct TabContent {
    pane: PaneId,
    tab: TabId,
    active: bool,
    focused: bool,
    label: String,
    program: Option<String>,
    agent: Option<AgentProgram>,
    status: Option<Badge>,
    field: Option<Entity<TextField>>,
    tooltips_shown: bool,
    floating: bool,
}

impl TabContent {
    fn new(root: &Root, pane: &Pane, tab: &Tab, cx: &App) -> Self {
        let info = root.session_info(&tab.session);
        let cwd = tab.restore.as_ref().map(|restore| restore.cwd.as_path());
        Self {
            pane: pane.id(),
            tab: tab.id(),
            active: pane.active_id() == tab.id(),
            focused: root.pane_is_focused(pane.id()),
            label: tab_label(cwd, tab.name.as_deref(), home_dir(cx)),
            program: info.and_then(|info| info.process.clone()),
            agent: info.and_then(|info| info.agent_program),
            status: info.map(badge),
            field: root.tab_name_editor(tab.id()).cloned(),
            tooltips_shown: !root.context_menu_open(),
            floating: root.is_floating_pane(pane.id()),
        }
    }

    fn element(&self, compact: bool, cx: &Context<Root>) -> impl IntoElement {
        let theme = theme(cx);
        let id = self.pane;
        let tab_id = self.tab;
        let active = self.active;
        let focused = self.focused;
        let editing = self.field.is_some();
        let tooltips_shown = self.tooltips_shown;
        let group = SharedString::from(format!("tab-{}", tab_id.0));
        let preview_label = self.label.clone();
        let preview_program = self.program.clone();
        let agent = self.agent;
        let title_size = px(if compact { 11. } else { 13. });
        let tab = div()
            .id(group.clone())
            .debug_selector(|| group.to_string())
            .group(group.clone())
            .relative()
            .h_full()
            .flex()
            .flex_1()
            .w_full()
            .max_w(px(TAB_MAX_WIDTH))
            .items_center()
            .gap_1()
            .pl(px(10.))
            .pr_3()
            .when(compact, |tab| tab.px(px(1.)).gap(px(1.)))
            .bg(tab_background(theme, active))
            .text_size(title_size)
            .text_color(hsla(if active { theme.text } else { theme.text_secondary }))
            .when(active, |tab| tab.font_weight(FontWeight::MEDIUM))
            .when(!active, |tab| tab.hover(|style| style.bg(hsla(theme.chrome))))
            .when(!editing, |tab| {
                tab.on_drag(tab_id, move |_, _, _, cx| {
                    cx.new(|_| TabPreview {
                        label: preview_label.clone(),
                        program: preview_program.clone(),
                        agent,
                    })
                })
            })
            .on_click(cx.listener(move |root, event: &ClickEvent, window, cx| {
                cx.stop_propagation();
                if !editing {
                    if event.click_count() == 2 {
                        root.start_tab_rename(tab_id, window, cx);
                    } else {
                        root.activate_tab(id, tab_id, window, cx);
                    }
                }
            }))
            .on_mouse_down(MouseButton::Right, cx.listener(move |root, event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                root.open_context_menu(ContextMenuTarget::Tab(id, tab_id), event.position, window, cx);
            }))
            .on_aux_click(cx.listener(move |root, event: &ClickEvent, window, cx| {
                if matches!(event, ClickEvent::Mouse(event) if event.up.button == MouseButton::Middle) {
                    cx.stop_propagation();
                    root.request_close_tab(id, tab_id, window, cx);
                }
            }))
            .when(tooltips_shown, |tab| {
                tab.tooltip(Root::session_tooltip(SessionTooltipTarget::Tab(tab_id), cx))
            })
            .children(self.status.as_ref().and_then(|state| {
                let size = px(if compact { 12. } else { 14. });
                badge_mark(state, size, theme, RootRegion::TabBar(id), self.floating)
            }))
            .child(match &self.field {
                Some(field) => div()
                    .key_context("TabRename")
                    .flex_1()
                    .min_w_0()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(field.clone()),
                None => tab_title(
                    self.label.clone(), self.program.clone(), self.agent,
                    if active { theme.text_secondary } else { theme.text_muted },
                    title_size,
                    SessionLabelSizing::ProgramFirst,
                    || format!("tab-agent-{}", tab_id.0),
                ).flex_1().min_w_0(),
            })
            .child(
                icon_button(
                    theme,
                    format!("close-tab-{}", tab_id.0),
                    Icon::Close,
                    if active { IconButtonStyle::Compact } else { IconButtonStyle::CompactRaised },
                    tooltips_shown.then_some("Close Tab"),
                    cx.listener(move |root, _: &ClickEvent, window, cx| {
                        root.request_close_tab(id, tab_id, window, cx)
                    }),
                )
                .when(!active, |button| button.opacity(0.0).group_hover(group, |style| style.opacity(1.0))),
            )
            .child(div().absolute().top_0().right_0().h_full().w(px(1.)).bg(hsla(theme.border)))
            .child(div().absolute().left_0().right_0().h(px(if active { 2. } else { 1. }))
                .map(|line| if active {
                    line.top_0().bg(hsla(if focused { theme.accent } else { theme.border_strong }))
                } else {
                    line.bottom_0().bg(hsla(theme.border))
                }));
        tab_bar_drop_target(TabBarDrop::Before(tab_id), tab, cx)
    }
}

struct TabButton {
    root: WeakEntity<Root>,
    content: TabContent,
    compact: Rc<Cell<bool>>,
}

impl Render for TabButton {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        SpinnerClock::clear_view(cx.entity_id(), window, cx);
        self.root.upgrade().map_or_else(
            || div().into_any_element(),
            |root| {
                root.update(cx, |_, cx| {
                    self.content
                        .element(self.compact.get(), cx)
                        .into_any_element()
                })
            },
        )
    }
}

#[derive(Clone, Default)]
pub(crate) struct TabButtons {
    views: Rc<Vec<Entity<TabButton>>>,
    compact: Rc<Cell<bool>>,
    visible_spinner: Rc<Cell<bool>>,
    theme: Option<&'static Theme>,
}

impl TabButtons {
    pub(crate) fn animated(&self) -> bool {
        self.visible_spinner.get()
    }

    pub(crate) fn sync(&mut self, root: &Entity<Root>, pane: PaneId, cx: &mut App) {
        let contents = {
            let root = root.read(cx);
            let pane = root.pane(pane);
            pane.tabs()
                .iter()
                .map(|tab| TabContent::new(root, pane, tab, cx))
                .collect()
        };
        self.update(contents, root.downgrade(), cx);
    }

    pub(crate) fn initialize(&mut self, root: &Root, pane: PaneId, cx: &mut Context<Root>) {
        if self.views.is_empty() {
            let pane = root.pane(pane);
            let contents = pane
                .tabs()
                .iter()
                .map(|tab| TabContent::new(root, pane, tab, cx))
                .collect();
            self.update(contents, cx.weak_entity(), cx);
        }
    }

    fn update(&mut self, contents: Vec<TabContent>, root: WeakEntity<Root>, cx: &mut App) {
        let mut old: HashMap<_, _> = self
            .views
            .iter()
            .map(|view| (view.read(cx).content.tab, view.clone()))
            .collect();
        let current_theme = theme(cx);
        let theme_changed = !self
            .theme
            .is_some_and(|previous| std::ptr::eq(previous, current_theme));
        self.theme = Some(current_theme);
        self.views = Rc::new(
            contents
                .into_iter()
                .map(|content| {
                    if let Some(view) = old.remove(&content.tab) {
                        if theme_changed || view.read(cx).content != content {
                            view.update(cx, |view, cx| {
                                view.content = content;
                                cx.notify();
                            });
                        }
                        view
                    } else {
                        cx.new(|_| TabButton {
                            root: root.clone(),
                            content,
                            compact: self.compact.clone(),
                        })
                    }
                })
                .collect(),
        );
    }

    fn elements<'a>(
        &'a self,
        width: Pixels,
        compact: bool,
        window: &Window,
        cx: &'a App,
    ) -> impl Iterator<Item = AnyElement> + 'a {
        let compact_changed = self.compact.replace(compact) != compact;
        let mut layout = div()
            .h_full()
            .flex_1()
            .min_w(width)
            .max_w(px(TAB_MAX_WIDTH));
        let style = layout.style().clone();
        let cached_view = SpinnerClock::cache_views(window, cx);
        self.views.iter().map(move |view| {
            if compact_changed {
                div()
                    .h_full()
                    .flex_1()
                    .min_w(width)
                    .max_w(px(TAB_MAX_WIDTH))
                    .child(view.clone())
                    .into_any_element()
            } else {
                cached_view(view.clone(), style.clone())
            }
        })
    }
}

const PANE_CONTROLS_PADDING: f32 = 4.0;
const PANE_CONTROLS_GAP: f32 = 4.0;
const PANE_CONTROLS_BORDER: f32 = 1.0;
const FLOATING_CONTROL_COUNT: usize = 2;

pub(crate) fn pane_controls_size(floating: bool) -> Size<Pixels> {
    let count = if floating {
        FLOATING_CONTROL_COUNT
    } else {
        PANE_CONTROL_COUNT
    } as f32;
    let frame = PANE_CONTROLS_PADDING * 2. + PANE_CONTROLS_BORDER * 2.;
    size(
        px(ICON_BUTTON_SIZE * count + PANE_CONTROLS_GAP * (count - 1.) + frame),
        px(ICON_BUTTON_SIZE + frame),
    )
}

impl Root {
    pub(crate) fn render_pane_controls(&self, id: PaneId, cx: &Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        let floating = self
            .floating_pane()
            .filter(|floating| floating.pane().id() == id);
        let controls: Vec<_> = match floating {
            Some(floating) => {
                let (zoom_icon, zoom_label) = if floating.is_maximized() {
                    (Icon::Restore, "Restore Floating Pane")
                } else {
                    (Icon::Maximize, "Maximize Floating Pane")
                };
                vec![
                    icon_button(
                        theme,
                        "floating-zoom".into(),
                        zoom_icon,
                        IconButtonStyle::Raised,
                        Some(zoom_label),
                        cx.listener(move |root, _: &ClickEvent, window, cx| {
                            root.toggle_zoom(id, window, cx)
                        }),
                    ),
                    icon_button(
                        theme,
                        "floating-hide".into(),
                        Icon::Minus,
                        IconButtonStyle::Raised,
                        (!self.context_menu_open()).then_some("Hide Floating Pane  ⌥⌘A"),
                        cx.listener(move |root, _: &ClickEvent, window, cx| {
                            root.hide_floating_pane(id, window, cx)
                        }),
                    ),
                ]
            }
            None => {
                let (zoom_icon, zoom_label) = if self.is_zoomed_pane(id) {
                    (Icon::Restore, "Restore Pane  ⇧⌘↩")
                } else {
                    (Icon::Maximize, "Zoom Pane  ⇧⌘↩")
                };
                let controls: [_; PANE_CONTROL_COUNT] = [
                    icon_button(
                        theme,
                        format!("split-right-{}", id.0),
                        Icon::Columns,
                        IconButtonStyle::Raised,
                        Some("Split Right  ⌘D"),
                        cx.listener(move |root, _: &ClickEvent, window, cx| {
                            root.split(Some(id), Axis::Horizontal, window, cx);
                        }),
                    ),
                    icon_button(
                        theme,
                        format!("split-down-{}", id.0),
                        Icon::Rows,
                        IconButtonStyle::Raised,
                        Some("Split Down  ⇧⌘D"),
                        cx.listener(move |root, _: &ClickEvent, window, cx| {
                            root.split(Some(id), Axis::Vertical, window, cx);
                        }),
                    ),
                    icon_button(
                        theme,
                        format!("zoom-{}", id.0),
                        zoom_icon,
                        IconButtonStyle::Raised,
                        Some(zoom_label),
                        cx.listener(move |root, _: &ClickEvent, window, cx| {
                            root.toggle_zoom(id, window, cx)
                        }),
                    ),
                ];
                controls.into()
            }
        };
        let layer = if floating.is_some() {
            Layer::FloatingFind
        } else {
            Layer::SplitFind
        };
        let group = div()
            .debug_selector(|| format!("pane-controls-{}", id.0))
            .occlude()
            .when(floating.is_some(), |group| {
                group.on_drop(Self::floating_pane_drop_listener(id, cx))
            })
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(PANE_CONTROLS_GAP))
            .p(px(PANE_CONTROLS_PADDING))
            .rounded(px(8.))
            .border(px(PANE_CONTROLS_BORDER))
            .border_color(hsla(theme.border_strong))
            .shadow(popover_shadow(theme))
            .bg(hsla(theme.raised))
            .children(controls);
        SpinnerOccluder::new(group, layer, Some(RootRegion::PaneControls(id)))
    }

    fn tab_overflow_indicators(
        &self,
        id: PaneId,
        scroll: &ScrollHandle,
        row: Bounds<Pixels>,
        window: &Window,
        cx: &App,
    ) -> gpui::Div {
        let theme = theme(cx);
        let strip = scroll.bounds();
        let viewport = TabViewport {
            start: (-window.pixel_snap(scroll.offset().x)).into(),
            width: strip.size.width.into(),
        };
        let attention = hidden_attention(self.pane(id).tabs().iter().enumerate().filter_map(
            |(index, tab)| {
                let bounds = scroll.bounds_for_item(index)?;
                if viewport.clips(
                    (bounds.left() - strip.left()).into(),
                    (bounds.right() - strip.left()).into(),
                ) {
                    self.session_info(&tab.session)
                } else {
                    None
                }
            },
        ));
        let shadow = hsla(theme.shadow).opacity(theme.tab_edge_shadow_opacity);
        let fade_width = px(TAB_FADE_WIDTH).min(strip.size.width);
        let strip_left = strip.left() - row.left();
        let strip_right = strip.right() - row.left();
        let fade_layer = if self.is_floating_pane(id) {
            Layer::FloatingTabFade
        } else {
            Layer::TabFade
        };
        let fade = |left, offset| {
            let clear = shadow.opacity(0.);
            let (start, end) = if left {
                (shadow, clear)
            } else {
                (clear, shadow)
            };
            SpinnerOccluder::fade(
                tab_edge_fade(id, shadow, left).left(offset).w(fade_width),
                fade_layer,
                RootRegion::TabBar(id),
                HorizontalGradient {
                    left: start,
                    right: end,
                },
            )
        };
        div()
            .relative()
            .size_full()
            .when(viewport.hides_left(), |overlay| {
                overlay.child(fade(true, strip_left))
            })
            .when(
                viewport.hides_right(scroll.max_offset().x.into()),
                |overlay| overlay.child(fade(false, strip_right - fade_width)),
            )
            .when_some(attention, |overlay, state| {
                overlay.child(
                    div()
                        .debug_selector(|| format!("tab-list-attention-{}", id.0))
                        .absolute()
                        .left(strip_right + px(ICON_BUTTON_SIZE - 8.))
                        .top((row.size.height - px(ICON_BUTTON_SIZE)) / 2. + px(2.))
                        .size(px(6.))
                        .rounded_full()
                        .bg(hsla(status_color(Some(state), theme))),
                )
            })
    }

    pub(crate) fn render_tab_bar(
        &self,
        pane: &Pane,
        buttons: TabButtons,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = theme(cx);
        let id = pane.id();
        let floating = self
            .floating_pane()
            .filter(|floating| floating.pane().id() == id);
        let count = pane.tabs().len();
        let root = cx.entity();
        let tab_scroll = self.tab_strip_scroll(id);
        let is_floating = floating.is_some();
        let append_padding = if is_floating { 0. } else { TAB_BAR_GAP };
        let append_width = TAB_DROP_BORDER + append_padding + ICON_BUTTON_SIZE;
        let open_tab_list = cx.listener(move |root, position, window, cx| {
            root.open_tab_list(id, *position, window, cx);
        });
        let show_tooltips = !self.context_menu_open();
        let new_tab = icon_button(
            theme,
            format!("new-tab-{}", id.0),
            Icon::Plus,
            IconButtonStyle::Chrome,
            Some("New Tab  ⌘T"),
            cx.listener(move |root, _: &ClickEvent, window, cx| root.new_tab(Some(id), window, cx)),
        )
        .when(!is_floating, |button| button.block_mouse_except_scroll());
        let append_tab_target = tab_bar_drop_target(
            TabBarDrop::End(id),
            div()
                .id(("append-tab", id.0))
                .flex()
                .flex_auto()
                .flex_shrink_0()
                .h_full()
                .items_center()
                .pl(px(append_padding))
                .child(new_tab)
                .when(is_floating, |target| target.block_mouse_except_scroll()),
            cx,
        );
        let move_area = floating.map(|floating| {
            div()
                .debug_selector(|| "floating-move-area".into())
                .h_full()
                .flex_1()
                .when(!floating.is_maximized(), |area| area.cursor_move())
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |root, event: &MouseDownEvent, window, cx| {
                        root.start_floating_drag(id, event.position, None, window, cx);
                    }),
                )
        });
        let row = canvas(
            move |bounds, window, cx| {
                let layout = tab_row_layout(
                    bounds.size.width.into(),
                    window.pixel_snap(px(TAB_MIN_WIDTH)).into(),
                    count,
                    append_width,
                    is_floating,
                );
                let tab_space = px(layout.tab_space);
                let tab_width = px(layout.tab_width);
                let anchor = point(bounds.left() + tab_space, bounds.bottom());

                let mut row = root.update(cx, |root, cx| {
                    let reveal_requested = root.take_tab_reveal_request(id);
                    let pane = root.pane(id);
                    if layout.overflowing
                        && (reveal_requested || tab_space != tab_scroll.bounds().size.width)
                    {
                        let start = tab_width * pane.active_index() as f32;
                        let viewport = TabViewport {
                            start: (-tab_scroll.offset().x).into(),
                            width: tab_space.into(),
                        };
                        let offset = viewport.reveal(start.into(), (start + tab_width).into());
                        tab_scroll.set_offset(point(px(-offset), px(0.)));
                    }
                    let tabs = buttons.elements(tab_width, layout.compact, window, cx);
                    div()
                        .w(bounds.size.width)
                        .h(bounds.size.height)
                        .flex()
                        .child(
                            div()
                                .id(("tabs", id.0))
                                .debug_selector(|| format!("tab-strip-{}", id.0))
                                .w(tab_space)
                                .h_full()
                                .flex()
                                .flex_shrink_0()
                                .overflow_x_scroll()
                                .track_scroll(&tab_scroll)
                                .children(tabs),
                        )
                        .when(layout.overflowing, |row| {
                            row.child(
                                div().h_full().flex().flex_shrink_0().items_center().child(
                                    icon_button(
                                        theme,
                                        format!("tab-list-{}", id.0),
                                        Icon::ChevronDown,
                                        IconButtonStyle::Chrome,
                                        show_tooltips.then_some("Show Tabs"),
                                        move |_, window, cx| open_tab_list(&anchor, window, cx),
                                    )
                                    .block_mouse_except_scroll()
                                    .when(
                                        is_floating,
                                        |button| {
                                            button
                                                .on_drop(Self::floating_pane_drop_listener(id, cx))
                                        },
                                    ),
                                ),
                            )
                        })
                        .child(append_tab_target.when_some(move_area, |target, area| {
                            target.child(area.min_w(px(layout.move_width)))
                        }))
                        .into_any_element()
                });
                let tab_bar = window.current_view();
                SpinnerClock::retain_views(window, cx, |region, view| {
                    region != RootRegion::TabBar(id)
                        || view == tab_bar
                        || buttons.views.iter().any(|tab| tab.entity_id() == view)
                });
                row.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
                buttons.visible_spinner.set(SpinnerClock::has_region(
                    RootRegion::TabBar(id),
                    window,
                    cx,
                ));
                let indicators = layout.overflowing.then(|| {
                    let mut indicators = root
                        .read(cx)
                        .tab_overflow_indicators(id, &tab_scroll, bounds, window, cx)
                        .into_any_element();
                    indicators.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
                    indicators
                });
                (row, indicators)
            },
            |_, (mut row, indicators), window, cx| {
                row.paint(window, cx);
                if let Some(mut indicators) = indicators {
                    indicators.paint(window, cx);
                }
            },
        )
        .h_full()
        .min_w(px(tab_row_min_width(count, append_width, is_floating)))
        .flex_1();
        div()
            .id(("tab-bar", id.0))
            .debug_selector(|| format!("tab-bar-{}", id.0))
            .w_full()
            .h(px(TAB_BAR_HEIGHT))
            .flex_shrink_0()
            .flex()
            .items_center()
            .relative()
            .overflow_hidden()
            .pr(px(TAB_BAR_PADDING))
            .bg(hsla(theme.tab_strip))
            .text_size(px(12.))
            .child(
                div()
                    .absolute()
                    .bottom_0()
                    .left_0()
                    .right_0()
                    .h(px(1.))
                    .bg(hsla(theme.border)),
            )
            .on_click(
                cx.listener(move |root, _: &ClickEvent, window, cx| {
                    root.focus_pane(id, window, cx)
                }),
            )
            .child(row)
            .when(floating.is_some(), |bar| {
                bar.rounded_t(FLOATING_INNER_RADIUS)
                    .px(FLOATING_RESIZE_EDGE - PANE_BORDER)
                    .pt(FLOATING_RESIZE_EDGE - PANE_BORDER)
            })
    }

    fn render_pane_drop(&self, id: PaneId, cx: &Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        let root = cx.weak_entity();
        let dropped = cx.listener(
            move |root, &(tab, side): &(TabId, Option<Direction>), window, cx| {
                root.drop_on_pane(tab, id, side, window, cx);
            },
        );
        let floating = self.is_floating_pane(id);
        let paths_dropped = cx.listener(move |root, paths: &ExternalPaths, window, cx| {
            root.paste_dropped_paths(id, paths, window, cx);
        });
        canvas(
            move |bounds, window, cx| {
                let position = window.mouse_position();
                let drop_side = move |position| {
                    pane_drop_side(model_rect(bounds), model_point(position), floating)
                };
                let mut target = div()
                    .relative()
                    .size_full()
                    .when(floating, |target| target.rounded_b(FLOATING_INNER_RADIUS))
                    .when(!floating, |target| {
                        target.on_drop(move |&tab: &TabId, window, cx| {
                            let position = window.mouse_position();
                            if bounds.contains(&position) {
                                dropped(&(tab, drop_side(position)), window, cx);
                            }
                        })
                    })
                    .on_drop(paths_dropped)
                    .drag_over(move |style, _: &ExternalPaths, _, _| {
                        style.bg(hsla(theme.accent).opacity(0.2))
                    })
                    .when(
                        cx.has_active_drag() && bounds.contains(&position),
                        |target| {
                            let side = drop_side(position);
                            let highlight = div()
                                .absolute()
                                .map(|highlight| match side {
                                    Some(Direction::Left) => {
                                        highlight.left_0().top_0().w_1_2().h_full()
                                    }
                                    Some(Direction::Right) => {
                                        highlight.right_0().top_0().w_1_2().h_full()
                                    }
                                    Some(Direction::Up) => {
                                        highlight.left_0().top_0().w_full().h_1_2()
                                    }
                                    Some(Direction::Down) => {
                                        highlight.left_0().bottom_0().w_full().h_1_2()
                                    }
                                    None => highlight.left_0().top_0().size_full(),
                                })
                                .drag_over(move |style, &tab: &TabId, _, cx| {
                                    let valid = root.upgrade().is_some_and(|root| {
                                        root.read(cx).can_drop_on_pane(tab, id, side)
                                    });
                                    if valid {
                                        style.bg(hsla(theme.accent).opacity(0.2))
                                    } else {
                                        style
                                    }
                                });
                            target.child(highlight)
                        },
                    )
                    .into_any_element();
                target.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
                target
            },
            |_, mut target, window, cx| target.paint(window, cx),
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }

    pub(super) fn render_pane(&self, pane: &Pane, cx: &mut Context<Self>) -> AnyElement {
        let theme = theme(cx);
        let id = pane.id();
        let active = pane.active_tab();
        let tab_id = active.id();
        let focused = self.pane_is_focused(id);
        let info = self.session_info(&active.session);
        let floating = self.is_floating_pane(id);
        let placeholder = match &active.state {
            TabState::Live => None,
            TabState::Failed(message) => Some(div().child(message.clone()).child(action_button(
                theme,
                format!("restart-{}", tab_id.0),
                format!(
                    "Start a new shell in {}",
                    tilde_path(&start_folder(cx), home_dir(cx))
                ),
                cx.listener(move |root, _: &ClickEvent, window, cx| {
                    root.restart_tab(id, tab_id, window, cx)
                }),
            ))),
            TabState::Waiting | TabState::Creating => Some(div().child("Waiting for shell…")),
        };
        let exit = match &active.state {
            TabState::Live => info.and_then(|info| info.exit.as_ref()),
            _ => None,
        };
        div()
            .id(("pane", id.0))
            .size_full()
            .flex()
            .flex_col()
            .border(PANE_BORDER)
            .when(focused, |pane| pane.border_color(hsla(theme.accent)))
            .when(floating, |pane| {
                pane.bg(hsla(theme.terminal_background))
                    .rounded(FLOATING_RADIUS)
                    .border_color(hsla(if focused {
                        theme.accent
                    } else {
                        theme.floating_border
                    }))
                    .overflow_hidden()
            })
            .child(self.pane_tab_bar(id, cx))
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .debug_selector(|| format!("pane-body-{}", id.0))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |root, event: &MouseDownEvent, window, cx| {
                            root.open_pane_context_menu(id, event, window, cx);
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |root, event: &MouseDownEvent, window, cx| {
                            root.open_pane_context_menu(id, event, window, cx);
                        }),
                    )
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_h_0()
                            .child(
                                self.pane_terminal(id)
                                    .clone()
                                    .cached(div().size_full().style().clone()),
                            )
                            .when_some(placeholder, |body, placeholder| {
                                body.child(
                                    placeholder
                                        .absolute()
                                        .size_full()
                                        .top_0()
                                        .left_0()
                                        .flex()
                                        .flex_col()
                                        .items_center()
                                        .justify_center()
                                        .gap_3()
                                        .px_4()
                                        .bg(hsla(theme.terminal_background))
                                        .when(floating, |placeholder| {
                                            placeholder.rounded_b(FLOATING_INNER_RADIUS)
                                        })
                                        .text_size(px(13.))
                                        .text_color(hsla(theme.text_muted)),
                                )
                            }),
                    )
                    .when_some(exit, |pane, exit| {
                        let ended = match exit {
                            ExitInfo::Code(code) => format!("The shell exited with code {code}."),
                            ExitInfo::Signal(signal) => {
                                format!("The shell was stopped by signal {signal}.")
                            }
                        };
                        pane.child(
                            div()
                                .flex()
                                .flex_shrink_0()
                                .items_center()
                                .gap_2()
                                .px_2()
                                .py_1()
                                .bg(hsla(theme.error_surface))
                                .when(floating, |notice| notice.rounded_b(FLOATING_INNER_RADIUS))
                                .text_size(px(13.))
                                .text_color(hsla(theme.text))
                                .child(icon(Icon::Alert, px(16.), theme.error))
                                .child(div().flex_1().min_w_0().child(ended))
                                .child(action_button(
                                    theme,
                                    format!("exited-close-{}", tab_id.0),
                                    "Close",
                                    cx.listener(move |root, _: &ClickEvent, window, cx| {
                                        root.request_close_tab(id, tab_id, window, cx)
                                    }),
                                )),
                        )
                    })
                    .child(self.render_pane_drop(id, cx))
                    .child(
                        div()
                            .absolute()
                            .top_1()
                            .left_1()
                            .right_1()
                            .flex()
                            .flex_col()
                            .items_end()
                            .gap_1()
                            .child(self.pane_controls(id))
                            .children(self.find_overlay(id, cx)),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn render_empty(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = theme(cx);
        let visible_floating = self
            .floating_pane()
            .filter(|floating| floating.is_visible())
            .map(|floating| floating.pane().id());
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .text_size(px(13.))
            .text_color(hsla(theme.text_secondary))
            .when_some(visible_floating, |empty, id| {
                empty.on_any_mouse_down(cx.listener(move |root, _, window, cx| {
                    root.focus_pane(id, window, cx);
                    window.prevent_default();
                }))
            })
            .child("No panes are open.")
            .child(
                button_box("empty-new-tab".into(), "New Tab")
                    .bg(hsla(theme.accent))
                    .text_color(hsla(theme.on_accent))
                    .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                        root.new_tab(None, window, cx)
                    })),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(hsla(theme.text_muted))
                    .child(format!(
                        "It opens in {}.",
                        tilde_path(&start_folder(cx), home_dir(cx))
                    )),
            )
            .when(self.has_sessions_without_tabs(), |empty| {
                empty.child(
                    div()
                        .text_size(px(12.))
                        .text_color(hsla(theme.text_muted))
                        .child("Select a running session in the sidebar to show it here."),
                )
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_background_uses_terminal_color_for_active_tabs_and_strip_color_for_inactive_tabs() {
        for appearance in [
            fief_core::theme::Appearance::Dark,
            fief_core::theme::Appearance::Light,
        ] {
            let theme = appearance.theme();
            assert_ne!(theme.terminal_background, theme.tab_strip);
            assert_eq!(tab_background(theme, true), hsla(theme.terminal_background));
            assert_eq!(tab_background(theme, false), hsla(theme.tab_strip));
        }
    }
}
