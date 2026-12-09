use super::Root;
use crate::widgets::home_dir;
use fief_model::{labels::sidebar_branch_git, pull_requests::PullRequestKey};
use gpui::Context;
use std::time::Instant;

impl Root {
    pub(crate) fn sidebar_pull_request(&self, key: &PullRequestKey) -> Option<u64> {
        self.pull_requests.number(key)
    }

    pub(crate) fn sidebar_pull_request_needs_lookup(&self, key: &PullRequestKey) -> bool {
        self.pull_requests.needs_lookup(key)
    }

    pub(super) fn refresh_sidebar_pull_requests(&mut self, cx: &mut Context<Self>) {
        self.pull_requests.expire(Instant::now());
        if self.should_render_sidebar() {
            let visible: Vec<_> = self
                .sidebar_groups()
                .into_iter()
                .filter(|group| !group.collapsed)
                .flat_map(|group| group.entries)
                .filter_map(|entry| {
                    sidebar_branch_git(entry.info).and_then(PullRequestKey::for_git)
                })
                .collect();
            self.lookup_sidebar_pull_requests(visible, cx);
        }
    }

    pub(crate) fn lookup_sidebar_pull_requests(
        &mut self,
        pairs: Vec<PullRequestKey>,
        cx: &mut Context<Self>,
    ) {
        let keys = self.pull_requests.begin_lookups(pairs);
        for key in keys {
            let worktree = key.worktree().to_owned();
            let branch = key.branch().to_owned();
            let home = home_dir(cx).to_owned();
            let lookup = cx.background_executor().spawn(async move {
                fief_external::pull_requests::open_number(&home, &worktree, &branch)
            });
            cx.spawn(async move |root, cx| {
                let number = lookup.await;
                let _ = root.update(cx, |root, cx| {
                    root.complete_sidebar_pull_request(key, number, cx);
                });
            })
            .detach();
        }
    }

    pub(crate) fn complete_sidebar_pull_request(
        &mut self,
        key: PullRequestKey,
        number: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        let changed = self
            .pull_requests
            .finish(key.clone(), number, Instant::now());
        if changed && self.is_window_visible() && self.should_render_sidebar() {
            self.sidebar.update(cx, |sidebar, cx| {
                sidebar.set_pull_request(&key, number, cx);
            });
        }
    }
}
