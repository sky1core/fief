use super::Root;
use crate::{actions::ReviewCaches, theme::hsla};
use crate::{
    appearance::theme,
    icons::{Icon, agent_icon, icon},
    widgets::{IconButtonStyle, home_dir, icon_button, tooltip, tooltip_body, truncated_label},
};
use fief_core::{
    protocol::{AgentStatus, GitHead},
    theme::Theme,
};
use fief_model::{
    labels::{
        context_label, git_head_label, last_response_elapsed_label, last_response_tooltip,
        tilde_path,
    },
    workspace::ICON_BUTTON_SIZE,
};
use gpui::{
    App, AppContext, ClickEvent, Context, Div, InteractiveElement, IntoElement, ParentElement,
    Pixels, Render, StatefulInteractiveElement, Styled, Task, TextStyle, WeakEntity, Window, div,
    prelude::FluentBuilder, px,
};
use std::{
    path::PathBuf,
    time::{Duration, SystemTime},
};

#[cfg(target_os = "macos")]
use crate::actions::OpenFiefTrash;

pub(super) const STATUS_LINE_HEIGHT: f32 = 28.;
const STATUS_FONT_FAMILY: &str = ".SystemUIFont";
const STATUS_FONT_SIZE: Pixels = px(12.);
const STATUS_ICON_SIZE: Pixels = px(14.);
const STATUS_ICON_GAP: Pixels = px(4.);
const FLOATING_BUTTON_PADDING: Pixels = px(5.);
const LAST_RESPONSE_REFRESH: Duration = Duration::from_secs(60);

pub(super) struct LastResponse {
    unix_ms: i64,
    elapsed: String,
    elapsed_width: Option<Pixels>,
    tooltip: Option<String>,
    refresh_timer: Option<Task<()>>,
}

impl LastResponse {
    fn refresh(&mut self) {
        let now = SystemTime::now();
        let elapsed = last_response_elapsed_label(self.unix_ms, now);
        if self.elapsed != elapsed {
            self.elapsed = elapsed;
            self.elapsed_width = None;
        }
        self.tooltip = last_response_tooltip(self.unix_ms, now);
    }
}

struct MeasuredLabel {
    text: String,
    width: Pixels,
}

impl MeasuredLabel {
    fn new(text: String, window: &Window) -> Self {
        let width = status_text_width(window, &text);
        Self { text, width }
    }

    fn sync(label: &mut Option<Self>, text: Option<&str>, window: &Window) {
        if label.as_ref().map(|label| label.text.as_str()) != text {
            *label = text.map(|text| Self::new(text.to_owned(), window));
        }
    }
}

