use fief_core::protocol::{
    self, ClientMessage, GridSize, HostMessage, PROTOCOL_VERSION, SelectAction, SessionId,
    SessionInfo,
};
use fief_core::theme::Appearance;
use fief_model::{
    connection::{BuildReplacement, IncompatibleHost, build_replacement},
    quit::HOST_SHUTDOWN_TIMEOUT,
    workspace::restore::unconfirm_codex_resume,
};
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    fs::{self, OpenOptions},
    io::{self, BufReader},
    mem::MaybeUninit,
    os::{
        fd::AsRawFd,
        unix::{fs::DirBuilderExt, net::UnixStream, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    ptr,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

const HOST_START_TIMEOUT: Duration = Duration::from_secs(5);
const HOST_START_RETRY: Duration = Duration::from_millis(25);

pub(crate) enum HostEvent {
    Message(HostMessage),
    Disconnected(String),
}

pub(crate) enum ConnectError {
    Failed(io::Error),
    Incompatible(IncompatibleHost),
}

enum Greeting {
    Installed {
        pid: libc::pid_t,
        sessions: Vec<SessionInfo>,
    },
    ShuttingDown,
    OtherVersion {
        version: u32,
        pid: libc::pid_t,
    },
    OtherBuild {
        executable: u64,
        pid: libc::pid_t,
        empty: bool,
    },
}

impl From<io::Error> for ConnectError {
    fn from(error: io::Error) -> Self {
        Self::Failed(error)
    }
}

pub(super) type HostLink = (HostConnection, async_channel::Receiver<HostEvent>);

pub(super) type ConnectHost = Arc<
    dyn Fn(
            Option<IncompatibleHost>,
            Appearance,
            &mut Vec<SessionInfo>,
        ) -> Result<HostLink, ConnectError>
        + Send
        + Sync,
>;

pub(crate) struct HostConnection {
    pub(crate) pid: libc::pid_t,
    outgoing: mpsc::Sender<Outgoing>,
}

pub(crate) struct HostChannel {
    connection: RefCell<Option<HostConnection>>,
    sessions_listed: Cell<bool>,
    next_frame_request: Cell<u64>,
    selection_requests: RefCell<HashSet<SessionId>>,
    permits_message: Box<dyn Fn(&ClientMessage) -> bool>,
}

impl HostChannel {
    pub(crate) fn new(permits_message: Box<dyn Fn(&ClientMessage) -> bool>) -> Self {
        Self {
            connection: RefCell::new(None),
            sessions_listed: Cell::new(false),
            next_frame_request: Cell::new(0),
            selection_requests: RefCell::default(),
            permits_message,
        }
    }

    pub(crate) fn install(&self, connection: HostConnection) {
        *self.connection.borrow_mut() = Some(connection);
        self.sessions_listed.set(false);
        self.selection_requests.borrow_mut().clear();
    }

    pub(crate) fn disconnect(&self) -> HostConnection {
        let connection = self
            .connection
            .borrow_mut()
            .take()
            .expect("connected host disconnected");
        self.sessions_listed.set(false);
        self.selection_requests.borrow_mut().clear();
        connection
    }

    pub(crate) fn record_session_list(&self) {
        self.sessions_listed.set(true);
    }

    pub(super) fn send(&self, message: ClientMessage) {
        if (self.permits_message)(&message)
            && let Some(connection) = self.connection.borrow().as_ref()
        {
            match &message {
                ClientMessage::Select {
                    session,
                    action: SelectAction::Clear,
                } => {
                    self.selection_requests.borrow_mut().remove(session);
                }
                ClientMessage::Select { session, .. } | ClientMessage::Find { session, .. } => {
                    self.selection_requests.borrow_mut().insert(session.clone());
                }
                _ => {}
            }
            connection.send(message);
        }
    }

    pub(super) fn selection_requested(&self, session: &SessionId) -> bool {
        self.selection_requests.borrow().contains(session)
    }

    fn next_frame_request(&self) -> u64 {
        let request = self.next_frame_request.get();
        self.next_frame_request.set(request.wrapping_add(1));
        request
    }

    pub(super) fn attach_frames(&self, session: &SessionId, size: GridSize) -> u64 {
        let request = self.next_frame_request();
        self.send(ClientMessage::Attach {
            session: session.clone(),
            size,
            request,
        });
        request
    }

    pub(super) fn pause_frames(&self, session: &SessionId) -> u64 {
        let request = self.next_frame_request();
        self.send(ClientMessage::PauseFrames {
            session: session.clone(),
            request,
        });
        request
    }

    pub(super) fn copy_selection(&self, session: &SessionId) {
        let allow_program_input = (self.permits_message)(&ClientMessage::CopySelection {
            session: session.clone(),
            allow_program_input: true,
        });
        self.send(ClientMessage::CopySelection {
            session: session.clone(),
            allow_program_input,
        });
    }

    pub(super) fn forget_session(&self, session: &SessionId) {
        self.selection_requests.borrow_mut().remove(session);
    }

    pub(super) fn connected(&self) -> bool {
        self.connection.borrow().is_some()
    }

    pub(super) fn sessions_listed(&self) -> bool {
        self.sessions_listed.get()
    }

    pub(crate) fn request_host_shutdown(&self) -> Option<async_channel::Receiver<io::Result<()>>> {
        self.connection
            .borrow()
            .as_ref()
            .map(HostConnection::request_shutdown)
    }
}

enum Outgoing {
    Message(ClientMessage),
    Shutdown(async_channel::Sender<io::Result<()>>),
}

impl HostConnection {
    pub(crate) fn send(&self, message: ClientMessage) {
        let _ = self.outgoing.send(Outgoing::Message(message));
    }

    pub(crate) fn request_shutdown(&self) -> async_channel::Receiver<io::Result<()>> {
        let (written, result) = async_channel::bounded(1);
        let _ = self.outgoing.send(Outgoing::Shutdown(written));
        result
    }
}

pub(crate) fn connect(
    socket: &Path,
    confirmed: Option<IncompatibleHost>,
    appearance: Appearance,
    replaced_sessions: &mut Vec<SessionInfo>,
) -> Result<HostLink, ConnectError> {
    let program = host_program()?;
    let installed = protocol::executable_identity(&program)
        .map_err(|error| io::Error::other(format!("cannot hash {}: {error}", program.display())))?;
    let mut stream = connect_or_start(socket, &program)?;
    let shutdown_deadline = match handshake(&mut stream, installed, appearance)? {
        Greeting::Installed { pid, sessions } => {
            return start_connection(stream, pid, sessions);
        }
        Greeting::ShuttingDown => Instant::now() + HOST_SHUTDOWN_TIMEOUT,
        Greeting::OtherVersion { version, pid } => {
            let host = IncompatibleHost::Version { version, pid };
            if confirmed != Some(host) {
                return Err(ConnectError::Incompatible(host));
            }
            if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(io::Error::other(format!("cannot stop host {pid}: {error}")).into());
                }
            }
            Instant::now() + HOST_SHUTDOWN_TIMEOUT
        }
        Greeting::OtherBuild {
            executable,
            pid,
            empty,
        } => {
            let host = IncompatibleHost::Build { executable, pid };
            let only_if_empty = match build_replacement(empty, confirmed == Some(host)) {
                BuildReplacement::IfEmpty => true,
                BuildReplacement::Confirmed => false,
                BuildReplacement::Ask => return Err(ConnectError::Incompatible(host)),
            };
            let deadline = Instant::now() + HOST_SHUTDOWN_TIMEOUT;
            if !shut_down_other_build(&mut stream, only_if_empty, deadline, replaced_sessions)? {
                return Err(ConnectError::Incompatible(host));
            }
            deadline
        }
    };
    drop(stream);
    wait_for_host_lock_release(socket, shutdown_deadline)?;
    let mut stream = start_host(socket, &program)?;
    match handshake(&mut stream, installed, appearance)? {
        Greeting::Installed { pid, sessions } => start_connection(stream, pid, sessions),
        Greeting::ShuttingDown => Err(io::Error::other("the session host is shutting down").into()),
        Greeting::OtherVersion { version, pid } => {
            Err(ConnectError::Incompatible(IncompatibleHost::Version {
                version,
                pid,
            }))
        }
        Greeting::OtherBuild {
            executable, pid, ..
        } => Err(ConnectError::Incompatible(IncompatibleHost::Build {
            executable,
            pid,
        })),
    }
}

