use super::{
    appearance::theme,
    icons::{Icon, agent_icon, icon},
    root::RootRegion,
    working_spinner::{Layer, SpinnerOccluder, WorkingSpinner},
};
use crate::theme::hsla;
use fief_core::protocol::{AgentProgram, ProgramState};
use fief_core::theme::Theme;
use fief_model::{
    labels::{Badge, BadgeMark, label_widths, tab_list_label_widths},
    workspace::{ICON_BUTTON_SIZE, PANE_CONTROL_BUTTON_SIZE},
};
use gpui::{
    AnyElement, AnyView, App, AppContext, Bounds, ClickEvent, Context, Element, ElementId,
    FontWeight, Global, GlobalElementId, InspectorElementId, InteractiveElement, IntoElement,
    LayoutId, ParentElement, Pixels, Render, RenderOnce, SharedString, StatefulInteractiveElement,
    Styled, StyledText, TextLayout, TextStyle, Window, canvas, div, prelude::FluentBuilder, px,
};
use std::path::{Path, PathBuf};

pub(super) struct HomeDirectory(pub(super) PathBuf);

impl Global for HomeDirectory {}

pub(super) fn home_dir(cx: &App) -> &Path {
    &cx.global::<HomeDirectory>().0
}

pub(super) fn badge_mark(
    badge: &Badge,
    size: Pixels,
    theme: &Theme,
    region: RootRegion,
    floating: bool,
) -> Option<AnyElement> {
    if badge.color_state == Some(ProgramState::Working) {
        return Some(
            WorkingSpinner {
                size,
                color: theme.working,
                region,
                floating,
            }
            .into_any_element(),
        );
    }
    badge.mark.map(|mark| {
        let icon_name = match mark {
            BadgeMark::Square => Icon::Square,
            BadgeMark::Alert => Icon::Alert,
            BadgeMark::Check => Icon::Check,
            BadgeMark::Error => Icon::Error,
            BadgeMark::Bell => Icon::Bell,
        };
        icon(icon_name, size, badge_color(badge, theme)).into_any_element()
    })
}

pub(super) fn badge_color(badge: &Badge, theme: &Theme) -> u32 {
    status_color(badge.color_state, theme)
}

pub(super) fn status_color(state: Option<ProgramState>, theme: &Theme) -> u32 {
    match state {
        Some(ProgramState::Blocked) => theme.blocked,
        Some(ProgramState::Working) => theme.working,
        Some(ProgramState::Done) => theme.done,
        Some(ProgramState::Error) => theme.error,
        Some(ProgramState::Attention) => theme.attention,
        Some(ProgramState::Idle) | None => theme.text_muted,
    }
}

struct TruncatedLabel(SharedString);

impl Element for TruncatedLabel {
    type RequestLayoutState = (AnyElement, TextLayout);
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let text = StyledText::new(self.0.clone());
        let text_layout = text.layout().clone();
        let mut label = div()
            .debug_selector(|| format!("label-{}", self.0))
            .flex_initial()
            .min_w_0()
            .whitespace_nowrap()
            .child(text)
            .into_any_element();
        (label.request_layout(window, cx), (label, text_layout))
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        (label, text_layout): &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let lines = text_layout.line_layouts();
        let width = bounds.size.width;
        if lines.iter().any(|line| line.width() > width) {
            let style = window.text_style();
            let font_size = style.font_size.to_pixels(window.rem_size());
            let text_system = window.text_system();
            let text = self
                .0
                .split('\n')
                .zip(lines)
                .map(|(text, line)| {
                    if line.width() <= width {
                        return text.to_owned();
                    }
                    let boundaries: Vec<_> = text.char_indices().map(|(index, _)| index).collect();
                    let fitting = boundaries.partition_point(|&end| {
                        let candidate = format!("{}…", &text[..end]);
                        let run = style.to_run(candidate.len());
                        text_system
                            .layout_line(&candidate, font_size, &[run], None)
                            .width
                            <= width
                    });
                    format!("{}…", &text[..boundaries[fitting.saturating_sub(1)]])
                })
                .collect::<Vec<_>>()
                .join("\n");
            *label = div()
                .debug_selector(|| format!("label-{text}"))
                .w(width)
                .overflow_hidden()
                .whitespace_nowrap()
                .child(text)
                .into_any_element();
            label.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
        } else {
            label.prepaint(window, cx);
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        (label, _): &mut Self::RequestLayoutState,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        label.paint(window, cx);
    }
}

