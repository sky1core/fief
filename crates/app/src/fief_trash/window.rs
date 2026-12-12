use super::{ManualAction, TrashApp, TrashState, disk_name};
use crate::{
    actions::CloseWindow,
    appearance::{GlobalAppearance, theme},
    cleanup_controls::{PeriodControls, PeriodSetting},
    developer_caches::format_bytes,
    preferences::{self, SettingsGlobal},
    settings::checkbox,
    text_field::{TextField, TextFieldEvent},
    theme::hsla,
    widgets::{action_button, disabled_button},
};
use fief_external::fief_trash::TrashEntry;
use fief_model::fief_trash::FiefTrashSettings;
use fief_model::labels::trash_put_time_label;
use gpui::{
    App, AppContext, Bounds, Context, Entity, FocusHandle, InteractiveElement, IntoElement,
    ParentElement, PromptLevel, Render, StatefulInteractiveElement, Styled, TitlebarOptions,
    Window, WindowBounds, WindowOptions, div, px, size,
};
use std::collections::HashSet;

pub(super) fn open(cx: &mut App) {
    let Some(app) = cx.try_global::<TrashApp>() else {
        return;
    };
    if app.opening {
        return;
    }
    if let Some(handle) = app.window
        && cx.windows().contains(&handle.into())
    {
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, _| window.activate_window());
        });
        return;
    }
    let state = app.state.clone();
    state.read(cx).cancel_automatic();
    cx.global_mut::<TrashApp>().opening = true;
    let bounds = Bounds::centered(None, size(px(760.), px(540.)), cx);
    let opened = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(430.), px(340.))),
            titlebar: Some(TitlebarOptions {
                title: Some("Fief Trash".into()),
                ..Default::default()
            }),
            is_minimizable: false,
            ..Default::default()
        },
        |window, cx| cx.new(|cx| TrashView::new(state, window, cx)),
    );
    cx.spawn(async move |cx| {
        let opened = opened.await;
        cx.update(|cx| {
            let app = cx.global_mut::<TrashApp>();
            app.opening = false;
            match opened {
                Ok(handle) => {
                    app.window = Some(handle);
                    super::refresh(cx);
                }
                Err(error) => eprintln!("Fief: could not open the Fief Trash window: {error}"),
            }
        });
    })
    .detach();
}

pub(super) struct TrashView {
    focus: FocusHandle,
    state: Entity<TrashState>,
    selected: HashSet<String>,
    confirming: bool,
    period: Entity<PeriodControls>,
    cap: Entity<TextField>,
    floor: Entity<TextField>,
    settings_error: Option<String>,
}

#[derive(Clone, Copy)]
enum Condition {
    Age,
    Cap,
    Floor,
}

impl Condition {
    fn label(self) -> &'static str {
        match self {
            Self::Age => "Delete items after a period",
            Self::Cap => "Limit trash size per disk",
            Self::Floor => "Keep free space per disk",
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::Age => "fief-trash-age",
            Self::Cap => "fief-trash-cap",
            Self::Floor => "fief-trash-floor",
        }
    }

    fn enabled(self, settings: &mut FiefTrashSettings) -> &mut bool {
        match self {
            Self::Age => &mut settings.age_enabled,
            Self::Cap => &mut settings.cap_enabled,
            Self::Floor => &mut settings.floor_enabled,
        }
    }
}

impl TrashView {
    fn new(state: Entity<TrashState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let settings = cx.global::<SettingsGlobal>().0.fief_trash;
        let cap = cx.new(|cx| {
            TextField::new(
                "Limit trash size per disk",
                &settings.cap_gb.to_string(),
                None,
                window,
                cx,
            )
        });
        let floor = cx.new(|cx| {
            TextField::new(
                "Keep free space per disk",
                &settings.floor_gb.to_string(),
                None,
                window,
                cx,
            )
        });
        for (field, condition) in [(&cap, Condition::Cap), (&floor, Condition::Floor)] {
            cx.subscribe(field, move |view, field, event, cx| {
                if matches!(event, TextFieldEvent::Changed) {
                    view.save_size(field.read(cx).text().parse::<u32>(), condition, cx);
                }
            })
            .detach();
        }
        cx.observe(&state, |view, state, cx| {
            let state = state.read(cx);
            view.selected.retain(|id| {
                state.disks.values().any(|disk| {
                    disk.snapshot
                        .visible_entries()
                        .iter()
                        .any(|item| item.entry.id() == id)
                })
            });
            cx.notify();
        })
        .detach();
        cx.observe_global::<SettingsGlobal>(|_, cx| cx.notify())
            .detach();
        cx.observe_global::<GlobalAppearance>(|_, cx| cx.notify())
            .detach();
        Self {
            focus,
            state,
            selected: HashSet::new(),
            confirming: false,
            period: cx.new(|cx| PeriodControls::new(PeriodSetting::FiefTrash, window, cx)),
            cap,
            floor,
            settings_error: None,
        }
    }

