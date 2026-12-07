mod native;

pub(crate) use native::Timing;
#[cfg(target_os = "macos")]
pub(crate) use native::{Body, RoundedRect, Shade};
#[cfg(any(test, target_os = "macos"))]
pub(crate) use native::{Change, ShadePaint, SpinnerId, Sprite, Surface};
pub(crate) use native::{HorizontalGradient, Layer, SpinnerLayers};

use self::native::{Badge, NativeSpinners, Occluder, OccluderPaint};
use crate::{preferences::SettingsGlobal, root::RootRegion};
use fief_core::protocol::RefreshRate;
use gpui::{
    AbsoluteLength, AnyElement, AnyWindowHandle, App, Bounds, BoxShadow, Corners, Element,
    ElementId, Entity, EntityId, Global, GlobalElementId, InspectorElementId, InteractiveElement,
    IntoElement, LayoutId, ParentElement, Pixels, Refineable, Render, RenderOnce, StyleRefinement,
    Styled, Subscription, Task, ViewElement, Window, div, point, prelude::FluentBuilder,
};
use std::{
    cell::{Ref, RefCell},
    collections::HashMap,
    f32::consts::TAU,
    rc::Rc,
    sync::LazyLock,
    time::{Duration, Instant},
};

const STEPS: usize = 12;
const PHASE_INTERVAL: Duration = Duration::from_millis(100);
static DIRECTIONS: LazyLock<[(f32, f32); STEPS]> =
    LazyLock::new(|| std::array::from_fn(|step| (TAU * step as f32 / STEPS as f32).sin_cos()));

pub(crate) fn dot_bounds(size: Pixels, phase: usize, trail: usize) -> Bounds<Pixels> {
    let step = (phase + STEPS - trail) % STEPS;
    let (x, y) = DIRECTIONS[step];
    let diameter = size * (0.18 - 0.018 * trail as f32);
    let center = (size - diameter) / 2.;
    let radius = size * 0.35;
    Bounds::new(
        point(center + radius * x, center - radius * y),
        gpui::size(diameter, diameter),
    )
}

#[derive(IntoElement)]
pub(super) struct WorkingSpinner {
    pub(super) size: Pixels,
    pub(super) color: u32,
    pub(super) region: RootRegion,
    pub(super) floating: bool,
}

impl RenderOnce for WorkingSpinner {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let phase = SpinnerClock::gpui_phase(window, cx);
        let size = self.size;
        let inner = div()
            .relative()
            .size_full()
            .when_some(phase, |inner, phase| {
                let color = crate::theme::hsla(self.color);
                inner.children((0..6).map(|trail| {
                    let dot_bounds = dot_bounds(size, phase, trail);
                    div()
                        .when(trail == 0, |dot| {
                            dot.debug_selector(|| {
                                format!("working-spinner-head-{}", f32::from(size))
                            })
                        })
                        .absolute()
                        .left(dot_bounds.left())
                        .top(dot_bounds.top())
                        .size(dot_bounds.size.width)
                        .rounded_full()
                        .bg(color)
                }))
            });
        div()
            .debug_selector(|| format!("working-spinner-{}", f32::from(size)))
            .size(size)
            .flex_shrink_0()
            .child(inner)
            .on_children_prepainted(move |children, window, cx| {
                let bounds = children[0];
                let clip = window.content_mask().bounds.intersect(&bounds);
                if !clip.is_empty() {
                    SpinnerClock::record_badge(
                        self.region,
                        Badge {
                            bounds,
                            clip,
                            color: self.color,
                            layer: Layer::spinner(self.region, self.floating),
                        },
                        window,
                        cx,
                    );
                }
            })
    }
}

pub(crate) struct SpinnerOccluder {
    element: AnyElement,
    layer: Layer,
    region: Option<RootRegion>,
    paint: CoverStyle,
}

enum CoverStyle {
    Body {
        corners: Corners<AbsoluteLength>,
        shadows: Option<Rc<[BoxShadow]>>,
    },
    Fade(HorizontalGradient),
}

impl SpinnerOccluder {
    pub(crate) fn new(
        mut element: impl IntoElement + Styled,
        layer: Layer,
        region: Option<RootRegion>,
    ) -> Self {
        let style = element.style();
        let corners = Corners::default().refined(style.corner_radii.clone());
        let mut shadows = style
            .box_shadow
            .as_deref()
            .unwrap_or_default()
            .iter()
            .filter(|shadow| !shadow.inset && !shadow.color.is_transparent())
            .peekable();
        let shadows = shadows.peek().is_some().then(|| shadows.cloned().collect());
        Self {
            element: element.into_any_element(),
            layer,
            region,
            paint: CoverStyle::Body { corners, shadows },
        }
    }

