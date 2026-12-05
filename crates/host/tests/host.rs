use fief_core::{
    protocol::{
        self, CellSide, ClientMessage, FindStep, Frame, GitHead, GridSize, HostMessage,
        PROTOCOL_VERSION, ProgramState, QuitProgram, Resume, RunningProgram, SelectAction,
        SelectionKind, SelectionSpan, SessionId, SessionInfo, ViewPoint, style_flags,
    },
    theme::Appearance,
};
use fief_host::{server, shell::Shell};
use std::{
    collections::{BTreeMap, HashMap},
    ffi::CString,
    fs,
    io::BufReader,
    net::Shutdown,
    os::unix::{
        ffi::OsStrExt,
        fs::{PermissionsExt, symlink},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const SOCKET_ENV: &str = "FIEF_TEST_HOST_SOCKET";
const SHELL_ENV: &str = "FIEF_TEST_SHELL";
const SHELL_PATH_ENV: &str = "FIEF_TEST_SHELL_PATH";
const LOGIN_ENV: &str = "FIEF_TEST_LOGIN";
const BASELINE_ENV: &str = "FIEF_TEST_BASELINE";
const ZSH_ENV: &str = "FIEF_TEST_ZSH_ZDOTDIR";
const ZSH_NO_RCS_ENV: &str = "FIEF_TEST_ZSH_NO_RCS";
const AGENT_ENV: &str = "FIEF_TEST_AGENT";
#[cfg(target_os = "macos")]
const STARTUP_WRAPPER_ENV: &str = "FIEF_TEST_STARTUP_WRAPPER";
const STARTUP_FILE: &str = "startup.sh";
const ZSHRC: &str = "export PS1='$ '; PS2='> '; setopt interactive_comments\n";
const ZSH_READONLY_HISTORY: &str =
    "HISTFILE=$HOME/history; SAVEHIST=100; HISTSIZE=100\nreadonly HISTFILE\n";
const LAUNCHER_MARKERS: &[(&str, &str)] = &[
    ("NO_COLOR", "1"),
    ("FORCE_COLOR", "0"),
    ("NODE_DISABLE_COLORS", "1"),
    ("CI", "1"),
    ("TMUX", "/tmp/tmux-0/default,1,0"),
    ("TMUX_PANE", "%0"),
    ("STY", "1.launcher"),
    ("CODEX_CI", "1"),
    ("CODEX_MANAGED_PACKAGE_ROOT", "/launcher/codex"),
    ("CLAUDECODE", "1"),
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
    ("FIEF_TEST_LAUNCHER_ONLY", "1"),
];
const TIMEOUT: Duration = Duration::from_secs(10);
const QUIET: Duration = Duration::from_millis(300);
const SIZE: GridSize = GridSize {
    cols: 80,
    rows: 24,
    cell_width: 8,
    cell_height: 16,
};

#[test]
#[ignore = "entry point of the host process started by the other tests"]
fn host_process() {
    let Some(socket) = std::env::var_os(SOCKET_ENV) else {
        return;
    };
    let socket = PathBuf::from(socket);
    let home = socket.parent().and_then(Path::parent).unwrap().to_owned();
    let mut env = vec![
        ("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin".into()),
        ("PS1".into(), "$ ".into()),
        ("ENV".into(), home.join(STARTUP_FILE).into_os_string()),
        ("HOME".into(), home.clone().into_os_string()),
        ("HISTFILE".into(), "/dev/null".into()),
    ];
    let shell = if let Ok(name) = std::env::var(SHELL_ENV) {
        env.retain(|(key, _)| key != "ENV" && key != "HISTFILE");
        env.push(("LANG".into(), "en_US.UTF-8".into()));
        match name.as_str() {
            "bash" => {
                env.push(("BASH_SILENCE_DEPRECATION_WARNING".into(), "1".into()));
            }
            "fish" => {
                env.push(("XDG_DATA_DIRS".into(), home.join("vendor").into_os_string()));
            }
            _ => panic!("unknown test shell {name}"),
        }
        let program = PathBuf::from(std::env::var_os(SHELL_PATH_ENV).unwrap());
        let program = if std::env::var_os(BASELINE_ENV).is_some() {
            let link = home.join("baseline");
            symlink(fs::canonicalize(program).unwrap(), &link).unwrap();
            link
        } else if program
            .file_name()
            .is_some_and(|basename| basename == name.as_str())
        {
            program
        } else {
            let link = home.join(name);
            symlink(fs::canonicalize(program).unwrap(), &link).unwrap();
            link
        };
        let mut args = Vec::new();
        if std::env::var_os(LOGIN_ENV).is_some() {
            args.push("--login".into());
        }
        args.push("-i".into());
        Shell::new(program, args, env)
    } else {
        match std::env::var_os(ZSH_ENV) {
            Some(zdotdir) => {
                if !zdotdir.is_empty() {
                    env.push(("ZDOTDIR".into(), home.join(zdotdir).into_os_string()));
                }
                let mut args = vec!["-i".into()];
                if std::env::var_os(ZSH_NO_RCS_ENV).is_some() {
                    args.insert(0, "-f".into());
                }
                Shell::new("/bin/zsh", args, env)
            }
            None => Shell::new("/bin/sh", Vec::new(), env),
        }
    };
    server::serve(&socket, || Ok(shell)).unwrap();
}

#[test]
#[ignore = "entry point of the stand-in agent CLI started by the other tests"]
fn agent_process() {
    if std::env::var_os(AGENT_ENV).is_none() {
        return;
    }
    let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
    let mut termios = unsafe {
        assert_eq!(libc::tcgetattr(0, termios.as_mut_ptr()), 0);
        termios.assume_init()
    };
    termios.c_lflag &= !(libc::ICANON | libc::ECHO);
    assert_eq!(unsafe { libc::tcsetattr(0, libc::TCSANOW, &termios) }, 0);
    if let Some(config) = std::env::var_os("CLAUDE_CONFIG_DIR") {
        let sessions = Path::new(&config).join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let started_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        fs::write(
            sessions.join(format!("{}.json", std::process::id())),
            format!(
                r#"{{"pid":{},"sessionId":"{AGENT_CONVERSATION}","startedAt":{started_at},"cwd":"/agents"}}"#,
                std::process::id()
            ),
        )
        .unwrap();
    }
    println!("agent ready");
    let mut key = [0u8; 1];
    while unsafe { libc::read(0, key.as_mut_ptr().cast(), 1) } == 1 && key[0] != b'q' {
        println!("key {}", char::from(key[0]));
    }
}

const AGENT_CONVERSATION: &str = "0a1b2c3d-4e5f-4061-8723-456789abcdef";

#[cfg(target_os = "macos")]
#[test]
#[ignore = "entry point of the delayed startup wrapper started by another test"]
fn startup_wrapper_process() {
    use std::os::unix::process::CommandExt;

    if std::env::var_os(STARTUP_WRAPPER_ENV).is_none() {
        return;
    }
    thread::sleep(Duration::from_secs(1));
    let error = Command::new("/usr/bin/script")
        .args(["-q", "/dev/null", "/bin/zsh", "-l"])
        .exec();
    panic!("could not start the inner terminal: {error}");
}

#[derive(Clone, Copy)]
enum SelectedShell {
    Bash,
    Fish,
}

impl SelectedShell {
    fn name(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Fish => "fish",
        }
    }

    fn program(self) -> PathBuf {
        match self {
            Self::Bash => std::env::var_os("FIEF_TEST_BASH")
                .map_or_else(|| PathBuf::from("/bin/bash"), PathBuf::from),
            Self::Fish => PathBuf::from(
                std::env::var_os("FIEF_TEST_FISH")
                    .expect("set FIEF_TEST_FISH to the fish executable"),
            ),
        }
    }
}

struct TestHost {
    dir: PathBuf,
    socket: PathBuf,
    process: Child,
}

impl TestHost {
    fn start() -> TestHost {
        Self::start_with(None, &[])
    }

    fn start_with(zdotdir: Option<&str>, files: &[(&str, &str)]) -> TestHost {
        Self::start_prepared(zdotdir, |dir| write_startup_files(dir, files))
    }

    fn start_prepared(zdotdir: Option<&str>, prepare: impl FnOnce(&Path)) -> TestHost {
        Self::start_process(prepare, |socket| start_host_process_with(socket, zdotdir))
    }

    fn start_shell(
        shell: SelectedShell,
        login: bool,
        baseline: bool,
        files: &[(&str, &str)],
    ) -> Self {
        let program = shell.program();
        Self::start_process(
            |dir| write_startup_files(dir, files),
            |socket| {
                let mut command = host_process_command(socket);
                command
                    .env(SHELL_ENV, shell.name())
                    .env(SHELL_PATH_ENV, &program);
                if login {
                    command.env(LOGIN_ENV, "1");
                }
                if baseline {
                    command.env(BASELINE_ENV, "1");
                }
                command.spawn().unwrap()
            },
        )
    }

    fn start_process(prepare: impl FnOnce(&Path), start: impl FnOnce(&Path) -> Child) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ot-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&dir).unwrap();
        let dir = fs::canonicalize(dir).unwrap();
        let socket = dir.join("state/host.sock");
        prepare(&dir);
        let process = start(&socket);
        let deadline = Instant::now() + TIMEOUT;
        while !socket.exists() {
            assert!(
                Instant::now() < deadline,
                "host did not create {}",
                socket.display()
            );
            thread::sleep(Duration::from_millis(10));
        }
        TestHost {
            dir,
            socket,
            process,
        }
    }

    fn folder(&self, name: &str) -> PathBuf {
        let path = self.dir.join(name);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn connect(&self) -> (Client, Vec<SessionInfo>) {
        Client::connect(&self.socket)
    }

    fn wait_exit(&mut self) -> ExitStatus {
        self.wait_exit_by(Instant::now() + TIMEOUT)
    }

    fn wait_exit_by(&mut self, deadline: Instant) -> ExitStatus {
        loop {
            if let Some(status) = self.process.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "host did not exit");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for TestHost {
    fn drop(&mut self) {
        if self.process.try_wait().ok().flatten().is_none() {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
        let deadline = Instant::now() + TIMEOUT;
        while fs::remove_dir_all(&self.dir).is_err()
            && self.dir.exists()
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(50));
        }
    }
}

fn write_startup_files(dir: &Path, files: &[(&str, &str)]) {
    for (name, content) in files {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
}

fn start_host_process(socket: &Path) -> Child {
    start_host_process_with(socket, None)
}

fn start_host_process_with(socket: &Path, zdotdir: Option<&str>) -> Child {
    let mut command = host_process_command(socket);
    match zdotdir {
        Some(zdotdir) => command.env(ZSH_ENV, zdotdir),
        None => command.env_remove(ZSH_ENV),
    };
    command.spawn().unwrap()
}

fn host_process_command(socket: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .env_remove(SHELL_ENV)
        .env_remove(SHELL_PATH_ENV)
        .env_remove(LOGIN_ENV)
        .env_remove(BASELINE_ENV)
        .env_remove(ZSH_ENV)
        .env_remove(ZSH_NO_RCS_ENV)
        .args([
            "host_process",
            "--exact",
            "--ignored",
            "--nocapture",
            "--quiet",
        ])
        .env(SOCKET_ENV, socket)
        .envs(LAUNCHER_MARKERS.iter().copied())
        .env("TERM", "dumb")
        .env("COLORTERM", "")
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    command
}

#[derive(Default)]
struct Screen {
    cols: u16,
    rows: u16,
    lines: Vec<String>,
    selection: Option<SelectionSpan>,
}

impl Screen {
    fn apply(&mut self, frame: &Frame) {
        if frame.full {
            self.lines = vec![String::new(); usize::from(frame.rows)];
        }
        (self.cols, self.rows) = (frame.cols, frame.rows);
        self.selection = frame.selection;
        for line in &frame.lines {
            self.lines[usize::from(line.row)] = line_text(line);
        }
    }

    fn has_line(&self, text: &str) -> bool {
        self.lines.iter().any(|line| line == text)
    }

    fn has_prompt(&self) -> bool {
        self.lines.iter().any(|line| line.starts_with('$'))
    }
}

fn line_text(line: &protocol::FrameLine) -> String {
    line.cells
        .iter()
        .map(|cell| cell.ch)
        .collect::<String>()
        .trim_end()
        .to_owned()
}

struct Client {
    stream: UnixStream,
    host_identity: u64,
    messages: mpsc::Receiver<HostMessage>,
    screens: HashMap<SessionId, Screen>,
    infos: HashMap<SessionId, SessionInfo>,
}

impl Client {
    fn connect(socket: &Path) -> (Client, Vec<SessionInfo>) {
        let deadline = Instant::now() + TIMEOUT;
        let mut stream = loop {
            match UnixStream::connect(socket) {
                Ok(stream) => break stream,
                Err(error) => {
                    assert!(
                        Instant::now() < deadline,
                        "cannot connect to {}: {error}",
                        socket.display()
                    );
                    thread::sleep(Duration::from_millis(10));
                }
            }
        };
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        protocol::write_message(
            &mut stream,
            &ClientMessage::Hello {
                version: PROTOCOL_VERSION,
            },
        )
        .unwrap();
        assert_eq!(
            protocol::read_message::<_, HostMessage>(&mut stream).unwrap(),
            HostMessage::Hello {
                version: PROTOCOL_VERSION
            }
        );
        let HostMessage::Identity { executable } = protocol::read_message(&mut stream).unwrap()
        else {
            panic!("expected the host executable identity");
        };
        let HostMessage::Sessions(sessions) = protocol::read_message(&mut stream).unwrap() else {
            panic!("expected the session list");
        };
        stream.set_read_timeout(None).unwrap();
        let (sender, messages) = mpsc::channel();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        thread::spawn(move || {
            while let Ok(message) = protocol::read_host_message(&mut reader) {
                if sender.send(message).is_err() {
                    return;
                }
            }
        });
        let client = Client {
            stream,
            host_identity: executable,
            messages,
            screens: HashMap::new(),
            infos: HashMap::new(),
        };
        (client, sessions)
    }

    fn send(&mut self, message: ClientMessage) {
        protocol::write_message(&mut self.stream, &message).unwrap();
    }

    fn recv_timeout(&mut self, timeout: Duration) -> Option<HostMessage> {
        let message = self.messages.recv_timeout(timeout).ok()?;
        match &message {
            HostMessage::Frame(frame) => self
                .screens
                .entry(frame.session.clone())
                .or_default()
                .apply(frame),
            HostMessage::SessionChanged(info) => {
                self.infos.insert(info.id.clone(), SessionInfo::clone(info));
            }
            _ => {}
        }
        Some(message)
    }

    fn wait_for<T>(&mut self, what: &str, mut select: impl FnMut(&HostMessage) -> Option<T>) -> T {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let message = self
                .recv_timeout(remaining)
                .unwrap_or_else(|| panic!("timed out waiting for {what}"));
            if let Some(value) = select(&message) {
                return value;
            }
        }
    }

    fn copy_selection(&mut self, session: &SessionId) -> (String, usize) {
        self.send(ClientMessage::CopySelection {
            session: session.clone(),
            allow_program_input: true,
        });
        let mut copied = String::new();
        let mut parts = 0;
        self.wait_for("copied text", |message| {
            if let HostMessage::ClipboardPart {
                session: source,
                text,
                last,
            } = message
                && source == session
            {
                copied.push_str(text);
                parts += 1;
                return last.then_some(());
            }
            None
        });
        (copied, parts)
    }

    fn wait_screen(&mut self, session: &SessionId, what: &str, done: impl Fn(&Screen) -> bool) {
        let deadline = Instant::now() + TIMEOUT;
        while !self.screens.get(session).is_some_and(&done) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let lines = self
                .screens
                .get(session)
                .map(|screen| screen.lines.join("\n"));
            self.recv_timeout(remaining)
                .unwrap_or_else(|| panic!("timed out waiting for {what}; screen: {lines:?}"));
        }
    }

    fn wait_info(&mut self, session: &SessionId, what: &str, done: impl Fn(&SessionInfo) -> bool) {
        self.wait_info_with_timeout(session, what, TIMEOUT, done);
    }

    fn wait_info_with_timeout(
        &mut self,
        session: &SessionId,
        what: &str,
        timeout: Duration,
        done: impl Fn(&SessionInfo) -> bool,
    ) {
        let deadline = Instant::now() + timeout;
        while !self.infos.get(session).is_some_and(&done) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let info = format!("{:?}", self.infos.get(session));
            self.recv_timeout(remaining)
                .unwrap_or_else(|| panic!("timed out waiting for {what}; info: {info}"));
        }
    }

    /// Receives until nothing arrives for `QUIET`, returning what was received.
    fn drain(&mut self) -> Vec<HostMessage> {
        let mut received = Vec::new();
        while let Some(message) = self.recv_timeout(QUIET) {
            received.push(message);
        }
        received
    }

    fn create(&mut self, cwd: &Path) -> SessionId {
        self.create_with(cwd, None).id
    }

    fn create_with(&mut self, cwd: &Path, resume: Option<Resume>) -> SessionInfo {
        let id = new_session_id();
        self.send(ClientMessage::Create {
            session: id.clone(),
            cwd: cwd.to_owned(),
            size: SIZE,
            scrollback_lines: 10_000,
            resume,
        });
        let mut announced = None;
        let result = self.wait_for("Created", |message| match message {
            HostMessage::SessionChanged(info) if info.id == id => {
                announced = Some(SessionInfo::clone(info));
                None
            }
            HostMessage::Created { session, result } if *session == id => Some(result.clone()),
            _ => None,
        });
        result.expect("session created");
        let announced = announced.expect("SessionChanged precedes Created");
        assert_eq!(announced.id, id);
        announced
    }

    fn attach(&mut self, session: &SessionId) {
        self.send(ClientMessage::Attach {
            session: session.clone(),
            size: SIZE,
            request: 0,
        });
        self.wait_screen(session, "prompt", Screen::has_prompt);
    }

    fn input(&mut self, session: &SessionId, text: &str) {
        self.send(ClientMessage::Input {
            session: session.clone(),
            bytes: text.as_bytes().to_vec(),
        });
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

fn new_session_id() -> SessionId {
    SessionId(uuid::Uuid::new_v4().to_string())
}

fn session_frame(message: &HostMessage, session: &SessionId) -> Option<Frame> {
    match message {
        HostMessage::Frame(frame) if frame.session == *session => Some(frame.clone()),
        _ => None,
    }
}

fn listed_resume(host: &TestHost, session: &SessionId) -> Option<Resume> {
    let (_, listed) = host.connect();
    listed
        .into_iter()
        .find(|info| &info.id == session)
        .unwrap()
        .resume
}

fn session_changed(message: &HostMessage, session: &SessionId) -> Option<SessionInfo> {
    match message {
        HostMessage::SessionChanged(info) if info.id == *session => Some(SessionInfo::clone(info)),
        _ => None,
    }
}

#[test]
fn shell_output_reaches_frames_and_typing_sends_only_changed_rows() {
    let host = TestHost::start();
    let (mut client, sessions) = host.connect();
    assert!(sessions.is_empty());
    let id = client.create(&host.folder("echo"));

    client.send(ClientMessage::Attach {
        session: id.clone(),
        size: SIZE,
        request: 0,
    });
    let first = client.wait_for("first frame", |message| session_frame(message, &id));
    assert!(first.full);
    assert_eq!((first.cols, first.rows, first.lines.len()), (80, 24, 24));

    client.wait_screen(&id, "prompt", Screen::has_prompt);
    client.input(&id, "echo hello-$((40+2))\r");
    client.wait_screen(&id, "echo output", |screen| screen.has_line("hello-42"));
    client.drain();

    client.input(&id, "x");
    let frame = client.wait_for("frame after typing", |message| session_frame(message, &id));
    assert!(!frame.full);
    assert_eq!(frame.lines.len(), 1, "only the prompt row changes");
    assert_eq!(line_text(&frame.lines[0]), "$ x");
}

#[test]
fn sessions_ignore_host_process_markers_and_receive_fief_terminal_variables() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("markers"));
    client.attach(&id);
    let markers: String = LAUNCHER_MARKERS
        .iter()
        .map(|(name, _)| format!("${{{name}+x}}"))
        .collect();
    client.input(
        &id,
        &format!("printf 'session-env=%s,%s,%s\\n' \"{markers}\" \"$TERM\" \"$COLORTERM\"\r"),
    );
    client.wait_screen(&id, "session environment", |screen| {
        screen.has_line("session-env=,xterm-256color,truecolor")
    });
}

#[test]
fn appearance_changes_update_idle_frames_and_color_queries() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    client.send(ClientMessage::SetAppearance(Appearance::Dark));
    let id = client.create(&host.folder("appearance"));
    client.attach(&id);
    client.input(&id, "printf '\\033[31mP\\033[0m repaint\\n'\r");
    client.wait_screen(&id, "painted line", |screen| screen.has_line("P repaint"));

    for (appearance, background, red, foreground, cursor) in [
        (Appearance::Light, 0xffffff, 0xcf222e, 0x1f2328, 0x1f2328),
        (Appearance::Dark, 0x1d1f24, 0xe06c75, 0xdcdfe4, 0xe8e8e8),
    ] {
        client.send(ClientMessage::SetAppearance(appearance));
        let frame = client.wait_for("recolored frame without shell output", |message| {
            session_frame(message, &id).filter(|frame| frame.background == background)
        });
        let line = frame
            .lines
            .iter()
            .find(|line| line_text(line) == "P repaint")
            .expect("the previously painted row is sent again");
        assert_eq!(frame.styles[usize::from(line.cells[0].style)].fg, red);
        assert_eq!(
            frame.styles[usize::from(line.cells[2].style)].fg,
            foreground
        );
        assert_eq!(frame.cursor_color, cursor);

        let rgb = |color| {
            let channels = fief_host::theme::to_rgb(color);
            let (r, g, b) = (channels.r, channels.g, channels.b);
            format!("rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}")
        };
        let queries = [
            ("11", background),
            ("4;1", red),
            ("10", foreground),
            ("12", cursor),
        ];
        for (query, color) in queries {
            assert_color_reply(&mut client, &id, query, &rgb(color));
        }
    }

    client.input(
        &id,
        "printf '\\033]4;1;#123456\\007\\033]11;#234567\\007override applied\\n'\r",
    );
    client.wait_screen(&id, "applied palette override", |screen| {
        screen.has_line("override applied")
    });
    client.send(ClientMessage::SetAppearance(Appearance::Light));
    assert_color_reply(&mut client, &id, "4;1", "rgb:1212/3434/5656");
    assert_color_reply(&mut client, &id, "11", "rgb:2323/4545/6767");
}

fn assert_color_reply(client: &mut Client, session: &SessionId, query: &str, rgb: &str) {
    let expected = format!("]{query};{rgb}");
    let reply_bytes = expected.len() + 2;
    client.input(
        session,
        &format!(
            "stty -icanon -echo min 1 time 0; printf '\\033]{query};?\\007'; \
             dd bs=1 count={reply_bytes} 2>/dev/null | tr -d '\\033\\007'; \
             stty sane; printf '\\n'\r"
        ),
    );
    client.wait_screen(session, &expected, |screen| screen.has_line(&expected));
}

#[test]
fn selection_requests_reach_frames_and_copy_returns_the_selected_text() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("select"));
    client.attach(&id);
    client.input(&id, "echo pick-$((1+1)) other\r");
    client.wait_screen(&id, "echo output", |screen| screen.has_line("pick-2 other"));
    let row = client.screens[&id]
        .lines
        .iter()
        .position(|line| line == "pick-2 other")
        .unwrap() as u16;

    let select_word = || ClientMessage::Select {
        session: id.clone(),
        action: SelectAction::Start {
            kind: SelectionKind::Word,
            at: ViewPoint {
                row,
                col: 2,
                side: CellSide::Left,
            },
        },
    };
    let word = SelectionSpan {
        start: (row, 0),
        end: (row, 5),
    };
    client.send(select_word());
    let span = client.wait_for("selection frame", |message| {
        session_frame(message, &id).and_then(|frame| frame.selection)
    });
    assert_eq!(span, word);

    client.send(ClientMessage::Select {
        session: id.clone(),
        action: SelectAction::Clear,
    });
    client.wait_for("cleared selection", |message| {
        session_frame(message, &id)
            .filter(|frame| frame.selection.is_none())
            .map(|_| ())
    });

    client.send(select_word());
    let span = client.wait_for("selection frame again", |message| {
        session_frame(message, &id).and_then(|frame| frame.selection)
    });
    assert_eq!(span, word);
    client.input(&id, "seq 1 60\r");
    client.wait_for("selection pushed off screen", |message| {
        session_frame(message, &id)
            .filter(|frame| frame.selection.is_none())
            .map(|_| ())
    });
    let (copied, parts) = client.copy_selection(&id);
    assert_eq!(copied, "pick-2");
    assert_eq!(parts, 1);
}

#[test]
fn find_requests_select_output_that_can_be_copied_and_clear_it_on_a_miss() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("find"));
    client.attach(&id);
    client.input(&id, "printf 'first\\nmatch-%s\\nlast\\n' actual\r");
    client.wait_screen(&id, "searchable output", |screen| {
        screen.has_line("match-actual")
    });
    let row = client.screens[&id]
        .lines
        .iter()
        .position(|line| line == "match-actual")
        .unwrap() as u16;
    let query = "match-actual";

    let find = |client: &mut Client, query: &str| {
        client.send(ClientMessage::Find {
            session: id.clone(),
            query: query.into(),
            step: FindStep::Refine,
        });
        client.wait_for("find result", |message| match message {
            HostMessage::FindResult { session, found } if *session == id => Some(*found),
            _ => None,
        })
    };

    assert!(find(&mut client, query));
    client.wait_screen(&id, "search selection", |screen| {
        screen.selection
            == Some(SelectionSpan {
                start: (row, 0),
                end: (row, query.len() as u16 - 1),
            })
    });
    assert_eq!(client.copy_selection(&id).0, query);
    assert!(!find(&mut client, "absent-output"));
    client.wait_screen(&id, "cleared search selection", |screen| {
        screen.selection.is_none()
    });
}

#[test]
fn select_all_copies_scrollback_and_clearing_preserves_the_live_prompt() {
    let host = TestHost::start_with(Some(""), &[(".zshrc", ZSHRC)]);
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("buffer"));
    client.attach(&id);
    client.input(&id, "printf 'copy-output-%03d\\n' {1..60}\r");
    client.wait_screen(&id, "numbered output and the next prompt", |screen| {
        screen
            .lines
            .windows(2)
            .any(|lines| lines == ["copy-output-060", "$"])
    });

    client.send(ClientMessage::Select {
        session: id.clone(),
        action: SelectAction::All,
    });
    let (copied, _) = client.copy_selection(&id);
    assert!(copied.lines().any(|line| line == "copy-output-001"));
    assert!(copied.lines().any(|line| line == "copy-output-060"));

    client.send(ClientMessage::ClearAboveCursor {
        session: id.clone(),
    });
    let cleared = client.wait_for("cleared buffer", |message| {
        session_frame(message, &id).filter(|frame| frame.history_size == 0)
    });
    assert_eq!(cleared.display_offset, 0);
    assert_eq!(cleared.selection, None);
    assert_eq!(client.screens[&id].lines[0], "$");

    client.input(&id, "echo after-clear-$((40+2))\r");
    client.wait_screen(&id, "output after clearing", |screen| {
        screen.has_line("after-clear-42")
    });
}