fn connect_or_start(socket: &Path, program: &Path) -> io::Result<UnixStream> {
    let deadline = Instant::now() + HOST_SHUTDOWN_TIMEOUT;
    loop {
        match UnixStream::connect(socket) {
            Ok(stream) => return Ok(stream),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) => {}
            Err(error) => return Err(error),
        }
        if host_lock_is_free(socket)? {
            return start_host(socket, program);
        }
        wait_for_host_retry(deadline)?;
    }
}

fn detach(command: &mut Command) {
    unsafe {
        command.pre_exec(|| {
            let mut none = MaybeUninit::<libc::sigset_t>::uninit();
            libc::sigemptyset(none.as_mut_ptr());
            let error = libc::pthread_sigmask(libc::SIG_SETMASK, none.as_ptr(), ptr::null_mut());
            if error != 0 {
                return Err(io::Error::from_raw_os_error(error));
            }
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

fn start_host(socket: &Path, program: &Path) -> io::Result<UnixStream> {
    let state_dir = socket
        .parent()
        .ok_or_else(|| io::Error::other("socket path has no parent directory"))?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state_dir)?;
    let log_path = state_dir.join("host.log");
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let mut command = Command::new(program);
    command
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    detach(&mut command);
    let mut child = command.spawn().map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("cannot start {}: {error}", program.display()),
        )
    })?;
    let deadline = Instant::now() + HOST_START_TIMEOUT;
    loop {
        match UnixStream::connect(socket) {
            Ok(stream) => {
                thread::spawn(move || child.wait());
                return Ok(stream);
            }
            Err(error)
                if !matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Err(error);
            }
            Err(_) => {}
        }
        if let Some(status) = child.try_wait()? {
            return Err(io::Error::other(format!(
                "fief-host exited ({status}) before accepting connections; see {}",
                log_path.display()
            )));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "fief-host did not open {} in time; see {}",
                    socket.display(),
                    log_path.display()
                ),
            ));
        }
        thread::sleep(HOST_START_RETRY);
    }
}

