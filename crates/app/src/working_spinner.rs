use crate::{preferences::SettingsGlobal, root::RootRegion};
use fief_core::protocol::RefreshRate;
use gpui::{
    AnyElement, AnyWindowHandle, App, Bounds, Element, ElementId, Entity, EntityId, Global,
    GlobalElementId, InspectorElementId, InteractiveElement, IntoElement, LayoutId, ParentElement,
    Pixels, Render, RenderOnce, StyleRefinement, Styled, Subscription, Task, ViewElement, Window,
    div, prelude::FluentBuilder,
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
const INTERVAL: Duration = Duration::from_millis(100);
static DIRECTIONS: LazyLock<[(f32, f32); STEPS]> =
    LazyLock::new(|| std::array::from_fn(|step| (TAU * step as f32 / STEPS as f32).sin_cos()));

#[derive(IntoElement)]
pub(super) struct WorkingSpinner {
    pub(super) size: Pixels,
    pub(super) color: u32,
    pub(super) region: RootRegion,
}

impl RenderOnce for WorkingSpinner {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let phase = SpinnerClock::phase(window, cx);
        let size = self.size;
        let color = crate::theme::hsla(self.color);
        let radius = size * 0.35;
        let directions = &*DIRECTIONS;
        let dots = (0..6).map(|trail| {
            let step = (phase + STEPS - trail) % STEPS;
            let (x, y) = directions[step];
            let diameter = size * (0.18 - 0.018 * trail as f32);
            let center = (size - diameter) / 2.;
            div()
                .when(trail == 0, |dot| {
                    dot.debug_selector(|| format!("working-spinner-head-{}", f32::from(size)))
                })
                .absolute()
                .left(center + radius * x)
                .top(center - radius * y)
                .size(diameter)
                .rounded_full()
                .bg(color)
        });
        div()
            .debug_selector(|| format!("working-spinner-{}", f32::from(size)))
            .size(size)
            .flex_shrink_0()
            .child(div().relative().size_full().children(dots))
            .on_children_prepainted(move |children, window, cx| {
                if window.content_mask().bounds.intersects(&children[0]) {
                    SpinnerClock::record_badge(self.region, window, cx);
                }
            })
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
}

struct SpinnerWindow {
    views: HashMap<EntityId, RootRegion>,
    visible: bool,
    phase: usize,
    phase_changed_at: Instant,
    refresh_rate: RefreshRate,
    redraw_at: Option<Instant>,
    timer: Option<Task<()>>,
    _visibility: Subscription,
}

impl Global for SpinnerClock {}

impl SpinnerClock {
    fn phase(window: &Window, cx: &mut App) -> usize {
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
        if let Some(state) = clock.windows.get(&handle) {
            if state.visible && clock.started_at.is_none() {
                return clock.phase;
            }
            return state.phase;
        }
        let now = cx.background_executor().now();
        let phase = clock.phase_at(now);
        let refresh_rate = cx.global::<SettingsGlobal>().0.refresh_rate;
        clock.windows.insert(
            handle,
            SpinnerWindow {
                views: HashMap::new(),
                visible: window.is_visible(),
                phase,
                phase_changed_at: now,
                refresh_rate,
                redraw_at: Some(now + INTERVAL.max(refresh_rate.interval())),
                timer: None,
                _visibility: window.observe_window_visibility(|visibility, window, cx| {
                    Self::visibility_changed(window, visibility.is_visible(), cx);
                }),
            },
        );
        phase
    }

    fn record_badge(region: RootRegion, window: &Window, cx: &App) {
        cx.global::<Self>()
            .state
            .borrow_mut()
            .windows
            .get_mut(&window.window_handle())
            .unwrap()
            .views
            .insert(window.current_view(), region);
    }

    pub(super) fn begin_frame(window: &Window, cx: &App) {
        let Some(clock) = cx.try_global::<Self>() else {
            return;
        };
        let mut clock = clock.state.borrow_mut();
        if clock.started_at.is_none() {
            return;
        }
        let handle = window.window_handle();
        let Some(state) = clock.windows.get(&handle).filter(|state| state.visible) else {
            return;
        };
        let refresh_rate = cx.global::<SettingsGlobal>().0.refresh_rate;
        let now = cx.background_executor().now();
        let minimum_gap = refresh_rate.interval();
        let next_phase_at = state.phase_changed_at + minimum_gap;
        let (phase, redraw_at) = if minimum_gap > INTERVAL && now < next_phase_at {
            (state.phase, next_phase_at)
        } else {
            let redraw_at = if state.redraw_at.is_none() && minimum_gap <= INTERVAL {
                clock.next_step_at(now).max(now + minimum_gap)
            } else {
                now + INTERVAL.max(minimum_gap)
            };
            (clock.phase_at(now), redraw_at)
        };
        let state = clock.windows.get_mut(&handle).unwrap();
        if state.refresh_rate != refresh_rate {
            state.refresh_rate = refresh_rate;
            state.timer = None;
        }
        if state.phase != phase {
            state.phase = phase;
            state.phase_changed_at = now;
        }
        state.redraw_at = Some(redraw_at);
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
            state
                .views
                .retain(|&view, &mut region| mounted(region, view));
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
        } = &mut *clock;
        let Some(state) = windows.get_mut(&handle) else {
            return;
        };
        if state.has_visible_badges() {
            if started_at.is_none() {
                let now = cx.background_executor().now();
                *started_at = Some(now);
                state.phase = *phase;
                state.phase_changed_at = now;
                state.refresh_rate = cx.global::<SettingsGlobal>().0.refresh_rate;
                state.redraw_at = Some(now + INTERVAL.max(state.refresh_rate.interval()));
            }
            state.arm_timer(handle, cx);
        } else {
            state.timer = None;
            clock.pause_if_idle(cx);
        }
    }

    fn visibility_changed(window: &Window, visible: bool, cx: &mut App) {
        let state = cx.global::<Self>().state.clone();
        let mut clock = state.borrow_mut();
        let state = clock.windows.get_mut(&window.window_handle()).unwrap();
        state.visible = visible;
        if visible {
            state.redraw_at =
                Some(cx.background_executor().now() + INTERVAL.max(state.refresh_rate.interval()));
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
    fn phase_at(&self, now: Instant) -> usize {
        let elapsed = self.started_at.map_or(Duration::ZERO, |start| now - start);
        let steps = elapsed.as_nanos() / INTERVAL.as_nanos();
        (self.phase + (steps % STEPS as u128) as usize) % STEPS
    }

    fn next_step_at(&self, now: Instant) -> Instant {
        let elapsed = self.started_at.map_or(Duration::ZERO, |start| now - start);
        let remaining = INTERVAL.as_nanos() - elapsed.as_nanos() % INTERVAL.as_nanos();
        now + Duration::from_nanos(remaining as u64)
    }

    fn pause_if_idle(&mut self, cx: &App) {
        if self.started_at.is_some()
            && !self.windows.values().any(SpinnerWindow::has_visible_badges)
        {
            self.phase = self.phase_at(cx.background_executor().now());
            self.started_at = None;
        }
    }
}

impl SpinnerWindow {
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

impl<V: Render> IntoElement for SpinnerView<V> {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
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