pub(super) fn truncated_label(label: String) -> impl IntoElement {
    TruncatedLabel(label.replace('\n', " ").into())
}

const SESSION_LABEL_GAP: Pixels = px(4.);

pub(super) enum SessionLabelSizing {
    ProgramFirst,
    ShareSpace,
}

#[derive(IntoElement)]
struct SessionLabelPair {
    primary: SharedString,
    secondary: SharedString,
    secondary_color: u32,
    secondary_size: Pixels,
    sizing: SessionLabelSizing,
}

impl RenderOnce for SessionLabelPair {
    fn render(self, window: &mut Window, _: &mut App) -> impl IntoElement {
        let primary_style = window.text_style();
        let secondary_style = TextStyle {
            font_size: self.secondary_size.into(),
            font_weight: FontWeight::NORMAL,
            color: hsla(self.secondary_color),
            ..primary_style.clone()
        };
        let rem = window.rem_size();
        let text_system = window.text_system();
        let measure = |text: &SharedString, style: &TextStyle| {
            text_system
                .layout_line(
                    text,
                    style.font_size.to_pixels(rem),
                    &[style.to_run(text.len())],
                    None,
                )
                .width
                .ceil()
        };
        let primary_width = measure(&self.primary, &primary_style);
        let secondary_width = measure(&self.secondary, &secondary_style);
        let height = primary_style
            .line_height_in_pixels(rem)
            .max(secondary_style.line_height_in_pixels(rem));
        canvas(
            move |bounds, window, cx| {
                let widths = match self.sizing {
                    SessionLabelSizing::ProgramFirst => label_widths,
                    SessionLabelSizing::ShareSpace => tab_list_label_widths,
                };
                let (primary_width, secondary_width) = widths(
                    primary_width.into(),
                    secondary_width.into(),
                    bounds.size.width.into(),
                    SESSION_LABEL_GAP.into(),
                );
                let mut labels = div()
                    .w(bounds.size.width)
                    .h(bounds.size.height)
                    .flex()
                    .items_center()
                    .gap(SESSION_LABEL_GAP)
                    .overflow_hidden()
                    .when(primary_width > 0., |labels| {
                        labels.child(
                            div()
                                .w(px(primary_width))
                                .flex_shrink_0()
                                .child(TruncatedLabel(self.primary)),
                        )
                    })
                    .when(secondary_width > 0., |labels| {
                        labels.child(
                            div()
                                .w(px(secondary_width))
                                .flex_shrink_0()
                                .text_color(hsla(self.secondary_color))
                                .text_size(self.secondary_size)
                                .font_weight(FontWeight::NORMAL)
                                .child(TruncatedLabel(self.secondary)),
                        )
                    })
                    .into_any_element();
                labels.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
                labels
            },
            |_, mut labels, window, cx| labels.paint(window, cx),
        )
        .w(primary_width + SESSION_LABEL_GAP + secondary_width)
        .min_w_0()
        .h(height)
    }
}

fn session_labels(
    primary: String,
    secondary: Option<String>,
    secondary_color: u32,
    secondary_size: Pixels,
    sizing: SessionLabelSizing,
) -> gpui::Div {
    let labels = div().flex().items_center();
    match secondary {
        Some(secondary) => labels.child(SessionLabelPair {
            primary: primary.replace('\n', " ").into(),
            secondary: secondary.replace('\n', " ").into(),
            secondary_color,
            secondary_size,
            sizing,
        }),
        None => labels.child(truncated_label(primary)),
    }
}

pub(super) fn tab_title(
    label: String,
    program: Option<String>,
    agent: Option<AgentProgram>,
    program_color: u32,
    size: Pixels,
    sizing: SessionLabelSizing,
    agent_selector: impl FnOnce() -> String,
) -> gpui::Div {
    match agent {
        Some(agent) => div()
            .flex()
            .items_center()
            .gap(SESSION_LABEL_GAP)
            .child(
                div()
                    .debug_selector(agent_selector)
                    .flex_shrink_0()
                    .child(icon(agent_icon(agent), size + px(1.), program_color)),
            )
            .child(div().flex().min_w_0().child(truncated_label(label))),
        None => session_labels(label, program, program_color, size, sizing),
    }
}