fn host_program() -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = exe
        .parent()
        .ok_or_else(|| io::Error::other("application executable has no parent directory"))?;
    let program = dir.join("fief-host");
    if !program.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "fief-host is missing next to the application ({})",
                program.display()
            ),
        ));
    }
    Ok(program)
}

fn handshake(
    stream: &mut UnixStream,
    installed: u64,
    appearance: Appearance,
) -> io::Result<Greeting> {
    let pid = peer_pid(stream)?;
    stream.set_read_timeout(Some(HOST_START_TIMEOUT))?;
    protocol::write_message(
        stream,
        &ClientMessage::Hello {
            version: PROTOCOL_VERSION,
        },
    )?;
    match protocol::read_message::<_, HostMessage>(stream)? {
        HostMessage::Hello { version } if version == PROTOCOL_VERSION => {}
        HostMessage::Hello { version } => {
            return Ok(Greeting::OtherVersion { version, pid });
        }
        other => {
            return Err(io::Error::other(format!(
                "unexpected host greeting: {other:?}"
            )));
        }
    }
    let HostMessage::Identity { executable } = protocol::read_message(stream)? else {
        return Err(io::Error::other(
            "expected the session host's executable identity",
        ));
    };
    let sessions = match protocol::read_message(stream)? {
        HostMessage::Sessions(sessions) => sessions,
        HostMessage::ShuttingDown => return Ok(Greeting::ShuttingDown),
        _ => return Err(io::Error::other("expected the session host's session list")),
    };
    if executable == installed {
        protocol::write_message(stream, &ClientMessage::SetAppearance(appearance))?;
        Ok(Greeting::Installed { pid, sessions })
    } else {
        Ok(Greeting::OtherBuild {
            executable,
            pid,
            empty: sessions.is_empty(),
        })
    }
}

