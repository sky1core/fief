use crate::{
    appearance::theme,
    preferences::{self, SettingsGlobal},
    settings::checkbox,
    text_field::{TextField, TextFieldEvent},
    theme::hsla,
    trash_cleanup,
    widgets::action_button,
};
use fief_model::{
    cleanup_period::{CleanupPeriod, PeriodUnit},
    settings::Settings,
    trash::TrashSettings,
};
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

#[derive(Clone, Copy)]
pub(super) enum PeriodSetting {
    Cache,
    Trash,
    #[cfg(target_os = "macos")]
    FiefTrash,
}

impl PeriodSetting {
    fn read(self, settings: &Settings) -> CleanupPeriod {
        match self {
            Self::Cache => settings.caches.period,
            Self::Trash => settings.trash.period,
            #[cfg(target_os = "macos")]
            Self::FiefTrash => settings.fief_trash.period,
        }
    }

    fn write(self, settings: &mut Settings, period: CleanupPeriod) {
        match self {
            Self::Cache => settings.caches.period = period,
            Self::Trash => settings.trash.period = period,
            #[cfg(target_os = "macos")]
            Self::FiefTrash => settings.fief_trash.period = period,
        }
    }

    fn presentation(self) -> (&'static str, &'static str) {
        match self {
            Self::Cache => ("cache", "Period of inactivity"),
            Self::Trash => ("trash", "Period"),
            #[cfg(target_os = "macos")]
            Self::FiefTrash => ("fief-trash", "Period"),
        }
    }
}

pub(super) struct PeriodControls {
    setting: PeriodSetting,
    count: Entity<TextField>,
    saved_period: CleanupPeriod,
    unit: PeriodUnit,
    error: Option<String>,
    _count_changes: Subscription,
    _settings_changes: Subscription,
}

impl PeriodControls {
    pub(super) fn new(setting: PeriodSetting, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let saved_period = setting.read(&cx.global::<SettingsGlobal>().0);
        let count = cx.new(|cx| {
            TextField::new(
                setting.presentation().1,
                &saved_period.count.to_string(),
                None,
                window,
                cx,
            )
        });
        let count_changes = cx.subscribe(&count, |view, _, event, cx| {
            if matches!(event, TextFieldEvent::Changed) {
                view.save_period(cx);
            }
        });
        let settings_changes = cx.observe_global::<SettingsGlobal>(|view, cx| {
            let period = view.setting.read(&cx.global::<SettingsGlobal>().0);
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
        Self {
            setting,
            count,
            saved_period,
            unit: saved_period.unit,
            error: None,
            _count_changes: count_changes,
            _settings_changes: settings_changes,
        }
    }

    fn save_period(&mut self, cx: &mut Context<Self>) {
        if let Some(period) = self.shown_period(cx)
            && period != self.setting.read(&cx.global::<SettingsGlobal>().0)
        {
            self.error =
                preferences::save_change(|settings| self.setting.write(settings, period), cx).err();
        }
        cx.notify();
    }

    fn shown_period(&self, cx: &App) -> Option<CleanupPeriod> {
        self.count
            .read(cx)
            .text()
            .parse::<NonZeroU32>()
            .ok()
            .map(|count| CleanupPeriod {
                count,
                unit: self.unit,
            })
    }
}

impl Render for PeriodControls {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        let period = self.shown_period(cx);
        let (id, label) = self.setting.presentation();
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(label)
                    .child(
                        div()
                            .debug_selector(|| format!("{id}-period-count"))
                            .w(px(70.))
                            .child(self.count.clone()),
                    )
                    .children(
                        [
                            (PeriodUnit::Hours, "Hours"),
                            (PeriodUnit::Days, "Days"),
                            (PeriodUnit::Weeks, "Weeks"),
                            (PeriodUnit::Months, "Months"),
                            (PeriodUnit::Years, "Years"),
                        ]
                        .map(|(unit, label)| {
                            let selected = unit == self.unit;
                            div()
                                .id(format!("{id}-period-{label}"))
                                .debug_selector(|| format!("{id}-period-{label}"))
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
                                .text_color(hsla(if selected {
                                    theme.on_accent
                                } else {
                                    theme.text
                                }))
                                .child(label)
                                .when(!selected, |option| {
                                    option
                                        .cursor_pointer()
                                        .hover(|style| style.bg(hsla(theme.raised)))
                                        .on_click(cx.listener(move |view, _, _, cx| {
                                            view.unit = unit;
                                            view.save_period(cx);
                                        }))
                                })
                        }),
                    ),
            )
            .children(
                [
                    period
                        .is_none()
                        .then_some("Enter a whole number of at least 1."),
                    self.error.as_deref(),
                ]
                .into_iter()
                .flatten()
                .map(|message| {
                    div()
                        .text_size(px(12.))
                        .text_color(hsla(theme.error))
                        .child(message.to_owned())
                }),
            )
    }
}

pub(super) struct TrashControls {
    period: Entity<PeriodControls>,
    error: Option<String>,
}

impl TrashControls {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        cx.observe_global::<SettingsGlobal>(|_, cx| cx.notify())
            .detach();
        #[cfg(target_os = "macos")]
        cx.observe_global::<trash_cleanup::TrashCleanup>(|_, cx| cx.notify())
            .detach();
        trash_cleanup::controls_opened(cx);
        cx.on_release(|_, cx| trash_cleanup::controls_closed(cx))
            .detach();
        Self {
            period: cx.new(|cx| PeriodControls::new(PeriodSetting::Trash, window, cx)),
            error: None,
        }
    }
}

impl Render for TrashControls {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        let settings = cx.global::<SettingsGlobal>().0.trash;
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
                        let Some(period) = view.period.read(cx).shown_period(cx) else {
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
            .child(self.period.clone())
            .children(self.error.as_ref().map(|error| {
                div().text_size(px(12.)).text_color(hsla(theme.error)).child(error.clone())
            }))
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
