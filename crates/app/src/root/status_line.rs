use super::Root;
use crate::{actions::ReviewCaches, theme::hsla};
use crate::{
    appearance::theme,
    icons::{Icon, icon},
    widgets::{IconButtonStyle, home_dir, icon_button, tooltip, tooltip_body, truncated_label},
};
use fief_core::theme::Theme;
use fief_model::{
    labels::{
        context_label, git_head_label, last_response_elapsed_label, last_response_tooltip,
        tilde_path,
    },
    workspace::ICON_BUTTON_SIZE,
};
use gpui::{
    AppContext, ClickEvent, Context, Div, InteractiveElement, IntoElement, ParentElement, Pixels,
    Render, StatefulInteractiveElement, Styled, Task, TextStyle, WeakEntity, Window, div,
    prelude::FluentBuilder, px,
};
use std::time::{Duration, SystemTime};

const STATUS_FONT_FAMILY: &str = ".SystemUIFont";
const STATUS_FONT_SIZE: Pixels = px(12.);
const STATUS_ICON_SIZE: Pixels = px(14.);
const STATUS_ICON_GAP: Pixels = px(4.);
const FLOATING_BUTTON_PADDING: Pixels = px(5.);
const LAST_RESPONSE_REFRESH: Duration = Duration::from_secs(60);

pub(super) struct LastResponse {
    unix_ms: i64,
    elapsed: String,
    tooltip: Option<String>,
    refresh_timer: Option<Task<()>>,
}

impl LastResponse {
    fn refresh(&mut self) {
        let now = SystemTime::now();
        self.elapsed = last_response_elapsed_label(self.unix_ms, now);
        self.tooltip = last_response_tooltip(self.unix_ms, now);
    }
}

struct LastResponseTooltip(WeakEntity<Root>);

impl Render for LastResponseTooltip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let text = self
            .0
            .upgrade()
            .and_then(|root| root.read(cx).last_response.as_ref()?.tooltip.as_deref());
        div().children(text.map(|text| tooltip_body(text, cx)))
    }
}