fn shutdown_timeout() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "the session host did not release its socket within {} seconds",
            HOST_SHUTDOWN_TIMEOUT.as_secs()
        ),
    )
}

fn shut_down_other_build(
    stream: &mut UnixStream,
    only_if_empty: bool,
    deadline: Instant,
    final_sessions: &mut Vec<SessionInfo>,
) -> io::Result<bool> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(shutdown_timeout());
    }
    stream.set_write_timeout(Some(remaining))?;
    stream.set_read_timeout(Some(remaining))?;
    protocol::write_message(stream, &ClientMessage::Shutdown { only_if_empty })?;
    loop {
        if Instant::now() >= deadline {
            return Err(shutdown_timeout());
        }
        match protocol::read_message::<_, HostMessage>(stream) {
            Ok(HostMessage::ShutdownRefused) => return Ok(false),
            Ok(HostMessage::FinalSessionInfo(mut info)) => {
                if let Some(resume) = info.resume.as_mut() {
                    unconfirm_codex_resume(resume);
                }
                final_sessions.push(*info);
            }
            Ok(HostMessage::ShutdownComplete) => return Ok(true),
            Ok(HostMessage::ShutdownIncomplete(remaining)) => {
                let programs = remaining
                    .iter()
                    .map(|entry| entry.program.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(io::Error::other(format!(
                    "the other host could not end these programs, which are still running: {programs}"
                )));
            }
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(shutdown_timeout());
            }
            Err(error) => return Err(error),
        }
    }
}

fn wait_for_host_lock_release(socket: &Path, deadline: Instant) -> io::Result<()> {
    while !host_lock_is_free(socket)? {
        wait_for_host_retry(deadline)?;
    }
    Ok(())
}

fn host_lock_is_free(socket: &Path) -> io::Result<bool> {
    let lock_file = match fs::File::open(socket.with_file_name("host.lock")) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::WouldBlock {
        Ok(false)
    } else {
        Err(error)
    }
}

fn wait_for_host_retry(deadline: Instant) -> io::Result<()> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(shutdown_timeout());
    }
    thread::sleep(remaining.min(HOST_START_RETRY));
    Ok(())
}

fn start_connection(
    stream: UnixStream,
    pid: libc::pid_t,
    sessions: Vec<SessionInfo>,
) -> Result<HostLink, ConnectError> {
    stream.set_read_timeout(None)?;

    let (events_tx, events_rx) = async_channel::unbounded();
    let _ = events_tx.send_blocking(HostEvent::Message(HostMessage::Sessions(sessions)));
    let mut reader = BufReader::with_capacity(64 * 1024, stream.try_clone()?);
    thread::Builder::new()
        .name("host-reader".into())
        .spawn(move || {
            let reason = loop {
                match protocol::read_host_message(&mut reader) {
                    Ok(message) => {
                        if events_tx
                            .send_blocking(HostEvent::Message(message))
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                        break "the session host closed the connection".to_string();
                    }
                    Err(error) => break format!("lost connection to the session host: {error}"),
                }
            };
            let _ = events_tx.send_blocking(HostEvent::Disconnected(reason));
        })?;

    let (outgoing, queue) = mpsc::channel();
    let mut writer = stream;
    thread::Builder::new()
        .name("host-writer".into())
        .spawn(move || {
            while let Ok(message) = queue.recv() {
                let failed = match message {
                    Outgoing::Message(message) => {
                        protocol::write_client_message(&mut writer, &message).is_err()
                    }
                    Outgoing::Shutdown(written) => {
                        let result = protocol::write_message(
                            &mut writer,
                            &ClientMessage::Shutdown {
                                only_if_empty: false,
                            },
                        );
                        let failed = result.is_err();
                        let _ = written.send_blocking(result);
                        failed
                    }
                };
                if failed {
                    let _ = writer.shutdown(std::net::Shutdown::Both);
                    return;
                }
            }
        })?;
    Ok((HostConnection { pid, outgoing }, events_rx))
}

