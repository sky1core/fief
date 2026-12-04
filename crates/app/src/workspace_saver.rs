use fief_model::{recent_folders::RecentFolders, stored, workspace::Workspace};
use gpui::BackgroundExecutor;
use std::{io, path::PathBuf, time::Duration};

pub(super) const SAVE_DELAY: Duration = Duration::from_millis(300);

pub(super) enum SaveRequest {
    Layout(Workspace),
    RecentFolders(RecentFolders),
    Now(Option<Workspace>, async_channel::Sender<io::Result<()>>),
}

pub(super) fn save_now(
    saver: &async_channel::Sender<SaveRequest>,
    workspace: Option<Workspace>,
) -> async_channel::Receiver<io::Result<()>> {
    let (done, result) = async_channel::bounded(1);
    let _ = saver.try_send(SaveRequest::Now(workspace, done));
    result
}

pub(super) fn spawn_saver(
    path: Option<PathBuf>,
    errors: async_channel::Sender<String>,
    executor: &BackgroundExecutor,
) -> async_channel::Sender<SaveRequest> {
    let (sender, requests) = async_channel::unbounded();
    executor
        .spawn(async move {
            let save_layout = |workspace: &Workspace| {
                stored::save(
                    path.as_deref().expect("layout saving is enabled"),
                    workspace,
                )
            };
            while let Ok(request) = requests.recv().await {
                match request {
                    SaveRequest::Layout(workspace) => {
                        if let Err(error) = save_layout(&workspace) {
                            let _ = errors.try_send(format!("Could not save the layout: {error}"));
                        }
                    }
                    SaveRequest::RecentFolders(folders) => {
                        if let Err(error) = folders.save() {
                            let _ =
                                errors.try_send(format!("Could not save recent folders: {error}"));
                        }
                    }
                    SaveRequest::Now(workspace, done) => {
                        let result = workspace.as_ref().map_or(Ok(()), save_layout);
                        let _ = done.try_send(result);
                    }
                }
            }
        })
        .detach();
    sender
}
