use fief_model::{cleanup_period::CleanupPeriod, settings::Settings};
use gpui::{App, Global};
use std::{
    io,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::SystemTime,
};

pub(crate) struct SettingsGlobal(
    pub(crate) Settings,
    pub(crate) Option<PathBuf>,
    Arc<Mutex<SettingsRevision>>,
);

struct SettingsRevision {
    number: u64,
    automatic_period: Option<CleanupPeriod>,
}

impl Global for SettingsGlobal {}

impl SettingsGlobal {
    pub(crate) fn new(settings: Settings, path: Option<PathBuf>) -> Self {
        let revision = SettingsRevision {
            number: 0,
            automatic_period: automatic_cache_period(&settings),
        };
        Self(settings, path, Arc::new(Mutex::new(revision)))
    }

    pub(crate) fn cache_cleanup_period(
        &self,
    ) -> impl Fn() -> Option<CleanupPeriod> + Clone + Send + use<> {
        let revision = self.2.clone();
        move || {
            revision
                .lock()
                .expect("settings save lock was poisoned")
                .automatic_period
        }
    }

    pub(crate) fn save_change(&self, change: impl FnOnce(&mut Settings)) -> io::Result<Self> {
        let mut revision = self
            .2
            .lock()
            .map_err(|_| io::Error::other("settings save lock was poisoned"))?;
        let saved = self.0.save_change(self.1.as_deref(), change)?;
        revision.number += 1;
        revision.automatic_period = automatic_cache_period(&saved);
        Ok(Self(saved, self.1.clone(), self.2.clone()))
    }

    pub(crate) fn record_cache_run(
        &mut self,
        time: SystemTime,
    ) -> io::Result<impl FnOnce() -> io::Result<()> + use<>> {
        self.0.caches.last_run = Some(time);
        let settings = self.0.clone();
        let path = self.1.clone();
        let revision = self.2.clone();
        let expected = revision
            .lock()
            .map_err(|_| io::Error::other("settings save lock was poisoned"))?
            .number;
        Ok(move || {
            let revision = revision
                .lock()
                .map_err(|_| io::Error::other("settings save lock was poisoned"))?;
            if revision.number == expected {
                settings.save_change(path.as_deref(), |_| {})?;
            }
            Ok(())
        })
    }
}

fn automatic_cache_period(settings: &Settings) -> Option<CleanupPeriod> {
    settings.caches.automatic.then_some(settings.caches.period)
}

pub(super) fn save_change(change: impl FnOnce(&mut Settings), cx: &mut App) -> Result<(), String> {
    let settings = cx.global::<SettingsGlobal>();
    let saved = settings
        .save_change(change)
        .map_err(|error| format!("Could not save the settings: {error}"))?;
    let appearance_changed = settings.0.appearance != saved.0.appearance;
    let automatic_cache_changed = settings.0.caches.automatic != saved.0.caches.automatic;
    let trash_changed = settings.0.trash != saved.0.trash;
    let trash_enabled = !settings.0.trash.automatic && saved.0.trash.automatic;
    #[cfg(target_os = "macos")]
    let fief_trash_changed = settings.0.fief_trash != saved.0.fief_trash;
    cx.set_global(saved);
    if appearance_changed {
        crate::appearance::apply(cx);
    }
    if automatic_cache_changed {
        crate::developer_caches::schedule(cx);
    }
    if trash_changed {
        crate::trash_cleanup::settings_changed(trash_enabled, cx);
    }
    #[cfg(target_os = "macos")]
    if fief_trash_changed {
        crate::fief_trash::settings_changed(cx);
    }
    Ok(())
}

pub(crate) fn start_folder(cx: &App) -> PathBuf {
    cx.global::<SettingsGlobal>().0.start_folder.clone()
}