pub(crate) fn host_has_exited(pid: libc::pid_t) -> bool {
    (unsafe { libc::kill(pid, 0) }) == -1
        && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[cfg(target_os = "macos")]
fn peer_pid(stream: &UnixStream) -> io::Result<libc::pid_t> {
    let mut pid: libc::pid_t = 0;
    let mut len = size_of::<libc::pid_t>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&raw mut pid).cast(),
            &mut len,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pid)
}

#[cfg(not(target_os = "macos"))]
fn peer_pid(stream: &UnixStream) -> io::Result<libc::pid_t> {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credentials).cast(),
            &mut len,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(credentials.pid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn a_peer_that_replies_with_another_version_and_closes_is_incompatible() {
        let (mut client, mut peer) = UnixStream::pair().unwrap();
        let version = PROTOCOL_VERSION - 1;
        let old_host = thread::spawn(move || {
            assert!(matches!(
                protocol::read_message(&mut peer).unwrap(),
                ClientMessage::Hello {
                    version: PROTOCOL_VERSION
                }
            ));
            protocol::write_message(&mut peer, &HostMessage::Hello { version }).unwrap();
        });
        let greeting = handshake(&mut client, 0, Appearance::Dark);
        old_host.join().unwrap();
        assert!(matches!(
            greeting.unwrap(),
            Greeting::OtherVersion { version: reported, pid }
                if reported == version && pid == std::process::id() as libc::pid_t
        ));
    }

    #[test]
    fn a_confirmed_replacement_keeps_the_old_hosts_final_session_info_even_if_programs_remain() {
        let info = SessionInfo {
            id: protocol::SessionId("old-session".into()),
            cwd: Some("/latest".into()),
            git: None,
            agent_place: None,
            agent_program: None,
            agent_session_id: None,
            agent: None,
            pid: 42,
            created_unix_ms: 0,
            title: None,
            process: None,
            shell: "zsh".into(),
            status: None,
            working: false,
            exit: None,
            resume: None,
        };
        let survivor = protocol::QuitProgram {
            program: "sleep".into(),
            cwd: Some("/latest".into()),
        };
        let codex = SessionInfo {
            id: protocol::SessionId("old-codex".into()),
            agent_program: Some(protocol::AgentProgram::Codex),
            process: Some("codex".into()),
            resume: Some(protocol::Resume {
                line: "codex resume A --model M 'a prompt' --image shot.png".into(),
                submit: false,
                cwd: "/latest".into(),
                program_name: Some("codex".into()),
            }),
            ..info.clone()
        };
        let mut expected_codex = codex.clone();
        let expected_resume = expected_codex.resume.as_mut().unwrap();
        expected_resume.line = "codex resume --model M".into();
        expected_resume.submit = true;
        for (last, ended) in [
            (HostMessage::ShutdownComplete, true),
            (HostMessage::ShutdownIncomplete(vec![survivor]), false),
        ] {
            let (mut client, mut peer) = UnixStream::pair().unwrap();
            let sent = info.clone();
            let sent_codex = codex.clone();
            let old_host = thread::spawn(move || {
                assert!(matches!(
                    protocol::read_message(&mut peer).unwrap(),
                    ClientMessage::Shutdown {
                        only_if_empty: false
                    }
                ));
                protocol::write_message(&mut peer, &HostMessage::FinalSessionInfo(Box::new(sent)))
                    .unwrap();
                protocol::write_message(
                    &mut peer,
                    &HostMessage::FinalSessionInfo(Box::new(sent_codex)),
                )
                .unwrap();
                protocol::write_message(&mut peer, &last).unwrap();
            });
            let mut final_sessions = Vec::new();
            let result = shut_down_other_build(
                &mut client,
                false,
                Instant::now() + HOST_SHUTDOWN_TIMEOUT,
                &mut final_sessions,
            );
            old_host.join().unwrap();
            assert_eq!(result.ok(), ended.then_some(true));
            assert_eq!(final_sessions, vec![info.clone(), expected_codex.clone()]);
        }
    }

    #[test]
    fn a_detached_process_receives_signals_blocked_in_the_spawning_thread() {
        let mut child = thread::spawn(|| {
            let mut all = MaybeUninit::<libc::sigset_t>::uninit();
            unsafe {
                libc::sigfillset(all.as_mut_ptr());
                libc::pthread_sigmask(libc::SIG_SETMASK, all.as_ptr(), ptr::null_mut());
            }
            let mut command = Command::new("/bin/sleep");
            command.arg("30");
            detach(&mut command);
            command.spawn().unwrap()
        })
        .join()
        .unwrap();
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
    }
}