impl Root {
    pub(super) fn render_status_line(
        &mut self,
        quitting: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = theme(cx);
        let tooltips = !self.context_menu_open() && !quitting;
        let sidebar_visible = self.sidebar_visible();
        let floating = self.floating_pane();
        let floating_visible = floating.is_some_and(|pane| pane.is_visible());
        let floating_count = floating.map(|pane| pane.pane().tabs().len().to_string());
        let session = self.focused_live_session();
        let gap = window.rem_size() * 0.75;
        let padding = window.rem_size() * 0.25;
        let icon_and_gap = STATUS_ICON_SIZE + STATUS_ICON_GAP;
        let mut location_minimum = px(0.);
        let mut location_item = |symbol, label, minimum| {
            if location_minimum > px(0.) {
                location_minimum += gap;
            }
            location_minimum += minimum;
            status_item(symbol, label, theme).min_w(minimum)
        };
        let mut location = div()
            .flex()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .items_center()
            .gap(gap);
        if let Some(session) = session {
            if let Some(git) = &session.git {
                let minimum = px(40.) + icon_and_gap;
                location = location
                    .child(location_item(Icon::FolderGit, git.repo.clone(), minimum))
                    .child(location_item(
                        Icon::GitBranch,
                        git_head_label(&git.head),
                        minimum,
                    ))
                    .when_some(git.worktree.clone(), |group, worktree| {
                        group.child(location_item(Icon::FolderTree, worktree, minimum))
                    });
            }
            if let Some(cwd) = &session.cwd {
                let minimum = px(60.) + icon_and_gap;
                location = location.child(
                    location_item(Icon::Folder, tilde_path(cwd, home_dir(cx)), minimum)
                        .flex_basis(minimum)
                        .flex_grow(1.)
                        .flex_shrink_0(),
                );
            }
        }
        let agent = session.and_then(|info| info.agent.as_ref());
        let has_agent = agent.is_some();
        let model = agent.and_then(|agent| agent.model.clone());
        let effort = agent.and_then(|agent| agent.effort.clone());
        let context = agent.and_then(|agent| {
            agent
                .context_tokens
                .map(|tokens| context_label(tokens, agent.context_window))
        });
        let last_response_unix_ms = agent.and_then(|agent| agent.last_response_unix_ms);
        let measure_agent = || {
            [
                model
                    .as_deref()
                    .map(|text| status_text_width(window, &text.replace('\n', " ")) + icon_and_gap),
                effort
                    .as_deref()
                    .map(|text| status_text_width(window, text)),
                context
                    .as_deref()
                    .map(|text| status_text_width(window, text) + icon_and_gap),
            ]
            .into_iter()
            .flatten()
            .fold(px(0.), |width, item| width + gap + item)
        };
        let floating_width = || {
            floating_count
                .as_deref()
                .map_or(px(ICON_BUTTON_SIZE), |count| {
                    (FLOATING_BUTTON_PADDING * 2.
                        + STATUS_ICON_SIZE
                        + padding
                        + status_text_width(window, count))
                    .max(px(ICON_BUTTON_SIZE))
                })
        };
        let chrome_width = || padding * 2. + gap * 2. + px(ICON_BUTTON_SIZE) + floating_width();
        let response = if let Some(unix_ms) = last_response_unix_ms {
            let agent_width = measure_agent();
            let available_width = window.viewport_size().width - chrome_width() - agent_width - gap;
            self.render_last_response(unix_ms, available_width, icon_and_gap, tooltips, window, cx)
                .map(|(item, width)| (item, agent_width + gap + width))
        } else {
            self.last_response = None;
            None
        };
        #[cfg(target_os = "macos")]
        let disk_space = self.disk_space_label();
        #[cfg(not(target_os = "macos"))]
        let disk_space = None::<&fief_model::labels::DiskSpaceLabel>;
        let disk_space = disk_space
            .filter(|space| {
                let agent_width = if has_agent {
                    response
                        .as_ref()
                        .map_or_else(measure_agent, |(_, width)| *width)
                        .max(gap)
                } else {
                    px(0.)
                };
                let required = chrome_width()
                    + gap
                    + location_minimum
                    + agent_width
                    + (status_text_width(window, &space.text) + padding * 2.)
                        .max(px(ICON_BUTTON_SIZE));
                required <= window.viewport_size().width
            })
            .map(|space| {
                div()
                    .id("status-disk-space")
                    .debug_selector(|| "status-disk-space".into())
                    .flex_shrink_0()
                    .min_w(px(ICON_BUTTON_SIZE))
                    .h(px(ICON_BUTTON_SIZE))
                    .px(padding)
                    .rounded(px(6.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|style| style.bg(hsla(theme.raised)))
                    .active(|style| style.bg(hsla(theme.selected)))
                    .when(tooltips, |label| label.tooltip(tooltip("Review Caches")))
                    .when(space.low_space, |label| label.text_color(hsla(theme.error)))
                    .child(space.text.clone())
                    .on_click(|_, window, cx| {
                        cx.stop_propagation();
                        window.dispatch_action(Box::new(ReviewCaches), cx);
                    })
            });
        let agent = has_agent.then(|| {
            div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap(gap)
                .when_some(model, |group, model| {
                    group.child(status_item(Icon::Bot, model, theme).flex_shrink_0())
                })
                .when_some(effort, |group, effort| {
                    group.child(
                        div()
                            .debug_selector(|| format!("label-{effort}"))
                            .child(effort),
                    )
                })
                .when_some(context, |group, context| {
                    group.child(status_item(Icon::Gauge, context, theme).flex_shrink_0())
                })
                .children(response.map(|(item, _)| item))
        });
        div()
            .debug_selector(|| "status-line".into())
            .h(px(28.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(gap)
            .px(padding)
            .border_t_1()
            .border_color(hsla(theme.border))
            .bg(hsla(theme.chrome))
            .text_color(hsla(theme.text_secondary))
            .font_family(STATUS_FONT_FAMILY)
            .text_size(STATUS_FONT_SIZE)
            .whitespace_nowrap()
            .child(icon_button(
                theme,
                "status-sidebar".into(),
                Icon::PanelLeft,
                IconButtonStyle::Status {
                    selected: sidebar_visible,
                },
                tooltips.then_some("Toggle Sidebar  ⌘B"),
                cx.listener(|root, _: &ClickEvent, _, cx| root.toggle_sidebar(cx)),
            ))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .items_center()
                    .gap(gap)
                    .child(location)
                    .children(agent),
            )
            .children(disk_space)
            .child(
                icon_button(
                    theme,
                    "status-floating".into(),
                    Icon::PictureInPicture,
                    IconButtonStyle::Status {
                        selected: floating_visible,
                    },
                    tooltips.then_some("Toggle Floating Pane  ⌥⌘A"),
                    cx.listener(|root, _: &ClickEvent, window, cx| {
                        root.toggle_floating_pane_visibility(window, cx)
                    }),
                )
                .when_some(floating_count, |button, count| {
                    button
                        .w_auto()
                        .min_w(px(ICON_BUTTON_SIZE))
                        .px(FLOATING_BUTTON_PADDING)
                        .gap(padding)
                        .child(
                            div()
                                .debug_selector(|| format!("label-{count}"))
                                .child(count),
                        )
                }),
            )
    }

    fn render_last_response(
        &mut self,
        unix_ms: i64,
        available_width: Pixels,
        icon_and_gap: Pixels,
        tooltips: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<(gpui::Stateful<Div>, Pixels)> {
        let response = self.last_response.get_or_insert_with(|| LastResponse {
            unix_ms,
            elapsed: String::new(),
            tooltip: None,
            refresh_timer: None,
        });
        if response.elapsed.is_empty() || response.unix_ms != unix_ms {
            response.unix_ms = unix_ms;
            response.refresh();
        }
        if response.refresh_timer.is_none() {
            response.refresh_timer = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(LAST_RESPONSE_REFRESH).await;
                    if this
                        .update(cx, |root, cx| {
                            if let Some(response) = root.last_response.as_mut() {
                                response.refresh();
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            }));
        }
        let width = status_text_width(window, &response.elapsed) + icon_and_gap;
        if width > available_width {
            return None;
        }
        let item = status_item(Icon::Clock, response.elapsed.clone(), theme(cx))
            .id("status-last-response")
            .debug_selector(|| "status-last-response".into())
            .flex_shrink_0()
            .when(tooltips && response.tooltip.is_some(), |item| {
                let root = cx.weak_entity();
                item.tooltip(move |_, cx| cx.new(|_| LastResponseTooltip(root.clone())).into())
            });
        Some((item, width))
    }
}

fn status_text_width(window: &Window, text: &str) -> Pixels {
    let style = TextStyle {
        font_family: STATUS_FONT_FAMILY.into(),
        font_size: STATUS_FONT_SIZE.into(),
        ..TextStyle::default()
    };
    text.split('\n').fold(px(0.), |width, line| {
        width.max(
            window
                .text_system()
                .layout_line(line, STATUS_FONT_SIZE, &[style.to_run(line.len())], None)
                .width
                .ceil(),
        )
    })
}

fn status_item(symbol: Icon, label: String, theme: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .gap(STATUS_ICON_GAP)
        .child(icon(symbol, STATUS_ICON_SIZE, theme.text_muted))
        .child(truncated_label(label))
}
