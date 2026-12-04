#[cfg(target_os = "macos")]
use crate::codex_claims::CodexClaims;
use crate::{
    frame, lock,
    session::{Session, SessionEvent, ShutdownForeground, SpawnOptions},
    shell::Shell,
};
use fief_core::protocol::{
    self, ClientMessage, GridSize, HostMessage, MAX_SCROLLBACK_LINES, PROTOCOL_VERSION,
    QuitProgram, Resume, RunningProgram, SessionId, read_message, valid_program_name,
    valid_resume_line, write_message,
};
use fief_core::theme::Appearance;
use fief_external::{
    git::GitHeads, login_account::login_account, shell_integration::ShellIntegration,
};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, OpenOptions, Permissions},
    io::{self, BufReader, BufWriter},
    mem,
    net::Shutdown,
    os::{
        fd::AsRawFd,
        unix::{
            fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, PoisonError, Weak, mpsc},
    thread,
    time::{Duration, Instant},
};

const FRAME_INTERVAL: Duration = Duration::from_millis(33);
const METADATA_REFRESH_INTERVAL: Duration = Duration::from_millis(250);
const CLIPBOARD_PART_BYTES: usize = 1024 * 1024;
const ACCEPT_RETRY: Duration = Duration::from_millis(100);
const SHUTDOWN_PROBE_TIMEOUT: Duration = Duration::from_secs(1);
const SHUTDOWN_SHELL_GRACE: Duration = Duration::from_secs(2);
const SHUTDOWN_FINISH_TIMEOUT: Duration = Duration::from_secs(1);
const SHUTDOWN_EXIT_CHECK_INTERVAL: Duration = Duration::from_millis(20);
const SHUTDOWN_RESULT_FLUSH_TIMEOUT: Duration = Duration::from_millis(250);

pub fn run_default() -> io::Result<()> {
    let account = login_account()?;
    let state_dir = protocol::state_dir(&account.home);
    serve(&protocol::socket_path(&state_dir), || Shell::login(account))
}

pub fn serve(socket: &Path, shell: impl FnOnce() -> io::Result<Shell>) -> io::Result<()> {
    let executable = std::env::current_exe()?;
    let identity = protocol::executable_identity(&executable).map_err(|error| {
        io::Error::other(format!("cannot hash {}: {error}", executable.display()))
    })?;
    let dir = socket.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "socket path has no parent directory",
        )
    })?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join("host.lock"))?;
    if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
            Ok(())
        } else {
            Err(error)
        };
    }
    let shell = shell()?;
    let shell_integration = ShellIntegration::install(dir)?;
    if let Err(error) = fs::remove_file(socket)
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error);
    }
    let listener = UnixListener::bind(socket)?;
    fs::set_permissions(socket, Permissions::from_mode(0o600))?;

    let (session_metadata_refresh_requests, requests) = mpsc::sync_channel(1);
    let host = Arc::new(Host {
        identity,
        shell,
        shell_integration,
        #[cfg(target_os = "macos")]
        codex_claims: Arc::new(CodexClaims::new(session_metadata_refresh_requests.clone())),
        socket: socket.to_owned(),
        state: Mutex::new(State {
            sessions: Vec::new(),
            closing: Vec::new(),
            connections: Vec::new(),
            shutting_down: false,
            appearance: INITIAL_APPEARANCE,
        }),
        closing_changed: Condvar::new(),
        pending_metadata: Mutex::default(),
        session_metadata_refresh_requests,
    });
    let weak_host = Arc::downgrade(&host);
    let session_metadata_thread = thread::Builder::new()
        .name("session metadata refresh".into())
        .spawn(move || session_metadata_loop(weak_host, requests))?;
    drop(session_metadata_thread);
    let closing_host = host.clone();
    thread::Builder::new()
        .name("closing sessions".into())
        .spawn(move || closing_host.finish_closing_sessions())?;
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let host = host.clone();
                if let Err(error) = thread::Builder::new()
                    .name("connection".into())
                    .spawn(move || serve_connection(&host, stream))
                {
                    eprintln!("fief-host: cannot start a connection thread: {error}");
                }
            }
            Err(error) => {
                eprintln!("fief-host: accept failed: {error}");
                thread::sleep(ACCEPT_RETRY);
            }
        }
    }
    drop(lock_file);
    Ok(())
}

fn metadata_refresh_wait(
    requested: bool,
    last_started: Option<Instant>,
    now: Instant,
) -> Option<Duration> {
    requested.then(|| {
        last_started.map_or(Duration::ZERO, |started| {
            (started + METADATA_REFRESH_INTERVAL).saturating_duration_since(now)
        })
    })
}

