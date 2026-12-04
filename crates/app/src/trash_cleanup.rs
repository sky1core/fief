use gpui::App;

#[cfg(target_os = "macos")]
use {
    crate::{preferences::SettingsGlobal, widgets::home_dir},
    fief_external::trash::{TrashReport, empty_trash},
    fief_model::trash::TrashCheck,
    gpui::{Global, Priority, Task},
    std::{
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::SystemTime,
    },
};

#[cfg(target_os = "macos")]
type ScanTrash = dyn Fn(&Path, &mut TrashCheck, &AtomicBool) -> TrashReport + Send + Sync;

#[cfg(target_os = "macos")]
pub(super) struct TrashCleanup {
    scan: Arc<ScanTrash>,
    timer: Option<Task<()>>,
    active: Option<Arc<AtomicBool>>,
    requested: bool,
    open_settings_on_denial: bool,
    report: TrashReport,
}

#[cfg(target_os = "macos")]
impl TrashCleanup {
    pub(super) fn new(scan: Arc<ScanTrash>) -> Self {
        Self {
            scan,
            timer: None,
            active: None,
            requested: false,
            open_settings_on_denial: false,
            report: TrashReport::default(),
        }
    }
}

#[cfg(target_os = "macos")]
impl Global for TrashCleanup {}

pub(super) fn initialize(cx: &mut App) {
    #[cfg(target_os = "macos")]
    cx.set_global(TrashCleanup::new(Arc::new(|home, check, cancelled| {
        empty_trash(
            home,
            |added| check.is_due(Some(added)),
            || cancelled.load(Ordering::Relaxed),
        )
    })));
    check_now(cx);
}

#[cfg(target_os = "macos")]
pub(super) fn full_disk_access_denied(cx: &App) -> bool {
    cx.try_global::<TrashCleanup>()
        .is_some_and(|state| state.report.full_disk_access_denied)
}

#[cfg(target_os = "macos")]
pub(super) fn open_full_disk_access_settings(cx: &App) {
    cx.open_url("x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles");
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

pub(super) fn settings_changed(_automatic_enabled: bool, cx: &mut App) {
    #[cfg(target_os = "macos")]
    if cx.has_global::<TrashCleanup>() {
        let state = cx.global_mut::<TrashCleanup>();
        if let Some(active) = &state.active {
            active.store(true, Ordering::Relaxed);
        }
        state.open_settings_on_denial = _automatic_enabled;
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
    state.active = Some(cancelled.clone());
    state.requested = false;
    let open_settings_on_denial = std::mem::take(&mut state.open_settings_on_denial);
    let scan = state.scan.clone();
    let home = home_dir(cx).to_owned();
    let work = cx
        .background_executor()
        .spawn_with_priority(Priority::Low, async move {
            if cancelled.load(Ordering::Relaxed) {
                return None;
            }
            let mut check = TrashCheck::new(policy.period, SystemTime::now());
            let report = scan(&home, &mut check, &cancelled);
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
                    if open_settings_on_denial && report.full_disk_access_denied {
                        open_full_disk_access_settings(cx);
                    }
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