    fn save_size(
        &mut self,
        size: Result<u32, std::num::ParseIntError>,
        condition: Condition,
        cx: &mut Context<Self>,
    ) {
        self.settings_error = match size {
            Ok(gb) => {
                let stored = cx.global::<SettingsGlobal>().0.fief_trash;
                let value = match condition {
                    Condition::Cap => stored.cap_gb,
                    Condition::Floor => stored.floor_gb,
                    Condition::Age => unreachable!(),
                };
                if gb == value {
                    None
                } else {
                    preferences::save_change(
                        |settings| match condition {
                            Condition::Cap => settings.fief_trash.cap_gb = gb,
                            Condition::Floor => settings.fief_trash.floor_gb = gb,
                            Condition::Age => unreachable!(),
                        },
                        cx,
                    )
                    .err()
                }
            }
            Err(_) => Some(format!(
                "{} requires a whole number of GB.",
                condition.label()
            )),
        };
        cx.notify();
    }

    fn entries(&self, all: bool, cx: &App) -> Vec<TrashEntry> {
        self.state
            .read(cx)
            .disks
            .values()
            .flat_map(|disk| disk.snapshot.visible_entries())
            .filter(|item| all || self.selected.contains(item.entry.id()))
            .map(|item| item.entry.clone())
            .collect()
    }

    fn restore(&mut self, cx: &mut Context<Self>) {
        let entries = self.entries(false, cx);
        self.state.update(cx, |state, cx| {
            state.submit(entries, ManualAction::Restore, cx)
        });
    }