    pub(crate) fn fade(
        element: impl IntoElement,
        layer: Layer,
        region: RootRegion,
        colors: HorizontalGradient,
    ) -> Self {
        Self {
            element: element.into_any_element(),
            layer,
            region: Some(region),
            paint: CoverStyle::Fade(colors),
        }
    }
}

impl Element for SpinnerOccluder {
    type RequestLayoutState = ();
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
    ) -> (LayoutId, ()) {
        (self.element.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(clock) = cx.try_global::<SpinnerClock>()
            && let Some(native) = clock
                .state
                .borrow_mut()
                .windows
                .get_mut(&window.window_handle())
                .and_then(|state| state.native.as_mut())
        {
            let paint = match &self.paint {
                CoverStyle::Body { corners, shadows } => OccluderPaint::Body {
                    corners: corners
                        .to_pixels(window.rem_size())
                        .clamp_radii_for_quad_size(bounds.size),
                    shadows: shadows.clone(),
                },
                CoverStyle::Fade(colors) => OccluderPaint::Fade(*colors),
            };
            native.record_occluder(
                window.current_view(),
                self.region,
                Occluder {
                    bounds,
                    clip: window.content_mask().bounds,
                    layer: self.layer,
                    paint,
                },
            );
        }
        self.element.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.element.paint(window, cx);
    }
}

pub(super) struct SpinnerClock {
    state: Rc<RefCell<ClockState>>,
    _window_closed: Subscription,
}

#[derive(Default)]
struct ClockState {
    phase: usize,
    started_at: Option<Instant>,
    windows: HashMap<AnyWindowHandle, SpinnerWindow>,
    native_epoch: Option<Instant>,
}

struct SpinnerWindow {
    views: HashMap<EntityId, RootRegion>,
    visible: bool,
    phase: usize,
    phase_changed_at: Instant,
    max_refresh_rate: RefreshRate,
    redraw_at: Option<Instant>,
    timer: Option<Task<()>>,
    _visibility: Subscription,
    native: Option<NativeSpinners>,
}

impl Global for SpinnerClock {}

impl SpinnerClock {
    fn ensure_window(window: &Window, cx: &mut App) {
        if !cx.has_global::<Self>() {
            let window_closed = cx.on_window_closed(|cx, id| {
                let mut clock = cx.global::<Self>().state.borrow_mut();
                clock.windows.retain(|handle, _| handle.window_id() != id);
                clock.pause_if_idle(cx);
            });
            cx.set_global(Self {
                state: Rc::default(),
                _window_closed: window_closed,
            });
        }

        let mut clock = cx.global::<Self>().state.borrow_mut();
        let handle = window.window_handle();
        if clock.windows.contains_key(&handle) {
            return;
        }
        let now = cx.background_executor().now();
        let phase = ClockState::phase_at(clock.phase, clock.started_at, now);
        let max_refresh_rate = cx.global::<SettingsGlobal>().0.max_refresh_rate;
        clock.windows.insert(
            handle,
            SpinnerWindow {
                views: HashMap::new(),
                visible: window.is_visible(),
                phase,
                phase_changed_at: now,
                max_refresh_rate,
                redraw_at: Some(now + PHASE_INTERVAL.max(max_refresh_rate.interval())),
                timer: None,
                native: crate::platform::spinner_layers(window).map(NativeSpinners::new),
                _visibility: window.observe_window_visibility(|visibility, window, cx| {
                    Self::visibility_changed(window, visibility.is_visible(), cx);
                }),
            },
        );
    }

    fn gpui_phase(window: &Window, cx: &App) -> Option<usize> {
        let mut clock = cx.global::<Self>().state.borrow_mut();
        let handle = window.window_handle();
        let state = &clock.windows[&handle];
        if state.native.is_some() {
            clock
                .native_epoch
                .get_or_insert_with(|| cx.background_executor().now());
            return None;
        }
        let phase = if state.visible && clock.started_at.is_none() {
            clock.phase
        } else {
            state.phase
        };
        Some(phase)
    }

    fn record_badge(region: RootRegion, badge: Badge, window: &Window, cx: &App) {
        let mut clock = cx.global::<Self>().state.borrow_mut();
        let state = clock.windows.get_mut(&window.window_handle()).unwrap();
        let view = window.current_view();
        if let Some(native) = &mut state.native {
            native.record_badge(view, region, badge);
        } else {
            state.views.insert(view, region);
        }
    }