#[test]
fn select_all_copies_large_output_in_multiple_clipboard_parts() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("large-copy"));
    client.attach(&id);
    client.send(ClientMessage::Resize {
        session: id.clone(),
        size: GridSize { cols: 1024, ..SIZE },
    });
    client.input(
        &id,
        "awk 'BEGIN { for (i=1; i<=1200; i++) printf \"copy-output-%04d-%01000d\\n\", i, 0 }'\r",
    );
    let padding = "0".repeat(1000);
    let expected: Vec<_> = (1..=1200)
        .map(|number| format!("copy-output-{number:04}-{padding}"))
        .collect();
    let last = &expected[1199];
    client.wait_screen(&id, "large numbered output and the next prompt", |screen| {
        screen
            .lines
            .windows(2)
            .any(|lines| lines == [last.as_str(), "$"])
    });

    client.send(ClientMessage::Select {
        session: id.clone(),
        action: SelectAction::All,
    });
    let (copied, parts) = client.copy_selection(&id);
    assert!(parts > 1);
    let lines: Vec<_> = copied
        .lines()
        .filter(|line| line.starts_with("copy-output-"))
        .collect();
    assert!(lines == expected, "the copied lines differ from the output");
}

#[test]
fn resize_reaches_frames_and_the_terminal() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("resize"));
    client.attach(&id);

    let size = GridSize {
        cols: 100,
        rows: 30,
        ..SIZE
    };
    client.send(ClientMessage::Resize {
        session: id.clone(),
        size,
    });
    let frame = client.wait_for("resized frame", |message| {
        session_frame(message, &id).filter(|frame| frame.cols == 100)
    });
    assert!(frame.full);
    assert_eq!((frame.cols, frame.rows, frame.lines.len()), (100, 30, 30));

    client.input(&id, "stty size\r");
    client.wait_screen(&id, "stty size output", |screen| screen.has_line("30 100"));
}

#[test]
fn invalid_creates_are_rejected_without_a_session() {
    let host = TestHost::start_with(Some(""), &[(".zshrc", ZSHRC)]);
    let (mut client, _) = host.connect();
    let file = host.dir.join("file");
    fs::write(&file, "").unwrap();
    let valid = host.folder("valid");
    let cases = [
        (host.dir.join("missing"), None, "not accessible"),
        (PathBuf::from("relative/folder"), None, "not absolute"),
        (file, None, "not a directory"),
        (
            valid.clone(),
            Some(Resume {
                line: "ls\rrm x".into(),
                submit: false,
                cwd: valid.clone(),
                program_name: None,
            }),
            "control characters",
        ),
        (
            valid.clone(),
            Some(Resume {
                line: "sleep 30".into(),
                submit: false,
                cwd: valid,
                program_name: Some("bin/sleep".into()),
            }),
            "invalid program name",
        ),
    ];
    for (cwd, resume, expected) in cases {
        let id = new_session_id();
        client.send(ClientMessage::Create {
            session: id.clone(),
            cwd,
            size: SIZE,
            scrollback_lines: 10_000,
            resume,
        });
        let message = client.wait_for("Created", |message| match message {
            HostMessage::SessionChanged(info) => panic!("unexpected session {info:?}"),
            HostMessage::Created { session, result } if *session == id => Some(result.clone()),
            _ => None,
        });
        let message = message.expect_err("invalid create rejected");
        assert!(message.contains(expected), "{message}");
    }
    assert!(
        client
            .drain()
            .iter()
            .all(|message| !matches!(message, HostMessage::SessionChanged(_)))
    );
    let (_other, sessions) = host.connect();
    assert!(sessions.is_empty());

    let existing = client.create(&host.folder("existing"));
    client.send(ClientMessage::Create {
        session: existing.clone(),
        cwd: host.folder("existing"),
        size: SIZE,
        scrollback_lines: 10_000,
        resume: None,
    });
    let duplicate = client.wait_for("Created for a duplicate ID", |message| match message {
        HostMessage::Created { session, result } if *session == existing => Some(result.clone()),
        _ => None,
    });
    assert!(
        duplicate
            .expect_err("duplicate ID rejected")
            .contains("already exists")
    );
}

#[test]
fn create_above_the_scrollback_limit_is_rejected_without_a_session() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let id = new_session_id();
    client.send(ClientMessage::Create {
        session: id.clone(),
        cwd: host.folder("scrollback"),
        size: SIZE,
        scrollback_lines: protocol::MAX_SCROLLBACK_LINES + 1,
        resume: None,
    });
    let result = client.wait_for("Created", |message| match message {
        HostMessage::SessionChanged(info) => panic!("unexpected session {info:?}"),
        HostMessage::Created { session, result } if *session == id => Some(result.clone()),
        _ => None,
    });
    assert!(
        result
            .expect_err("invalid scrollback rejected")
            .contains("scrollback")
    );
    let (_other, sessions) = host.connect();
    assert!(sessions.is_empty());
}

#[test]
fn hangul_output_uses_wide_and_spacer_cells() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("hangul"));
    client.attach(&id);

    client.input(&id, "printf '\\355\\225\\234\\352\\270\\200\\n'\r");
    let (frame, row) = client.wait_for("Hangul row", |message| {
        let frame = session_frame(message, &id)?;
        let row = frame
            .lines
            .iter()
            .position(|line| line.cells.first().is_some_and(|cell| cell.ch == '한'))?;
        Some((frame, row))
    });
    let cells = &frame.lines[row].cells;
    let flags = |col: usize| frame.styles[usize::from(cells[col].style)].flags;
    assert_eq!(
        cells[..4].iter().map(|cell| cell.ch).collect::<String>(),
        "한 글 "
    );
    assert_eq!(
        [flags(0), flags(1), flags(2), flags(3)],
        [
            style_flags::WIDE,
            style_flags::WIDE_SPACER,
            style_flags::WIDE,
            style_flags::WIDE_SPACER
        ]
    );
}

#[test]
fn agent_status_is_broadcast_and_working_ends_with_the_reporting_program() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("status"));

    client.input(
        &id,
        "sh -c \"printf '\\033]7501;state=working:app=probe\\007'; sleep 0.5\"\r",
    );
    let working = client.wait_for("working status", |message| {
        session_changed(message, &id)?.status
    });
    assert_eq!(
        (working.state, working.app.as_deref()),
        (ProgramState::Working, Some("probe"))
    );
    let after_exit = client.wait_for("status after the program exits", |message| {
        session_changed(message, &id).filter(|info| info.status.is_none())
    });
    assert_eq!(after_exit.exit, None);

    client.input(
        &id,
        "printf '\\033]7501;state=done:title=ZG9uZQ\\033\\\\'\r",
    );
    let done = client.wait_for("done status", |message| {
        session_changed(message, &id)?.status
    });
    assert_eq!(
        (done.state, done.title.as_deref(), done.seen),
        (ProgramState::Done, Some("done"), false)
    );

    client.send(ClientMessage::MarkSeen {
        session: id.clone(),
    });
    let seen = client.wait_for("seen status", |message| {
        session_changed(message, &id)?.status
    });
    assert_eq!((seen.state, seen.seen), (ProgramState::Done, true));
}

#[test]
fn zsh_bells_and_notifications_request_attention_until_marked_seen() {
    let host = TestHost::start_with(Some(""), &[(".zshrc", ZSHRC)]);
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("attention"));
    client.attach(&id);

    for (command, expected_message) in [
        ("printf '\\007'\r", None),
        (
            "printf '\\033]9;Check the log\\007'\r",
            Some("Check the log"),
        ),
    ] {
        client.input(&id, command);
        let status = client.wait_for("attention status", |message| {
            session_changed(message, &id)?.status
        });
        assert_eq!(
            (
                status.state,
                status.seen,
                status.title.as_deref(),
                status.message.as_deref()
            ),
            (ProgramState::Attention, false, None, expected_message),
        );

        client.send(ClientMessage::MarkSeen {
            session: id.clone(),
        });
        client.wait_for("attention removed after MarkSeen", |message| {
            session_changed(message, &id).filter(|info| info.status.is_none())
        });
    }
}

#[test]
fn terminal_bells_reach_connections_subscribed_to_the_session() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("bell"));
    client.attach(&id);
    let (mut subscriber, _) = host.connect();
    subscriber.attach(&id);
    let (mut unsubscribed, _) = host.connect();

    client.input(&id, "printf '\\007'\r");
    for connection in [&mut client, &mut subscriber] {
        connection.wait_for("the subscribed session's bell", |message| {
            matches!(message, HostMessage::Bell { session } if *session == id).then_some(())
        });
    }
    unsubscribed.wait_for("attention broadcast", |message| {
        assert!(!matches!(message, HostMessage::Bell { .. }));
        let info = session_changed(message, &id)?;
        assert_eq!(info.status?.state, ProgramState::Attention);
        Some(())
    });
    while let Some(message) = unsubscribed.recv_timeout(QUIET) {
        assert!(!matches!(message, HostMessage::Bell { .. }));
    }
}

#[test]
fn working_status_stays_while_a_program_that_replaced_the_shell_runs() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("exec"));

    client.input(
        &id,
        "exec /bin/sh -c \"printf '\\033]7501;state=working:app=exec\\007'; sleep 0.6; printf '\\033]0;midway\\007'; sleep 0.6; exit 7\"\r",
    );
    let working = client.wait_for("working status", |message| {
        session_changed(message, &id)?.status
    });
    assert_eq!(
        (working.state, working.app.as_deref()),
        (ProgramState::Working, Some("exec"))
    );
    let midway = client.wait_for("the title set while the program runs", |message| {
        session_changed(message, &id).filter(|info| info.title.as_deref() == Some("midway"))
    });
    assert_eq!(
        midway.status.map(|status| status.state),
        Some(ProgramState::Working)
    );
    client.wait_for("the session to end with its program", |message| {
        matches!(message, HostMessage::SessionRemoved(removed) if *removed == id).then_some(())
    });
}

#[test]
fn working_status_stays_while_its_program_runs_a_foreground_job() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("job"));
    client.attach(&id);

    client.input(
        &id,
        "/bin/zsh -fic \"printf '\\033]7501;state=working:app=job\\007'; /bin/sh -c 'sleep 0.3; echo child; sleep 0.3'; echo job-ended-$((1+1)); sleep 0.6\"\r",
    );
    client.wait_for("working status", |message| {
        session_changed(message, &id)?
            .status
            .filter(|status| status.state == ProgramState::Working)
    });
    let mut job_ended = false;
    client.wait_for("status after the program exits", |message| {
        if let Some(frame) = session_frame(message, &id) {
            job_ended |= frame
                .lines
                .iter()
                .any(|line| line_text(line).contains("job-ended-2"));
        }
        session_changed(message, &id).filter(|info| info.status.is_none())
    });
    assert!(
        job_ended,
        "working ended while its program was still running"
    );
}

#[test]
fn working_status_ends_when_its_program_exits_in_a_nested_shell() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("nested"));

    client.input(&id, "/bin/zsh -fi\r");
    client.input(
        &id,
        "sh -c \"printf '\\033]7501;state=working:app=script\\007'; sleep 3 & exit 0\"\r",
    );
    client.wait_for("working status", |message| {
        session_changed(message, &id)?
            .status
            .filter(|status| status.state == ProgramState::Working)
    });
    client.wait_for("status after the program exits", |message| {
        session_changed(message, &id).filter(|info| info.status.is_none())
    });
}

#[test]
fn working_status_ends_with_its_program_after_the_shell_replaced_itself() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("reexec"));

    client.input(&id, "exec /bin/zsh -fi\r");
    client.input(
        &id,
        "sh -c \"printf '\\033]7501;state=working:app=probe\\007'; sleep 0.5\"\r",
    );
    let working = client.wait_for("working status", |message| {
        session_changed(message, &id)?.status
    });
    assert_eq!(working.state, ProgramState::Working);
    let after_exit = client.wait_for("status after the program exits", |message| {
        session_changed(message, &id).filter(|info| info.status.is_none())
    });
    assert_eq!(after_exit.exit, None);
}

#[test]
fn sessions_survive_disconnects_until_killed_and_the_idle_host_exits() {
    let mut host = TestHost::start();
    let project = fs::canonicalize(host.folder("kill")).unwrap();
    let (mut first, _) = host.connect();
    let id = first.create(&project);
    drop(first);

    let (mut second, sessions) = host.connect();
    let info = sessions
        .iter()
        .find(|info| info.id == id)
        .expect("session listed after reconnecting")
        .clone();
    assert_eq!(info.cwd.as_deref(), Some(project.as_path()));
    second.attach(&id);
    second.input(&id, "echo again-$((1+1)) $$\r");
    let pid_line = format!("again-2 {}", info.pid);
    second.wait_screen(&id, "output from the same shell", |screen| {
        screen.has_line(&pid_line)
    });

    second.send(ClientMessage::Kill {
        session: id.clone(),
    });
    second.wait_for("SessionRemoved", |message| {
        matches!(message, HostMessage::SessionRemoved(removed) if *removed == id).then_some(())
    });
    assert_process_ended(info.pid as i32);
    assert!(
        host.process.try_wait().unwrap().is_none(),
        "host keeps running while a connection is open"
    );

    drop(second);
    assert!(host.wait_exit().success());
    assert!(!host.socket.exists());
}

