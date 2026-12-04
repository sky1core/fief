use crate::{
    appearance::theme,
    preferences::{self, SettingsGlobal},
    settings::checkbox,
    text_field::{TextField, TextFieldEvent},
    theme::hsla,
    trash_cleanup,
    widgets::{action_button, button_box},
};
use fief_model::trash::{TrashPeriod, TrashSettings, TrashUnit};
use gpui::{
    App, AppContext, Context, Entity, FontWeight, InteractiveElement, IntoElement, ParentElement,
    Render, StatefulInteractiveElement, Styled, Subscription, Window, div, prelude::FluentBuilder,
    px,
};
use std::num::NonZeroU32;

pub(super) fn automatic_cache_checkbox<T: 'static>(
    cx: &Context<T>,
    finish: impl Fn(&mut T, Result<(), String>, &mut Context<T>) + 'static,
) -> impl IntoElement {
    checkbox(
        theme(cx),
        "automatic-cache-cleanup",
        "Clean old caches automatically once a day",
        cx.global::<SettingsGlobal>().0.caches.automatic,
        cx.listener(move |view, _, _, cx| {
            let result = preferences::save_change(|settings| settings.caches.automatic ^= true, cx);
            finish(view, result, cx);
        }),
    )
}

pub(super) struct TrashControls {
    count: Entity<TextField>,
    saved_period: TrashPeriod,
    unit: TrashUnit,
    error: Option<String>,
    _count_changes: Subscription,
    _settings_changes: Subscription,
}

impl TrashControls {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let saved_period = cx.global::<SettingsGlobal>().0.trash.period;
        let count = cx
            .new(|cx| TextField::new("Period", &saved_period.count.to_string(), None, window, cx));
        let count_changes = cx.subscribe(&count, |_, _, event, cx| {
            if matches!(event, TextFieldEvent::Changed) {
                cx.notify();
            }
        });
        let settings_changes = cx.observe_global::<SettingsGlobal>(|view, cx| {
            let period = cx.global::<SettingsGlobal>().0.trash.period;
            if view.saved_period != period {
                view.saved_period = period;
                view.unit = period.unit;
                if view.count.read(cx).text().parse::<NonZeroU32>() != Ok(period.count) {
                    view.count.update(cx, |field, cx| {
                        field.set_text(&period.count.to_string(), cx)
                    });
                }
                view.error = None;
            }
            cx.notify();
        });
        #[cfg(target_os = "macos")]
        cx.observe_global::<trash_cleanup::TrashCleanup>(|_, cx| cx.notify())
            .detach();
        Self {
            count,
            saved_period,
            unit: saved_period.unit,
            error: None,
            _count_changes: count_changes,
            _settings_changes: settings_changes,
        }
    }

    fn shown_period(&self, cx: &App) -> Option<TrashPeriod> {
        self.count
            .read(cx)
            .text()
            .parse::<NonZeroU32>()
            .ok()
            .map(|count| TrashPeriod {
                count,
                unit: self.unit,
            })
    }
}

