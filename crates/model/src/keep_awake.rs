use fief_core::protocol::{SessionId, SessionInfo};
use std::collections::HashSet;

pub struct KeepAwake {
    enabled: bool,
    working: HashSet<SessionId>,
}

impl KeepAwake {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            working: HashSet::new(),
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) -> Option<bool> {
        let was_active = self.active();
        self.enabled = enabled;
        self.transition(was_active)
    }

    pub fn update_session(&mut self, session: &SessionId, working: bool) -> Option<bool> {
        if !working {
            return self.remove_session(session);
        }
        let was_active = self.active();
        if !self.working.contains(session) {
            self.working.insert(session.clone());
        }
        self.transition(was_active)
    }

    pub fn remove_session(&mut self, session: &SessionId) -> Option<bool> {
        let was_active = self.active();
        self.working.remove(session);
        self.transition(was_active)
    }

    pub fn replace_sessions<'a>(
        &mut self,
        sessions: impl IntoIterator<Item = &'a SessionInfo>,
    ) -> Option<bool> {
        let was_active = self.active();
        self.working = sessions
            .into_iter()
            .filter(|info| info.working)
            .map(|info| info.id.clone())
            .collect();
        self.transition(was_active)
    }

    fn active(&self) -> bool {
        self.enabled && !self.working.is_empty()
    }

    fn transition(&self, was_active: bool) -> Option<bool> {
        let active = self.active();
        (active != was_active).then_some(active)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_working_session_prevents_sleep_until_done() {
        let mut rule = KeepAwake::new(true);
        let session = SessionId("one".into());
        assert_eq!(rule.update_session(&session, false), None);
        assert_eq!(rule.update_session(&session, true), Some(true));
        assert_eq!(rule.update_session(&session, true), None);
        assert_eq!(rule.update_session(&session, false), Some(false));
    }

    #[test]
    fn toggling_the_setting_applies_to_sessions_already_working() {
        let mut rule = KeepAwake::new(false);
        let session = SessionId("one".into());
        assert_eq!(rule.update_session(&session, true), None);
        assert_eq!(rule.set_enabled(true), Some(true));
        assert_eq!(rule.set_enabled(true), None);
        assert_eq!(rule.set_enabled(false), Some(false));
        assert_eq!(rule.update_session(&session, false), None);
        assert_eq!(rule.set_enabled(true), None);
    }

    #[test]
    fn removing_sessions_allows_sleep_only_after_the_last_working_session() {
        let mut rule = KeepAwake::new(true);
        let first = SessionId("one".into());
        let second = SessionId("two".into());
        assert_eq!(rule.update_session(&first, true), Some(true));
        assert_eq!(rule.update_session(&second, true), None);
        assert_eq!(rule.remove_session(&first), None);
        assert_eq!(rule.remove_session(&first), None);
        assert_eq!(rule.remove_session(&second), Some(false));
    }

    #[test]
    fn dropping_the_session_list_forgets_which_sessions_were_working() {
        let mut rule = KeepAwake::new(true);
        let session = SessionId("one".into());
        assert_eq!(rule.update_session(&session, true), Some(true));
        assert_eq!(rule.replace_sessions([]), Some(false));
        assert_eq!(rule.replace_sessions([]), None);
        assert_eq!(rule.set_enabled(false), None);
        assert_eq!(rule.set_enabled(true), None);
    }
}
