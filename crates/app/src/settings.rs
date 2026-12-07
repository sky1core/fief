use super::{
    actions::CloseWindow,
    appearance::{self, GlobalAppearance, theme},
    icons::{Icon, icon},
    text_field::{TextField, TextFieldEvent},
    widgets::{action_button, home_dir, tooltip},
};
use crate::theme::hsla;
use crate::{
    cleanup_controls::{TrashControls, automatic_cache_checkbox},
    preferences::{self, SettingsGlobal},
};
use fief_core::{
    protocol::{self, RefreshRate},
    theme::Theme,
};
use fief_model::{
    labels::tilde_path,
    settings::{AccentSetting, AppearanceSetting, Settings},
    stored::Loaded,
    workspace::ICON_BUTTON_SIZE,
};
use gpui::prelude::FluentBuilder;
use gpui::{
    App, AppContext, Bounds, ClickEvent, Context, Entity, FocusHandle, Focusable, FontWeight,
    Global, InteractiveElement, IntoElement, ParentElement, PathPromptOptions, Render,
    ScrollStrategy, SharedString, StatefulInteractiveElement, Styled, Subscription, TextSystem,
    TitlebarOptions, UniformListScrollHandle, Window, WindowBounds, WindowHandle, WindowOptions,
    div, font, px, size, uniform_list,
};
use std::{
    num::NonZeroU32,
    path::{Path, PathBuf},
};

pub(crate) fn terminal_font_family<'a>(settings: &'a Settings, text: &TextSystem) -> &'a str {
    settings.font_family(font_is_resolved(&settings.stored_font_family, text))
}

pub(crate) fn load(path: PathBuf, home: &Path, cx: &App) -> (SettingsGlobal, Option<String>) {
    load_from_path(path, home, cx.text_system())
}

fn load_from_path(
    path: PathBuf,
    home: &Path,
    text: &TextSystem,
) -> (SettingsGlobal, Option<String>) {
    match Settings::load(&path) {
        Ok(Loaded::Saved(settings)) => {
            let terminal_font_family = terminal_font_family(&settings, text);
            let notice = (terminal_font_family != settings.stored_font_family).then(|| {
                format!(
                    "The font \"{}\" is not installed. Using {terminal_font_family}.",
                    settings.stored_font_family
                )
            });
            (SettingsGlobal::new(settings, Some(path)), notice)
        }
        Ok(Loaded::Missing) => (
            SettingsGlobal::new(Settings::defaults(home), Some(path)),
            None,
        ),
        Ok(Loaded::Invalid { reason, moved_to }) => (
            SettingsGlobal::new(Settings::defaults(home), Some(path)),
            Some(format!(
                "The settings could not be read ({reason}). They were moved to {} and the \
                 defaults are used.",
                moved_to.display()
            )),
        ),
        Err(error) => (
            SettingsGlobal::new(Settings::defaults(home), None),
            Some(format!(
                "The settings at {} could not be read: {error}. The defaults are used. \
                 Changes will not be saved during this run.",
                path.display()
            )),
        ),
    }
}

fn font_is_resolved(family: &str, text: &TextSystem) -> bool {
    let id = text.resolve_font(&font(family.to_owned()));
    text.get_font_for_id(id)
        .is_some_and(|font| font.family.as_ref() == family)
}

#[cfg(target_os = "macos")]
fn fixed_pitch_families(cx: &App) -> Vec<SharedString> {
    crate::platform::get(cx)
        .fixed_pitch_families()
        .into_iter()
        .filter(|family| font_is_resolved(family, cx.text_system()))
        .map(SharedString::from)
        .collect()
}

struct SettingsWindow(Option<WindowHandle<SettingsView>>);

impl Global for SettingsWindow {}