#[test]
fn shutdown_ends_attached_and_unattached_sessions_and_releases_the_socket() {
    let mut host = TestHost::start_with(Some("zsh"), &[("zsh/.zshrc", ZSHRC)]);
    let folder = host.folder("quit");
    let (mut client, _) = host.connect();
    let idle = client.create_with(&folder, None);
    client.attach(&idle.id);
    let busy = client.create_with(&folder, None);
    client.input(&busy.id, "/bin/sleep 30\r");
    client.wait_info(&busy.id, "sleep in the unattached session", |info| {
        info.process.as_deref() == Some("sleep")
    });
    let child = Command::new("/usr/bin/pgrep")
        .args(["-P", &busy.pid.to_string(), "-x", "sleep"])
        .output()
        .unwrap();
    assert!(child.status.success());
    let program_pid: i32 = String::from_utf8(child.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    client.send(ClientMessage::CheckQuit);
    assert_eq!(
        client.wait_for("programs running at quit", |message| match message {
            HostMessage::QuitPrograms(running) => Some(running.clone()),
            _ => None,
        }),
        vec![QuitProgram {
            program: "sleep".into(),
            cwd: Some(folder)
        }]
    );
    client.send(ClientMessage::Shutdown {
        only_if_empty: true,
    });
    client.wait_for("shutdown refused with open sessions", |message| {
        matches!(message, HostMessage::ShutdownRefused).then_some(())
    });
    client.send(ClientMessage::Shutdown {
        only_if_empty: false,
    });
    client.wait_for("shutdown completed", |message| {
        matches!(message, HostMessage::ShutdownComplete).then_some(())
    });
    assert!(host.wait_exit().success());
    assert!(!host.socket.exists());
    for pid in [idle.pid as i32, busy.pid as i32, program_pid] {
        assert_process_ended(pid);
    }
}

#[test]
fn shutdown_forces_a_shell_that_ignores_hup_and_leaves_a_nohup_job_running() {
    let mut host = TestHost::start_with(Some("zsh"), &[("zsh/.zshrc", ZSHRC)]);
    let folder = host.folder("bounded-quit");
    let (mut client, _) = host.connect();
    let shell = client.create_with(&folder, None);
    let background_shell = client.create_with(&folder, None);
    client.attach(&background_shell.id);
    let start_nohup = |client: &mut Client, setup: &str, file: &str| {
        client.input(
            &background_shell.id,
            &format!(
                "{setup}/usr/bin/nohup /bin/sh -c 'echo \"$$\" > {file}; exec /bin/sleep 10' </dev/null >/dev/null 2>&1 &\r"
            ),
        );
        let pid_file = folder.join(file);
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Ok(contents) = fs::read_to_string(&pid_file)
                && contents.ends_with('\n')
            {
                break contents.trim().parse::<libc::pid_t>().unwrap();
            }
            assert!(Instant::now() < deadline, "nohup job did not start");
            thread::sleep(Duration::from_millis(20));
        }
    };
    let separate_group = start_nohup(&mut client, "", "separate-group.pid");
    let background_group = unsafe { libc::getpgid(separate_group) };
    assert!(background_group > 0 && background_group != background_shell.pid as libc::pid_t);
    let same_group = start_nohup(&mut client, "unsetopt MONITOR; ", "same-group.pid");
    assert_eq!(
        unsafe { libc::getpgid(same_group) },
        background_shell.pid as libc::pid_t
    );
    client.input(&background_shell.id, "trap '' HUP; exec /bin/sleep 10\r");
    client.wait_info(
        &background_shell.id,
        "the HUP-resistant shell sharing the job's group",
        |info| info.process.as_deref() == Some("sleep"),
    );

    client.attach(&shell.id);
    client.input(&shell.id, "trap '' HUP; exec /bin/sleep 10\r");
    client.wait_info(
        &shell.id,
        "the shell execed sleep with SIGHUP ignored",
        |info| info.process.as_deref() == Some("sleep"),
    );

    let requested = Instant::now();
    let deadline = requested + Duration::from_secs(5);
    client.send(ClientMessage::Shutdown {
        only_if_empty: false,
    });
    assert!(host.wait_exit_by(deadline).success());
    let elapsed = requested.elapsed();
    assert!(
        (Duration::from_secs(2)..Duration::from_secs(5)).contains(&elapsed),
        "host exited after {elapsed:?}"
    );
    for background in [separate_group, same_group] {
        let background_state = Command::new("/bin/ps")
            .args(["-p", &background.to_string(), "-o", "state="])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&background_state.stdout);
        assert!(
            background_state.status.success()
                && !state.trim().is_empty()
                && !state.trim().starts_with('Z'),
            "nohup job {background} did not survive host shutdown"
        );
        unsafe { libc::kill(background, libc::SIGTERM) };
    }
    assert!(!host.socket.exists());
    for pid in [shell.pid, background_shell.pid] {
        assert_eq!(unsafe { libc::kill(pid as libc::pid_t, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }
}

#[test]
fn shutdown_forces_the_foreground_group_that_ignores_hup() {
    let mut host = TestHost::start_with(Some("zsh"), &[("zsh/.zshrc", ZSHRC)]);
    let (mut client, _) = host.connect();
    let shell = client.create_with(&host.folder("foreground-quit"), None);
    client.attach(&shell.id);
    client.input(
        &shell.id,
        "/bin/sh -c 'trap \"\" HUP; echo ready-$$; exec /bin/sleep 10'\r",
    );
    let program = client.wait_for("HUP-resistant foreground program", |message| {
        let frame = session_frame(message, &shell.id)?;
        frame.lines.iter().find_map(|line| {
            line_text(line)
                .strip_prefix("ready-")?
                .parse::<libc::pid_t>()
                .ok()
        })
    });
    assert_ne!(program, shell.pid as libc::pid_t);
    assert_eq!(unsafe { libc::getpgid(program) }, program);

    let deadline = Instant::now() + Duration::from_secs(5);
    client.send(ClientMessage::Shutdown {
        only_if_empty: false,
    });
    client.wait_for("shutdown completed", |message| {
        matches!(message, HostMessage::ShutdownComplete).then_some(())
    });
    assert_eq!(unsafe { libc::kill(-program, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
    assert!(host.wait_exit_by(deadline).success());
    assert!(
        Instant::now() < deadline,
        "host did not exit within the bound"
    );
    assert!(!host.socket.exists());
}

#[cfg(target_os = "macos")]
#[test]
fn zsh_without_hooks_leaves_same_group_background_jobs_running() {
    let mut host = TestHost::start_process(
        |_| {},
        |socket| {
            host_process_command(socket)
                .env(ZSH_ENV, "")
                .env(ZSH_NO_RCS_ENV, "1")
                .spawn()
                .unwrap()
        },
    );
    let (mut client, _) = host.connect();
    let mut sessions = Vec::new();
    for folder in ["close", "shutdown"] {
        let shell = client.create_with(&host.folder(folder), None);
        client.attach(&shell.id);
        client.input(
            &shell.id,
            concat!(
                "PS1='$ '; unsetopt MONITOR; /bin/sh -c 'trap \"\" HUP; ",
                "echo $$ > bg.pid; exec /bin/sleep 30' </dev/null >/dev/null 2>&1 & ",
                "until [[ -s bg.pid ]]; do /bin/sleep 0.01; done; echo bg-$!\r",
            ),
        );
        let background_pid = |screen: &Screen| {
            screen.lines.windows(2).find_map(|lines| {
                if lines[1] != "$" {
                    return None;
                }
                lines[0].strip_prefix("bg-")?.parse::<i32>().ok()
            })
        };
        client.wait_screen(&shell.id, "background job and empty prompt", |screen| {
            background_pid(screen).is_some()
        });
        let background = background_pid(&client.screens[&shell.id]).unwrap();
        assert_eq!(unsafe { libc::getpgid(background) }, shell.pid as i32);
        sessions.push((shell.id, background));
    }

    client.send(ClientMessage::CheckQuit);
    client.wait_for("no quit confirmation at the empty prompts", |message| {
        let HostMessage::QuitPrograms(running) = message else {
            return None;
        };
        assert!(running.is_empty(), "{running:?}");
        Some(())
    });
    let close = &sessions[0].0;
    client.send(ClientMessage::Close {
        sessions: vec![close.clone()],
    });
    client.wait_for(
        "session closed without confirmation",
        |message| match message {
            HostMessage::SessionRemoved(id) if id == close => Some(()),
            HostMessage::CloseRefused { running, .. } => {
                panic!("unexpected confirmation: {running:?}")
            }
            _ => None,
        },
    );
    client.send(ClientMessage::Shutdown {
        only_if_empty: false,
    });
    client.wait_for("shutdown completed", |message| {
        matches!(message, HostMessage::ShutdownComplete).then_some(())
    });
    assert!(host.wait_exit().success());
    for (_, pid) in sessions {
        let result = Command::new("/bin/ps")
            .args(["-p", &pid.to_string(), "-o", "state="])
            .output()
            .unwrap();
        unsafe { libc::kill(pid, libc::SIGTERM) };
        let state = String::from_utf8_lossy(&result.stdout);
        assert!(
            result.status.success() && !state.trim().is_empty() && !state.trim().starts_with('Z'),
            "background job {pid} did not survive"
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn zsh_shutdown_leaves_first_precmd_background_job_running() {
    let rc = format!(
        r#"{ZSHRC}unsetopt MONITOR
function start_background_job {{
    if [[ ! -e bg.pid ]]; then
        /bin/sleep 1
        /bin/sh -c 'trap "" HUP; echo $$ > bg.pid; exec /bin/sleep 30' </dev/null >/dev/null 2>&1 &
        until [[ -s bg.pid ]]; do /bin/sleep 0.01; done
    fi
}}
precmd_functions+=(start_background_job)
"#
    );
    let mut host = TestHost::start_with(Some("zsh"), &[("zsh/.zshrc", &rc)]);
    let project = host.folder("first-precmd-quit");
    let (mut client, _) = host.connect();
    let shell = client.create_with(&project, None);
    client.attach(&shell.id);
    client.wait_screen(&shell.id, "the first empty prompt", |screen| {
        screen.has_line("$")
    });
    let background = fs::read_to_string(project.join("bg.pid"))
        .unwrap()
        .trim()
        .parse::<libc::pid_t>()
        .unwrap();
    assert_eq!(
        unsafe { libc::getpgid(background) },
        shell.pid as libc::pid_t
    );

    client.send(ClientMessage::Shutdown {
        only_if_empty: false,
    });
    let status = host.wait_exit();
    let result = Command::new("/bin/ps")
        .args(["-p", &background.to_string(), "-o", "state="])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&result.stdout);
    let survived =
        result.status.success() && !state.trim().is_empty() && !state.trim().starts_with('Z');
    if survived {
        assert_eq!(unsafe { libc::kill(background, libc::SIGTERM) }, 0);
        assert_process_ended(background);
    }
    assert!(status.success());
    assert!(
        survived,
        "precmd background job did not survive host shutdown"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn shutdown_forces_only_current_command_processes_in_the_shell_group() {
    let mut host = TestHost::start_with(Some("zsh"), &[("zsh/.zshrc", ZSHRC)]);
    let (mut client, _) = host.connect();
    let project = host.folder("same-group-quit");
    let shell = client.create_with(&project, None);
    client.attach(&shell.id);
    client.input(
        &shell.id,
        concat!(
            "unsetopt MONITOR ZLE; /usr/bin/nohup /bin/bash -c '",
            "for ((i=0; i<100; i++)); do [[ -f spawn ]] && break; /bin/sleep 0.1; done; ",
            "[[ -f spawn ]] || exit; /bin/sleep 30 & echo \"$!\" > bg.pid; wait' ",
            "</dev/null >/dev/null 2>&1 & echo bg-$!\r",
        ),
    );
    let background_pid = |screen: &Screen| {
        screen.lines.windows(2).find_map(|lines| {
            if lines[1] != "$" {
                return None;
            }
            lines[0].strip_prefix("bg-")?.parse::<i32>().ok()
        })
    };
    client.wait_screen(&shell.id, "the background job and next prompt", |screen| {
        background_pid(screen).is_some()
    });
    let background = background_pid(&client.screens[&shell.id]).unwrap();
    assert_idle_shell(&mut client, &shell.id);
    fs::write(project.join("spawn"), "").unwrap();
    let deadline = Instant::now() + TIMEOUT;
    let late_child = loop {
        if let Ok(contents) = fs::read_to_string(project.join("bg.pid"))
            && let Ok(pid) = contents.trim().parse::<i32>()
        {
            break pid;
        }
        assert!(Instant::now() < deadline, "the nohup child did not start");
        thread::sleep(Duration::from_millis(20));
    };
    client.send(ClientMessage::CheckQuit);
    assert!(
        client.wait_for("no programs to confirm at the empty prompt", |message| {
            match message {
                HostMessage::QuitPrograms(running) => Some(running.is_empty()),
                _ => None,
            }
        })
    );
    assert!(client.infos[&shell.id].process.is_none());
    client.input(
        &shell.id,
        "/usr/bin/true; /bin/sh -c 'trap \"\" HUP; /bin/sleep 30 & echo ready-$$-$!; wait'\r",
    );
    let (program, child) = client.wait_for("the foreground program and its child", |message| {
        session_frame(message, &shell.id)?
            .lines
            .iter()
            .find_map(|line| {
                let text = line_text(line);
                let (program, child) = text.strip_prefix("ready-")?.split_once('-')?;
                Some((program.parse::<i32>().ok()?, child.parse::<i32>().ok()?))
            })
    });
    for pid in [background, late_child, program, child] {
        assert_eq!(unsafe { libc::getpgid(pid) }, shell.pid as i32);
    }
    client.wait_info(&shell.id, "sh in the foreground", |info| {
        info.process.as_deref() == Some("sh")
    });
    client.send(ClientMessage::Close {
        sessions: vec![shell.id.clone()],
    });
    client.wait_for("close confirmation for the current sh", |message| {
        let HostMessage::CloseRefused { sessions, running } = message else {
            return None;
        };
        assert_eq!(sessions, std::slice::from_ref(&shell.id));
        assert_eq!(
            running.as_slice(),
            [RunningProgram {
                session: shell.id.clone(),
                program: "sh".into(),
            }]
        );
        Some(())
    });

    client.send(ClientMessage::Shutdown {
        only_if_empty: false,
    });
    client.wait_for("shutdown completed", |message| {
        matches!(message, HostMessage::ShutdownComplete).then_some(())
    });
    assert!(host.wait_exit().success());
    for pid in [shell.pid as i32, program, child] {
        assert_process_ended(pid);
    }
    for pid in [late_child, background] {
        let result = Command::new("/bin/ps")
            .args(["-p", &pid.to_string(), "-o", "state="])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&result.stdout);
        assert!(
            result.status.success() && !state.trim().is_empty() && !state.trim().starts_with('Z'),
            "nohup process {pid} did not survive host shutdown"
        );
    }
    unsafe { libc::kill(late_child, libc::SIGTERM) };
}

#[cfg(target_os = "macos")]
#[test]
fn shutdown_reports_final_info_with_a_fifo_claude_registration() {
    let mut host = TestHost::start();
    let project = host.folder("fifo-registration");
    let bin = host.folder("bin");
    let config = host.folder("claude-config");
    symlink(std::env::current_exe().unwrap(), bin.join("claude")).unwrap();
    let (mut client, _) = host.connect();
    let claude = client.create(&project);
    let responsive = client.create(&project);
    client.input(
        &claude,
        &format!(
            "PATH='{}':$PATH {AGENT_ENV}=1 CLAUDE_CONFIG_DIR='{}' claude agent_process --exact --ignored --nocapture --quiet\r",
            bin.display(),
            config.display()
        ),
    );
    client.wait_info(&claude, "the last reported Claude command", |info| {
        info.process.as_deref() == Some("claude") && info.resume.is_some()
    });
    let mut registrations = fs::read_dir(config.join("sessions")).unwrap();
    let registration = registrations.next().unwrap().unwrap().path();
    assert!(registrations.next().is_none());
    fs::rename(&registration, registration.with_extension("saved")).unwrap();
    let fifo = CString::new(registration.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);

    let deadline = Instant::now() + Duration::from_secs(5);
    client.send(ClientMessage::Shutdown {
        only_if_empty: false,
    });
    let mut claude_reported = false;
    let mut responsive_reported = false;
    client.wait_for(
        "shutdown completed with a FIFO registration",
        |message| match message {
            HostMessage::FinalSessionInfo(info) => {
                claude_reported |= info.id == claude;
                responsive_reported |= info.id == responsive;
                None
            }
            HostMessage::ShutdownComplete => Some(()),
            _ => None,
        },
    );
    assert!(claude_reported, "the FIFO prevented final session info");
    assert!(
        responsive_reported,
        "the responsive session's final info was lost"
    );
    assert!(host.wait_exit_by(deadline).success());
    assert!(
        Instant::now() < deadline,
        "host did not exit within the bound"
    );
    assert!(!host.socket.exists());
}

#[test]
fn final_session_info_reaches_clients_before_the_shutdown_connection_closes() {
    let mut host = TestHost::start_with(Some("zsh"), &[("zsh/.zshrc", ZSHRC)]);
    let (mut client, _) = host.connect();
    let (mut observer, _) = host.connect();
    let session = client.create(&host.folder("initial"));
    let folder = host.folder("final");
    client.input(
        &session,
        &format!("cd '{}'\r/bin/sleep 30\r", folder.display()),
    );
    client.wait_info(&session, "running command in the new folder", |info| {
        info.cwd.as_ref() == Some(&folder) && info.process.as_deref() == Some("sleep")
    });
    client.send(ClientMessage::Shutdown {
        only_if_empty: false,
    });
    for connection in [&mut client, &mut observer] {
        let final_info =
            connection.wait_for(
                "final information before completion",
                |message| match message {
                    HostMessage::FinalSessionInfo(info) if info.id == session => Some(info.clone()),
                    HostMessage::ShutdownComplete => {
                        panic!("shutdown completed before the final session info")
                    }
                    _ => None,
                },
            );
        assert_eq!(final_info.cwd.as_ref(), Some(&folder));
        assert_eq!(
            final_info.resume,
            Some(Resume {
                line: "/bin/sleep 30".into(),
                submit: false,
                cwd: folder.clone(),
                program_name: Some("sleep".into()),
            })
        );
        connection.wait_for("shutdown completed", |message| {
            matches!(message, HostMessage::ShutdownComplete).then_some(())
        });
        assert_eq!(
            connection.messages.recv_timeout(TIMEOUT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }
    assert!(host.wait_exit().success());
}

#[test]
fn shutdown_completes_when_its_requesting_client_disconnects_immediately() {
    let mut host = TestHost::start();
    let (mut client, _) = host.connect();
    let shell = client.create_with(&host.folder("disconnect"), None);
    client.send(ClientMessage::Shutdown {
        only_if_empty: false,
    });
    drop(client);
    assert!(host.wait_exit().success());
    assert!(!host.socket.exists());
    assert_process_ended(shell.pid as i32);
}

#[test]
fn the_host_reports_the_content_identity_of_its_own_executable() {
    let mut host = TestHost::start();
    let (client, _) = host.connect();
    assert_eq!(
        client.host_identity,
        protocol::executable_identity(&std::env::current_exe().unwrap()).unwrap()
    );
    let other = Path::new(env!("CARGO_BIN_EXE_fief-host"));
    assert_ne!(
        client.host_identity,
        protocol::executable_identity(other).unwrap()
    );
    drop(client);
    assert!(host.wait_exit().success());
}

fn assert_process_ended(pid: i32) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if unsafe { libc::kill(pid, 0) } != 0 {
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ESRCH)
            );
            return;
        }
        assert!(Instant::now() < deadline, "process {pid} is still running");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn every_connection_gets_session_changes_but_only_subscribers_get_frames() {
    let host = TestHost::start();
    let (mut attached, _) = host.connect();
    let (mut watching, _) = host.connect();
    let id = attached.create(&host.folder("two"));
    watching.wait_for("SessionChanged on the other connection", |message| {
        session_changed(message, &id)
    });

    attached.attach(&id);
    attached.input(&id, "echo only-$((2+3))\r");
    attached.wait_screen(&id, "echo output", |screen| screen.has_line("only-5"));
    assert!(
        watching
            .drain()
            .iter()
            .all(|message| !matches!(message, HostMessage::Frame(_)))
    );

    attached.send(ClientMessage::Detach {
        session: id.clone(),
    });
    attached.drain();
    attached.input(&id, "echo detached\r");
    assert!(
        attached
            .drain()
            .iter()
            .all(|message| !matches!(message, HostMessage::Frame(_)))
    );
}

#[test]
fn foreground_program_and_cwd_follow_the_shell() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let project = host.folder("probe");
    let sub = fs::canonicalize(host.folder("probe/sub")).unwrap();
    let id = client.create(&project);

    client.input(&id, "sleep 1");
    client.drain();
    thread::sleep(Duration::from_millis(600));
    client.input(&id, "\r");
    client.wait_for("sleep in the foreground", |message| {
        session_changed(message, &id).filter(|info| info.process.as_deref() == Some("sleep"))
    });
    client.wait_for("shell back in the foreground", |message| {
        session_changed(message, &id).filter(|info| info.process.is_none())
    });

    client.input(&id, "cd sub\r");
    client.wait_for("new cwd", |message| {
        session_changed(message, &id).filter(|info| info.cwd.as_deref() == Some(sub.as_path()))
    });
}

#[test]
fn git_head_follows_the_session_cwd_and_uses_the_nearest_git_entry() {
    let host = TestHost::start_with(
        None,
        &[
            ("project/.git/HEAD", "ref: refs/heads/feature/start\n"),
            ("project/sub/.keep", ""),
            ("project/invalid/.git/HEAD", "ref: refs/heads/.invalid\n"),
            ("outside/.keep", ""),
        ],
    );
    let (mut client, _) = host.connect();
    let outside = host.dir.join("outside");
    let invalid = host.dir.join("project/invalid");
    let branch = Some(GitHead::Branch("feature/start".into()));
    let id = client.create(&host.dir.join("project/sub"));
    client.wait_info(&id, "the enclosing worktree branch", |info| {
        info.git.as_ref().map(|git| &git.head) == branch.as_ref()
    });
    client.input(&id, "cd ../invalid\r");
    client.wait_info(&id, "the .invalid HEAD without a branch", |info| {
        info.cwd.as_deref() == Some(invalid.as_path()) && info.git.is_none()
    });
    client.input(&id, "cd ../sub\r");
    client.wait_info(&id, "back in the enclosing worktree", |info| {
        info.git.as_ref().map(|git| &git.head) == branch.as_ref()
    });
    client.input(&id, "cd ../../outside\r");
    client.wait_info(&id, "outside the Git worktree", |info| {
        info.cwd.as_deref() == Some(outside.as_path()) && info.git.is_none()
    });
}

#[test]
fn a_new_cwd_is_never_reported_with_the_branch_of_the_previous_folder() {
    let host = TestHost::start_with(
        None,
        &[
            ("first/.git/HEAD", "ref: refs/heads/first-branch\n"),
            ("second/.git/HEAD", "ref: refs/heads/second-branch\n"),
        ],
    );
    let (mut client, _) = host.connect();
    let second = host.dir.join("second");
    let first_branch = Some(GitHead::Branch("first-branch".into()));
    let id = client.create(&host.dir.join("first"));
    client.wait_info(&id, "the branch of the first folder", |info| {
        info.git.as_ref().map(|git| &git.head) == first_branch.as_ref()
    });
    client.input(&id, "cd ../second\r");
    let moved = client.wait_for("the first report of the second folder", |message| {
        session_changed(message, &id).filter(|info| info.cwd.as_deref() == Some(second.as_path()))
    });
    assert_ne!(
        moved.git.as_ref().map(|git| &git.head),
        first_branch.as_ref()
    );
    client.wait_info(&id, "the branch of the second folder", |info| {
        info.git.as_ref().map(|git| &git.head) == Some(&GitHead::Branch("second-branch".into()))
    });
}

#[test]
fn git_head_follows_absolute_and_relative_gitfiles() {
    let host = TestHost::start_prepared(None, |dir| {
        let absolute = dir.join("metadata/absolute worktree");
        let relative = dir.join("metadata/relative");
        for path in [
            absolute.as_path(),
            relative.as_path(),
            &dir.join("absolute"),
            &dir.join("relative/sub"),
        ] {
            fs::create_dir_all(path).unwrap();
        }
        fs::write(
            dir.join("absolute/.git"),
            format!("gitdir: {}\n", absolute.display()),
        )
        .unwrap();
        fs::write(dir.join("relative/.git"), "gitdir: ../metadata/relative\n").unwrap();
        fs::write(
            absolute.join("HEAD"),
            "0ad21af0123456789abcdef0123456789abcdef0\n",
        )
        .unwrap();
        fs::write(relative.join("HEAD"), "ref: refs/heads/relative\n").unwrap();
    });
    let (mut client, _) = host.connect();
    let absolute = client.create(&host.dir.join("absolute"));
    let relative = client.create(&host.dir.join("relative/sub"));
    client.wait_info(&absolute, "the absolute gitfile's detached HEAD", |info| {
        info.git.as_ref().map(|git| &git.head) == Some(&GitHead::Detached("0ad21af".into()))
    });
    client.wait_info(&relative, "the relative gitfile's branch", |info| {
        info.git.as_ref().map(|git| &git.head) == Some(&GitHead::Branch("relative".into()))
    });
}

#[test]
fn git_head_handles_symlinks_and_ignores_unusable_nearest_metadata() {
    let host = TestHost::start_prepared(None, |dir| {
        let project = dir.join("project");
        for name in [".git", "linked", "dangling", "git-fifo", "head-fifo/.git"] {
            fs::create_dir_all(project.join(name)).unwrap();
        }
        fs::write(project.join(".git/HEAD"), "ref: refs/heads/outer\n").unwrap();
        let metadata = dir.join("metadata");
        fs::create_dir(&metadata).unwrap();
        fs::write(metadata.join("HEAD"), "ref: refs/heads/inner\n").unwrap();
        symlink(&metadata, project.join("linked/.git")).unwrap();
        symlink("missing", project.join("dangling/.git")).unwrap();
        for name in ["git-fifo/.git", "head-fifo/.git/HEAD"] {
            let path = project.join(name);
            let path = CString::new(path.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        }
        let oversized = project.join("oversized/.git");
        fs::create_dir_all(&oversized).unwrap();
        fs::write(
            oversized.join("HEAD"),
            format!("ref: refs/heads/{}\n", "x".repeat(4096)),
        )
        .unwrap();
    });
    let (mut client, _) = host.connect();
    let project = host.dir.join("project");
    let linked = client.create(&project.join("linked"));
    client.wait_info(&linked, "the symlinked repository's branch", |info| {
        info.git.as_ref().map(|git| &git.head) == Some(&GitHead::Branch("inner".into()))
    });
    let id = client.create(&project);
    for name in ["dangling", "git-fifo", "head-fifo", "oversized"] {
        client.wait_info(&id, "the enclosing repository's branch", |info| {
            info.git.as_ref().map(|git| &git.head) == Some(&GitHead::Branch("outer".into()))
        });
        client.input(&id, &format!("cd {name}\r"));
        let cwd = project.join(name);
        client.wait_info(&id, &format!("unusable Git metadata in {name}"), |info| {
            info.cwd.as_deref() == Some(cwd.as_path()) && info.git.is_none()
        });
        client.input(&id, "cd ..\r");
    }
}

#[test]
fn git_head_changes_reach_both_sessions_after_output_from_one() {
    let host = TestHost::start_with(
        Some(""),
        &[
            (".zshrc", ZSHRC),
            ("project/.git/HEAD", "ref: refs/heads/main\n"),
        ],
    );
    let (mut client, _) = host.connect();
    let project = host.dir.join("project");
    let first = client.create(&project);
    let second = client.create(&project);
    client.attach(&first);
    client.attach(&second);
    for session in [&first, &second] {
        client.wait_info(session, "the initial worktree branch", |info| {
            info.git.as_ref().map(|git| &git.head) == Some(&GitHead::Branch("main".into()))
        });
    }
    thread::sleep(Duration::from_secs(2));

    let head = project.join(".git/HEAD");
    fs::write(&head, "ref: refs/heads/feature/changed\n").unwrap();
    client.input(&first, "printf '%s\\n' head-refreshed\r");
    let changed = Some(GitHead::Branch("feature/changed".into()));
    client.wait_info(&first, "branch change in the writing session", |info| {
        info.git.as_ref().map(|git| &git.head) == changed.as_ref()
    });
    client.wait_info(&second, "branch change in the idle session", |info| {
        info.git.as_ref().map(|git| &git.head) == changed.as_ref()
    });

    fs::write(&head, "ref: refs/heads/.invalid\n").unwrap();
    let (mut creator, _) = host.connect();
    creator.create(&project);
    for session in [first, second] {
        client.wait_info(
            &session,
            "branch removed while creating a session",
            |info| info.git.is_none(),
        );
    }
}

#[test]
fn git_head_changes_in_an_idle_folder_after_output_from_another_folder() {
    let host = TestHost::start_with(
        Some(""),
        &[
            (".zshrc", ZSHRC),
            ("idle/.git/HEAD", "ref: refs/heads/main\n"),
            ("writing/.git/HEAD", "ref: refs/heads/writing\n"),
        ],
    );
    let (mut client, _) = host.connect();
    let idle = client.create(&host.dir.join("idle"));
    let writing = client.create(&host.dir.join("writing"));
    client.attach(&idle);
    client.attach(&writing);
    for (session, branch) in [(&idle, "main"), (&writing, "writing")] {
        client.wait_info(session, "the initial branch in each folder", |info| {
            info.git.as_ref().map(|git| &git.head) == Some(&GitHead::Branch(branch.into()))
        });
    }
    thread::sleep(Duration::from_secs(2));

    fs::write(host.dir.join("idle/.git/HEAD"), "ref: refs/heads/dev\n").unwrap();
    client.input(&writing, "printf '%s\\n' other-folder-output\r");
    client.wait_screen(&writing, "output in the other folder", |screen| {
        screen.has_line("other-folder-output")
    });
    client.wait_info(&idle, "the idle folder's new branch", |info| {
        info.git.as_ref().map(|git| &git.head) == Some(&GitHead::Branch("dev".into()))
    });
}

#[test]
fn entering_a_worktree_refreshes_its_idle_session_even_with_the_same_branch_name() {
    let host = TestHost::start_with(
        Some(""),
        &[
            (".zshrc", ZSHRC),
            ("destination/.git/HEAD", "ref: refs/heads/main\n"),
            ("origin/.git/HEAD", "ref: refs/heads/dev\n"),
        ],
    );
    let (mut client, _) = host.connect();
    let destination = host.dir.join("destination");
    let idle = client.create(&destination);
    let moving = client.create(&host.dir.join("origin"));
    let dev = Some(GitHead::Branch("dev".into()));
    client.wait_info(&idle, "the initial destination branch", |info| {
        info.git.as_ref().map(|git| &git.head) == Some(&GitHead::Branch("main".into()))
    });
    client.wait_info(&moving, "the origin branch", |info| {
        info.git.as_ref().map(|git| &git.head) == dev.as_ref()
    });
    client.attach(&idle);
    client.attach(&moving);
    thread::sleep(Duration::from_secs(2));

    fs::write(destination.join(".git/HEAD"), "ref: refs/heads/dev\n").unwrap();
    client.input(&moving, "cd ../destination\r");
    client.wait_info(&moving, "moving into the worktree on dev", |info| {
        info.cwd.as_deref() == Some(destination.as_path())
            && info.git.as_ref().map(|git| &git.head) == dev.as_ref()
    });
    client.wait_info(&idle, "branch change in the idle session", |info| {
        info.git.as_ref().map(|git| &git.head) == dev.as_ref()
    });
}

#[test]
fn image_paste_reaches_a_foreground_program_but_leaves_zsh_input_untouched() {
    let rc = format!("{ZSHRC}bindkey -e\n");
    let host = TestHost::start_with(Some(""), &[(".zshrc", &rc)]);
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("project"));
    client.attach(&id);

    client.input(
        &id,
        "sh -c 'stty raw -echo; printf \"raw ready\\r\\n\"; dd bs=1 count=1 2>/dev/null | od -An -b; stty sane'\r",
    );
    client.wait_screen(&id, "the raw byte reader", |screen| {
        screen.has_line("raw ready")
    });
    client.send(ClientMessage::ForwardImagePaste {
        session: id.clone(),
    });
    client.wait_screen(&id, "the octal value of Ctrl+V", |screen| {
        screen.lines.iter().any(|line| line.trim_start() == "026")
    });

    client.input(&id, "echo at-prompt");
    client.wait_screen(&id, "the entered line", |screen| {
        screen.has_line("$ echo at-prompt")
    });
    client.send(ClientMessage::ForwardImagePaste {
        session: id.clone(),
    });
    client.input(&id, "\r");
    client.wait_screen(&id, "the output of the entered line", |screen| {
        screen.has_line("at-prompt")
    });
}

#[test]
fn a_shell_loop_keeps_its_program_recorded_between_iterations() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("loop"));
    client.input(&id, "exec /bin/zsh -f\r");
    client.input(
        &id,
        "while :; do echo tick; repeat 10000 :; /bin/sleep 2; done\r",
    );
    client.wait_for("the loop's sleep in the foreground", |message| {
        session_changed(message, &id).filter(|info| info.process.as_deref() == Some("sleep"))
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while let Some(message) =
        client.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        if let Some(info) = session_changed(&message, &id) {
            assert_eq!(info.process.as_deref(), Some("sleep"));
        }
    }
}

#[test]
fn a_silent_program_started_after_a_waiting_builtin_is_recorded() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("silent"));
    client.input(&id, "read -t 1 answer; /bin/sleep 30\r");
    client.wait_for("the silent sleep in the foreground", |message| {
        session_changed(message, &id).filter(|info| info.process.as_deref() == Some("sleep"))
    });
}

#[test]
fn a_pipeline_whose_first_command_ended_still_shows_its_program() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("pipeline"));
    client.input(&id, "/bin/echo hi | /bin/sleep 30\r");
    client.wait_for("the pipeline's sleep in the foreground", |message| {
        session_changed(message, &id).filter(|info| info.process.as_deref() == Some("sleep"))
    });
}

#[test]
fn close_ends_an_idle_shell_and_is_refused_while_a_program_runs() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let folder = host.folder("close");
    let idle = client.create(&folder);
    client.send(ClientMessage::Close {
        sessions: vec![idle.clone()],
    });
    client.wait_for("the idle shell removed", |message| {
        matches!(message, HostMessage::SessionRemoved(removed) if *removed == idle).then_some(())
    });

    let shell = client.create_with(&folder, None);
    let busy = shell.id;
    client.input(&busy, "/bin/sleep 30\r");
    let deadline = Instant::now() + TIMEOUT;
    while !Command::new("/usr/bin/pgrep")
        .args(["-P", &shell.pid.to_string(), "sleep"])
        .stdout(Stdio::null())
        .status()
        .unwrap()
        .success()
    {
        assert!(Instant::now() < deadline, "sleep did not start");
    }
    client.send(ClientMessage::Close {
        sessions: vec![busy.clone()],
    });
    assert_sleep_close_refusal(&mut client, std::slice::from_ref(&busy), &busy);
    let (_other, sessions) = host.connect();
    assert!(sessions.iter().any(|info| info.id == busy));
}

#[cfg(target_os = "macos")]
fn host_with_read_gate(
    target: &str,
    operation: &str,
    thread: Option<&str>,
    zdotdir: Option<&str>,
    prepare: impl FnOnce(&Path),
) -> TestHost {
    TestHost::start_process(
        |dir| {
            let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/block-read.c");
            assert!(
                Command::new("/usr/bin/clang")
                    .args(["-dynamiclib", "-Wall", "-Wextra", "-Werror", "-o"])
                    .arg(dir.join("block-read.dylib"))
                    .arg(source)
                    .status()
                    .unwrap()
                    .success()
            );
            prepare(dir);
        },
        |socket| {
            let dir = socket.parent().unwrap().parent().unwrap();
            let mut command = host_process_command(socket);
            command
                .env("DYLD_INSERT_LIBRARIES", dir.join("block-read.dylib"))
                .env("FIEF_TEST_READ_TARGET", dir.join(target))
                .env("FIEF_TEST_READ_OPERATION", operation)
                .env("FIEF_TEST_READ_ENTERED", dir.join("read-entered"))
                .env("FIEF_TEST_READ_RELEASE", dir.join("read-release"))
                .env_remove("FIEF_TEST_READ_THREAD");
            if let Some(thread) = thread {
                command.env("FIEF_TEST_READ_THREAD", thread);
            }
            if let Some(zdotdir) = zdotdir {
                command.env(ZSH_ENV, zdotdir);
            }
            command.spawn().unwrap()
        },
    )
}

#[cfg(target_os = "macos")]
#[test]
fn close_and_quit_checks_ignore_a_blocked_claude_registration() {
    let mut host = host_with_read_gate("claude-config/sessions", "read", None, None, |_| {});
    let project = host.folder("blocked-registration");
    let bin = host.folder("bin");
    let config = host.folder("claude-config");
    symlink(std::env::current_exe().unwrap(), bin.join("claude")).unwrap();
    let (mut client, _) = host.connect();
    let (mut quitter, _) = host.connect();
    let blocked = client.create(&project);
    let idle = client.create(&project);
    client.attach(&idle);
    client.input(
        &blocked,
        &format!(
            "PATH='{}':$PATH {AGENT_ENV}=1 CLAUDE_CONFIG_DIR='{}' claude agent_process --exact --ignored --nocapture --quiet\r",
            bin.display(),
            config.display()
        ),
    );
    wait_for_file(&host.dir.join("read-entered"), "1");

    let deadline = Instant::now() + Duration::from_secs(3);
    quitter.send(ClientMessage::CheckQuit);
    client.send(ClientMessage::Close {
        sessions: vec![idle.clone()],
    });
    client.wait_for("the other tab removed with a blocked read", |message| {
        matches!(message, HostMessage::SessionRemoved(id) if *id == idle).then_some(())
    });
    assert_eq!(
        quitter.wait_for(
            "quit programs with a blocked read",
            |message| match message {
                HostMessage::QuitPrograms(running) => Some(running.clone()),
                _ => None,
            }
        ),
        vec![QuitProgram {
            program: "claude".into(),
            cwd: Some(project),
        }]
    );
    let sessions = vec![blocked.clone()];
    client.send(ClientMessage::Close {
        sessions: sessions.clone(),
    });
    client.wait_for("the Claude tab close refused", |message| {
        let HostMessage::CloseRefused {
            sessions: requested,
            running,
        } = message
        else {
            return None;
        };
        assert_eq!(requested, &sessions);
        assert_eq!(
            running.as_slice(),
            [RunningProgram {
                session: blocked.clone(),
                program: "claude".into(),
            }],
        );
        Some(())
    });
    assert!(Instant::now() < deadline, "close or quit check was delayed");
    fs::write(host.dir.join("read-release"), []).unwrap();

    client.send(ClientMessage::Shutdown {
        only_if_empty: false,
    });
    assert!(host.wait_exit().success());
}

#[test]
fn closing_tabs_hides_the_sessions_and_ends_hup_resistant_processes_before_idle_exit() {
    let mut host = TestHost::start_with(Some("zsh"), &[("zsh/.zshrc", ZSHRC)]);
    let (mut client, _) = host.connect();
    let folder = host.folder("hup-resistant-close");
    let shell = client.create_with(&folder, None);
    client.attach(&shell.id);
    client.input(&shell.id, "trap '' HUP; exec /bin/sleep 15\r");
    client.wait_info(&shell.id, "HUP-resistant shell", |info| {
        info.process.as_deref() == Some("sleep")
    });

    let with_job = client.create_with(&folder, None);
    client.attach(&with_job.id);
    client.input(
        &with_job.id,
        "/bin/sh -c 'trap \"\" HUP; echo ready-$$; exec /bin/sleep 15'\r",
    );
    let program = client.wait_for("HUP-resistant foreground program", |message| {
        let frame = session_frame(message, &with_job.id)?;
        frame.lines.iter().find_map(|line| {
            line_text(line)
                .strip_prefix("ready-")?
                .parse::<libc::pid_t>()
                .ok()
        })
    });
    assert_eq!(unsafe { libc::getpgid(program) }, program);

    let requested = Instant::now();
    let sessions = [shell.id, with_job.id];
    client.send(ClientMessage::Close {
        sessions: sessions.to_vec(),
    });
    client.wait_for("confirmation required for both tabs", |message| {
        let HostMessage::CloseRefused { running, .. } = message else {
            return None;
        };
        (running.len() == sessions.len()).then_some(())
    });
    for id in sessions {
        client.send(ClientMessage::Kill {
            session: id.clone(),
        });
        client.wait_for("closed tab removed", |message| {
            matches!(message, HostMessage::SessionRemoved(removed) if removed == &id).then_some(())
        });
    }
    let (other, listed) = host.connect();
    assert!(listed.is_empty());
    drop(other);
    drop(client);

    assert!(
        host.wait_exit_by(requested + Duration::from_secs(5))
            .success()
    );
    assert!(requested.elapsed() >= Duration::from_secs(2));
    for pid in [
        shell.pid as libc::pid_t,
        with_job.pid as libc::pid_t,
        program,
    ] {
        assert_process_ended(pid);
    }
}

#[test]
fn close_is_refused_for_a_program_whose_first_argument_has_no_name() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("unnamed"));
    client.input(&id, "exec -a / /bin/sleep 30\r");
    client.wait_for("sleep in place of the shell", |message| {
        session_changed(message, &id).filter(|info| info.process.as_deref() == Some("sleep"))
    });
    client.send(ClientMessage::Close {
        sessions: vec![id.clone()],
    });
    assert_sleep_close_refusal(&mut client, std::slice::from_ref(&id), &id);
}

