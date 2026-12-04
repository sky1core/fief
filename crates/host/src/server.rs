#[cfg(target_os = "macos")]
use crate::codex_claims::CodexClaims;
use crate::{
    frame, lock,
    session::{Session, SessionEvent, ShutdownForeground, SpawnOptions},
    shell::Shell,
};
use fief_core::protocol::{
    self, ClientMessage, GridSize, HostMessage, MAX_SCROLLBACK_LINES, PROTOCOL_VERSION,
    QuitProgram, RefreshRate, Resume, RunningProgram, SessionId, SessionInfo, read_message,
    valid_program_name, valid_resume_line, write_message,
};
use fief_core::theme::Appearance;
use fief_external::{
    git::GitHeads, login_account::login_account, shell_integration::ShellIntegration,
};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, OpenOptions, Permissions},
    io::{self, BufReader, BufWriter, Write},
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
    sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, Weak, mpsc},
    thread,
    time::{Duration, Instant},
};

const METADATA_REFRESH_INTERVAL: Duration = Duration::from_millis(250);
const INTERACTIVE_FRAME_WINDOW: Duration = Duration::from_secs(1);
const INTERACTIVE_FRAME_INTERVAL: Duration = RefreshRate::Hz60.interval();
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
    let mut heads = GitHeads::default();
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
                    host.refresh_session_metadata(pending, &mut heads);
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
        if !self.connections.is_empty() {
            let change = Arc::new(SessionChange::new(session.info()));
            for connection in &self.connections {
                connection.push(Outgoing::SessionChanged(change.clone()));
            }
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

    fn refresh_session_metadata(&self, pending: PendingMetadata, heads: &mut GitHeads) {
        let sessions = if pending.all {
            lock(&self.state).sessions.clone()
        } else {
            pending
                .agent_status
                .into_values()
                .filter_map(|session| session.upgrade())
                .collect()
        };
        if pending.all {
            heads.begin_round();
        }
        for session in sessions {
            let git_changed = pending.all && session.refresh_git(heads);
            if session.refresh_agent_status(pending.all) || git_changed {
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
            ClientMessage::SetRefreshRate(rate) => outbox.set_refresh_rate(rate),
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
        let host = self.clone();
        Self::send_final_session_info(&mut targets, &connections, move |session, deadline| {
            session.probe_final_info(&|event| host.handle_session_event(event), deadline)
        });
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
        targets: &mut [ShutdownTarget],
        connections: &[Arc<Outbox>],
        probe: impl Fn(&Arc<Session>, Instant) -> (Option<libc::pid_t>, SessionInfo)
        + Clone
        + Send
        + 'static,
    ) {
        let deadline = Instant::now() + SHUTDOWN_PROBE_TIMEOUT;
        let (ready, results) = mpsc::channel();
        for (index, target) in targets.iter().enumerate() {
            if Instant::now() >= deadline {
                break;
            }
            let (probe, session, ready) = (probe.clone(), target.session.clone(), ready.clone());
            if let Err(error) = thread::Builder::new()
                .name("final session probe".into())
                .spawn(move || {
                    let (group, info) = probe(&session, deadline);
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

struct SessionChange {
    message: HostMessage,
    encoded: OnceLock<io::Result<Vec<u8>>>,
}

impl SessionChange {
    fn new(info: SessionInfo) -> Self {
        Self {
            message: HostMessage::SessionChanged(Box::new(info)),
            encoded: OnceLock::new(),
        }
    }

    fn append_to(&self, batch: &mut Vec<u8>) -> io::Result<()> {
        let encoded = self.encoded.get_or_init(|| {
            let mut wire = Vec::new();
            protocol::append_host_message(&mut wire, &self.message)?;
            Ok(wire)
        });
        batch.extend_from_slice(
            encoded
                .as_ref()
                .map_err(|error| io::Error::new(error.kind(), error.to_string()))?,
        );
        Ok(())
    }
}

enum Outgoing {
    Message(HostMessage),
    SessionChanged(Arc<SessionChange>),
    Subscribe {
        session: Arc<Session>,
        interaction_revision: u64,
    },
    Unsubscribe(SessionId),
    ShutdownFinished(Vec<QuitProgram>, mpsc::Sender<()>),
}

#[derive(Default)]
struct Pending {
    items: Vec<Outgoing>,
    dirty: HashSet<SessionId>,
    refresh_rate: RefreshRate,
    closed: bool,
    finishing: bool,
}

impl Pending {
    fn take_ready(
        &mut self,
        now: Instant,
        subscriptions: &HashMap<SessionId, Subscription>,
        dirty: &mut HashSet<SessionId>,
    ) -> Result<Vec<Outgoing>, Option<Instant>> {
        let interval = self.refresh_rate.interval();
        let mut send_all_frames = self.items.iter().any(|item| match item {
            Outgoing::Subscribe { .. } => true,
            Outgoing::Message(message) => {
                frame_before_message(message).is_some_and(|id| self.dirty.contains(id))
            }
            _ => false,
        });
        if !send_all_frames {
            let mut deadline: Option<Instant> = None;
            dirty.extend(self.dirty.extract_if(|id| {
                if send_all_frames {
                    return true;
                }
                let Some(subscription) = subscriptions.get(id) else {
                    return true;
                };
                if subscription.pacing.regular_due(now, interval) {
                    send_all_frames = true;
                    return true;
                }
                let ready_at = subscription.ready_at(now, interval);
                if ready_at == now {
                    return true;
                }
                deadline = Some(deadline.map_or(ready_at, |earliest| earliest.min(ready_at)));
                false
            }));
            if !send_all_frames && self.items.is_empty() && dirty.is_empty() {
                return Err(deadline);
            }
        }
        if send_all_frames {
            dirty.extend(self.dirty.drain());
        }
        let items = mem::take(&mut self.items);
        for item in &items {
            if let Outgoing::Unsubscribe(id) = item {
                self.dirty.remove(id);
            }
        }
        Ok(items)
    }
}

/// Work queued for one connection's writer thread.
#[derive(Default)]
pub(crate) struct Outbox {
    pending: Mutex<Pending>,
    ready: Condvar,
}

impl Outbox {
    fn set_refresh_rate(&self, rate: RefreshRate) {
        let mut pending = lock(&self.pending);
        if pending.refresh_rate != rate {
            pending.refresh_rate = rate;
            self.ready.notify_one();
        }
    }

    pub(crate) fn subscribe(&self, session: Arc<Session>) {
        self.push(Outgoing::Subscribe {
            interaction_revision: session.interaction_revision(),
            session,
        });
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

    pub(crate) fn mark_interactive(&self, id: &SessionId, changed: bool) {
        let mut pending = lock(&self.pending);
        if !pending.closed && !pending.finishing {
            if changed && !pending.dirty.contains(id) {
                pending.dirty.insert(id.clone());
            }
            if pending.dirty.contains(id) {
                self.ready.notify_one();
            }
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
        dirty: &mut HashSet<SessionId>,
    ) -> Option<Vec<Outgoing>> {
        let mut pending = lock(&self.pending);
        loop {
            if pending.closed {
                return None;
            }
            let now = Instant::now();
            let deadline = match pending.take_ready(now, subscriptions, dirty) {
                Ok(items) => return Some(items),
                Err(deadline) => deadline,
            };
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
    let writer = writer.into_inner().map_err(|error| error.into_error())?;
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
    last_send: Option<Instant>,
    sent_interaction_revision: u64,
    interactive_until: Option<Instant>,
}

impl FramePacing {
    fn regular_due(&self, now: Instant, interval: Duration) -> bool {
        self.last_send.is_none_or(|sent| sent + interval <= now)
    }

    fn ready_at(&self, now: Instant, interval: Duration, interaction_revision: u64) -> Instant {
        if self.sent_interaction_revision != interaction_revision {
            return now;
        }
        let Some(sent) = self.last_send else {
            return now;
        };
        if let Some(until) = self.interactive_until
            && now < until
        {
            let interactive_ready = (sent + interval.min(INTERACTIVE_FRAME_INTERVAL)).max(now);
            if interactive_ready < until {
                return interactive_ready;
            }
        }
        (sent + interval).max(now)
    }

    fn record_send(&mut self, now: Instant, interaction_revision: u64) {
        self.last_send = Some(now);
        if self.sent_interaction_revision != interaction_revision {
            self.sent_interaction_revision = interaction_revision;
            self.interactive_until = Some(now + INTERACTIVE_FRAME_WINDOW);
        }
    }
}

struct Subscription {
    session: Arc<Session>,
    sent: Option<frame::Sent>,
    pacing: FramePacing,
}

impl Subscription {
    fn ready_at(&self, now: Instant, interval: Duration) -> Instant {
        self.pacing
            .ready_at(now, interval, self.session.interaction_revision())
    }

    fn append_frames(&mut self, batch: &mut Vec<u8>) -> io::Result<Option<u64>> {
        let (frames, interaction_revision) = self.session.frames(&mut self.sent);
        if frames.is_empty() {
            return Ok(None);
        }
        for frame in frames {
            protocol::append_host_message(batch, &HostMessage::Frame(frame))?;
        }
        Ok(Some(interaction_revision))
    }
}

fn write_loop(outbox: &Outbox, mut writer: UnixStream) {
    let mut subscriptions = HashMap::new();
    let mut dirty = HashSet::new();
    let mut sent = Vec::new();
    let mut batch = Vec::new();
    while let Some(items) = outbox.next(&subscriptions, &mut dirty) {
        if write_pending(
            &mut writer,
            &mut subscriptions,
            items,
            &mut dirty,
            &mut sent,
            &mut batch,
            Instant::now,
        )
        .is_err()
        {
            outbox.close();
            let _ = writer.shutdown(Shutdown::Both);
            return;
        }
    }
}

fn write_pending(
    writer: &mut impl Write,
    subscriptions: &mut HashMap<SessionId, Subscription>,
    items: Vec<Outgoing>,
    dirty: &mut HashSet<SessionId>,
    sent: &mut Vec<(SessionId, u64)>,
    batch: &mut Vec<u8>,
    now: impl Fn() -> Instant,
) -> io::Result<()> {
    let result = append_pending(batch, subscriptions, items, dirty, sent);
    if !batch.is_empty() {
        writer.write_all(batch)?;
        writer.flush()?;
        batch.clear();
        if !sent.is_empty() {
            let now = now();
            for (id, interaction_revision) in sent.drain(..) {
                subscriptions
                    .get_mut(&id)
                    .unwrap()
                    .pacing
                    .record_send(now, interaction_revision);
            }
        }
    }
    batch.shrink_to(2 * CLIPBOARD_PART_BYTES);
    drop(result?);
    Ok(())
}

fn append_pending(
    batch: &mut Vec<u8>,
    subscriptions: &mut HashMap<SessionId, Subscription>,
    items: Vec<Outgoing>,
    dirty: &mut HashSet<SessionId>,
    sent: &mut Vec<(SessionId, u64)>,
) -> io::Result<Option<mpsc::Sender<()>>> {
    for item in items {
        match item {
            Outgoing::Message(message) => {
                if let Some(id) = frame_before_message(&message)
                    && dirty.remove(id)
                    && let Some(subscription) = subscriptions.get_mut(id)
                    && let Some(interaction_revision) = subscription.append_frames(batch)?
                {
                    sent.push((id.clone(), interaction_revision));
                }
                protocol::append_host_message(batch, &message)?;
            }
            Outgoing::SessionChanged(change) => change.append_to(batch)?,
            Outgoing::Subscribe {
                session,
                interaction_revision,
            } => {
                sent.retain(|(id, _)| id != session.id());
                dirty.insert(session.id().clone());
                subscriptions.insert(
                    session.id().clone(),
                    Subscription {
                        session,
                        sent: None,
                        pacing: FramePacing {
                            sent_interaction_revision: interaction_revision,
                            ..FramePacing::default()
                        },
                    },
                );
            }
            Outgoing::Unsubscribe(id) => {
                dirty.remove(&id);
                sent.retain(|(sent_id, _)| *sent_id != id);
                subscriptions.remove(&id);
            }
            Outgoing::ShutdownFinished(remaining, flushed) => {
                let message = if remaining.is_empty() {
                    HostMessage::ShutdownComplete
                } else {
                    HostMessage::ShutdownIncomplete(remaining)
                };
                protocol::append_host_message(batch, &message)?;
                dirty.clear();
                return Ok(Some(flushed));
            }
        }
    }
    for id in dirty.drain() {
        if let Some(subscription) = subscriptions.get_mut(&id)
            && let Some(interaction_revision) = subscription.append_frames(batch)?
        {
            sent.push((id, interaction_revision));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_busy_session_does_not_delay_a_different_session() {
        let start = Instant::now();
        let busy_id = SessionId("busy".into());
        let quiet_id = SessionId("quiet".into());
        let subscriptions = HashMap::from([
            (busy_id.clone(), subscription(&busy_id, start)),
            (
                quiet_id.clone(),
                subscription(&quiet_id, start - Duration::from_secs(1)),
            ),
        ]);
        let now = start + Duration::from_millis(10);
        let mut pending = Pending {
            dirty: HashSet::from([busy_id.clone(), quiet_id.clone()]),
            ..Pending::default()
        };
        let mut dirty = HashSet::new();
        assert!(
            pending
                .take_ready(now, &subscriptions, &mut dirty)
                .unwrap()
                .is_empty()
        );
        assert_eq!(dirty, HashSet::from([busy_id, quiet_id]));
        assert!(pending.dirty.is_empty());
    }

    #[derive(Default)]
    struct RecordingWriter {
        bytes: Vec<u8>,
        writes: usize,
        flushes: Vec<usize>,
    }

    impl Write for RecordingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            self.bytes.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes.push(self.bytes.len());
            Ok(())
        }
    }

    fn subscription(id: &SessionId, last_send: Instant) -> Subscription {
        let session = crate::session::tests::session(
            id.clone(),
            -1,
            None,
            UnixStream::pair().unwrap().0,
            GridSize {
                cols: 20,
                rows: 5,
                cell_width: 8,
                cell_height: 16,
            },
        );
        let mut sent = None;
        let (frames, interaction_revision) = session.frames(&mut sent);
        assert_eq!(frames.len(), 1);
        let mut pacing = FramePacing::default();
        pacing.record_send(last_send, interaction_revision);
        Subscription {
            session,
            sent,
            pacing,
        }
    }

    fn host_with(session: &Arc<Session>) -> Arc<Host> {
        let (session_metadata_refresh_requests, _) = mpsc::sync_channel(1);
        Arc::new(Host {
            identity: 0,
            shell: Shell::new("/bin/sh", Vec::new(), Vec::new()),
            shell_integration: None,
            #[cfg(target_os = "macos")]
            codex_claims: Arc::new(CodexClaims::new(session_metadata_refresh_requests.clone())),
            socket: PathBuf::new(),
            state: Mutex::new(State {
                sessions: vec![session.clone()],
                closing: Vec::new(),
                connections: Vec::new(),
                shutting_down: false,
                appearance: Appearance::Dark,
            }),
            closing_changed: Condvar::new(),
            pending_metadata: Mutex::default(),
            session_metadata_refresh_requests,
        })
    }

    fn frames_at(
        outbox: &Outbox,
        subscriptions: &mut HashMap<SessionId, Subscription>,
        now: Instant,
    ) -> Result<Vec<protocol::Frame>, Option<Instant>> {
        let mut dirty = HashSet::new();
        let items = lock(&outbox.pending).take_ready(now, subscriptions, &mut dirty)?;
        let mut wire = Vec::new();
        write_pending(
            &mut wire,
            subscriptions,
            items,
            &mut dirty,
            &mut Vec::new(),
            &mut Vec::new(),
            || now,
        )
        .unwrap();
        let mut wire = wire.as_slice();
        let mut frames = Vec::new();
        while !wire.is_empty() {
            let HostMessage::Frame(frame) = protocol::read_host_message(&mut wire).unwrap() else {
                panic!("expected a frame");
            };
            frames.push(frame);
        }
        Ok(frames)
    }

    #[test]
    fn continuous_output_uses_each_rate_and_output_after_idle_is_immediate() {
        use crate::session::tests::emulate_output;

        for (rate, nanos) in [
            (None, 100_000_000),
            (Some(RefreshRate::Hz60), 16_666_667),
            (Some(RefreshRate::Hz30), 33_333_334),
            (Some(RefreshRate::Hz15), 66_666_667),
            (Some(RefreshRate::Hz10), 100_000_000),
            (Some(RefreshRate::Hz5), 200_000_000),
        ] {
            let start = Instant::now();
            let interval = Duration::from_nanos(nanos);
            let id = SessionId("output".into());
            let session = subscription(&id, start).session;
            let host = host_with(&session);
            let outbox = Arc::new(Outbox::default());
            if let Some(rate) = rate {
                host.handle(&outbox, ClientMessage::SetRefreshRate(rate));
            }
            session.subscribe(&outbox);
            let mut subscriptions = HashMap::new();
            assert!(frames_at(&outbox, &mut subscriptions, start).unwrap()[0].full);

            for tick in 1..=3 {
                let deadline = start + interval * tick;
                emulate_output(&session, b"x");
                assert_eq!(
                    frames_at(
                        &outbox,
                        &mut subscriptions,
                        deadline - Duration::from_nanos(1)
                    ),
                    Err(Some(deadline)),
                );
                emulate_output(&session, b"y");
                let frames = frames_at(&outbox, &mut subscriptions, deadline).unwrap();
                assert_eq!(frames.len(), 1);
                let text: String = frames[0].lines[0]
                    .cells
                    .iter()
                    .map(|cell| cell.ch)
                    .collect();
                assert!(text.starts_with(&"xy".repeat(tick as usize)), "{text:?}");
            }

            let after_idle = start + Duration::from_secs(1);
            emulate_output(&session, b"z");
            assert_eq!(
                frames_at(&outbox, &mut subscriptions, after_idle)
                    .unwrap()
                    .len(),
                1
            );
        }
    }

    #[test]
    fn connection_rates_are_independent_and_changes_apply_to_pending_frames() {
        use crate::session::tests::emulate_output;

        let start = Instant::now();
        let id = SessionId("shared".into());
        let session = subscription(&id, start).session;
        let host = host_with(&session);
        let slow = Arc::new(Outbox::default());
        let faster = Arc::new(Outbox::default());
        host.handle(&slow, ClientMessage::SetRefreshRate(RefreshRate::Hz5));
        host.handle(&faster, ClientMessage::SetRefreshRate(RefreshRate::Hz30));
        session.subscribe(&slow);
        session.subscribe(&faster);
        let mut slow_subscriptions = HashMap::new();
        let mut faster_subscriptions = HashMap::new();
        frames_at(&slow, &mut slow_subscriptions, start).unwrap();
        frames_at(&faster, &mut faster_subscriptions, start).unwrap();

        emulate_output(&session, b"one");
        let next = start + Duration::from_nanos(33_333_334);
        assert_eq!(
            frames_at(&slow, &mut slow_subscriptions, next),
            Err(Some(start + Duration::from_millis(200)))
        );
        assert_eq!(
            frames_at(&faster, &mut faster_subscriptions, next)
                .unwrap()
                .len(),
            1
        );
        host.handle(&slow, ClientMessage::SetRefreshRate(RefreshRate::Hz60));
        assert_eq!(
            frames_at(&slow, &mut slow_subscriptions, next)
                .unwrap()
                .len(),
            1
        );

        emulate_output(&session, b"two");
        host.handle(&slow, ClientMessage::SetRefreshRate(RefreshRate::Hz10));
        let faster_deadline = next + Duration::from_nanos(33_333_334);
        let slow_deadline = next + Duration::from_millis(100);
        assert_eq!(
            frames_at(&slow, &mut slow_subscriptions, faster_deadline),
            Err(Some(slow_deadline))
        );
        assert_eq!(
            frames_at(&faster, &mut faster_subscriptions, faster_deadline)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            frames_at(&slow, &mut slow_subscriptions, slow_deadline)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn input_echo_follows_a_pending_output_frame_at_60_hz() {
        use crate::session::tests::emulate_output;

        let id = SessionId("busy".into());
        let start = Instant::now();
        for rate in [RefreshRate::Hz10, RefreshRate::Hz5] {
            let session = subscription(&id, start).session;
            let host = host_with(&session);
            let outbox = Arc::new(Outbox::default());
            host.handle(&outbox, ClientMessage::SetRefreshRate(rate));
            session.subscribe(&outbox);
            let mut subscriptions = HashMap::new();
            assert!(frames_at(&outbox, &mut subscriptions, start).unwrap()[0].full);

            let input_at = start + Duration::from_millis(1);
            emulate_output(&session, b"timer: ");
            assert_eq!(
                frames_at(&outbox, &mut subscriptions, input_at),
                Err(Some(start + rate.interval()))
            );
            host.handle(
                &outbox,
                ClientMessage::Input {
                    session: id.clone(),
                    bytes: b"x".to_vec(),
                },
            );
            let frames = frames_at(&outbox, &mut subscriptions, input_at).unwrap();
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].lines[0].cells[7].ch, ' ');

            let echo_at = input_at + Duration::from_millis(1);
            emulate_output(&session, b"x");
            assert_eq!(
                frames_at(&outbox, &mut subscriptions, echo_at)
                    .unwrap_err()
                    .unwrap()
                    .duration_since(input_at),
                RefreshRate::Hz60.interval(),
                "echo frame interval at {rate:?}"
            );
            let deadline = input_at + RefreshRate::Hz60.interval();
            let frames = frames_at(&outbox, &mut subscriptions, deadline).unwrap();
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].lines[0].cells[7].ch, 'x');
        }
    }

    #[test]
    fn input_scroll_and_selection_expedite_frames_for_one_second() {
        use crate::session::tests::emulate_output;
        use protocol::{ScrollRequest, SelectAction};

        let id = SessionId("interactive".into());
        let start = Instant::now();
        for message in [
            ClientMessage::Input {
                session: id.clone(),
                bytes: b"input".to_vec(),
            },
            ClientMessage::Scroll {
                session: id.clone(),
                scroll: ScrollRequest::Top,
            },
            ClientMessage::Select {
                session: id.clone(),
                action: SelectAction::All,
            },
        ] {
            let session = subscription(&id, start).session;
            emulate_output(&session, b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix\r\n");
            let host = host_with(&session);
            let outbox = Arc::new(Outbox::default());
            host.handle(&outbox, ClientMessage::SetRefreshRate(RefreshRate::Hz5));
            session.subscribe(&outbox);
            let mut subscriptions = HashMap::new();
            frames_at(&outbox, &mut subscriptions, start).unwrap();

            let interaction_at = start + Duration::from_millis(1);
            host.handle(&outbox, message.clone());
            let first_frame_at = if matches!(message, ClientMessage::Input { .. }) {
                assert_eq!(
                    frames_at(&outbox, &mut subscriptions, interaction_at),
                    Err(None)
                );
                outbox.mark_dirty(&id);
                assert!(
                    frames_at(&outbox, &mut subscriptions, interaction_at)
                        .unwrap()
                        .is_empty()
                );
                emulate_output(&session, b"input");
                interaction_at + Duration::from_millis(25)
            } else {
                interaction_at
            };
            let frames = frames_at(&outbox, &mut subscriptions, first_frame_at).unwrap();
            assert_eq!(frames.len(), 1, "{message:?}");
            let frame = &frames[0];
            match message {
                ClientMessage::Input { .. } => assert!(frame.lines.iter().any(|line| {
                    line.cells
                        .iter()
                        .map(|cell| cell.ch)
                        .collect::<String>()
                        .starts_with("input")
                })),
                ClientMessage::Scroll { .. } => assert!(frame.display_offset > 0),
                ClientMessage::Select { .. } => assert!(frame.has_selection),
                _ => unreachable!(),
            }

            let fast_interval = RefreshRate::Hz60.interval();
            session.set_appearance(Appearance::Light);
            let deadline = first_frame_at + fast_interval;
            assert_eq!(
                frames_at(
                    &outbox,
                    &mut subscriptions,
                    first_frame_at + Duration::from_millis(1)
                ),
                Err(Some(deadline))
            );
            assert_eq!(
                frames_at(&outbox, &mut subscriptions, deadline)
                    .unwrap()
                    .len(),
                1
            );

            let window_end = first_frame_at + Duration::from_secs(1);
            let before_end = window_end - Duration::from_millis(20);
            session.set_appearance(Appearance::Dark);
            assert_eq!(
                frames_at(&outbox, &mut subscriptions, before_end)
                    .unwrap()
                    .len(),
                1
            );
            let last_fast_frame_at = before_end + fast_interval;
            session.set_appearance(Appearance::Light);
            assert_eq!(
                frames_at(&outbox, &mut subscriptions, last_fast_frame_at)
                    .unwrap()
                    .len(),
                1
            );

            session.set_appearance(Appearance::Dark);
            let regular_deadline = last_fast_frame_at + RefreshRate::Hz5.interval();
            for now in [last_fast_frame_at, window_end] {
                assert_eq!(
                    frames_at(&outbox, &mut subscriptions, now),
                    Err(Some(regular_deadline))
                );
            }
            assert_eq!(
                frames_at(&outbox, &mut subscriptions, regular_deadline)
                    .unwrap()
                    .len(),
                1
            );
        }
    }

    #[test]
    fn staggered_output_at_five_hertz_flushes_together_after_the_first_deadline() {
        use crate::session::tests::emulate_output;

        let start = Instant::now();
        let first = SessionId("first".into());
        let second = SessionId("second".into());
        let ids = HashSet::from([first.clone(), second.clone()]);
        let first_session = subscription(&first, start).session;
        let second_session = subscription(&second, start).session;
        let outbox = Arc::new(Outbox::default());
        outbox.set_refresh_rate(RefreshRate::Hz5);
        let mut subscriptions = HashMap::new();
        first_session.subscribe(&outbox);
        assert_eq!(
            frames_at(&outbox, &mut subscriptions, start).unwrap().len(),
            1
        );
        second_session.subscribe(&outbox);
        let second_start = start + Duration::from_millis(50);
        assert_eq!(
            frames_at(&outbox, &mut subscriptions, second_start)
                .unwrap()
                .len(),
            1
        );
        let mut dirty = HashSet::new();
        let mut sent = Vec::new();
        let interval = Duration::from_millis(200);
        for tick in 1..=3 {
            let deadline = start + interval * tick;
            emulate_output(&first_session, b"x");
            let before = deadline - Duration::from_millis(50);
            assert_eq!(
                frames_at(&outbox, &mut subscriptions, before),
                Err(Some(deadline))
            );
            emulate_output(&second_session, b"x");
            let items = lock(&outbox.pending)
                .take_ready(deadline, &subscriptions, &mut dirty)
                .unwrap();
            let mut writer = BufWriter::new(RecordingWriter::default());
            write_pending(
                &mut writer,
                &mut subscriptions,
                items,
                &mut dirty,
                &mut sent,
                &mut Vec::new(),
                || deadline,
            )
            .unwrap();
            let writer = writer.get_ref();
            assert_eq!(writer.writes, 1);
            assert_eq!(writer.flushes, [writer.bytes.len()]);
            let mut wire = writer.bytes.as_slice();
            let mut received = HashSet::new();
            while !wire.is_empty() {
                let HostMessage::Frame(frame) = protocol::read_host_message(&mut wire).unwrap()
                else {
                    panic!("expected a frame");
                };
                assert_eq!(frame.lines[0].cells[tick as usize - 1].ch, 'x');
                assert!(received.insert(frame.session));
            }
            assert_eq!(received, ids, "output batch at {tick}");
        }
    }

    #[test]
    fn input_frames_leave_other_busy_sessions_on_the_regular_interval() {
        use crate::session::tests::emulate_output;

        let start = Instant::now();
        let active_id = SessionId("active".into());
        let busy_id = SessionId("busy".into());
        let active = subscription(&active_id, start).session;
        let busy = subscription(&busy_id, start).session;
        let outbox = Arc::new(Outbox::default());
        outbox.set_refresh_rate(RefreshRate::Hz5);
        let host = host_with(&active);
        active.subscribe(&outbox);
        busy.subscribe(&outbox);
        let mut subscriptions = HashMap::new();
        assert_eq!(
            frames_at(&outbox, &mut subscriptions, start).unwrap().len(),
            2
        );

        emulate_output(&busy, b"busy");
        host.handle(
            &outbox,
            ClientMessage::Input {
                session: active_id.clone(),
                bytes: b"input".to_vec(),
            },
        );
        let first = start + Duration::from_millis(1);
        let fast = first + RefreshRate::Hz60.interval();
        for now in [first, fast] {
            emulate_output(&active, b"x");
            let frames = frames_at(&outbox, &mut subscriptions, now).unwrap();
            assert_eq!(
                frames
                    .iter()
                    .map(|frame| &frame.session)
                    .collect::<Vec<_>>(),
                [&active_id]
            );
        }
        let deadline = start + RefreshRate::Hz5.interval();
        assert_eq!(
            frames_at(&outbox, &mut subscriptions, fast),
            Err(Some(deadline))
        );
        let frames = frames_at(&outbox, &mut subscriptions, deadline).unwrap();
        assert_eq!(
            frames
                .iter()
                .map(|frame| &frame.session)
                .collect::<Vec<_>>(),
            [&busy_id]
        );
    }

    #[test]
    fn resubscribing_does_not_start_an_interactive_refresh_window() {
        use crate::session::tests::emulate_output;

        let start = Instant::now();
        let id = SessionId("reattached".into());
        let session = subscription(&id, start).session;
        let host = host_with(&session);
        let outbox = Arc::new(Outbox::default());
        outbox.set_refresh_rate(RefreshRate::Hz5);
        session.subscribe(&outbox);
        let mut subscriptions = HashMap::new();
        frames_at(&outbox, &mut subscriptions, start).unwrap();

        host.handle(
            &outbox,
            ClientMessage::Input {
                session: id.clone(),
                bytes: b"input".to_vec(),
            },
        );
        emulate_output(&session, b"input");
        frames_at(
            &outbox,
            &mut subscriptions,
            start + Duration::from_millis(1),
        )
        .unwrap();
        host.handle(&outbox, ClientMessage::Detach { session: id });
        let reattached = start + Duration::from_secs(2);
        assert!(
            frames_at(&outbox, &mut subscriptions, reattached)
                .unwrap()
                .is_empty()
        );
        session.subscribe(&outbox);
        let frames = frames_at(&outbox, &mut subscriptions, reattached).unwrap();
        assert_eq!(frames.len(), 1);
        assert!(frames[0].full);

        emulate_output(&session, b"more");
        assert_eq!(
            frames_at(
                &outbox,
                &mut subscriptions,
                reattached + RefreshRate::Hz60.interval()
            ),
            Err(Some(reattached + RefreshRate::Hz5.interval())),
        );
    }

    #[test]
    fn busy_frame_and_find_result_flush_immediately() {
        busy_frame_flushes_with_result(|session| HostMessage::FindResult {
            session,
            found: true,
        });
    }

    #[test]
    fn busy_frame_and_clipboard_part_flush_immediately() {
        busy_frame_flushes_with_result(|session| HostMessage::ClipboardPart {
            session,
            text: "copied".into(),
            last: true,
        });
    }

    fn busy_frame_flushes_with_result(result: impl FnOnce(SessionId) -> HostMessage) {
        let start = Instant::now();
        let id = SessionId("ordered".into());
        let other_id = SessionId("other".into());
        let mut subscriptions = HashMap::from([
            (id.clone(), subscription(&id, start)),
            (other_id.clone(), subscription(&other_id, start)),
        ]);
        for subscription in subscriptions.values() {
            subscription.session.set_appearance(Appearance::Light);
        }
        let result = result(id.clone());
        let changed = Arc::new(SessionChange::new(subscriptions[&other_id].session.info()));
        let mut pending = Pending {
            items: vec![
                Outgoing::Message(result.clone()),
                Outgoing::SessionChanged(changed.clone()),
            ],
            dirty: HashSet::from([id.clone(), other_id.clone()]),
            refresh_rate: RefreshRate::Hz5,
            ..Pending::default()
        };
        let mut dirty = HashSet::new();
        let now = start + Duration::from_millis(10);
        let items = pending.take_ready(now, &subscriptions, &mut dirty).unwrap();
        let mut writer = RecordingWriter::default();
        write_pending(
            &mut writer,
            &mut subscriptions,
            items,
            &mut dirty,
            &mut Vec::new(),
            &mut Vec::new(),
            || now,
        )
        .unwrap();
        assert_eq!(writer.writes, 1);
        let mut wire = writer.bytes.as_slice();
        let HostMessage::Frame(frame) = protocol::read_host_message(&mut wire).unwrap() else {
            panic!("expected the busy frame before {result:?}");
        };
        assert_eq!(frame.session, id);
        assert_eq!(
            frame.background,
            Appearance::Light.theme().terminal_background
        );
        assert_eq!(protocol::read_host_message(&mut wire).unwrap(), result);
        assert_eq!(
            protocol::read_host_message(&mut wire).unwrap(),
            changed.message
        );
        let HostMessage::Frame(frame) = protocol::read_host_message(&mut wire).unwrap() else {
            panic!("expected the other busy frame in the same write");
        };
        assert_eq!(frame.session, other_id);
        assert_eq!(
            frame.background,
            Appearance::Light.theme().terminal_background
        );
        assert!(wire.is_empty());
    }

    #[test]
    fn ready_messages_share_one_write_including_frames_and_session_changes() {
        let now = Instant::now();
        let id = SessionId("changed".into());
        let other_id = SessionId("other".into());
        let mut subscriptions =
            HashMap::from([(id.clone(), subscription(&id, now - Duration::from_secs(1)))]);
        let session = subscriptions[&id].session.clone();
        session.set_appearance(Appearance::Light);
        let state = State {
            sessions: vec![session.clone(), subscription(&other_id, now).session],
            closing: Vec::new(),
            connections: vec![Arc::new(Outbox::default()), Arc::new(Outbox::default())],
            shutting_down: false,
            appearance: Appearance::Light,
        };
        let changed = HostMessage::SessionChanged(Box::new(session.info()));
        let find = HostMessage::FindResult {
            session: id.clone(),
            found: true,
        };
        let clipboard = HostMessage::ClipboardPart {
            session: id.clone(),
            text: "selection".into(),
            last: true,
        };
        state.broadcast_session_changed(&session);
        for (index, connection) in state.connections.iter().enumerate() {
            if index == 0 {
                connection.mark_dirty(&id);
                connection.send(find.clone());
            }
            connection.send(clipboard.clone());

            let mut dirty = HashSet::new();
            let items = connection.next(&subscriptions, &mut dirty).unwrap();
            let mut writer = RecordingWriter::default();
            write_pending(
                &mut writer,
                &mut subscriptions,
                items,
                &mut dirty,
                &mut Vec::new(),
                &mut Vec::new(),
                || now,
            )
            .unwrap();
            assert_eq!(writer.writes, 1);
            assert_eq!(writer.flushes, [writer.bytes.len()]);
            let mut wire = writer.bytes.as_slice();
            assert_eq!(protocol::read_host_message(&mut wire).unwrap(), changed);
            if index == 0 {
                let HostMessage::Frame(frame) = protocol::read_host_message(&mut wire).unwrap()
                else {
                    panic!("expected a frame before the find result");
                };
                assert_eq!(
                    frame.background,
                    Appearance::Light.theme().terminal_background
                );
                assert_eq!(protocol::read_host_message(&mut wire).unwrap(), find);
            }
            assert_eq!(protocol::read_host_message(&mut wire).unwrap(), clipboard);
            assert!(wire.is_empty());
        }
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
            write_loop(&outbox, writer);
            assert_eq!(
                read_message::<_, HostMessage>(&mut reader).unwrap(),
                expected
            );
            assert_eq!(pending.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        }
    }

    #[test]
    fn shutdown_finishes_when_the_final_foreground_probe_blocks() {
        let blocked = SessionId("blocked".into());
        let responsive = SessionId("responsive".into());
        let targets = [blocked.clone(), responsive].map(|id| {
            ShutdownTarget::new(crate::session::tests::session(
                id,
                -1,
                None,
                UnixStream::pair().unwrap().0,
                GridSize {
                    cols: 20,
                    rows: 5,
                    cell_width: 8,
                    cell_height: 16,
                },
            ))
        });
        let mut responsive_info = targets[1].session.info();
        responsive_info.cwd = Some("/final".into());
        let expected = HostMessage::FinalSessionInfo(Box::new(responsive_info.clone()));

        let (started, blocked_started) = mpsc::channel();
        let (release, wait_for_release) = mpsc::channel::<()>();
        let wait_for_release = Arc::new(Mutex::new(wait_for_release));
        let (finished, result) = mpsc::channel();
        let deadline = Instant::now() + Duration::from_secs(5);
        let shutdown = thread::spawn(move || {
            let mut targets = targets;
            let connections = [Arc::new(Outbox::default())];
            Host::send_final_session_info(&mut targets, &connections, move |session, _| {
                if session.id() == &blocked {
                    let _ = started.send(());
                    let _ = lock(&wait_for_release).recv();
                    (None, session.info())
                } else {
                    (None, responsive_info.clone())
                }
            });
            let messages = mem::take(&mut lock(&connections[0].pending).items)
                .into_iter()
                .map(|item| match item {
                    Outgoing::Message(message) => message,
                    _ => panic!("unexpected shutdown output"),
                })
                .collect::<Vec<_>>();
            finished.send(messages).unwrap();
        });

        blocked_started
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("the blocked probe did not start");
        let messages = result
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("shutdown waited for the blocked probe");
        assert_eq!(messages, [expected], "unexpected final session information");
        drop(release);
        shutdown.join().unwrap();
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