struct Tooltip(SharedString);

impl Render for Tooltip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        tooltip_body(&self.0, cx)
    }
}

pub(super) fn tooltip_body(label: &str, cx: &App) -> SpinnerOccluder {
    let theme = theme(cx);
    let body = div()
        .px_2()
        .py_1()
        .rounded(px(6.))
        .border_1()
        .border_color(hsla(theme.border_strong))
        .bg(hsla(theme.raised))
        .font_family(".SystemUIFont")
        .text_size(px(12.))
        .text_color(hsla(theme.text))
        .flex()
        .flex_col()
        .children(label.lines().map(|line| {
            div()
                .debug_selector(|| format!("tooltip-line-{line}"))
                .child(line.to_owned())
        }));
    SpinnerOccluder::new(body, Layer::Tooltip, None)
}

pub(super) fn tooltip(label: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView {
    let label = label.into();
    move |_, cx| cx.new(|_| Tooltip(label.clone())).into()
}

#[derive(Clone, Copy)]
pub(super) enum IconButtonStyle {
    Chrome,
    Raised,
    Compact,
    CompactRaised,
    PaneControl,
    Status { selected: bool },
}

pub(super) fn icon_button(
    theme: &Theme,
    id: String,
    symbol: Icon,
    style: IconButtonStyle,
    tooltip_text: Option<&'static str>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let id = SharedString::from(id);
    let (target, size, radius) = match style {
        IconButtonStyle::Compact | IconButtonStyle::CompactRaised => (18., 14., 4.),
        IconButtonStyle::PaneControl => (PANE_CONTROL_BUTTON_SIZE, 13., 4.),
        IconButtonStyle::Status { .. } => (ICON_BUTTON_SIZE, 14., 6.),
        IconButtonStyle::Chrome | IconButtonStyle::Raised => (ICON_BUTTON_SIZE, 16., 6.),
    };
    let hover = match style {
        IconButtonStyle::Chrome
        | IconButtonStyle::Compact
        | IconButtonStyle::Status { selected: false } => theme.raised,
        IconButtonStyle::Raised
        | IconButtonStyle::CompactRaised
        | IconButtonStyle::PaneControl
        | IconButtonStyle::Status { selected: true } => theme.selected,
    };
    div()
        .id(id.clone())
        .debug_selector(|| id.to_string())
        .group(id.clone())
        .flex_shrink_0()
        .size(px(target))
        .rounded(px(radius))
        .flex()
        .items_center()
        .justify_center()
        .when(
            matches!(style, IconButtonStyle::Status { selected: true }),
            |button| button.bg(hsla(theme.selected)),
        )
        .when(matches!(style, IconButtonStyle::PaneControl), |button| {
            button.bg(hsla(theme.terminal_background))
        })
        .hover(|style| style.bg(hsla(hover)))
        .active(|style| style.bg(hsla(theme.selected)))
        .child(
            icon(
                symbol,
                px(size),
                match style {
                    IconButtonStyle::Status { .. } => theme.text_muted,
                    IconButtonStyle::PaneControl => theme.text,
                    _ => theme.text_secondary,
                },
            )
            .group_hover(id, |style| style.text_color(hsla(theme.text))),
        )
        .when_some(tooltip_text, |button, label| button.tooltip(tooltip(label)))
        .on_click(move |event, window, cx| {
            cx.stop_propagation();
            on_click(event, window, cx);
        })
}

pub(super) fn action_button(
    theme: &Theme,
    id: String,
    label: impl Into<SharedString>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    button_box(id, label)
        .border_1()
        .border_color(hsla(theme.border_strong))
        .text_color(hsla(theme.text))
        .hover(|style| style.bg(hsla(theme.raised)))
        .on_click(on_click)
}

pub(super) fn disabled_button(
    theme: &Theme,
    id: String,
    label: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    button_box(id, label)
        .border_1()
        .border_color(hsla(theme.border))
        .text_color(hsla(theme.text_muted))
}

pub(super) fn button_box(id: String, label: impl Into<SharedString>) -> gpui::Stateful<gpui::Div> {
    div()
        .id(SharedString::from(id))
        .flex_shrink_0()
        .px_3()
        .py_1()
        .rounded(px(6.))
        .text_size(px(13.))
        .child(label.into())
}