fn assert_sleep_close_refusal(client: &mut Client, expected: &[SessionId], busy: &SessionId) {
    client.wait_for("the refused close", |message| {
        let HostMessage::CloseRefused { sessions, running } = message else {
            return None;
        };
        assert_eq!(sessions, expected);
        assert_eq!(
            running.as_slice(),
            [RunningProgram {
                session: busy.clone(),
                program: "sleep".into(),
            }],
        );
        Some(())
    });
}

#[test]
fn close_removes_all_requested_idle_sessions() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let folder = host.folder("close-idle");
    let first = client.create(&folder);
    client.attach(&first);
    let second = client.create(&folder);
    client.attach(&second);

    let mut remaining = vec![first, second];
    client.send(ClientMessage::Close {
        sessions: remaining.clone(),
    });
    client.wait_for("both requested sessions removed", |message| {
        if let HostMessage::SessionRemoved(id) = message {
            remaining.retain(|session| session != id);
        }
        remaining.is_empty().then_some(())
    });
    let (_, sessions) = host.connect();
    assert!(sessions.is_empty());
}

#[test]
fn close_refuses_the_entire_batch_if_a_program_is_running() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let folder = host.folder("close-busy");
    let idle = client.create(&folder);
    client.attach(&idle);
    let busy = client.create(&folder);
    client.attach(&busy);
    client.input(&busy, "/bin/sleep 30\r");
    client.wait_for("sleep in the foreground", |message| {
        session_changed(message, &busy).filter(|info| info.process.as_deref() == Some("sleep"))
    });

    let expected = vec![idle, busy.clone()];
    client.send(ClientMessage::Close {
        sessions: expected.clone(),
    });
    assert_sleep_close_refusal(&mut client, &expected, &busy);
    let (_, sessions) = host.connect();
    assert_eq!(
        sessions.into_iter().map(|info| info.id).collect::<Vec<_>>(),
        expected
    );
    while let Some(message) = client.recv_timeout(QUIET) {
        assert!(!matches!(
            message,
            HostMessage::CloseRefused { .. } | HostMessage::SessionRemoved(_)
        ));
    }
}

#[test]
fn close_reports_an_unknown_session_and_still_removes_an_idle_session() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let idle = client.create(&host.folder("close-unknown"));
    client.attach(&idle);
    let unknown = new_session_id();
    client.send(ClientMessage::Close {
        sessions: vec![unknown.clone(), idle.clone()],
    });
    client.wait_for("an error for the unknown session", |message| {
        matches!(message, HostMessage::Error { session: Some(id), .. } if *id == unknown)
            .then_some(())
    });
    client.wait_for("the idle session removed", |message| {
        matches!(message, HostMessage::SessionRemoved(id) if *id == idle).then_some(())
    });
}

#[test]
fn restored_shells_start_in_their_directory_and_receive_the_resume_line() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let project = fs::canonicalize(host.folder("restore")).unwrap();
    let sub = fs::canonicalize(host.folder("restore/sub")).unwrap();

    let submitted = Resume {
        line: r#"echo restored-$((40+2)) $(basename "$PWD")"#.into(),
        submit: true,
        cwd: sub.clone(),
        program_name: None,
    };
    let info = client.create_with(&sub, Some(submitted.clone()));
    assert_eq!(info.cwd.as_deref(), Some(sub.as_path()));
    assert_eq!(info.resume.as_ref(), Some(&submitted));
    client.attach(&info.id);
    client.wait_screen(&info.id, "submitted resume line", |screen| {
        screen.has_line("restored-42 sub")
    });
    assert!(client.screens[&info.id].has_line(&format!(
        "Restored from the last session: {}",
        submitted.line
    )));
    client.wait_info(
        &info.id,
        "the record of the finished submitted line",
        |info| info.resume.is_none(),
    );

    let prefilled = Resume {
        line: "echo prefilled-$((1+1))".into(),
        submit: false,
        cwd: project.clone(),
        program_name: None,
    };
    let id = client.create_with(&project, Some(prefilled.clone())).id;
    client.attach(&id);
    client.wait_screen(&id, "prefilled resume line", |screen| {
        screen.has_line("$ echo prefilled-$((1+1))")
    });
    client.drain();
    assert!(!client.screens[&id].has_line("prefilled-2"));
    client.input(&id, "\x1b[D");
    client.drain();
    assert_eq!(listed_resume(&host, &id), Some(prefilled));
    client.input(&id, "\r");
    client.wait_screen(&id, "prefilled line run", |screen| {
        screen.has_line("prefilled-2")
    });
    client.wait_info(&id, "the record after the user ran the line", |info| {
        info.resume.is_none()
    });
}

#[test]
fn zsh_keeps_an_untouched_auto_submitted_restore_after_the_command_exits() {
    assert_untouched_auto_submitted_restore(|_| {
        TestHost::start_with(Some("zsh"), &[("zsh/.zshrc", ZSHRC)])
    });
}

#[test]
fn bash_keeps_an_untouched_auto_submitted_restore_after_the_command_exits() {
    assert_untouched_auto_submitted_restore(|_| integrated_shell(SelectedShell::Bash));
}

#[test]
fn bash_keeps_an_auto_submitted_restore_omitted_from_history_as_a_duplicate() {
    assert_bash_keeps_an_auto_submitted_duplicate("ignoredups");
}

#[test]
fn bash_keeps_an_auto_submitted_duplicate_with_ignoreboth() {
    assert_bash_keeps_an_auto_submitted_duplicate("ignoreboth");
}

fn assert_bash_keeps_an_auto_submitted_duplicate(histcontrol: &str) {
    assert_untouched_auto_submitted_restore(|line| {
        let rc = format!("{BASHRC}HISTCONTROL={histcontrol}\n");
        let history = format!("{line}\n");
        TestHost::start_shell(
            SelectedShell::Bash,
            false,
            false,
            &[(".bashrc", &rc), (".bash_history", &history)],
        )
    });
}

#[test]
fn zsh_keeps_an_auto_submitted_restore_omitted_from_history_as_a_duplicate() {
    assert_untouched_auto_submitted_restore(|line| {
        let rc = format!("{ZSHRC}setopt HIST_IGNORE_DUPS\nfc -p\nprint -s -- '{line}'\n");
        TestHost::start_with(Some(""), &[(".zshrc", &rc)])
    });
}

#[test]
#[ignore = "requires FIEF_TEST_FISH pointing to a fish executable"]
fn fish_keeps_an_untouched_auto_submitted_restore_after_the_command_exits() {
    assert_untouched_auto_submitted_restore(|_| integrated_shell(SelectedShell::Fish));
}

fn assert_untouched_auto_submitted_restore(start_host: impl Fn(&str) -> TestHost) {
    let line = "/bin/sh ./resume";
    let mut host = start_host(line);
    let project = host.folder("project");
    fs::write(
        project.join("resume"),
        "echo attempt >> attempts\necho 'resume failed' >&2\nexit 1\n",
    )
    .unwrap();
    let resume = Resume {
        line: line.into(),
        submit: true,
        cwd: project.clone(),
        program_name: None,
    };
    let prompt = format!("$ {}", resume.line);
    let (mut client, _) = host.connect();
    let id = client.create_with(&project, Some(resume.clone())).id;
    client.attach(&id);
    client.wait_screen(&id, "the unsubmitted line below the error", |screen| {
        screen
            .lines
            .windows(2)
            .any(|rows| rows[0] == "resume failed" && rows[1] == prompt)
    });
    client.send(ClientMessage::Shutdown {
        only_if_empty: false,
    });
    let saved = client.wait_for("the final restore record", |message| match message {
        HostMessage::FinalSessionInfo(info) if info.id == id => Some(info.resume.clone()),
        _ => None,
    });
    client.wait_for("shutdown completed", |message| {
        matches!(message, HostMessage::ShutdownComplete).then_some(())
    });
    assert!(host.wait_exit().success());
    assert_eq!(saved.as_ref(), Some(&resume));
    assert_eq!(
        fs::read_to_string(project.join("attempts")).unwrap(),
        "attempt\n"
    );

    let reopened = start_host(line);
    let (mut client, _) = reopened.connect();
    let id = client.create_with(&project, saved).id;
    client.attach(&id);
    client.wait_screen(&id, "the error on the second launch", |screen| {
        screen.has_line("resume failed")
    });
    assert_eq!(
        fs::read_to_string(project.join("attempts")).unwrap(),
        "attempt\nattempt\n"
    );
}

#[test]
fn zsh_does_not_retype_an_auto_submitted_restore_after_input_to_the_command() {
    let host = TestHost::start_with(Some("zsh"), &[("zsh/.zshrc", ZSHRC)]);
    let project = host.folder("project");
    fs::write(
        project.join("resume"),
        "print 'waiting for a key'\nread -ks 1 key\nprint -r -- \"received-$key\"\nexit 1\n",
    )
    .unwrap();
    let (mut client, _) = host.connect();
    let id = client
        .create_with(
            &project,
            Some(Resume {
                line: "/bin/zsh ./resume".into(),
                submit: true,
                cwd: project.clone(),
                program_name: None,
            }),
        )
        .id;
    client.attach(&id);
    client.wait_screen(&id, "the command's key prompt", |screen| {
        screen.has_line("waiting for a key")
    });
    client.input(&id, "k");
    let has_empty_prompt_after_key = |screen: &Screen| {
        screen
            .lines
            .windows(2)
            .any(|rows| matches!(rows[0].as_str(), "received-k" | "kreceived-k") && rows[1] == "$")
    };
    client.wait_screen(
        &id,
        "the empty prompt after the command exits",
        has_empty_prompt_after_key,
    );
    client.wait_info(&id, "the cleared restore record", |info| {
        info.process.is_none() && info.resume.is_none()
    });
    client.drain();
    assert!(has_empty_prompt_after_key(&client.screens[&id]));
}

#[test]
fn restored_lines_wait_for_the_line_editor_and_yield_to_earlier_input() {
    restored_line_skips_a_startup_key_prompt("read -n 1 key", "key? zgot-[z]");
    restored_line_skips_a_startup_key_prompt("read -s -n 1 key", "key? got-[z]");
}

fn restored_line_skips_a_startup_key_prompt(read: &str, answered: &str) {
    let host = TestHost::start();
    fs::write(
        host.dir.join(STARTUP_FILE),
        format!(
            "set -m; echo starting; /bin/sleep 1; printf 'key? '; {read}; echo \"got-[$key]\"\n"
        ),
    )
    .unwrap();
    let (mut client, _) = host.connect();
    let project = host.folder("startup");
    let pending = Resume {
        line: "echo answered-$((1+1))".into(),
        submit: true,
        cwd: project.clone(),
        program_name: None,
    };
    let id = client.create_with(&project, Some(pending.clone())).id;
    client.wait_info(
        &id,
        "a startup program that keeps the restore record",
        |info| info.process.as_deref() == Some("sleep") && info.resume.as_ref() == Some(&pending),
    );
    client.send(ClientMessage::Attach {
        session: id.clone(),
        size: SIZE,
        request: 0,
    });
    client.wait_screen(&id, "the startup key prompt", |screen| {
        screen.has_line("key?")
    });
    client.drain();
    assert!(
        !client.screens[&id]
            .lines
            .iter()
            .any(|line| line.contains("got-"))
    );

    client.input(&id, "z");
    client.wait_screen(&id, "the prompt after the startup key", Screen::has_prompt);
    assert!(client.screens[&id].has_line(answered));
    assert_eq!(listed_resume(&host, &id), Some(pending));
    client.input(&id, "echo marker-$((3+3))\r");
    client.wait_screen(&id, "a command after the startup key", |screen| {
        screen.has_line("marker-6")
    });
    assert!(!client.screens[&id].has_line("answered-2"));
    client.wait_info(&id, "the record after a submitted line", |info| {
        info.resume.is_none()
    });
}

#[test]
fn restored_lines_end_when_a_program_runs_without_a_line_break() {
    let host = TestHost::start();
    fs::write(
        host.dir.join(STARTUP_FILE),
        "bind '\"\\C-t\": accept-line'\n",
    )
    .unwrap();
    let (mut client, _) = host.connect();
    let project = host.folder("accept");
    let program = Resume {
        line: "/bin/sleep 2".into(),
        submit: false,
        cwd: project.clone(),
        program_name: None,
    };
    let id = client.create_with(&project, Some(program)).id;
    client.attach(&id);
    client.wait_screen(&id, "a prefilled program", |screen| {
        screen.has_line("$ /bin/sleep 2")
    });
    client.input(&id, "\x14");
    client.wait_info(&id, "the program run by a key binding", |info| {
        info.process.as_deref() == Some("sleep")
    });
    client.wait_info(&id, "the record after the program", |info| {
        info.process.is_none() && info.resume.is_none()
    });
}

#[test]
fn foreground_programs_are_recorded_as_resume_lines() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let project = host.folder("agents");
    let bin = host.folder("bin");
    let config = host.folder("claude config");
    for name in ["claude", "codex"] {
        std::os::unix::fs::symlink(std::env::current_exe().unwrap(), bin.join(name)).unwrap();
    }
    let id = client.create(&project);
    client.attach(&id);
    let resume_of = |client: &mut Client, what: &str, expected: Option<Resume>| {
        client.wait_for(what, |message| {
            session_changed(message, &id)
                .filter(|info| info.process.is_some() && info.resume == expected)
        });
    };

    client.input(&id, "cat - 'a b'\r");
    resume_of(
        &mut client,
        "a command to prefill",
        Some(Resume {
            line: "cat - 'a b'".into(),
            submit: false,
            cwd: project.clone(),
            program_name: None,
        }),
    );
    client.input(&id, "\x03");
    client.wait_for("the shell after the command", |message| {
        session_changed(message, &id).filter(|info| info.process.is_none() && info.resume.is_none())
    });

    client.input(&id, "sleep 30 | cat\r");
    resume_of(&mut client, "a pipeline without a resume line", None);
    client.input(&id, "\x03");
    client.wait_for("the shell after the pipeline", |message| {
        session_changed(message, &id).filter(|info| info.process.is_none())
    });

    client.input(&id, "(cd /; sleep 30)\r");
    resume_of(&mut client, "a subshell without a resume line", None);
    client.input(&id, "\x03");
    client.wait_for("the shell after the subshell", |message| {
        session_changed(message, &id).filter(|info| info.process.is_none())
    });

    let agent = format!(
        "PATH={}:$PATH {AGENT_ENV}=1 CLAUDE_CONFIG_DIR='{}' claude agent_process --exact --ignored --nocapture --quiet\r",
        bin.display(),
        config.display()
    );
    client.input(&id, &agent);
    let claude = format!(
        "CLAUDE_CONFIG_DIR='{}' claude agent_process --exact --ignored --nocapture --quiet",
        config.display()
    );
    resume_of(
        &mut client,
        "Claude before its conversation is saved",
        Some(Resume {
            line: claude.clone(),
            submit: false,
            cwd: project.clone(),
            program_name: None,
        }),
    );
    let transcripts = config.join("projects/-other-project");
    fs::create_dir_all(&transcripts).unwrap();
    fs::write(
        transcripts.join(format!("{AGENT_CONVERSATION}.jsonl")),
        format!("{{\"type\":\"user\",\"sessionId\":\"{AGENT_CONVERSATION}\"}}\n"),
    )
    .unwrap();
    client.input(&id, "x");
    resume_of(
        &mut client,
        "the saved Claude conversation",
        Some(Resume {
            line: format!("{claude} --resume {AGENT_CONVERSATION}"),
            submit: false,
            cwd: project.clone(),
            program_name: None,
        }),
    );
    client.input(&id, "q");
    client.wait_for("the shell after Claude", |message| {
        session_changed(message, &id).filter(|info| info.process.is_none() && info.resume.is_none())
    });

    let agent = format!(
        "PATH={}:$PATH {AGENT_ENV}=1 codex agent_process --exact --ignored --nocapture --quiet\r",
        bin.display()
    );
    client.input(&id, &agent);
    resume_of(
        &mut client,
        "the Codex conversation picker",
        Some(Resume {
            line: "codex resume".into(),
            submit: true,
            cwd: project.clone(),
            program_name: None,
        }),
    );
    client.input(&id, "q");
}

#[cfg(target_os = "macos")]
#[test]
fn claude_agent_status_updates_from_the_transcript_and_clears_at_the_prompt() {
    use fief_core::protocol::AgentStatus;
    use std::io::Write;

    let host = TestHost::start();
    let project = host.folder("agents");
    let bin = host.folder("bin");
    let config = host.folder("claude-config");
    let transcripts = host.folder("claude-config/projects/-agents");
    let transcript = transcripts.join(format!("{AGENT_CONVERSATION}.jsonl"));
    symlink(std::env::current_exe().unwrap(), bin.join("claude")).unwrap();
    let assistant = r#"{"timestamp":"2025-01-01T09:00:00.123+09:00","type":"assistant","isSidechain":false,"effort":"high","message":{"model":"claude-fable-5-2","usage":{"input_tokens":2,"cache_read_input_tokens":105891,"cache_creation_input_tokens":3369}}}"#;
    fs::write(&transcript, format!("{assistant}\n")).unwrap();

    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);
    client.input(
        &id,
        &format!(
            "PATH='{}':$PATH {AGENT_ENV}=1 CLAUDE_CONFIG_DIR='{}' claude agent_process --exact --ignored --nocapture --quiet\r",
            bin.display(),
            config.display()
        ),
    );
    let first = AgentStatus {
        model: Some("claude-fable-5-2".into()),
        effort: Some("high".into()),
        context_tokens: Some(109262),
        context_window: None,
        last_response_unix_ms: Some(1_735_689_600_123),
    };
    client.wait_info(&id, "Claude transcript status", |info| {
        info.agent.as_ref() == Some(&first)
    });
    let newer = assistant
        .replace("09:00:00.123", "09:01:00.456")
        .replace("105891", "200000")
        .replace("high", "low");
    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .open(transcript)
            .unwrap(),
        "{newer}"
    )
    .unwrap();
    let next = AgentStatus {
        effort: Some("low".into()),
        context_tokens: Some(203371),
        last_response_unix_ms: Some(1_735_689_660_456),
        ..first
    };
    client.wait_info(&id, "updated Claude transcript status", |info| {
        info.agent.as_ref() == Some(&next)
    });
    client.input(&id, "q");
    client.wait_info(&id, "the shell prompt without agent status", |info| {
        info.process.is_none() && info.agent.is_none()
    });
}

#[cfg(target_os = "macos")]
#[test]
fn codex_ignores_a_rollout_opened_by_its_same_group_shell() {
    let host = start_codex_host();
    let project = host.folder("project");
    let rollout = format!(
        r#"{{"type":"session_meta","payload":{{"id":"019abcde-f012-7abc-8def-0123456789ab","cwd":"{}","originator":"codex-tui"}}}}"#,
        project.display(),
    );
    fs::write(project.join("rollout-shell.jsonl"), format!("{rollout}\n")).unwrap();

    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);
    client.input(
        &id,
        "unsetopt MONITOR; exec 7>>rollout-shell.jsonl; echo shell-ready\r",
    );
    client.wait_screen(&id, "the shell opened the rollout", |screen| {
        screen.has_line("shell-ready")
    });
    client.input(&id, "codex 7>&-\r");
    client.wait_screen(&id, "Codex ready", |screen| screen.has_line("codex ready"));
    client.wait_info(&id, "Codex without a directly observed rollout", |info| {
        info.agent_program == Some(protocol::AgentProgram::Codex)
            && info
                .resume
                .as_ref()
                .is_some_and(|resume| resume.line == "codex resume" && resume.submit)
    });
    client.input(&id, "quit\n");
    client.wait_info(&id, "the shell prompt", |info| info.process.is_none());
}

#[cfg(target_os = "macos")]
#[test]
fn codex_agent_status_follows_the_direct_conversation_switch() {
    use fief_core::protocol::AgentStatus;

    let host = start_codex_host();
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);
    client.input(&id, "codex\r");
    client.wait_screen(&id, "Codex ready", |screen| screen.has_line("codex ready"));
    for (file, thread, model, tokens) in [
        (
            "rollout-first.jsonl",
            "019abcde-f012-7abc-8def-0123456789ab",
            "gpt-6.2-sol",
            180593,
        ),
        (
            "rollout-second.jsonl",
            "019abcde-f012-7abc-8def-0123456789ac",
            "gpt-6.2-astra",
            25000,
        ),
    ] {
        let contents = format!(
            concat!(
                r#"{{"type":"session_meta","payload":{{"id":"{0}","cwd":"{1}","originator":"codex-tui"}}}}"#,
                "\n",
                r#"{{"type":"turn_context","payload":{{"model":"{2}","effort":"high"}}}}"#,
                "\n",
                r#"{{"timestamp":"2025-01-01T00:00:00.123Z","type":"token_usage_record","payload":{{"thread_id":"{0}","response_id":"resp_1","usage":{{"total_tokens":{3}}}}}}}"#,
                "\n",
                r#"{{"timestamp":"2025-01-01T00:00:20.456Z","type":"event_msg","payload":{{"type":"token_count","info":{{"last_token_usage":{{"total_tokens":{3}}},"model_context_window":475000}}}}}}"#,
                "\n",
            ),
            thread,
            project.display(),
            model,
            tokens,
        );
        fs::write(project.join(file), contents).unwrap();
        client.input(&id, &format!("open {file}\n"));
        let resume = format!("codex resume {thread}");
        let expected = AgentStatus {
            model: Some(model.into()),
            effort: Some("high".into()),
            context_tokens: Some(tokens),
            context_window: Some(475000),
            last_response_unix_ms: Some(1_735_689_600_123),
        };
        client.wait_info(&id, file, |info| {
            info.agent.as_ref() == Some(&expected)
                && info
                    .resume
                    .as_ref()
                    .is_some_and(|value| value.line == resume && value.submit)
        });
    }
    client.input(&id, "quit\n");
    client.wait_info(&id, "the shell after the rollout closed", |info| {
        info.process.is_none() && info.agent.is_none()
    });
}

#[cfg(target_os = "macos")]
#[test]
fn codex_title_selects_a_conversation_without_an_open_rollout() {
    const THREAD: &str = "019abcde-f012-7abc-8def-0123456789ab";
    const TITLE: &str = "Codex | 019abcde-f012-7abc-8def-01234...";
    let host = start_codex_host();
    let project = host.folder("project");
    let day = host.folder("codex-profile/sessions/2025/11/25");
    fs::write(
        day.join(format!("rollout-2025-11-25T22-00-00-{THREAD}.jsonl")),
        format!(
            concat!(
                r#"{{"type":"session_meta","payload":{{"id":"{}","cwd":"{}","originator":"codex-tui"}}}}"#,
                "\n",
                r#"{{"type":"turn_context","payload":{{"model":"gpt-6.2-sol","effort":"high"}}}}"#,
                "\n",
            ),
            THREAD,
            project.display(),
        ),
    )
    .unwrap();
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);
    client.input(&id, "CODEX_HOME=\"$HOME/codex-profile\" codex\r");
    client.wait_screen(&id, "Codex ready", |screen| screen.has_line("codex ready"));
    client.input(&id, &format!("title {TITLE}\n"));
    let resume_command = format!(" codex resume {THREAD}");
    client.wait_info(&id, "the conversation from the OSC title", |info| {
        info.title.as_deref() == Some(TITLE)
            && info.agent.as_ref().and_then(|agent| agent.model.as_deref()) == Some("gpt-6.2-sol")
            && info.resume.as_ref().is_some_and(|resume| {
                resume.line.starts_with("CODEX_HOME=")
                    && resume.line.ends_with(&resume_command)
                    && resume.submit
            })
    });
    client.input(&id, "quit\n");
    client.wait_info(&id, "the shell prompt", |info| info.process.is_none());
}

#[cfg(target_os = "macos")]
fn start_codex_host() -> TestHost {
    TestHost::start_prepared(Some("zsh"), prepare_codex_fixture)
}

#[cfg(target_os = "macos")]
fn prepare_codex_fixture(dir: &Path) {
    write_startup_files(
        dir,
        &[(
            "zsh/.zshrc",
            "export PS1='$ '; export PATH=\"$HOME/bin:$PATH\"\n",
        )],
    );
    let bin = dir.join("bin");
    fs::create_dir(&bin).unwrap();
    let compiled = Command::new("/usr/bin/clang")
        .args(["-std=c17", "-Wall", "-Wextra", "-Werror"])
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codex.c"))
        .arg("-o")
        .arg(bin.join("codex"))
        .output()
        .unwrap();
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
}

#[cfg(target_os = "macos")]
fn write_codex_rollout(project: &Path, file: &str, thread: &str) {
    let header = format!(
        r#"{{"type":"session_meta","payload":{{"id":"{thread}","cwd":{project:?},"originator":"codex-tui"}}}}"#
    );
    fs::write(project.join(file), format!("{header}\n")).unwrap();
}

#[cfg(target_os = "macos")]
fn receive_final_info(client: &mut Client, deadline: Instant) -> Option<Box<SessionInfo>> {
    while let Some(message) =
        client.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        match message {
            HostMessage::FinalSessionInfo(info) => return Some(info),
            HostMessage::ShutdownComplete | HostMessage::ShutdownIncomplete(_) => break,
            _ => {}
        }
    }
    None
}

