use crate::{platform, preferences::SettingsGlobal};
use fief_core::theme::{Appearance, Theme};
use fief_model::settings::AppearanceSetting;
use gpui::{App, Global};

#[derive(PartialEq)]
pub(super) struct GlobalAppearance(pub(super) Appearance);

impl Global for GlobalAppearance {}

pub(super) fn theme(cx: &App) -> &'static Theme {
    cx.global::<SettingsGlobal>()
        .0
        .accent
        .palette()
        .theme(cx.global::<GlobalAppearance>().0)
}

pub(super) fn apply(cx: &mut App) {
    #[cfg(target_os = "macos")]
    platform::get(cx).apply_appearance(match cx.global::<SettingsGlobal>().0.appearance {
        AppearanceSetting::System => None,
        AppearanceSetting::Light => Some(Appearance::Light),
        AppearanceSetting::Dark => Some(Appearance::Dark),
    });
    refresh(cx);
}

pub(super) fn refresh(cx: &mut App) {
    let appearance = GlobalAppearance(match cx.global::<SettingsGlobal>().0.appearance {
        AppearanceSetting::System => platform::get(cx).system_appearance(cx),
        AppearanceSetting::Light => Appearance::Light,
        AppearanceSetting::Dark => Appearance::Dark,
    });
    if cx.try_global::<GlobalAppearance>() != Some(&appearance) {
        cx.set_global(appearance);
        cx.refresh_windows();
    }
}
