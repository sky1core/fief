mod lifecycle;
mod metadata;
mod pty_io;
mod restore;
mod terminal;

#[cfg(target_os = "macos")]
use crate::codex_claims::CodexClaims;
use crate::{lock, server::Outbox, shell::Shell};
use fief_core::{
    protocol::{GridSize, Resume, SessionId, SessionInfo},
    theme::Appearance,
};
use fief_external::{conversation::ConversationReader, shell_integration::ShellIntegration};
use metadata::{ConversationRead, ForegroundProbe};
use pty_io::PtyInputQueue;
use restore::Restoring;
use std::{
    fs::File,
    os::unix::net::UnixStream,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use terminal::Emulator;

pub(crate) const FOREGROUND_POLL_INTERVAL: Duration = Duration::from_millis(500);

pub(crate) struct SpawnOptions<'a> {
    pub(crate) shell: &'a Shell,
    pub(crate) shell_integration: Option<&'a ShellIntegration>,
    #[cfg(target_os = "macos")]
    pub(crate) codex_claims: Arc<CodexClaims>,
    pub(crate) appearance: Appearance,
    pub(crate) id: SessionId,
    pub(crate) cwd: &'a Path,
    pub(crate) size: GridSize,
    pub(crate) scrollback_lines: u32,
    pub(crate) resume: Option<Resume>,
}

pub(crate) enum SessionEvent<'a> {
    Changed(&'a Session),
    RequestMetadataRefresh,
    RequestAgentStatusRefresh(&'a Arc<Session>),
    Remove(&'a Session),
}

type SessionEventHandler<'a> = dyn Fn(SessionEvent<'_>) + Send + 'a;

pub(crate) enum ShutdownForeground {
    Group(libc::pid_t),
    #[cfg(target_os = "macos")]
    Processes(Vec<fief_external::macos_process::ProcessIdentity>),
}

pub(crate) struct Session {
    id: SessionId,
    pid: i32,
    shell_name: String,
    emulator: Mutex<Emulator>,
    interaction_revision: AtomicU64,
    info: Mutex<SessionInfo>,
    conversation: Mutex<Option<ConversationRead>>,
    transcript: Mutex<ConversationReader>,
    master: Mutex<Option<Arc<File>>>,
    input: Mutex<Option<PtyInputQueue>>,
    #[cfg(target_os = "macos")]
    codex_claims: Arc<CodexClaims>,
    shell_exited: Mutex<bool>,
    finalizing_pty: Mutex<bool>,
    foreground_probe: Mutex<ForegroundProbe>,
    restoring: Mutex<Option<Restoring>>,
    typed: AtomicBool,
    stop: UnixStream,
    subscribers: Mutex<Vec<Arc<Outbox>>>,
}

impl Session {
    pub(crate) fn id(&self) -> &SessionId {
        &self.id
    }

    pub(crate) fn info(&self) -> SessionInfo {
        lock(&self.info).clone()
    }

    pub(crate) fn subscribe(self: &Arc<Self>, outbox: &Arc<Outbox>) {
        let mut subscribers = lock(&self.subscribers);
        if !subscribers
            .iter()
            .any(|subscriber| Arc::ptr_eq(subscriber, outbox))
        {
            subscribers.push(outbox.clone());
        }
        outbox.subscribe(self.clone());
    }

    pub(crate) fn remove_subscriber(&self, outbox: &Arc<Outbox>) {
        lock(&self.subscribers).retain(|subscriber| !Arc::ptr_eq(subscriber, outbox));
    }

    pub(crate) fn unsubscribe_all(&self) {
        for subscriber in lock(&self.subscribers).drain(..) {
            subscriber.unsubscribe(self.id.clone());
        }
    }

    fn mark_dirty(&self) {
        for outbox in lock(&self.subscribers).iter() {
            outbox.mark_dirty(&self.id);
        }
    }

    fn mark_interactive(&self, changed: bool) {
        self.interaction_revision.fetch_add(1, Ordering::Relaxed);
        for outbox in lock(&self.subscribers).iter() {
            outbox.mark_interactive(&self.id, changed);
        }
    }

    pub(crate) fn interaction_revision(&self) -> u64 {
        self.interaction_revision.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn session(
        id: SessionId,
        pid: i32,
        master: Option<Arc<File>>,
        stop: UnixStream,
        size: GridSize,
    ) -> Arc<Session> {
        let info = SessionInfo { id, ..info() };
        Arc::new(Session {
            id: info.id.clone(),
            pid,
            shell_name: info.shell.clone(),
            emulator: Mutex::new(Emulator::new(size, 100, Appearance::Dark)),
            interaction_revision: AtomicU64::default(),
            info: Mutex::new(info),
            conversation: Mutex::default(),
            transcript: Mutex::default(),
            master: Mutex::new(master),
            input: Mutex::default(),
            #[cfg(target_os = "macos")]
            codex_claims: Arc::new(CodexClaims::new(std::sync::mpsc::sync_channel(1).0)),
            shell_exited: Mutex::default(),
            finalizing_pty: Mutex::default(),
            foreground_probe: Mutex::default(),
            restoring: Mutex::default(),
            typed: Default::default(),
            stop,
            subscribers: Mutex::default(),
        })
    }

    pub(crate) fn emulate_output(session: &Session, bytes: &[u8]) {
        let master = File::open("/dev/null").unwrap();
        session.emulate(&|_| {}, &master, |emulator, out| {
            emulator.process(bytes, || None, out, |_| {});
        });
    }

    pub(super) fn info() -> SessionInfo {
        SessionInfo {
            id: SessionId("session".into()),
            cwd: None,
            git: None,
            agent_program: None,
            agent: None,
            pid: 0,
            created_unix_ms: 0,
            title: None,
            process: None,
            shell: "zsh".into(),
            status: None,
            exit: None,
            resume: None,
        }
    }
}