    pub(super) fn begin_frame(window: &Window, cx: &mut App) {
        Self::ensure_window(window, cx);
        let mut clock = cx.global::<Self>().state.borrow_mut();
        let handle = window.window_handle();
        let max_refresh_rate = cx.global::<SettingsGlobal>().0.max_refresh_rate;
        let minimum_gap = PHASE_INTERVAL.max(max_refresh_rate.interval());
        let ClockState {
            windows,
            started_at,
            phase,
            ..
        } = &mut *clock;
        let state = windows.get_mut(&handle).unwrap();
        if let Some(native) = &mut state.native {
            native.begin_frame();
            state.max_refresh_rate = max_refresh_rate;
        } else if state.visible && started_at.is_some() {
            let now = cx.background_executor().now();
            state.set_max_refresh_rate(max_refresh_rate);
            state.update_gpui_frame(now, minimum_gap, || {
                ClockState::phase_at(*phase, *started_at, now)
            });
        }
    }

    pub(super) fn cache_views<'a, V: Render>(
        window: &Window,
        cx: &'a App,
    ) -> impl Fn(Entity<V>, StyleRefinement) -> AnyElement + 'a {
        let handle = window.window_handle();
        let spinning = cx.try_global::<Self>().and_then(|clock| {
            Ref::filter_map(clock.state.borrow(), |clock| {
                clock
                    .windows
                    .get(&handle)
                    .filter(|state| state.phase != 0 && !state.views.is_empty())
            })
            .ok()
        });
        move |view, style| {
            let id = view.entity_id();
            let view = view.cached(style);
            if let Some(state) = &spinning
                && state.views.contains_key(&id)
            {
                return SpinnerView {
                    view,
                    phase: state.phase,
                }
                .into_any_element();
            }
            view.into_any_element()
        }
    }

    pub(super) fn retain_views(
        window: &Window,
        cx: &App,
        mut mounted: impl FnMut(RootRegion, EntityId) -> bool,
    ) {
        if let Some(clock) = cx.try_global::<Self>()
            && let Some(state) = clock
                .state
                .borrow_mut()
                .windows
                .get_mut(&window.window_handle())
        {
            if let Some(native) = &mut state.native {
                native.retain_views(mounted);
            } else {
                state
                    .views
                    .retain(|&view, &mut region| mounted(region, view));
            }
        }
    }

    pub(super) fn has_region(region: RootRegion, window: &Window, cx: &App) -> bool {
        cx.try_global::<Self>().is_some_and(|clock| {
            clock
                .state
                .borrow()
                .windows
                .get(&window.window_handle())
                .is_some_and(|state| {
                    state
                        .views
                        .values()
                        .any(|&view_region| view_region == region)
                })
        })
    }

    pub(super) fn clear_view(view: EntityId, window: &Window, cx: &App) {
        if let Some(clock) = cx.try_global::<Self>()
            && let Some(state) = clock
                .state
                .borrow_mut()
                .windows
                .get_mut(&window.window_handle())
        {
            state.views.remove(&view);
            if let Some(native) = &mut state.native {
                native.clear_view(view);
            }
        }
    }

    pub(super) fn finish_frame(window: &Window, cx: &App) {
        let Some(clock) = cx.try_global::<Self>() else {
            return;
        };
        let mut clock = clock.state.borrow_mut();
        let handle = window.window_handle();
        let ClockState {
            windows,
            started_at,
            phase,
            ..
        } = &mut *clock;
        let Some(state) = windows.get_mut(&handle) else {
            return;
        };
        if state.native.is_some() {
            return;
        }
        if state.has_visible_badges() {
            if started_at.is_none() {
                let now = cx.background_executor().now();
                *started_at = Some(now);
                state.max_refresh_rate = cx.global::<SettingsGlobal>().0.max_refresh_rate;
                state.start_gpui_frames(
                    now,
                    *phase,
                    PHASE_INTERVAL.max(state.max_refresh_rate.interval()),
                );
            }
            state.arm_timer(handle, cx);
        } else {
            state.timer = None;
            clock.pause_if_idle(cx);
        }
    }

    pub(super) fn finish_native_frame(window: &Window, cx: &App) {
        let mut clock = cx.global::<Self>().state.borrow_mut();
        let Some(epoch) = clock.native_epoch else {
            return;
        };
        let handle = window.window_handle();
        let state = clock.windows.get_mut(&handle).unwrap();
        let Some(native) = &mut state.native else {
            return;
        };
        let timing = Timing {
            epoch,
            interval: PHASE_INTERVAL.max(state.max_refresh_rate.interval()),
        };
        native.finish_frame(window, cx, timing, state.visible);
    }

    #[cfg(test)]
    pub(crate) fn install_layers(
        window: &mut Window,
        cx: &mut App,
        layers: Box<dyn SpinnerLayers>,
    ) {
        Self::ensure_window(window, cx);
        let mut clock = cx.global::<Self>().state.borrow_mut();
        let state = clock.windows.get_mut(&window.window_handle()).unwrap();
        state.native = Some(NativeSpinners::new(layers));
        state.views.clear();
        state.timer = None;
        window.refresh();
    }

    fn visibility_changed(window: &Window, visible: bool, cx: &mut App) {
        let state = cx.global::<Self>().state.clone();
        let mut clock = state.borrow_mut();
        let state = clock.windows.get_mut(&window.window_handle()).unwrap();
        state.visible = visible;
        if let Some(native) = &mut state.native {
            if visible {
                window.defer(cx, |window, _| window.refresh());
            } else {
                native.hide();
            }
            return;
        }
        if visible {
            state.redraw_at = Some(
                cx.background_executor().now()
                    + PHASE_INTERVAL.max(state.max_refresh_rate.interval()),
            );
            for &view in state.views.keys() {
                cx.notify(view);
            }
        } else {
            state.timer = None;
            clock.pause_if_idle(cx);
        }
    }

    fn redraw_if_due(handle: AnyWindowHandle, cx: &mut App) -> Option<Duration> {
        let state = cx.global::<Self>().state.clone();
        let mut clock = state.borrow_mut();
        let state = clock.windows.get_mut(&handle).unwrap();
        let remaining = state
            .redraw_at
            .unwrap()
            .saturating_duration_since(cx.background_executor().now());
        if !remaining.is_zero() {
            return Some(remaining);
        }
        state.redraw_at = None;
        state.timer.take().unwrap().detach();
        for &view in state.views.keys() {
            cx.notify(view);
        }
        None
    }
}

