use crate::menus::set_menus;
use crate::workspace_saver::{self, SaveRequest};
use fief_core::protocol::SessionInfo;
use fief_model::{recent_folders::RecentFolders, workspace::restore::update_session_restore};
use gpui::{App, Context, Window, WindowBounds};
use std::path::Path;
use std::{io, path::PathBuf};

use super::Root;

pub(super) struct LayoutPersistence {
    pub(super) saver: Option<async_channel::Sender<SaveRequest>>,
    recent_folders: RecentFolders,
}

impl LayoutPersistence {
    pub(super) fn new(
        path: PathBuf,
        saving: bool,
        recent_folders: RecentFolders,
        cx: &App,
    ) -> (Self, async_channel::Receiver<String>) {
        let (saver_errors_tx, saver_errors) = async_channel::unbounded::<String>();
        let saver = saving
            .then(|| workspace_saver::spawn_saver(path, saver_errors_tx, cx.background_executor()));
        (
            Self {
                saver,
                recent_folders,
            },
            saver_errors,
        )
    }
}

impl Root {
    pub(crate) fn cache_recent_folders(&self) -> Vec<PathBuf> {
        self.persistence.recent_folders.folders().to_vec()
    }

    pub(super) fn record_recent_folder(&mut self, cwd: &Path, cx: &mut Context<Self>) {
        if self.persistence.recent_folders.record(cwd) {
            self.save_recent_folders(cx);
        }
    }

    pub(super) fn clear_recent_folders(&mut self, cx: &mut Context<Self>) {
        if self.persistence.recent_folders.clear() {
            self.save_recent_folders(cx);
        }
    }

    pub(super) fn record_restore(&mut self, info: &SessionInfo) {
        if update_session_restore(&mut self.workspace, info)
            && !self.quit_state().shutdown_started()
        {
            self.save_later();
        }
    }

    pub(super) fn save_later(&self) {
        if !matches!(
            self.quit_state(),
            fief_model::quit::QuitState::Saving
                | fief_model::quit::QuitState::SaveFailed
                | fief_model::quit::QuitState::Exiting
        ) && let Some(saver) = &self.persistence.saver
        {
            let _ = saver.try_send(SaveRequest::Later(self.workspace.clone()));
        }
    }

    fn save_recent_folders(&mut self, cx: &mut Context<Self>) {
        set_menus(self.persistence.recent_folders.folders(), cx);
        if let Err(error) = self.persistence.recent_folders.save() {
            self.notice = Some(format!("Could not save recent folders: {error}"));
        }
        cx.notify();
    }

    pub(super) fn request_layout_save(&self) -> Option<async_channel::Receiver<io::Result<()>>> {
        let saver = self.persistence.saver.as_ref()?;
        Some(workspace_saver::save_now(saver, self.workspace.clone()))
    }

    pub(super) async fn wait_for_layout_save(
        saved: Option<async_channel::Receiver<io::Result<()>>>,
    ) -> io::Result<()> {
        let Some(saved) = saved else { return Ok(()) };
        saved
            .recv()
            .await
            .map_err(|_| io::Error::other("The layout saver stopped before saving."))?
    }

    pub(super) async fn log_layout_save(saved: Option<async_channel::Receiver<io::Result<()>>>) {
        if let Err(error) = Self::wait_for_layout_save(saved).await {
            eprintln!("Fief: could not save the layout: {error}");
        }
    }

    pub(super) fn record_window_frame(&mut self, window: &Window, cx: &App) {
        let Some(display) = window.display(cx).and_then(|display| display.uuid().ok()) else {
            return;
        };
        let (origin, size, fullscreen) = match window.window_bounds() {
            WindowBounds::Fullscreen(restore) => (restore.origin, restore.size, true),
            WindowBounds::Windowed(_) | WindowBounds::Maximized(_) => {
                (window.bounds().origin, window.viewport_size(), false)
            }
        };
        let frame = crate::geometry::window_frame(display.to_string(), origin, size, fullscreen);
        if self.workspace.window.as_ref() != Some(&frame) {
            self.workspace.window = Some(frame);
            self.save_later();
        }
    }
}
