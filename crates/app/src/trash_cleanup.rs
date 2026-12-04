use gpui::App;

#[cfg(target_os = "macos")]
use {
    crate::{preferences::SettingsGlobal, widgets::home_dir},
    fief_external::trash::{TrashReport, empty_trash},
    fief_model::trash::TrashCheck,
    gpui::{Global, Priority, Task},
    std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::SystemTime,
    },
};

#[cfg(target_os = "macos")]
#[derive(Default)]
pub(super) struct TrashCleanup {
    timer: Option<Task<()>>,
    active: Option<Arc<AtomicBool>>,
    requested: bool,
    report: TrashReport,
}

#[cfg(target_os = "macos")]
impl Global for TrashCleanup {}

pub(super) fn initialize(cx: &mut App) {
    #[cfg(target_os = "macos")]
    cx.set_global(TrashCleanup::default());
    check_now(cx);
}

pub(super) fn permission_denied(_cx: &App) -> bool {
    #[cfg(target_os = "macos")]
    return _cx
        .try_global::<TrashCleanup>()
        .is_some_and(|state| state.report.permission_denied);
    #[cfg(not(target_os = "macos"))]
    false
}

pub(super) fn failure_message(_cx: &App) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let report = &_cx.try_global::<TrashCleanup>()?.report;
        if !report.deletion_errors.is_empty() {
            return Some(format!(
                "Could not delete items from the Trash.\n{}",
                report.deletion_errors.join("\n")
            ));
        }
        if let Some(error) = &report.scan_error {
            return Some(format!("Could not check the Trash. {error}"));
        }
    }
    None
}

#[cfg(target_os = "macos")]
pub(super) fn publish_report(report: TrashReport, cx: &mut App) {
    let state = cx.global_mut::<TrashCleanup>();
    if state.report != report {
        state.report = report;
        cx.refresh_windows();
    }
}

pub(super) fn settings_changed(cx: &mut App) {
    #[cfg(target_os = "macos")]
    if let Some(active) = cx
        .try_global::<TrashCleanup>()
        .and_then(|state| state.active.as_ref())
    {
        active.store(true, Ordering::Relaxed);
    }
    check_now(cx);
}

pub(super) fn check_now(_cx: &mut App) {
    #[cfg(target_os = "macos")]
    schedule(None, _cx);
}

#[cfg(target_os = "macos")]
fn schedule(deadline: Option<SystemTime>, cx: &mut App) {
    if !cx.has_global::<TrashCleanup>() {
        return;
    }
    let policy = cx.global::<SettingsGlobal>().0.trash;
    let state = cx.global_mut::<TrashCleanup>();
    state.timer = None;
    state.requested = policy.automatic && deadline.is_none();
    if !policy.automatic || state.active.is_some() {
        return;
    }
    if let Some(deadline) = deadline {
        let delay = deadline
            .duration_since(SystemTime::now())
            .unwrap_or_default();
        let timer = cx.background_executor().timer(delay);
        let task = cx.spawn(async move |cx| {
            timer.await;
            cx.update(check_now);
        });
        cx.global_mut::<TrashCleanup>().timer = Some(task);
        return;
    }

    let cancelled = Arc::new(AtomicBool::new(false));
    cx.global_mut::<TrashCleanup>().active = Some(cancelled.clone());
    cx.global_mut::<TrashCleanup>().requested = false;
    let home = home_dir(cx).to_owned();
    let work = cx
        .background_executor()
        .spawn_with_priority(Priority::Low, async move {
            if cancelled.load(Ordering::Relaxed) {
                return None;
            }
            let mut check = TrashCheck::new(policy.period, SystemTime::now());
            let report = empty_trash(
                &home,
                |added| check.is_due(Some(added)),
                || cancelled.load(Ordering::Relaxed),
            );
            Some((report, check.next_check()))
        });
    cx.spawn(async move |cx| {
        let report = work.await;
        cx.update(|cx| {
            let state = cx.global_mut::<TrashCleanup>();
            let cancelled = state
                .active
                .take()
                .is_some_and(|active| active.load(Ordering::Relaxed));
            let requested = state.requested;
            let deadline = if let Some((report, deadline)) = report {
                if !cancelled {
                    publish_report(report, cx);
                } else if state.report.deletion_errors != report.deletion_errors
                    && !report.deletion_errors.is_empty()
                {
                    state.report.deletion_errors = report.deletion_errors;
                    cx.refresh_windows();
                }
                (!requested && !cancelled).then_some(deadline)
            } else {
                None
            };
            schedule(deadline, cx);
        });
    })
    .detach();
}