fn session_metadata_loop(weak_host: Weak<Host>, requests: mpsc::Receiver<()>) {
    let mut requested = false;
    let mut last_started = None;
    loop {
        let timeout = {
            let Some(host) = weak_host.upgrade() else {
                break;
            };
            if metadata_refresh_wait(requested, last_started, Instant::now())
                == Some(Duration::ZERO)
            {
                requested = false;
                let pending = mem::take(&mut *lock(&host.pending_metadata));
                if !pending.is_empty() {
                    last_started = Some(Instant::now());
                    host.refresh_session_metadata(pending);
                }
            }
            #[cfg(target_os = "macos")]
            host.codex_claims.prune_closed_if_due();
            [
                metadata_refresh_wait(requested, last_started, Instant::now()),
                #[cfg(target_os = "macos")]
                host.codex_claims.time_until_check(),
            ]
            .into_iter()
            .flatten()
            .min()
        };
        let request = match timeout {
            Some(timeout) => requests.recv_timeout(timeout),
            None => requests
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        match request {
            Ok(()) => requested = true,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

struct Host {
    identity: u64,
    shell: Shell,
    shell_integration: Option<ShellIntegration>,
    #[cfg(target_os = "macos")]
    codex_claims: Arc<CodexClaims>,
    socket: PathBuf,
    state: Mutex<State>,
    closing_changed: Condvar,
    pending_metadata: Mutex<PendingMetadata>,
    session_metadata_refresh_requests: mpsc::SyncSender<()>,
}

#[derive(Default)]
struct PendingMetadata {
    all: bool,
    agent_status: HashMap<SessionId, Weak<Session>>,
}

impl PendingMetadata {
    fn is_empty(&self) -> bool {
        !self.all && self.agent_status.is_empty()
    }
}

const INITIAL_APPEARANCE: Appearance = Appearance::Dark;

struct State {
    sessions: Vec<Arc<Session>>,
    closing: Vec<ClosingSession>,
    connections: Vec<Arc<Outbox>>,
    shutting_down: bool,
    appearance: Appearance,
}

impl State {
    fn broadcast_session_changed(&self, session: &Session) {
        let info = session.info();
        for connection in &self.connections {
            connection.send(HostMessage::SessionChanged(Box::new(info.clone())));
        }
    }
}

impl Host {
    fn add_connection(&self, outbox: &Arc<Outbox>) -> bool {
        let mut state = lock(&self.state);
        if state.shutting_down {
            return false;
        }
        outbox.send(HostMessage::Sessions(
            state
                .sessions
                .iter()
                .map(|session| session.info())
                .collect(),
        ));
        state.connections.push(outbox.clone());
        true
    }

    fn remove_connection(&self, outbox: &Arc<Outbox>) {
        outbox.close();
        let mut state = lock(&self.state);
        state
            .connections
            .retain(|connection| !Arc::ptr_eq(connection, outbox));
        for session in &state.sessions {
            session.remove_subscriber(outbox);
        }
        self.exit_if_idle(&state);
    }

    fn exit_if_idle(&self, state: &State) {
        if !state.shutting_down
            && state.sessions.is_empty()
            && state.closing.is_empty()
            && state.connections.is_empty()
        {
            let _ = fs::remove_file(&self.socket);
            std::process::exit(0);
        }
    }

    fn find(&self, id: &SessionId) -> Option<Arc<Session>> {
        lock(&self.state)
            .sessions
            .iter()
            .find(|session| session.id() == id)
            .cloned()
    }

    fn handle_session_event(&self, event: SessionEvent<'_>) {
        match event {
            SessionEvent::Changed(session) => self.session_changed(session),
            SessionEvent::RequestMetadataRefresh => self.request_session_metadata_refresh(None),
            SessionEvent::RequestAgentStatusRefresh(session) => {
                self.request_session_metadata_refresh(Some(session))
            }
            SessionEvent::Remove(session) => self.remove_exited(session),
        }
    }

    fn session_changed(&self, session: &Session) {
        let state = lock(&self.state);
        if state
            .sessions
            .iter()
            .any(|registered| std::ptr::eq(&**registered, session))
        {
            state.broadcast_session_changed(session);
        }
    }

    fn request_session_metadata_refresh(&self, agent_status: Option<&Arc<Session>>) {
        let mut pending = lock(&self.pending_metadata);
        if pending.all {
            return;
        }
        let was_empty = pending.is_empty();
        match agent_status {
            Some(session) => {
                pending
                    .agent_status
                    .insert(session.id().clone(), Arc::downgrade(session));
            }
            None => pending.all = true,
        }
        if was_empty {
            let _ = self.session_metadata_refresh_requests.try_send(());
        }
    }

    fn refresh_session_metadata(&self, pending: PendingMetadata) {
        let sessions = if pending.all {
            lock(&self.state).sessions.clone()
        } else {
            pending
                .agent_status
                .into_values()
                .filter_map(|session| session.upgrade())
                .collect()
        };
        let mut heads = GitHeads::default();
        for session in sessions {
            let git_changed = pending.all && session.refresh_git(&mut heads);
            if session.refresh_agent_status() || git_changed {
                self.session_changed(&session);
            }
        }
    }

    fn with_session(&self, outbox: &Outbox, id: SessionId, action: impl FnOnce(&Session)) {
        match self.find(&id) {
            Some(session) => action(&session),
            None => outbox.send(unknown_session(id)),
        }
    }

    fn handle(self: &Arc<Self>, outbox: &Arc<Outbox>, message: ClientMessage) {
        match message {
            ClientMessage::Hello { .. } => outbox.send(HostMessage::Error {
                session: None,
                message: "Hello was already received".into(),
            }),
            ClientMessage::SetAppearance(appearance) => self.set_appearance(appearance),
            ClientMessage::Create {
                session,
                cwd,
                size,
                scrollback_lines,
                resume,
            } => self.create(outbox, session, &cwd, size, scrollback_lines, resume),
            ClientMessage::Attach { session, size } => self.attach(outbox, session, size),
            ClientMessage::Detach { session } => self.detach(outbox, session),
            ClientMessage::Input { session, bytes } => {
                self.with_session(outbox, session, |session| session.input(bytes))
            }
            ClientMessage::ForwardImagePaste { session } => {
                self.with_session(outbox, session, |session| {
                    if session.has_running_program() {
                        session.input(vec![0x16]);
                    }
                })
            }
            ClientMessage::Focus { session, focused } => {
                self.with_session(outbox, session, |session| session.focus(focused))
            }
            ClientMessage::Resize { session, size } => {
                self.with_session(outbox, session, |session| session.resize(size))
            }
            ClientMessage::Scroll { session, scroll } => {
                self.with_session(outbox, session, |session| session.scroll(scroll))
            }
            ClientMessage::ClearAboveCursor { session } => {
                self.with_session(outbox, session, |session| session.clear_above_cursor())
            }
            ClientMessage::Select { session, action } => {
                self.with_session(outbox, session, |session| session.select(action))
            }
            ClientMessage::Find {
                session,
                query,
                step,
            } => {
                let found = self
                    .find(&session)
                    .is_some_and(|session| session.find(&query, step));
                outbox.send(HostMessage::FindResult { session, found });
            }
            ClientMessage::CopySelection { session } => {
                self.with_session(outbox, session, |session| {
                    if let Some(text) = session.selection_text() {
                        outbox.send_clipboard(session.id(), &text);
                    }
                })
            }
            ClientMessage::MarkSeen { session } => self.with_session(outbox, session, |session| {
                if session.mark_seen() {
                    self.session_changed(session);
                }
            }),
            ClientMessage::Close { sessions } => self.close(outbox, sessions),
            ClientMessage::Kill { session } => self.kill(outbox, session),
            ClientMessage::CheckQuit => self.check_quit(outbox),
            ClientMessage::Shutdown { only_if_empty } => self.shutdown(outbox, only_if_empty),
        }
    }

    fn set_appearance(&self, appearance: Appearance) {
        let mut state = lock(&self.state);
        if state.appearance != appearance {
            state.appearance = appearance;
            for session in &state.sessions {
                session.set_appearance(appearance);
            }
        }
    }

    fn create(
        self: &Arc<Self>,
        outbox: &Outbox,
        id: SessionId,
        cwd: &Path,
        size: GridSize,
        scrollback_lines: u32,
        resume: Option<Resume>,
    ) {
        let mut state = lock(&self.state);
        let rejected = if state.shutting_down {
            Some("the session host is shutting down")
        } else if resume
            .as_ref()
            .is_some_and(|resume| !valid_resume_line(&resume.line))
        {
            Some("the resume line contains control characters")
        } else if resume
            .as_ref()
            .and_then(|resume| resume.program_name.as_deref())
            .is_some_and(|name| !valid_program_name(name))
        {
            Some("the resume has an invalid program name")
        } else if scrollback_lines > MAX_SCROLLBACK_LINES {
            Some("the scrollback line count exceeds the maximum")
        } else if state.sessions.iter().any(|session| session.id() == &id)
            || state
                .closing
                .iter()
                .any(|closing| closing.target.session.id() == &id)
        {
            Some("a session with this ID already exists")
        } else {
            None
        };
        if let Some(reason) = rejected {
            drop(state);
            let result = Err(reason.into());
            return outbox.send(HostMessage::Created {
                session: id,
                result,
            });
        }
        let result = Session::spawn(
            SpawnOptions {
                shell: &self.shell,
                shell_integration: self.shell_integration.as_ref(),
                #[cfg(target_os = "macos")]
                codex_claims: self.codex_claims.clone(),
                appearance: state.appearance,
                id: id.clone(),
                cwd,
                size,
                scrollback_lines,
                resume,
            },
            &|| {
                let host = self.clone();
                Box::new(move |event| host.handle_session_event(event))
            },
        )
        .map_err(|error| error.to_string())
        .map(|session| {
            state.sessions.push(session.clone());
            state.broadcast_session_changed(&session);
        });
        drop(state);
        if result.is_ok() {
            self.request_session_metadata_refresh(None);
        }
        outbox.send(HostMessage::Created {
            session: id,
            result,
        });
    }

    fn attach(&self, outbox: &Arc<Outbox>, id: SessionId, size: GridSize) {
        let Some(session) = self.find(&id) else {
            return outbox.send(unknown_session(id));
        };
        session.resize(size);
        let state = lock(&self.state);
        if !state
            .sessions
            .iter()
            .any(|registered| Arc::ptr_eq(registered, &session))
        {
            return outbox.send(unknown_session(id));
        }
        session.subscribe(outbox);
    }

    fn detach(&self, outbox: &Arc<Outbox>, id: SessionId) {
        if let Some(session) = self.find(&id) {
            session.remove_subscriber(outbox);
        }
        outbox.unsubscribe(id);
    }

    fn close(&self, outbox: &Outbox, sessions: Vec<SessionId>) {
        let mut state = lock(&self.state);
        let mut existing = Vec::new();
        let mut running = Vec::new();
        for id in sessions {
            if let Some(session) = state.sessions.iter().find(|session| session.id() == &id) {
                if let Some((program, _)) = session.running_program_for_close() {
                    running.push(RunningProgram {
                        session: id.clone(),
                        program,
                    });
                }
                existing.push(id);
            } else {
                outbox.send(unknown_session(id));
            }
        }
        if running.is_empty() {
            for id in existing {
                self.close_registered(&mut state, &id);
            }
        } else {
            outbox.send(HostMessage::CloseRefused {
                sessions: existing,
                running,
            });
        }
    }

    fn check_quit(&self, outbox: &Outbox) {
        let state = lock(&self.state);
        let running = state
            .sessions
            .iter()
            .filter_map(|session| session.running_program_for_quit())
            .collect();
        outbox.send(HostMessage::QuitPrograms(running));
    }

    fn shutdown(self: &Arc<Self>, outbox: &Outbox, only_if_empty: bool) {
        let (sessions, connections) = {
            let mut state = lock(&self.state);
            if state.shutting_down {
                return;
            }
            if only_if_empty && !state.sessions.is_empty() {
                outbox.send(HostMessage::ShutdownRefused);
                return;
            }
            state.shutting_down = true;
            (mem::take(&mut state.sessions), state.connections.clone())
        };
        let mut targets: Vec<_> = sessions.into_iter().map(ShutdownTarget::new).collect();
        self.send_final_session_info(&mut targets, &connections);
        let (remaining, flush_deadline) = {
            let mut state = lock(&self.state);
            let grace_deadline = Instant::now() + SHUTDOWN_SHELL_GRACE;
            for target in targets {
                self.begin_close(&mut state, target, grace_deadline);
            }
            let finish_deadline = grace_deadline + SHUTDOWN_FINISH_TIMEOUT;
            let (state, _) = self
                .closing_changed
                .wait_timeout_while(
                    state,
                    finish_deadline.saturating_duration_since(Instant::now()),
                    |state| !state.closing.is_empty(),
                )
                .unwrap_or_else(PoisonError::into_inner);
            let remaining = state
                .closing
                .iter()
                .flat_map(|closing| {
                    let target = &closing.target;
                    target.session.shutdown_survivors(
                        target.foreground.as_ref(),
                        target.probed_program.as_ref(),
                    )
                })
                .collect::<Vec<_>>();
            let flush_deadline = Instant::now().min(grace_deadline) + SHUTDOWN_FINISH_TIMEOUT;
            (remaining, flush_deadline)
        };
        if let Err(error) = fs::remove_file(&self.socket) {
            eprintln!(
                "fief-host: cannot remove {}: {error}",
                self.socket.display()
            );
            std::process::exit(1);
        }
        let status = if remaining.is_empty() {
            0
        } else {
            eprintln!("fief-host: shutdown timed out waiting for session processes to exit");
            1
        };
        let flush_deadline = flush_deadline.max(Instant::now() + SHUTDOWN_RESULT_FLUSH_TIMEOUT);
        let (flushed, pending) = mpsc::channel();
        for connection in connections {
            connection.finish(remaining.clone(), flushed.clone());
        }
        drop(flushed);
        let _ = pending.recv_timeout(flush_deadline.saturating_duration_since(Instant::now()));
        std::process::exit(status);
    }

    fn send_final_session_info(
        self: &Arc<Self>,
        targets: &mut [ShutdownTarget],
        connections: &[Arc<Outbox>],
    ) {
        let deadline = Instant::now() + SHUTDOWN_PROBE_TIMEOUT;
        let (ready, results) = mpsc::channel();
        for (index, target) in targets.iter().enumerate() {
            if Instant::now() >= deadline {
                break;
            }
            let (host, session, ready) = (self.clone(), target.session.clone(), ready.clone());
            if let Err(error) = thread::Builder::new()
                .name("final session probe".into())
                .spawn(move || {
                    let (group, info) = session
                        .probe_final_info(&|event| host.handle_session_event(event), deadline);
                    let _ = ready.send((index, group, info));
                })
            {
                eprintln!("fief-host: cannot start a final session probe: {error}");
            }
        }
        drop(ready);
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            let Ok((index, group, info)) = results.recv_timeout(remaining) else {
                break;
            };
            targets[index].probed_program = group.zip(info.process.clone());
            for connection in connections {
                connection.send(HostMessage::FinalSessionInfo(Box::new(info.clone())));
            }
        }
    }

    fn kill(&self, outbox: &Outbox, id: SessionId) {
        if !self.close_registered(&mut lock(&self.state), &id) {
            outbox.send(unknown_session(id));
        }
    }

    fn close_registered(&self, state: &mut State, id: &SessionId) -> bool {
        let Some(index) = state.sessions.iter().position(|session| session.id() == id) else {
            return false;
        };
        let session = state.sessions.remove(index);
        let target = ShutdownTarget::new(session.clone());
        self.begin_close(state, target, Instant::now() + SHUTDOWN_SHELL_GRACE);
        self.unregister(state, &session);
        true
    }

    fn remove_exited(&self, exited: &Session) {
        let mut state = lock(&self.state);
        if let Some(index) = state
            .sessions
            .iter()
            .position(|session| std::ptr::eq(&**session, exited))
        {
            let session = state.sessions.remove(index);
            session.close();
            self.unregister(&state, &session);
            self.exit_if_idle(&state);
        }
    }

    fn unregister(&self, state: &State, session: &Session) {
        session.unsubscribe_all();
        for connection in &state.connections {
            connection.send(HostMessage::SessionRemoved(session.id().clone()));
        }
    }

    fn begin_close(&self, state: &mut State, target: ShutdownTarget, force_at: Instant) {
        target.session.close();
        state.closing.push(ClosingSession {
            target,
            force_at: Some(force_at),
        });
        self.closing_changed.notify_all();
    }

    fn finish_closing_sessions(&self) {
        let mut state = lock(&self.state);
        loop {
            let now = Instant::now();
            let count = state.closing.len();
            state.closing.retain_mut(|closing| !closing.advance(now));
            if state.closing.len() != count {
                self.exit_if_idle(&state);
                self.closing_changed.notify_all();
            }
            state = if state.closing.is_empty() {
                self.closing_changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner)
            } else {
                let delay = state
                    .closing
                    .iter()
                    .filter_map(|closing| closing.force_at)
                    .map(|deadline| deadline.saturating_duration_since(Instant::now()))
                    .fold(SHUTDOWN_EXIT_CHECK_INTERVAL, Duration::min);
                self.closing_changed
                    .wait_timeout(state, delay)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            };
        }
    }
}

struct ShutdownTarget {
    session: Arc<Session>,
    foreground: Option<ShutdownForeground>,
    probed_program: Option<(libc::pid_t, String)>,
}

impl ShutdownTarget {
    fn new(session: Arc<Session>) -> Self {
        Self {
            foreground: session.foreground_for_shutdown(),
            session,
            probed_program: None,
        }
    }
}

struct ClosingSession {
    target: ShutdownTarget,
    force_at: Option<Instant>,
}

impl ClosingSession {
    fn advance(&mut self, now: Instant) -> bool {
        let foreground_exited = match &mut self.target.foreground {
            None => true,
            Some(ShutdownForeground::Group(group)) => {
                let found = unsafe { libc::killpg(*group, 0) };
                found != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            }
            #[cfg(target_os = "macos")]
            Some(ShutdownForeground::Processes(processes)) => {
                processes.retain(|process| process.running_name().is_some());
                processes.is_empty()
            }
        };
        if foreground_exited {
            self.target.foreground = None;
        }
        if self.target.foreground.is_none() && self.target.session.shell_has_exited() {
            return true;
        }
        if self.force_at.is_some_and(|deadline| deadline <= now) {
            self.force_at = None;
            self.target.session.signal_shell(libc::SIGKILL);
            match &self.target.foreground {
                None => {}
                Some(ShutdownForeground::Group(group)) => {
                    unsafe { libc::killpg(*group, libc::SIGKILL) };
                }
                #[cfg(target_os = "macos")]
                Some(ShutdownForeground::Processes(processes)) => {
                    for process in processes {
                        process.force_kill();
                    }
                }
            }
        }
        false
    }
}

fn unknown_session(id: SessionId) -> HostMessage {
    let message = format!("unknown session {id}");
    HostMessage::Error {
        session: Some(id),
        message,
    }
}

fn clipboard_parts(session: &SessionId, mut text: &str) -> Vec<HostMessage> {
    let mut parts = Vec::new();
    while text.len() > CLIPBOARD_PART_BYTES {
        let (part, rest) = text.split_at(text.floor_char_boundary(CLIPBOARD_PART_BYTES));
        parts.push(HostMessage::ClipboardPart {
            session: session.clone(),
            text: part.to_owned(),
            last: false,
        });
        text = rest;
    }
    parts.push(HostMessage::ClipboardPart {
        session: session.clone(),
        text: text.to_owned(),
        last: true,
    });
    parts
}

enum Outgoing {
    Message(HostMessage),
    Subscribe(Arc<Session>),
    Unsubscribe(SessionId),
    ShutdownFinished(Vec<QuitProgram>, mpsc::Sender<()>),
}

#[derive(Default)]
struct Pending {
    items: Vec<Outgoing>,
    dirty: HashSet<SessionId>,
    closed: bool,
    finishing: bool,
}

/// Work queued for one connection's writer thread.
#[derive(Default)]
pub(crate) struct Outbox {
    pending: Mutex<Pending>,
    ready: Condvar,
}

impl Outbox {
    pub(crate) fn subscribe(&self, session: Arc<Session>) {
        self.push(Outgoing::Subscribe(session));
    }

    pub(crate) fn unsubscribe(&self, id: SessionId) {
        self.push(Outgoing::Unsubscribe(id));
    }

    pub(crate) fn send(&self, message: HostMessage) {
        self.push(Outgoing::Message(message));
    }

    pub(crate) fn send_clipboard(&self, session: &SessionId, text: &str) {
        let parts = clipboard_parts(session, text);
        let mut pending = lock(&self.pending);
        if !pending.closed && !pending.finishing {
            pending
                .items
                .extend(parts.into_iter().map(Outgoing::Message));
            self.ready.notify_one();
        }
    }

    fn push(&self, item: Outgoing) {
        let mut pending = lock(&self.pending);
        if !pending.closed && !pending.finishing {
            pending.items.push(item);
            self.ready.notify_one();
        }
    }

    pub(crate) fn mark_dirty(&self, id: &SessionId) {
        let mut pending = lock(&self.pending);
        if !pending.closed && !pending.finishing && !pending.dirty.contains(id) {
            pending.dirty.insert(id.clone());
            self.ready.notify_one();
        }
    }

    fn close(&self) {
        let mut pending = lock(&self.pending);
        pending.closed = true;
        pending.items.clear();
        pending.dirty.clear();
        self.ready.notify_one();
    }

    fn finish(&self, remaining: Vec<QuitProgram>, flushed: mpsc::Sender<()>) {
        let mut pending = lock(&self.pending);
        if !pending.closed {
            pending.finishing = true;
            pending.dirty.clear();
            pending
                .items
                .push(Outgoing::ShutdownFinished(remaining, flushed));
        }
        self.ready.notify_one();
    }

    fn next(
        &self,
        subscriptions: &HashMap<SessionId, Subscription>,
    ) -> Option<(Vec<Outgoing>, HashSet<SessionId>)> {
        let mut pending = lock(&self.pending);
        loop {
            if pending.closed {
                return None;
            }
            let now = Instant::now();
            let ready_at = |id: &SessionId| {
                subscriptions
                    .get(id)
                    .map_or(now, |subscription| subscription.pacing.ready_at(now))
            };
            let deadline = pending.dirty.iter().map(ready_at).min();
            if !pending.items.is_empty() || deadline == Some(now) {
                let items = mem::take(&mut pending.items);
                let mut dirty: HashSet<_> =
                    pending.dirty.extract_if(|id| ready_at(id) == now).collect();
                for item in &items {
                    match item {
                        Outgoing::Message(message) => {
                            if let Some(id) = frame_before_message(message)
                                && let Some(id) = pending.dirty.take(id)
                            {
                                dirty.insert(id);
                            }
                        }
                        Outgoing::Unsubscribe(id) => {
                            pending.dirty.remove(id);
                        }
                        _ => {}
                    }
                }
                return Some((items, dirty));
            }
            if pending.finishing {
                return None;
            }
            pending = match deadline {
                Some(deadline) => {
                    self.ready
                        .wait_timeout(pending, deadline.saturating_duration_since(Instant::now()))
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
                None => self
                    .ready
                    .wait(pending)
                    .unwrap_or_else(PoisonError::into_inner),
            };
        }
    }
}

fn frame_before_message(message: &HostMessage) -> Option<&SessionId> {
    match message {
        HostMessage::FindResult { session, .. } | HostMessage::ClipboardPart { session, .. } => {
            Some(session)
        }
        _ => None,
    }
}

fn serve_connection(host: &Arc<Host>, stream: UnixStream) {
    let outbox = Arc::new(Outbox::default());
    let _ = run_connection(host, &outbox, stream);
    host.remove_connection(&outbox);
}

fn run_connection(host: &Arc<Host>, outbox: &Arc<Outbox>, stream: UnixStream) -> io::Result<()> {
    let mut writer = BufWriter::new(stream.try_clone()?);
    let mut reader = BufReader::new(stream);
    let version = match read_message(&mut reader)? {
        ClientMessage::Hello { version } => version,
        _ => {
            let message = "the first message must be Hello".to_owned();
            return write_message(
                &mut writer,
                &HostMessage::Error {
                    session: None,
                    message,
                },
            );
        }
    };
    write_message(
        &mut writer,
        &HostMessage::Hello {
            version: PROTOCOL_VERSION,
        },
    )?;
    if version != PROTOCOL_VERSION {
        let message = format!(
            "protocol version {version} is not supported; the host uses version {PROTOCOL_VERSION}"
        );
        return write_message(
            &mut writer,
            &HostMessage::Error {
                session: None,
                message,
            },
        );
    }
    write_message(
        &mut writer,
        &HostMessage::Identity {
            executable: host.identity,
        },
    )?;
    if !host.add_connection(outbox) {
        return write_message(&mut writer, &HostMessage::ShuttingDown);
    }
    let writer_outbox = outbox.clone();
    thread::Builder::new()
        .name("connection writer".into())
        .spawn(move || write_loop(&writer_outbox, writer))?;
    loop {
        host.handle(outbox, protocol::read_client_message(&mut reader)?);
    }
}

#[derive(Default)]
struct FramePacing {
    next_send: Option<Instant>,
}

impl FramePacing {
    fn ready_at(&self, now: Instant) -> Instant {
        self.next_send.map_or(now, |next_send| next_send.max(now))
    }

    fn record_send(&mut self, now: Instant) {
        self.next_send = Some(now + FRAME_INTERVAL);
    }
}

struct Subscription {
    session: Arc<Session>,
    sent: Option<frame::Sent>,
    pacing: FramePacing,
}

impl Subscription {
    fn write_frames(&mut self, writer: &mut BufWriter<UnixStream>) -> io::Result<()> {
        for frame in self.session.frames(&mut self.sent) {
            protocol::write_frame(writer, frame)?;
            self.pacing.record_send(Instant::now());
        }
        Ok(())
    }
}

fn write_loop(outbox: &Outbox, mut writer: BufWriter<UnixStream>) {
    let mut subscriptions = HashMap::new();
    while let Some((items, dirty)) = outbox.next(&subscriptions) {
        if write_pending(&mut writer, &mut subscriptions, items, dirty).is_err() {
            outbox.close();
            let _ = writer.get_ref().shutdown(Shutdown::Both);
            return;
        }
    }
}

fn write_pending(
    writer: &mut BufWriter<UnixStream>,
    subscriptions: &mut HashMap<SessionId, Subscription>,
    items: Vec<Outgoing>,
    mut dirty: HashSet<SessionId>,
) -> io::Result<()> {
    for item in items {
        match item {
            Outgoing::Message(message) => {
                if let Some(id) = frame_before_message(&message)
                    && dirty.remove(id)
                    && let Some(subscription) = subscriptions.get_mut(id)
                {
                    subscription.write_frames(writer)?;
                }
                write_message(writer, &message)?;
            }
            Outgoing::Subscribe(session) => {
                dirty.insert(session.id().clone());
                subscriptions.insert(
                    session.id().clone(),
                    Subscription {
                        session,
                        sent: None,
                        pacing: FramePacing::default(),
                    },
                );
            }
            Outgoing::Unsubscribe(id) => {
                dirty.remove(&id);
                subscriptions.remove(&id);
            }
            Outgoing::ShutdownFinished(remaining, flushed) => {
                let message = if remaining.is_empty() {
                    HostMessage::ShutdownComplete
                } else {
                    HostMessage::ShutdownIncomplete(remaining)
                };
                write_message(writer, &message)?;
                drop(flushed);
                return Ok(());
            }
        }
    }
    for id in dirty {
        if let Some(subscription) = subscriptions.get_mut(&id) {
            subscription.write_frames(writer)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_frame_and_first_change_after_idle_are_ready_immediately() {
        let start = Instant::now();
        let mut pacing = FramePacing::default();
        assert_eq!(pacing.ready_at(start), start);

        pacing.record_send(start);
        let after_idle = start + Duration::from_secs(1);
        assert_eq!(pacing.ready_at(after_idle), after_idle);
    }

    #[test]
    fn rapid_changes_share_the_deadline_from_the_last_frame_send() {
        let start = Instant::now();
        let mut pacing = FramePacing::default();
        pacing.record_send(start);
        let deadline = start + Duration::from_millis(33);

        for elapsed in [0, 5, 32, 33] {
            assert_eq!(
                pacing.ready_at(start + Duration::from_millis(elapsed)),
                deadline
            );
        }

        pacing.record_send(deadline);
        assert_eq!(
            pacing.ready_at(deadline + Duration::from_millis(1)),
            deadline + Duration::from_millis(33)
        );
    }

    #[test]
    fn a_busy_session_does_not_delay_a_different_session() {
        let start = Instant::now();
        let mut busy = FramePacing::default();
        let mut quiet = FramePacing::default();
        busy.record_send(start);

        let now = start + Duration::from_millis(10);
        assert_eq!(quiet.ready_at(now), now);
        quiet.record_send(now);
        assert_eq!(busy.ready_at(now), start + Duration::from_millis(33));
        assert_eq!(quiet.ready_at(now), now + Duration::from_millis(33));
    }

    #[test]
    fn metadata_refresh_waits_only_for_a_pending_request_and_uses_the_previous_start() {
        let start = Instant::now();
        assert_eq!(metadata_refresh_wait(false, None, start), None);
        assert_eq!(
            metadata_refresh_wait(true, None, start),
            Some(Duration::ZERO)
        );

        for (elapsed, remaining) in [(0, 250), (100, 150), (249, 1), (250, 0), (400, 0)] {
            let now = start + Duration::from_millis(elapsed);
            assert_eq!(metadata_refresh_wait(false, Some(start), now), None);
            assert_eq!(
                metadata_refresh_wait(true, Some(start), now),
                Some(Duration::from_millis(remaining))
            );
        }
    }

    #[test]
    fn final_shutdown_message_reports_survivors_and_completes_when_none_remain() {
        let survivor = QuitProgram {
            program: "sleep".into(),
            cwd: Some("/work".into()),
        };
        for (remaining, expected) in [
            (vec![], HostMessage::ShutdownComplete),
            (
                vec![survivor.clone()],
                HostMessage::ShutdownIncomplete(vec![survivor]),
            ),
        ] {
            let outbox = Outbox::default();
            let (writer, mut reader) = UnixStream::pair().unwrap();
            let (flushed, pending) = mpsc::channel();
            outbox.finish(remaining, flushed);
            write_loop(&outbox, BufWriter::new(writer));
            assert_eq!(
                read_message::<_, HostMessage>(&mut reader).unwrap(),
                expected
            );
            assert_eq!(pending.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        }
    }

    #[test]
    fn clipboard_text_is_split_at_character_boundaries() {
        let session = SessionId("copy".into());
        for (text, expected_lengths) in [
            (String::new(), vec![0]),
            ("short".into(), vec![5]),
            ("a".repeat(CLIPBOARD_PART_BYTES), vec![CLIPBOARD_PART_BYTES]),
            (
                "a".repeat(CLIPBOARD_PART_BYTES + 1),
                vec![CLIPBOARD_PART_BYTES, 1],
            ),
            (
                format!("{}界z", "a".repeat(CLIPBOARD_PART_BYTES - 1)),
                vec![CLIPBOARD_PART_BYTES - 1, 4],
            ),
        ] {
            let parts = clipboard_parts(&session, &text);
            assert_eq!(parts.len(), expected_lengths.len());
            let mut joined = String::new();
            for (index, part) in parts.into_iter().enumerate() {
                let HostMessage::ClipboardPart {
                    session: part_session,
                    text,
                    last,
                } = part
                else {
                    panic!("expected a clipboard part");
                };
                assert_eq!(part_session, session);
                assert_eq!(text.len(), expected_lengths[index]);
                assert_eq!(last, index + 1 == expected_lengths.len());
                joined.push_str(&text);
            }
            assert_eq!(joined, text);
        }
    }

    #[test]
    fn each_clipboard_part_fits_when_the_text_exceeds_the_message_limit() {
        let session = SessionId("copy".into());
        let text = "a".repeat(protocol::MAX_MESSAGE_BYTES + 1);
        for part in clipboard_parts(&session, &text) {
            write_message(&mut io::sink(), &part).unwrap();
        }
    }
}