#[cfg(target_os = "macos")]
#[test]
fn a_blocked_codex_rollout_does_not_delay_another_final_info_or_prevent_shutdown() {
    use std::io::Write;

    const BLOCKED_ID: &str = "019abcde-f012-7abc-8def-0123456789ab";
    const FIRST_ID: &str = "019abcde-f012-7abc-8def-0123456789ac";
    const LATEST_ID: &str = "019abcde-f012-7abc-8def-0123456789ad";
    let mut host = host_with_read_gate(
        "blocked/rollout-old.jsonl",
        "read",
        Some("final session probe"),
        Some("zsh"),
        prepare_codex_fixture,
    );
    let blocked_dir = host.folder("blocked");
    let responsive_dir = host.folder("responsive");
    write_codex_rollout(&blocked_dir, "rollout-old.jsonl", BLOCKED_ID);
    write_codex_rollout(&responsive_dir, "rollout-first.jsonl", FIRST_ID);
    write_codex_rollout(&responsive_dir, "rollout-latest.jsonl", LATEST_ID);
    let output_gate_path = blocked_dir.join("codex-output-gate");
    let fifo = CString::new(output_gate_path.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let mut output_gate = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(output_gate_path)
        .unwrap();

    let (mut client, _) = host.connect();
    let blocked = client.create_with(&blocked_dir, None);
    let responsive = client.create(&responsive_dir);
    for (session, command, file, thread) in [
        (
            &blocked.id,
            "trap '' HUP; codex\r",
            "rollout-old.jsonl",
            BLOCKED_ID,
        ),
        (&responsive, "codex\r", "rollout-first.jsonl", FIRST_ID),
    ] {
        client.attach(session);
        client.input(session, command);
        client.wait_screen(session, "Codex ready", |screen| {
            screen.has_line("codex ready")
        });
        client.input(session, &format!("open {file}\n"));
        client.wait_info(session, "the confirmed Codex conversation", |info| {
            info.resume.as_ref().is_some_and(|resume| {
                resume.line == format!("codex resume {thread}") && resume.submit
            })
        });
    }
    let codex = Command::new("/usr/bin/pgrep")
        .args(["-P", &blocked.pid.to_string(), "-x", "codex"])
        .output()
        .unwrap();
    assert!(codex.status.success());
    let codex_pid: i32 = String::from_utf8(codex.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(unsafe { libc::getpgid(codex_pid) }, codex_pid);
    client.input(&blocked.id, "output\nmark\n");
    client.input(&responsive, "open rollout-latest.jsonl\nmark\n");
    wait_for_file(&responsive_dir.join("codex-marker"), "1");
    let requested = Instant::now();
    client.send(ClientMessage::Shutdown {
        only_if_empty: false,
    });
    wait_for_file(&host.dir.join("read-entered"), "1");
    output_gate.write_all(b"1").unwrap();
    drop(output_gate);
    wait_for_file(&blocked_dir.join("codex-marker"), "1");
    let info = receive_final_info(&mut client, requested + Duration::from_secs(2));
    let deadline = requested + Duration::from_millis(3750);
    let processes_ended = loop {
        let still_running = [blocked.pid as i32, codex_pid].into_iter().any(|pid| {
            let running = unsafe { libc::kill(pid, 0) } == 0;
            if !running {
                assert_eq!(
                    std::io::Error::last_os_error().raw_os_error(),
                    Some(libc::ESRCH)
                );
            }
            running
        });
        if !still_running || Instant::now() >= deadline {
            break !still_running;
        }
        thread::sleep(Duration::from_millis(20));
    };
    fs::write(host.dir.join("read-release"), []).unwrap();
    let info = info.expect(
        "the responsive Codex session did not report final info while the other read was blocked",
    );
    assert_eq!(info.id, responsive);
    assert_eq!(info.cwd.as_ref(), Some(&responsive_dir));
    assert!(info.resume.as_ref().is_some_and(|resume| {
        resume.line == format!("codex resume {LATEST_ID}")
            && resume.cwd == responsive_dir
            && resume.submit
    }));
    assert!(
        processes_ended,
        "the blocked read kept a session process alive past the shutdown grace"
    );
    client.wait_for("shutdown completed", |message| match message {
        HostMessage::FinalSessionInfo(info) if info.id == blocked.id => {
            panic!("the blocked read was reported as final")
        }
        HostMessage::ShutdownComplete => Some(()),
        HostMessage::ShutdownIncomplete(remaining) => panic!("shutdown left {remaining:?}"),
        _ => None,
    });
    assert!(host.wait_exit().success());
}

#[cfg(target_os = "macos")]
#[test]
fn a_blocked_codex_reader_does_not_prevent_final_info_for_a_new_rollout() {
    assert_final_info_with_blocked_codex_reader("read");
}

#[cfg(target_os = "macos")]
#[test]
fn a_blocked_codex_transcript_read_does_not_prevent_final_info_for_a_new_rollout() {
    assert_final_info_with_blocked_codex_reader("pread");
}

#[cfg(target_os = "macos")]
fn assert_final_info_with_blocked_codex_reader(operation: &str) {
    use std::io::Write;

    const FIRST_ID: &str = "019abcde-f012-7abc-8def-0123456789ab";
    const LATEST_ID: &str = "019abcde-f012-7abc-8def-0123456789ac";
    let mut host = host_with_read_gate(
        "project/rollout-old.jsonl",
        operation,
        Some("session reader"),
        Some("zsh"),
        |dir| {
            prepare_codex_fixture(dir);
            fs::write(dir.join("read-release"), []).unwrap();
        },
    );
    let project = host.folder("project");
    write_codex_rollout(&project, "rollout-old.jsonl", FIRST_ID);
    write_codex_rollout(&project, "rollout-latest.jsonl", LATEST_ID);
    let (mut client, _) = host.connect();
    let session = client.create(&project);
    client.attach(&session);
    client.input(&session, "codex\r");
    client.wait_screen(&session, "Codex ready", |screen| {
        screen.has_line("codex ready")
    });
    client.input(&session, "open rollout-old.jsonl\n");
    client.wait_info(&session, "the first Codex continuation", |info| {
        info.resume
            .as_ref()
            .is_some_and(|resume| resume.line == format!("codex resume {FIRST_ID}"))
    });
    fs::remove_file(host.dir.join("read-release")).unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(project.join("rollout-old.jsonl"))
        .unwrap()
        .write_all(b"\n")
        .unwrap();
    wait_for_file(&host.dir.join("read-entered"), "1");

    client.input(&session, "open rollout-latest.jsonl\nmark\n");
    wait_for_file(&project.join("codex-marker"), "1");
    let deadline = Instant::now() + Duration::from_secs(1);
    client.send(ClientMessage::Shutdown {
        only_if_empty: false,
    });
    let info = receive_final_info(&mut client, deadline);
    fs::write(host.dir.join("read-release"), []).unwrap();
    let info =
        info.expect("the new rollout did not report final info while the old read was blocked");
    assert_eq!(info.id, session);
    assert_eq!(info.cwd.as_ref(), Some(&project));
    assert!(info.resume.as_ref().is_some_and(|resume| {
        resume.line == format!("codex resume {LATEST_ID}") && resume.cwd == project && resume.submit
    }));
    client.wait_for("shutdown completed", |message| match message {
        HostMessage::SessionChanged(info) if info.id == session => {
            panic!("the regular reader published session info after final info: {info:?}")
        }
        HostMessage::ShutdownComplete => Some(()),
        HostMessage::ShutdownIncomplete(remaining) => panic!("shutdown left {remaining:?}"),
        _ => None,
    });
    assert!(host.wait_exit().success());
}

#[cfg(target_os = "macos")]
#[test]
fn shutdown_saves_and_restores_the_latest_direct_codex_conversation() {
    const FIRST_ID: &str = "019abcde-f012-7abc-8def-0123456789ab";
    const SECOND_ID: &str = "019abcde-f012-7abc-8def-0123456789ac";
    let mut host = start_codex_host();
    let project = host.folder("switch-codex");
    for (file, id) in [
        ("rollout-first.jsonl", FIRST_ID),
        ("rollout-second.jsonl", SECOND_ID),
    ] {
        let header = format!(
            r#"{{"type":"session_meta","payload":{{"id":"{id}","cwd":"{}","originator":"codex-tui"}}}}"#,
            project.display(),
        );
        fs::write(project.join(file), format!("{header}\n")).unwrap();
    }

    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);
    let first_resume = format!("codex resume {FIRST_ID}");
    client.input(&id, &format!("{first_resume}\r"));
    client.wait_screen(&id, "Codex ready", |screen| screen.has_line("codex ready"));
    client.input(&id, "open rollout-first.jsonl\n");
    client.wait_info(&id, "the first direct conversation", |info| {
        info.resume
            .as_ref()
            .is_some_and(|resume| resume.line == first_resume)
    });
    client.input(&id, "canonical\n");
    client.wait_screen(&id, "Codex in canonical input mode", |screen| {
        screen.has_line("canonical mode")
    });
    client.input(&id, "open rollout-second.jsonl\n");
    client.wait_screen(&id, "the second rollout opened", |screen| {
        screen.has_line("rollout-second.jsonl opened")
    });

    client.send(ClientMessage::Shutdown {
        only_if_empty: false,
    });
    let saved = client.wait_for("final information for Codex", |message| match message {
        HostMessage::FinalSessionInfo(info) if info.id == id => Some(info.clone()),
        HostMessage::ShutdownComplete => panic!("shutdown completed before the final Codex probe"),
        _ => None,
    });
    let resume = saved.resume.as_ref().expect("Codex resume command");
    assert_eq!(resume.line, format!("codex resume {SECOND_ID}"));
    assert_eq!(resume.cwd, project);
    assert!(resume.submit);
    client.wait_for("shutdown completed", |message| {
        matches!(message, HostMessage::ShutdownComplete).then_some(())
    });
    assert!(host.wait_exit().success());

    host.process = start_host_process_with(&host.socket, Some("zsh"));
    let (mut client, _) = host.connect();
    let restored = client.create_with(&saved.cwd.unwrap(), saved.resume);
    client.attach(&restored.id);
    client.wait_screen(&restored.id, "the second conversation resumed", |screen| {
        screen.has_line(&format!("resuming {SECOND_ID}"))
    });
}

#[cfg(target_os = "macos")]
#[test]
fn ambiguous_shared_codex_rollouts_stay_out_of_status_and_shutdown_restore() {
    use std::{
        io::{BufRead, Write},
        os::unix::process::CommandExt,
    };

    const FIRST_ID: &str = "019abcde-f012-7abc-8def-0123456789ab";
    const SECOND_ID: &str = "019abcde-f012-7abc-8def-0123456789ac";
    const THIRD_ID: &str = "019abcde-f012-7abc-8def-0123456789ad";
    let mut host = start_codex_host();
    let project = host.folder("shared-codex");
    let sessions = host.folder(".codex/sessions");
    let header = |id| {
        format!(
            concat!(
                r#"{{"type":"session_meta","payload":{{"id":"{0}","cwd":"{1}","originator":"codex-tui"}}}}"#,
                "\n",
                r#"{{"type":"turn_context","payload":{{"model":"gpt-test","effort":"high"}}}}"#,
                "\n",
                r#"{{"timestamp":"2025-01-01T00:00:20.456Z","type":"event_msg","payload":{{"type":"token_count","info":{{"last_token_usage":{{"total_tokens":42}}}}}}}}"#,
                "\n",
            ),
            id,
            project.display(),
        )
    };
    let mut backend = Command::new(host.dir.join("bin/codex"));
    backend
        .env_clear()
        .arg("--backend")
        .arg(sessions.join("rollout-first.jsonl"))
        .arg(sessions.join("rollout-second.jsonl"))
        .arg(sessions.join("rollout-third.jsonl"))
        .arg(header(FIRST_ID))
        .arg(header(SECOND_ID))
        .arg(header(THIRD_ID))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    unsafe {
        backend.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut backend = backend.spawn().unwrap();
    let mut input = backend.stdin.take().unwrap();
    let mut output = BufReader::new(backend.stdout.take().unwrap());
    let mut write_rollout = |action: &str| {
        writeln!(input, "{action}").unwrap();
        let mut received = String::new();
        output.read_line(&mut received).unwrap();
        assert_eq!(received.trim_end(), action);
    };

    let (mut client, _) = host.connect();
    let first = client.create(&project);
    let second = client.create(&project);
    for id in [&first, &second] {
        client.attach(id);
        client.input(id, "codex\r");
        client.wait_screen(id, "Codex ready", |screen| screen.has_line("codex ready"));
        client.wait_info(id, "foreground Codex", |info| {
            info.process.as_deref() == Some("codex")
        });
    }
    let assert_picker = |info: &SessionInfo| {
        assert!(info.agent.is_none(), "{info:?}");
        let resume = info.resume.as_ref().expect("Codex resume command");
        assert_eq!(resume.line, "codex resume");
        assert_eq!(resume.cwd, project);
        assert!(resume.submit);
    };
    let assert_live_picker = |host: &TestHost, id: &SessionId| {
        let (_, sessions) = host.connect();
        assert_picker(sessions.iter().find(|info| &info.id == id).unwrap());
    };
    for id in [&first, &second] {
        client.input(id, "initial\n");
    }
    for id in [&first, &second] {
        client.wait_screen(id, "initial Codex input", |screen| {
            screen.has_line("initial input received")
        });
    }
    write_rollout("first");
    for _ in 0..2 {
        thread::sleep(Duration::from_secs(6));
        write_rollout("update");
        for id in [&first, &second] {
            assert_live_picker(&host, id);
        }
    }

    client.input(&first, "\x1b[D\n");
    client.wait_screen(&first, "cursor key in Codex", |screen| {
        screen.has_line("cursor received")
    });
    write_rollout("second");
    thread::sleep(Duration::from_secs(1));
    assert_live_picker(&host, &first);
    assert_live_picker(&host, &second);

    client.input(&second, "quit\n");
    client.wait_info(&second, "the shell after the peer exited", |info| {
        info.process.is_none()
    });
    assert_live_picker(&host, &first);
    client.input(&second, &format!("codex resume {FIRST_ID}\r"));
    client.wait_screen(&second, "Codex launched with an explicit ID", |screen| {
        screen.has_line(&format!("resuming {FIRST_ID}"))
    });
    client.wait_info(&second, "unconfirmed explicit resume", |info| {
        info.process.as_deref() == Some("codex")
    });
    assert_live_picker(&host, &second);
    client.input(&second, "quit\n");
    client.wait_info(&second, "the shell after explicit resume exited", |info| {
        info.process.is_none()
    });
    write_rollout("third");
    assert_live_picker(&host, &first);
    client.input(&first, "quit\n");
    client.wait_info(&first, "the shell before explicit resume", |info| {
        info.process.is_none()
    });
    client.input(&first, &format!("codex resume --model M {THIRD_ID}\r"));
    client.wait_screen(
        &first,
        "Codex launched with a model and explicit ID",
        |screen| screen.has_line(&format!("resuming {THIRD_ID}")),
    );
    client.wait_info(&first, "Codex picker with the original model", |info| {
        info.agent.is_none()
            && info.resume.as_ref().is_some_and(|resume| {
                resume.line == "codex resume --model M" && resume.cwd == project && resume.submit
            })
    });
    client.input(&first, "canonical\n");
    client.wait_screen(&first, "Codex in canonical input mode", |screen| {
        screen.has_line("canonical mode")
    });
    write_rollout("close-third");
    client.send(ClientMessage::Shutdown {
        only_if_empty: false,
    });
    let saved = client.wait_for("final information for Codex", |message| match message {
        HostMessage::FinalSessionInfo(info) if info.id == first => Some(info.clone()),
        HostMessage::ShutdownComplete => panic!("shutdown completed before the final Codex probe"),
        _ => None,
    });
    assert!(saved.agent.is_none());
    let resume = saved.resume.as_ref().expect("Codex resume command");
    assert_eq!(resume.line, "codex resume --model M");
    assert_eq!(resume.cwd, project);
    assert!(resume.submit);
    client.wait_for("shutdown completed", |message| {
        matches!(message, HostMessage::ShutdownComplete).then_some(())
    });
    assert!(host.wait_exit().success());
    drop(input);
    assert!(backend.wait().unwrap().success());

    host.process = start_host_process_with(&host.socket, Some("zsh"));
    let (mut client, _) = host.connect();
    let restored = client.create_with(&saved.cwd.unwrap(), saved.resume);
    client.attach(&restored.id);
    client.wait_screen(
        &restored.id,
        "automatically submitted Codex picker",
        |screen| screen.has_line("codex resume picker --model M"),
    );
}

const BASHRC: &str = r#"PS1='$ '
PS2='> '
alias sleeper='sleep'
shell_function() { sleep "$@"; }
late_failure() { sleep 11; return 7; }
PROMPT_COMMAND='printf "%s\n" "$?" > prompt-status'
trap 'case $BASH_COMMAND in "late_failure") printf "%s\n" debug-ran > debug-status;; esac' DEBUG
"#;

const FISHRC: &str = r#"function fish_prompt
    printf '$ '
end
alias sleeper sleep
function shell_function
    sleep $argv
end
function late_failure
    sleep 11
    return 7
end
"#;

fn integrated_shell(shell: SelectedShell) -> TestHost {
    let (path, rc) = match shell {
        SelectedShell::Bash => (".bashrc", BASHRC),
        SelectedShell::Fish => (".config/fish/config.fish", FISHRC),
    };
    TestHost::start_shell(shell, false, false, &[(path, rc)])
}

#[test]
fn bash_reports_long_command_results_and_suspension() {
    assert_command_results(SelectedShell::Bash);
}

#[test]
fn bash_exported_prompt_command_runs_without_errors_in_a_child_shell() {
    let rc = r#"PS1='$ '
export PROMPT_COMMAND='printf "%s=%s\n" "${PROMPT_LABEL-parent-status}" "$?"'
"#;
    let host = TestHost::start_shell(SelectedShell::Bash, false, false, &[(".bashrc", rc)]);
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);

    client.input(&id, "(exit 7)\r");
    client.wait_screen(&id, "parent prompt status", |screen| {
        screen.has_line("parent-status=7")
    });
    client.input(
        &id,
        "PROMPT_LABEL=child-status \"$BASH\" --norc -i 2>child-stderr\r",
    );
    client.wait_screen(&id, "child prompt", |screen| {
        screen
            .lines
            .iter()
            .any(|line| line.starts_with("child-status="))
    });
    client.input(&id, "(exit 13)\r");
    client.wait_screen(&id, "child prompt status", |screen| {
        screen.has_line("child-status=13")
    });
    client.input(&id, "exit 23\r");
    client.wait_screen(&id, "parent prompt after child exit", |screen| {
        screen.has_line("parent-status=23")
    });
    let stderr = fs::read_to_string(project.join("child-stderr")).unwrap();
    assert!(!stderr.contains("command not found"), "{stderr}");
}

#[test]
fn bash_user_hooks_receive_the_pipeline_statuses() {
    let rc = r#"PS1='$ '
shopt -s extdebug
set -T
PROMPT_COMMAND='printf "%s | %s\n" "$?" "${PIPESTATUS[*]}" > prompt-status'
trap 'case $BASH_COMMAND in ": fief-check") printf "%s | %s\n" "$?" "${PIPESTATUS[*]}" > debug-status;; esac
case $- in *T*) ;; *) false;; esac' DEBUG
"#;
    for (login, startup) in [(false, ".bashrc"), (true, ".bash_profile")] {
        let host = TestHost::start_shell(SelectedShell::Bash, login, false, &[(startup, rc)]);
        let project = host.folder("project");
        let (mut client, _) = host.connect();
        let id = client.create(&project);
        client.attach(&id);

        client.input(&id, "false | true\r");
        wait_for_file(&project.join("prompt-status"), "0 | 1 0\n");
        client.input(&id, "false | true; : fief-check\r");
        wait_for_file(&project.join("debug-status"), "0 | 1 0\n");
        client.input(
            &id,
            "shopt -q extdebug && [[ $- == *T* ]] && echo options-kept\r",
        );
        client.wait_screen(&id, "extdebug and functrace preserved", |screen| {
            screen.has_line("options-kept")
        });
        client.input(&id, "/bin/sleep 30\r");
        client.wait_info(&id, "the typed command recorded with extdebug", |info| {
            info.resume
                .as_ref()
                .is_some_and(|resume| resume.line == "/bin/sleep 30")
        });
        client.input(&id, "\x03");
        assert_idle_shell(&mut client, &id);
    }
}

fn wait_for_file(path: &Path, expected: &str) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let contents = fs::read_to_string(path);
        if contents
            .as_deref()
            .is_ok_and(|contents| contents == expected)
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "expected {expected:?} in {}: {contents:?}",
            path.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[ignore = "requires FIEF_TEST_FISH pointing to a fish executable"]
fn fish_reports_long_command_results_and_suspension() {
    assert_command_results(SelectedShell::Fish);
}

fn assert_command_results(shell: SelectedShell) {
    let host = integrated_shell(shell);
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);

    for (line, expected, status_prefix) in [
        ("sleep 11", ProgramState::Done, ""),
        ("late_failure", ProgramState::Error, "exit 7 · "),
    ] {
        client.input(&id, &format!("{line}\r"));
        client.wait_info_with_timeout(&id, line, Duration::from_secs(20), |info| {
            info.status
                .as_ref()
                .is_some_and(|status| status.state == expected)
        });
        let status = client.infos[&id].status.as_ref().unwrap();
        assert!(!status.seen);
        assert_eq!(status.title.as_deref(), Some(line));
        let seconds = status
            .message
            .as_deref()
            .unwrap()
            .strip_prefix(status_prefix)
            .unwrap()
            .strip_suffix('s')
            .unwrap();
        assert!(seconds.parse::<u64>().unwrap() >= 10);
        client.wait_screen(&id, "prompt after the long command", Screen::has_prompt);
        client.send(ClientMessage::MarkSeen {
            session: id.clone(),
        });
        client.wait_info(&id, "read result", |info| info.status.is_none());
    }
    if matches!(shell, SelectedShell::Bash) {
        wait_for_file(&project.join("prompt-status"), "7\n");
        assert_eq!(
            fs::read_to_string(project.join("debug-status")).unwrap(),
            "debug-ran\n"
        );
    }

    let line = "sleep 60";
    client.input(&id, &format!("{line}\r"));
    client.wait_info(&id, "sleep before suspension", |info| {
        info.process.as_deref() == Some("sleep")
            && info
                .resume
                .as_ref()
                .is_some_and(|resume| resume.program_name.as_deref() == Some("sleep"))
    });
    thread::sleep(Duration::from_secs(10));
    client.input(&id, "\x1a");
    assert_idle_shell(&mut client, &id);
    assert!(client.infos[&id].status.is_none());

    let expected = Resume {
        line: line.into(),
        cwd: project,
        submit: false,
        program_name: None,
    };
    let resume_lines: &[&str] = match shell {
        SelectedShell::Bash => &["fg", "%1", "command fg", "command -- fg", "builtin -- fg"],
        SelectedShell::Fish => &["fg", "builtin fg"],
    };
    for (index, line) in resume_lines.iter().enumerate() {
        if index != 0 {
            client.input(&id, "\x1a");
            assert_idle_shell(&mut client, &id);
        }
        client.input(&id, &format!("{line}\r"));
        client.wait_info(&id, line, |info| {
            info.process.as_deref() == Some("sleep") && info.resume.as_ref() == Some(&expected)
        });
    }
    client.input(&id, "\x03");
    assert_idle_shell(&mut client, &id);
}

fn assert_idle_shell(client: &mut Client, id: &SessionId) {
    client.wait_screen(id, "empty shell prompt", Screen::has_prompt);
    client.wait_info(id, "no foreground job", |info| {
        info.resume.is_none() && info.process.is_none() && info.agent_program.is_none()
    });
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let programs = quit_programs(client);
        if programs.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "expected an idle shell, but the host still reports foreground programs: {programs:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn bash_records_typed_lines_and_program_names() {
    assert_shell_records(
        SelectedShell::Bash,
        "while true; do echo 한글; sleep 30; done",
    );
}

#[test]
#[ignore = "requires FIEF_TEST_FISH pointing to a fish executable"]
fn fish_records_typed_lines_and_program_names() {
    assert_shell_records(SelectedShell::Fish, "while true; echo 한글; sleep 30; end");
}

#[test]
#[ignore = "requires FIEF_TEST_FISH pointing to a fish executable"]
fn fish_builtin_pipeline_is_reported_when_checking_close_and_quit() {
    let host = integrated_shell(SelectedShell::Fish);
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let shell = client.create_with(&project, None);
    let id = shell.id;
    client.attach(&id);

    client.input(&id, "functions -e _fief_preexec\r");
    client.input(
        &id,
        "echo x | /bin/sh -c 'stty -icanon -icrnl </dev/tty; echo ready-$$; /bin/sleep 30; :'\r",
    );
    let program = client.wait_for("the pipeline without a start report", |message| {
        let frame = session_frame(message, &id)?;
        frame
            .lines
            .iter()
            .find_map(|line| line_text(line).strip_prefix("ready-")?.parse::<i32>().ok())
    });
    assert_eq!(unsafe { libc::getpgid(program) }, shell.pid as i32);
    assert_eq!(client.infos[&id].process, None);
    client.send(ClientMessage::Close {
        sessions: vec![id.clone()],
    });
    client.wait_for(
        "close requires confirmation without a start report",
        |message| {
            let HostMessage::CloseRefused { sessions, running } = message else {
                return None;
            };
            assert_eq!(sessions, std::slice::from_ref(&id));
            assert_eq!(
                running.as_slice(),
                [RunningProgram {
                    session: id.clone(),
                    program: "sh".into(),
                }],
            );
            Some(())
        },
    );
    client.send(ClientMessage::CheckQuit);
    assert_eq!(
        client.wait_for("fish pipeline in the quit list", |message| match message {
            HostMessage::QuitPrograms(running) => Some(running.clone()),
            _ => None,
        }),
        vec![QuitProgram {
            program: "sh".into(),
            cwd: Some(project),
        }]
    );

    client.input(&id, "\x03");
    assert_idle_shell(&mut client, &id);
}

#[test]
#[ignore = "requires FIEF_TEST_FISH pointing to a fish executable"]
fn fish_probes_a_later_job_on_the_same_line_without_output() {
    let host = integrated_shell(SelectedShell::Fish);
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("project"));
    client.attach(&id);
    client.input(
        &id,
        "/bin/sleep 3; echo x | /bin/sh -c 'exec /bin/cat /dev/tty'\r",
    );
    for program in ["sleep", "cat"] {
        client.wait_info(&id, program, |info| {
            info.process.as_deref() == Some(program)
        });
    }
    client.input(&id, "\x03");
    assert_idle_shell(&mut client, &id);
}

#[test]
#[ignore = "requires FIEF_TEST_FISH pointing to a fish executable"]
fn closing_a_fish_tab_ends_a_hup_resistant_job_in_the_shell_group() {
    let host = integrated_shell(SelectedShell::Fish);
    let (mut client, _) = host.connect();
    let shell = client.create_with(&host.folder("project"), None);
    client.attach(&shell.id);
    client.input(
        &shell.id,
        "echo x | /bin/sh -c 'trap \"\" HUP; echo ready-$$; /bin/sleep 2; exec /bin/sleep 30'\r",
    );
    let program = client.wait_for("HUP-resistant job in the fish group", |message| {
        let frame = session_frame(message, &shell.id)?;
        frame
            .lines
            .iter()
            .find_map(|line| line_text(line).strip_prefix("ready-")?.parse::<i32>().ok())
    });
    assert_eq!(unsafe { libc::getpgid(program) }, shell.pid as i32);
    client.wait_info(&shell.id, "sh before exec in the fish pipeline", |info| {
        info.process.as_deref() == Some("sh")
    });
    client.wait_info(&shell.id, "sleep in the fish pipeline", |info| {
        info.process.as_deref() == Some("sleep")
    });
    client.send(ClientMessage::Close {
        sessions: vec![shell.id.clone()],
    });
    assert_sleep_close_refusal(&mut client, std::slice::from_ref(&shell.id), &shell.id);

    let requested = Instant::now();
    client.send(ClientMessage::Kill {
        session: shell.id.clone(),
    });
    client.wait_for("closed fish tab removed", |message| {
        matches!(message, HostMessage::SessionRemoved(id) if id == &shell.id).then_some(())
    });
    assert_process_ended(program);
    assert!(requested.elapsed() >= Duration::from_secs(2));
    assert_process_ended(shell.pid as i32);
}

#[test]
#[ignore = "requires FIEF_TEST_FISH pointing to a fish executable"]
fn fish_reports_a_completed_foreground_job_when_a_background_job_stops() {
    let host = integrated_shell(SelectedShell::Fish);
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("project"));
    client.attach(&id);
    client.input(
        &id,
        "/bin/sleep 60 &\rbuiltin printf 'background-%s\n' $last_pid\r",
    );
    let background = client.wait_for("background sleep PID", |message| {
        let frame = session_frame(message, &id)?;
        frame.lines.iter().find_map(|line| {
            line_text(line)
                .strip_prefix("background-")?
                .parse::<i32>()
                .ok()
        })
    });

    client.input(&id, "sleep 11\r");
    client.wait_info(&id, "foreground sleep", |info| {
        info.process.as_deref() == Some("sleep")
    });
    assert_eq!(unsafe { libc::kill(background, libc::SIGTTIN) }, 0);
    client.wait_info_with_timeout(
        &id,
        "foreground sleep completed as the background job stopped",
        Duration::from_secs(20),
        |info| {
            info.status.as_ref().is_some_and(|status| {
                status.state == ProgramState::Done && status.title.as_deref() == Some("sleep 11")
            })
        },
    );
    client.send(ClientMessage::MarkSeen {
        session: id.clone(),
    });
    client.wait_info(&id, "read result", |info| info.status.is_none());
    client.input(&id, "builtin jobs\r");
    client.wait_screen(&id, "the background job is stopped", |screen| {
        screen
            .lines
            .iter()
            .any(|line| line.contains("stopped") && line.contains("/bin/sleep 60"))
    });
    assert_eq!(unsafe { libc::kill(background, libc::SIGKILL) }, 0);

    client.input(&id, "sleep 60\r");
    client.wait_info(&id, "foreground sleep before suspension", |info| {
        info.process.as_deref() == Some("sleep")
    });
    thread::sleep(Duration::from_secs(10));
    client.input(&id, "\x1a");
    assert_idle_shell(&mut client, &id);
    assert!(client.infos[&id].status.is_none());
    client.input(&id, "fg\r");
    client.wait_info(&id, "resumed foreground sleep", |info| {
        info.process.as_deref() == Some("sleep")
    });
    client.input(&id, "\x03");
    assert_idle_shell(&mut client, &id);
}