pub(crate) fn open(cx: &mut App) {
    if let Some(SettingsWindow(None)) = cx.try_global::<SettingsWindow>() {
        return;
    }
    if let Some(handle) = cx
        .try_global::<SettingsWindow>()
        .and_then(|window| window.0)
        && cx.windows().contains(&handle.into())
    {
        cx.defer(move |cx| {
            if let Err(error) = handle.update(cx, |_, window, _| window.activate_window()) {
                eprintln!("Fief: could not activate the settings window: {error}");
            }
        });
        return;
    }
    let bounds = Bounds::centered(None, size(px(560.0), px(700.0)), cx);
    cx.set_global(SettingsWindow(None));
    let opened = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("Settings".into()),
                ..Default::default()
            }),
            is_resizable: true,
            is_minimizable: false,
            ..Default::default()
        },
        |window, cx| {
            let view = cx.new(|cx| SettingsView::new(window, cx));
            window.focus(&view.focus_handle(cx), cx);
            view
        },
    );
    cx.spawn(async move |cx| {
        let opened = opened.await;
        cx.update(|cx| match opened {
            Ok(handle) => {
                cx.set_global(SettingsWindow(Some(handle)));
                crate::trash_cleanup::check_now(cx);
            }
            Err(error) => {
                cx.remove_global::<SettingsWindow>();
                eprintln!("Fief: could not open the settings window: {error}");
            }
        });
    })
    .detach();
}

struct SettingsView {
    focus: FocusHandle,
    font_families: Vec<SharedString>,
    font_scroll: UniformListScrollHandle,
    scrollback: Entity<TextField>,
    invalid_scrollback: bool,
    cache_days: Entity<TextField>,
    trash: Entity<TrashControls>,
    invalid_cache_days: bool,
    _cache_days_subscription: Subscription,
    error: Option<String>,
    _scrollback_subscription: Subscription,
}

