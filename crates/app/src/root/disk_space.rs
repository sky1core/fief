use super::Root;
use crate::platform::{self, NotificationResponse, VolumeSpace, volume_available_space};
use fief_model::labels::{DiskSpaceLabel, LowSpaceNotifications, disk_space_label};
use gpui::{App, Context, Task};
use std::{
    collections::{HashMap, hash_map::Entry},
    path::{Path, PathBuf},
    time::Duration,
};

const REFRESH_INTERVAL: Duration = Duration::from_secs(60);

enum Query {
    Running,
    Superseded,
}

#[derive(Default)]
pub(super) struct DiskSpace {
    folder: Option<PathBuf>,
    label: Option<DiskSpaceLabel>,
    low_space_notifications: LowSpaceNotifications,
    pending: HashMap<PathBuf, Query>,
    refresh_timer: Option<Task<()>>,
    refresh_trash: bool,
}

impl Root {
    pub(crate) fn start_disk_trash_refresh(&mut self, cx: &mut Context<Self>) {
        self.disk_space.refresh_trash = true;
        self.disk_space.schedule_refresh(cx);
    }

    pub(crate) fn disk_space_label(&self) -> Option<&DiskSpaceLabel> {
        self.disk_space.label.as_ref()
    }

    pub(super) fn update_focused_disk_folder(&mut self, cx: &mut Context<Self>) {
        let folder = self
            .focused_live_session()
            .and_then(|session| session.cwd.as_deref());
        if self.disk_space.folder.as_deref() == folder {
            return;
        }
        let folder = folder.map(ToOwned::to_owned);
        self.disk_space.change_folder(folder);
        if !self.disk_space.refresh_trash {
            self.disk_space.refresh_timer = None;
        }
        self.disk_space.start_query(cx);
    }
}

impl DiskSpace {
    fn schedule_refresh(&mut self, cx: &mut Context<Root>) {
        let timer = cx.background_executor().timer(REFRESH_INTERVAL);
        self.refresh_timer = Some(cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |root, cx| {
                if let Some(task) = root.disk_space.refresh_timer.take() {
                    task.detach();
                }
                if root.disk_space.refresh_trash {
                    root.disk_space.schedule_refresh(cx);
                    crate::fief_trash::refresh(cx);
                }
                root.disk_space.start_query(cx);
            });
        }));
    }

    fn change_folder(&mut self, folder: Option<PathBuf>) {
        if let Some(query) = self
            .folder
            .as_ref()
            .and_then(|old| self.pending.get_mut(old))
        {
            *query = Query::Superseded;
        }
        self.folder = folder;
        self.label = None;
    }

    fn begin_query(&mut self) -> Option<PathBuf> {
        let folder = self.folder.as_ref()?;
        let Entry::Vacant(query) = self.pending.entry(folder.clone()) else {
            return None;
        };
        query.insert(Query::Running);
        Some(folder.clone())
    }

    fn start_query(&mut self, cx: &mut Context<Root>) {
        let Some(folder) = self.begin_query() else {
            return;
        };
        if !self.refresh_trash {
            self.schedule_refresh(cx);
        }
        let query_folder = folder.clone();
        let query = cx
            .background_executor()
            .spawn(async move { volume_available_space(&query_folder) });
        cx.spawn(async move |this, cx| {
            let space = query.await;
            let _ = this.update(cx, |root, cx| {
                root.update_focused_disk_folder(cx);
                root.disk_space.finish_query(&folder, space, cx);
            });
        })
        .detach();
    }

    fn finish_query(&mut self, folder: &Path, space: Option<VolumeSpace>, cx: &mut Context<Root>) {
        match self.take_finished_query(folder) {
            Some(Query::Superseded) => self.start_query(cx),
            Some(Query::Running) => {
                let label = space.map(|space| {
                    let label = disk_space_label(space.bytes, space.text);
                    if let Some((id, name)) = space.volume
                        && self.low_space_notifications.observe(id, label.low_space)
                    {
                        post_low_space(&name, &label.text, cx);
                    }
                    label
                });
                if self.label != label {
                    self.label = label;
                    cx.notify();
                }
                if self.refresh_timer.is_none() {
                    self.start_query(cx);
                }
            }
            None => {}
        }
    }

    fn take_finished_query(&mut self, folder: &Path) -> Option<Query> {
        let query = self.pending.remove(folder);
        if self.folder.as_deref() == Some(folder) {
            query
        } else {
            None
        }
    }
}

fn post_low_space(volume: &str, free_space: &str, cx: &mut App) {
    let body = format!("{volume} has {free_space}. Click to review developer caches.");
    let post = move |cx: &mut App| {
        platform::get(cx).post_app_notification(
            "Low disk space",
            &body,
            Some(NotificationResponse::ReviewCaches),
        );
    };
    if let Some(delay) = platform::get(cx).notification_post_delay() {
        let timer = cx.background_executor().timer(delay);
        cx.spawn(async move |cx| {
            timer.await;
            cx.update(post);
        })
        .detach();
    } else {
        post(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_queries_only_block_new_queries_for_the_same_folder() {
        let mut disk_space = DiskSpace::default();
        let slow = Path::new("/slow");
        let local = Path::new("/local");

        disk_space.change_folder(Some(slow.to_owned()));
        assert_eq!(disk_space.begin_query().as_deref(), Some(slow));
        disk_space.change_folder(Some(local.to_owned()));
        assert_eq!(disk_space.begin_query().as_deref(), Some(local));
        assert!(disk_space.begin_query().is_none());
        assert!(matches!(
            disk_space.take_finished_query(local),
            Some(Query::Running)
        ));
        assert_eq!(disk_space.begin_query().as_deref(), Some(local));
        assert!(disk_space.take_finished_query(slow).is_none());
        assert!(disk_space.begin_query().is_none());

        disk_space.change_folder(Some(slow.to_owned()));
        assert_eq!(disk_space.begin_query().as_deref(), Some(slow));
        disk_space.change_folder(Some(local.to_owned()));
        assert!(disk_space.begin_query().is_none());
        assert!(matches!(
            disk_space.take_finished_query(local),
            Some(Query::Superseded)
        ));
        assert_eq!(disk_space.begin_query().as_deref(), Some(local));
    }
}
