use crate::workspace::tabs::TabId;
use fief_core::protocol::SessionId;
use std::collections::{HashMap, hash_map::Entry};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseOrigin {
    Tab(TabId),
    Session,
}

#[derive(PartialEq, Eq)]
enum PendingClose {
    Requested(CloseOrigin),
    Confirming(CloseOrigin),
}

#[derive(Default)]
pub struct PendingCloses(HashMap<SessionId, PendingClose>);

impl PendingCloses {
    pub fn request(&mut self, session: &SessionId, origin: CloseOrigin) -> bool {
        let Entry::Vacant(entry) = self.0.entry(session.clone()) else {
            return false;
        };
        entry.insert(PendingClose::Requested(origin));
        true
    }

    pub fn contains(&self, session: &SessionId) -> bool {
        self.0.contains_key(session)
    }

    pub fn disconnected(&mut self) {
        self.retain_requests_for(|_| false);
    }

    pub fn retain_requests_for(&mut self, mut has_session: impl FnMut(&SessionId) -> bool) {
        self.0.retain(|session, pending| {
            matches!(pending, PendingClose::Confirming(_)) || has_session(session)
        });
    }

    fn begin_confirmation(
        &mut self,
        session: &SessionId,
        tab: Option<TabId>,
    ) -> Option<CloseOrigin> {
        let pending = self.0.get_mut(session)?;
        let PendingClose::Requested(origin) = *pending else {
            return None;
        };
        let current_origin = tab.map_or(CloseOrigin::Session, CloseOrigin::Tab);
        if origin != current_origin {
            self.0.remove(session);
            return None;
        }
        *pending = PendingClose::Confirming(origin);
        Some(origin)
    }

    pub fn begin_confirmations(
        &mut self,
        sessions: Vec<SessionId>,
        mut tab_for: impl FnMut(&SessionId) -> Option<TabId>,
    ) -> Vec<(SessionId, CloseOrigin)> {
        sessions
            .into_iter()
            .filter_map(|session| {
                let origin = self.begin_confirmation(&session, tab_for(&session))?;
                Some((session, origin))
            })
            .collect()
    }

    pub fn finish_confirmation(&mut self, session: &SessionId, origin: CloseOrigin) -> bool {
        if self.0.get(session) != Some(&PendingClose::Confirming(origin)) {
            return false;
        }
        self.0.remove(session);
        true
    }

    pub fn take_request(&mut self, session: &SessionId) -> Option<CloseOrigin> {
        let Some(&PendingClose::Requested(origin)) = self.0.get(session) else {
            return None;
        };
        self.0.remove(session);
        Some(origin)
    }

