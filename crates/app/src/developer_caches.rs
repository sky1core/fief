use crate::{
    actions::{CloseWindow, ReviewCaches},
    appearance::theme,
    cleanup_controls::{TrashControls, automatic_cache_checkbox},
    platform,
    preferences::SettingsGlobal,
    root::Root,
    settings::checkbox,
    theme::hsla,
    widgets::{action_button, button_box},
};
use fief_external::developer_caches::CacheTools;
use fief_model::developer_caches::{CacheKind, CacheScan, Candidate, CleanupReport};
use gpui::prelude::FluentBuilder;
use gpui::{
    App, AppContext, AsyncApp, Bounds, Context, Entity, FocusHandle, FontWeight, Global,
    InteractiveElement, IntoElement, ParentElement, Priority, PromptLevel, Render,
    StatefulInteractiveElement, Styled, Task, TitlebarOptions, Window, WindowBounds, WindowHandle,
    WindowOptions, div, px, size,
};
use std::{collections::BTreeSet, sync::Arc, time::SystemTime};

struct CacheApp {
    main: WindowHandle<Root>,
    tools: CacheTools,
    serial: (async_channel::Sender<()>, async_channel::Receiver<()>),
    timer: Option<Task<()>>,
    automatic_running: bool,
}

impl Global for CacheApp {}

struct WorkPermit(async_channel::Sender<()>);

impl Drop for WorkPermit {
    fn drop(&mut self) {
        let _ = self.0.try_send(());
    }
}

async fn acquire(cx: &AsyncApp) -> Option<WorkPermit> {
    let (send, receive) = cx.update(|cx| {
        cx.try_global::<CacheApp>()
            .map(|state| state.serial.clone())
    })?;
    receive.recv().await.ok()?;
    Some(WorkPermit(send))
}

pub(crate) fn initialize(main: WindowHandle<Root>, tools: CacheTools, cx: &mut App) {
    let serial = async_channel::bounded(1);
    serial.0.try_send(()).expect("new cache work queue");
    cx.set_global(CacheApp {
        main,
        tools,
        serial,
        timer: None,
        automatic_running: false,
    });
    cx.on_action(|_: &ReviewCaches, cx| open(cx));
    schedule(cx);
}

fn scan_inputs(cx: &App) -> Option<CacheScan> {
    let app = cx.try_global::<CacheApp>()?;
    let root = app.main.read(cx).ok()?;
    let settings = cx.global::<SettingsGlobal>().0.caches.clone();
    Some(CacheScan::new(
        app.tools.clone(),
        settings,
        root.cache_recent_folders(),
    ))
}

pub(crate) fn schedule(cx: &mut App) {
    let Some(state) = cx.try_global::<CacheApp>() else {
        return;
    };
    if state.automatic_running {
        return;
    }
    let delay = cx
        .global::<SettingsGlobal>()
        .0
        .caches
        .automatic_delay(SystemTime::now())
        .filter(|_| state.main.read(cx).is_ok());
    let timer = delay.map(|delay| {
        let timer = cx.background_executor().timer(delay);
        cx.spawn(async move |cx| {
            timer.await;
            cx.update(|cx| {
                cx.global_mut::<CacheApp>().automatic_running = true;
                cx.spawn(automatic_cleanup).detach();
            });
        })
    });
    cx.global_mut::<CacheApp>().timer = timer;
}

async fn automatic_cleanup(cx: &mut AsyncApp) {
    automatic_cleanup_once(cx).await;
    cx.update(|cx| {
        cx.global_mut::<CacheApp>().automatic_running = false;
        schedule(cx);
    });
}