#[test]
fn bash_prompt_work_is_not_reported_as_a_running_program() {
    let rc = r#"PS1='$(if [[ $PWD == */sub ]]; then printf "prompt work started\n" >&2; exec /bin/sleep 3; fi)$ ${PWD##*/} '
"#;
    assert_prompt_work_is_idle(SelectedShell::Bash, ".bashrc", rc);
}

#[test]
#[ignore = "requires FIEF_TEST_FISH pointing to a fish executable"]
fn fish_prompt_work_is_not_reported_as_a_running_program() {
    let rc = r#"function fish_prompt
    if string match -q '*/sub' -- "$PWD"
        printf 'prompt work started\n' >&2
        /bin/sleep 3
        printf '$ sub '
    else
        printf '$ '
    end
end
"#;
    assert_prompt_work_is_idle(SelectedShell::Fish, ".config/fish/config.fish", rc);
}

fn assert_prompt_work_is_idle(shell: SelectedShell, path: &str, rc: &str) {
    let host = TestHost::start_shell(shell, false, false, &[(path, rc)]);
    let sub = host.folder("project/sub");
    let (mut client, _) = host.connect();
    let id = client.create(sub.parent().unwrap());
    client.attach(&id);

    client.input(&id, "cd sub\r");
    client.wait_screen(&id, "the start of prompt work", |screen| {
        screen.has_line("prompt work started")
    });
    client.wait_info(&id, "the updated working directory", |info| {
        info.cwd.as_ref() == Some(&sub)
    });
    assert_eq!(client.infos[&id].process, None);

    client.wait_screen(&id, "prompt work finished", |screen| {
        screen.has_line("$ sub")
    });
}

fn assert_shell_records(shell: SelectedShell, loop_line: &str) {
    let host = integrated_shell(shell);
    let project = host.folder("프로젝트");
    let sub = host.folder("프로젝트/sub");
    let wrapper = project.join("작업");
    fs::write(&wrapper, "#!/bin/sh\nexec /bin/sleep 30\n").unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);

    for (line, cwd, name, process) in [
        ("echo 한글 | sleep 30", &project, Some("sleep"), "sleep"),
        (loop_line, &project, None, "sleep"),
        ("sleeper 30", &project, Some("sleeper"), "sleeper"),
        (
            "shell_function 30",
            &project,
            Some("shell_function"),
            "shell_function",
        ),
        ("./작업", &project, Some("작업"), "작업"),
        ("'./작업'", &project, None, "sleep"),
        ("cd sub && /bin/sleep 30", &sub, Some("sleep"), "sleep"),
    ] {
        client.input(&id, &format!("{line}\r"));
        let expected = Resume {
            line: line.into(),
            cwd: project.clone(),
            submit: false,
            program_name: name.map(str::to_owned),
        };
        client.wait_info(&id, line, |info| {
            info.resume.as_ref() == Some(&expected)
                && info.cwd.as_ref() == Some(cwd)
                && info.process.as_deref() == Some(process)
        });
        client.input(&id, "\x03");
        assert_idle_shell(&mut client, &id);
    }
}

#[test]
fn bash_records_expanded_history_and_omits_excluded_history() {
    let host = integrated_shell(SelectedShell::Bash);
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);

    for input in ["sleep 30", "!!"] {
        client.input(&id, &format!("{input}\r"));
        client.wait_info(&id, input, |info| {
            info.resume.as_ref().is_some_and(|resume| {
                resume.line == "sleep 30" && resume.program_name.as_deref() == Some("sleep")
            })
        });
        client.input(&id, "\x03");
        assert_idle_shell(&mut client, &id);
    }

    client.input(&id, "HISTCONTROL=ignorespace\rsleep 30\r");
    client.wait_info(&id, "recorded sleep", |info| {
        info.resume
            .as_ref()
            .is_some_and(|resume| resume.program_name.as_deref() == Some("sleep"))
    });
    client.input(&id, "\x03");
    assert_idle_shell(&mut client, &id);
    client.input(&id, " sleep 30\r");
    assert_private_foreground(&host, &mut client, &id);
}

#[test]
fn zsh_omits_history_exclusions_from_restore_and_command_results() {
    let rc = format!(
        "{ZSHRC}setopt HIST_IGNORE_SPACE HIST_NO_STORE\nalias private_sleep=' /bin/sleep 30'\n"
    );
    let host = TestHost::start_with(Some(""), &[(".zshrc", &rc)]);
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("project"));
    client.attach(&id);

    assert_history_excluded_sleep(&host, &mut client, &id, " /bin/sleep 11");
    for line in [
        "private_sleep",
        "history 1; /bin/sleep 30",
        "builtin fc -ln 1; /bin/sleep 30",
    ] {
        client.input(&id, &format!("{line}\r"));
        assert_private_foreground(&host, &mut client, &id);
        client.input(&id, "\x03");
        assert_idle_shell(&mut client, &id);
    }
}

#[test]
fn zsh_omits_commands_rejected_by_the_history_hook() {
    assert_zsh_history_hook_exclusions("");
}

#[test]
fn zsh_respects_history_exclusions_with_readonly_histfile() {
    assert_zsh_history_hook_exclusions(ZSH_READONLY_HISTORY);
}

fn assert_zsh_history_hook_exclusions(setup: &str) {
    let rc = format!(
        "{ZSHRC}{setup}unsetopt HIST_IGNORE_SPACE\nzshaddhistory() {{ [[ $1 != *private* ]] }}\n"
    );
    let mut host = TestHost::start_with(Some(""), &[(".zshrc", &rc)]);
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);
    client.wait_screen(&id, "the shell prompt", Screen::has_prompt);

    assert_history_excluded_sleep(&host, &mut client, &id, "/bin/sleep 11 # private");
    let status = client.infos[&id].status.as_ref().unwrap();
    assert!(
        status
            .message
            .as_deref()
            .is_none_or(|message| !message.contains("private") && !message.contains("sleep"))
    );

    client.input(&id, "/bin/sleep 30\r");
    client.wait_info(&id, "a command accepted by the zsh history hook", |info| {
        info.resume.as_ref().is_some_and(|resume| {
            resume.line == "/bin/sleep 30" && resume.program_name.as_deref() == Some("sleep")
        })
    });
    client.input(&id, "\x03");
    assert_idle_shell(&mut client, &id);

    client.input(
        &id,
        "/bin/sh -c 'printf started > started; exec /bin/sleep 30' # private\r",
    );
    wait_for_file(&project.join("started"), "started");
    assert_folder_only_at_shutdown(&mut host, &mut client, &id, &project);
}

#[test]
fn zsh_history_probe_is_silent_and_keeps_incremental_history_unchanged() {
    for option in [
        "INC_APPEND_HISTORY",
        "INC_APPEND_HISTORY_TIME",
        "SHARE_HISTORY",
    ] {
        let rc = format!(
            "{ZSHRC}{ZSH_READONLY_HISTORY}setopt {option}\nzshaddhistory() {{ [[ $1 != *private* ]] }}\n"
        );
        let host = TestHost::start_with(Some(""), &[(".zshrc", &rc)]);
        let (mut client, _) = host.connect();
        let id = client.create(&host.folder("project"));
        client.attach(&id);
        client.wait_screen(&id, "the shell prompt", Screen::has_prompt);
        client.input(
            &id,
            ": private_history_marker\recho ordinary_history_marker\r",
        );
        client.wait_screen(
            &id,
            "the next prompt after the history commands",
            |screen| {
                screen.has_line("ordinary_history_marker")
                    && screen
                        .lines
                        .iter()
                        .rfind(|line| !line.is_empty())
                        .is_some_and(|line| line == "$")
            },
        );
        assert!(
            !client.screens[&id]
                .lines
                .iter()
                .any(|line| line.contains("read-only"))
        );
        let history = fs::read_to_string(host.dir.join("history")).unwrap();
        assert!(
            history.contains("echo ordinary_history_marker"),
            "{option}: {history}"
        );
        assert!(
            !history.contains("private_history_marker"),
            "{option}: {history}"
        );
        assert!(
            !history.contains("fief history probe"),
            "{option}: {history}"
        );
    }
}

#[test]
fn zsh_keeps_commands_private_when_the_history_probe_cannot_run() {
    let rc = format!("{ZSHRC}zshaddhistory() {{ return 0 }}\ndisable print\n");
    let mut host = TestHost::start_with(Some(""), &[(".zshrc", &rc)]);
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);
    client.wait_screen(&id, "the shell prompt", Screen::has_prompt);
    client.input(&id, "/bin/sh -c 'echo command-ran; exec /bin/sleep 30'\r");
    client.wait_screen(&id, "the running command's output", |screen| {
        screen.has_line("command-ran")
    });
    assert!(
        !client.screens[&id]
            .lines
            .iter()
            .any(|line| line.contains("no such builtin"))
    );
    assert_private_foreground(&host, &mut client, &id);
    assert_folder_only_at_shutdown(&mut host, &mut client, &id, &project);
}

#[test]
fn zsh_omits_function_definitions_excluded_from_history() {
    let rc = format!("{ZSHRC}unsetopt HIST_IGNORE_SPACE\nsetopt HIST_NO_FUNCTIONS\n");
    let mut host = TestHost::start_with(Some(""), &[(".zshrc", &rc)]);
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);
    client.wait_screen(&id, "the shell prompt", Screen::has_prompt);

    assert_history_excluded_sleep(
        &host,
        &mut client,
        &id,
        "private_sleep() { /bin/sleep 11 }; private_sleep",
    );
    let status = client.infos[&id].status.as_ref().unwrap();
    assert!(
        status
            .message
            .as_deref()
            .is_none_or(|message| !message.contains("private") && !message.contains("sleep"))
    );

    client.input(&id, "/bin/sleep 30\r");
    client.wait_info(
        &id,
        "a plain command recorded with HIST_NO_FUNCTIONS",
        |info| {
            info.resume.as_ref().is_some_and(|resume| {
                resume.line == "/bin/sleep 30" && resume.program_name.as_deref() == Some("sleep")
            })
        },
    );
    client.input(&id, "\x03");
    assert_idle_shell(&mut client, &id);

    client.input(
        &id,
        "private_sleep() { /bin/sh -c 'printf started > started; exec /bin/sleep 30' }; private_sleep\r",
    );
    wait_for_file(&project.join("started"), "started");
    assert_folder_only_at_shutdown(&mut host, &mut client, &id, &project);
}

#[test]
fn zsh_shutdown_restores_only_the_folder_when_an_excluded_command_has_just_started() {
    let rc = format!("{ZSHRC}setopt HIST_IGNORE_SPACE\n");
    let mut host = TestHost::start_with(Some(""), &[(".zshrc", &rc)]);
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);
    client.wait_screen(&id, "the shell prompt", Screen::has_prompt);

    client.input(
        &id,
        " /bin/sh -c 'printf started > started; exec /bin/sleep 30'\r",
    );
    wait_for_file(&project.join("started"), "started");
    assert_folder_only_at_shutdown(&mut host, &mut client, &id, &project);
}

#[test]
fn zsh_keeps_a_history_excluded_background_job_private_after_fg() {
    let rc = format!("{ZSHRC}setopt HIST_IGNORE_SPACE\n");
    let mut host = TestHost::start_with(Some(""), &[(".zshrc", &rc)]);
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);
    client.wait_screen(&id, "the shell prompt", Screen::has_prompt);

    client.input(&id, " /bin/sleep 30 &\r");
    client.wait_screen(&id, "a background job and the next prompt", |screen| {
        screen
            .lines
            .iter()
            .rfind(|line| !line.is_empty())
            .is_some_and(|line| line == "$")
            && screen.lines.iter().any(|line| line.starts_with("[1] "))
    });
    client.input(&id, "fg\r");
    client.wait_screen(&id, "the job moved to the foreground", |screen| {
        screen
            .lines
            .iter()
            .rfind(|line| !line.is_empty())
            .is_some_and(|line| line.starts_with("[1] ") && line.ends_with("/bin/sleep 30"))
    });
    assert_folder_only_at_shutdown(&mut host, &mut client, &id, &project);
}

fn assert_folder_only_at_shutdown(
    host: &mut TestHost,
    client: &mut Client,
    id: &SessionId,
    folder: &Path,
) {
    client.send(ClientMessage::Shutdown {
        only_if_empty: false,
    });
    let info = client.wait_for("final session info", |message| match message {
        HostMessage::FinalSessionInfo(info) if &info.id == id => Some(info.clone()),
        _ => None,
    });
    assert_eq!(info.cwd.as_deref(), Some(folder));
    assert_eq!(info.resume, None);
    assert_eq!(info.process, None);
    assert_eq!(info.agent_program, None);
    client.wait_for("shutdown completed", |message| {
        matches!(message, HostMessage::ShutdownComplete).then_some(())
    });
    assert!(host.wait_exit().success());
}

#[test]
fn zsh_keeps_an_excluded_exec_private_after_it_replaces_the_shell() {
    let rc = format!("{ZSHRC}setopt HIST_IGNORE_SPACE\n");
    let host = TestHost::start_with(Some(""), &[(".zshrc", &rc)]);
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);
    client.input(
        &id,
        r#" exec /bin/sh -c 'printf "\033]0;private\007\033]777;notify;private;private\007"; exec /bin/sleep 30'"#,
    );
    client.input(&id, "\r");
    client.wait_info(&id, "the program's attention request after exec", |info| {
        info.status
            .as_ref()
            .is_some_and(|status| status.state == ProgramState::Attention)
    });
    let info = &client.infos[&id];
    assert_eq!(info.title.as_deref(), Some("private"));
    assert_eq!(info.process, None);
    assert_eq!(info.cwd.as_deref(), Some(project.as_path()));
    assert_eq!(listed_resume(&host, &id), None);
    let status = info.status.as_ref().unwrap();
    assert_eq!(
        (status.title.as_deref(), status.message.as_deref()),
        (Some("private"), Some("private"))
    );
}

#[test]
#[ignore = "requires FIEF_TEST_FISH pointing to a fish executable"]
fn fish_omits_history_exclusions_from_restore_and_command_results() {
    let host = integrated_shell(SelectedShell::Fish);
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("project"));
    client.attach(&id);

    assert_history_excluded_sleep(&host, &mut client, &id, " /bin/sleep 11");
}

#[test]
#[ignore = "requires FIEF_TEST_FISH pointing to a fish executable"]
fn fish_uses_the_history_filter_result_from_the_shell() {
    let version = Command::new(SelectedShell::Fish.program())
        .arg("--version")
        .output()
        .unwrap();
    assert!(version.status.success());
    if version.stdout.starts_with(b"fish, version 3.") {
        return;
    }
    let rc = format!(
        r#"{FISHRC}
function fish_should_add_to_history
    if string match -q '/bin/sleep 30' -- "$argv[1]"
        printf 'checked\n' >> history-filter-calls
        test (count (cat history-filter-calls)) -gt 1
        return
    end
    return 0
end
"#
    );
    let host = TestHost::start_shell(
        SelectedShell::Fish,
        false,
        false,
        &[(".config/fish/config.fish", &rc)],
    );
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);

    client.input(&id, "/bin/sleep 30\r");
    assert_private_foreground(&host, &mut client, &id);
    assert_eq!(
        fs::read_to_string(project.join("history-filter-calls")).unwrap(),
        "checked\n"
    );
    client.input(&id, "\x03");
    assert_idle_shell(&mut client, &id);

    client.input(&id, " /bin/sleep 30\r");
    client.wait_info(
        &id,
        "leading space accepted by the fish history filter",
        |info| {
            info.resume
                .as_ref()
                .is_some_and(|resume| resume.line == " /bin/sleep 30")
        },
    );
    client.input(&id, "\x03");
    assert_idle_shell(&mut client, &id);
}

fn assert_history_excluded_sleep(host: &TestHost, client: &mut Client, id: &SessionId, line: &str) {
    client.input(id, &format!("{line}\r"));
    assert_private_foreground(host, client, id);
    client.wait_info_with_timeout(
        id,
        "long sleep omitted from the command result title",
        Duration::from_secs(20),
        |info| {
            info.status
                .as_ref()
                .is_some_and(|status| status.state == ProgramState::Done)
        },
    );
    assert_eq!(client.infos[id].status.as_ref().unwrap().title, None);
    assert_eq!(client.infos[id].process, None);
    assert_idle_shell(client, id);
}

fn assert_private_foreground(host: &TestHost, client: &mut Client, id: &SessionId) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let programs = quit_programs(client);
        if let Some(program) = programs.first() {
            assert_eq!(program.program, "Running command");
            break;
        }
        assert!(Instant::now() < deadline, "no foreground command started");
        thread::sleep(Duration::from_millis(20));
    }
    let (_, sessions) = host.connect();
    let info = sessions.iter().find(|info| &info.id == id).unwrap();
    assert_eq!(info.resume, None);
    assert_eq!(info.process, None);
}

fn quit_programs(client: &mut Client) -> Vec<QuitProgram> {
    client.send(ClientMessage::CheckQuit);
    client.wait_for("foreground programs", |message| match message {
        HostMessage::QuitPrograms(programs) => Some(programs.clone()),
        _ => None,
    })
}

#[cfg(target_os = "macos")]
#[test]
fn bash_exec_in_the_shell_group_requires_confirmation_without_a_start_report() {
    let host = TestHost::start_shell(SelectedShell::Bash, false, false, &[(".bashrc", BASHRC)]);
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let shell = client.create_with(&project, None);
    let id = shell.id;
    client.attach(&id);
    client.wait_screen(&id, "the shell prompt", Screen::has_prompt);
    client.input(&id, "set +m; PWD=.; PS1='no job control> '\r");
    client.wait_screen(&id, "the prompt with job control disabled", |screen| {
        screen.has_line("no job control>")
    });
    client.input(&id, "/bin/sleep 30\r");

    let deadline = Instant::now() + TIMEOUT;
    let shell_pid = shell.pid.to_string();
    let sleep_pid = loop {
        let output = Command::new("/usr/bin/pgrep")
            .args(["-P", &shell_pid, "-x", "sleep"])
            .output()
            .unwrap();
        if output.status.success() {
            break String::from_utf8(output.stdout)
                .unwrap()
                .trim()
                .parse::<i32>()
                .unwrap();
        }
        assert!(Instant::now() < deadline, "sleep did not start");
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(unsafe { libc::getpgid(sleep_pid) }, shell.pid as i32);

    let deadline = Instant::now() + TIMEOUT;
    loop {
        let programs = quit_programs(&mut client);
        assert_eq!(programs.len(), 1, "{programs:?}");
        if programs[0].program == "sleep" {
            break;
        }
        assert_eq!(programs[0].program, "Running command");
        assert!(
            Instant::now() < deadline,
            "sleep was never reported by name"
        );
        thread::sleep(Duration::from_millis(20));
    }
    client.send(ClientMessage::Close {
        sessions: vec![id.clone()],
    });
    assert_sleep_close_refusal(&mut client, std::slice::from_ref(&id), &id);

    client.input(&id, "\x03");
    assert_idle_shell(&mut client, &id);
}

#[cfg(target_os = "macos")]
#[test]
fn bash_history_helper_does_not_require_quit_confirmation() {
    let rc = r#"PS1='$ '
HISTCONTROL=ignorespace
PROMPT_COMMAND='
if [[ ! ${test_history_tail_installed-} ]]; then
    test_history_tail_installed=1
    _fief_history_tail() {
        if [[ ${_fief_command-} == /bin/sh\ * ]]; then
            {
                printf waiting > helper-started
                IFS= read -r release
            } < helper-release
        fi
        HISTTIMEFORMAT= builtin history 1
        builtin printf .
    }
fi'
"#;
    let host = TestHost::start_shell(SelectedShell::Bash, false, false, &[(".bashrc", rc)]);
    assert_history_helper_is_idle(
        &host,
        " /bin/sh -c 'printf started > program-started; exec /bin/sleep 30'",
    );
}

#[cfg(target_os = "macos")]
#[test]
fn zsh_history_helper_does_not_require_quit_confirmation() {
    let rc = format!(
        r#"{ZSHRC}setopt HIST_IGNORE_SPACE
alias private_sleep=' /bin/sh -c "printf started > program-started; exec /bin/sleep 30"'
TRAPDEBUG() {{
    if [[ $ZSH_DEBUG_CMD == '\builtin print -s -- '*"'# fief history probe'"* ]]; then
        builtin printf waiting > helper-started
        IFS= builtin read -r release < helper-release
    fi
}}
"#
    );
    let host = TestHost::start_with(Some(""), &[(".zshrc", &rc)]);
    assert_history_helper_is_idle(&host, "private_sleep");
}

#[cfg(target_os = "macos")]
fn assert_history_helper_is_idle(host: &TestHost, line: &str) {
    use std::io::Write;

    let project = host.folder("project");
    let path = project.join("helper-release");
    let fifo = CString::new(path.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let mut release = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);
    client.wait_screen(&id, "the shell prompt", Screen::has_prompt);
    client.input(&id, &format!("{line}\r"));
    wait_for_file(&project.join("helper-started"), "waiting");

    let deadline = Instant::now() + TIMEOUT;
    let programs = loop {
        let programs = quit_programs(&mut client);
        let reports_pending =
            matches!(programs.as_slice(), [program] if program.program == "Running command");
        if !reports_pending || Instant::now() >= deadline {
            break programs;
        }
        thread::sleep(Duration::from_millis(20));
    };
    release.write_all(b"release\n").unwrap();
    assert!(programs.is_empty(), "{programs:?}");

    wait_for_file(&project.join("program-started"), "started");
    assert_private_foreground(host, &mut client, &id);
    client.input(&id, "\x03");
    assert_idle_shell(&mut client, &id);
}

#[test]
fn bash_records_reruns_with_erasedups_and_ignoredups() {
    let host = integrated_shell(SelectedShell::Bash);
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("project"));
    client.attach(&id);
    client.input(&id, "HISTCONTROL=ignoredups:erasedups\r");
    for prefix in ["", ":\r", ""] {
        client.input(&id, &format!("{prefix}sleep 30\r"));
        client.wait_info(&id, "sleep recorded in history", |info| {
            info.resume.as_ref().is_some_and(|resume| {
                resume.line == "sleep 30" && resume.program_name.as_deref() == Some("sleep")
            })
        });
        client.input(&id, "\x03");
        assert_idle_shell(&mut client, &id);
    }
}

#[test]
fn bash_excludes_ambiguous_duplicates_when_ignorespace_is_enabled() {
    let host = integrated_shell(SelectedShell::Bash);
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("project"));
    client.attach(&id);

    for (setup, line, exclude_duplicate, excluded) in [
        ("HISTCONTROL=ignoreboth", "sleep 30", true, " sleep 30"),
        (
            "HISTCONTROL=ignorespace:erasedups",
            "sleep 31",
            true,
            " sleep 31",
        ),
        (
            "HISTCONTROL=ignoredups; HISTIGNORE='sleep 60'",
            "sleep 32",
            false,
            "sleep 60",
        ),
    ] {
        client.input(&id, &format!("{setup}\r"));
        for duplicate in [false, true] {
            client.input(&id, &format!("{line}\r"));
            if duplicate && exclude_duplicate {
                assert_private_foreground(&host, &mut client, &id);
            } else {
                client.wait_info(&id, "the recorded sleep", |info| {
                    info.resume
                        .as_ref()
                        .is_some_and(|resume| resume.line == line)
                });
            }
            client.input(&id, "\x03");
            assert_idle_shell(&mut client, &id);
        }
        client.input(&id, &format!("{excluded}\r"));
        assert_private_foreground(&host, &mut client, &id);
        client.input(&id, "\x03");
        assert_idle_shell(&mut client, &id);
    }
}

#[test]
fn bash_records_only_one_new_history_entry_with_cmdhist_off() {
    let host = integrated_shell(SelectedShell::Bash);
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("project"));
    client.attach(&id);
    client.input(&id, "shopt -u cmdhist\rsleep 30\r");
    client.wait_info(&id, "one new history entry", |info| {
        info.resume.as_ref().is_some_and(|resume| {
            resume.line == "sleep 30" && resume.program_name.as_deref() == Some("sleep")
        })
    });
    client.input(&id, "\x03");
    assert_idle_shell(&mut client, &id);

    client.input(&id, "for i in x;\rdo\rsleep 30\rdone\r");
    client.wait_info(&id, "a command with multiple history entries", |info| {
        info.process.as_deref() == Some("sleep") && info.resume.is_none()
    });
    client.input(&id, "\x03");
    assert_idle_shell(&mut client, &id);
}

#[test]
fn bash_restores_multiline_input_only_when_bracketed_paste_is_available() {
    let rc = format!(
        "{BASHRC}printf '%s %s\\n' \"${{BASH_VERSINFO[0]}}\" \"${{BASH_VERSINFO[1]}}\" > bash-version\n"
    );
    let host = TestHost::start_shell(SelectedShell::Bash, false, false, &[(".bashrc", &rc)]);
    assert_shell_multiline_restore(&host, |project| {
        let version = fs::read_to_string(project.join("bash-version")).unwrap();
        let mut numbers = version
            .split_whitespace()
            .map(|part| part.parse::<u32>().unwrap());
        (numbers.next().unwrap(), numbers.next().unwrap()) >= (5, 1)
    });
}

#[test]
#[ignore = "requires FIEF_TEST_FISH pointing to a fish executable"]
fn fish_restores_multiline_input_with_bracketed_paste() {
    let host = integrated_shell(SelectedShell::Fish);
    assert_shell_multiline_restore(&host, |_| true);
}

fn assert_shell_multiline_restore(host: &TestHost, can_paste: impl FnOnce(&Path) -> bool) {
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let resume = Resume {
        line: "touch first-file\ntouch second-file".into(),
        submit: true,
        cwd: project.clone(),
        program_name: None,
    };
    let id = client.create_with(&project, Some(resume.clone())).id;
    client.send(ClientMessage::Attach {
        session: id.clone(),
        size: SIZE,
        request: 0,
    });
    client.wait_screen(&id, "shell after startup", |screen| {
        screen.lines.iter().any(|line| line.starts_with('$'))
    });
    let pasted = can_paste(&project);
    if pasted {
        client.wait_screen(&id, "both lines in the prompt", |screen| {
            screen.lines.windows(2).any(|rows| {
                rows[0].trim_end() == "$ touch first-file" && rows[1].trim() == "touch second-file"
            })
        });
    } else {
        client.wait_screen(
            &id,
            "empty prompt without bracketed paste",
            Screen::has_prompt,
        );
    }
    assert_eq!(listed_resume(host, &id), Some(resume));
    assert!(!project.join("first-file").exists());
    assert!(!project.join("second-file").exists());
    if pasted {
        client.input(&id, "\r");
        assert_idle_shell(&mut client, &id);
        assert!(project.join("first-file").exists());
        assert!(project.join("second-file").exists());
    } else {
        client.input(&id, "echo checked-$((2+2))\r");
        client.wait_screen(&id, "a newly typed command", |screen| {
            screen.has_line("checked-4")
        });
        assert!(!project.join("first-file").exists());
        assert!(!project.join("second-file").exists());
    }
}