    pub fn session_removed(&mut self, session: &SessionId) {
        self.0.remove(session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_batch_refusal_holds_each_requested_tab_until_the_confirmation_finishes() {
        let idle = SessionId("idle".into());
        let busy = SessionId("busy".into());
        let unrelated = SessionId("unrelated".into());
        let idle_tab = TabId(1);
        let busy_tab = TabId(2);
        let tabs = HashMap::from([(idle.clone(), idle_tab), (busy.clone(), busy_tab)]);
        let mut closing = PendingCloses::default();
        assert!(closing.request(&idle, CloseOrigin::Tab(idle_tab)));
        assert!(closing.request(&busy, CloseOrigin::Tab(busy_tab)));
        assert!(closing.request(&unrelated, CloseOrigin::Session));

        let confirmed = closing.begin_confirmations(vec![idle.clone(), busy.clone()], |session| {
            tabs.get(session).copied()
        });
        assert_eq!(
            confirmed,
            [
                (idle.clone(), CloseOrigin::Tab(idle_tab)),
                (busy.clone(), CloseOrigin::Tab(busy_tab)),
            ]
        );
        closing.disconnected();
        assert!(!closing.contains(&unrelated));
        assert!(!closing.request(&idle, CloseOrigin::Tab(idle_tab)));
        assert!(!closing.request(&busy, CloseOrigin::Tab(busy_tab)));

        for (session, origin) in confirmed {
            assert!(closing.finish_confirmation(&session, origin));
            assert!(closing.request(&session, origin));
        }
    }

    #[test]
    fn disconnect_discards_requests_and_preserves_confirmations() {
        let mut closing = PendingCloses::default();
        let requested = SessionId("requested".into());
        let confirming = SessionId("confirming".into());
        let tab = TabId(2);
        let origin = CloseOrigin::Tab(tab);
        assert!(closing.request(&requested, CloseOrigin::Tab(TabId(1))));
        assert!(closing.request(&confirming, origin));
        assert_eq!(
            closing.begin_confirmation(&confirming, Some(tab)),
            Some(origin)
        );

        closing.disconnected();

        assert!(!closing.contains(&requested));
        assert!(closing.finish_confirmation(&confirming, origin));
        assert!(!closing.contains(&confirming));
    }

    #[test]
    fn refusal_confirms_only_the_matching_requested_origin() {
        let mut closing = PendingCloses::default();
        let session = SessionId("session".into());
        let tab = TabId(1);
        let origin = CloseOrigin::Tab(tab);
        assert!(closing.request(&session, origin));
        assert_eq!(closing.begin_confirmation(&session, Some(TabId(2))), None);
        assert!(!closing.contains(&session));

        assert!(closing.request(&session, origin));
        assert!(!closing.finish_confirmation(&session, origin));
        assert_eq!(
            closing.begin_confirmation(&session, Some(tab)),
            Some(origin)
        );
        assert_eq!(closing.begin_confirmation(&session, Some(tab)), None);
        assert_eq!(closing.take_request(&session), None);
        assert!(closing.finish_confirmation(&session, origin));
    }

    #[test]
    fn pending_close_keeps_the_same_tab_through_moves_before_and_after_refusal() {
        use crate::workspace::{
            Workspace,
            split::Axis,
            tabs::{TabDestination, TabIndex, TabState},
        };

        let mut workspace = Workspace::new("/tmp/a".into());
        let left = workspace.focused().unwrap();
        let right = workspace
            .split(left, Axis::Horizontal, "/tmp/b".into())
            .unwrap();
        let session = SessionId("moving".into());
        workspace.add_tab(Some(left), session.clone(), None, TabState::Live);
        let tab = workspace.focused_tab().unwrap().id();
        let origin = CloseOrigin::Tab(tab);
        let mut closing = PendingCloses::default();
        assert!(closing.request(&session, origin));

        workspace
            .move_tab(tab, TabDestination::InPane(right, TabIndex::Last))
            .unwrap();
        let (pane, current_tab) = workspace.find_session(&session).unwrap();
        assert_eq!(pane, right);
        assert_eq!(
            closing.begin_confirmation(&session, Some(current_tab)),
            Some(origin)
        );

        workspace
            .move_tab(tab, TabDestination::InPane(left, TabIndex::Last))
            .unwrap();
        let (pane, current_tab) = workspace.find_session(&session).unwrap();
        assert_eq!((pane, current_tab), (left, tab));
        assert!(closing.contains(&session));
        assert!(closing.finish_confirmation(&session, CloseOrigin::Tab(current_tab)));
    }

    #[test]
    fn session_list_discards_only_requests_for_missing_sessions() {
        let mut closing = PendingCloses::default();
        let present = SessionId("present".into());
        let missing = SessionId("missing".into());
        let confirming = SessionId("confirming".into());
        let origin = CloseOrigin::Session;
        assert!(closing.request(&present, origin));
        assert!(closing.request(&missing, origin));
        assert!(closing.request(&confirming, origin));
        assert_eq!(closing.begin_confirmation(&confirming, None), Some(origin));

        closing.retain_requests_for(|session| *session == present);

        assert_eq!(closing.take_request(&present), Some(origin));
        assert!(!closing.contains(&missing));
        assert!(closing.finish_confirmation(&confirming, origin));
    }

    #[test]
    fn repeated_close_requests_preserve_the_first_origin() {
        let mut closing = PendingCloses::default();
        let session = SessionId("session".into());
        let tab = CloseOrigin::Tab(TabId(1));
        assert!(closing.request(&session, CloseOrigin::Session));
        assert!(!closing.request(&session, tab));
        assert_eq!(
            closing.begin_confirmation(&session, None),
            Some(CloseOrigin::Session)
        );
        assert!(!closing.request(&session, tab));
        assert!(closing.finish_confirmation(&session, CloseOrigin::Session));
    }
}