async fn automatic_cleanup_once(cx: &mut AsyncApp) {
    let Some(_permit) = acquire(cx).await else {
        return;
    };
    let Some(scan) = cx.update(|cx| scan_inputs(cx)) else {
        return;
    };
    let now = SystemTime::now();
    if !scan
        .settings
        .automatic_delay(now)
        .is_some_and(|delay| delay.is_zero())
    {
        return;
    }
    let executor = cx.background_executor();
    let candidates = executor
        .spawn_with_priority(Priority::Low, async move { scan.scan(now, |_| {}) })
        .await;
    let Some(save) = cx.update(|cx| {
        let now = SystemTime::now();
        if !cx
            .global::<SettingsGlobal>()
            .0
            .caches
            .automatic_delay(now)
            .is_some_and(|delay| delay.is_zero())
        {
            return None;
        }
        Some(cx.global_mut::<SettingsGlobal>().record_cache_run(now))
    }) else {
        return;
    };
    let saved = match save {
        Ok(save) => {
            executor
                .spawn_with_priority(Priority::Low, async move { save() })
                .await
        }
        Err(error) => Err(error),
    };
    if let Err(error) = saved {
        eprintln!("Fief: could not save the last cache cleanup time: {error}");
        return;
    }
    let Some(scan) = cx.update(|cx| scan_inputs(cx)) else {
        return;
    };
    let report = delete_candidates(cx, scan, candidates, true).await;
    for error in &report.errors {
        eprintln!("Fief: could not delete cache {error}");
    }
    if !report.deleted.is_empty() {
        let delay = cx.update(|cx| platform::get(cx).notification_post_delay());
        if let Some(delay) = delay {
            executor.timer(delay).await;
        }
        cx.update(|cx| {
            platform::get(cx).post_app_notification(
                "Developer caches cleaned",
                &automatic_summary(&report),
                None,
            );
        });
    }
}

async fn delete_candidates(
    cx: &AsyncApp,
    scan: CacheScan,
    candidates: Vec<Candidate>,
    automatic: bool,
) -> CleanupReport {
    let scan = Arc::new(scan);
    let executor = cx.background_executor();
    let automatic_days =
        automatic.then(|| cx.update(|cx| cx.global::<SettingsGlobal>().cache_cleanup_days()));
    let mut report = CleanupReport::default();
    for candidate in candidates {
        if automatic_days.as_ref().is_some_and(|days| days().is_none()) {
            report.skipped += 1;
            continue;
        }
        let scan = scan.clone();
        let prepared = executor
            .spawn_with_priority(Priority::Low, async move {
                let now = SystemTime::now();
                if automatic {
                    scan.prepare_automatic_delete(candidate, now)
                } else {
                    scan.prepare_delete(candidate, now)
                }
            })
            .await;
        let Some(prepared) = prepared else {
            report.skipped += 1;
            continue;
        };
        let automatic_days = automatic_days.clone();
        let result = executor
            .spawn_with_priority(Priority::Low, async move {
                match automatic_days {
                    Some(days) => prepared.delete_automatically(days()?, SystemTime::now()),
                    None => Some(prepared.delete()),
                }
            })
            .await;
        if let Some(result) = result {
            report.record(result);
        } else {
            report.skipped += 1;
        }
    }
    report
}

struct CacheWindow(Option<WindowHandle<CacheView>>);

impl Global for CacheWindow {}

pub(crate) fn open(cx: &mut App) {
    if cx.try_global::<CacheApp>().is_none() {
        return;
    }
    if let Some(CacheWindow(None)) = cx.try_global::<CacheWindow>() {
        return;
    }
    if let Some(handle) = cx.try_global::<CacheWindow>().and_then(|window| window.0)
        && cx.windows().contains(&handle.into())
    {
        cx.defer(move |cx| {
            if let Err(error) = handle.update(cx, |_, window, _| window.activate_window()) {
                eprintln!("Fief: could not activate the cache cleanup window: {error}");
            }
        });
        return;
    }
    let bounds = Bounds::centered(None, size(px(660.), px(480.)), cx);
    cx.set_global(CacheWindow(None));
    let opened = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(365.), px(245.))),
            titlebar: Some(TitlebarOptions {
                title: Some("Developer Caches".into()),
                ..Default::default()
            }),
            is_minimizable: false,
            ..Default::default()
        },
        |window, cx| {
            cx.new(|cx| {
                let focus = cx.focus_handle();
                window.focus(&focus, cx);
                cx.observe_global::<SettingsGlobal>(|_, cx| cx.notify())
                    .detach();
                cx.observe_global::<crate::appearance::GlobalAppearance>(|_, cx| cx.notify())
                    .detach();
                let mut view = CacheView {
                    focus,
                    trash: cx.new(|cx| TrashControls::new(window, cx)),
                    settings_error: None,
                    candidates: Vec::new(),
                    selected: BTreeSet::new(),
                    operation: Operation::Scanning(None),
                    result: None,
                };
                view.scan(cx);
                view
            })
        },
    );
    cx.spawn(async move |cx| {
        let opened = opened.await;
        cx.update(|cx| match opened {
            Ok(handle) => {
                cx.set_global(CacheWindow(Some(handle)));
                crate::trash_cleanup::check_now(cx);
            }
            Err(error) => {
                cx.remove_global::<CacheWindow>();
                eprintln!("Fief: could not open the cache cleanup window: {error}");
            }
        });
    })
    .detach();
}

