use crate::menus::set_menus;
use crate::workspace_saver::{self, SaveRequest};
use fief_core::protocol::SessionInfo;
use fief_model::{recent_folders::RecentFolders, workspace::restore::RestoreChange};
use gpui::{App, Context, Task, Window, WindowBounds};
use std::path::Path;
use std::{io, path::PathBuf};

use super::Root;

pub(super) struct LayoutPersistence {
    pub(super) saver: async_channel::Sender<SaveRequest>,
    pub(super) saving_layout: bool,
    pub(super) save_timer: Option<Task<()>>,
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
        let saver = workspace_saver::spawn_saver(
            saving.then_some(path),
            saver_errors_tx,
            cx.background_executor(),
        );
        (
            Self {
                saver,
                saving_layout: saving,
                save_timer: None,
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

    pub(super) fn record_restore(&mut self, info: &SessionInfo, cx: &mut Context<Self>) -> bool {
        let change = self.workspace.update_session_restore(info);
        if change != RestoreChange::Unchanged && !self.quit_state().shutdown_started() {
            self.save_later(cx);
        }
        change == RestoreChange::Folder
    }

    pub(super) fn save_later(&mut self, cx: &mut Context<Self>) {
        if !self.persistence.saving_layout
            || matches!(
                self.quit_state(),
                fief_model::quit::QuitState::Saving
                    | fief_model::quit::QuitState::SaveFailed
                    | fief_model::quit::QuitState::Exiting
            )
        {
            return;
        }
        let timer = cx.background_executor().timer(workspace_saver::SAVE_DELAY);
        self.persistence.save_timer = Some(cx.spawn(async move |root, cx| {
            timer.await;
            let _ = root.update(cx, |root, _| {
                if let Some(task) = root.persistence.save_timer.take() {
                    task.detach();
                }
                let _ = root
                    .persistence
                    .saver
                    .try_send(SaveRequest::Layout(root.workspace.clone()));
            });
        }));
    }

    fn save_recent_folders(&mut self, cx: &mut Context<Self>) {
        set_menus(self.persistence.recent_folders.folders(), cx);
        let _ = self.persistence.saver.try_send(SaveRequest::RecentFolders(
            self.persistence.recent_folders.clone(),
        ));
    }

    pub(super) fn request_layout_save(&mut self) -> async_channel::Receiver<io::Result<()>> {
        self.persistence.save_timer = None;
        let workspace = self
            .persistence
            .saving_layout
            .then(|| self.workspace.clone());
        workspace_saver::save_now(&self.persistence.saver, workspace)
    }

    pub(super) async fn wait_for_layout_save(
        saved: async_channel::Receiver<io::Result<()>>,
    ) -> io::Result<()> {
        saved
            .recv()
            .await
            .map_err(|_| io::Error::other("The layout saver stopped before saving."))?
    }

    pub(super) async fn log_layout_save(saved: async_channel::Receiver<io::Result<()>>) {
        if let Err(error) = Self::wait_for_layout_save(saved).await {
            eprintln!("Fief: could not save the layout: {error}");
        }
    }

    pub(super) fn record_window_frame(&mut self, window: &Window, cx: &mut Context<Self>) {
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
            self.save_later(cx);
        }
    }
}