#[test]
fn bash_startup_matches_an_unintegrated_login_and_nonlogin_shell() {
    let profiles = [
        (
            ".bash_profile",
            "echo bash_profile >> startup-order\nPS1='$ '\n",
        ),
        (
            ".bash_login",
            "echo bash_login >> startup-order\nPS1='$ '\n",
        ),
        (".profile", "echo profile >> startup-order\nPS1='$ '\n"),
    ];
    let rc = (".bashrc", "echo bashrc >> startup-order\nPS1='$ '\n");
    let command = r#"set -o > shell-options; shopt -p >> shell-options; printf '%s\n' "$HISTFILE" >> shell-options; /usr/bin/env -0 > environment && echo state-saved"#;
    for (index, first) in ["bash_profile\n", "bash_login\n", "profile\n"]
        .into_iter()
        .enumerate()
    {
        let mut files = profiles[index..].to_vec();
        files.push(rc);
        assert_startup(SelectedShell::Bash, true, &files, command, first);
    }
    let mut files = profiles.to_vec();
    files.push(rc);
    assert_startup(SelectedShell::Bash, false, &files, command, "bashrc\n");
}

#[test]
fn bash_startup_preserves_nounset_and_user_err_and_return_traps() {
    let rc = r#"PS1='$ '
set -uET
trap 'echo ERR >> err.log' ERR
trap 'if [[ ${return_probe-} ]]; then echo RETURN >> return.log; fi' RETURN
PROMPT_COMMAND='printf "user-status=%s\n" "$?"'
"#;
    for (login, path) in [(true, ".bash_profile"), (false, ".bashrc")] {
        let host = TestHost::start_shell(
            SelectedShell::Bash,
            login,
            false,
            &[(path, rc), ("project/return-probe", "return_probe=1\n")],
        );
        let project = host.folder("project");
        let (mut client, _) = host.connect();
        let id = client.create(&project);
        client.attach(&id);
        assert!(client.screens[&id].has_line("user-status=0"));
        let assert_no_shell_error = |screen: &Screen| {
            for line in &screen.lines {
                assert!(
                    !line.contains("unbound variable") && !line.contains(": line "),
                    "unexpected bash diagnostic: {line}"
                );
            }
        };
        assert_no_shell_error(&client.screens[&id]);
        client.input(&id, "sleep 2; echo sleep-finished\r");
        client.wait_info(&id, "a command recorded with nounset and traps", |info| {
            info.resume
                .as_ref()
                .is_some_and(|resume| resume.line == "sleep 2; echo sleep-finished")
        });
        client.wait_screen(
            &id,
            "the job finished and returned to the prompt",
            |screen| {
                screen
                    .lines
                    .windows(3)
                    .any(|lines| lines == ["sleep-finished", "user-status=0", "$"])
            },
        );
        assert_no_shell_error(&client.screens[&id]);
        assert!(!project.join("err.log").exists());

        client.input(
            &id,
            r#"{ [[ $- == *u* && $- == *E* && $- == *T* ]] && echo shell-options-kept; trap -p ERR RETURN > trap-state; source ./return-probe; unset return_probe; } 2>probe-stderr; echo traps-saved"#,
        );
        client.input(&id, "\r");
        client.wait_screen(&id, "the user traps saved", |screen| {
            screen.has_line("traps-saved")
        });
        assert!(client.screens[&id].has_line("shell-options-kept"));
        assert_eq!(
            fs::read_to_string(project.join("trap-state")).unwrap(),
            "trap -- 'echo ERR >> err.log' ERR\ntrap -- 'if [[ ${return_probe-} ]]; then echo RETURN >> return.log; fi' RETURN\n"
        );
        assert_eq!(
            fs::read_to_string(project.join("return.log")).unwrap(),
            "RETURN\n"
        );
        assert_eq!(
            fs::read_to_string(project.join("probe-stderr")).unwrap(),
            ""
        );
        assert!(!project.join("err.log").exists());
        client.input(&id, "/bin/sh -c 'exit 7'\r");
        client.wait_screen(
            &id,
            "the failing command reached the user prompt",
            |screen| screen.has_line("user-status=7"),
        );
        assert_eq!(
            fs::read_to_string(project.join("err.log")).unwrap(),
            "ERR\n"
        );
        assert_no_shell_error(&client.screens[&id]);
    }
}

#[test]
fn bash_return_trap_excludes_integration_functions_at_login_and_nonlogin() {
    let rc = r#"PS1='$ '
set -T
trap 'printf "%s\n" "${FUNCNAME[*]}" >> return-stack' RETURN
"#;
    for (login, path) in [(true, ".bash_profile"), (false, ".bashrc")] {
        let host = TestHost::start_shell(SelectedShell::Bash, login, false, &[(path, rc)]);
        let project = host.folder("project");
        let (mut client, _) = host.connect();
        let id = client.create(&project);
        client.attach(&id);
        client.input(
            &id,
            "user_function() { :; }; user_function; [[ $- == *T* ]] && echo trace-kept\r",
        );
        client.wait_screen(&id, "functrace remains enabled", |screen| {
            screen
                .lines
                .windows(2)
                .any(|lines| lines == ["trace-kept", "$"])
        });
        let calls = fs::read_to_string(project.join("return-stack")).unwrap();
        assert!(
            calls
                .lines()
                .any(|line| line.split_whitespace().next() == Some("user_function")),
            "{calls}"
        );
        assert!(!calls.contains("_fief_"), "{calls}");
    }
}

#[test]
#[ignore = "requires FIEF_TEST_FISH pointing to a fish executable"]
fn fish_user_functions_do_not_shadow_integration_builtins() {
    let rc = format!(
        "{FISHRC}
function fish_title; end
function fish_greeting; end
function string
    builtin printf 'shadow string\n' >&2
end
function test
    builtin printf 'shadow test\n' >&2
end
"
    );
    let host = TestHost::start_shell(
        SelectedShell::Fish,
        false,
        false,
        &[(".config/fish/config.fish", &rc)],
    );
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("project"));
    client.attach(&id);
    client.input(&id, "sleeper 30\r");
    client.wait_info(&id, "recorded alias despite shadowed builtins", |info| {
        info.process.as_deref() == Some("sleeper")
            && info
                .resume
                .as_ref()
                .is_some_and(|resume| resume.line == "sleeper 30")
    });
    assert!(!client.screens[&id].has_line("shadow string"));
    assert!(!client.screens[&id].has_line("shadow test"));
    client.input(&id, "\x03");
    assert_idle_shell(&mut client, &id);
}

#[test]
#[ignore = "requires FIEF_TEST_FISH pointing to a fish executable"]
fn fish_startup_preserves_vendor_configuration_and_the_original_environment() {
    let config = format!(
        "{FISHRC}echo config >> startup-order\nif status is-login; echo login >> startup-order; end\n"
    );
    let files = [
        (
            ".config/fish/conf.d/01-fief-test-user.fish",
            "echo user >> startup-order\n",
        ),
        (
            "vendor/fish/vendor_conf.d/02-fief-test-vendor.fish",
            "echo vendor >> startup-order\n",
        ),
        (".config/fish/config.fish", &config),
    ];
    let command = r#"set --show fish_key_bindings fish_features XDG_DATA_DIRS > shell-options; /usr/bin/env -0 > environment && echo state-saved"#;
    for (login, order) in [
        (false, "user\nvendor\nconfig\n"),
        (true, "user\nvendor\nconfig\nlogin\n"),
    ] {
        assert_startup(SelectedShell::Fish, login, &files, command, order);
    }
}

fn assert_startup(
    shell: SelectedShell,
    login: bool,
    files: &[(&str, &str)],
    command: &str,
    expected_order: &str,
) {
    let read_state = |baseline| {
        let host = TestHost::start_shell(shell, login, baseline, files);
        let project = host.folder("project");
        let (mut client, _) = host.connect();
        let id = client.create(&project);
        client.attach(&id);
        client.input(&id, &format!("{command}\r"));
        client.wait_screen(&id, "saved shell state", |screen| {
            screen.has_line("state-saved")
        });
        assert_eq!(
            fs::read_to_string(project.join("startup-order")).unwrap(),
            expected_order
        );
        if !baseline {
            client.input(&id, "sleep 30\r");
            client.wait_info(&id, "record from the configured shell", |info| {
                info.resume.as_ref().is_some_and(|resume| {
                    resume.line == "sleep 30" && resume.program_name.as_deref() == Some("sleep")
                })
            });
            client.input(&id, "\x03");
            assert_idle_shell(&mut client, &id);
        }
        let read = |file| {
            fs::read_to_string(project.join(file))
                .unwrap()
                .replace(host.dir.to_str().unwrap(), "$HOME")
        };
        let environment = read("environment")
            .split_terminator('\0')
            .map(|entry| {
                let (name, value) = entry.split_once('=').unwrap();
                (name.to_owned(), value.to_owned())
            })
            .collect::<BTreeMap<_, _>>();
        (read("shell-options"), environment)
    };
    let (baseline_options, mut baseline_env) = read_state(true);
    let (repeated_options, repeated_env) = read_state(true);
    let (integrated_options, mut integrated_env) = read_state(false);
    assert_eq!(baseline_options, repeated_options);
    assert_eq!(integrated_options, baseline_options);
    integrated_env.retain(|name, _| baseline_env.get(name) == repeated_env.get(name));
    baseline_env.retain(|name, value| repeated_env.get(name) == Some(value));
    assert_eq!(integrated_env, baseline_env);
}

#[test]
fn zsh_reports_a_long_success_until_it_is_seen() {
    let host = TestHost::start_with(Some(""), &[(".zshrc", ZSHRC)]);
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("project"));
    client.attach(&id);

    client.input(&id, "print short-result\r");
    client.wait_screen(&id, "the short command and prompt", |screen| {
        screen.has_line("short-result") && screen.has_line("$")
    });
    client.drain();
    assert_eq!(client.infos[&id].status, None);

    let line = "(sleep 2; exec cat </dev/tty) & sleep 11";
    client.input(&id, &format!("{line}\r"));
    client.wait_info_with_timeout(
        &id,
        "the successful command result",
        Duration::from_secs(20),
        |info| info.status.is_some(),
    );
    let status = client.infos[&id].status.as_ref().unwrap();
    assert_eq!((status.state, status.seen), (ProgramState::Done, false));
    assert_eq!(status.title.as_deref(), Some(line));
    let seconds = status.message.as_ref().unwrap().strip_suffix('s').unwrap();
    assert!(seconds.parse::<u64>().unwrap() >= 10);

    client.send(ClientMessage::MarkSeen {
        session: id.clone(),
    });
    client.wait_info(&id, "the removal of the seen command result", |info| {
        info.status.is_none()
    });

    client.input(&id, "kill %1; fg; exit\r");
    client.wait_for("the shell to exit after job cleanup", |message| {
        matches!(message, HostMessage::SessionRemoved(removed) if *removed == id).then_some(())
    });
}

#[test]
fn zsh_reports_a_long_failure_until_the_next_command_starts() {
    let rc =
        format!("{ZSHRC}function precmd {{ return 7 }}\nfail_late() {{ sleep 11; return 300; }}\n");
    let host = TestHost::start_with(Some(""), &[(".zshrc", &rc)]);
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("project"));
    client.attach(&id);

    client.input(&id, "fail_late\r");
    client.wait_info_with_timeout(
        &id,
        "the failed command result",
        Duration::from_secs(20),
        |info| info.status.is_some(),
    );
    let status = client.infos[&id].status.as_ref().unwrap();
    assert_eq!((status.state, status.seen), (ProgramState::Error, false));
    assert_eq!(status.title.as_deref(), Some("fail_late"));
    let message = status.message.as_deref().unwrap();
    let seconds = message
        .strip_prefix("exit 300 · ")
        .unwrap()
        .strip_suffix('s')
        .unwrap();
    assert!(seconds.parse::<u64>().unwrap() >= 10);

    client.input(&id, "sleep 30\r");
    client.wait_info(
        &id,
        "the next command running without the old result",
        |info| {
            info.status.is_none()
                && info
                    .resume
                    .as_ref()
                    .is_some_and(|resume| resume.line == "sleep 30")
        },
    );
}

#[test]
fn zsh_does_not_report_completion_when_a_long_command_is_suspended() {
    let host = TestHost::start_with(Some(""), &[(".zshrc", ZSHRC)]);
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("project"));
    client.attach(&id);

    client.input(&id, "sleep 30\r");
    client.wait_info(&id, "the command before suspension", |info| {
        info.process.as_deref() == Some("sleep") && info.resume.is_some()
    });
    client.input(&id, "\x1a");
    client.wait_info(&id, "the prompt with the first job suspended", |info| {
        info.process.is_none() && info.resume.is_none()
    });

    let line = "bg %1; sleep 30";
    client.input(&id, &format!("{line}\r"));
    client.wait_info(&id, "the second command before suspension", |info| {
        info.process.as_deref() == Some("sleep")
            && info
                .resume
                .as_ref()
                .is_some_and(|resume| resume.line == line)
    });
    thread::sleep(Duration::from_secs(10));
    client.input(&id, "\x1a");
    client.wait_info(
        &id,
        "the suspended command returning to the prompt",
        |info| info.process.is_none() && info.resume.is_none(),
    );
    let status = client.infos[&id].status.clone();

    client.input(&id, "kill %1 %2; fg %1; fg %2; exit\r");
    client.wait_for("the shell to exit after ending both jobs", |message| {
        matches!(message, HostMessage::SessionRemoved(removed) if *removed == id).then_some(())
    });
    assert_eq!(status, None);
}

#[test]
fn zsh_records_pipelines_loops_and_the_directory_where_commands_were_entered() {
    let host = TestHost::start_with(Some(""), &[(".zshrc", ZSHRC)]);
    let project = host.folder("project");
    let sub = host.folder("project/sub");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);

    for (line, shell_cwd, name) in [
        ("sleep 30 | cat", &project, None),
        ("while true; do sleep 1; done", &project, None),
        ("cd sub && sleep 30", &sub, Some("sleep")),
    ] {
        client.input(&id, &format!("{line}\r"));
        let expected = Resume {
            line: line.into(),
            submit: false,
            cwd: project.clone(),
            program_name: name.map(str::to_owned),
        };
        client.wait_info(&id, line, |info| {
            info.cwd.as_ref() == Some(shell_cwd) && info.resume.as_ref() == Some(&expected)
        });
        client.input(&id, "\x03");
        client.wait_info(&id, "no restore command after interruption", |info| {
            info.resume.is_none() && info.process.is_none()
        });
    }
}

#[test]
fn zsh_records_a_multiline_command_with_user_options_and_aliases() {
    let rc = format!(
        "{ZSHRC}setopt ksh_arrays no_unset err_return\nalias printf=false\nalias builtin=false\n"
    );
    let host = TestHost::start_with(Some(""), &[(".zshrc", &rc)]);
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);

    client.input(&id, "  while  true; do\r");
    client.wait_screen(&id, "the first continuation prompt", |screen| {
        screen.has_line(">")
    });
    client.input(&id, "  sleep  1\r");
    client.wait_screen(&id, "another continuation prompt", |screen| {
        screen
            .lines
            .windows(2)
            .any(|rows| rows == [">   sleep  1", ">"])
    });
    client.input(&id, "done  \r");
    let line = "  while  true; do\n  sleep  1\ndone  ";
    client.wait_info(&id, "the complete multiline command", |info| {
        info.resume
            .as_ref()
            .is_some_and(|resume| resume.line == line && !resume.submit)
    });
}

#[test]
fn zsh_records_the_expanded_history_reference() {
    let host = TestHost::start_with(Some(""), &[(".zshrc", ZSHRC)]);
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);

    client.input(&id, "sleep 30\r");
    client.wait_info(&id, "sleep before interruption", |info| {
        info.process.as_deref() == Some("sleep")
    });
    client.input(&id, "\x03");
    client.wait_screen(&id, "the prompt after interruption", |screen| {
        screen.has_line("$")
    });
    client.wait_info(&id, "the cleared record after interruption", |info| {
        info.process.is_none() && info.resume.is_none()
    });

    client.input(&id, "!!\r");
    let expected = Resume {
        line: "sleep 30".into(),
        submit: false,
        cwd: project,
        program_name: Some("sleep".into()),
    };
    client.wait_info(&id, "the expanded history command", |info| {
        info.process.as_deref() == Some("sleep") && info.resume.as_ref() == Some(&expected)
    });
}

#[test]
fn foreground_name_uses_the_recorded_wrapper_word_when_available() {
    let host = TestHost::start_with(Some(""), &[(".zshrc", ZSHRC)]);
    let project = host.folder("program-names");
    let wrapper = project.join("wrapper name");
    fs::write(&wrapper, "#!/bin/sh\nexec /bin/sleep 30\n").unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();

    let (mut client, _) = host.connect();
    let info = client.create_with(&project, None);
    assert_eq!(info.shell, "zsh");
    let id = info.id;
    client.attach(&id);
    client.input(&id, "export PATH=.:$PATH\r");
    for line in [
        "'wrapper name'",
        "FIRST='two words' SECOND=2 'wrapper name'",
        "'./wrapper name'",
    ] {
        client.input(&id, &format!("{line}\r"));
        client.wait_info(&id, line, |info| {
            info.process.as_deref() == Some("wrapper name")
                && info
                    .resume
                    .as_ref()
                    .is_some_and(|resume| resume.line == line)
        });
        client.input(&id, "\x03");
        client.wait_info(&id, "the shell at its prompt", |info| {
            info.process.is_none() && info.resume.is_none()
        });
    }

    client.input(&id, "preexec_functions=()\r'./wrapper name'\r");
    client.wait_info(&id, "the program without a recorded command line", |info| {
        info.process.as_deref() == Some("sleep")
    });
}

#[test]
fn foreground_name_comes_from_the_job_started_in_an_inner_shell() {
    let host = TestHost::start_with(Some(""), &[(".zshrc", ZSHRC)]);
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("nested-shell"));
    client.attach(&id);

    client.input(&id, "zsh -f\r");
    client.wait_info(&id, "the inner zsh", |info| {
        info.process.as_deref() == Some("zsh")
    });
    client.input(&id, "sleep 30\r");
    client.wait_info(&id, "the inner shell's sleep", |info| {
        info.process.as_deref() == Some("sleep")
    });
}

#[test]
fn restored_commands_keep_the_recorded_wrapper_name_for_one_run() {
    let host = TestHost::start_with(
        Some(""),
        &[
            (".zshrc", ZSHRC),
            ("bin/agent-wrap", "#!/bin/sh\nexec sleep \"$@\"\n"),
        ],
    );
    fs::set_permissions(
        host.dir.join("bin/agent-wrap"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let original = client.create(&project);
    client.attach(&original);

    client.input(&original, "FOO=1 ~/bin/agent-wrap 30\r");
    client.wait_info(
        &original,
        "the wrapper name on the running command",
        |info| {
            info.process.as_deref() == Some("agent-wrap")
                && info
                    .resume
                    .as_ref()
                    .is_some_and(|resume| resume.program_name.as_deref() == Some("agent-wrap"))
        },
    );
    client.send(ClientMessage::CheckQuit);
    assert_eq!(
        client.wait_for(
            "the wrapper name in the quit list",
            |message| match message {
                HostMessage::QuitPrograms(running) => Some(running.clone()),
                _ => None,
            }
        ),
        vec![QuitProgram {
            program: "agent-wrap".into(),
            cwd: Some(project.clone()),
        }]
    );
    client.input(&original, "\x03");
    client.wait_info(&original, "the original shell at its prompt", |info| {
        info.process.is_none() && info.resume.is_none()
    });

    for submit in [true, false] {
        let resume = Resume {
            line: "sleep 30".into(),
            submit,
            cwd: project.clone(),
            program_name: Some("agent-wrap".into()),
        };
        let restored = client.create_with(&project, Some(resume)).id;
        client.send(ClientMessage::Attach {
            session: restored.clone(),
            size: SIZE,
            request: 0,
        });
        if !submit {
            client.wait_screen(&restored, "the prefilled restore line", |screen| {
                screen.has_line("$ sleep 30")
            });
            client.input(&restored, "\r");
        }
        client.wait_info(
            &restored,
            "the saved name on the restored command",
            |info| {
                info.process.as_deref() == Some("agent-wrap")
                    && info.resume.as_ref().is_some_and(|resume| {
                        resume.line == "sleep 30"
                            && resume.program_name.as_deref() == Some("agent-wrap")
                    })
            },
        );
        client.input(&restored, "\x03");
        client.wait_info(&restored, "the restored shell at its prompt", |info| {
            info.process.is_none() && info.resume.is_none()
        });

        client.input(&restored, "sleep 30\r");
        client.wait_info(&restored, "the same line typed after the restore", |info| {
            info.process.as_deref() == Some("sleep")
        });
        client.input(&restored, "\x03");
        client.wait_info(&restored, "the shell after sleep", |info| {
            info.process.is_none() && info.resume.is_none()
        });
    }
}

#[test]
fn zsh_restores_a_continued_job_from_its_arguments() {
    let rc = format!("{ZSHRC}alias bring_back=fg\n");
    let host = TestHost::start_with(Some(""), &[(".zshrc", &rc)]);
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);

    client.input(&id, "sleep 30\r");
    client.wait_info(&id, "sleep before suspension", |info| {
        info.process.as_deref() == Some("sleep")
    });
    let expected = Resume {
        line: "sleep 30".into(),
        submit: false,
        cwd: project,
        program_name: None,
    };
    for line in ["fg", "bring_back", "%1"] {
        client.input(&id, "\x1a");
        client.wait_screen(&id, "the prompt after suspension", |screen| {
            screen.has_line("$")
        });
        client.wait_info(&id, "no restore command for the suspended job", |info| {
            info.process.is_none() && info.resume.is_none()
        });
        client.input(&id, &format!("{line}\r"));
        client.wait_info(&id, line, |info| {
            info.process.as_deref() == Some("sleep") && info.resume.as_ref() == Some(&expected)
        });
    }
}

#[test]
fn zsh_reports_commands_after_standard_output_is_redirected() {
    let host = TestHost::start_with(Some(""), &[(".zshrc", ZSHRC)]);
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);

    client.input(&id, "exec > out.txt\r");
    client.input(&id, "sleep 30\r");
    let expected = Resume {
        line: "sleep 30".into(),
        submit: false,
        cwd: project.clone(),
        program_name: Some("sleep".into()),
    };
    client.wait_info(&id, "sleep with redirected standard output", |info| {
        info.process.as_deref() == Some("sleep") && info.resume.as_ref() == Some(&expected)
    });
    client.input(&id, "\x03");
    client.wait_info(&id, "the cleared record after interruption", |info| {
        info.process.is_none() && info.resume.is_none()
    });
    assert!(fs::read(project.join("out.txt")).unwrap().is_empty());
}

#[test]
fn terminal_output_with_the_wrong_nonce_does_not_replace_a_zsh_command() {
    let host = TestHost::start_with(Some(""), &[(".zshrc", ZSHRC)]);
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);
    let line = r#"/bin/sh -c 'printf "\033]7502;event=start:nonce=00000000000000000000000000000000:cwd=2f:cmd=666f72676564\007report-printed\n"; exec sleep 30'"#;
    client.input(&id, &format!("{line}\r"));
    client.wait_screen(&id, "the program's output after its report", |screen| {
        screen.has_line("report-printed")
    });
    client.wait_info(&id, "the program that printed the report", |info| {
        info.process.as_deref() == Some("sh")
    });
    assert_eq!(
        listed_resume(&host, &id),
        Some(Resume {
            line: line.into(),
            submit: false,
            cwd: project,
            program_name: Some("sh".into()),
        }),
    );
}

#[test]
fn zsh_reads_the_original_startup_files_and_preserves_zdotdir() {
    for (zdotdir, zshenv_path, zshenv, zshrc_path, final_dir) in [
        ("", ".zshenv", "export USER_ZSHENV=loaded\n", ".zshrc", None),
        (
            "original",
            "original/.zshenv",
            "export USER_ZSHENV=loaded\n",
            "original/.zshrc",
            Some("original"),
        ),
        (
            "original",
            "original/.zshenv",
            "export USER_ZSHENV=loaded\nexport ZDOTDIR=$HOME/redirected\n",
            "redirected/.zshrc",
            Some("redirected"),
        ),
    ] {
        let zshrc = format!(
            "{ZSHRC}export USER_ZSHRC=loaded\n\
            function user_precmd {{ export USER_PRECMD=loaded; }}\n\
            function user_preexec {{ export USER_PREEXEC=loaded; }}\n\
            precmd_functions+=(user_precmd)\npreexec_functions+=(user_preexec)\n"
        );
        let host = TestHost::start_with(
            Some(zdotdir),
            &[(zshenv_path, zshenv), (zshrc_path, &zshrc)],
        );
        let project = host.folder("project");
        let (mut client, _) = host.connect();
        let id = client.create(&project);
        client.attach(&id);
        client.input(&id, "print -r -- \"${ZDOTDIR-<unset>}\" > zdotdir; /usr/bin/env > child-env; echo startup-checked\r");
        client.wait_screen(&id, "the saved startup environment", |screen| {
            screen.has_line("startup-checked")
        });
        let zdotdir = match final_dir {
            Some(folder) => host.dir.join(folder).to_str().unwrap().to_owned(),
            None => "<unset>".to_owned(),
        };
        assert_eq!(
            fs::read_to_string(project.join("zdotdir")).unwrap(),
            format!("{zdotdir}\n")
        );
        let env = fs::read_to_string(project.join("child-env")).unwrap();
        for name in ["USER_ZSHENV", "USER_ZSHRC", "USER_PRECMD", "USER_PREEXEC"] {
            assert!(
                env.lines().any(|line| line == format!("{name}=loaded")),
                "{env}"
            );
        }
        for name in ["FIEF_ZSH_ZDOTDIR", "FIEF_SHELL_NONCE", "_fief_nonce"] {
            assert!(
                !env.lines()
                    .any(|line| line.starts_with(&format!("{name}="))),
                "{env}"
            );
        }
    }
}

#[test]
#[cfg(target_os = "macos")]
fn startup_script_leaves_the_inner_prompt_idle_and_allows_close() {
    let host = startup_script_host("");
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("project"));
    client.attach(&id);
    assert!(quit_programs(&mut client).is_empty());
    client.wait_info(&id, "idle inner shell", |info| info.process.is_none());
    assert_eq!(listed_resume(&host, &id), None);
    client.send(ClientMessage::Close {
        sessions: vec![id.clone()],
    });
    client.wait_for("the idle wrapped shell to close", |message| {
        matches!(message, HostMessage::SessionRemoved(removed) if *removed == id).then_some(())
    });
}

#[test]
#[cfg(target_os = "macos")]
fn startup_script_uses_the_inner_cwd_for_display_and_restore() {
    let mut host = startup_script_host("");
    let project = host.folder("project");
    let sub = host.folder("project/sub");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);
    client.input(&id, "cd sub\r");
    client.wait_info(&id, "inner shell cwd", |info| {
        info.cwd.as_ref() == Some(&sub)
    });
    assert_folder_only_at_shutdown(&mut host, &mut client, &id, &sub);
}

#[test]
#[cfg(target_os = "macos")]
fn startup_script_prefills_the_inner_shell_without_submitting() {
    let host = startup_script_host("stty icanon echo\nzmodload zsh/zselect\nzselect -t 150\n");
    assert_startup_replacement_prefills(host);
}