    fn confirm_delete(&mut self, all: bool, window: &mut Window, cx: &mut Context<Self>) {
        let entries = self.entries(all, cx);
        if entries.is_empty() {
            return;
        }
        let count = entries.len();
        let title = if all {
            "Empty Fief Trash?".to_owned()
        } else {
            format!(
                "Delete {count} selected item{}?",
                if count == 1 { "" } else { "s" }
            )
        };
        self.confirming = true;
        let answer = window.prompt(
            PromptLevel::Warning,
            &title,
            Some("These items will be permanently deleted."),
            &["Delete", "Cancel"],
            cx,
        );
        cx.spawn(async move |view, cx| {
            let confirmed = answer.await == Ok(0);
            let _ = view.update(cx, |view, cx| {
                view.confirming = false;
                if confirmed {
                    view.state.update(cx, |state, cx| {
                        state.submit(entries, ManualAction::Delete, cx)
                    });
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn condition(
        &self,
        condition: Condition,
        mut settings: FiefTrashSettings,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        checkbox(
            theme(cx),
            condition.id(),
            condition.label(),
            *condition.enabled(&mut settings),
            cx.listener(move |view, _, _, cx| {
                view.settings_error = preferences::save_change(
                    |settings| *condition.enabled(&mut settings.fief_trash) ^= true,
                    cx,
                )
                .err();
                cx.notify();
            }),
        )
    }
}

impl Render for TrashView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        let state = self.state.read(cx);
        let settings = cx.global::<SettingsGlobal>().0.fief_trash;
        let working = state.working();
        let mut rows: Vec<_> = state
            .disks
            .values()
            .flat_map(|disk| disk.snapshot.visible_entries())
            .collect();
        rows.sort_unstable_by(|a, b| a.entry.id().cmp(b.entry.id()));
        let mut problems: Vec<_> = state
            .disks
            .values()
            .flat_map(|disk| {
                disk.snapshot
                    .errors
                    .iter()
                    .chain(&disk.snapshot.manual_errors)
                    .chain(
                        disk.snapshot
                            .automatic_errors
                            .iter()
                            .map(|(_, reason)| reason),
                    )
            })
            .chain(state.registry_error.as_ref())
            .collect();
        problems.sort_unstable();
        let selection_ready = !self.confirming
            && !self.selected.is_empty()
            && rows
                .iter()
                .filter(|item| self.selected.contains(item.entry.id()))
                .all(|item| !state.disks[item.entry.store()].working());
        let size_field = |id: &'static str, field: Entity<TextField>| {
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(div().debug_selector(|| id.into()).w(px(72.)).child(field))
                .child("GB")
        };
        div()
            .id("fief-trash")
            .debug_selector(|| "fief-trash-window".into())
            .key_context("FiefTrash")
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
                    .id("fief-trash-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .pb_3()
                            .child(self.condition(Condition::Age, settings, cx))
                            .child(self.period.clone())
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(self.condition(Condition::Cap, settings, cx))
                                    .child(size_field("fief-trash-cap-gb", self.cap.clone())),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(self.condition(Condition::Floor, settings, cx))
                                    .child(size_field("fief-trash-floor-gb", self.floor.clone())),
                            )
                            .children(self.settings_error.iter().map(|error| {
                                div().text_color(hsla(theme.error)).child(error.clone())
                            })),
                    )
                    .children(problems.into_iter().map(|error| {
                        div()
                            .text_color(hsla(theme.error))
                            .pb_2()
                            .child(error.clone())
                    }))
                    .children(rows.is_empty().then(|| {
                        div().py_3().child(
                            if state.reading_registry || state.disks.values().any(|disk| disk.busy)
                            {
                                "Checking trash…"
                            } else {
                                "Fief Trash is empty."
                            },
                        )
                    }))
                    .children(rows.iter().enumerate().map(|(index, item)| {
                        let entry = &item.entry;
                        let id = entry.id().to_owned();
                        let checked = self.selected.contains(&id);
                        let time = trash_put_time_label(entry.put_at())
                            .unwrap_or_else(|| "Time unavailable".to_owned());
                        div()
                            .border_b_1()
                            .border_color(hsla(theme.border_strong))
                            .py_2()
                            .child(
                                div()
                                    .flex()
                                    .items_start()
                                    .gap_2()
                                    .child(checkbox(
                                        theme,
                                        format!("fief-trash-select-{index}"),
                                        "",
                                        checked,
                                        cx.listener(move |view, _, _, cx| {
                                            if !view.selected.remove(&id) {
                                                view.selected.insert(id.clone());
                                            }
                                            cx.notify();
                                        }),
                                    ))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .child(entry.original().display().to_string())
                                            .child(
                                                div()
                                                    .text_color(hsla(theme.text_muted))
                                                    .text_size(px(12.))
                                                    .child(format!(
                                                        "{time} · {}",
                                                        disk_name(entry.store())
                                                    )),
                                            ),
                                    )
                                    .child(div().flex_shrink_0().child(
                                        item.size.map_or_else(
                                            || "Size unavailable".into(),
                                            format_bytes,
                                        ),
                                    )),
                            )
                            .children(item.size_error.iter().map(|error| {
                                div()
                                    .text_color(hsla(theme.error))
                                    .pl_6()
                                    .child(error.clone())
                            }))
                    })),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_2()
                    .child(button(
                        theme,
                        "fief-trash-restore",
                        "Restore Selected",
                        selection_ready,
                        cx.listener(|view, _, _, cx| view.restore(cx)),
                    ))
                    .child(button(
                        theme,
                        "fief-trash-delete",
                        "Delete Selected…",
                        selection_ready,
                        cx.listener(|view, _, window, cx| view.confirm_delete(false, window, cx)),
                    ))
                    .child(button(
                        theme,
                        "fief-trash-empty",
                        "Empty All…",
                        !working && !self.confirming && !rows.is_empty(),
                        cx.listener(|view, _, window, cx| view.confirm_delete(true, window, cx)),
                    ))
                    .children(working.then_some("Working…")),
            )
    }
}

fn button(
    theme: &fief_core::theme::Theme,
    id: &'static str,
    label: &'static str,
    active: bool,
    click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    (if active {
        action_button(theme, id.into(), label, click)
    } else {
        disabled_button(theme, id.into(), label)
    })
    .debug_selector(|| id.into())
}