impl Focusable for SettingsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl SettingsView {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        #[cfg(target_os = "macos")]
        let font_families = fixed_pitch_families(cx);
        #[cfg(not(target_os = "macos"))]
        let font_families: Vec<SharedString> = Vec::new();
        let settings = &cx.global::<SettingsGlobal>().0;
        let font_scroll = UniformListScrollHandle::new();
        if let Some(index) = font_families
            .iter()
            .position(|family| family.as_ref() == settings.stored_font_family.as_str())
        {
            font_scroll.scroll_to_item(index, ScrollStrategy::Nearest);
        }
        let lines = settings.scrollback_lines.to_string();
        let days = settings.caches.days.to_string();
        let scrollback = cx.new(|cx| TextField::new("Scrollback lines", &lines, None, window, cx));
        let subscription = cx.subscribe(&scrollback, |view, field, event, cx| {
            if matches!(event, TextFieldEvent::Changed) {
                view.change_scrollback(&field, cx);
            }
        });
        let cache_days = cx.new(|cx| TextField::new("Days of inactivity", &days, None, window, cx));
        let cache_days_subscription = cx.subscribe(&cache_days, |view, field, event, cx| {
            if matches!(event, TextFieldEvent::Changed) {
                view.change_cache_days(&field, cx);
            }
        });
        cx.observe_global::<SettingsGlobal>(|_, cx| cx.notify())
            .detach();
        cx.observe_global::<appearance::GlobalAppearance>(|_, cx| cx.notify())
            .detach();
        Self {
            focus: cx.focus_handle(),
            font_families,
            font_scroll,
            scrollback,
            invalid_scrollback: false,
            cache_days,
            trash: cx.new(|cx| TrashControls::new(window, cx)),
            invalid_cache_days: false,
            _cache_days_subscription: cache_days_subscription,
            error: None,
            _scrollback_subscription: subscription,
        }
    }

    fn choose_folder(
        window: &mut Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Settings, PathBuf) + 'static,
    ) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let chosen = match paths.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next().map(Ok),
                Ok(Ok(None)) | Err(_) => None,
                Ok(Err(error)) => Some(Err(error.to_string())),
            };
            let Some(chosen) = chosen else { return };
            let _ = this.update(cx, |view, cx| match chosen {
                Ok(folder) => view.save_change(|settings| change(settings, folder), cx),
                Err(error) => {
                    view.error = Some(format!("Could not choose a folder: {error}"));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn save_change(&mut self, change: impl FnOnce(&mut Settings), cx: &mut Context<Self>) {
        self.error = preferences::save_change(change, cx).err();
        cx.notify();
    }

    fn change_scrollback(&mut self, field: &Entity<TextField>, cx: &mut Context<Self>) {
        if let Ok(lines) = field.read(cx).text().parse::<u32>()
            && lines <= protocol::MAX_SCROLLBACK_LINES
        {
            self.invalid_scrollback = false;
            self.save_change(|settings| settings.scrollback_lines = lines, cx);
        } else {
            self.invalid_scrollback = true;
            cx.notify();
        }
    }

    fn change_cache_days(&mut self, field: &Entity<TextField>, cx: &mut Context<Self>) {
        if let Ok(days) = field.read(cx).text().parse::<NonZeroU32>() {
            self.invalid_cache_days = false;
            self.save_change(|settings| settings.caches.days = days, cx);
        } else {
            self.invalid_cache_days = true;
            cx.notify();
        }
    }

    fn cache_settings(&self, cx: &Context<Self>) -> impl IntoElement {
        let settings = &cx.global::<SettingsGlobal>().0.caches;
        let theme = theme(cx);
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child("Days of inactivity")
                    .child(div().w(px(104.)).child(self.cache_days.clone())),
            )
            .children(self.invalid_cache_days.then(|| {
                div()
                    .text_size(px(12.))
                    .text_color(hsla(theme.error))
                    .child("Enter a whole number of at least 1.")
            }))
            .child(automatic_cache_checkbox(cx, |view, result, cx| {
                view.error = result.err();
                cx.notify();
            }))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(hsla(theme.text_muted))
                    .child(
                        "Fief searches your home folder, recent folders and additional folders for Rust caches.",
                    ),
            )
            .children(
                settings
                    .search_folders
                    .iter()
                    .enumerate()
                    .map(|(index, folder)| {
                        let folder = folder.clone();
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(tilde_path(&folder, home_dir(cx))),
                            )
                            .child(action_button(
                                theme,
                                format!("remove-cache-folder-{index}"),
                                "Remove",
                                cx.listener(move |view, _, _, cx| {
                                    view.save_change(
                                        |settings| {
                                            settings
                                                .caches
                                                .search_folders
                                                .retain(|path| path != &folder)
                                        },
                                        cx,
                                    );
                                }),
                            ))
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(action_button(
                        theme,
                        "add-cache-folder".into(),
                        "Add search folder…",
                        cx.listener(|_, _, window, cx| {
                            Self::choose_folder(window, cx, |settings, folder| {
                                if !settings.caches.search_folders.contains(&folder) {
                                    settings.caches.search_folders.push(folder);
                                }
                            })
                        }),
                    ))
                    .child(action_button(
                        theme,
                        "review-caches".into(),
                        "Review caches…",
                        |_, _, cx| crate::developer_caches::open(cx),
                    )),
            )
    }

    fn appearance_choices(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        let current = cx.global::<SettingsGlobal>().0.appearance;
        div().flex().gap_2().children(
            [
                (AppearanceSetting::System, "System"),
                (AppearanceSetting::Light, "Light"),
                (AppearanceSetting::Dark, "Dark"),
            ]
            .map(|(appearance, label)| {
                let selected = appearance == current;
                div()
                    .id(label)
                    .px_3()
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
                                view.save_change(|settings| settings.appearance = appearance, cx);
                            }))
                    })
            }),
        )
    }

    fn refresh_rate_choices(
        &self,
        id_prefix: &str,
        current: RefreshRate,
        set: impl Fn(&mut Settings, RefreshRate) + Copy + 'static,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = theme(cx);
        div()
            .flex()
            .flex_wrap()
            .gap_2()
            .children(RefreshRate::ALL.map(|rate| {
                let hz = u32::from(rate);
                let id = format!("{id_prefix}-{hz}");
                let label = format!("{hz} Hz");
                let selected = rate == current;
                crate::widgets::button_box(id.clone(), label)
                    .debug_selector(|| id)
                    .border_1()
                    .border_color(hsla(if selected {
                        theme.accent
                    } else {
                        theme.border_strong
                    }))
                    .when(selected, |option| {
                        option
                            .bg(hsla(theme.accent))
                            .text_color(hsla(theme.on_accent))
                    })
                    .when(!selected, |option| {
                        option
                            .cursor_pointer()
                            .hover(|style| style.bg(hsla(theme.raised)))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.save_change(|settings| set(settings, rate), cx);
                            }))
                    })
            }))
    }

    fn accent_choices(&self, cx: &Context<Self>) -> impl IntoElement {
        let appearance = cx.global::<GlobalAppearance>().0;
        let current = cx.global::<SettingsGlobal>().0.accent;
        div().flex().flex_wrap().gap_2().children(
            [
                (AccentSetting::Blue, "Blue"),
                (AccentSetting::Purple, "Purple"),
                (AccentSetting::Pink, "Pink"),
                (AccentSetting::Red, "Red"),
                (AccentSetting::Orange, "Orange"),
                (AccentSetting::Yellow, "Yellow"),
                (AccentSetting::Green, "Green"),
                (AccentSetting::Graphite, "Graphite"),
            ]
            .map(|(accent, name)| {
                let colors = accent.palette().theme(appearance);
                div()
                    .id(name)
                    .size(px(ICON_BUTTON_SIZE))
                    .flex_shrink_0()
                    .rounded_full()
                    .bg(hsla(colors.accent))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .tooltip(tooltip(name))
                    .when(accent == current, |swatch| {
                        swatch.child(icon(Icon::Check, px(14.), colors.on_accent))
                    })
                    .on_click(cx.listener(move |view, _, _, cx| {
                        if cx.global::<SettingsGlobal>().0.accent != accent {
                            view.save_change(|settings| settings.accent = accent, cx);
                        }
                    }))
            }),
        )
    }

    fn font_list(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        uniform_list(
            "font-families",
            self.font_families.len(),
            cx.processor(|view, range: std::ops::Range<usize>, _, cx| {
                let theme = appearance::theme(cx);
                let current = &cx.global::<SettingsGlobal>().0.stored_font_family;
                range
                    .map(|index| {
                        let family = view.font_families[index].clone();
                        let selected = family.as_ref() == current.as_str();
                        div()
                            .id(index)
                            .w_full()
                            .h(px(24.0))
                            .px_2()
                            .flex()
                            .items_center()
                            .cursor_pointer()
                            .when(selected, |row| {
                                row.bg(hsla(theme.accent)).text_color(hsla(theme.on_accent))
                            })
                            .when(!selected, |row| {
                                row.hover(|style| style.bg(hsla(theme.raised)))
                            })
                            .child(family.clone())
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.save_change(
                                    |settings| settings.stored_font_family = family.to_string(),
                                    cx,
                                );
                            }))
                    })
                    .collect()
            }),
        )
        .track_scroll(&self.font_scroll)
        .h(px(170.0))
        .border_1()
        .border_color(hsla(theme.border_strong))
        .rounded(px(6.))
        .bg(hsla(theme.terminal_background))
    }
}

