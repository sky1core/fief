use super::{Workspace, tabs::TabState};
use fief_core::protocol::{Resume, SessionId, SessionInfo};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Restore {
    pub cwd: PathBuf,
    pub resume: Option<Resume>,
}

impl Restore {
    pub fn shell_in(cwd: PathBuf) -> Self {
        Self { cwd, resume: None }
    }

    pub fn shell_cwd(&self) -> &Path {
        match &self.resume {
            Some(resume) => &resume.cwd,
            None => &self.cwd,
        }
    }

    pub(super) fn unconfirm_codex(&mut self) {
        if let Some(resume) = self.resume.as_mut() {
            unconfirm_codex_resume(resume);
        }
    }
}

pub fn unconfirm_codex_resume(resume: &mut Resume) {
    if let Some(line) = fief_external::codex::picker_from_command(&resume.line) {
        resume.line = line;
        resume.submit = true;
    }
}

pub fn session_restore(info: &SessionInfo) -> Option<Restore> {
    Some(Restore {
        cwd: info.cwd.clone()?,
        resume: info.resume.clone(),
    })
}

#[derive(PartialEq, Eq)]
pub enum RestoreChange {
    Unchanged,
    Resume,
    Folder,
}

impl Workspace {
    pub fn update_session_restore(&mut self, info: &SessionInfo) -> RestoreChange {
        let Some(cwd) = &info.cwd else {
            return RestoreChange::Unchanged;
        };
        if let Some(tab) = self.find_session_tab_mut(&info.id) {
            let change = match &tab.restore {
                Some(restore) if restore.cwd == *cwd && restore.resume == info.resume => {
                    return RestoreChange::Unchanged;
                }
                Some(restore) if restore.cwd == *cwd => RestoreChange::Resume,
                _ => RestoreChange::Folder,
            };
            tab.restore = session_restore(info);
            return change;
        }
        RestoreChange::Unchanged
    }

    pub fn reconcile_sessions(
        &mut self,
        sessions: &BTreeMap<SessionId, SessionInfo>,
        mut allocate_session: impl FnMut() -> SessionId,
    ) {
        let mut replacements = HashMap::new();
        let mut failed_sessions = HashSet::new();
        self.for_each_tab_mut(|tab| {
            if sessions.contains_key(&tab.session) {
                tab.state = TabState::Live;
            } else if tab.restore.is_some() {
                let old = std::mem::replace(&mut tab.session, allocate_session());
                replacements.insert(old, tab.session.clone());
                tab.state = TabState::Waiting;
            } else {
                failed_sessions.insert(tab.session.clone());
                tab.state = TabState::Failed("The folder of this tab was not recorded.".into());
            }
        });
        self.sidebar
            .reconcile(sessions, &mut replacements, &failed_sessions);
    }

    pub fn refresh_session_restores(&mut self, sessions: &BTreeMap<SessionId, SessionInfo>) {
        self.for_each_tab_mut(|tab| {
            if let Some(restore) = sessions.get(&tab.session).and_then(session_restore) {
                tab.restore = Some(restore);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::tabs::new_session_id;
    use super::*;

    #[test]
    fn restore_replaces_missing_active_and_hidden_sessions() {
        let mut workspace = Workspace::new("/tmp/live".into());
        let id = workspace.focused().unwrap();
        let live = workspace.focused_tab().unwrap().session.clone();
        let active = SessionId("lost-active".into());
        let hidden = SessionId("lost-hidden".into());
        let restore = Restore {
            cwd: "/tmp/agent".into(),
            resume: Some(Resume {
                line: "codex resume previous".into(),
                submit: true,
                cwd: "/tmp/agent".into(),
                program_name: Some("codex2".into()),
            }),
        };
        let hidden_restore = Restore {
            cwd: "/tmp/logs".into(),
            resume: Some(Resume {
                line: "tail -f app.log".into(),
                submit: false,
                cwd: "/tmp/logs".into(),
                program_name: None,
            }),
        };
        workspace.add_tab(Some(id), active, Some(restore.clone()), TabState::Live);
        let active = workspace.focused_tab().unwrap().id();
        workspace.add_tab(
            Some(id),
            hidden,
            Some(hidden_restore.clone()),
            TabState::Live,
        );
        let without_restore = SessionId("lost-without-restore".into());
        workspace.add_tab(Some(id), without_restore.clone(), None, TabState::Live);
        assert!(workspace.activate_tab(id, active));

        let sessions = BTreeMap::from([(
            live.clone(),
            SessionInfo {
                id: live.clone(),
                cwd: None,
                git: None,
                agent_place: None,
                agent_program: None,
                agent_session_id: None,
                agent: None,
                pid: 1,
                created_unix_ms: 0,
                title: None,
                process: None,
                shell: "zsh".into(),
                status: None,
                working: false,
                exit: None,
                resume: None,
            },
        )]);
        let new_active = SessionId("restored-active".into());
        let new_hidden = SessionId("restored-hidden".into());
        let mut replacements = [new_active.clone(), new_hidden.clone()].into_iter();
        workspace.reconcile_sessions(&sessions, || replacements.next().unwrap());

        let pane = workspace.pane(id).unwrap();
        assert_eq!(pane.active_id(), active);
        assert_eq!(pane.tabs()[0].session, live);
        assert_eq!(pane.tabs()[0].state, TabState::Live);
        assert_eq!(pane.tabs()[0].waiting_shell(), None);
        assert_eq!(
            pane.tabs()[1].waiting_shell(),
            Some((&new_active, &restore))
        );
        assert_eq!(
            pane.tabs()[2].waiting_shell(),
            Some((&new_hidden, &hidden_restore))
        );
        assert_eq!(pane.tabs()[3].waiting_shell(), None);
        assert_eq!(pane.tabs()[3].restore, None);
        assert_eq!(pane.tabs()[3].session, without_restore);
        assert_eq!(
            pane.tabs()[3].state,
            TabState::Failed("The folder of this tab was not recorded.".into())
        );
    }

    #[test]
    fn replacement_restores_a_tab_with_the_old_hosts_final_folder_and_command() {
        let mut workspace = Workspace::new("/initial".into());
        let old_session = workspace.focused_tab().unwrap().session.clone();
        let info = SessionInfo {
            id: old_session.clone(),
            cwd: Some("/latest".into()),
            git: None,
            agent_place: None,
            agent_program: None,
            agent_session_id: None,
            agent: None,
            pid: 42,
            created_unix_ms: 0,
            title: None,
            process: Some("sleep".into()),
            shell: "zsh".into(),
            status: None,
            working: false,
            exit: None,
            resume: Some(Resume {
                line: "sleep 30".into(),
                submit: false,
                cwd: "/command".into(),
                program_name: Some("sleep".into()),
            }),
        };
        assert!(workspace.update_session_restore(&info) == RestoreChange::Folder);
        workspace.reconcile_sessions(&BTreeMap::new(), new_session_id);
        let tab = workspace.focused_tab().unwrap();
        assert_ne!(tab.session, old_session);
        let (_, restore) = tab.waiting_shell().unwrap();
        assert_eq!(Some(&restore.cwd), info.cwd.as_ref());
        assert_eq!(restore.resume, info.resume);
        assert_eq!(restore.shell_cwd(), PathBuf::from("/command"));
    }
}