#[derive(PartialEq, Eq)]
enum Operation {
    Idle,
    Scanning(Option<CacheKind>),
    Confirming,
    Deleting,
}

struct CacheView {
    focus: FocusHandle,
    trash: Entity<TrashControls>,
    settings_error: Option<String>,
    candidates: Vec<Candidate>,
    selected: BTreeSet<usize>,
    operation: Operation,
    result: Option<CleanupReport>,
}

impl CacheView {
    fn scan(&mut self, cx: &mut Context<Self>) {
        self.operation = Operation::Scanning(None);
        self.selected.clear();
        self.candidates.clear();
        let (progress, stages) = async_channel::bounded(5);
        cx.spawn(async move |view, cx| {
            while let Ok(kind) = stages.recv().await {
                if view
                    .update(cx, |view, cx| {
                        if matches!(view.operation, Operation::Scanning(_)) {
                            view.operation = Operation::Scanning(Some(kind));
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |view, cx| {
            let candidates = if let Some(_permit) = acquire(cx).await
                && let Some(scan) = cx.update(|cx| scan_inputs(cx))
                && view.upgrade().is_some()
            {
                cx.background_executor()
                    .spawn_with_priority(Priority::Low, async move {
                        scan.scan(SystemTime::now(), |kind| {
                            let _ = progress.try_send(kind);
                        })
                    })
                    .await
            } else {
                Vec::new()
            };
            let _ = view.update(cx, |view, cx| {
                view.operation = Operation::Idle;
                view.candidates = candidates;
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn confirm_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.operation != Operation::Idle || self.selected.is_empty() {
            return;
        }
        self.operation = Operation::Confirming;
        cx.notify();
        let count = self.selected.len();
        let title = format!(
            "Delete {count} selected cache item{}?",
            if count == 1 { "" } else { "s" }
        );
        let answer = window.prompt(
            PromptLevel::Warning,
            &title,
            Some(
                "Selected caches will be permanently deleted. Development tools can rebuild them.",
            ),
            &["Delete", "Cancel"],
            cx,
        );
        cx.spawn(async move |view, cx| {
            let confirmed = answer.await == Ok(0);
            let _ = view.update(cx, |view, cx| {
                if confirmed {
                    view.delete(cx);
                } else {
                    view.operation = Operation::Idle;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn delete(&mut self, cx: &mut Context<Self>) {
        self.operation = Operation::Deleting;
        self.result = None;
        let selected = std::mem::take(&mut self.selected);
        let candidates: Vec<_> = std::mem::take(&mut self.candidates)
            .into_iter()
            .enumerate()
            .filter_map(|(index, candidate)| selected.contains(&index).then_some(candidate))
            .collect();
        cx.spawn(async move |view, cx| {
            let result = if let Some(_permit) = acquire(cx).await
                && let Some(scan) = cx.update(|cx| scan_inputs(cx))
                && view.upgrade().is_some()
            {
                delete_candidates(cx, scan, candidates, false).await
            } else {
                CleanupReport {
                    skipped: candidates.len(),
                    ..Default::default()
                }
            };
            let _ = view.update(cx, |view, cx| {
                view.result = Some(result);
                view.scan(cx);
            });
        })
        .detach();
        cx.notify();
    }
}

impl Render for CacheView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        let idle = self.operation == Operation::Idle;
        let can_delete = idle && !self.selected.is_empty();
        let status = match self.operation {
            Operation::Idle if self.candidates.is_empty() => Some("No old caches found.".into()),
            Operation::Scanning(Some(kind)) => Some(format!("Scanning {}…", kind.label())),
            Operation::Scanning(None) => Some("Scanning for old caches…".into()),
            Operation::Deleting => Some("Deleting selected caches…".into()),
            _ => None,
        };
        div()
            .id("developer-caches")
            .key_context("CacheCleanup")
            .track_focus(&self.focus)
            .on_action(|_: &CloseWindow, window, _| window.remove_window())
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .bg(hsla(theme.chrome))
            .text_color(hsla(theme.text))
            .font_family(".SystemUIFont")
            .text_size(px(13.))
            .child(
                div()
                    .id("cache-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .pb_3()
                            .child(automatic_cache_checkbox(cx, |view, result, cx| {
                                view.settings_error = result.err();
                                cx.notify();
                            }))
                            .children(self.settings_error.as_ref().map(|error| {
                                div().text_color(hsla(theme.error)).child(error.clone())
                            }))
                            .child(self.trash.clone()),
                    )
                    .children(status.map(|status| div().id("cache-status").child(status)))
                    .children(
                        self.candidates
                            .iter()
                            .enumerate()
                            .map(|(index, candidate)| {
                                let checked = self.selected.contains(&index);
                                div()
                                    .debug_selector(|| format!("cache-row-{index}"))
                                    .border_b_1()
                                    .border_color(hsla(theme.border_strong))
                                    .py_2()
                                    .flex()
                                    .gap_2()
                                    .items_start()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .child(checkbox(
                                                theme,
                                                format!("select-cache-{index}"),
                                                candidate.kind.label(),
                                                checked,
                                                cx.listener(move |view, _, _, cx| {
                                                    if view.operation == Operation::Idle {
                                                        if !view.selected.remove(&index) {
                                                            view.selected.insert(index);
                                                        }
                                                        cx.notify();
                                                    }
                                                }),
                                            ))
                                            .child(
                                                div()
                                                    .pl_6()
                                                    .text_color(hsla(theme.text_muted))
                                                    .child(candidate.location.clone()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_right()
                                            .child(
                                                div()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .child(format_bytes(candidate.bytes)),
                                            )
                                            .child(
                                                div()
                                                    .text_color(hsla(theme.text_muted))
                                                    .child(last_use(candidate.last_used)),
                                            ),
                                    )
                            }),
                    ),
            )
            .children(self.result.as_ref().map(|result| {
                div()
                    .id("cache-result")
                    .text_size(px(12.))
                    .when(!result.deleted.is_empty(), |element| {
                        element.child(deleted_summary(result))
                    })
                    .when(result.skipped > 0, |element| {
                        element.child(div().child(format!(
                            "{} cache item(s) were no longer eligible for deletion.",
                            result.skipped
                        )))
                    })
                    .children(result.errors.iter().map(|error| {
                        div()
                            .text_color(hsla(theme.error))
                            .child(format!("Could not delete {error}"))
                    }))
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        (if idle {
                            action_button(
                                theme,
                                "refresh-caches".into(),
                                "Refresh",
                                cx.listener(|view, _, _, cx| {
                                    view.result = None;
                                    view.scan(cx);
                                }),
                            )
                        } else {
                            button_box("refresh-caches".into(), "Refresh")
                                .text_color(hsla(theme.text_muted))
                        })
                        .debug_selector(|| "refresh-caches".into()),
                    )
                    .child(
                        (if can_delete {
                            action_button(
                                theme,
                                "delete-caches".into(),
                                "Delete…",
                                cx.listener(|view, _, window, cx| {
                                    view.confirm_delete(window, cx);
                                }),
                            )
                        } else {
                            button_box("delete-caches".into(), "Delete…")
                                .text_color(hsla(theme.text_muted))
                        })
                        .debug_selector(|| "delete-caches".into()),
                    ),
            )
    }
}

fn format_bytes(bytes: u64) -> String {
    let mut amount = bytes as f64;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if amount < 1000. || unit == "TB" {
            return if unit == "B" {
                format!("{bytes} B")
            } else {
                format!("{amount:.1} {unit}")
            };
        }
        amount /= 1000.;
    }
    unreachable!()
}

fn last_use(when: Option<SystemTime>) -> String {
    let Some(when) = when else {
        return "Last used unknown".into();
    };
    let days = SystemTime::now()
        .duration_since(when)
        .unwrap_or_default()
        .as_secs()
        / 86_400;
    format!(
        "Last used {days} day{} ago",
        if days == 1 { "" } else { "s" }
    )
}

fn deleted_summary(report: &CleanupReport) -> String {
    report
        .deleted
        .iter()
        .map(|(kind, size)| format!("{} ({})", kind.label(), format_bytes(*size)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn automatic_summary(report: &CleanupReport) -> String {
    let mut summary = deleted_summary(report);
    for error in &report.errors {
        summary.push_str("\nCould not delete ");
        summary.push_str(error);
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, num::NonZeroU32, time::Duration};

    #[gpui::test]
    fn automatic_cleanup_uses_the_days_changed_after_scanning(cx: &mut gpui::TestAppContext) {
        let path = std::env::temp_dir().join(format!("fief-cache-{}", uuid::Uuid::new_v4()));
        let target = path.join("project/target");
        let profile = target.join("debug");
        fs::create_dir_all(&profile).unwrap();
        let old = SystemTime::now() - Duration::from_secs(8 * 86_400);
        for (name, contents) in [
            (
                "CACHEDIR.TAG",
                "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n",
            ),
            (".rustc_info.json", "{}"),
            ("debug/.cargo-lock", ""),
            ("debug/.cargo-build-lock", ""),
            ("debug/artifact", "cache"),
        ] {
            let file = target.join(name);
            fs::write(&file, contents).unwrap();
            fs::File::open(file)
                .unwrap()
                .set_times(fs::FileTimes::new().set_accessed(old).set_modified(old))
                .unwrap();
        }
        for dir in [&profile, &target] {
            fs::File::open(dir).unwrap().set_modified(old).unwrap();
        }
        let path = path.canonicalize().unwrap();
        let mut settings = fief_model::settings::Settings::defaults(&path);
        settings.caches.automatic = true;
        let scan = CacheScan::new(
            CacheTools::new(path.clone(), vec![]),
            settings.caches.clone(),
            vec![path.join("project")],
        );
        let candidates = scan.scan(SystemTime::now(), |_| {});
        assert_eq!(candidates.len(), 1);
        let (send, receive) = async_channel::bounded(1);
        cx.update(|cx| {
            cx.set_global(SettingsGlobal::new(settings, None));
            crate::preferences::save_change(
                |settings| settings.caches.days = NonZeroU32::new(10).unwrap(),
                cx,
            )
            .unwrap();
            cx.spawn(async move |cx| {
                send.try_send(delete_candidates(cx, scan, candidates, true).await)
                    .unwrap()
            })
            .detach();
        });
        cx.run_until_parked();
        let report = receive.try_recv().unwrap();
        let retained = profile.join("artifact").is_file();
        fs::remove_dir_all(path).unwrap();
        assert!(retained);
        assert_eq!(report.skipped, 1);
        assert!(report.deleted.is_empty());
        assert!(report.errors.is_empty());
    }

    #[test]
    fn automatic_summary_includes_freed_bytes_and_partial_errors() {
        let mut report = CleanupReport::default();
        report.deleted.insert(CacheKind::GoBuild, 2000);
        report
            .errors
            .push("Go build cache — Permission denied".into());
        let summary = automatic_summary(&report);
        assert!(summary.contains("Go build cache (2.0 KB)"));
        assert!(summary.contains("Permission denied"));
    }
}