#[test]
#[cfg(target_os = "macos")]
fn startup_script_prefills_the_inner_shell_after_a_delayed_wrapper() {
    let host = startup_script_host_with_wrapper(
        "",
        &format!(
            "env {STARTUP_WRAPPER_ENV}=1 \"$HOME/delayed-wrapper\" startup_wrapper_process --exact --ignored --nocapture --quiet"
        ),
    );
    symlink(
        std::env::current_exe().unwrap(),
        host.dir.join("delayed-wrapper"),
    )
    .unwrap();
    assert_startup_replacement_prefills(host);
}

#[test]
#[cfg(target_os = "macos")]
fn startup_exec_of_bash_prefills_without_submitting() {
    let host = TestHost::start_with(Some(""), &[(".zshrc", "export PS1='$ '; exec /bin/bash\n")]);
    assert_startup_replacement_prefills(host);
}

#[cfg(target_os = "macos")]
fn assert_startup_replacement_prefills(host: TestHost) {
    const RESTORED_LINE: &str = "echo restored-line";
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let info = client.create_with(
        &project,
        Some(Resume {
            line: RESTORED_LINE.into(),
            submit: false,
            cwd: project.clone(),
            program_name: None,
        }),
    );
    assert_eq!(info.cwd.as_deref(), Some(project.as_path()));
    client.attach(&info.id);
    let prompt = format!("$ {RESTORED_LINE}");
    client.wait_screen(&info.id, "the prefilled restore line", |screen| {
        screen.has_line(&prompt)
    });
    let notice = format!("Restored from the last session: {RESTORED_LINE}");
    let lines = &client.screens[&info.id].lines;
    let occurrences = lines
        .iter()
        .filter(|line| **line != notice)
        .flat_map(|line| line.match_indices(RESTORED_LINE))
        .count();
    assert_eq!(occurrences, 1, "{}", lines.join("\n"));
    client.input(&info.id, "-edited\r");
    client.wait_screen(&info.id, "the edited command's output", |screen| {
        screen.has_line("restored-line-edited")
    });
    assert!(!client.screens[&info.id].has_line("restored-line"));
}

#[test]
#[cfg(target_os = "macos")]
fn startup_script_reports_and_restores_the_inner_foreground_job() {
    let mut host = startup_script_host("");
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);
    client.input(
        &id,
        "/bin/sh -c 'trap \"\" HUP; echo $$ > inner-job; exec /bin/sleep 300'\r",
    );
    let resume = Resume {
        line: "/bin/sleep 300".into(),
        submit: false,
        cwd: project.clone(),
        program_name: None,
    };
    client.wait_info(&id, "inner foreground job", |info| {
        info.process.as_deref() == Some("sleep") && info.resume.as_ref() == Some(&resume)
    });
    assert_eq!(
        quit_programs(&mut client),
        [QuitProgram {
            program: "sleep".into(),
            cwd: Some(project.clone()),
        }]
    );
    client.send(ClientMessage::Close {
        sessions: vec![id.clone()],
    });
    assert_sleep_close_refusal(&mut client, std::slice::from_ref(&id), &id);
    assert_eq!(listed_resume(&host, &id), Some(resume.clone()));
    let pid = fs::read_to_string(project.join("inner-job"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    client.send(ClientMessage::Shutdown {
        only_if_empty: false,
    });
    let final_resume = client.wait_for("the final inner foreground job", |message| match message {
        HostMessage::FinalSessionInfo(info) if info.id == id => Some(info.resume.clone()),
        _ => None,
    });
    assert_eq!(final_resume, Some(resume));
    client.wait_for("shutdown completed", |message| {
        matches!(message, HostMessage::ShutdownComplete).then_some(())
    });
    assert!(host.wait_exit().success());
    assert_process_ended(pid);
}

#[test]
#[cfg(target_os = "macos")]
fn startup_script_reports_and_restores_an_exec_in_the_inner_shell_group() {
    let host = startup_script_host("");
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);
    client.input(&id, "exec /bin/sleep 30\r");
    let resume = Resume {
        line: "/bin/sleep 30".into(),
        submit: false,
        cwd: project.clone(),
        program_name: None,
    };
    client.wait_info(&id, "sleep in the inner shell group", |info| {
        info.process.as_deref() == Some("sleep") && info.resume.as_ref() == Some(&resume)
    });
    assert_eq!(
        quit_programs(&mut client),
        [QuitProgram {
            program: "sleep".into(),
            cwd: Some(project),
        }]
    );
    client.send(ClientMessage::Close {
        sessions: vec![id.clone()],
    });
    assert_sleep_close_refusal(&mut client, std::slice::from_ref(&id), &id);
    assert_eq!(listed_resume(&host, &id), Some(resume));
    client.input(&id, "\x03");
    client.wait_for("the inner exec session to exit", |message| {
        matches!(message, HostMessage::SessionRemoved(removed) if *removed == id).then_some(())
    });
}

#[test]
#[cfg(target_os = "macos")]
fn startup_script_saves_a_claude_continuation_for_automatic_submission() {
    let host = startup_script_host("");
    let project = claude_fixture(&host);
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);
    let args = "--ignored --nocapture --quiet --skip=fish_ --skip=host_process --skip=startup_wrapper_process";
    client.input(
        &id,
        &format!(
            "PATH=\"$HOME/bin:$PATH\" {AGENT_ENV}=1 CLAUDE_CONFIG_DIR=\"$HOME/claude config\" claude {args}\r"
        ),
    );
    client.wait_screen(&id, "the running Claude fixture", |screen| {
        screen.has_line("agent ready")
    });
    let resume = Resume {
        line: format!(
            "CLAUDE_CONFIG_DIR='{}' claude {args} --resume {AGENT_CONVERSATION}",
            host.dir.join("claude config").display()
        ),
        submit: true,
        cwd: project,
        program_name: None,
    };
    client.wait_info(&id, "the inner Claude continuation", |info| {
        info.process.as_deref() == Some("claude")
            && info.agent_program == Some(protocol::AgentProgram::Claude)
            && info.resume.as_ref() == Some(&resume)
    });
    assert_eq!(listed_resume(&host, &id), Some(resume));
    client.input(&id, "q");
    assert_idle_shell(&mut client, &id);
}

#[cfg(target_os = "macos")]
fn startup_script_host(inner_startup: &str) -> TestHost {
    startup_script_host_with_wrapper(inner_startup, "script -q /dev/null /bin/zsh -l")
}

#[cfg(target_os = "macos")]
fn startup_script_host_with_wrapper(inner_startup: &str, wrapper: &str) -> TestHost {
    let rc = format!(
        "{ZSHRC}if [[ -z $WRAPPED ]]; then export WRAPPED=1; exec {wrapper}; fi\n{inner_startup}"
    );
    TestHost::start_with(Some(""), &[(".zshrc", &rc)])
}

#[test]
#[cfg(target_os = "macos")]
fn startup_program_remains_busy_but_is_not_saved_as_a_resume_line() {
    let host = TestHost::start_with(
        Some(""),
        &[(
            ".zshrc",
            "print startup-program; exec -a 'zsh (startup-program)' /bin/sleep 300\n",
        )],
    );
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.wait_info(&id, "the startup program", |info| info.process.is_some());
    assert_eq!(quit_programs(&mut client).len(), 1);
    assert_eq!(listed_resume(&host, &id), None);
    client.send(ClientMessage::Kill {
        session: id.clone(),
    });
    client.wait_for("the startup program to exit", |message| {
        matches!(message, HostMessage::SessionRemoved(removed) if *removed == id).then_some(())
    });
}

#[test]
#[cfg(target_os = "macos")]
fn startup_exec_of_bash_is_idle_at_its_prompt() {
    let host = TestHost::start_with(Some(""), &[(".zshrc", "export PS1='$ '; exec /bin/bash\n")]);
    let (mut client, _) = host.connect();
    let project = host.folder("project");
    let id = client.create(&project);
    client.attach(&id);
    assert!(quit_programs(&mut client).is_empty());
    client.wait_info(&id, "idle bash", |info| info.process.is_none());
    assert_eq!(listed_resume(&host, &id), None);
    client.input(&id, "/bin/sleep 300\r");
    let resume = Resume {
        line: "/bin/sleep 300".into(),
        submit: false,
        cwd: project,
        program_name: None,
    };
    client.wait_info(&id, "bash foreground job", |info| {
        info.process.as_deref() == Some("sleep") && info.resume.as_ref() == Some(&resume)
    });
    client.input(&id, "\x03");
    assert_idle_shell(&mut client, &id);
    client.send(ClientMessage::Close {
        sessions: vec![id.clone()],
    });
    client.wait_for("bash to close", |message| {
        matches!(message, HostMessage::SessionRemoved(removed) if *removed == id).then_some(())
    });
}

#[test]
#[cfg(target_os = "macos")]
fn exec_after_shell_integration_restores_the_typed_command() {
    let mut host = TestHost::start_with(Some(""), &[(".zshrc", ZSHRC)]);
    let (mut client, _) = host.connect();
    let project = host.folder("project");
    let id = client.create(&project);
    client.attach(&id);
    client.input(&id, "exec sleep 300\r");
    client.wait_info(&id, "exec command in the foreground", |info| {
        info.process.as_deref() == Some("sleep")
    });
    client.send(ClientMessage::Shutdown {
        only_if_empty: false,
    });
    let info = client.wait_for("the final exec command", |message| match message {
        HostMessage::FinalSessionInfo(info) if info.id == id => Some(info.clone()),
        _ => None,
    });
    let resume = info.resume.as_ref().unwrap();
    assert_eq!(resume.line, "exec sleep 300");
    assert!(!resume.submit);
    assert_eq!(resume.cwd, project);
    client.wait_for("shutdown completed", |message| {
        matches!(message, HostMessage::ShutdownComplete).then_some(())
    });
    assert!(host.wait_exit().success());
}

#[test]
fn replacing_zsh_clears_its_command_report_and_restores_from_foreground_arguments() {
    let host = TestHost::start_with(Some(""), &[(".zshrc", ZSHRC)]);
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);
    client.input(&id, "exec zsh -f\r");
    client.wait_screen(&id, "the replacement zsh prompt", |screen| {
        screen.has_line("$ exec zsh -f")
            && screen
                .lines
                .iter()
                .any(|line| line == "$" || line.ends_with('%'))
    });
    client.wait_info(&id, "the replacement zsh at its prompt", |info| {
        info.process.is_none() && info.resume.is_none()
    });
    client.input(&id, "sleep 30\r");
    client.wait_info(&id, "the replacement shell's command", |info| {
        info.process.as_deref() == Some("sleep")
    });
    assert_eq!(
        listed_resume(&host, &id),
        Some(Resume {
            line: "sleep 30".into(),
            submit: false,
            cwd: project,
            program_name: None,
        }),
    );
}

#[test]
fn zsh_places_a_multiline_restore_without_a_paste_binding_or_automatic_submission() {
    let rc = format!("{ZSHRC}bindkey -r $'\\e[200~'\n");
    let host = TestHost::start_with(Some(""), &[(".zshrc", &rc)]);
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let resume = Resume {
        line: "touch first-file\ntouch second-file".into(),
        submit: true,
        cwd: project.clone(),
        program_name: None,
    };
    let id = client.create_with(&project, Some(resume.clone())).id;
    client.attach(&id);
    client.wait_screen(
        &id,
        "the notice and both lines in the input buffer",
        |screen| {
            screen.lines.windows(2).any(|rows| {
                rows == [
                    "Restored from the last session: touch first-file",
                    "touch second-file",
                ]
            }) && screen
                .lines
                .windows(2)
                .any(|rows| rows == ["$ touch first-file", "touch second-file"])
        },
    );
    assert!(!project.join("first-file").exists());
    assert!(!project.join("second-file").exists());
    assert_eq!(listed_resume(&host, &id), Some(resume));
    client.input(&id, "\r");
    client.wait_screen(
        &id,
        "the prompt after submitting the restored lines",
        |screen| screen.has_line("$"),
    );
    assert!(project.join("first-file").exists());
    assert!(project.join("second-file").exists());
    client.wait_info(&id, "the record after submitting the restore", |info| {
        info.resume.is_none()
    });

    client.input(&id, "/usr/bin/env > child-env; echo env-checked\r");
    client.wait_screen(&id, "the saved child environment", |screen| {
        screen.has_line("env-checked")
    });
    let env = fs::read_to_string(project.join("child-env")).unwrap();
    assert!(
        !env.lines()
            .any(|line| line.starts_with("FIEF_ZSH_RESTORE_LINE=")),
        "{env}"
    );
}

#[test]
fn zsh_places_a_multiline_restore_after_vared_in_the_first_precmd() {
    let rc = format!(
        "{ZSHRC}function user_precmd {{
    if [[ ! -v name_prompt_shown ]]; then
        name_prompt_shown=1
        vared -p 'name: ' -c answer
        print -r -- \"answer: $answer\"
    fi
}}
precmd_functions+=(user_precmd)\n"
    );
    let host = TestHost::start_with(Some(""), &[(".zshrc", &rc)]);
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let resume = Resume {
        line: "touch first-file\ntouch second-file".into(),
        submit: true,
        cwd: project.clone(),
        program_name: None,
    };
    let id = client.create_with(&project, Some(resume)).id;
    client.send(ClientMessage::Attach {
        session: id.clone(),
        size: SIZE,
        request: 0,
    });
    client.wait_screen(&id, "the empty vared field", |screen| {
        screen.has_line("name:")
    });
    client.input(&id, "person\r");
    client.wait_screen(&id, "the answer and restored command prompt", |screen| {
        screen.has_line("answer: person")
            && screen
                .lines
                .windows(2)
                .any(|rows| rows == ["$ touch first-file", "touch second-file"])
    });
    assert!(!project.join("first-file").exists());
    assert!(!project.join("second-file").exists());
}

#[test]
fn zsh_multiline_restore_yields_to_input_before_the_first_prompt() {
    let rc = format!("{ZSHRC}/bin/sleep 1\n");
    let host = TestHost::start_with(Some(""), &[(".zshrc", &rc)]);
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let resume = Resume {
        line: "touch first-file\ntouch second-file".into(),
        submit: true,
        cwd: project.clone(),
        program_name: None,
    };
    let id = client.create_with(&project, Some(resume)).id;
    client.input(&id, "echo typed-ahead-$((1+1))\r");
    client.attach(&id);
    client.wait_screen(
        &id,
        "the typed-ahead command and an empty prompt",
        |screen| screen.has_line("typed-ahead-2") && screen.has_line("$"),
    );
    assert!(!project.join("first-file").exists());
    assert!(!project.join("second-file").exists());
}

#[test]
fn a_multiline_restore_stays_out_of_zsh_input_without_the_line_editor() {
    let rc = format!("{ZSHRC}unsetopt zle\n");
    let host = TestHost::start_with(Some(""), &[(".zshrc", &rc)]);
    assert_multiline_restore_is_notice_only(&host);
}

#[test]
fn a_multiline_restore_stays_out_of_sh_input() {
    let host = TestHost::start();
    assert_multiline_restore_is_notice_only(&host);
}

fn assert_multiline_restore_is_notice_only(host: &TestHost) {
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let resume = Resume {
        line: "touch first-file\ntouch second-file".into(),
        submit: false,
        cwd: project.clone(),
        program_name: None,
    };
    let id = client.create_with(&project, Some(resume.clone())).id;
    client.attach(&id);
    client.wait_screen(&id, "the restore notice and an empty prompt", |screen| {
        screen.lines.windows(2).any(|rows| {
            rows == [
                "Restored from the last session: touch first-file",
                "touch second-file",
            ]
        }) && screen.has_line("$")
    });
    assert!(!project.join("first-file").exists());
    assert!(!project.join("second-file").exists());
    assert_eq!(listed_resume(host, &id), Some(resume));
    client.input(&id, "echo user-command-$((1+1))\r");
    client.wait_screen(&id, "the command entered by the user", |screen| {
        screen.has_line("user-command-2")
    });
    assert!(!project.join("first-file").exists());
    assert!(!project.join("second-file").exists());
    client.wait_info(&id, "the record after a submitted command", |info| {
        info.resume.is_none()
    });
}

#[test]
fn zsh_keeps_the_running_command_while_vared_edits_a_variable() {
    let host = TestHost::start_with(Some(""), &[(".zshrc", ZSHRC)]);
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);
    let line = "vared -p 'name: ' -c answer; sleep 30";
    let resume = Resume {
        line: line.into(),
        submit: false,
        cwd: project,
        program_name: Some("sleep".into()),
    };
    client.input(&id, &format!("{line}\r"));
    client.wait_screen(&id, "the vared prompt", |screen| screen.has_line("name:"));
    thread::sleep(Duration::from_millis(650));
    assert_eq!(listed_resume(&host, &id).as_ref(), Some(&resume));

    client.input(&id, "person\r");
    client.wait_info(&id, "the sleep after vared", |info| {
        info.process.as_deref() == Some("sleep")
    });
    assert_eq!(listed_resume(&host, &id), Some(resume));
}

#[test]
fn zsh_does_not_restore_commands_over_the_limit_or_with_control_characters() {
    let host = TestHost::start_with(Some(""), &[(".zshrc", ZSHRC)]);
    let project = host.folder("project");
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);

    for line in [
        format!("sleep 30 # {}", "x".repeat(16 * 1024)),
        "sleep 30 # \u{0085}".into(),
    ] {
        client.input(&id, &format!("\x1b[200~{line}\x1b[201~\r"));
        client.wait_info(&id, "the program with an unrecorded command line", |info| {
            info.process.as_deref() == Some("sleep")
        });
        assert_eq!(listed_resume(&host, &id), None);
        client.input(&id, "\x03");
        client.wait_info(&id, "the program's exit", |info| info.process.is_none());
    }
}

#[cfg(target_os = "macos")]
#[test]
fn zsh_restores_a_claude_conversation_when_the_command_exceeds_the_report_limit() {
    let (host, mut client, id, project) = start_claude_with_long_zsh_command("");
    let resume = Resume {
        line: format!(
            "CLAUDE_CONFIG_DIR='{}' claude agent_process --exact --ignored --nocapture --quiet --resume {AGENT_CONVERSATION}",
            host.dir.join("claude config").display()
        ),
        submit: false,
        cwd: project,
        program_name: None,
    };
    client.wait_info(&id, "the saved Claude conversation", |info| {
        info.process.as_deref() == Some("claude")
            && info.agent_program == Some(protocol::AgentProgram::Claude)
            && info.resume.as_ref() == Some(&resume)
    });
    assert_eq!(listed_resume(&host, &id), Some(resume));
    client.input(&id, "q");
    assert_idle_shell(&mut client, &id);
}

#[cfg(target_os = "macos")]
#[test]
fn zsh_restores_only_the_folder_for_a_history_excluded_claude_conversation() {
    let (mut host, mut client, id, project) = start_claude_with_long_zsh_command(" ");
    assert_folder_only_at_shutdown(&mut host, &mut client, &id, &project);
}

#[cfg(target_os = "macos")]
fn claude_fixture(host: &TestHost) -> PathBuf {
    let transcript = format!("claude config/projects/-agents/{AGENT_CONVERSATION}.jsonl");
    write_startup_files(&host.dir, &[(&transcript, "{\"type\":\"user\"}\n")]);
    let bin = host.folder("bin");
    symlink(std::env::current_exe().unwrap(), bin.join("claude")).unwrap();
    host.folder("agents")
}

#[cfg(target_os = "macos")]
fn start_claude_with_long_zsh_command(prefix: &str) -> (TestHost, Client, SessionId, PathBuf) {
    let rc = format!("{ZSHRC}setopt HIST_IGNORE_SPACE\n");
    let host = TestHost::start_with(Some(""), &[(".zshrc", &rc)]);
    let project = claude_fixture(&host);
    let (mut client, _) = host.connect();
    let id = client.create(&project);
    client.attach(&id);
    client.wait_screen(&id, "the shell prompt", Screen::has_prompt);
    client.input(
        &id,
        &format!(
            "\x1b[200~{prefix}PATH=\"$HOME/bin:$PATH\" {AGENT_ENV}=1 CLAUDE_CONFIG_DIR=\"$HOME/claude config\" claude agent_process --exact --ignored --nocapture --quiet # {}\x1b[201~\r",
            "x".repeat(16 * 1024)
        ),
    );
    client.wait_screen(&id, "the running Claude fixture", |screen| {
        screen.has_line("agent ready")
    });
    (host, client, id, project)
}

#[test]
fn an_ended_shell_removes_its_session_unless_it_failed_before_any_input() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let folder = fs::canonicalize(host.folder("exit")).unwrap();
    for line in ["exit\r", "/bin/sleep 1; exit 3\r"] {
        let id = client.create(&folder);
        client.input(&id, line);
        client.wait_for("SessionRemoved after the shell ended", |message| {
            matches!(message, HostMessage::SessionRemoved(removed) if *removed == id).then_some(())
        });
    }

    fs::write(host.dir.join(STARTUP_FILE), "/bin/sleep 0.5; exit 3\n").unwrap();
    let pending = Resume {
        line: "claude --continue".into(),
        submit: true,
        cwd: folder.clone(),
        program_name: None,
    };
    let id = client.create_with(&folder, Some(pending.clone())).id;
    client.wait_info(
        &id,
        "the exit of a shell that failed before any input",
        |info| info.exit.is_some(),
    );
    let exited = client.infos[&id].clone();
    assert_eq!(exited.exit, Some(protocol::ExitInfo::Code(3)));
    assert_eq!(exited.cwd.as_deref(), Some(folder.as_path()));
    assert_eq!(exited.process, None);
    assert_eq!(exited.resume, Some(pending));

    let (mut other, sessions) = host.connect();
    assert_eq!(
        sessions
            .iter()
            .find(|info| info.id == id)
            .and_then(|info| info.exit.clone()),
        Some(protocol::ExitInfo::Code(3))
    );
    other.send(ClientMessage::Attach {
        session: id.clone(),
        size: SIZE,
        request: 0,
    });
    assert!(
        other
            .wait_for("final screen", |message| session_frame(message, &id))
            .full
    );

    client.send(ClientMessage::Close {
        sessions: vec![id.clone()],
    });
    other.wait_for("SessionRemoved", |message| {
        matches!(message, HostMessage::SessionRemoved(removed) if *removed == id).then_some(())
    });
    let (_third, sessions) = host.connect();
    assert!(sessions.is_empty());
}

#[test]
fn scroll_position_is_shared_and_input_returns_to_the_bottom() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("scroll"));
    client.attach(&id);
    client.input(&id, "seq 1 60\r");
    client.wait_screen(&id, "seq output", |screen| {
        screen.has_line("60")
            && screen
                .lines
                .last()
                .is_some_and(|line| line.starts_with('$'))
    });
    client.drain();

    client.send(ClientMessage::Scroll {
        session: id.clone(),
        scroll: protocol::ScrollRequest::Lines(5),
    });
    let scrolled = client.wait_for("scrolled frame", |message| session_frame(message, &id));
    assert!(scrolled.full);
    assert_eq!(scrolled.display_offset, 5);
    assert!(scrolled.history_size >= 5);

    let (mut viewer, _) = host.connect();
    viewer.send(ClientMessage::Attach {
        session: id.clone(),
        size: SIZE,
        request: 0,
    });
    assert_eq!(
        viewer
            .wait_for("viewer frame", |message| session_frame(message, &id))
            .display_offset,
        5
    );

    client.input(&id, "x");
    let bottom = client.wait_for("frame at the bottom", |message| {
        session_frame(message, &id).filter(|frame| frame.display_offset == 0)
    });
    assert!(bottom.full);
    client.wait_screen(&id, "typed character", |screen| {
        screen.lines.iter().any(|line| line == "$ x")
    });
}

#[test]
fn focus_reports_reach_the_program_without_moving_the_scroll_position() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("focus"));
    client.attach(&id);
    client.input(&id, "seq 1 60; printf '\\033[?1004h'; cat -v\r");
    client.wait_info(&id, "cat reading input", |info| {
        info.process.as_deref() == Some("cat")
    });
    client.send(ClientMessage::Scroll {
        session: id.clone(),
        scroll: protocol::ScrollRequest::Lines(5),
    });
    client.wait_for("scrolled frame", |message| {
        session_frame(message, &id).filter(|frame| frame.display_offset == 5)
    });

    client.send(ClientMessage::Focus {
        session: id.clone(),
        focused: false,
    });
    let frames: Vec<Frame> = client
        .drain()
        .iter()
        .filter_map(|message| session_frame(message, &id))
        .collect();
    assert!(
        frames.iter().all(|frame| frame.display_offset >= 5),
        "{:?}",
        frames
            .iter()
            .map(|frame| frame.display_offset)
            .collect::<Vec<_>>()
    );
    client.input(&id, "\r");
    client.wait_screen(&id, "the focus-out report read by cat", |screen| {
        screen.has_line("^[[O")
    });
}

#[test]
fn synchronized_update_without_end_is_shown_after_its_timeout() {
    let host = TestHost::start();
    let (mut client, _) = host.connect();
    let id = client.create(&host.folder("sync"));
    client.attach(&id);
    client.input(&id, "printf '\\033[?2026hsync-pending\\n'\r");
    client.wait_screen(
        &id,
        "text from the unfinished synchronized update",
        |screen| screen.has_line("sync-pending"),
    );
}

#[test]
fn handshake_rejects_other_versions_and_requests_for_unknown_sessions_fail() {
    let mut host = TestHost::start();
    let (mut client, _) = host.connect();
    let unknown = SessionId("missing".into());
    client.send(ClientMessage::Attach {
        session: unknown.clone(),
        size: SIZE,
        request: 0,
    });
    let error = client.wait_for("unknown session error", |message| match message {
        HostMessage::Error { session, message } => Some((session.clone(), message.clone())),
        _ => None,
    });
    assert_eq!(error.0, Some(unknown));

    let mut raw = UnixStream::connect(&host.socket).unwrap();
    protocol::write_message(
        &mut raw,
        &ClientMessage::Hello {
            version: PROTOCOL_VERSION + 1,
        },
    )
    .unwrap();
    let mut reader = BufReader::new(raw.try_clone().unwrap());
    let read =
        |reader: &mut BufReader<UnixStream>| protocol::read_message::<_, HostMessage>(reader);
    assert_eq!(
        read(&mut reader).unwrap(),
        HostMessage::Hello {
            version: PROTOCOL_VERSION
        }
    );
    assert!(matches!(
        read(&mut reader).unwrap(),
        HostMessage::Error { session: None, .. }
    ));
    assert!(
        read(&mut reader).is_err(),
        "connection closed after the version error"
    );

    let mut raw = UnixStream::connect(&host.socket).unwrap();
    protocol::write_message(
        &mut raw,
        &ClientMessage::Detach {
            session: SessionId("x".into()),
        },
    )
    .unwrap();
    let mut reader = BufReader::new(raw);
    assert!(matches!(
        read(&mut reader).unwrap(),
        HostMessage::Error { session: None, .. }
    ));
    assert!(
        read(&mut reader).is_err(),
        "connection closed after a first message other than Hello"
    );

    drop(client);
    assert!(host.wait_exit().success());
}

#[test]
fn host_secures_its_files_and_a_second_host_leaves_the_first_running() {
    let host = TestHost::start();
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let state = host.socket.parent().unwrap();
    assert_eq!(mode(state), 0o700);
    assert_eq!(mode(&host.socket), 0o600);
    assert!(state.join("host.lock").exists());

    let mut second = start_host_process(&host.socket);
    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        if let Some(status) = second.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "second host did not exit");
        thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success());
    let (_client, sessions) = host.connect();
    assert!(sessions.is_empty());
}
