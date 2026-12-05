mod lifecycle;
mod metadata;
mod pty_io;
mod restore;
mod terminal;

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
    pub(crate) appearance: Appearance,
    pub(crate) id: SessionId,
    pub(crate) cwd: &'a Path,
    pub(crate) size: GridSize,
    pub(crate) scrollback_lines: u32,
    pub(crate) resume: Option<Resume>,
}

pub(crate) enum SessionEvent<'a> {
    Changed(&'a Session),
    RequestMetadataRefresh(&'a Arc<Session>),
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
    shell_exited: Mutex<bool>,
    finalizing_pty: Mutex<bool>,
    foreground_probe: Mutex<ForegroundProbe>,
    restoring: Mutex<Option<Restoring>>,
    typed: AtomicBool,
    stop: UnixStream,
    subscribers: Mutex<Subscribers>,
}

#[derive(Default)]
struct Subscribers {
    outboxes: Vec<Arc<Outbox>>,
    frame_subscriber_count: usize,
}

impl Subscribers {
    fn position(&self, outbox: &Arc<Outbox>) -> Option<usize> {
        self.outboxes
            .iter()
            .position(|entry| Arc::ptr_eq(entry, outbox))
    }

    fn set_frames(&mut self, outbox: &Arc<Outbox>, frames: bool) {
        let index = self.position(outbox).unwrap_or_else(|| {
            self.outboxes.push(outbox.clone());
            self.outboxes.len() - 1
        });
        if frames && index >= self.frame_subscriber_count {
            self.outboxes.swap(index, self.frame_subscriber_count);
            self.frame_subscriber_count += 1;
        } else if !frames && index < self.frame_subscriber_count {
            self.frame_subscriber_count -= 1;
            self.outboxes.swap(index, self.frame_subscriber_count);
        }
    }

    fn remove(&mut self, outbox: &Arc<Outbox>) {
        if let Some(mut index) = self.position(outbox) {
            if index < self.frame_subscriber_count {
                self.frame_subscriber_count -= 1;
                self.outboxes.swap(index, self.frame_subscriber_count);
                index = self.frame_subscriber_count;
            }
            self.outboxes.swap_remove(index);
        }
    }

    fn drain(&mut self) -> impl Iterator<Item = Arc<Outbox>> + '_ {
        self.frame_subscriber_count = 0;
        self.outboxes.drain(..)
    }

    fn frames(&self) -> &[Arc<Outbox>] {
        &self.outboxes[..self.frame_subscriber_count]
    }

    fn events(&self) -> &[Arc<Outbox>] {
        &self.outboxes
    }
}

impl Session {
    pub(crate) fn id(&self) -> &SessionId {
        &self.id
    }

    pub(crate) fn info(&self) -> SessionInfo {
        lock(&self.info).clone()
    }

    pub(crate) fn subscribe(self: &Arc<Self>, outbox: &Arc<Outbox>, request: u64) {
        self.update_subscriber(outbox, true, || outbox.subscribe(self.clone(), request));
    }

    pub(crate) fn pause_frames(&self, outbox: &Arc<Outbox>, request: u64) {
        self.update_subscriber(outbox, false, || {
            outbox.stop_frames(self.id.clone(), Some(request));
        });
    }

    fn update_subscriber(&self, outbox: &Arc<Outbox>, frames: bool, enqueue: impl FnOnce()) {
        let mut subscribers = lock(&self.subscribers);
        subscribers.set_frames(outbox, frames);
        enqueue();
    }

    pub(crate) fn remove_subscriber(&self, outbox: &Arc<Outbox>) {
        lock(&self.subscribers).remove(outbox);
    }

    pub(crate) fn unsubscribe_all(&self) {
        for outbox in lock(&self.subscribers).drain() {
            outbox.stop_frames(self.id.clone(), None);
        }
    }

    fn mark_dirty(&self) {
        for outbox in lock(&self.subscribers).frames() {
            outbox.mark_dirty(&self.id);
        }
    }

    fn mark_interactive(&self, changed: bool) {
        self.interaction_revision.fetch_add(1, Ordering::Relaxed);
        for outbox in lock(&self.subscribers).frames() {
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

    pub(crate) fn capture_client_input(session: &Session) -> impl Fn() -> Option<Vec<u8>> {
        let (input, receiver, _stopped) = PtyInputQueue::channel().unwrap();
        *lock(&session.input) = Some(input);
        move || {
            receiver.try_recv().ok().map(|input| match input {
                pty_io::PtyInput::Client(bytes) => bytes,
                pty_io::PtyInput::Generated(_) => panic!("expected client input"),
            })
        }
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
            working: false,
            exit: None,
            resume: None,
        }
    }
}
