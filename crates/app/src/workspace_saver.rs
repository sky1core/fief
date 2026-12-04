use fief_model::{stored, workspace::Workspace};
use gpui::BackgroundExecutor;
use std::{
    future::{Future, poll_fn},
    io,
    path::PathBuf,
    pin::pin,
    task::Poll,
    time::Duration,
};

pub(super) const SAVE_DELAY: Duration = Duration::from_millis(300);

pub(super) enum SaveRequest {
    Later(Workspace),
    Now(Workspace, async_channel::Sender<io::Result<()>>),
}

pub(super) fn save_now(
    saver: &async_channel::Sender<SaveRequest>,
    workspace: Workspace,
) -> async_channel::Receiver<io::Result<()>> {
    let (done, result) = async_channel::bounded(1);
    let _ = saver.try_send(SaveRequest::Now(workspace, done));
    result
}

pub(super) fn spawn_saver(
    path: PathBuf,
    errors: async_channel::Sender<String>,
    executor: &BackgroundExecutor,
) -> async_channel::Sender<SaveRequest> {
    let (sender, requests) = async_channel::unbounded();
    let clock = executor.clone();
    executor
        .spawn(async move {
            let mut pending: Option<Workspace> = None;
            loop {
                let request = if pending.is_some() {
                    let mut request = pin!(requests.recv());
                    let mut timer = pin!(clock.timer(SAVE_DELAY));
                    poll_fn(|cx| match request.as_mut().poll(cx) {
                        Poll::Ready(request) => Poll::Ready(request.ok()),
                        Poll::Pending => timer.as_mut().poll(cx).map(|()| None),
                    })
                    .await
                } else {
                    match requests.recv().await {
                        Ok(request) => Some(request),
                        Err(_) => return,
                    }
                };
                match request {
                    Some(SaveRequest::Later(workspace)) => pending = Some(workspace),
                    Some(SaveRequest::Now(workspace, done)) => {
                        pending = None;
                        let _ = done.try_send(stored::save(&path, &workspace));
                    }
                    None => {
                        if let Some(workspace) = pending.take()
                            && let Err(error) = stored::save(&path, &workspace)
                        {
                            let _ = errors.try_send(format!("Could not save the layout: {error}"));
                        }
                    }
                }
            }
        })
        .detach();
    sender
}