impl Render for TrashControls {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        let settings = cx.global::<SettingsGlobal>().0.trash;
        let period = self.shown_period(cx);
        let changed_period = period.filter(|period| *period != settings.period);
        let apply = if let Some(period) = changed_period {
            action_button(
                theme,
                "apply-trash-period".into(),
                "Apply",
                cx.listener(move |view, _, _, cx| {
                    view.error =
                        preferences::save_change(|settings| settings.trash.period = period, cx)
                            .err();
                    cx.notify();
                }),
            )
        } else {
            button_box("apply-trash-period".into(), "Apply").text_color(hsla(theme.text_muted))
        };
        let controls = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(px(6.))
            .child(div().font_weight(FontWeight::SEMIBOLD).child("Trash"))
            .child(checkbox(
                theme,
                "automatic-trash-empty",
                "Empty Trash automatically",
                settings.automatic,
                cx.listener(|view, _, _, cx| {
                    let saved = cx.global::<SettingsGlobal>().0.trash;
                    let automatic = !saved.automatic;
                    let period = if automatic {
                        let Some(period) = view.shown_period(cx) else {
                            return;
                        };
                        period
                    } else {
                        saved.period
                    };
                    view.error = preferences::save_change(
                        |settings| settings.trash = TrashSettings { automatic, period },
                        cx,
                    )
                    .err();
                    cx.notify();
                }),
            ));
        #[cfg(target_os = "macos")]
        let controls = controls.child(
            div()
                .debug_selector(|| "trash-full-disk-access-note".into())
                .w_full()
                .min_w_0()
                .text_size(px(12.))
                .text_color(hsla(theme.text_muted))
                .child(
                    "Fief needs Full Disk Access to see when items were moved to the Trash. \
                     Full Disk Access also covers other protected data, such as Mail and Messages. \
                     To remove items after 30 days without it, turn on \
                     “Remove items from the Trash after 30 days” in Finder’s Advanced settings (press ⌘, in Finder).",
                ),
        );
        controls
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child("Period")
                    .child(
                        div()
                            .debug_selector(|| "trash-period-count".into())
                            .w(px(70.))
                            .child(self.count.clone()),
                    )
                    .children(
                        [
                            (TrashUnit::Hours, "Hours"),
                            (TrashUnit::Days, "Days"),
                            (TrashUnit::Weeks, "Weeks"),
                            (TrashUnit::Months, "Months"),
                            (TrashUnit::Years, "Years"),
                        ]
                        .map(|(unit, label)| {
                            let selected = unit == self.unit;
                            div()
                                .id(label)
                                .debug_selector(|| format!("trash-period-{label}"))
                                .px_2()
                                .py_1()
                                .rounded(px(6.))
                                .border_1()
                                .border_color(hsla(if selected {
                                    theme.accent
                                } else {
                                    theme.border_strong
                                }))
                                .when(selected, |option| option.bg(hsla(theme.accent)))
                                .text_color(hsla(if selected { theme.on_accent } else { theme.text }))
                                .child(label)
                                .when(!selected, |option| {
                                    option
                                        .cursor_pointer()
                                        .hover(|style| style.bg(hsla(theme.raised)))
                                        .on_click(cx.listener(move |view, _, _, cx| {
                                            view.unit = unit;
                                            cx.notify();
                                        }))
                                })
                        }),
                    )
                    .child(apply.debug_selector(|| "apply-trash-period".into())),
            )
            .children(
                [period.is_none().then_some("Enter a whole number of at least 1."), self.error.as_deref()]
                .into_iter()
                .flatten()
                .map(|message| {
                    div().text_size(px(12.)).text_color(hsla(theme.error)).child(message.to_owned())
                }),
            )
            .when(settings.automatic, |controls| {
                #[cfg(target_os = "macos")]
                let controls = controls.when(trash_cleanup::full_disk_access_denied(cx), |controls| {
                    controls.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .debug_selector(|| "trash-full-disk-access-denied".into())
                                    .flex_basis(px(220.))
                                    .flex_grow(1.)
                                    .min_w_0()
                                    .text_size(px(12.))
                                    .text_color(hsla(theme.error))
                                    .child("Fief cannot read the Trash. Turn on Fief in System Settings > Privacy & Security > Full Disk Access. If Fief is not in the list, add it with the + button."),
                            )
                            .child(
                                action_button(
                                    theme,
                                    "open-full-disk-access-settings".into(),
                                    "Open Full Disk Access Settings",
                                    |_, _, cx| trash_cleanup::open_full_disk_access_settings(cx),
                                )
                                .debug_selector(|| "open-full-disk-access-settings".into()),
                            ),
                    )
                });
                controls
                    .when_some(trash_cleanup::failure_message(cx), |controls, message| {
                        controls.child(div()
                            .debug_selector(|| "trash-cleanup-failure".into())
                            .text_size(px(12.))
                            .text_color(hsla(theme.error))
                            .child(message))
                    })
            })
    }
}