#[cfg(test)]
pub(super) mod memory {
    use super::*;
    use std::{collections::HashMap, sync::Mutex};

    pub(crate) struct MemoryHost {
        events: async_channel::Sender<HostEvent>,
        requests: mpsc::Receiver<Outgoing>,
        collected_requests: RefCell<Vec<ClientMessage>>,
        frame_requests: RefCell<HashMap<SessionId, u64>>,
    }

    impl MemoryHost {
        pub(crate) fn pair() -> (ConnectHost, Self) {
            let (outgoing, requests) = mpsc::channel();
            let (events, incoming) = async_channel::unbounded();
            let connection = HostConnection { pid: 0, outgoing };
            let link = Mutex::new(Some((connection, incoming)));
            let connect: ConnectHost = Arc::new(move |_, _, _| {
                link.lock().unwrap().take().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotConnected, "memory host already connected")
                        .into()
                })
            });
            (
                connect,
                Self {
                    events,
                    requests,
                    collected_requests: RefCell::default(),
                    frame_requests: RefCell::default(),
                },
            )
        }

        pub(crate) fn send(&self, message: HostMessage) {
            self.events.try_send(HostEvent::Message(message)).unwrap();
        }

        pub(crate) fn send_frame(&self, frame: protocol::Frame) {
            self.collect_requests();
            if frame.full
                && let Some(request) = self.frame_requests.borrow_mut().remove(&frame.session)
            {
                self.send(HostMessage::FramesAttached {
                    session: frame.session.clone(),
                    request,
                });
            }
            self.send(HostMessage::Frame(frame));
        }

        fn collect_requests(&self) {
            let mut collected = self.collected_requests.borrow_mut();
            let mut frame_requests = self.frame_requests.borrow_mut();
            for outgoing in self.requests.try_iter() {
                let message = match outgoing {
                    Outgoing::Message(message) => message,
                    Outgoing::Shutdown(written) => {
                        let _ = written.try_send(Ok(()));
                        ClientMessage::Shutdown {
                            only_if_empty: false,
                        }
                    }
                };
                match &message {
                    ClientMessage::Attach {
                        session, request, ..
                    } => {
                        frame_requests.insert(session.clone(), *request);
                    }
                    ClientMessage::Detach { session }
                    | ClientMessage::PauseFrames { session, .. } => {
                        frame_requests.remove(session);
                    }
                    _ => {}
                }
                collected.push(message);
            }
        }

        pub(crate) fn drain(&self) -> Vec<ClientMessage> {
            self.collect_requests();
            self.collected_requests.take()
        }
    }
}
