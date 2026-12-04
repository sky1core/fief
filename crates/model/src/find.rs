use crate::workspace::tabs::PaneId;
use fief_core::protocol::{FindStep, SessionId};
use std::collections::{HashMap, hash_map::Entry};

#[derive(PartialEq, Eq)]
pub enum FindStatus {
    Idle,
    Pending,
    Result { found: bool },
}

pub struct FindState {
    pub visible: bool,
    pub status: FindStatus,
    session: SessionId,
}

pub enum FindAction {
    Skip,
    Redraw,
    ClearSelection { session: SessionId },
    Search { session: SessionId },
}

impl FindState {
    pub fn new(session: SessionId) -> Self {
        Self {
            visible: true,
            status: FindStatus::Idle,
            session,
        }
    }

    pub fn switch_session(&mut self, session: &SessionId) {
        if &self.session != session {
            self.session = session.clone();
            self.status = FindStatus::Idle;
        }
    }

    pub fn search(
        &mut self,
        query: &str,
        step: FindStep,
        live_session: Option<&SessionId>,
    ) -> FindAction {
        if step != FindStep::Refine {
            if query.is_empty() {
                return FindAction::Skip;
            }
            self.visible = true;
        }
        self.status = FindStatus::Idle;
        match live_session {
            None => FindAction::Redraw,
            Some(session) if query.is_empty() => FindAction::ClearSelection {
                session: session.clone(),
            },
            Some(session) => {
                self.status = FindStatus::Pending;
                FindAction::Search {
                    session: session.clone(),
                }
            }
        }
    }

    pub fn apply_result(&mut self, session: &SessionId, found: bool) -> bool {
        if &self.session == session && self.status == FindStatus::Pending {
            self.status = FindStatus::Result { found };
            true
        } else {
            false
        }
    }
}

struct PendingFind {
    pane: PaneId,
    remaining: usize,
}

#[derive(Default)]
pub struct PendingFinds(HashMap<SessionId, PendingFind>);

impl PendingFinds {
    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn request(&mut self, session: SessionId, pane: PaneId) {
        let pending = self
            .0
            .entry(session)
            .or_insert(PendingFind { pane, remaining: 0 });
        pending.pane = pane;
        pending.remaining += 1;
    }

    pub fn complete(&mut self, session: &SessionId) -> Option<PaneId> {
        let Entry::Occupied(mut pending) = self.0.entry(session.clone()) else {
            return None;
        };
        pending.get_mut().remaining -= 1;
        if pending.get().remaining != 0 {
            return None;
        }
        Some(pending.remove().pane)
    }
}