pub(super) fn checkbox(
    theme: &Theme,
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    checked: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let id = id.into();
    div()
        .debug_selector(|| id.to_string())
        .id(id)
        .flex()
        .min_h(px(26.))
        .items_center()
        .gap_2()
        .cursor_pointer()
        .child(
            div()
                .size(px(16.0))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(4.))
                .border_1()
                .border_color(hsla(if checked {
                    theme.accent
                } else {
                    theme.border_strong
                }))
                .when(checked, |box_| {
                    box_.bg(hsla(theme.accent))
                        .child(icon(Icon::Check, px(12.), theme.on_accent))
                }),
        )
        .child(label)
        .on_click(on_click)
}

impl Render for SettingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        let settings = &cx.global::<SettingsGlobal>().0;
        let start_folder = tilde_path(&settings.start_folder, home_dir(cx));
        let section = |label| {
            div()
                .flex()
                .flex_col()
                .flex_shrink_0()
                .gap(px(6.))
                .child(div().font_weight(FontWeight::SEMIBOLD).child(label))
        };
        let help = |text| {
            div()
                .text_size(px(12.))
                .text_color(hsla(theme.text_muted))
                .child(text)
        };
        div()
            .id("settings")
            .key_context("Settings")
            .track_focus(&self.focus)
            .on_action(|_: &CloseWindow, window, _| window.remove_window())
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_5()
            .p_5()
            .bg(hsla(theme.chrome))
            .text_color(hsla(theme.text))
            .font_family(".SystemUIFont")
            .text_size(px(13.))
            .child(section("Appearance").child(self.appearance_choices(cx)))
            .child(section("Accent Color").child(self.accent_choices(cx)))
            .child(section("Maximum refresh rate").child(self.refresh_rate_choices(
                "max-refresh-rate",
                settings.max_refresh_rate,
                |settings, rate| settings.max_refresh_rate = rate,
                cx,
            )))
            .child(section("Focused session output refresh rate").child(self.refresh_rate_choices(
                "focused-output-refresh-rate",
                settings.focused_output_refresh_rate,
                |settings, rate| settings.focused_output_refresh_rate = rate,
                cx,
            )))
            .child(section("Other sessions output refresh rate").child(self.refresh_rate_choices(
                "other-output-refresh-rate",
                settings.other_output_refresh_rate,
                |settings, rate| settings.other_output_refresh_rate = rate,
                cx,
            )))
            .child(
                section("Start folder")
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .id("start-folder")
                                    .flex_1()
                                    .min_w_0()
                                    .px_2()
                                    .py_1()
                                    .rounded(px(6.))
                                    .border_1()
                                    .border_color(hsla(theme.border_strong))
                                    .bg(hsla(theme.terminal_background))
                                    .truncate()
                                    .child(start_folder),
                            )
                            .child(action_button(
                                theme,
                                "choose-start-folder".into(),
                                "Choose…",
                                cx.listener(|_, _, window, cx| Self::choose_folder(window, cx, |settings, folder| settings.start_folder = folder)),
                            )),
                    )
                    .child(help("A new shell opens in this folder. A split opens in the current folder of the pane it splits.")),
            )
            .child(section("Font").child(self.font_list(cx)))
            .child(
                section("Option key")
                    .child(checkbox(
                        theme,
                        "option-as-meta",
                        "Use Option as Meta key",
                        settings.option_as_meta,
                        cx.listener(|view, _, _, cx| {
                            view.save_change(
                                |settings| settings.option_as_meta = !settings.option_as_meta,
                                cx,
                            );
                        }),
                    ))
                    .child(help("Option+key sends Esc+key. Turn off to type characters with Option.")),
            )
            .child(
                section("Scrollback")
                    .child(div().w(px(104.)).child(self.scrollback.clone()))
                    .children(self.invalid_scrollback.then(|| {
                        div()
                            .text_size(px(12.))
                            .text_color(hsla(theme.error))
                            .child("Enter a number from 0 to 100,000.")
                    }))
                    .child(help("Lines kept per shell. Applies to shells opened after the change.")),
            )
            .child(
                section("Bell").child(checkbox(
                    theme,
                    "audible-bell",
                    "Play a sound for the bell in the tab you are looking at",
                    settings.audible_bell,
                    cx.listener(|view, _, _, cx| {
                        view.save_change(
                            |settings| settings.audible_bell = !settings.audible_bell,
                            cx,
                        );
                    }),
                )),
            )
            .child(
                section("Power").child(checkbox(
                    theme,
                    "keep-awake-while-working",
                    "Keep Mac awake while agents are working",
                    settings.keep_awake_while_working,
                    cx.listener(|view, _, _, cx| {
                        view.save_change(
                            |settings| settings.keep_awake_while_working = !settings.keep_awake_while_working,
                            cx,
                        );
                    }),
                )),
            )
            .child(section("Developer caches").child(self.cache_settings(cx)))
            .child(self.trash.clone())
            .children(
                self.error
                    .clone()
                    .map(|error| div().text_size(px(12.)).text_color(hsla(theme.error)).child(error)),
            )
    }
}