impl ClockState {
    fn phase_at(phase: usize, started_at: Option<Instant>, now: Instant) -> usize {
        let elapsed = started_at.map_or(Duration::ZERO, |start| now - start);
        let steps = elapsed.as_nanos() / PHASE_INTERVAL.as_nanos();
        (phase + (steps % STEPS as u128) as usize) % STEPS
    }

    fn pause_if_idle(&mut self, cx: &App) {
        if self.started_at.is_some()
            && !self
                .windows
                .values()
                .any(|state| state.native.is_none() && state.has_visible_badges())
        {
            self.phase =
                Self::phase_at(self.phase, self.started_at, cx.background_executor().now());
            self.started_at = None;
        }
    }
}

impl SpinnerWindow {
    fn set_max_refresh_rate(&mut self, max_refresh_rate: RefreshRate) {
        if self.max_refresh_rate != max_refresh_rate {
            self.max_refresh_rate = max_refresh_rate;
            self.timer = None;
        }
    }

    fn start_gpui_frames(&mut self, now: Instant, phase: usize, minimum_gap: Duration) {
        self.phase = phase;
        self.phase_changed_at = now;
        self.redraw_at = Some(now + minimum_gap);
    }

    fn update_gpui_frame(
        &mut self,
        now: Instant,
        minimum_gap: Duration,
        phase_at: impl FnOnce() -> usize,
    ) {
        let next_phase_at = self.phase_changed_at + minimum_gap;
        if now >= next_phase_at {
            let phase = phase_at();
            if self.phase != phase {
                self.phase = phase;
                self.phase_changed_at = now;
            }
        }
        self.redraw_at = Some(if minimum_gap > PHASE_INTERVAL && now < next_phase_at {
            next_phase_at
        } else {
            now + minimum_gap
        });
    }

    fn arm_timer(&mut self, handle: AnyWindowHandle, cx: &App) {
        if self.timer.is_some() {
            return;
        }
        let deadline = self.redraw_at.unwrap();
        self.timer = Some(cx.spawn(async move |cx| {
            let executor = cx.background_executor();
            let mut delay = deadline.saturating_duration_since(executor.now());
            loop {
                cx.background_executor().timer(delay).await;
                let Some(remaining) = cx.update(|cx| SpinnerClock::redraw_if_due(handle, cx))
                else {
                    break;
                };
                delay = remaining;
            }
        }));
    }

    fn has_visible_badges(&self) -> bool {
        self.visible && !self.views.is_empty()
    }
}

struct SpinnerView<V: Render> {
    view: ViewElement<Entity<V>>,
    phase: usize,
}

impl<V: Render> Element for SpinnerView<V> {
    type RequestLayoutState = Option<AnyElement>;
    type PrepaintState = (GlobalElementId, Option<AnyElement>);

    fn id(&self) -> Option<ElementId> {
        self.view.id()
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        self.view.source_location()
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.view.request_layout(id, inspector, window, cx)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        inspector: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let cache_id =
            window.with_global_id(ElementId::Integer(self.phase as u64), |id, _| id.clone());
        let element = self
            .view
            .prepaint(Some(&cache_id), inspector, bounds, layout, window, cx);
        (cache_id, element)
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        inspector: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout: &mut Self::RequestLayoutState,
        (cache_id, element): &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.view.paint(
            Some(cache_id),
            inspector,
            bounds,
            layout,
            element,
            window,
            cx,
        );
    }
}
