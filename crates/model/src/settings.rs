use crate::developer_caches::CacheSettings;
use crate::fief_trash::FiefTrashSettings;
use crate::stored::{self, Loaded};
use crate::trash::TrashSettings;
use fief_core::{
    protocol::{self, RefreshRate, RefreshRates},
    theme::AccentPalette,
};
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppearanceSetting {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccentSetting {
    #[default]
    Blue,
    Purple,
    Pink,
    Red,
    Orange,
    Yellow,
    Green,
    Graphite,
}

impl AccentSetting {
    pub const fn palette(self) -> &'static AccentPalette {
        match self {
            Self::Blue => &AccentPalette::BLUE,
            Self::Purple => &AccentPalette::PURPLE,
            Self::Pink => &AccentPalette::PINK,
            Self::Red => &AccentPalette::RED,
            Self::Orange => &AccentPalette::ORANGE,
            Self::Yellow => &AccentPalette::YELLOW,
            Self::Green => &AccentPalette::GREEN,
            Self::Graphite => &AccentPalette::GRAPHITE,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    pub start_folder: PathBuf,
    #[serde(default)]
    pub appearance: AppearanceSetting,
    #[serde(default)]
    pub accent: AccentSetting,
    #[serde(rename = "font_family", default = "default_font_family")]
    pub stored_font_family: String,
    #[serde(default = "default_option_as_meta")]
    pub option_as_meta: bool,
    #[serde(default = "default_scrollback_lines")]
    pub scrollback_lines: u32,
    #[serde(default = "default_audible_bell")]
    pub audible_bell: bool,
    #[serde(default = "default_keep_awake_while_working")]
    pub keep_awake_while_working: bool,
    #[serde(default)]
    pub max_refresh_rate: RefreshRate,
    #[serde(default = "default_focused_output_refresh_rate")]
    pub focused_output_refresh_rate: RefreshRate,
    #[serde(default = "default_other_output_refresh_rate")]
    pub other_output_refresh_rate: RefreshRate,
    #[serde(default)]
    pub caches: CacheSettings,
    #[serde(default)]
    pub trash: TrashSettings,
    #[serde(default)]
    pub fief_trash: FiefTrashSettings,
}

const DEFAULT_FONT_FAMILY: &str = "Menlo";

fn default_font_family() -> String {
    DEFAULT_FONT_FAMILY.into()
}

fn default_option_as_meta() -> bool {
    true
}

fn default_scrollback_lines() -> u32 {
    10_000
}

fn default_audible_bell() -> bool {
    true
}

fn default_keep_awake_while_working() -> bool {
    true
}

fn default_focused_output_refresh_rate() -> RefreshRate {
    RefreshRates::DEFAULT_FOCUSED_OUTPUT
}

fn default_other_output_refresh_rate() -> RefreshRate {
    RefreshRates::DEFAULT_OTHER_OUTPUT
}

impl Settings {
    pub fn defaults(home: &Path) -> Self {
        Self {
            start_folder: home.to_owned(),
            appearance: AppearanceSetting::default(),
            accent: AccentSetting::default(),
            stored_font_family: default_font_family(),
            option_as_meta: default_option_as_meta(),
            scrollback_lines: default_scrollback_lines(),
            audible_bell: default_audible_bell(),
            keep_awake_while_working: default_keep_awake_while_working(),
            max_refresh_rate: RefreshRate::default(),
            focused_output_refresh_rate: default_focused_output_refresh_rate(),
            other_output_refresh_rate: default_other_output_refresh_rate(),
            caches: CacheSettings::default(),
            trash: TrashSettings::default(),
            fief_trash: FiefTrashSettings::default(),
        }
    }

    pub fn refresh_rates(&self) -> RefreshRates {
        RefreshRates {
            max: self.max_refresh_rate,
            focused_output: self.focused_output_refresh_rate,
            other_output: self.other_output_refresh_rate,
        }
    }

    fn validate(&self) -> Result<(), String> {
        if !self.start_folder.is_absolute() {
            return Err(format!(
                "the start folder is not absolute: {}",
                self.start_folder.display()
            ));
        }
        if self.stored_font_family.is_empty() {
            return Err("the font family is empty".into());
        }
        if self.scrollback_lines > protocol::MAX_SCROLLBACK_LINES {
            return Err("the scrollback line count exceeds the maximum".into());
        }
        if self
            .caches
            .search_folders
            .iter()
            .any(|path| !path.is_absolute())
        {
            return Err("a cache search folder is not absolute".into());
        }
        Ok(())
    }

    pub fn font_family(&self, installed: bool) -> &str {
        if installed {
            &self.stored_font_family
        } else {
            DEFAULT_FONT_FAMILY
        }
    }

    pub fn load(path: &Path) -> io::Result<Loaded<Self>> {
        stored::load(path, Self::validate)
    }

    pub fn save_change(
        &self,
        path: Option<&Path>,
        change: impl FnOnce(&mut Self),
    ) -> io::Result<Self> {
        let mut settings = self.clone();
        change(&mut settings);
        if let Some(path) = path {
            stored::save(path, &settings)?;
        }
        Ok(settings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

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

    #[test]
    fn a_file_with_only_a_start_folder_loads_the_new_defaults() {
        let fixture = SettingsFixture::new(r#"{"start_folder":"/work"}"#);
        let Loaded::Saved(settings) = Settings::load(&fixture.path()).unwrap() else {
            panic!("the old settings file should load");
        };
        assert_eq!(
            settings,
            Settings {
                start_folder: "/work".into(),
                appearance: AppearanceSetting::System,
                accent: AccentSetting::Blue,
                stored_font_family: "Menlo".into(),
                option_as_meta: true,
                scrollback_lines: 10_000,
                audible_bell: true,
                keep_awake_while_working: true,
                max_refresh_rate: RefreshRate::Hz60,
                focused_output_refresh_rate: RefreshRate::Hz10,
                other_output_refresh_rate: RefreshRate::Hz5,
                caches: CacheSettings::default(),
                trash: TrashSettings::default(),
                fief_trash: FiefTrashSettings::default(),
            },
        );
    }

    #[test]
    fn legacy_cache_days_are_converted_and_trash_keeps_its_period_shape() {
        use crate::cleanup_period::{CleanupPeriod, PeriodUnit};
        use std::num::NonZeroU32;

        let fixture = SettingsFixture::new(
            r#"{"start_folder":"/work","caches":{"days":19,"automatic":true,"search_folders":["/project"]},"trash":{"automatic":true,"period":{"count":5,"unit":"weeks"}}}"#,
        );
        let path = fixture.path();
        let Loaded::Saved(settings) = Settings::load(&path).unwrap() else {
            panic!("legacy cache settings should load");
        };
        assert_eq!(
            settings.caches.period,
            CleanupPeriod {
                count: NonZeroU32::new(19).unwrap(),
                unit: PeriodUnit::Days,
            }
        );
        assert!(settings.caches.automatic);
        assert_eq!(settings.caches.search_folders, [PathBuf::from("/project")]);
        assert_eq!(
            settings.trash.period,
            CleanupPeriod {
                count: NonZeroU32::new(5).unwrap(),
                unit: PeriodUnit::Weeks,
            }
        );

        settings.save_change(Some(&path), |_| {}).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(json["caches"].get("days").is_none());
        assert_eq!(
            json["caches"]["period"],
            serde_json::json!({"count":19,"unit":"days"})
        );
        assert_eq!(
            json["trash"],
            serde_json::json!({
                "automatic": true,
                "period": {"count": 5, "unit": "weeks"},
            })
        );
        let Loaded::Saved(reloaded) = Settings::load(&path).unwrap() else {
            panic!("the new settings should load");
        };
        assert_eq!(reloaded, settings);
    }

    #[test]
    fn invalid_cache_periods_do_not_fall_back_to_legacy_days_or_defaults() {
        for caches in [
            r#"{"period":{"count":0,"unit":"hours"},"days":19}"#,
            r#"{"period":null,"days":19}"#,
            r#"{"days":0}"#,
            r#"{"automatic":true}"#,
        ] {
            let fixture =
                SettingsFixture::new(&format!(r#"{{"start_folder":"/work","caches":{caches}}}"#));
            assert!(
                matches!(
                    Settings::load(&fixture.path()).unwrap(),
                    Loaded::Invalid { .. }
                ),
                "{caches}"
            );
        }
    }

    #[test]
    fn trash_period_round_trips_and_zero_is_rejected() {
        use crate::cleanup_period::{CleanupPeriod, PeriodUnit};
        use std::num::NonZeroU32;

        let fixture = SettingsFixture::new(r#"{"start_folder":"/work"}"#);
        let path = fixture.path();
        let defaults = Settings::defaults(Path::new("/work"));
        assert!(!defaults.trash.automatic);
        assert_eq!(defaults.trash.period.count.get(), 30);
        assert_eq!(defaults.trash.period.unit, PeriodUnit::Days);
        let saved = defaults
            .save_change(Some(&path), |settings| {
                settings.trash.automatic = true;
                settings.trash.period = CleanupPeriod {
                    count: NonZeroU32::new(5).unwrap(),
                    unit: PeriodUnit::Years,
                };
            })
            .unwrap();
        let Loaded::Saved(loaded) = Settings::load(&path).unwrap() else {
            panic!("the saved Trash settings should load");
        };
        assert_eq!(loaded.trash, saved.trash);

        let json = r#"{"start_folder":"/work","trash":{"automatic":true,"period":{"count":0,"unit":"days"}}}"#;
        fs::write(&path, json).unwrap();
        let Loaded::Invalid { moved_to, .. } = Settings::load(&path).unwrap() else {
            panic!("a zero Trash period should be rejected");
        };
        assert_eq!(fs::read_to_string(moved_to).unwrap(), json);
    }

    #[test]
    fn appearance_round_trips_through_the_settings_file() {
        let fixture = SettingsFixture::new(r#"{"start_folder":"/work"}"#);
        let path = fixture.path();
        let settings = Settings::defaults(Path::new("/work"));
        for (appearance, key) in [
            (AppearanceSetting::System, "system"),
            (AppearanceSetting::Light, "light"),
            (AppearanceSetting::Dark, "dark"),
        ] {
            settings
                .save_change(Some(&path), |settings| settings.appearance = appearance)
                .unwrap();
            let json: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(json["appearance"], key);
            let Loaded::Saved(reloaded) = stored::load(&path, Settings::validate).unwrap() else {
                panic!("the appearance setting should load");
            };
            assert_eq!(reloaded.appearance, appearance);
        }
    }

    #[test]
    fn invalid_terminal_settings_are_moved_aside() {
        for (json, expected) in [
            (
                r#"{"start_folder":"/work","font_family":""}"#.to_string(),
                "font family",
            ),
            (
                format!(
                    r#"{{"start_folder":"/work","scrollback_lines":{}}}"#,
                    protocol::MAX_SCROLLBACK_LINES + 1
                ),
                "scrollback",
            ),
        ] {
            let fixture = SettingsFixture::new(&json);
            let Loaded::Invalid { reason, moved_to } =
                stored::load(&fixture.path(), Settings::validate).unwrap()
            else {
                panic!("invalid settings should be moved aside");
            };
            assert!(reason.contains(expected), "{reason}");
            assert!(!fixture.path().exists());
            assert_eq!(fs::read_to_string(moved_to).unwrap(), json);
        }
    }

    #[test]
    fn maximum_refresh_rates_round_trip_and_default_to_sixty_hz() {
        let fixture = SettingsFixture::new(r#"{"start_folder":"/work"}"#);
        let path = fixture.path();
        let defaults = Settings::defaults(Path::new("/work"));
        assert_eq!(defaults.max_refresh_rate, RefreshRate::Hz60);
        assert_eq!(defaults.focused_output_refresh_rate, RefreshRate::Hz10);
        assert_eq!(defaults.other_output_refresh_rate, RefreshRate::Hz5);
        for rate in RefreshRate::ALL {
            let saved = defaults
                .save_change(Some(&path), |settings| settings.max_refresh_rate = rate)
                .unwrap();
            let json: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(json["max_refresh_rate"], u32::from(rate));
            assert!(json.get("refresh_rate").is_none());
            let Loaded::Saved(reloaded) = Settings::load(&path).unwrap() else {
                panic!("settings with a supported maximum refresh rate should load");
            };
            assert_eq!(reloaded, saved);
        }
    }

    #[test]
    fn the_old_refresh_rate_key_is_ignored() {
        for (json, expected) in [
            (
                r#"{"start_folder":"/work","refresh_rate":5}"#,
                RefreshRate::Hz60,
            ),
            (
                r#"{"start_folder":"/work","refresh_rate":24,"max_refresh_rate":30}"#,
                RefreshRate::Hz30,
            ),
        ] {
            let fixture = SettingsFixture::new(json);
            let Loaded::Saved(settings) = Settings::load(&fixture.path()).unwrap() else {
                panic!("the old refresh rate should be ignored");
            };
            assert_eq!(settings.max_refresh_rate, expected);
            assert_eq!(settings.focused_output_refresh_rate, RefreshRate::Hz10);
            assert_eq!(settings.other_output_refresh_rate, RefreshRate::Hz5);
        }
    }

    #[test]
    fn an_unsupported_maximum_refresh_rate_is_moved_aside() {
        let json = r#"{"start_folder":"/work","max_refresh_rate":24}"#;
        let fixture = SettingsFixture::new(json);
        let path = fixture.path();
        let Loaded::Invalid { moved_to, .. } = Settings::load(&path).unwrap() else {
            panic!("settings with an unsupported maximum refresh rate should be moved aside");
        };
        assert!(!path.exists());
        assert_eq!(fs::read_to_string(moved_to).unwrap(), json);
    }

    #[test]
    fn an_unknown_accent_is_moved_aside() {
        let json = r#"{"start_folder":"/work","accent":"teal"}"#;
        let fixture = SettingsFixture::new(json);
        let path = fixture.path();
        let Loaded::Invalid { reason, moved_to } = Settings::load(&path).unwrap() else {
            panic!("settings with an unknown accent should be moved aside");
        };
        assert!(reason.contains("teal"), "{reason}");
        assert!(!path.exists());
        assert_eq!(fs::read_to_string(moved_to).unwrap(), json);
    }

    #[test]
    fn accent_round_trips_through_the_settings_file() {
        let fixture = SettingsFixture::new(r#"{"start_folder":"/work"}"#);
        let path = fixture.path();
        let settings = Settings::defaults(Path::new("/work"));
        assert_eq!(settings.accent, AccentSetting::Blue);
        for (accent, key) in [
            (AccentSetting::Blue, "blue"),
            (AccentSetting::Purple, "purple"),
            (AccentSetting::Pink, "pink"),
            (AccentSetting::Red, "red"),
            (AccentSetting::Orange, "orange"),
            (AccentSetting::Yellow, "yellow"),
            (AccentSetting::Green, "green"),
            (AccentSetting::Graphite, "graphite"),
        ] {
            let saved = settings
                .save_change(Some(&path), |settings| settings.accent = accent)
                .unwrap();
            let json: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(json["accent"], key);
            let Loaded::Saved(reloaded) = Settings::load(&path).unwrap() else {
                panic!("the accent setting should load");
            };
            assert_eq!(reloaded, saved);
            assert_eq!(reloaded.accent, accent);
        }
    }

    #[test]
    fn saving_the_start_folder_preserves_the_other_settings() {
        let fixture = SettingsFixture::new(
            r#"{"start_folder":"/work","accent":"green","font_family":"Monaco","option_as_meta":false,"scrollback_lines":0,"audible_bell":false}"#,
        );
        let path = fixture.path();
        let Loaded::Saved(before) = stored::load(&path, Settings::validate).unwrap() else {
            panic!("the original settings should load");
        };
        let updated = before
            .save_change(Some(&path), |settings| {
                settings.start_folder = "/projects".into()
            })
            .unwrap();
        let Loaded::Saved(reloaded) = stored::load(&path, Settings::validate).unwrap() else {
            panic!("the updated settings should load");
        };
        assert_eq!(reloaded, updated);
        assert_eq!(
            reloaded,
            Settings {
                start_folder: "/projects".into(),
                ..before
            }
        );
    }
}