#[derive(Default)]
pub(super) struct StatusLabels {
    cwd: Option<(PathBuf, String)>,
    branch: Option<(GitHead, String)>,
    program: Option<MeasuredLabel>,
    model: Option<MeasuredLabel>,
    effort: Option<MeasuredLabel>,
    context_input: Option<(u64, Option<u64>)>,
    context: Option<MeasuredLabel>,
    floating: Option<(usize, MeasuredLabel)>,
    disk: Option<MeasuredLabel>,
    #[cfg(target_os = "macos")]
    trash: Option<MeasuredLabel>,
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
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = theme(cx);
        let tooltips =
            !self.context_menu_open() && self.quit_state() == fief_model::quit::QuitState::Idle;
        let sidebar_visible = self.sidebar_visible();
        let floating = self.floating_pane();
        let floating_visible = floating.is_some_and(|pane| pane.is_visible());
        let floating_count = floating.map(|pane| pane.pane().tabs().len());
        let mut labels = std::mem::take(&mut self.status_labels);
        if labels.floating.as_ref().map(|(count, _)| *count) != floating_count {
            labels.floating =
                floating_count.map(|count| (count, MeasuredLabel::new(count.to_string(), window)));
        }
        let session = self.focused_live_session();
        let cwd = session.and_then(|session| session.cwd.as_ref());
        let git = session.and_then(|session| session.git.as_ref());
        let head = git.map(|git| &git.head);
        if labels.cwd.as_ref().map(|(path, _)| path) != cwd {
            labels.cwd = cwd.map(|path| (path.clone(), tilde_path(path, home_dir(cx))));
        }
        if labels.branch.as_ref().map(|(head, _)| head) != head {
            labels.branch = head.map(|head| (head.clone(), git_head_label(head)));
        }
        let gap = window.rem_size() * 0.75;
        let padding = window.rem_size() * 0.25;
        let icon_and_gap = STATUS_ICON_SIZE + STATUS_ICON_GAP;
        let mut location_minimum = px(0.);
        let mut location_item = |symbol, label, minimum| {
            if location_minimum > px(0.) {
                location_minimum += gap;
            }
            location_minimum += minimum;
            status_item(symbol, truncated_label(label), theme).min_w(minimum)
        };
        let mut location = div()
            .flex()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .items_center()
            .gap(gap);
        if let Some(git) = git {
            let minimum = px(40.) + icon_and_gap;
            location = location
                .child(location_item(Icon::FolderGit, git.repo.clone(), minimum))
                .when_some(labels.branch.as_ref(), |group, (_, branch)| {
                    group.child(location_item(Icon::GitBranch, branch.clone(), minimum))
                })
                .when_some(git.worktree.clone(), |group, worktree| {
                    group.child(location_item(Icon::FolderTree, worktree, minimum))
                });
        }
        if let Some((_, cwd)) = &labels.cwd {
            let minimum = px(60.) + icon_and_gap;
            location = location.child(
                location_item(Icon::Folder, cwd.clone(), minimum)
                    .flex_basis(minimum)
                    .flex_grow(1.)
                    .flex_shrink_0(),
            );
        }
        let program = session.and_then(|info| {
            let icon = info.agent_program.map_or(Icon::Shell, agent_icon);
            Some((icon, info.process.as_deref()?))
        });
        MeasuredLabel::sync(&mut labels.program, program.map(|(_, name)| name), window);
        let agent = session.and_then(|info| info.agent.as_ref());
        let has_program_details = agent.is_some() || program.is_some();
        let last_response_unix_ms = agent.and_then(|agent| agent.last_response_unix_ms);
        let model = agent.and_then(|a| a.model.as_deref());
        if labels.model.as_ref().map(|label| label.text.as_str()) != model {
            labels.model = model.map(|text| MeasuredLabel {
                text: text.to_owned(),
                width: status_text_width(window, &text.replace('\n', " ")),
            });
        }
        MeasuredLabel::sync(
            &mut labels.effort,
            agent.and_then(|a| a.effort.as_deref()),
            window,
        );
        let context_input =
            agent.and_then(|a| a.context_tokens.map(|tokens| (tokens, a.context_window)));
        if labels.context_input != context_input {
            labels.context_input = context_input;
            labels.context = context_input
                .map(|(tokens, size)| MeasuredLabel::new(context_label(tokens, size), window));
        }
        let program = program.map(|(icon, _)| icon).zip(labels.program.as_ref());
        let model = labels.model.as_ref();
        let effort = labels.effort.as_ref();
        let context = labels.context.as_ref();
        let program_details_width = [
            program.map(|(_, label)| label.width + icon_and_gap),
            model.map(|label| label.width + icon_and_gap),
            effort.map(|label| label.width),
            context.map(|label| label.width + icon_and_gap),
        ]
        .into_iter()
        .flatten()
        .fold(px(0.), |width, item| width + gap + item);
        let floating_width = labels
            .floating
            .as_ref()
            .map_or(px(ICON_BUTTON_SIZE), |(_, label)| {
                (FLOATING_BUTTON_PADDING * 2. + STATUS_ICON_SIZE + padding + label.width)
                    .max(px(ICON_BUTTON_SIZE))
            });
        #[cfg(target_os = "macos")]
        MeasuredLabel::sync(
            &mut labels.trash,
            crate::fief_trash::status(cx).map(|status| status.label.as_str()),
            window,
        );
        #[cfg(target_os = "macos")]
        let trash_width = labels
            .trash
            .as_ref()
            .map_or(px(0.), |label| label.width + padding * 2. + gap);
        #[cfg(not(target_os = "macos"))]
        let trash_width = px(0.);
        let chrome_width =
            padding * 2. + gap * 2. + px(ICON_BUTTON_SIZE) + floating_width + trash_width;
        let response = if let Some(unix_ms) = last_response_unix_ms {
            let available_width =
                window.viewport_size().width - chrome_width - program_details_width - gap;
            self.render_last_response(unix_ms, available_width, icon_and_gap, tooltips, window, cx)
                .map(|(item, width)| (item, program_details_width + gap + width))
        } else {
            self.last_response = None;
            None
        };
        #[cfg(target_os = "macos")]
        let disk_space = self.disk_space_label();
        #[cfg(not(target_os = "macos"))]
        let disk_space = None::<&fief_model::labels::DiskSpaceLabel>;
        MeasuredLabel::sync(
            &mut labels.disk,
            disk_space.map(|space| space.text.as_str()),
            window,
        );
        let disk_space = disk_space
            .zip(labels.disk.as_ref())
            .filter(|(_, label)| {
                let program_details_width = if has_program_details {
                    response
                        .as_ref()
                        .map_or(program_details_width, |(_, width)| *width)
                        .max(gap)
                } else {
                    px(0.)
                };
                let required = chrome_width
                    + gap
                    + location_minimum
                    + program_details_width
                    + (label.width + padding * 2.).max(px(ICON_BUTTON_SIZE));
                required <= window.viewport_size().width
            })
            .map(|(space, _)| {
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
        let program_details = has_program_details.then(|| {
            div()
                .flex()
                .min_w_0()
                .items_center()
                .gap(gap)
                .when_some(program, |group, (icon, program)| {
                    let program = program.text.replace('\n', " ");
                    let name = div()
                        .debug_selector(|| format!("status-program-name-{program}"))
                        .child(program);
                    group.child(
                        status_item(icon, name, theme)
                            .debug_selector(|| "status-program".into())
                            .flex_shrink_0(),
                    )
                })
                .when_some(model, |group, model| {
                    group.child(
                        status_item(Icon::Bot, truncated_label(model.text.clone()), theme)
                            .debug_selector(|| "status-model".into())
                            .min_w_0(),
                    )
                })
                .when_some(effort, |group, effort| {
                    let effort = effort.text.clone();
                    group.child(
                        div()
                            .debug_selector(|| format!("label-{effort}"))
                            .child(effort),
                    )
                })
                .when_some(context, |group, context| {
                    group.child(
                        status_item(Icon::Gauge, truncated_label(context.text.clone()), theme)
                            .flex_shrink_0(),
                    )
                })
                .children(response.map(|(item, _)| item))
        });
        let floating_count = labels
            .floating
            .as_ref()
            .map(|(_, label)| label.text.clone());
        self.status_labels = labels;
        let status = div()
            .debug_selector(|| "status-line".into())
            .w_full()
            .h(px(STATUS_LINE_HEIGHT))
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
                    .children(program_details),
            )
            .children(disk_space);
        #[cfg(target_os = "macos")]
        let status = status.children(crate::fief_trash::status(cx).map(|trash| {
            div()
                .id("status-fief-trash")
                .debug_selector(|| "status-fief-trash".into())
                .flex_shrink_0()
                .h(px(ICON_BUTTON_SIZE))
                .px(padding)
                .rounded(px(6.))
                .flex()
                .items_center()
                .cursor_pointer()
                .hover(|style| style.bg(hsla(theme.raised)))
                .active(|style| style.bg(hsla(theme.selected)))
                .when(tooltips, |label| {
                    label.tooltip(tooltip(trash.tooltip.clone()))
                })
                .child(trash.label.clone())
                .on_click(|_, window, cx| {
                    cx.stop_propagation();
                    window.dispatch_action(Box::new(OpenFiefTrash), cx);
                })
        }));
        status.child(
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
            elapsed_width: None,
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
                                App::notify(cx, root.status_line.entity_id());
                            }
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            }));
        }
        let width = *response
            .elapsed_width
            .get_or_insert_with(|| status_text_width(window, &response.elapsed))
            + icon_and_gap;
        if width > available_width {
            return None;
        }
        let item = status_item(
            Icon::Clock,
            truncated_label(response.elapsed.clone()),
            theme(cx),
        )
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

fn agent_context_label(agent: &AgentStatus) -> Option<String> {
    agent
        .context_tokens
        .map(|tokens| context_label(tokens, agent.context_window))
}

pub(super) fn agent_display_changed(
    previous: Option<&AgentStatus>,
    current: Option<&AgentStatus>,
) -> bool {
    match (previous, current) {
        (Some(previous), Some(current)) => {
            previous.model != current.model
                || previous.effort != current.effort
                || previous.last_response_unix_ms != current.last_response_unix_ms
                || ((previous.context_tokens, previous.context_window)
                    != (current.context_tokens, current.context_window)
                    && agent_context_label(previous) != agent_context_label(current))
        }
        _ => previous != current,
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

fn status_item(symbol: Icon, label: impl IntoElement, theme: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .gap(STATUS_ICON_GAP)
        .child(icon(symbol, STATUS_ICON_SIZE, theme.text_muted))
        .child(label)
}
