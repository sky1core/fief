use fief_model::settings::Settings;
use gpui::{App, Global};
use std::{
    io,
    num::NonZeroU32,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::SystemTime,
};

pub(crate) struct SettingsGlobal(
    pub(crate) Settings,
    pub(crate) Option<PathBuf>,
    Arc<Mutex<u64>>,
    Arc<AtomicU32>,
);

impl Global for SettingsGlobal {}

impl SettingsGlobal {
    pub(crate) fn new(settings: Settings, path: Option<PathBuf>) -> Self {
        let days = automatic_cache_days(&settings);
        Self(
            settings,
            path,
            Arc::new(Mutex::new(0)),
            Arc::new(AtomicU32::new(days)),
        )
    }

    pub(crate) fn cache_cleanup_days(
        &self,
    ) -> impl Fn() -> Option<NonZeroU32> + Clone + Send + use<> {
        let days = self.3.clone();
        move || NonZeroU32::new(days.load(Ordering::Relaxed))
    }

    pub(crate) fn save_change(&self, change: impl FnOnce(&mut Settings)) -> io::Result<Self> {
        let mut revision = self
            .2
            .lock()
            .map_err(|_| io::Error::other("settings save lock was poisoned"))?;
        let saved = self.0.save_change(self.1.as_deref(), change)?;
        *revision += 1;
        self.3
            .store(automatic_cache_days(&saved), Ordering::Relaxed);
        Ok(Self(saved, self.1.clone(), self.2.clone(), self.3.clone()))
    }

    pub(crate) fn record_cache_run(
        &mut self,
        time: SystemTime,
    ) -> io::Result<impl FnOnce() -> io::Result<()> + use<>> {
        self.0.caches.last_run = Some(time);
        let settings = self.0.clone();
        let path = self.1.clone();
        let revision = self.2.clone();
        let expected = *revision
            .lock()
            .map_err(|_| io::Error::other("settings save lock was poisoned"))?;
        Ok(move || {
            let revision = revision
                .lock()
                .map_err(|_| io::Error::other("settings save lock was poisoned"))?;
            if *revision == expected {
                settings.save_change(path.as_deref(), |_| {})?;
            }
            Ok(())
        })
    }
}

fn automatic_cache_days(settings: &Settings) -> u32 {
    if settings.caches.automatic {
        settings.caches.days.get()
    } else {
        0
    }
}

pub(super) fn save_change(change: impl FnOnce(&mut Settings), cx: &mut App) -> Result<(), String> {
    let settings = cx.global::<SettingsGlobal>();
    let saved = settings
        .save_change(change)
        .map_err(|error| format!("Could not save the settings: {error}"))?;
    let appearance_changed = settings.0.appearance != saved.0.appearance;
    let accent_changed = settings.0.accent != saved.0.accent;
    let automatic_cache_changed = settings.0.caches.automatic != saved.0.caches.automatic;
    let trash_changed = settings.0.trash != saved.0.trash;
    let trash_enabled = !settings.0.trash.automatic && saved.0.trash.automatic;
    cx.set_global(saved);
    if appearance_changed {
        crate::appearance::apply(cx);
    }
    if accent_changed {
        cx.refresh_windows();
    }
    if automatic_cache_changed {
        crate::developer_caches::schedule(cx);
    }
    if trash_changed {
        crate::trash_cleanup::settings_changed(trash_enabled, cx);
    }
    Ok(())
}

pub(crate) fn start_folder(cx: &App) -> PathBuf {
    cx.global::<SettingsGlobal>().0.start_folder.clone()
}
