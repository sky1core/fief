use gpui::{
    AnyWindowHandle, App, Global, InteractiveElement, IntoElement, ParentElement, Pixels,
    RenderOnce, Styled, Subscription, Task, Window, div, prelude::FluentBuilder,
};
use std::{collections::HashMap, f32::consts::TAU, mem, time::Duration};

const STEPS: usize = 12;
const INTERVAL: Duration = Duration::from_millis(100);

#[derive(IntoElement)]
pub(super) struct WorkingSpinner {
    pub(super) size: Pixels,
    pub(super) color: u32,
}

impl RenderOnce for WorkingSpinner {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let phase = SpinnerClock::get_or_init(cx).phase;
        let size = self.size;
        let color = crate::theme::hsla(self.color);
        let radius = size * 0.35;
        let dots = (0..6).map(|trail| {
            let step = (phase + STEPS - trail) % STEPS;
            let (x, y) = (TAU * step as f32 / STEPS as f32).sin_cos();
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
            .on_children_prepainted(|children, window, cx| {
                if window.content_mask().bounds.intersects(&children[0]) {
                    SpinnerClock::record_badge(window, cx);
                }
            })
    }
}

struct SpinnerClock {
    phase: usize,
    windows: HashMap<AnyWindowHandle, SpinnerWindow>,
    timer: Option<Task<()>>,
    _window_closed: Subscription,
}

struct SpinnerWindow {
    badge_prepainted: bool,
    awaiting_frame: bool,
    painted_phase: usize,
}

impl Global for SpinnerClock {}

impl SpinnerClock {
    fn get_or_init(cx: &mut App) -> &Self {
        if !cx.has_global::<Self>() {
            let window_closed = cx.on_window_closed(|cx, id| {
                let clock = cx.global_mut::<Self>();
                clock.windows.retain(|handle, _| handle.window_id() != id);
                clock.stop_if_idle();
            });
            cx.set_global(Self {
                phase: 0,
                windows: HashMap::new(),
                timer: None,
                _window_closed: window_closed,
            });
        }
        cx.global::<Self>()
    }

    fn record_badge(window: &Window, cx: &mut App) {
        let clock = cx.global_mut::<Self>();
        let state = clock
            .windows
            .entry(window.window_handle())
            .or_insert_with(|| {
                window.on_next_frame(Self::resume_on_visible_frame);
                SpinnerWindow {
                    badge_prepainted: false,
                    awaiting_frame: true,
                    painted_phase: clock.phase,
                }
            });
        state.badge_prepainted = true;
        state.painted_phase = clock.phase;
    }

    fn resume_on_visible_frame(window: &mut Window, cx: &mut App) {
        let clock = cx.global_mut::<Self>();
        let Some(state) = clock.windows.get_mut(&window.window_handle()) else {
            return;
        };
        state.awaiting_frame = false;
        if state.painted_phase != clock.phase {
            window.refresh();
        }
        if clock.timer.is_none() {
            let delay = cx.background_executor().timer(INTERVAL);
            let task = cx.spawn(async move |cx| {
                delay.await;
                cx.update(Self::tick);
            });
            cx.global_mut::<Self>().timer = Some(task);
        }
    }

    fn tick(cx: &mut App) {
        let clock = cx.global_mut::<Self>();
        clock.timer.take().unwrap().detach();
        clock.phase = (clock.phase + 1) % STEPS;
        let windows: Vec<_> = clock
            .windows
            .iter_mut()
            .filter_map(|(handle, state)| {
                (!mem::replace(&mut state.awaiting_frame, true)).then_some(*handle)
            })
            .collect();
        for window in windows {
            let _ = window.update(cx, |_, window, _| {
                window.on_next_frame(Self::resume_on_visible_frame);
            });
        }
    }

    fn stop_if_idle(&mut self) {
        if self.windows.values().all(|state| state.awaiting_frame) {
            self.timer = None;
        }
    }
}

pub(super) fn finish_window_frame(window: &Window, cx: &mut App) {
    let handle = window.window_handle();
    if cx
        .try_global::<SpinnerClock>()
        .is_some_and(|clock| clock.windows.contains_key(&handle))
    {
        let clock = cx.global_mut::<SpinnerClock>();
        if !mem::take(&mut clock.windows.get_mut(&handle).unwrap().badge_prepainted) {
            clock.windows.remove(&handle);
            clock.stop_if_idle();
        }
    }
}
