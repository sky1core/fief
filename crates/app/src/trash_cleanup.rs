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
        time::{Duration, Instant, SystemTime},
    },
};

#[cfg(target_os = "macos")]
type ScanTrash = dyn Fn(&Path, Option<&mut TrashCheck>, &AtomicBool) -> TrashReport + Send + Sync;

#[cfg(target_os = "macos")]
const DELETION_HOLD: Duration = Duration::from_secs(5 * 60);

#[cfg(target_os = "macos")]
pub(super) struct TrashCleanup {
    scan: Arc<ScanTrash>,
    timer: Option<Task<()>>,
    active: Option<Arc<AtomicBool>>,
    requested: bool,
    open_settings_on_denial: bool,
    report: TrashReport,
    open_controls: usize,
    hold_until: Option<Instant>,
}

#[cfg(target_os = "macos")]
impl TrashCleanup {
    pub(super) fn new(scan: Arc<ScanTrash>, now: Instant) -> Self {
        Self {
            scan,
            timer: None,
            active: None,
            requested: false,
            open_settings_on_denial: false,
            report: TrashReport::default(),
            open_controls: 0,
            hold_until: Some(now + DELETION_HOLD),
        }
    }
}

#[cfg(target_os = "macos")]
impl Global for TrashCleanup {}

pub(super) fn initialize(_cx: &mut App) {
    #[cfg(target_os = "macos")]
    {
        let scan: Arc<ScanTrash> = Arc::new(|home, check, cancelled| {
            let cancelled = || cancelled.load(Ordering::Relaxed);
            match check {
                Some(check) => empty_trash(home, |added| check.is_due(Some(added)), cancelled),
                None => empty_trash(home, |_| false, cancelled),
            }
        });
        let now = _cx.background_executor().now();
        _cx.set_global(TrashCleanup::new(scan, now));
        schedule(Some(DELETION_HOLD), _cx);
    }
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
    }
}

pub(super) fn settings_changed(_automatic_enabled: bool, _cx: &mut App) {
    #[cfg(target_os = "macos")]
    if _cx.has_global::<TrashCleanup>() {
        let automatic = _cx.global::<SettingsGlobal>().0.trash.automatic;
        let hold_until = _cx.background_executor().now() + DELETION_HOLD;
        let state = _cx.global_mut::<TrashCleanup>();
        state.hold_until = Some(hold_until);
        if _automatic_enabled || !automatic {
            if let Some(active) = &state.active {
                active.store(true, Ordering::Relaxed);
            }
            state.open_settings_on_denial = _automatic_enabled;
            check_now(_cx);
        }
    }
}

pub(super) fn controls_opened(_cx: &mut App) {
    #[cfg(target_os = "macos")]
    if _cx.has_global::<TrashCleanup>() {
        let state = _cx.global_mut::<TrashCleanup>();
        state.open_controls += 1;
        if let Some(active) = &state.active {
            active.store(true, Ordering::Relaxed);
        }
    }
}

pub(super) fn controls_closed(_cx: &mut App) {
    #[cfg(target_os = "macos")]
    if _cx.has_global::<TrashCleanup>() {
        let state = _cx.global_mut::<TrashCleanup>();
        state.open_controls -= 1;
        if state.open_controls == 0 {
            check_now(_cx);
        }
    }
}

pub(super) fn check_now(_cx: &mut App) {
    #[cfg(target_os = "macos")]
    schedule(None, _cx);
}

#[cfg(target_os = "macos")]
fn schedule(delay: Option<Duration>, cx: &mut App) {
    if !cx.has_global::<TrashCleanup>() {
        return;
    }
    let policy = cx.global::<SettingsGlobal>().0.trash;
    let now = cx.background_executor().now();
    let state = cx.global_mut::<TrashCleanup>();
    state.timer = None;
    state.requested = policy.automatic && delay.is_none();
    if !policy.automatic || state.active.is_some() {
        return;
    }
    if let Some(delay) = delay {
        let timer = cx.background_executor().timer(delay);
        let task = cx.spawn(async move |cx| {
            timer.await;
            cx.update(check_now);
        });
        cx.global_mut::<TrashCleanup>().timer = Some(task);
        return;
    }

    let deleting = state.open_controls == 0 && state.hold_until.is_none_or(|hold| hold <= now);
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
            if !deleting {
                return Some((scan(&home, None, &cancelled), None));
            }
            let mut check = TrashCheck::new(policy.period, SystemTime::now());
            let report = scan(&home, Some(&mut check), &cancelled);
            Some((report, Some(check.next_check())))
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
            let next = if let Some((report, next)) = report {
                if !cancelled {
                    if open_settings_on_denial && report.full_disk_access_denied {
                        open_full_disk_access_settings(cx);
                    }
                    publish_report(report, cx);
                } else if state.report.deletion_errors != report.deletion_errors
                    && !report.deletion_errors.is_empty()
                {
                    state.report.deletion_errors = report.deletion_errors;
                }
                (!requested && !cancelled).then_some(next)
            } else {
                None
            };
            match next {
                None => schedule(None, cx),
                Some(Some(deadline)) => schedule(
                    Some(
                        deadline
                            .duration_since(SystemTime::now())
                            .unwrap_or_default(),
                    ),
                    cx,
                ),
                Some(None) => {
                    let now = cx.background_executor().now();
                    let state = cx.global::<TrashCleanup>();
                    let hold = state
                        .hold_until
                        .filter(|hold| *hold > now)
                        .map(|hold| hold - now);
                    if hold.is_some() || state.open_controls == 0 {
                        schedule(hold, cx);
                    }
                }
            }
        });
    })
    .detach();
}