#[cfg(all(test, target_os = "macos"))]
pub(super) mod tests {
    use super::*;
    use gpui::PlatformTextSystem;
    use std::{
        fs,
        path::PathBuf,
        sync::{Arc, OnceLock},
    };

    pub(crate) fn mac_text_system() -> Arc<dyn PlatformTextSystem> {
        Arc::clone(
            MAC_TEXT_SYSTEM
                .get()
                .expect("the macOS text system should be initialized on the main thread"),
        )
    }

    static MAC_TEXT_SYSTEM: OnceLock<Arc<dyn PlatformTextSystem>> = OnceLock::new();

    #[used]
    #[unsafe(link_section = "__DATA,__mod_init_func,mod_init_funcs")]
    static INITIALIZE_TEXT_SYSTEM_ON_MAIN_THREAD: extern "C" fn() = {
        extern "C" fn initialize() {
            MAC_TEXT_SYSTEM.get_or_init(|| {
                objc2::rc::autoreleasepool(|_| gpui_platform::current_platform(true).text_system())
            });
        }
        initialize
    };

    struct SettingsFixture(PathBuf);

    impl SettingsFixture {
        fn new(json: &str) -> Self {
            let dir = std::env::current_exe()
                .unwrap()
                .parent()
                .unwrap()
                .join(format!("settings-test-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&dir).unwrap();
            let fixture = Self(dir);
            fs::write(fixture.path(), json).unwrap();
            fixture
        }

        fn path(&self) -> PathBuf {
            self.0.join("settings.json")
        }
    }

    impl Drop for SettingsFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_pending_cache_run_save_preserves_a_newer_settings_change() {
        use std::time::SystemTime;

        let fixture = SettingsFixture::new(r#"{"start_folder":"/work"}"#);
        let path = fixture.path();
        let mut settings =
            SettingsGlobal::new(Settings::defaults(Path::new("/work")), Some(path.clone()));
        let time = SystemTime::now();
        let save = settings.record_cache_run(time).unwrap();
        settings
            .save_change(|settings| settings.audible_bell = false)
            .unwrap();
        save().unwrap();
        let Loaded::Saved(settings) = Settings::load(&path).unwrap() else {
            panic!("the updated settings should load");
        };
        assert_eq!(settings.caches.last_run, Some(time));
        assert!(!settings.audible_bell);
    }

    #[test]
    fn saving_another_setting_preserves_an_uninstalled_font_family() {
        let family = "Fief Test Uninstalled Font";
        let fixture = SettingsFixture::new(&format!(
            r#"{{"start_folder":"/work","font_family":"{family}"}}"#
        ));
        let path = fixture.path();
        let text = TextSystem::new(mac_text_system());
        let (settings, notice) = load_from_path(path.clone(), Path::new("/work"), &text);
        assert_eq!(terminal_font_family(&settings.0, &text), "Menlo");
        assert_eq!(
            notice.as_deref(),
            Some(format!("The font \"{family}\" is not installed. Using Menlo.").as_str())
        );
        settings
            .save_change(|settings| settings.audible_bell = false)
            .unwrap();
        let Loaded::Saved(reloaded) = Settings::load(&path).unwrap() else {
            panic!("the updated settings should load");
        };
        assert_eq!(reloaded.stored_font_family, family);
        assert!(!reloaded.audible_bell);
    }
}
