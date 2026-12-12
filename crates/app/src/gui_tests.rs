use crate::{
    actions::{CloseWindow, Copy, OpenSettings, Paste, RenameTab, ReviewCaches},
    appearance, bootstrap,
    client::{ConnectHost, HostChannel, HostEvent, memory::MemoryHost},
    platform::{AppPlatform, NotificationResponse, Platform},
    preferences::SettingsGlobal,
    root::{Root, RootRegion},
    settings,
    sidebar::sidebar_row_label,
    terminal_view::TerminalPane,
    theme::hsla,
    widgets::{HomeDirectory, home_dir},
    working_spinner::{
        Change, HorizontalGradient, Layer, ShadePaint, SpinnerClock, SpinnerId, SpinnerLayers,
        SpinnerOccluder, Sprite, Surface, WorkingSpinner,
    },
    workspace_saver::SAVE_DELAY,
};
use fief_core::{
    protocol::{
        AgentPlace, AgentProgram, AgentStatus, BlockKind, Cell as TerminalCell, CellSide,
        ClientMessage, Cursor, CursorShape, FindStep, Frame, FrameLine, GitHead, GitInfo, GridSize,
        HostMessage, Hyperlink, LineWrap, MAX_LINK_BYTES, ProgramState, ProgramStatus, QuitProgram,
        RefreshRate, RefreshRates, Resume, RunningProgram, ScrollRequest, SelectAction,
        SelectionKind, SelectionSpan, SessionId, SessionInfo, Style, TerminalMode as Mode,
        ViewPoint, read_host_message, write_frame,
    },
    theme::Appearance,
};
use fief_model::{
    geometry::Size as WorkspaceSize,
    pull_requests::PullRequestKey,
    quit::HOST_SHUTDOWN_TIMEOUT,
    settings::{AccentSetting, Settings},
    stored::{self, Loaded},
    workspace::{
        DIVIDER_THICKNESS, TAB_BAR_PADDING, Workspace,
        focus::PaneFocus,
        persistence::load_startup,
        restore::{Restore, RestoreChange},
        sidebar::{MAX_SIDEBAR_WIDTH, MIN_SIDEBAR_WIDTH},
        split::Axis,
        split::MIN_PANE_WIDTH,
        split::Node,
        tabs::PaneId,
        tabs::TabId,
        tabs::TabState,
    },
};
use gpui::{
    AnyWindowHandle, App, AppContext, AtlasKey, AtlasTextureId, AtlasTile, BorrowAppContext,
    Bounds, ClipboardItem, DevicePixels, Entity, EntityInputHandler, HeadlessAppContext,
    InputEvent, KeyContext, KeyDownEvent, KeyUpEvent, Keystroke, MenuItem, Modifiers,
    ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    NoopTextSystem, OsAction, ParentElement, Pixels, PlatformAtlas, PlatformHeadlessRenderer,
    PlatformInput, Point, Quad, Scene, ScrollDelta, ScrollEvent, ScrollSource, Size, Styled,
    StyledText, Task, TestAppContext, TouchPhase, VisualTestContext, WindowBounds, WindowHandle,
    WindowOptions, WindowVisibility, canvas, div, linear_color_stop, linear_gradient, point,
    prelude::FluentBuilder, px, size,
};
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::Path,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const START: &str = "/gui/start";

#[derive(Debug, PartialEq)]
enum PlatformCall {
    #[cfg(target_os = "macos")]
    Appearance(Option<Appearance>),
    #[cfg(target_os = "macos")]
    DiscardMarkedText,
    #[cfg(target_os = "macos")]
    OpenPath(PathBuf, bool),
    StartWindowMove,
    TitlebarDoubleClick,
    Post(SessionId, String, String),
    Withdraw(SessionId),
    WithdrawAll,
    Badge(usize),
    KeepAwake(bool),
}

#[derive(Default)]
struct RecordingPlatform(
    RefCell<Vec<PlatformCall>>,
    #[cfg(target_os = "macos")] Arc<std::sync::Mutex<Vec<PlatformCall>>>,
    #[cfg(target_os = "macos")] Vec<String>,
);

impl Platform for RecordingPlatform {
    #[cfg(target_os = "macos")]
    fn apply_appearance(&self, value: Option<Appearance>) {
        self.0.borrow_mut().push(PlatformCall::Appearance(value));
    }

    fn system_appearance(&self, _: &gpui::App) -> Appearance {
        Appearance::Dark
    }

    fn start_window_move(&self, _: &gpui::Window) {
        self.0.borrow_mut().push(PlatformCall::StartWindowMove);
    }

    fn titlebar_double_click(&self, _: &gpui::Window) {
        self.0.borrow_mut().push(PlatformCall::TitlebarDoubleClick);
    }

    #[cfg(target_os = "macos")]
    fn fixed_pitch_families(&self) -> Vec<String> {
        self.2.clone()
    }

    #[cfg(target_os = "macos")]
    fn discard_marked_text(&self) {
        self.0.borrow_mut().push(PlatformCall::DiscardMarkedText);
    }

    #[cfg(target_os = "macos")]
    fn path_opener(&self) -> crate::platform::PathOpener {
        let calls = self.1.clone();
        Box::new(move |path, metadata| {
            calls
                .lock()
                .unwrap()
                .push(PlatformCall::OpenPath(path, metadata.is_dir()));
        })
    }

    fn notification_post_delay(&self) -> Option<Duration> {
        None
    }

    fn post_notification(&self, session: &SessionId, title: &str, body: &str) {
        self.0.borrow_mut().push(PlatformCall::Post(
            session.clone(),
            title.into(),
            body.into(),
        ));
    }

    fn post_app_notification(&self, _: &str, _: &str, _: Option<NotificationResponse>) {}

    fn withdraw_notification(&self, session: &SessionId) {
        self.0
            .borrow_mut()
            .push(PlatformCall::Withdraw(session.clone()));
    }

    fn withdraw_all_notifications(&self) {
        self.0.borrow_mut().push(PlatformCall::WithdrawAll);
    }

    fn set_badge_count(&self, count: usize) {
        self.0.borrow_mut().push(PlatformCall::Badge(count));
    }

    fn set_keep_awake(&self, active: bool) {
        self.0.borrow_mut().push(PlatformCall::KeepAwake(active));
    }
}

struct StateDir(PathBuf);

impl StateDir {
    fn new() -> Self {
        let executable = std::env::current_exe().unwrap();
        let path = executable
            .parent()
            .unwrap()
            .join(format!("gui-state-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn load_layout(&self) -> Workspace {
        let startup = load_startup(&self.0, Path::new(START), None);
        assert!(startup.notice.is_none(), "{:?}", startup.notice);
        startup.workspace
    }

    fn store_layout(&self, workspace: &Workspace) {
        stored::save(&self.0.join("workspace.json"), workspace).unwrap();
    }
}

impl Drop for StateDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn assign_saved_sessions(workspace: &mut Workspace, sessions: &[(TabId, &SessionId)]) {
    let mut retained = BTreeMap::new();
    let mut replacements = Vec::new();
    for (_, tab) in workspace.tabs() {
        if let Some((_, id)) = sessions.iter().find(|(tab_id, _)| *tab_id == tab.id()) {
            replacements.push((*id).clone());
        } else {
            let info = session(&tab.session.0);
            retained.insert(info.id.clone(), info);
        }
    }
    assert_eq!(replacements.len(), sessions.len());
    let mut replacements = replacements.into_iter();
    workspace.reconcile_sessions(&retained, || replacements.next().expect("fixture session"));
    assert!(replacements.next().is_none());
}

fn open_main_window(
    cx: &mut TestAppContext,
    state: &StateDir,
    saving: bool,
    connect_host: ConnectHost,
) -> WindowHandle<Root> {
    let (_responses, receiver) = async_channel::unbounded();
    open_main_window_with_responses(cx, state, saving, connect_host, receiver)
}

fn open_main_window_with_responses(
    cx: &mut TestAppContext,
    state: &StateDir,
    saving: bool,
    connect_host: ConnectHost,
    responses: async_channel::Receiver<NotificationResponse>,
) -> WindowHandle<Root> {
    let opened = cx.update(|cx| request_main_window(cx, state, saving, connect_host, responses));
    let handle = cx.foreground_executor().block_test(opened).unwrap();
    cx.update(|cx| bootstrap::bind_quit(handle, cx));
    handle
}

fn open_headless_main_window(
    cx: &mut HeadlessAppContext,
    state: &StateDir,
    connect_host: ConnectHost,
) -> WindowHandle<Root> {
    let (_responses, receiver) = async_channel::unbounded();
    let opened = cx.update(|cx| request_main_window(cx, state, false, connect_host, receiver));
    let handle = cx.foreground_executor().block_test(opened).unwrap();
    cx.update(|cx| bootstrap::bind_quit(handle, cx));
    handle
}

fn request_main_window(
    cx: &mut App,
    state: &StateDir,
    saving: bool,
    connect_host: ConnectHost,
    responses: async_channel::Receiver<NotificationResponse>,
) -> Task<gpui::Result<WindowHandle<Root>>> {
    cx.set_global(AppPlatform(Rc::new(RecordingPlatform::default())));
    cx.set_global(HomeDirectory(START.into()));
    let settings_path = state.0.join("settings.json");
    let (settings, notice) = settings::load(settings_path, home_dir(cx), cx);
    let mut startup = load_startup(&state.0, &settings.0.start_folder, notice);
    assert!(startup.notice.is_none(), "{:?}", startup.notice);
    startup.saving &= saving;
    cx.set_global(settings);
    appearance::apply(cx);
    bootstrap::bind_keys(cx);
    cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: Point::default(),
                size: size(px(1200.), px(720.)),
            })),
            ..Default::default()
        },
        move |window, cx| bootstrap::main_view(startup, responses, connect_host, window, cx),
    )
}

fn open_settings_window(cx: &mut TestAppContext) -> AnyWindowHandle {
    let windows = cx.windows();
    cx.update(settings::open);
    cx.run_until_parked();
    cx.windows()
        .into_iter()
        .find(|window| !windows.contains(window))
        .expect("the settings window should open")
}

struct Gui {
    window: VisualTestContext,
    host: MemoryHost,
    state: StateDir,
}

impl Gui {
    fn open(cx: &mut TestAppContext, state: StateDir, saving: bool) -> Self {
        let (connect_host, host) = MemoryHost::pair();
        Self::open_with_host(cx, state, saving, connect_host, host)
    }

    fn open_with_host(
        cx: &mut TestAppContext,
        state: StateDir,
        saving: bool,
        connect_host: ConnectHost,
        host: MemoryHost,
    ) -> Self {
        let handle = open_main_window(cx, &state, saving, connect_host);
        let mut gui = Self {
            window: VisualTestContext::from_window(handle.into(), cx),
            host,
            state,
        };
        gui.refresh();
        gui
    }

    fn with_tabs(cx: &mut TestAppContext, sessions: &[SessionInfo]) -> Self {
        let state = StateDir::new();
        let mut workspace = state.load_layout();
        let pane = PaneId(1);
        for session in &sessions[1..] {
            workspace.add_tab(Some(pane), session.id.clone(), None, TabState::Live);
        }
        workspace.activate_tab(pane, TabId(1));
        assign_saved_sessions(&mut workspace, &[(TabId(1), &sessions[0].id)]);
        state.store_layout(&workspace);
        let mut gui = Self::open(cx, state, false);
        gui.feed(HostMessage::Sessions(sessions.to_vec()));
        gui
    }

    fn with_split(cx: &mut TestAppContext, first: &SessionInfo, second: &SessionInfo) -> Self {
        let state = StateDir::new();
        let mut workspace = state.load_layout();
        workspace
            .split(PaneId(1), Axis::Horizontal, START.into())
            .unwrap();
        PaneFocus::default().record(&mut workspace, PaneId(1));
        assign_saved_sessions(
            &mut workspace,
            &[(TabId(1), &first.id), (TabId(2), &second.id)],
        );
        state.store_layout(&workspace);
        let mut gui = Self::open(cx, state, false);
        gui.feed(HostMessage::Sessions(vec![first.clone(), second.clone()]));
        gui
    }

    fn refresh(&mut self) {
        self.window.run_until_parked();
        self.window.update(|window, cx| {
            window.simulate_next_frame(cx);
        });
        self.window.run_until_parked();
    }

    fn feed(&mut self, message: HostMessage) {
        self.host.send(message);
        self.refresh();
    }

    fn requests(&self) -> Vec<ClientMessage> {
        self.host.drain()
    }

    fn attachment(&self, session: &SessionId) -> GridSize {
        self.attachment_request(session).0
    }

    fn attachment_request(&self, session: &SessionId) -> (GridSize, u64) {
        let requests = self.requests();
        requests
            .iter()
            .find_map(|request| match request {
                ClientMessage::Attach {
                    session: attached,
                    size,
                    request,
                } if attached == session => Some((*size, *request)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no Attach for {session} in {requests:?}"))
    }

    fn terminal_requests(&self) -> Vec<ClientMessage> {
        self.requests()
            .into_iter()
            .filter(|request| {
                matches!(
                    request,
                    ClientMessage::Input { .. }
                        | ClientMessage::Select { .. }
                        | ClientMessage::CopySelection { .. }
                        | ClientMessage::Scroll { .. }
                )
            })
            .collect()
    }

    fn bounds(&mut self, selector: &'static str) -> Bounds<Pixels> {
        let bounds = self
            .window
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("element {selector} is missing from the rendered frame"));
        assert!(
            bounds.size.width > px(0.) && bounds.size.height > px(0.),
            "{selector}: {bounds:?}"
        );
        bounds
    }

    fn cell(&mut self, col: u16, row: u16, grid: GridSize) -> Point<Pixels> {
        self.bounds("pane-body-1").origin
            + point(
                px(6. + f32::from(grid.cell_width) * (f32::from(col) + 0.25)),
                px(4. + f32::from(grid.cell_height) * (f32::from(row) + 0.25)),
            )
    }

    fn click(&mut self, selector: &'static str) {
        let position = self.bounds(selector).center();
        self.click_at(position);
    }

    fn click_at(&mut self, position: Point<Pixels>) {
        self.window
            .simulate_mouse_move(position, None, Modifiers::none());
        self.window.simulate_click(position, Modifiers::none());
        self.refresh();
    }

    fn secondary_click(&mut self, position: Point<Pixels>) {
        self.window
            .simulate_mouse_down(position, MouseButton::Right, Modifiers::none());
        self.refresh();
        self.window
            .simulate_mouse_up(position, MouseButton::Right, Modifiers::none());
        self.refresh();
    }

    fn drag(&mut self, from: Point<Pixels>, to: Point<Pixels>) {
        let modifiers = Modifiers::none();
        self.window.simulate_mouse_move(from, None, modifiers);
        self.window
            .simulate_mouse_down(from, MouseButton::Left, modifiers);
        self.window
            .simulate_mouse_move(from + point(px(8.), px(0.)), MouseButton::Left, modifiers);
        self.refresh();
        self.window
            .simulate_mouse_move(to, MouseButton::Left, modifiers);
        self.refresh();
        self.window
            .simulate_mouse_up(to, MouseButton::Left, modifiers);
        self.refresh();
    }

    fn wheel_over(&mut self, selector: &'static str, delta: ScrollDelta) {
        let position = self.bounds(selector).center();
        self.window.simulate_event(ScrollEvent {
            position,
            delta,
            modifiers: Modifiers::none(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::Pointer,
        });
        self.refresh();
    }

    fn assert_tab_revealed(&mut self, strip: &'static str, tab: &'static str) {
        let strip = self.bounds(strip);
        let bounds = self.bounds(tab);
        assert_eq!(strip.intersect(&bounds), bounds, "{tab}: {strip:?}");
    }

    fn frame(&mut self, session: &SessionId, grid: GridSize, mode: Mode, selection: bool) {
        self.frame_with_text(session, grid, mode, selection, None, &[]);
    }

    fn frame_with_text(
        &mut self,
        session: &SessionId,
        grid: GridSize,
        mode: Mode,
        selection: bool,
        cwd: Option<PathBuf>,
        lines: &[(&str, &[Hyperlink])],
    ) {
        self.feed_frame(Self::terminal_frame(
            session, grid, mode, selection, cwd, lines,
        ));
    }

    fn feed_frame(&mut self, frame: Frame) {
        self.host.send_frame(frame);
        self.refresh();
    }

    fn terminal_frame(
        session: &SessionId,
        grid: GridSize,
        mode: Mode,
        selection: bool,
        cwd: Option<PathBuf>,
        lines: &[(&str, &[Hyperlink])],
    ) -> Frame {
        let theme = Appearance::Dark.theme();
        Frame {
            session: session.clone(),
            cols: grid.cols,
            rows: grid.rows,
            display_offset: 0,
            history_size: 20,
            first_row_continues: false,
            cwd_change_line: 0,
            cwd,
            cursor: None,
            mode,
            background: theme.terminal_background,
            foreground: theme.terminal_foreground,
            cursor_color: theme.cursor,
            selection: selection.then_some(SelectionSpan {
                start: (0, 0),
                end: (0, 3),
            }),
            has_selection: selection,
            full: true,
            more_parts: false,
            styles: vec![Style {
                fg: theme.terminal_foreground,
                bg: None,
                flags: 0,
                underline_color: None,
            }],
            lines: lines
                .iter()
                .enumerate()
                .map(|(row, (text, links))| FrameLine {
                    row: row as u16,
                    wrap: LineWrap::None,
                    cells: text
                        .chars()
                        .map(|ch| TerminalCell { ch, style: 0 })
                        .collect(),
                    zerowidth: vec![],
                    links: links.to_vec(),
                })
                .collect(),
        }
    }

    fn advance_clock(&mut self, duration: Duration) {
        self.window.executor().advance_clock(duration);
        self.refresh();
    }
}

fn session(id: &str) -> SessionInfo {
    SessionInfo {
        id: SessionId(id.into()),
        cwd: Some(format!("/gui/{id}").into()),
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
    }
}

fn repository_session(id: &str) -> SessionInfo {
    let mut info = session(id);
    let root = Path::new("/gui").join(id);
    info.git = Some(GitInfo {
        repository: root.join(".git"),
        root,
        repo: id.into(),
        worktree: None,
        head: GitHead::Branch("main".into()),
    });
    info
}

fn input(session: &SessionId, bytes: &[u8]) -> ClientMessage {
    ClientMessage::Input {
        session: session.clone(),
        bytes: bytes.to_vec(),
    }
}

fn select(session: &SessionId, action: SelectAction) -> ClientMessage {
    ClientMessage::Select {
        session: session.clone(),
        action,
    }
}

fn copy_selection(session: &SessionId) -> ClientMessage {
    ClientMessage::CopySelection {
        session: session.clone(),
        allow_program_input: true,
    }
}

fn mouse_capture() -> Mode {
    Mode::MOUSE_REPORT_CLICK | Mode::MOUSE_DRAG | Mode::SGR_MOUSE
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn command_click_opens_plain_urls_and_existing_paths_from_the_current_session_directory(
    cx: &mut TestAppContext,
) {
    let mut info = session("paths");
    let mut gui = Gui::with_tabs(cx, &[info.clone()]);
    let grid = gui.attachment(&info.id);
    let platform = Rc::new(RecordingPlatform::default());
    cx.update(|cx| cx.set_global(AppPlatform(platform.clone())));
    let src = gui.state.0.join("src");
    fs::create_dir(&src).unwrap();
    let file = src.join("main.rs");
    let uri_file = src.join("my file.rs");
    fs::write(gui.state.0.join("file.rs"), "").unwrap();
    let report = gui.state.0.join("report");
    fs::write(&report, "").unwrap();
    let link = Hyperlink {
        start_col: 0,
        end_col: 11,
        uri: format!(
            "file://localhost{}/src/my%20file.rs#L42",
            gui.state.0.display()
        ),
    };
    info.cwd = Some(gui.state.0.clone());
    gui.feed(HostMessage::SessionChanged(Box::new(info.clone())));
    gui.frame_with_text(
        &info.id,
        grid,
        mouse_capture(),
        false,
        info.cwd.clone(),
        &[
            ("Read(src/main.rs:42:7)", &[]),
            ("./src", &[]),
            ("https://example.com/src/main.rs", &[]),
            ("src/main.rs", &[link]),
            ("report.", &[]),
            ("'src/my file.rs'", &[]),
            ("src/main.rs:42:7", &[]),
        ],
    );
    info.cwd = Some(src.clone());
    gui.feed(HostMessage::SessionChanged(Box::new(info.clone())));
    let command = Modifiers {
        platform: true,
        ..Modifiers::none()
    };
    let file_cell = gui.cell(7, 0, grid);
    let directory_cell = gui.cell(2, 1, grid);
    let url_cell = gui.cell(18, 2, grid);
    let uri_cell = gui.cell(4, 3, grid);
    let punctuated_cell = gui.cell(2, 4, grid);
    let quoted_cell = gui.cell(5, 5, grid);
    let plain_file_cell = gui.cell(4, 6, grid);
    let padding_x = gui.bounds("pane-body-1").left() + px(2.0);
    for y in [url_cell.y, punctuated_cell.y] {
        gui.window.simulate_click(point(padding_x, y), command);
        gui.refresh();
    }
    assert!(platform.1.lock().unwrap().is_empty());
    assert_eq!(cx.opened_url(), None);
    gui.window.simulate_click(file_cell, command);
    gui.refresh();
    assert!(platform.1.lock().unwrap().is_empty());

    fs::write(&file, "").unwrap();
    gui.window.simulate_click(file_cell, command);
    gui.refresh();
    assert!(platform.1.lock().unwrap().is_empty());
    gui.window.simulate_click(quoted_cell, command);
    gui.refresh();
    assert!(platform.1.lock().unwrap().is_empty());

    fs::write(&uri_file, "").unwrap();
    let whole_token = gui.state.0.join("Read(src/main.rs:42:7)");
    fs::create_dir(whole_token.parent().unwrap()).unwrap();
    fs::write(&whole_token, "").unwrap();
    gui.window.simulate_click(file_cell, command);
    gui.refresh();
    gui.window.simulate_click(directory_cell, command);
    gui.refresh();
    gui.window.simulate_click(uri_cell, command);
    gui.refresh();
    gui.window.simulate_click(punctuated_cell, command);
    gui.refresh();
    gui.window.simulate_click(url_cell, command);
    gui.refresh();
    gui.window.simulate_click(quoted_cell, command);
    gui.refresh();
    gui.window.simulate_click(plain_file_cell, command);
    gui.refresh();
    assert_eq!(
        *platform.1.lock().unwrap(),
        [
            PlatformCall::OpenPath(whole_token, false),
            PlatformCall::OpenPath(src, true),
            PlatformCall::OpenPath(uri_file.clone(), false),
            PlatformCall::OpenPath(report, false),
            PlatformCall::OpenPath(uri_file, false),
            PlatformCall::OpenPath(file, false),
        ],
    );
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://example.com/src/main.rs")
    );
    assert!(gui.terminal_requests().is_empty());
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn command_click_opens_an_unquoted_path_with_spaces_only_when_unique(cx: &mut TestAppContext) {
    let info = session("spaced-paths");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    let platform = Rc::new(RecordingPlatform::default());
    cx.update(|cx| cx.set_global(AppPlatform(platform.clone())));
    let report = gui.state.0.join("My Report.pdf");
    fs::write(&report, "").unwrap();
    gui.frame_with_text(
        &info.id,
        grid,
        mouse_capture(),
        false,
        Some(gui.state.0.clone()),
        &[("My Report.pdf", &[])],
    );
    let command = Modifiers {
        platform: true,
        ..Modifiers::none()
    };
    let position = gui.cell(5, 0, grid);
    gui.window.simulate_click(position, command);
    gui.refresh();
    assert_eq!(
        *platform.1.lock().unwrap(),
        [PlatformCall::OpenPath(report.clone(), false)]
    );

    fs::write(gui.state.0.join("Report.pdf"), "").unwrap();
    gui.window.simulate_click(position, command);
    gui.refresh();
    assert_eq!(
        *platform.1.lock().unwrap(),
        [PlatformCall::OpenPath(report, false)]
    );
    assert!(gui.terminal_requests().is_empty());
}

#[gpui::test]
fn terminal_link_hover_reacts_to_modifiers_and_frame_changes(cx: &mut TestAppContext) {
    let info = session("link-hover");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    fs::write(gui.state.0.join("notes.txt"), "").unwrap();
    let command = Modifiers {
        platform: true,
        ..Modifiers::none()
    };
    let lines = [("notes.txt", &[][..]), ("https://example.com", &[][..])];
    let cwd = Some(gui.state.0.clone());
    gui.frame_with_text(&info.id, grid, Mode::empty(), false, cwd.clone(), &lines);
    let file = gui.cell(2, 0, grid);
    let url = gui.cell(2, 1, grid);
    for position in [file, url] {
        gui.window
            .simulate_mouse_move(position, None, Modifiers::none());
        gui.refresh();
        assert!(gui.window.debug_bounds("terminal-link-hover").is_some());
    }
    gui.frame_with_text(&info.id, grid, mouse_capture(), false, cwd, &lines);
    assert!(gui.window.debug_bounds("terminal-link-hover").is_none());
    gui.window
        .simulate_mouse_move(file, None, Modifiers::none());
    gui.refresh();
    assert!(gui.window.debug_bounds("terminal-link-hover").is_none());
    for modifiers in [command, Modifiers::none()] {
        gui.window.simulate_event(gpui::ModifiersChangedEvent {
            modifiers,
            ..Default::default()
        });
        gui.refresh();
        assert_eq!(
            gui.window.debug_bounds("terminal-link-hover").is_some(),
            modifiers.platform
        );
    }
}

#[gpui::test]
fn stationary_terminal_url_hover_survives_an_update_to_its_row(cx: &mut TestAppContext) {
    let info = session("url-hover-update");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    let mut frame = Gui::terminal_frame(
        &info.id,
        grid,
        Mode::empty(),
        false,
        None,
        &[("https://example.com progress:1", &[])],
    );
    gui.feed_frame(frame.clone());
    let url = gui.cell(2, 0, grid);
    gui.window.simulate_mouse_move(url, None, Modifiers::none());
    gui.refresh();
    assert!(gui.window.debug_bounds("terminal-link-hover").is_some());

    frame.full = false;
    frame.lines[0].cells["https://example.com progress:".len()].ch = '2';
    gui.feed_frame(frame);
    assert!(gui.window.debug_bounds("terminal-link-hover").is_some());
}

#[gpui::test]
fn command_after_a_terminal_url_row_update_restores_stationary_hover(cx: &mut TestAppContext) {
    let info = session("captured-url-hover-update");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    let mut frame = Gui::terminal_frame(
        &info.id,
        grid,
        mouse_capture(),
        false,
        None,
        &[("https://example.com progress:1", &[])],
    );
    let command = Modifiers {
        platform: true,
        ..Modifiers::none()
    };
    gui.feed_frame(frame.clone());
    let url = gui.cell(2, 0, grid);
    gui.window.simulate_mouse_move(url, None, command);
    gui.refresh();
    assert!(gui.window.debug_bounds("terminal-link-hover").is_some());
    gui.window.simulate_modifiers_change(Modifiers::none());
    gui.refresh();
    assert!(gui.window.debug_bounds("terminal-link-hover").is_none());

    frame.full = false;
    frame.lines[0].cells["https://example.com progress:".len()].ch = '2';
    gui.feed_frame(frame);
    assert!(gui.window.debug_bounds("terminal-link-hover").is_none());
    gui.window.simulate_modifiers_change(command);
    gui.refresh();
    assert!(gui.window.debug_bounds("terminal-link-hover").is_some());
}

#[gpui::test]
fn terminal_path_hover_survives_updates_to_other_rows(cx: &mut TestAppContext) {
    let info = session("link-hover-updates");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    fs::write(gui.state.0.join("notes.txt"), "").unwrap();
    let mut initial = Gui::terminal_frame(
        &info.id,
        grid,
        Mode::empty(),
        false,
        Some(gui.state.0.clone()),
        &[("see notes.txt here", &[]), ("working", &[])],
    );
    gui.feed_frame(initial.clone());
    let hit = gui.cell(6, 0, grid);
    gui.window.simulate_mouse_move(hit, None, Modifiers::none());
    gui.refresh();
    assert!(gui.window.debug_bounds("terminal-link-hover").is_some());

    initial.full = false;
    let mut status = initial.clone();
    status.lines.remove(0);
    status.lines[0].cells[0].ch = 'W';
    gui.feed_frame(status);
    assert!(gui.window.debug_bounds("terminal-link-hover").is_some());

    initial.lines.truncate(1);
    initial.lines[0].cells[4].ch = 'v';
    gui.feed_frame(initial);
    assert!(gui.window.debug_bounds("terminal-link-hover").is_none());
}

#[gpui::test]
fn terminal_link_hover_tracks_the_attached_agent_without_pointer_movement(cx: &mut TestAppContext) {
    let mut info = session("captured-agent-hover");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    let mode = mouse_capture() | Mode::ALT_SCREEN;
    gui.frame_with_text(
        &info.id,
        grid,
        mode,
        false,
        None,
        &[("https://example.com", &[])],
    );
    let hit = gui.cell(2, 0, grid);
    let plain = Modifiers::none();
    gui.window.simulate_mouse_move(hit, None, plain);
    gui.refresh();
    assert!(gui.window.debug_bounds("terminal-link-hover").is_none());
    gui.window.simulate_click(hit, plain);
    gui.refresh();
    assert!(gui.window.debug_bounds("context-menu").is_none());
    assert_eq!(
        gui.terminal_requests(),
        [
            input(&info.id, b"\x1b[<0;3;1M"),
            input(&info.id, b"\x1b[<0;3;1m")
        ]
    );

    let command = Modifiers {
        platform: true,
        ..plain
    };
    gui.window.simulate_modifiers_change(command);
    gui.refresh();
    gui.bounds("terminal-link-hover");
    gui.window.simulate_modifiers_change(plain);
    gui.refresh();
    assert!(gui.window.debug_bounds("terminal-link-hover").is_none());

    for agent in [
        Some(AgentProgram::Codex),
        None,
        Some(AgentProgram::Claude),
        None,
    ] {
        info.agent_program = agent;
        gui.feed(HostMessage::SessionChanged(Box::new(info.clone())));
        assert_eq!(
            gui.window.debug_bounds("terminal-link-hover").is_some(),
            agent.is_some(),
            "stationary hover after the session changed to {agent:?}"
        );
    }
}

#[gpui::test]
fn captured_agent_link_menu_executes_single_item_clicks_and_forwards_other_presses(
    cx: &mut TestAppContext,
) {
    let mut info = session("captured-agent-menu");
    info.agent_program = Some(AgentProgram::Codex);
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    let path = gui.state.0.join("notes.txt");
    fs::write(&path, "").unwrap();
    gui.frame_with_text(
        &info.id,
        grid,
        mouse_capture() | Mode::ALT_SCREEN,
        false,
        Some(gui.state.0.clone()),
        &[("notes.txt", &[])],
    );
    let hit = gui.cell(2, 0, grid);
    let plain = Modifiers::none();
    let button = MouseButton::Left;
    gui.requests();
    gui.window.simulate_mouse_down(hit, button, plain);
    assert_eq!(gui.terminal_requests(), [input(&info.id, b"\x1b[<0;3;1M")]);
    gui.refresh();
    assert!(gui.window.debug_bounds("context-menu").is_none());
    gui.window.simulate_mouse_up(hit, button, plain);
    gui.refresh();
    assert_eq!(
        gui.requests(),
        [
            input(&info.id, b"\x1b[<0;3;1m"),
            ClientMessage::Focus {
                session: info.id.clone(),
                focused: false,
            },
        ]
    );
    let menu = gui.bounds("context-menu");
    assert!((menu.left() - hit.x).abs() <= px(1.));
    assert!(menu.top() >= hit.y + px(f32::from(grid.cell_height) * 0.7));

    let item = gui.bounds("context-menu-Copy Path").center();
    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("unchanged".into())));
    gui.window.simulate_mouse_down(item, button, plain);
    assert_eq!(gui.requests(), [], "menu item press reached the host");
    gui.refresh();
    gui.bounds("context-menu-Copy Path");
    gui.window.simulate_mouse_up(item, button, plain);
    gui.refresh();
    assert_eq!(
        gui.requests(),
        [ClientMessage::Focus {
            session: info.id.clone(),
            focused: true,
        }]
    );
    assert_eq!(
        cx.update(|cx| cx.read_from_clipboard().unwrap().text()),
        Some(path.to_str().unwrap().to_owned())
    );
    assert!(gui.window.debug_bounds("context-menu").is_none());

    gui.window.simulate_click(hit, plain);
    gui.refresh();
    assert!(!gui.bounds("context-menu").contains(&hit));
    gui.terminal_requests();
    for click_count in [1, 2, 3] {
        gui.window.simulate_event(MouseDownEvent {
            button,
            position: hit,
            modifiers: plain,
            click_count,
            first_mouse: false,
        });
        assert_eq!(gui.terminal_requests(), [input(&info.id, b"\x1b[<0;3;1M")]);
        gui.window.simulate_event(MouseUpEvent {
            button,
            position: hit,
            modifiers: plain,
            click_count,
        });
        assert_eq!(gui.terminal_requests(), [input(&info.id, b"\x1b[<0;3;1m")]);
        gui.refresh();
        assert!(gui.window.debug_bounds("context-menu").is_none());
        if click_count == 1 {
            gui.window.simulate_click(hit, plain);
            gui.refresh();
            gui.bounds("context-menu");
            gui.terminal_requests();
        }
    }

    gui.window.simulate_click(hit, plain);
    gui.refresh();
    let item = gui.bounds("context-menu-Copy Path").center();
    assert!(gui.bounds("pane-body-1").contains(&item));
    let origin = gui.bounds("pane-body-1").origin + point(px(6.), px(4.));
    let col = (f32::from(item.x - origin.x) / f32::from(grid.cell_width)) as u16 + 1;
    let row = (f32::from(item.y - origin.y) / f32::from(grid.cell_height)) as u16 + 1;
    gui.terminal_requests();
    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("unchanged".into())));
    gui.window.simulate_event(MouseDownEvent {
        button,
        position: item,
        modifiers: plain,
        click_count: 2,
        first_mouse: false,
    });
    assert_eq!(
        gui.terminal_requests(),
        [input(&info.id, format!("\x1b[<0;{col};{row}M").as_bytes())]
    );
    gui.window.simulate_event(MouseUpEvent {
        button,
        position: item,
        modifiers: plain,
        click_count: 2,
    });
    assert_eq!(
        gui.terminal_requests(),
        [input(&info.id, format!("\x1b[<0;{col};{row}m").as_bytes())]
    );
    gui.refresh();
    assert!(gui.window.debug_bounds("context-menu").is_none());
    assert_eq!(
        cx.update(|cx| cx.read_from_clipboard().unwrap().text()),
        Some("unchanged".into())
    );

    gui.window.simulate_event(MouseDownEvent {
        button,
        position: hit,
        modifiers: plain,
        click_count: 1,
        first_mouse: true,
    });
    gui.window.simulate_mouse_up(hit, button, plain);
    gui.refresh();
    assert!(gui.window.debug_bounds("context-menu").is_none());
    assert!(gui.terminal_requests().is_empty());

    let dragged = gui.cell(4, 0, grid);
    gui.window.simulate_mouse_down(hit, button, plain);
    gui.window.simulate_mouse_move(dragged, button, plain);
    gui.window.simulate_mouse_move(hit, button, plain);
    gui.window.simulate_mouse_up(hit, button, plain);
    gui.refresh();
    assert!(gui.window.debug_bounds("context-menu").is_none());
    assert_eq!(
        gui.terminal_requests(),
        [
            input(&info.id, b"\x1b[<0;3;1M"),
            input(&info.id, b"\x1b[<32;5;1M"),
            input(&info.id, b"\x1b[<32;3;1M"),
            input(&info.id, b"\x1b[<0;3;1m")
        ]
    );
}

#[gpui::test]
fn captured_link_menu_handles_escape_and_restores_terminal_focus(cx: &mut TestAppContext) {
    let mut info = session("captured-link-menu-escape");
    info.agent_program = Some(AgentProgram::Codex);
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    gui.frame_with_text(
        &info.id,
        grid,
        mouse_capture() | Mode::ALT_SCREEN,
        false,
        None,
        &[("https://example.com", &[])],
    );
    let hit = gui.cell(2, 0, grid);
    gui.window.simulate_click(hit, Modifiers::none());
    gui.refresh();
    gui.bounds("context-menu");
    gui.requests();
    gui.window.simulate_keystrokes("escape");
    gui.refresh();
    assert!(gui.window.debug_bounds("context-menu").is_none());
    assert_eq!(
        gui.requests(),
        [ClientMessage::Focus {
            session: info.id.clone(),
            focused: true,
        }]
    );
    gui.window.simulate_keystrokes("enter");
    assert_eq!(gui.terminal_requests(), [input(&info.id, b"\r")]);
}

#[gpui::test]
fn terminal_link_menu_survives_updates_only_when_its_target_is_unchanged(cx: &mut TestAppContext) {
    let info = session("terminal-link-press-update");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    let hit = gui.cell(4, 0, grid);
    let plain = Modifiers::none();
    fs::write(gui.state.0.join("notes.txt"), "").unwrap();
    fs::write(gui.state.0.join("other.txt"), "").unwrap();
    for (original, updated, after_release, opens) in [
        (
            "https://example.com progress:1",
            "https://example.com progress:2",
            false,
            true,
        ),
        (
            "https://example.com progress:1",
            "https://example.net progress:1",
            false,
            false,
        ),
        (
            "https://example.com progress:1",
            " https://example.com progress:1",
            false,
            false,
        ),
        ("notes.txt progress:1", "notes.txt progress:2", false, true),
        ("notes.txt progress:1", "other.txt progress:1", false, false),
        ("notes.txt progress:1", "notes.txt progress:2", true, true),
        ("notes.txt progress:1", "other.txt progress:1", true, false),
    ] {
        let mut frame = Gui::terminal_frame(
            &info.id,
            grid,
            Mode::empty(),
            false,
            Some(gui.state.0.clone()),
            &[(original, &[])],
        );
        gui.feed_frame(frame.clone());
        gui.window
            .simulate_mouse_down(hit, MouseButton::Left, plain);
        frame.full = false;
        frame.lines[0].cells = updated
            .chars()
            .map(|ch| TerminalCell { ch, style: 0 })
            .collect();
        if after_release {
            gui.window.update(|window, cx| {
                window.dispatch_event(
                    MouseUpEvent {
                        button: MouseButton::Left,
                        position: hit,
                        modifiers: plain,
                        click_count: 1,
                    }
                    .to_platform_input(),
                    cx,
                );
                let root = window.root::<Root>().unwrap().unwrap();
                let terminal = root.read(cx).pane_terminal(PaneId(1)).clone();
                terminal.update(cx, |pane, cx| {
                    pane.apply_frame(
                        frame,
                        |_| fief_external::terminal_input::ShellPathSyntax::AnsiC,
                        window,
                        cx,
                    )
                    .unwrap()
                });
            });
        } else {
            gui.feed_frame(frame);
            gui.window.simulate_mouse_up(hit, MouseButton::Left, plain);
        }
        gui.refresh();
        assert_eq!(
            gui.window.debug_bounds("context-menu").is_some(),
            opens,
            "{original} -> {updated}, after release: {after_release}"
        );
        if opens {
            gui.window.simulate_keystrokes("escape");
            gui.refresh();
        }
    }
}

#[gpui::test]
fn terminal_input_and_agent_changes_cancel_an_in_flight_link_menu(cx: &mut TestAppContext) {
    #[derive(Debug, PartialEq, Eq)]
    enum Interruption {
        None,
        Key,
        Paste,
        AgentChange,
        MarkedText,
    }

    let mut info = session("terminal-link-menu-pending");
    info.agent_program = Some(AgentProgram::Codex);
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    fs::write(gui.state.0.join("notes.txt"), "").unwrap();
    gui.frame_with_text(
        &info.id,
        grid,
        mouse_capture() | Mode::ALT_SCREEN,
        false,
        Some(gui.state.0.clone()),
        &[("notes.txt", &[])],
    );
    let hit = gui.cell(2, 0, grid);
    let plain = Modifiers::none();
    for interruption in [
        Interruption::None,
        Interruption::Key,
        Interruption::Paste,
        Interruption::AgentChange,
        Interruption::MarkedText,
    ] {
        gui.window
            .simulate_mouse_down(hit, MouseButton::Left, plain);
        gui.requests();
        gui.window.update(|window, cx| {
            window.dispatch_event(
                MouseUpEvent {
                    button: MouseButton::Left,
                    position: hit,
                    modifiers: plain,
                    click_count: 1,
                }
                .to_platform_input(),
                cx,
            );
            match interruption {
                Interruption::None => {}
                Interruption::Key => {
                    window.dispatch_event(
                        KeyDownEvent {
                            keystroke: Keystroke::parse("enter").unwrap(),
                            is_held: false,
                            prefer_character_input: false,
                        }
                        .to_platform_input(),
                        cx,
                    );
                }
                Interruption::Paste => {
                    cx.write_to_clipboard(ClipboardItem::new_string("paste".into()));
                    window.dispatch_action(Box::new(Paste), cx);
                }
                Interruption::AgentChange | Interruption::MarkedText => {
                    let root = window.root::<Root>().unwrap().unwrap();
                    let terminal = root.read(cx).pane_terminal(PaneId(1)).clone();
                    terminal.update(cx, |pane, cx| {
                        if interruption == Interruption::AgentChange {
                            pane.set_agent_program(None, cx);
                            pane.set_agent_program(Some(AgentProgram::Codex), cx);
                        } else {
                            pane.replace_and_mark_text_in_range(None, "ㅎ", None, window, cx);
                            assert_eq!(pane.marked_text_range(window, cx), Some(0..1));
                        }
                    });
                }
            }
        });
        gui.refresh();
        assert_eq!(
            gui.window.debug_bounds("context-menu").is_some(),
            interruption == Interruption::None,
            "{interruption:?}"
        );
        match interruption {
            Interruption::None => {
                gui.window.simulate_keystrokes("escape");
                gui.refresh();
            }
            Interruption::Key => assert!(gui.terminal_requests().contains(&input(&info.id, b"\r"))),
            Interruption::Paste => {
                assert!(gui.terminal_requests().contains(&input(&info.id, b"paste")))
            }
            Interruption::AgentChange | Interruption::MarkedText => {}
        }
    }
}

#[gpui::test]
fn terminal_link_press_and_lookup_follow_shortcuts_and_modifier_changes(cx: &mut TestAppContext) {
    let mut info = session("terminal-link-menu-shortcut");
    info.agent_program = Some(AgentProgram::Codex);
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    fs::write(gui.state.0.join("notes.txt"), "").unwrap();
    let plain = Modifiers::none();
    let command = Modifiers {
        platform: true,
        ..plain
    };
    let mut observed_menus = Vec::new();
    let mut expected_menus = Vec::new();
    for (mode, shortcut, expected_input) in [
        (Mode::empty(), Some("cmd-c"), None),
        (
            mouse_capture() | Mode::DISAMBIGUATE_ESC_CODES,
            Some("cmd-c"),
            Some(copy_selection(&info.id)),
        ),
        (
            Mode::empty(),
            Some("cmd-a"),
            Some(ClientMessage::Select {
                session: info.id.clone(),
                action: SelectAction::All,
            }),
        ),
        (Mode::empty(), None, None),
    ] {
        gui.frame_with_text(
            &info.id,
            grid,
            mode,
            false,
            Some(gui.state.0.clone()),
            &[("notes.txt", &[])],
        );
        let hit = gui.cell(2, 0, grid);
        for before_release in [false, true] {
            gui.window
                .simulate_mouse_down(hit, MouseButton::Left, plain);
            gui.requests();
            gui.window.update(|window, cx| {
                let release = |window: &mut gpui::Window, cx: &mut App| {
                    window.dispatch_event(
                        MouseUpEvent {
                            button: MouseButton::Left,
                            position: hit,
                            modifiers: plain,
                            click_count: 1,
                        }
                        .to_platform_input(),
                        cx,
                    );
                };
                if !before_release {
                    release(window, cx);
                }
                if let Some(shortcut) = shortcut {
                    window.dispatch_keystroke(Keystroke::parse(shortcut).unwrap(), cx);
                } else {
                    for modifiers in [command, plain] {
                        window.dispatch_event(
                            ModifiersChangedEvent {
                                modifiers,
                                capslock: gpui::Capslock { on: false },
                            }
                            .to_platform_input(),
                            cx,
                        );
                    }
                }
                if before_release {
                    release(window, cx);
                }
            });
            gui.refresh();
            let requests = gui.terminal_requests();
            if let Some(expected) = &expected_input {
                assert!(requests.contains(expected), "{shortcut:?}: {requests:?}");
            }
            let menu_open = gui.window.debug_bounds("context-menu").is_some();
            observed_menus.push((mode, shortcut, before_release, menu_open));
            expected_menus.push((mode, shortcut, before_release, shortcut.is_none()));
            if menu_open {
                gui.window.simulate_keystrokes("escape");
                gui.refresh();
            }
        }
    }
    assert_eq!(observed_menus, expected_menus);
}

#[gpui::test]
fn terminal_link_menu_copies_absolute_paths_below_the_clicked_row(cx: &mut TestAppContext) {
    let info = session("link-menu");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    let path = gui.state.0.join("notes.txt");
    fs::write(&path, "").unwrap();
    let mut frame = Gui::terminal_frame(
        &info.id,
        grid,
        Mode::empty(),
        true,
        Some(gui.state.0.clone()),
        &[("notes.txt", &[]), ("no-link-here", &[]), ("working", &[])],
    );
    gui.feed_frame(frame.clone());
    let hit = gui.cell(2, 0, grid);
    gui.window
        .simulate_mouse_down(hit, MouseButton::Left, Modifiers::none());
    frame.full = false;
    let mut status = frame.clone();
    status.lines.drain(..2);
    status.lines[0].cells[0].ch = 'W';
    gui.feed_frame(status);
    gui.window
        .simulate_mouse_up(hit, MouseButton::Left, Modifiers::none());
    gui.refresh();
    let menu = gui.bounds("context-menu");
    assert!((menu.left() - hit.x).abs() <= px(1.));
    assert!(menu.top() >= hit.y + px(f32::from(grid.cell_height) * 0.7));
    gui.click("context-menu-Copy Path");
    assert_eq!(
        cx.update(|cx| cx.read_from_clipboard().unwrap().text()),
        Some(path.to_str().unwrap().to_owned())
    );
    let other = gui.cell(2, 1, grid);
    gui.window.simulate_click(other, Modifiers::none());
    gui.refresh();
    assert!(gui.window.debug_bounds("context-menu").is_none());

    gui.requests();
    gui.window.simulate_event(MouseDownEvent {
        button: MouseButton::Left,
        position: hit,
        modifiers: Modifiers::none(),
        click_count: 1,
        first_mouse: true,
    });
    gui.window
        .simulate_mouse_up(hit, MouseButton::Left, Modifiers::none());
    gui.refresh();
    assert!(gui.window.debug_bounds("context-menu").is_none());
    assert!(gui.terminal_requests().is_empty());

    gui.window
        .simulate_mouse_down(hit, MouseButton::Left, Modifiers::none());
    frame.lines.truncate(1);
    frame.lines[0].cells[0].ch = 'v';
    gui.feed_frame(frame);
    gui.window
        .simulate_mouse_up(hit, MouseButton::Left, Modifiers::none());
    gui.refresh();
    assert!(gui.window.debug_bounds("context-menu").is_none());

    gui.frame_with_text(
        &info.id,
        grid,
        mouse_capture(),
        false,
        Some(gui.state.0.clone()),
        &[("notes.txt", &[])],
    );
    gui.window.simulate_click(hit, Modifiers::none());
    gui.refresh();
    assert!(gui.window.debug_bounds("context-menu").is_none());
    assert_eq!(
        gui.terminal_requests()
            .into_iter()
            .filter(|request| matches!(request, ClientMessage::Input { .. }))
            .count(),
        2
    );
}

#[gpui::test]
fn terminal_path_menu_fits_above_a_row_near_the_window_bottom(cx: &mut TestAppContext) {
    let info = session("link-menu-near-bottom");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    let path = gui.state.0.join("notes.txt");
    fs::write(&path, "").unwrap();
    let row = grid.rows - 2;
    let mut frame = Gui::terminal_frame(
        &info.id,
        grid,
        Mode::empty(),
        false,
        Some(gui.state.0.clone()),
        &[("notes.txt", &[])],
    );
    frame.lines[0].row = row;
    gui.feed_frame(frame);
    let hit = gui.cell(2, row, grid);
    let row_top = hit.y - px(f32::from(grid.cell_height) / 4.);
    gui.window.simulate_click(hit, Modifiers::none());
    gui.refresh();

    let viewport = gui.window.update(|window, _| window.viewport_size());
    let window = Bounds::new(Point::default(), viewport);
    let menu = gui.bounds("context-menu");
    assert_eq!(window.intersect(&menu), menu);
    for selector in [
        "context-menu-Copy Path",
        "context-menu-Open",
        "context-menu-Show in Finder",
    ] {
        let item = gui.bounds(selector);
        assert_eq!(menu.intersect(&item), item, "{selector} is clipped");
    }
    assert!(menu.bottom() <= row_top, "menu {menu:?}, row top {row_top}");
}

#[gpui::test]
fn terminal_path_menu_stays_below_the_row_when_it_opens_to_the_left(cx: &mut TestAppContext) {
    let info = session("link-menu-near-right");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    fs::write(gui.state.0.join("notes.txt"), "").unwrap();
    let col = grid.cols - 10;
    let line = format!("{:width$}notes.txt", "", width = usize::from(col));
    gui.frame_with_text(
        &info.id,
        grid,
        Mode::empty(),
        false,
        Some(gui.state.0.clone()),
        &[("", &[]), ("", &[]), ("", &[]), (&line, &[])],
    );
    let hit = gui.cell(col + 2, 3, grid);
    assert!(!gui.bounds("pane-controls-1").contains(&hit));
    gui.window.simulate_click(hit, Modifiers::none());
    gui.refresh();

    let row_bottom = hit.y + px(f32::from(grid.cell_height) * 0.75);
    let menu = gui.bounds("context-menu");
    assert!((menu.right() - hit.x).abs() <= px(1.));
    assert!(
        (menu.top() - row_bottom).abs() <= px(1.),
        "menu {menu:?}, row bottom {row_bottom}"
    );
}

#[gpui::test]
fn a_second_terminal_link_press_closes_the_menu_and_selects_the_word(cx: &mut TestAppContext) {
    let info = session("link-double-click");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    gui.frame_with_text(
        &info.id,
        grid,
        Mode::empty(),
        false,
        None,
        &[("https://example.com", &[])],
    );
    let position = gui.cell(2, 0, grid);
    gui.window.simulate_click(position, Modifiers::none());
    gui.refresh();
    gui.bounds("context-menu-Open Link");
    gui.window.simulate_event(MouseDownEvent {
        button: MouseButton::Left,
        position,
        modifiers: Modifiers::none(),
        click_count: 2,
        first_mouse: false,
    });
    gui.window
        .simulate_mouse_up(position, MouseButton::Left, Modifiers::none());
    gui.refresh();
    assert!(gui.window.debug_bounds("context-menu").is_none());
    assert!(cx.opened_url().is_none());
    assert!(gui.terminal_requests().iter().any(|request| matches!(
        request,
        ClientMessage::Select {
            action: SelectAction::Start {
                kind: SelectionKind::Word,
                ..
            },
            ..
        },
    )));
}

#[gpui::test]
fn a_hovered_terminal_path_paints_the_two_joined_pieces() {
    let state = StateDir::new();
    fs::write(state.0.join("directory-notes.txt"), "").unwrap();
    let painted = Rc::new(RefCell::new(Vec::new()));
    let mut cx = HeadlessAppContext::with_platform(Arc::new(NoopTextSystem), Arc::new(()), {
        let painted = painted.clone();
        move || Ok(Some(Box::new(UnderlineCapture(painted.clone()))))
    });
    cx.update(|cx| {
        cx.set_global(SettingsGlobal::new(Settings::defaults(&state.0), None));
        cx.set_global(appearance::GlobalAppearance(Appearance::Dark));
        cx.set_global(HomeDirectory(state.0.clone()));
    });
    let shared = Rc::new(HostChannel::new(Box::new(|_| true)));
    shared.record_session_list();
    let session = SessionId("painted-terminal-link".into());
    let handle = cx
        .open_window(size(px(360.), px(200.)), |window, cx| {
            cx.new(|cx| {
                TerminalPane::new(
                    shared,
                    crate::terminal_view::Content::Session(session.clone()),
                    15.,
                    None,
                    px(0.),
                    window,
                    cx,
                )
            })
        })
        .unwrap();
    cx.run_until_parked();
    let (grid, scale) = cx.update(|cx| {
        handle
            .update(cx, |pane, window, _| {
                (pane.grid_size().unwrap(), window.scale_factor())
            })
            .unwrap()
    });
    let start = grid.cols - 10;
    let head = format!("{}directory-", " ".repeat(usize::from(start)));
    let mut frame = Gui::terminal_frame(
        &session,
        grid,
        Mode::empty(),
        false,
        Some(state.0.clone()),
        &[
            (&head, &[]),
            ("  notes.txt.", &[]),
            ("small", &[]),
            ("working", &[]),
        ],
    );
    cx.update(|cx| {
        handle
            .update(cx, |pane, window, cx| {
                pane.apply_frame(
                    frame.clone(),
                    |_| fief_external::terminal_input::ShellPathSyntax::AnsiC,
                    window,
                    cx,
                )
                .unwrap()
            })
            .unwrap()
    });
    cx.run_until_parked();
    let x = |col: u16| px(6. + f32::from(col * grid.cell_width));
    let y = |row: u16| px(4. + f32::from(row * grid.cell_height));
    cx.update_window(handle.into(), |_, window, cx| {
        window.dispatch_event(
            MouseMoveEvent {
                position: point(x(3) + px(1.), y(1) + px(1.)),
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
    })
    .unwrap();
    frame.full = false;
    frame.lines.drain(..3);
    frame.lines[0].cells[0].ch = 'W';
    cx.update(|cx| {
        handle
            .update(cx, |pane, window, cx| {
                pane.apply_frame(
                    frame,
                    |_| fief_external::terminal_input::ShellPathSyntax::AnsiC,
                    window,
                    cx,
                )
                .unwrap()
            })
            .unwrap()
    });
    cx.run_until_parked();
    cx.capture_screenshot(handle.into()).unwrap();
    let mut spans = painted.take();
    spans.sort_by_key(|bounds| bounds.top());
    let [first, second] = spans.as_slice() else {
        panic!("expected underlines on both rows, got {spans:?}");
    };
    assert_eq!(
        (first.left(), first.right()),
        (x(start).scale(scale), x(grid.cols).scale(scale))
    );
    assert_eq!(
        (second.left(), second.right()),
        (x(2).scale(scale), x(11).scale(scale))
    );
}

struct UnderlineCapture(Rc<RefCell<Vec<Bounds<gpui::ScaledPixels>>>>);

impl PlatformHeadlessRenderer for UnderlineCapture {
    fn render_scene_to_image(
        &mut self,
        scene: &Scene,
        size: Size<DevicePixels>,
    ) -> gpui::Result<image::RgbaImage> {
        self.render_scene(scene, size)?;
        Ok(image::RgbaImage::default())
    }

    fn render_scene(&mut self, scene: &Scene, _: Size<DevicePixels>) -> gpui::Result<()> {
        *self.0.borrow_mut() = scene.underlines.iter().map(|line| line.bounds).collect();
        Ok(())
    }

    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        Arc::new(NoSprites)
    }
}

#[gpui::test]
fn a_fragmented_update_keeps_links_in_unchanged_and_updated_rows(cx: &mut TestAppContext) {
    let info = session("fragmented");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = GridSize {
        cols: 4500,
        ..gui.attachment(&info.id)
    };
    let link = |uri: &str| Hyperlink {
        start_col: 0,
        end_col: 1,
        uri: uri.into(),
    };
    let before = link("https://example.test/before");
    let after = link("https://example.test/after");
    gui.frame_with_text(
        &info.id,
        grid,
        Mode::empty(),
        false,
        None,
        &[("a", std::slice::from_ref(&before))],
    );

    let prefix = "https://example.test/";
    let uri = format!("{prefix}{}", "a".repeat(MAX_LINK_BYTES - prefix.len()));
    let links: Vec<_> = (0..grid.cols)
        .map(|col| Hyperlink {
            start_col: col,
            end_col: col + 1,
            uri: uri.clone(),
        })
        .collect();
    let text = "x".repeat(usize::from(grid.cols));
    let mut frame = Gui::terminal_frame(
        &info.id,
        grid,
        Mode::empty(),
        false,
        None,
        &[(&text, &links), ("b", std::slice::from_ref(&after))],
    );
    frame.full = false;
    for line in &mut frame.lines {
        line.row += 1;
    }
    let mut wire = Vec::new();
    write_frame(&mut wire, frame).unwrap();
    gui.feed(read_host_message(&mut wire.as_slice()).unwrap());

    let command = Modifiers {
        platform: true,
        ..Modifiers::none()
    };
    for (row, expected) in [(0, before), (2, after)] {
        let position = gui.cell(0, row, grid);
        gui.window.simulate_click(position, command);
        gui.refresh();
        assert_eq!(cx.opened_url().as_deref(), Some(expected.uri.as_str()));
    }
}

#[gpui::test]
fn a_large_bracketed_paste_reaches_the_host_as_one_input(cx: &mut TestAppContext) {
    let info = session("large-paste");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    gui.frame(&info.id, grid, Mode::BRACKETED_PASTE, false);
    let len = 4 * 1024 * 1024 + 1;
    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("x".repeat(len))));
    gui.window.dispatch_action(Paste);
    gui.refresh();
    let inputs: Vec<_> = gui
        .terminal_requests()
        .into_iter()
        .filter(|request| matches!(request, ClientMessage::Input { .. }))
        .collect();
    assert_eq!(inputs.len(), 1);
    let ClientMessage::Input { session, bytes } = &inputs[0] else {
        unreachable!();
    };
    assert_eq!(*session, info.id);
    let text = bytes
        .strip_prefix(b"\x1b[200~")
        .unwrap()
        .strip_suffix(b"\x1b[201~")
        .unwrap();
    assert_eq!(text.len(), len);
    assert!(text.iter().all(|&byte| byte == b'x'));
}

#[gpui::test]
fn secondary_click_preserves_selection_under_mouse_capture(cx: &mut TestAppContext) {
    let info = session("mouse");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    gui.frame(
        &info.id,
        grid,
        mouse_capture() | Mode::DISAMBIGUATE_ESC_CODES,
        true,
    );
    let position = gui.cell(1, 1, grid);
    gui.secondary_click(position);
    gui.bounds("context-menu");
    assert_eq!(gui.terminal_requests(), []);
    gui.click("context-menu-Copy");
    assert!(gui.window.debug_bounds("context-menu").is_none());
    assert_eq!(gui.terminal_requests(), [copy_selection(&info.id)]);
}

#[gpui::test]
fn control_click_preserves_selection_without_starting_a_drag(cx: &mut TestAppContext) {
    let info = session("mouse");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    let control = Modifiers {
        control: true,
        ..Modifiers::none()
    };
    for (mode, expected_motion) in [
        (mouse_capture(), vec![]),
        (
            mouse_capture() | Mode::MOUSE_MOTION,
            vec![input(&info.id, b"\x1b[<35;1;1M")],
        ),
    ] {
        gui.frame(&info.id, grid, mode | Mode::DISAMBIGUATE_ESC_CODES, true);
        let position = gui.cell(4, 2, grid);
        gui.window
            .simulate_mouse_down(position, MouseButton::Left, control);
        gui.refresh();
        gui.bounds("context-menu");
        assert_eq!(gui.terminal_requests(), []);
        gui.window
            .simulate_mouse_up(position, MouseButton::Right, control);
        gui.refresh();
        gui.bounds("context-menu");
        assert_eq!(gui.terminal_requests(), []);

        gui.window.simulate_keystrokes("escape");
        gui.refresh();
        assert!(gui.window.debug_bounds("context-menu").is_none());
        let elsewhere = gui.cell(0, 0, grid);
        gui.window
            .simulate_mouse_move(elsewhere, Some(MouseButton::Left), Modifiers::none());
        assert_eq!(gui.terminal_requests(), []);
        gui.window
            .simulate_mouse_move(elsewhere, None, Modifiers::none());
        assert_eq!(gui.terminal_requests(), expected_motion);
        gui.window.simulate_keystrokes("cmd-c");
        assert_eq!(gui.terminal_requests(), [copy_selection(&info.id)]);
    }
}

#[gpui::test]
fn reported_left_drag_ends_on_left_release_or_control_right_release(cx: &mut TestAppContext) {
    let info = session("mouse");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    let start = gui.cell(0, 0, grid);
    let end = gui.cell(2, 1, grid);
    let next = gui.cell(3, 2, grid);
    let modifiers = Modifiers::none();
    let control = Modifiers {
        control: true,
        ..Modifiers::none()
    };
    for (button, release_modifiers, release_report) in [
        (MouseButton::Left, modifiers, b"\x1b[<0;3;2m".as_slice()),
        (MouseButton::Right, control, b"\x1b[<16;3;2m".as_slice()),
    ] {
        gui.frame(&info.id, grid, mouse_capture(), false);
        gui.window
            .simulate_mouse_down(start, MouseButton::Left, modifiers);
        assert_eq!(gui.terminal_requests(), [input(&info.id, b"\x1b[<0;1;1M")]);
        gui.window
            .simulate_mouse_move(end, Some(MouseButton::Left), modifiers);
        assert_eq!(gui.terminal_requests(), [input(&info.id, b"\x1b[<32;3;2M")]);
        gui.window.simulate_mouse_up(end, button, release_modifiers);
        assert_eq!(gui.terminal_requests(), [input(&info.id, release_report)]);
        gui.window
            .simulate_mouse_move(next, Some(MouseButton::Left), modifiers);
        assert_eq!(gui.terminal_requests(), []);
        gui.window.simulate_mouse_move(next, None, modifiers);
        assert_eq!(gui.terminal_requests(), []);
    }
}

#[gpui::test]
fn shift_selection_drag_ends_on_left_release_or_control_right_release(cx: &mut TestAppContext) {
    let info = session("mouse");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    let start = gui.cell(0, 0, grid);
    let end = gui.cell(2, 1, grid);
    let next = gui.cell(3, 2, grid);
    let shift = Modifiers {
        shift: true,
        ..Modifiers::none()
    };
    let control = Modifiers {
        control: true,
        ..Modifiers::none()
    };
    for (button, release_modifiers) in [(MouseButton::Left, shift), (MouseButton::Right, control)] {
        gui.frame(&info.id, grid, mouse_capture(), false);
        gui.window.simulate_modifiers_change(shift);
        gui.window
            .simulate_mouse_down(start, MouseButton::Left, shift);
        assert_eq!(
            gui.terminal_requests(),
            [select(
                &info.id,
                SelectAction::Start {
                    kind: SelectionKind::Simple,
                    at: ViewPoint {
                        row: 0,
                        col: 0,
                        side: CellSide::Left,
                    },
                },
            )]
        );
        gui.window
            .simulate_mouse_move(end, Some(MouseButton::Left), shift);
        assert_eq!(
            gui.terminal_requests(),
            [select(
                &info.id,
                SelectAction::Extend {
                    to: ViewPoint {
                        row: 1,
                        col: 2,
                        side: CellSide::Left,
                    },
                },
            )]
        );
        gui.window.simulate_mouse_up(end, button, release_modifiers);
        assert_eq!(gui.terminal_requests(), []);
        gui.window
            .simulate_mouse_move(next, Some(MouseButton::Left), Modifiers::none());
        assert_eq!(gui.terminal_requests(), []);
        gui.window
            .simulate_mouse_move(next, None, Modifiers::none());
        assert_eq!(gui.terminal_requests(), []);
    }
}

#[gpui::test]
fn edit_menu_actions_match_the_workspace_key_bindings(cx: &mut TestAppContext) {
    let mut gui = Gui::with_tabs(cx, &[session("edit")]);
    let edit = crate::menus::application_menus(&[], Path::new(START))
        .into_iter()
        .find(|menu| menu.name.as_ref() == "Edit")
        .expect("Edit menu");
    gui.window.update(|_, cx| {
        let keymap = cx.key_bindings();
        let keymap = keymap.borrow();
        let context = [KeyContext::parse("Workspace").unwrap()];
        for (label, shortcut, os) in [
            ("Copy", "cmd-c", OsAction::Copy),
            ("Paste", "cmd-v", OsAction::Paste),
            ("Select All", "cmd-a", OsAction::SelectAll),
        ] {
            let action = edit
                .items
                .iter()
                .find_map(|item| match item {
                    MenuItem::Action {
                        name,
                        action,
                        os_action: Some(os_action),
                        disabled: false,
                        ..
                    } if name.as_ref() == label && *os_action == os => Some(action.as_ref()),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing enabled Edit menu item for {label}"));
            let (bindings, pending) =
                keymap.bindings_for_input(&[Keystroke::parse(shortcut).unwrap()], &context);
            assert!(!pending, "{shortcut}");
            let [binding] = bindings.as_slice() else {
                panic!("expected one Workspace binding for {shortcut}");
            };
            assert!(binding.action().partial_eq(action), "{label}: {shortcut}");
        }
    });
}

#[gpui::test]
fn copy_actions_send_the_same_request_in_each_screen_mode(cx: &mut TestAppContext) {
    let info = session("copy");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    let position = gui.cell(1, 1, grid);
    let kitty = mouse_capture() | Mode::DISAMBIGUATE_ESC_CODES;
    let expected = [copy_selection(&info.id)];

    for (mode, selected) in [
        (kitty | Mode::REPORT_EVENT_TYPES, true),
        (kitty, false),
        (kitty | Mode::REPORT_EVENT_TYPES, false),
        (mouse_capture(), false),
        (Mode::empty(), false),
    ] {
        gui.frame(&info.id, grid, mode, selected);
        gui.window.dispatch_action(Copy);
        assert_eq!(gui.terminal_requests(), expected);
        gui.window.simulate_keystrokes("cmd-c");
        assert_eq!(gui.terminal_requests(), expected);
        gui.secondary_click(position);
        gui.click("context-menu-Copy");
        assert!(gui.window.debug_bounds("context-menu").is_none());
        assert_eq!(gui.terminal_requests(), expected);
    }
}

#[gpui::test]
fn copying_immediately_after_select_all_uses_the_host_selection(cx: &mut TestAppContext) {
    let info = session("copy-before-selection-frame");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    let mode = mouse_capture() | Mode::DISAMBIGUATE_ESC_CODES | Mode::REPORT_EVENT_TYPES;
    gui.frame(&info.id, grid, mode, false);

    gui.window.simulate_keystrokes("cmd-a cmd-c");
    assert_eq!(
        gui.terminal_requests(),
        [
            select(&info.id, SelectAction::All),
            copy_selection(&info.id),
        ],
    );
}

#[gpui::test]
fn completed_copy_results_from_two_sessions_write_the_clipboard_in_received_order(
    cx: &mut TestAppContext,
) {
    let first = session("first");
    let second = session("second");
    let mut gui = Gui::with_split(cx, &first, &second);
    for (session, prefix, suffix) in [(first.id, "first ", "copy"), (second.id, "second ", "copy")]
    {
        let previous = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
        gui.feed(HostMessage::ClipboardPart {
            session: session.clone(),
            text: prefix.into(),
            last: false,
        });
        assert_eq!(
            cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text())),
            previous
        );
        gui.feed(HostMessage::ClipboardPart {
            session,
            text: suffix.into(),
            last: true,
        });
        assert_eq!(
            cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text())),
            Some(format!("{prefix}{suffix}"))
        );
    }
}

#[gpui::test]
fn a_new_tab_queues_input_before_created(cx: &mut TestAppContext) {
    assert_input_queued_before_created(cx, "cmd-t");
}

#[gpui::test]
fn a_new_split_queues_input_before_created(cx: &mut TestAppContext) {
    assert_input_queued_before_created(cx, "cmd-d");
}

fn assert_input_queued_before_created(cx: &mut TestAppContext, shortcut: &str) {
    let info = session("existing");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    gui.frame(&info.id, grid, Mode::empty(), false);
    gui.window.simulate_keystrokes(shortcut);
    gui.refresh();
    let created = created_session_request(&mut gui);

    gui.window.simulate_keystrokes("up");
    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("paste".into())));
    gui.window.dispatch_action(Paste);
    gui.window.simulate_keystrokes("down");
    assert!(gui.terminal_requests().is_empty());

    gui.feed(HostMessage::Created {
        session: created.clone(),
        result: Ok(()),
    });
    let grid = gui.attachment(&created);
    assert!(gui.terminal_requests().is_empty());
    gui.frame(
        &created,
        grid,
        Mode::APP_CURSOR | Mode::BRACKETED_PASTE,
        false,
    );
    assert_eq!(
        gui.terminal_requests(),
        [
            input(&created, b"\x1bOA"),
            input(&created, b"\x1b[200~paste\x1b[201~"),
            input(&created, b"\x1bOB"),
        ],
        "{shortcut}"
    );
}

fn created_session_request(gui: &mut Gui) -> SessionId {
    gui.requests()
        .into_iter()
        .find_map(|message| match message {
            ClientMessage::Create { session, .. } => Some(session),
            _ => None,
        })
        .expect("new shell request")
}

#[gpui::test]
fn a_starting_tab_quotes_queued_paste_and_drop_with_its_shell(cx: &mut TestAppContext) {
    let info = session("existing");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    gui.frame(&info.id, grid, Mode::empty(), false);
    gui.window.simulate_keystrokes("cmd-t");
    gui.refresh();
    let created = created_session_request(&mut gui);

    let paths = gpui::ExternalPaths([PathBuf::from("/tmp/paste\nfile")].into_iter().collect());
    cx.update(|cx| {
        cx.write_to_clipboard(gpui::ClipboardEntry::ExternalPaths(paths).into());
    });
    gui.window.simulate_keystrokes("cmd-v");
    gui.refresh();
    let paths = gpui::ExternalPaths([PathBuf::from("/tmp/drop\nfile")].into_iter().collect());
    let position = gui.bounds("pane-body-1").center();
    gui.window
        .simulate_mouse_move(position, None, Modifiers::none());
    gui.window.update(|window, cx| {
        window.dispatch_event(
            gpui::FileDropEvent::Entered { position, paths }.to_platform_input(),
            cx,
        );
    });
    gui.refresh();
    gui.window.update(|window, cx| {
        window.dispatch_event(
            gpui::FileDropEvent::Submit { position }.to_platform_input(),
            cx,
        );
    });
    gui.refresh();
    assert!(gui.terminal_requests().is_empty());

    let fish = SessionInfo {
        id: created.clone(),
        shell: "fish".into(),
        ..session("fish")
    };
    gui.feed(HostMessage::SessionChanged(Box::new(fish)));
    gui.feed(HostMessage::Created {
        session: created.clone(),
        result: Ok(()),
    });
    let grid = gui.attachment(&created);
    assert!(gui.terminal_requests().is_empty());
    gui.frame(&created, grid, Mode::BRACKETED_PASTE, false);
    assert_eq!(
        gui.terminal_requests(),
        [
            input(&created, b"\x1b[200~/tmp/paste\\x0Afile \x1b[201~"),
            input(&created, b"\x1b[200~/tmp/drop\\x0Afile \x1b[201~"),
        ]
    );
}

#[gpui::test]
fn a_failed_shell_does_not_replay_its_input_into_a_replacement(cx: &mut TestAppContext) {
    let info = session("existing");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    gui.frame(&info.id, grid, Mode::empty(), false);
    gui.window.simulate_keystrokes("cmd-t");
    gui.refresh();
    let failed = created_session_request(&mut gui);
    gui.window.simulate_keystrokes("up");
    assert!(gui.terminal_requests().is_empty());

    gui.feed(HostMessage::Created {
        session: failed.clone(),
        result: Err("Cannot start shell".into()),
    });
    let body = gui.bounds("pane-body-1");
    let restart = gui.window.update(|window, cx| {
        let border_color = hsla(crate::appearance::theme(cx).border_strong);
        let scale = window.scale_factor();
        window
            .painted_quads()
            .iter()
            .filter(|quad| quad.border_color == border_color)
            .map(|quad| {
                let center = quad.bounds.center();
                point(px(center.x.0 / scale), px(center.y.0 / scale))
            })
            .find(|center| body.contains(center))
            .expect("restart button in the failed pane")
    });
    gui.click_at(restart);
    let replacement = created_session_request(&mut gui);
    assert_ne!(replacement, failed);
    gui.feed(HostMessage::Created {
        session: replacement.clone(),
        result: Ok(()),
    });
    let grid = gui.attachment(&replacement);
    gui.frame(&replacement, grid, Mode::APP_CURSOR, false);
    assert!(gui.terminal_requests().is_empty());
}

#[gpui::test]
fn closing_a_split_drops_input_queued_before_created(cx: &mut TestAppContext) {
    let info = session("surviving");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    gui.frame(&info.id, grid, Mode::empty(), false);
    gui.window.simulate_keystrokes("cmd-d");
    gui.refresh();
    let closed = created_session_request(&mut gui);
    gui.window.simulate_keystrokes("up");
    assert!(gui.terminal_requests().is_empty());

    gui.window.simulate_keystrokes("cmd-w");
    gui.refresh();
    assert!(gui.requests().contains(&ClientMessage::Close {
        sessions: vec![closed.clone()],
    }));
    gui.feed(HostMessage::Created {
        session: closed.clone(),
        result: Ok(()),
    });
    let requests = gui.requests();
    assert!(
        !requests.iter().any(|request| matches!(request,
            ClientMessage::Attach { session, .. } | ClientMessage::Input { session, .. }
                if *session == closed
        )),
        "requests while closing: {requests:?}"
    );
    gui.feed(HostMessage::SessionRemoved(closed));
    assert!(gui.window.debug_bounds("pane-body-2").is_none());
    gui.frame(&info.id, grid, Mode::APP_CURSOR, false);
    assert!(gui.terminal_requests().is_empty());
    gui.window.simulate_keystrokes("down");
    assert_eq!(gui.terminal_requests(), [input(&info.id, b"\x1bOB")]);
}

#[gpui::test]
fn moving_a_closing_tab_into_a_new_split_does_not_attach_or_send_input(cx: &mut TestAppContext) {
    let info = session("surviving");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    gui.frame(&info.id, grid, Mode::empty(), false);
    gui.window.simulate_keystrokes("cmd-t");
    gui.refresh();
    let closing = created_session_request(&mut gui);
    gui.window.simulate_keystrokes("up cmd-w");
    gui.refresh();
    assert!(gui.requests().contains(&ClientMessage::Close {
        sessions: vec![closing.clone()],
    }));
    gui.feed(HostMessage::Created {
        session: closing.clone(),
        result: Ok(()),
    });

    gui.window.simulate_keystrokes("shift-alt-cmd-right");
    gui.refresh();
    gui.bounds("pane-body-2");
    gui.window.simulate_keystrokes("down cmd-a cmd-c cmd-f a");
    gui.refresh();
    let requests = gui.requests();
    assert!(
        !requests.iter().any(|request| matches!(request,
            ClientMessage::Attach { session, .. }
                | ClientMessage::Input { session, .. }
                | ClientMessage::Select { session, .. }
                | ClientMessage::CopySelection { session, .. }
                | ClientMessage::Find { session, .. } if *session == closing
        )),
        "requests for the closing tab: {requests:?}"
    );
    gui.feed(HostMessage::SessionRemoved(closing));
    assert!(gui.window.debug_bounds("pane-body-2").is_none());
}

#[gpui::test]
fn a_closing_tab_does_not_reattach_when_the_window_is_shown(cx: &mut TestAppContext) {
    let info = session("closing");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    gui.frame(&info.id, grid, Mode::empty(), false);
    gui.requests();
    gui.window.simulate_keystrokes("cmd-w");
    gui.refresh();
    assert_eq!(
        gui.requests(),
        [ClientMessage::Close {
            sessions: vec![info.id.clone()],
        }]
    );
    gui.window
        .simulate_visibility_change(WindowVisibility::Hidden);
    gui.refresh();
    gui.requests();
    gui.window
        .simulate_visibility_change(WindowVisibility::Visible);
    gui.refresh();
    gui.window.simulate_keystrokes("up");
    let requests = gui.requests();
    assert!(
        !requests.iter().any(|request| matches!(request,
            ClientMessage::Attach { session, .. } | ClientMessage::Input { session, .. }
                if *session == info.id
        )),
        "requests after showing the closing tab: {requests:?}"
    );
}

#[gpui::test]
fn an_open_terminal_menu_copies_after_a_mode_only_frame(cx: &mut TestAppContext) {
    let info = session("menu-mode");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    let mut frame = Gui::terminal_frame(
        &info.id,
        grid,
        mouse_capture(),
        false,
        None,
        &[("output", &[])],
    );
    gui.feed_frame(frame.clone());
    let position = gui.cell(1, 1, grid);
    gui.secondary_click(position);
    let copy = gui.bounds("context-menu-Copy").center();

    frame.full = false;
    frame.lines.clear();
    frame.mode = frame.mode | Mode::DISAMBIGUATE_ESC_CODES;
    gui.feed_frame(frame);
    gui.window.simulate_click(copy, Modifiers::none());
    assert_eq!(gui.terminal_requests(), [copy_selection(&info.id)]);
}

#[gpui::test]
fn wheel_routes_to_cursor_keys_mouse_reports_or_scrollback(cx: &mut TestAppContext) {
    let info = session("wheel");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    let position = gui.cell(1, 1, grid);
    let alternate = Mode::ALT_SCREEN | Mode::ALTERNATE_SCROLL | Mode::APP_CURSOR;
    for (mode, expected) in [
        (alternate, vec![input(&info.id, b"\x1bOA\x1bOA")]),
        (
            alternate | mouse_capture(),
            vec![input(&info.id, b"\x1b[<64;2;2M\x1b[<64;2;2M")],
        ),
        (
            Mode::empty(),
            vec![ClientMessage::Scroll {
                session: info.id.clone(),
                scroll: ScrollRequest::Lines(2),
            }],
        ),
    ] {
        gui.frame(&info.id, grid, mode, false);
        gui.window.simulate_event(ScrollEvent {
            position,
            delta: ScrollDelta::Lines(point(0., 2.)),
            modifiers: Modifiers::none(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::Pointer,
        });
        assert_eq!(gui.terminal_requests(), expected);
    }
}

#[gpui::test]
fn a_key_clears_visible_and_pending_selections_before_sending_input(cx: &mut TestAppContext) {
    let info = session("selection-before-key");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    gui.frame(&info.id, grid, Mode::empty(), true);
    gui.window.simulate_keystrokes("enter");
    assert_eq!(
        gui.terminal_requests(),
        [
            select(&info.id, SelectAction::Clear),
            input(&info.id, b"\r"),
        ]
    );

    gui.frame(&info.id, grid, Mode::empty(), false);
    gui.window.simulate_keystrokes("enter");
    assert_eq!(gui.terminal_requests(), [input(&info.id, b"\r")]);

    gui.window.simulate_keystrokes("cmd-a enter");
    assert_eq!(
        gui.terminal_requests(),
        [
            select(&info.id, SelectAction::All),
            select(&info.id, SelectAction::Clear),
            input(&info.id, b"\r"),
        ]
    );
}

#[gpui::test]
fn selection_drag_stops_scrolling_at_the_history_boundary(cx: &mut TestAppContext) {
    let info = session("drag-history");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    let start = gui.cell(2, 2, grid);
    let above = point(start.x, gui.bounds("pane-body-1").top() - px(2.));
    let mut frame = Gui::terminal_frame(&info.id, grid, Mode::empty(), false, None, &[]);
    frame.history_size = 1;
    gui.feed_frame(frame.clone());

    gui.window
        .simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    gui.window
        .simulate_mouse_move(above, Some(MouseButton::Left), Modifiers::none());
    assert!(gui.terminal_requests().iter().any(|request| matches!(
        request,
        ClientMessage::Select {
            action: SelectAction::Start { .. },
            ..
        }
    )));
    let interval = Duration::from_millis(50);
    gui.advance_clock(interval);
    let requests = gui.terminal_requests();
    assert!(
        matches!(
            requests.as_slice(),
            [
                ClientMessage::Scroll {
                    scroll: ScrollRequest::Lines(1),
                    ..
                },
                ClientMessage::Select {
                    action: SelectAction::Extend { .. },
                    ..
                },
            ]
        ),
        "{requests:?}"
    );

    frame.full = false;
    frame.display_offset = 1;
    gui.feed_frame(frame.clone());
    gui.advance_clock(3 * interval);
    assert!(gui.terminal_requests().is_empty());

    frame.history_size += 1;
    gui.feed_frame(frame);
    gui.advance_clock(interval);
    assert!(gui.terminal_requests().iter().any(|request| matches!(
        request,
        ClientMessage::Scroll {
            scroll: ScrollRequest::Lines(1),
            ..
        }
    )));
}

#[gpui::test]
fn ready_host_messages_preserve_order_and_only_publish_badge_count_changes(
    cx: &mut TestAppContext,
) {
    let visible = session("visible");
    let mut target = session("attention");
    let mut gui = Gui::with_tabs(cx, &[visible, target.clone()]);
    let platform = Rc::new(RecordingPlatform::default());
    cx.update(|cx| cx.set_global(AppPlatform(platform.clone())));
    target.status = Some(ProgramStatus {
        state: ProgramState::Blocked,
        kind: None,
        app: None,
        title: None,
        message: None,
        progress: None,
        seen: false,
    });
    gui.host
        .send(HostMessage::SessionChanged(Box::new(target.clone())));
    target.pid += 1;
    gui.host
        .send(HostMessage::SessionChanged(Box::new(target.clone())));
    target.status.as_mut().unwrap().state = ProgramState::Error;
    gui.host
        .send(HostMessage::SessionChanged(Box::new(target.clone())));
    gui.host
        .send(HostMessage::SessionRemoved(target.id.clone()));
    gui.refresh();

    let calls = platform.0.borrow();
    let badge_counts: Vec<_> = calls
        .iter()
        .filter_map(|call| match call {
            PlatformCall::Badge(count) => Some(*count),
            _ => None,
        })
        .collect();
    assert_eq!(badge_counts, [1, 0]);
    let posted: Vec<_> = calls
        .iter()
        .filter_map(|call| match call {
            PlatformCall::Post(id, _, body) if id == &target.id => Some(body.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(posted.len(), 2, "{calls:?}");
    assert_ne!(posted[0], posted[1]);
    assert!(matches!(calls.last(), Some(PlatformCall::Badge(0))));
}

#[gpui::test]
fn working_sessions_and_the_settings_checkbox_control_idle_sleep(cx: &mut TestAppContext) {
    let mut info = session("working");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let platform = Rc::new(RecordingPlatform::default());
    cx.update(|cx| cx.set_global(AppPlatform(platform.clone())));
    let calls = || {
        platform
            .0
            .borrow()
            .iter()
            .filter_map(|call| match call {
                PlatformCall::KeepAwake(active) => Some(*active),
                _ => None,
            })
            .collect::<Vec<_>>()
    };

    info.working = true;
    info.status = Some(ProgramStatus {
        state: ProgramState::Working,
        kind: None,
        app: None,
        title: None,
        message: None,
        progress: None,
        seen: false,
    });
    gui.feed(HostMessage::SessionChanged(Box::new(info.clone())));
    assert_eq!(calls(), [true]);
    info.status.as_mut().unwrap().state = ProgramState::Attention;
    gui.feed(HostMessage::SessionChanged(Box::new(info.clone())));
    assert_eq!(calls(), [true]);
    info.working = false;
    gui.feed(HostMessage::SessionChanged(Box::new(info.clone())));
    assert_eq!(calls(), [true, false]);
    gui.requests();
    info.status.as_mut().unwrap().state = ProgramState::Done;
    gui.feed(HostMessage::SessionChanged(Box::new(info.clone())));
    assert!(gui.requests().contains(&ClientMessage::MarkSeen {
        session: info.id.clone(),
    }));
    assert_eq!(calls(), [true, false]);

    info.working = true;
    info.status.as_mut().unwrap().state = ProgramState::Attention;
    gui.feed(HostMessage::Sessions(vec![info.clone()]));
    assert_eq!(calls(), [true, false, true]);
    let settings_handle = open_settings_window(cx);
    let mut settings = VisualTestContext::from_window(settings_handle, cx);
    scroll_settings_to_bottom(&mut settings);
    let toggle = |settings: &mut VisualTestContext| {
        let point = settings
            .debug_bounds("keep-awake-while-working")
            .unwrap()
            .center();
        settings.simulate_mouse_move(point, None, Modifiers::none());
        settings.simulate_click(point, Modifiers::none());
        settings.run_until_parked();
        settings.update(|window, cx| window.simulate_next_frame(cx));
    };
    toggle(&mut settings);
    assert_eq!(calls(), [true, false, true, false]);
    let Loaded::Saved(saved) = Settings::load(&gui.state.0.join("settings.json")).unwrap() else {
        panic!("the keep-awake setting should be saved");
    };
    assert!(!saved.keep_awake_while_working);
    toggle(&mut settings);
    assert_eq!(calls(), [true, false, true, false, true]);

    gui.feed(HostMessage::Sessions(vec![]));
    assert_eq!(calls(), [true, false, true, false, true, false]);
    gui.feed(HostMessage::Sessions(vec![info]));
    cx.quit();
    assert_eq!(
        calls(),
        [true, false, true, false, true, false, true, false]
    );
}

#[gpui::test]
fn an_older_find_result_cannot_replace_the_newer_query_or_its_highlight(cx: &mut TestAppContext) {
    let info = session("find-results");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    let match_cell = gui.cell(1, 0, grid);
    let mut frame = Gui::terminal_frame(&info.id, grid, Mode::empty(), false, None, &[("ab", &[])]);
    gui.feed_frame(frame.clone());
    gui.window.simulate_keystrokes("cmd-f a");
    gui.refresh();
    gui.window.simulate_keystrokes("b");
    gui.refresh();
    let queries: Vec<_> = gui
        .requests()
        .into_iter()
        .filter_map(|request| match request {
            ClientMessage::Find {
                session,
                query,
                step: FindStep::Refine,
            } if session == info.id => Some(query),
            _ => None,
        })
        .collect();
    assert_eq!(queries, ["a", "ab"]);

    gui.host.send(HostMessage::FindResult {
        session: info.id.clone(),
        found: false,
    });
    gui.window.run_until_parked();
    assert_eq!(
        gui.window
            .update(|window, cx| window.simulate_next_frame(cx)),
        0
    );
    frame.full = false;
    frame.lines.clear();
    frame.selection = Some(SelectionSpan {
        start: (0, 0),
        end: (0, 1),
    });
    frame.has_selection = true;
    gui.host.send(HostMessage::FindResult {
        session: info.id,
        found: true,
    });
    gui.feed_frame(frame);
    gui.window.update(|window, _| {
        let point = match_cell.scale(window.scale_factor());
        assert!(window.painted_quads().iter().any(|quad| {
            quad.background == hsla(Appearance::Dark.theme().selection).into()
                && quad.bounds.contains(&point)
        }));
    });
}

#[gpui::test]
fn ordered_frames_keep_unchanged_rows_and_update_selection_and_link_hover(cx: &mut TestAppContext) {
    let info = session("frame-deltas");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    let mut initial = Gui::terminal_frame(
        &info.id,
        grid,
        Mode::empty(),
        false,
        None,
        &[("https://example.com", &[]), ("abc", &[]), ("outside", &[])],
    );
    let old_color = 0x489063;
    let new_color = 0x787dda;
    initial.styles[0].bg = Some(old_color);
    initial.cursor = Some(Cursor {
        row: 0,
        col: 0,
        visible_shape: Some(CursorShape::Block),
    });
    gui.feed_frame(initial.clone());
    let row = [
        gui.cell(4, 0, grid),
        gui.cell(2, 1, grid),
        gui.cell(3, 2, grid),
    ];
    let selection = gui.cell(1, 1, grid);
    let cursor = gui.cell(0, 1, grid);
    gui.window
        .simulate_mouse_move(row[0], None, Modifiers::none());
    gui.refresh();
    assert!(gui.window.debug_bounds("terminal-link-hover").is_some());

    let mut metadata = initial;
    metadata.full = false;
    let mut changed_row = metadata.lines.remove(1);
    metadata.lines.clear();
    metadata.mode = Mode::BRACKETED_PASTE;
    metadata.history_size += 1;
    gui.host.send_frame(metadata.clone());

    let mut delta = metadata;
    delta.styles[0].bg = Some(new_color);
    changed_row.cells[0].ch = 'X';
    delta.lines.push(changed_row);
    delta.selection = Some(SelectionSpan {
        start: (1, 1),
        end: (1, 1),
    });
    delta.has_selection = true;
    delta.cursor.as_mut().unwrap().row = 1;
    gui.host.send_frame(delta);
    gui.refresh();
    assert!(gui.window.debug_bounds("terminal-link-hover").is_some());

    gui.window.update(|window, _| {
        let scale = window.scale_factor();
        let quads = window.painted_quads();
        let painted = |point: Point<Pixels>, color| {
            quads.iter().any(|quad| {
                quad.background == hsla(color).into() && quad.bounds.contains(&point.scale(scale))
            })
        };
        let theme = Appearance::Dark.theme();
        assert!(painted(row[0], old_color));
        assert!(painted(row[1], new_color));
        assert!(painted(row[2], old_color));
        assert!(painted(selection, theme.selection));
        assert!(painted(cursor, theme.cursor));
    });
}

#[gpui::test]
fn focused_terminal_routes_text_and_special_keys_in_legacy_and_kitty_modes(
    cx: &mut TestAppContext,
) {
    let info = session("keyboard");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let grid = gui.attachment(&info.id);
    for (mode, expected) in [
        (Mode::empty(), [b"a".as_slice(), b"\x1b[A", b"\x7f", b"\r"]),
        (
            Mode::DISAMBIGUATE_ESC_CODES | Mode::REPORT_ALL_KEYS_AS_ESC | Mode::REPORT_EVENT_TYPES,
            [b"\x1b[97u".as_slice(), b"\x1b[A", b"\x1b[127u", b"\x1b[13u"],
        ),
    ] {
        gui.frame(&info.id, grid, mode, false);
        gui.window.simulate_input("a");
        gui.window.simulate_keystrokes("up backspace enter");
        let messages: Vec<_> = gui
            .requests()
            .into_iter()
            .filter(|message| matches!(message, ClientMessage::Input { .. }))
            .collect();
        assert_eq!(messages, expected.map(|bytes| input(&info.id, bytes)));
    }
    gui.window.simulate_event(KeyUpEvent {
        keystroke: Keystroke::parse("enter").unwrap(),
    });
    assert_eq!(gui.terminal_requests(), [input(&info.id, b"\x1b[13;1:3u")]);
}

#[gpui::test]
fn sidebar_edge_drag_resizes_the_pane_and_keeps_its_width_when_toggled(cx: &mut TestAppContext) {
    let main = session("main");
    let state = StateDir::new();
    let mut workspace = state.load_layout();
    assign_saved_sessions(&mut workspace, &[(TabId(1), &main.id)]);
    state.store_layout(&workspace);
    let mut gui = Gui::open(cx, state, true);
    gui.feed(HostMessage::Sessions(vec![main.clone()]));
    let initial_grid = gui.attachment(&main.id);
    let list = gui.bounds("sidebar-sessions");
    let pane = gui.bounds("pane-body-1");
    let handle = gui.bounds("sidebar-resize-edge");
    assert_eq!(handle.size.width, px(DIVIDER_THICKNESS));
    let start = handle.center();
    let end = start + point(px(70.), px(0.));
    gui.window
        .simulate_mouse_move(start, None, Modifiers::none());
    gui.window
        .simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    gui.window
        .simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
    gui.refresh();
    let resized = gui.bounds("sidebar-sessions");
    assert_eq!(resized.size.width, list.size.width + px(70.));
    assert_eq!(
        gui.bounds("pane-body-1").size.width,
        pane.size.width - px(70.)
    );
    let requests = gui.requests();
    assert!(matches!(
        requests.as_slice(),
        [ClientMessage::Resize { session, size }] if *session == main.id && size.cols < initial_grid.cols
    ));
    gui.window
        .simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
    gui.refresh();
    assert_eq!(gui.requests(), []);
    gui.advance_clock(SAVE_DELAY);
    assert_eq!(gui.state.load_layout().sidebar_width(1200.), 310.);

    gui.click("status-sidebar");
    assert!(gui.window.debug_bounds("sidebar-resize-edge").is_none());
    assert!(gui.bounds("pane-body-1").size.width > pane.size.width);
    gui.click("status-sidebar");
    assert_eq!(gui.bounds("sidebar-sessions"), resized);

    for (delta, width) in [(-250., MIN_SIDEBAR_WIDTH), (600., MAX_SIDEBAR_WIDTH)] {
        let start = gui.bounds("sidebar-resize-edge").center();
        gui.drag(start, start + point(px(delta), px(0.)));
        assert_eq!(gui.bounds("sidebar-resize-edge").right(), px(width));
    }
    gui.window.simulate_resize(size(px(480.), px(720.)));
    gui.refresh();
    assert_eq!(
        gui.bounds("sidebar-resize-edge").right(),
        px(480. - MIN_PANE_WIDTH)
    );
    assert_eq!(
        gui.bounds("pane-body-1").size.width,
        px(MIN_PANE_WIDTH) - 2. * crate::geometry::PANE_BORDER
    );
    gui.window.simulate_resize(size(px(1200.), px(720.)));
    gui.refresh();
    assert_eq!(
        gui.bounds("sidebar-resize-edge").right(),
        px(MAX_SIDEBAR_WIDTH)
    );
}

#[gpui::test]
fn status_line_controls_toggle_sidebar_and_floating_pane(cx: &mut TestAppContext) {
    let mut gui = Gui::with_tabs(cx, &[session("main")]);
    gui.bounds("sidebar-sessions");
    gui.click("status-sidebar");
    assert!(gui.window.debug_bounds("sidebar-sessions").is_none());
    gui.click("status-sidebar");
    gui.bounds("sidebar-sessions");

    assert!(gui.window.debug_bounds("floating-pane").is_none());
    gui.requests();
    gui.click("status-floating");
    gui.bounds("floating-pane");
    let requests = gui.requests();
    let creates: Vec<_> = requests
        .iter()
        .filter_map(|request| match request {
            ClientMessage::Create { session, cwd, .. } => Some((session, cwd)),
            _ => None,
        })
        .collect();
    let [(floating, cwd)] = creates.as_slice() else {
        panic!("expected one floating shell request, got {requests:?}");
    };
    assert_eq!(cwd.as_path(), Path::new(START));
    gui.feed(HostMessage::Created {
        session: (*floating).clone(),
        result: Ok(()),
    });
    gui.attachment(floating);
    assert!(
        gui.bounds("status-floating")
            .contains(&gui.bounds("label-1").center())
    );

    gui.window.simulate_keystrokes("cmd-t");
    gui.refresh();
    let requests = gui.requests();
    let creates: Vec<_> = requests
        .iter()
        .filter_map(|request| match request {
            ClientMessage::Create { session, .. } => Some(session),
            _ => None,
        })
        .collect();
    let [floating] = creates.as_slice() else {
        panic!("expected one new floating tab, got {requests:?}");
    };
    gui.feed(HostMessage::Created {
        session: (*floating).clone(),
        result: Ok(()),
    });
    gui.attachment(floating);
    gui.bounds("tab-2");
    gui.bounds("tab-3");
    assert!(
        gui.bounds("status-floating")
            .contains(&gui.bounds("label-2").center())
    );
    assert!(gui.window.debug_bounds("label-1").is_none());

    gui.click("status-floating");
    assert!(gui.window.debug_bounds("floating-pane").is_none());
    assert!(
        gui.bounds("status-floating")
            .contains(&gui.bounds("label-2").center())
    );
    assert!(gui.requests().iter().any(|request| matches!(request,
        ClientMessage::PauseFrames { session, .. } if session == *floating
    )));
    gui.click("status-floating");
    gui.bounds("floating-pane");
    let requests = gui.requests();
    assert!(requests.iter().any(|request| matches!(request,
        ClientMessage::Attach { session, .. } if session == *floating
    )));
    assert!(
        !requests
            .iter()
            .any(|request| matches!(request, ClientMessage::Create { .. }))
    );
}

#[gpui::test]
fn pane_focus_keys_include_the_visible_floating_pane_last(cx: &mut TestAppContext) {
    let first = session("first");
    let second = session("second");
    let mut gui = Gui::with_split(cx, &first, &second);
    gui.click("status-floating");
    gui.bounds("floating-pane");
    let focused = |gui: &mut Gui| {
        gui.window.update(|window, cx| {
            let root = window.root::<Root>().unwrap().unwrap();
            [1, 2, 3].into_iter().find(|id| {
                let pane = root.read(cx).pane_terminal(PaneId(*id)).read(cx);
                gpui::Focusable::focus_handle(pane, cx).is_focused(window)
            })
        })
    };
    assert_eq!(focused(&mut gui), Some(3));
    for (keys, pane) in [("cmd-]", 1), ("cmd-]", 2), ("cmd-]", 3), ("cmd-[", 2)] {
        gui.window.simulate_keystrokes(keys);
        gui.refresh();
        assert_eq!(focused(&mut gui), Some(pane), "after {keys}");
    }

    gui.click("status-floating");
    assert!(gui.window.debug_bounds("floating-pane").is_none());
    gui.window.simulate_keystrokes("cmd-]");
    gui.refresh();
    assert_eq!(focused(&mut gui), Some(1));
    gui.window.simulate_keystrokes("cmd-[");
    gui.refresh();
    assert_eq!(focused(&mut gui), Some(2));
}

#[gpui::test]
fn floating_pane_keeps_hide_in_the_tab_bar_and_find_at_the_terminal_top(cx: &mut TestAppContext) {
    let mut gui = Gui::with_tabs(cx, &[session("main")]);
    gui.click("status-floating");
    let frame = gui.bounds("floating-pane");
    let bar = gui.bounds("tab-bar-2");
    let body = gui.bounds("pane-body-2");
    let tab = gui.bounds("tab-2");
    let new_tab = gui.bounds("new-tab-2");
    let move_area = gui.bounds("floating-move-area");
    let hide = gui.bounds("floating-hide");
    assert_eq!(
        tab.top(),
        frame.top() + crate::geometry::FLOATING_RESIZE_EDGE
    );
    assert_eq!(bar.top(), frame.top() + crate::geometry::PANE_BORDER);
    assert_eq!(bar.bottom(), body.top());
    for item in [tab, new_tab, hide] {
        assert_eq!(bar.intersect(&item), item);
        assert!((item.center().y - tab.center().y).abs() <= px(1.));
    }
    assert!(tab.right() <= new_tab.left());
    assert!(new_tab.right() <= move_area.left());
    assert!(move_area.size.width >= px(32.));
    assert!(move_area.right() <= hide.left());
    assert_eq!(
        frame.right() - hide.right(),
        crate::geometry::FLOATING_RESIZE_EDGE
    );
    for removed in [
        "pane-controls-2",
        "floating-zoom",
        "split-right-2",
        "split-down-2",
    ] {
        assert!(gui.window.debug_bounds(removed).is_none(), "{removed}");
    }

    gui.window.simulate_keystrokes("cmd-f");
    gui.refresh();
    let find = gui.bounds("find-bar-2");
    assert_eq!(find.top(), body.top() + px(4.));
    assert_eq!(find.right(), body.right() - px(4.));
    assert_eq!(body.intersect(&find), find);

    let platform = Rc::new(RecordingPlatform::default());
    cx.update(|cx| cx.set_global(AppPlatform(platform.clone())));
    gui.drag(hide.center(), hide.center() - point(px(45.), px(35.)));
    assert_eq!(gui.bounds("floating-pane"), frame);
    assert!(platform.0.borrow().is_empty());

    gui.click("new-tab-2");
    assert!(bar.contains(&gui.bounds("tab-3").center()));
    gui.click("floating-hide");
    assert!(gui.window.debug_bounds("floating-pane").is_none());
}

#[gpui::test]
fn floating_pane_moves_and_resizes_to_the_window_body_edges(cx: &mut TestAppContext) {
    let mut gui = Gui::with_tabs(cx, &[session("main")]);
    let sidebar = gui.bounds("sidebar-sessions");
    let top = gui.bounds("tab-bar-1").top() - crate::geometry::PANE_BORDER;
    let status = gui.bounds("status-line");
    gui.click("status-floating");
    let frame = gui.bounds("floating-pane");
    let handle = gui.bounds("floating-move-area").center();
    gui.drag(handle, point(status.left() - px(40.), top - px(40.)));
    let moved = gui.bounds("floating-pane");
    assert_eq!(moved.origin, point(status.left(), top));
    assert_eq!(moved.size, frame.size);
    assert!(moved.right() <= status.right() && moved.bottom() <= status.top());
    assert!(moved.contains(&point(sidebar.center().x, sidebar.top() + px(20.))));

    let handle = gui.bounds("floating-move-area").center();
    gui.drag(handle, handle + point(px(300.), px(0.)));
    let frame = gui.bounds("floating-pane");
    let left_edge = point(frame.left() + px(2.), frame.center().y);
    gui.drag(left_edge, point(status.left() - px(40.), left_edge.y));
    let resized = gui.bounds("floating-pane");
    assert_eq!(resized.left(), status.left());
    assert_eq!(resized.right(), frame.right());
}

#[gpui::test]
fn floating_pane_maximizes_over_the_sidebar(cx: &mut TestAppContext) {
    let mut gui = Gui::with_tabs(cx, &[session("main")]);
    gui.bounds("sidebar-sessions");
    let top = gui.bounds("tab-bar-1").top() - crate::geometry::PANE_BORDER;
    let status = gui.bounds("status-line");
    gui.click("status-floating");
    let frame = gui.bounds("floating-pane");
    gui.window.simulate_keystrokes("cmd-shift-enter");
    gui.refresh();
    let maximized = gui.bounds("floating-pane");
    assert_eq!(
        maximized,
        Bounds::from_corners(
            point(status.left(), top),
            point(status.right(), status.top())
        )
    );

    let from = gui.bounds("floating-move-area").center();
    gui.drag(from, from + point(px(40.), px(30.)));
    assert_eq!(gui.bounds("floating-pane"), maximized);
    gui.window.simulate_keystrokes("cmd-shift-enter");
    gui.refresh();
    assert_eq!(gui.bounds("floating-pane"), frame);
}

#[gpui::test]
fn floating_pane_blocks_clicks_on_covered_sidebar_rows(cx: &mut TestAppContext) {
    let main = repository_session("main");
    let uncovered = repository_session("a-uncovered");
    let covered = repository_session("b-covered");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&main));
    gui.feed(HostMessage::Sessions(vec![
        main,
        uncovered.clone(),
        covered.clone(),
    ]));
    let covered_row = gui.bounds("session-b-covered");
    let uncovered_row = gui.bounds("session-a-uncovered");
    gui.click("status-floating");
    let frame = gui.bounds("floating-pane");
    let handle = gui.bounds("floating-move-area").center();
    gui.drag(
        handle,
        handle + point(-frame.left(), covered_row.top() - px(30.) - frame.top()),
    );

    gui.requests();
    gui.click_at(covered_row.center());
    assert!(!gui.requests().iter().any(|request| {
        matches!(request, ClientMessage::Attach { session, .. } if session == &covered.id)
    }));
    assert!(gui.bounds("pane-body-2").contains(&covered_row.center()));
    assert!(
        !gui.bounds("floating-pane")
            .contains(&uncovered_row.center())
    );
    gui.click_at(uncovered_row.center());
    gui.attachment(&uncovered.id);
}

#[gpui::test]
fn floating_pane_bounds_stay_the_same_when_the_sidebar_is_resized_or_toggled(
    cx: &mut TestAppContext,
) {
    let mut gui = Gui::with_tabs(cx, &[session("main")]);
    gui.bounds("sidebar-sessions");
    gui.click("status-floating");
    let frame = gui.bounds("floating-pane");

    let edge = gui.bounds("sidebar-resize-edge");
    gui.drag(edge.center(), edge.center() + point(px(70.), px(0.)));
    assert_eq!(
        gui.bounds("sidebar-resize-edge").right(),
        edge.right() + px(70.)
    );
    assert_eq!(gui.bounds("floating-pane"), frame);

    gui.click("status-sidebar");
    assert!(gui.window.debug_bounds("sidebar-sessions").is_none());
    assert_eq!(gui.bounds("floating-pane"), frame);

    gui.click("status-sidebar");
    gui.bounds("sidebar-sessions");
    assert_eq!(gui.bounds("floating-pane"), frame);
}

#[gpui::test]
fn tab_overflow_shows_the_hidden_edges_and_accepts_both_wheel_axes(cx: &mut TestAppContext) {
    let sessions = ["one", "two", "three", "four", "five", "six"].map(session);
    let mut gui = Gui::with_tabs(cx, &sessions);
    gui.window.simulate_resize(size(px(1440.), px(720.)));
    gui.refresh();
    for selector in [
        "tab-list-1",
        "tab-fade-left-1",
        "tab-fade-right-1",
        "tab-position-1",
    ] {
        assert!(gui.window.debug_bounds(selector).is_none(), "{selector}");
    }

    gui.window.simulate_resize(size(px(640.), px(720.)));
    gui.refresh();
    let strip = gui.bounds("tab-strip-1");
    let button = gui.bounds("tab-list-1");
    let plus = gui.bounds("new-tab-1");
    assert!(strip.right() <= button.left() && button.right() <= plus.left());
    assert!(button.size.width >= px(26.) && button.size.height >= px(26.));
    assert_eq!(gui.bounds("tab-fade-right-1").right(), strip.right());
    assert!(gui.window.debug_bounds("tab-fade-left-1").is_none());
    assert!(gui.window.debug_bounds("tab-position-1").is_none());

    let first = gui.bounds("tab-1");
    gui.wheel_over("tab-strip-1", ScrollDelta::Lines(point(0., -4.)));
    assert!(gui.bounds("tab-1").left() < first.left());
    assert_eq!(gui.bounds("tab-fade-left-1").left(), strip.left());
    gui.bounds("tab-fade-right-1");

    gui.wheel_over(
        "tab-strip-1",
        ScrollDelta::Pixels(point(px(-2000.), px(0.))),
    );
    gui.assert_tab_revealed("tab-strip-1", "tab-6");
    gui.bounds("tab-fade-left-1");
    assert!(gui.window.debug_bounds("tab-fade-right-1").is_none());
    assert_eq!(gui.terminal_requests(), []);

    gui.window.simulate_resize(size(px(1440.), px(720.)));
    gui.refresh();
    for selector in [
        "tab-list-1",
        "tab-fade-left-1",
        "tab-fade-right-1",
        "tab-position-1",
    ] {
        assert!(gui.window.debug_bounds(selector).is_none(), "{selector}");
    }
    gui.assert_tab_revealed("tab-strip-1", "tab-1");
    gui.assert_tab_revealed("tab-strip-1", "tab-6");
}

#[gpui::test]
fn tab_list_attention_follows_a_hidden_tab_and_menu_selection_reveals_it(cx: &mut TestAppContext) {
    let mut sessions = ["one", "two", "three", "four", "five", "six"].map(session);
    sessions[4].cwd = Some("/gui/repo1".into());
    sessions[4].process = Some("claude".into());
    sessions[4].agent_program = Some(AgentProgram::Claude);
    sessions[5].cwd = Some("/gui/repo1".into());
    sessions[5].process = Some("codex".into());
    let mut gui = Gui::with_tabs(cx, &sessions);
    gui.window.simulate_resize(size(px(640.), px(720.)));
    gui.refresh();
    let last = &mut sessions[5];
    let strip = gui.bounds("tab-strip-1");
    assert!(strip.right() <= gui.bounds("tab-6").left());
    assert!(gui.window.debug_bounds("tab-list-attention-1").is_none());

    for state in [
        ProgramState::Blocked,
        ProgramState::Done,
        ProgramState::Error,
        ProgramState::Attention,
    ] {
        last.status = Some(ProgramStatus {
            state,
            kind: None,
            app: Some("codex".into()),
            title: None,
            message: None,
            progress: None,
            seen: false,
        });
        gui.feed(HostMessage::SessionChanged(Box::new(last.clone())));
        let dot = gui.bounds("tab-list-attention-1");
        assert!(gui.bounds("tab-list-1").contains(&dot.center()));
        gui.wheel_over("tab-strip-1", ScrollDelta::Lines(point(0., -200.)));
        gui.assert_tab_revealed("tab-strip-1", "tab-6");
        assert!(gui.window.debug_bounds("tab-list-attention-1").is_none());
        gui.wheel_over("tab-strip-1", ScrollDelta::Lines(point(0., 200.)));
    }

    gui.click("tab-list-1");
    let menu = gui.bounds("context-menu");
    let mut previous = menu.top();
    for item in [
        "tab-list-item-1",
        "tab-list-item-2",
        "tab-list-item-3",
        "tab-list-item-4",
        "tab-list-item-5",
        "tab-list-item-6",
    ] {
        let bounds = gui.bounds(item);
        assert!(menu.contains(&bounds.center()) && bounds.center().y > previous);
        previous = bounds.center().y;
    }
    for (item, label) in [
        ("tab-list-item-5", "tab-list-agent-5"),
        ("tab-list-item-6", "label-codex"),
        ("tab-list-item-6", "label-repo1"),
    ] {
        assert!(gui.bounds(item).contains(&gui.bounds(label).center()));
    }
    assert!(gui.window.debug_bounds("label-claude").is_none());
    gui.bounds("tab-list-active-1");
    gui.bounds("tab-list-status-6");
    assert!(gui.window.debug_bounds("tab-list-active-6").is_none());

    gui.requests();
    gui.click("tab-list-item-6");
    gui.attachment(&last.id);
    assert!(gui.window.debug_bounds("context-menu").is_none());
    gui.assert_tab_revealed("tab-strip-1", "tab-6");
    gui.assert_tab_revealed("tab-strip-1", "close-tab-6");
    assert!(gui.window.debug_bounds("tab-list-attention-1").is_none());

    gui.window.simulate_keystrokes("cmd-2");
    gui.refresh();
    gui.assert_tab_revealed("tab-strip-1", "tab-2");
    gui.click("session-six");
    gui.assert_tab_revealed("tab-strip-1", "tab-6");
}

#[gpui::test]
fn split_pane_controls_float_over_the_terminal_above_the_find_bar(cx: &mut TestAppContext) {
    let sessions = [
        "one", "two", "three", "four", "five", "six", "seven", "eight",
    ]
    .map(session);
    let mut gui = Gui::with_tabs(cx, &sessions);
    let bar = gui.bounds("tab-bar-1");
    let body = gui.bounds("pane-body-1");
    let new_tab = gui.bounds("new-tab-1");
    let controls = gui.bounds("pane-controls-1");
    gui.bounds("tab-list-1");
    assert!(gui.bounds("tab-strip-1").right() <= gui.bounds("tab-list-1").left());
    assert!(bar.right() - new_tab.right() <= px(TAB_BAR_PADDING + 1.));
    assert_eq!(body.intersect(&controls), controls);
    assert!((controls.right() - (body.right() - px(4.))).abs() <= px(1.));
    assert!((controls.top() - (body.top() + px(4.))).abs() <= px(1.));
    let [right, down] = ["split-right-1", "split-down-1"].map(|selector| gui.bounds(selector));
    assert!(gui.window.debug_bounds("zoom-1").is_none());
    assert_eq!(controls, right.union(&down));
    assert_eq!(down.left() - right.right(), px(2.));
    assert_eq!(right.top(), body.top() + px(4.));
    assert_eq!(down.top(), right.top());
    assert_eq!(down.right(), body.right() - px(4.));
    for button in [right, down] {
        assert_eq!(button.size, size(px(19.), px(19.)));
        assert!(!bar.intersects(&button));
    }
    gui.window.update(|window, cx| {
        let scale = window.scale_factor();
        let painted = window.painted_quads();
        let background = hsla(appearance::theme(cx).terminal_background).into();
        let controls = controls.scale(scale);
        let buttons = [right.scale(scale), down.scale(scale)];
        let quads: Vec<_> = painted
            .iter()
            .filter(|quad| {
                !quad.bounds.is_empty()
                    && controls.intersect(&quad.bounds) == quad.bounds
                    && (!quad.background.is_transparent()
                        || (!quad.border_color.is_transparent()
                            && quad.border_widths != Default::default()))
            })
            .collect();
        for quad in &quads {
            assert!(buttons.contains(&quad.bounds), "{quad:?}");
            assert_eq!(quad.background, background);
            assert_eq!(quad.border_widths, Default::default());
        }
        let corners = gpui::Corners::all(gpui::ScaledPixels(4. * scale));
        for bounds in buttons {
            assert!(
                quads
                    .iter()
                    .any(|quad| quad.bounds == bounds && quad.corner_radii == corners)
            );
        }
    });

    gui.window.simulate_keystrokes("cmd-f");
    gui.refresh();
    let find_bar = gui.bounds("find-bar-1");
    assert_eq!(find_bar.top(), controls.bottom() + px(4.));
    assert_eq!(find_bar.right(), controls.right());
    assert_eq!(body.intersect(&find_bar), find_bar);

    gui.click("split-right-1");
    gui.bounds("pane-body-2");
    gui.window.simulate_keystrokes("cmd-shift-enter");
    gui.refresh();
    assert!(gui.window.debug_bounds("pane-body-1").is_none());
    gui.window.simulate_keystrokes("cmd-shift-enter");
    gui.refresh();
    gui.bounds("pane-body-1");
}

#[gpui::test]
fn split_pane_icons_paint_on_device_pixels() {
    let (paint, mut cx) = PaintTracking::with_test_context();
    let mut gui = Gui::with_split(&mut cx, &session("left"), &session("right"));
    for scale in [1., 2.] {
        gui.window
            .update(|window, _| window.set_scale_factor(scale));
        gui.refresh();
        for selector in [
            "split-right-1",
            "split-down-1",
            "split-right-2",
            "split-down-2",
        ] {
            let button = gui.bounds(selector).scale(scale);
            let glyph_size = gpui::ScaledPixels(13. * scale);
            let expected = Bounds::new(
                (button.origin + point(px(3.), px(3.)).scale(scale)).map(|p| p.round()),
                size(glyph_size, glyph_size),
            );
            let sprites = paint.visible_sprites(&mut gui, selector);
            let bounds: Vec<_> = sprites.iter().map(|sprite| sprite.bounds).collect();
            assert_eq!(bounds, [expected], "{selector} at {scale}x");
        }
    }
}

#[gpui::test]
fn narrow_split_keeps_tab_bar_controls_separate(cx: &mut TestAppContext) {
    let sessions = ["one", "two", "three"].map(session);
    let mut gui = Gui::with_tabs(cx, &sessions);
    gui.click("split-right-1");
    gui.window.simulate_resize(size(px(480.), px(720.)));
    gui.refresh();

    gui.bounds("sidebar-sessions");
    let left = gui.bounds("pane-body-1");
    let right = gui.bounds("pane-body-2");
    assert!(left.right() < right.left());
    assert!((left.size.width - right.size.width).abs() <= px(DIVIDER_THICKNESS + 1.));

    let controls = ["tab-list-1", "new-tab-1", "split-right-1", "split-down-1"]
        .map(|selector| gui.bounds(selector));
    for (index, control) in controls.iter().enumerate() {
        let minimum = if index < 2 { px(26.) } else { px(19.) };
        assert!(control.size.width >= minimum && control.size.height >= minimum);
        for other in &controls[..index] {
            assert!(!control.intersects(other), "{control:?} overlaps {other:?}");
        }
    }
    let bar = gui.bounds("tab-bar-1");
    for control in &controls[2..] {
        assert!(control.top() >= bar.bottom());
    }
    gui.click("tab-list-1");
    gui.bounds("tab-list-item-3");
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn divider_minimum_keeps_tab_and_find_controls_visible(cx: &mut TestAppContext) {
    let mut cx = TestAppContext::build_with_text_system(
        cx.dispatcher.clone(),
        cx.test_function_name(),
        settings::tests::mac_text_system(),
    );
    let sessions = [session("one"), session("two")];
    let mut gui = Gui::with_tabs(&mut cx, &sessions);
    gui.click("split-right-1");
    gui.click("tab-1");
    gui.window.simulate_keystrokes("cmd-f");
    gui.refresh();

    let left = gui.bounds("pane-body-1");
    let right = gui.bounds("pane-body-2");
    let divider = point((left.right() + right.left()) / 2., left.center().y);
    gui.drag(divider, point(left.left() + px(100.), divider.y));

    gui.window.simulate_keystrokes("z");
    gui.refresh();
    assert!(gui.requests().into_iter().any(|request| matches!(
        request,
        ClientMessage::Find { session, query, step: FindStep::Refine }
            if session == sessions[0].id && query == "z"
    )));
    gui.feed(HostMessage::FindResult {
        session: sessions[0].id.clone(),
        found: false,
    });

    let bar = gui.bounds("tab-bar-1");
    assert_eq!(bar.size.width + crate::geometry::PANE_BORDER * 2., px(259.));
    gui.assert_tab_revealed("tab-strip-1", "tab-1");
    gui.assert_tab_revealed("tab-1", "close-tab-1");
    for control in ["tab-1", "tab-list-1", "new-tab-1"] {
        let bounds = gui.bounds(control);
        assert_eq!(bar.intersect(&bounds), bounds, "{control}: {bar:?}");
    }

    let body = gui.bounds("pane-body-1");
    let find_bar = gui.bounds("find-bar-1");
    let controls = gui.bounds("pane-controls-1");
    assert_eq!(body.intersect(&controls), controls);
    assert!(controls.bottom() <= find_bar.top());
    for control in ["split-right-1", "split-down-1"] {
        let bounds = gui.bounds(control);
        assert_eq!(
            controls.intersect(&bounds),
            bounds,
            "{control}: {controls:?}"
        );
    }
    let label = gui.bounds("find-not-found-1");
    let buttons =
        ["find-next-1", "find-previous-1", "find-close-1"].map(|selector| gui.bounds(selector));
    gui.window.update(|window, cx| {
        let theme = appearance::theme(cx);
        let message = "Not found";
        let style = gpui::TextStyle {
            font_family: ".SystemUIFont".into(),
            ..Default::default()
        };
        let text_width = window
            .text_system()
            .shape_line(
                message.into(),
                px(12.),
                &[style.to_run(message.len())],
                None,
            )
            .width;
        assert!(
            label.size.width >= text_width,
            "Not found spans {:?}, but its shaped text needs {text_width:?}",
            label.size.width
        );
        let scale = window.scale_factor();
        let body = body.scale(scale);
        let find_bar = find_bar.inset(px(1.)).scale(scale);
        let field = window
            .painted_quads()
            .into_iter()
            .find(|quad| {
                quad.background == hsla(theme.terminal_background).into()
                    && find_bar.intersect(&quad.bounds) == quad.bounds
            })
            .expect("the find field should be painted inside the pane body");
        for bounds in [field.bounds, label.scale(scale)]
            .into_iter()
            .chain(buttons.map(|b| b.scale(scale)))
        {
            assert_eq!(body.intersect(&bounds), bounds);
            assert_eq!(find_bar.intersect(&bounds), bounds);
        }
    });

    gui.click("status-floating");
    let frame = gui.bounds("floating-pane");
    let edge = point(frame.right() - px(2.), frame.center().y);
    assert!(frame.size.width > px(360.));
    gui.drag(edge, edge - point(frame.size.width / 2., px(0.)));
    assert_eq!(gui.bounds("floating-pane").size.width, px(360.));
    drop(gui);
    cx.quit();
}

#[gpui::test]
fn tab_list_shows_different_tab_names_for_the_same_long_program(cx: &mut TestAppContext) {
    let state = StateDir::new();
    let mut workspace = state.load_layout();
    let mut sessions = ["one", "two"].map(session);
    for session in &mut sessions {
        session.process = Some("a-very-long-program-name-shared-by-both-tabs-in-this-pane".into());
    }
    workspace.add_tab(
        Some(PaneId(1)),
        sessions[1].id.clone(),
        None,
        TabState::Live,
    );
    workspace.rename_tab(TabId(1), "First task");
    workspace.rename_tab(TabId(2), "Second task");
    assign_saved_sessions(&mut workspace, &[(TabId(1), &sessions[0].id)]);
    state.store_layout(&workspace);

    let mut gui = Gui::open(cx, state, false);
    gui.feed(HostMessage::Sessions(sessions.to_vec()));
    gui.window.simulate_resize(size(px(480.), px(720.)));
    gui.refresh();
    gui.click("tab-list-1");

    gui.assert_tab_revealed("tab-list-item-1", "label-First task");
    gui.assert_tab_revealed("tab-list-item-2", "label-Second task");
}

#[gpui::test]
fn secondary_click_opens_the_menu_for_a_tab_scrolled_into_view(cx: &mut TestAppContext) {
    let sessions = ["one", "two", "three", "four", "five", "six"].map(session);
    let mut gui = Gui::with_tabs(cx, &sessions);
    gui.window.simulate_resize(size(px(640.), px(720.)));
    gui.refresh();
    assert!(gui.bounds("tab-strip-1").right() <= gui.bounds("tab-6").left());
    gui.wheel_over("tab-strip-1", ScrollDelta::Lines(point(0., -200.)));
    gui.assert_tab_revealed("tab-strip-1", "tab-6");

    gui.requests();
    let position = gui.bounds("tab-6").center();
    gui.secondary_click(position);
    gui.bounds("context-menu-Rename Tab…");
    assert!(
        !gui.requests()
            .iter()
            .any(|message| matches!(message, ClientMessage::Attach { .. }))
    );
    gui.click("context-menu-Rename Tab…");
    gui.attachment(&sessions[5].id);
    gui.window.simulate_input("renamed");
    gui.window.simulate_keystrokes("enter");
    gui.refresh();
    assert!(
        gui.bounds("tab-6")
            .contains(&gui.bounds("label-renamed").center())
    );
}

#[gpui::test]
fn resizing_updates_attention_as_the_tab_enters_and_leaves_the_strip(cx: &mut TestAppContext) {
    let mut sessions = ["one", "two", "three", "four", "five", "six"].map(session);
    sessions[3].status = Some(ProgramStatus {
        state: ProgramState::Attention,
        kind: None,
        app: None,
        title: None,
        message: None,
        progress: None,
        seen: false,
    });
    let mut gui = Gui::with_tabs(cx, &sessions);
    for (width, visible) in [(640., false), (1000., true), (640., false)] {
        gui.window.simulate_resize(size(px(width), px(720.)));
        gui.refresh();
        let button = gui.bounds("tab-list-1");
        if visible {
            gui.assert_tab_revealed("tab-strip-1", "tab-4");
            assert!(gui.window.debug_bounds("tab-list-attention-1").is_none());
        } else {
            assert!(gui.bounds("tab-strip-1").right() <= gui.bounds("tab-4").left());
            assert!(button.contains(&gui.bounds("tab-list-attention-1").center()));
        }
    }
}

#[gpui::test]
fn tab_list_scrolls_to_entries_below_a_short_window(cx: &mut TestAppContext) {
    let sessions: [_; 18] = std::array::from_fn(|index| session(&format!("session-{index}")));
    let mut gui = Gui::with_tabs(cx, &sessions);
    gui.window.simulate_resize(size(px(640.), px(240.)));
    gui.refresh();

    gui.click("tab-list-1");
    let menu = gui.bounds("context-menu");
    assert!(menu.size.height <= px(240.));
    assert!(gui.bounds("tab-list-item-18").top() >= menu.bottom());
    gui.wheel_over("context-menu", ScrollDelta::Lines(point(0., -200.)));
    assert!(menu.contains(&gui.bounds("tab-list-item-18").center()));
    gui.requests();
    gui.click("tab-list-item-18");
    gui.attachment(&sessions[17].id);
    gui.assert_tab_revealed("tab-strip-1", "tab-18");
}

#[gpui::test]
fn floating_active_tab_fits_with_the_sidebar_at_minimum_window_width(cx: &mut TestAppContext) {
    let mut gui = Gui::with_tabs(cx, &[session("main")]);
    gui.window.simulate_resize(size(px(480.), px(720.)));
    gui.refresh();
    gui.bounds("sidebar-sessions");
    gui.click("status-floating");
    assert_eq!(gui.bounds("floating-pane").size.width, px(360.));

    gui.assert_tab_revealed("tab-strip-2", "tab-2");
    gui.assert_tab_revealed("tab-strip-2", "close-tab-2");
    assert!(gui.window.debug_bounds("tab-position-2").is_none());

    let handle = gui.bounds("floating-move-area");
    assert!(handle.size.width >= px(26.));
    let frame = gui.bounds("floating-pane");
    let delta = point(px(0.), px(-20.));
    gui.drag(handle.center(), handle.center() + delta);
    assert_eq!(gui.bounds("floating-pane"), frame + delta);

    gui.click("new-tab-2");
    gui.assert_tab_revealed("tab-strip-2", "tab-3");
    gui.assert_tab_revealed("tab-strip-2", "close-tab-3");
    gui.bounds("tab-list-2");
    gui.bounds("tab-fade-left-2");
    assert!(gui.window.debug_bounds("tab-position-2").is_none());
    assert!(gui.bounds("floating-move-area").size.width >= px(26.));
    let bar = gui.bounds("tab-bar-2");
    let hide = gui.bounds("floating-hide");
    for control in ["tab-3", "tab-list-2", "new-tab-2"] {
        let bounds = gui.bounds(control);
        assert_eq!(bar.intersect(&bounds), bounds);
        assert!(bounds.right() <= hide.left(), "{control}");
    }
    assert_eq!(bar.intersect(&hide), hide);
    assert_eq!(hide.size, size(px(26.), px(26.)));
    let position = point(hide.right() - px(2.), hide.top() + px(2.));
    gui.window
        .simulate_mouse_move(position, None, Modifiers::none());
    gui.window.simulate_click(position, Modifiers::none());
    gui.refresh();
    assert!(gui.window.debug_bounds("floating-pane").is_none());
}

#[gpui::test]
fn overflowing_floating_tab_preserves_the_program_name_with_status(cx: &mut TestAppContext) {
    let state = StateDir::new();
    let mut workspace = state.load_layout();
    let mut active = session("active");
    active.process = Some("codex".into());
    active.status = Some(ProgramStatus {
        state: ProgramState::Working,
        kind: None,
        app: None,
        title: None,
        message: None,
        progress: None,
        seen: false,
    });
    let sessions = [session("main"), session("first"), active];
    workspace.toggle_floating(
        || START.into(),
        WorkspaceSize {
            width: 960.,
            height: 650.,
        },
    );
    let pane = workspace.floating().unwrap().pane().id();
    workspace.add_tab(Some(pane), sessions[2].id.clone(), None, TabState::Live);
    workspace.rename_tab(TabId(3), "a long tab name for the floating pane");
    assign_saved_sessions(
        &mut workspace,
        &[(TabId(1), &sessions[0].id), (TabId(2), &sessions[1].id)],
    );
    state.store_layout(&workspace);
    let mut gui = Gui::open(cx, state, false);
    gui.feed(HostMessage::Sessions(sessions.to_vec()));
    gui.window.simulate_resize(size(px(480.), px(720.)));
    gui.refresh();
    gui.bounds("sidebar-sessions");
    assert_eq!(gui.bounds("floating-pane").size.width, px(360.));
    gui.bounds("tab-list-2");
    gui.assert_tab_revealed("tab-strip-2", "tab-3");
    gui.assert_tab_revealed("tab-strip-2", "close-tab-3");
    gui.assert_tab_revealed("tab-3", "label-codex");
    let program = gui.bounds("label-codex");
    assert!(gui.bounds("working-spinner-14").right() <= program.left());
    assert!(program.right() <= gui.bounds("close-tab-3").left());
    let shortened = [
        "label-a…",
        "label-a …",
        "label-a l…",
        "label-a lo…",
        "label-a lon…",
        "label-a long…",
        "label-a long …",
        "label-a long t…",
        "label-a long ta…",
        "label-a long tab…",
        "label-a long tab …",
        "label-a long tab n…",
    ]
    .into_iter()
    .find(|selector| {
        gui.window
            .debug_bounds(selector)
            .is_some_and(|bounds| bounds.right() <= program.left() && bounds.size.width > px(0.))
    })
    .expect("the active tab should paint a shortened name next to the program");
    gui.assert_tab_revealed("tab-3", shortened);
    assert!(
        gui.window
            .debug_bounds("label-a long tab name for the floating pane")
            .is_none()
    );
}

#[gpui::test]
fn floating_tab_bar_keeps_a_move_area_when_tabs_overflow(cx: &mut TestAppContext) {
    let state = StateDir::new();
    let mut workspace = state.load_layout();
    let sessions = [
        "main", "first", "second", "third", "fourth", "fifth", "sixth",
    ]
    .map(session);
    workspace.toggle_floating(
        || START.into(),
        WorkspaceSize {
            width: 960.,
            height: 650.,
        },
    );
    let id = workspace.floating().unwrap().pane().id();
    for info in &sessions[2..] {
        workspace.add_tab(Some(id), info.id.clone(), None, TabState::Live);
    }
    assign_saved_sessions(
        &mut workspace,
        &[(TabId(1), &sessions[0].id), (TabId(2), &sessions[1].id)],
    );
    workspace.activate_tab(id, TabId(2));
    state.store_layout(&workspace);
    let mut gui = Gui::open(cx, state, false);
    gui.feed(HostMessage::Sessions(sessions.to_vec()));

    let frame = gui.bounds("floating-pane");
    let handle = gui.bounds("floating-move-area");
    assert!(handle.size.width >= px(32.));
    assert!(gui.bounds("tab-7").right() > gui.bounds("new-tab-2").left());
    assert!(gui.bounds("new-tab-2").right() <= handle.left());
    assert!(handle.right() <= gui.bounds("tab-bar-2").right());
    let delta = point(px(-60.), px(-40.));
    gui.drag(handle.center(), handle.center() + delta);
    let moved = gui.bounds("floating-pane");
    assert_eq!(moved, frame + delta);

    let first = gui.bounds("tab-2").center();
    let second = gui.bounds("tab-3").center();
    assert!(first.x < second.x);
    gui.drag(second, first);
    assert_eq!(gui.bounds("floating-pane"), moved);
    assert!(gui.bounds("tab-3").left() < gui.bounds("tab-2").left());

    let second = gui.bounds("tab-3").center();
    let handle = gui.bounds("floating-move-area").center();
    gui.drag(second, handle);
    assert_eq!(gui.bounds("floating-pane"), moved);
    let appended = gui.bounds("tab-3").left();
    for tab in ["tab-2", "tab-4", "tab-5", "tab-6", "tab-7"] {
        assert!(gui.bounds(tab).left() < appended);
    }

    let edge = point(handle.x, moved.top() + px(2.));
    gui.drag(edge, edge - point(px(0.), px(20.)));
    let resized = gui.bounds("floating-pane");
    assert_eq!(resized.top(), moved.top() - px(20.));
    assert_eq!(resized.bottom(), moved.bottom());
}

#[gpui::test]
fn dragging_tabs_between_the_floating_and_split_panes_preserves_the_sessions(
    cx: &mut TestAppContext,
) {
    let state = StateDir::new();
    let mut workspace = state.load_layout();
    let split = PaneId(1);
    let [first_session, second_session, stay, floating_session] =
        ["first", "second", "stay", "floating"].map(session);
    for info in [&second_session, &stay] {
        workspace.add_tab(Some(split), info.id.clone(), None, TabState::Live);
    }
    workspace.toggle_floating(
        || START.into(),
        WorkspaceSize {
            width: 960.,
            height: 650.,
        },
    );
    let floating = workspace.focused().unwrap();
    assign_saved_sessions(
        &mut workspace,
        &[
            (TabId(1), &first_session.id),
            (TabId(4), &floating_session.id),
        ],
    );
    state.store_layout(&workspace);
    let mut gui = Gui::open(cx, state, true);
    gui.feed(HostMessage::Sessions(vec![
        first_session.clone(),
        second_session.clone(),
        stay,
        floating_session.clone(),
    ]));
    gui.requests();
    let assert_session_moved = |gui: &Gui, expected: &SessionId| {
        let requests = gui.requests();
        assert!(
            requests.iter().any(|request| matches!(
                request,
                ClientMessage::Attach { session, .. } if session == expected
            )),
            "{expected}: {requests:?}"
        );
        assert!(!requests.iter().any(|request| matches!(
            request,
            ClientMessage::Create { .. } | ClientMessage::Close { .. } | ClientMessage::Kill { .. }
        )));
    };

    let first = gui.bounds("tab-1").center();
    let existing = gui.bounds("tab-4").center();
    gui.drag(first, existing);
    let first = gui.bounds("tab-1");
    let existing = gui.bounds("tab-4");
    assert_eq!(first.top(), existing.top());
    assert!(first.left() < existing.left());
    assert_session_moved(&gui, &first_session.id);

    let second = gui.bounds("tab-2").center();
    let frame = gui.bounds("floating-pane");
    let edge = point(frame.right() - px(2.), frame.center().y);
    assert!(gui.bounds("pane-body-1").contains(&edge));
    gui.drag(second, edge);
    let second = gui.bounds("tab-2");
    assert_eq!(second.top(), existing.top());
    assert!(second.left() > existing.left());
    assert_session_moved(&gui, &second_session.id);
    gui.advance_clock(SAVE_DELAY);
    let saved = gui.state.load_layout();
    assert_eq!(saved.focused(), Some(floating));
    assert_eq!(saved.focused_tab().unwrap().session, second_session.id);

    let split_body = gui.bounds("pane-body-1");
    let target = point(
        split_body.center().x,
        split_body.top() + split_body.size.height / 3.,
    );
    assert!(!frame.contains(&target));
    gui.drag(second.center(), target);
    let second = gui.bounds("tab-2").center();
    assert!(gui.bounds("tab-bar-1").contains(&second));
    assert_session_moved(&gui, &second_session.id);

    let append = gui.bounds("new-tab-2").center();
    gui.drag(second, append);
    let second = gui.bounds("tab-2");
    assert_eq!(second.top(), existing.top());
    assert!(second.left() > existing.left());
    assert_session_moved(&gui, &second_session.id);
    gui.drag(second.center(), target);
    assert_session_moved(&gui, &second_session.id);

    let first = gui.bounds("tab-1").center();
    let edge = point(split_body.left() + px(4.), split_body.center().y);
    gui.drag(first, edge);
    assert!(
        gui.bounds("tab-bar-3")
            .contains(&gui.bounds("tab-1").center())
    );
    assert!(gui.bounds("pane-body-3").right() <= gui.bounds("pane-body-1").left());
    assert_session_moved(&gui, &first_session.id);

    let existing = gui.bounds("tab-4").center();
    let moved = gui.bounds("tab-1").center();
    gui.drag(existing, moved);
    assert!(gui.window.debug_bounds("floating-pane").is_none());
    let existing = gui.bounds("tab-4");
    let moved = gui.bounds("tab-1");
    assert_eq!(existing.top(), moved.top());
    assert!(existing.left() < moved.left());
    assert_session_moved(&gui, &floating_session.id);
}

#[gpui::test]
fn title_bar_font_buttons_change_only_their_own_window_by_one_step(cx: &mut TestAppContext) {
    let open = |cx: &mut TestAppContext, info: SessionInfo| {
        let state = StateDir::new();
        let mut workspace = state.load_layout();
        assign_saved_sessions(&mut workspace, &[(TabId(1), &info.id)]);
        state.store_layout(&workspace);
        let mut gui = Gui::open(cx, state, true);
        gui.feed(HostMessage::Sessions(vec![info]));
        gui
    };
    let info = session("first-window");
    let other_info = session("second-window");
    let mut gui = open(cx, info.clone());
    let mut other = open(cx, other_info.clone());
    gui.requests();
    other.requests();

    let check_buttons = |gui: &mut Gui, other: &mut Gui, session_id: &SessionId| {
        let font_size = gui.state.load_layout().font_size();
        let other_size = other.state.load_layout().font_size();

        for (selector, tooltip, expected_size) in [
            (
                "title-bar-smaller-text",
                "tooltip-line-Smaller Text",
                font_size - 1.,
            ),
            (
                "title-bar-bigger-text",
                "tooltip-line-Bigger Text",
                font_size,
            ),
        ] {
            let position = gui.bounds(selector).center();
            gui.window
                .simulate_mouse_move(position, None, Modifiers::none());
            gui.refresh();
            gui.advance_clock(Duration::from_millis(500));
            gui.bounds(tooltip);
            let focus = gui.window.update(|window, cx| {
                let root = window.root::<Root>().unwrap().unwrap();
                let focus = root.read(cx).focused_terminal_handle(cx).unwrap();
                assert!(focus.is_focused(window));
                focus
            });
            gui.click(selector);
            assert!(gui.window.update(|window, _| focus.is_focused(window)));
            gui.advance_clock(SAVE_DELAY);
            other.refresh();
            assert_eq!(gui.state.load_layout().font_size(), expected_size);
            assert_eq!(other.state.load_layout().font_size(), other_size);
            assert!(gui.requests().iter().any(|request| {
                matches!(request, ClientMessage::Resize { session, .. } if session == session_id)
            }));
            assert!(
                !other
                    .requests()
                    .iter()
                    .any(|request| { matches!(request, ClientMessage::Resize { .. }) })
            );
        }
    };
    check_buttons(&mut gui, &mut other, &info.id);
    check_buttons(&mut other, &mut gui, &other_info.id);
}

#[gpui::test]
fn title_bar_font_buttons_do_not_start_window_moves_or_titlebar_double_clicks(
    cx: &mut TestAppContext,
) {
    let mut gui = Gui::with_tabs(cx, &[session("title-bar")]);
    let platform = Rc::new(RecordingPlatform::default());
    cx.update(|cx| cx.set_global(AppPlatform(platform.clone())));
    let bar = gui.bounds("title-bar").center();
    let double_click = |gui: &mut Gui, position| {
        let button = MouseButton::Left;
        let modifiers = Modifiers::none();
        gui.window.simulate_mouse_move(position, None, modifiers);
        for click_count in [1, 2] {
            gui.window.simulate_event(MouseDownEvent {
                button,
                position,
                modifiers,
                click_count,
                first_mouse: false,
            });
            gui.window.simulate_event(MouseUpEvent {
                button,
                position,
                modifiers,
                click_count,
            });
            gui.refresh();
        }
    };
    for selector in ["title-bar-smaller-text", "title-bar-bigger-text"] {
        let center = gui.bounds(selector).center();
        gui.click(selector);
        gui.drag(center, bar);
        double_click(&mut gui, center);
        assert!(platform.0.borrow().is_empty(), "{selector}");
    }

    gui.drag(bar, bar + point(px(24.), px(0.)));
    double_click(&mut gui, bar);
    assert_eq!(
        *platform.0.borrow(),
        [
            PlatformCall::StartWindowMove,
            PlatformCall::TitlebarDoubleClick
        ]
    );
}

#[gpui::test]
fn title_bar_text_stays_clear_of_font_buttons_in_windowed_and_fullscreen_layouts(
    cx: &mut TestAppContext,
) {
    let mut info = session("title-bar");
    let cwd = Path::new(START).join("long-folder-name-".repeat(8));
    info.cwd = Some(cwd.clone());
    info.git = Some(GitInfo {
        repository: cwd.join(".git"),
        root: cwd,
        repo: "fief".into(),
        worktree: None,
        head: GitHead::Branch("feature/".to_owned() + &"long-branch-name-".repeat(8)),
    });
    let mut gui = Gui::with_tabs(cx, &[info]);
    for fullscreen in [false, true] {
        gui.window.update(|window, _| {
            if fullscreen {
                window.toggle_fullscreen();
            }
            assert_eq!(window.is_fullscreen(), fullscreen);
        });
        for width in [1200., 480.] {
            gui.window.simulate_resize(size(px(width), px(720.)));
            gui.refresh();
            let bar = gui.bounds("title-bar");
            let smaller = gui.bounds("title-bar-smaller-text");
            let bigger = gui.bounds("title-bar-bigger-text");
            assert_eq!(bar.right() - bigger.right(), px(8.));
            assert!(smaller.right() <= bigger.left());
            for button in [smaller, bigger] {
                assert_eq!(bar.intersect(&button), button);
                assert!(button.size.width >= px(26.) && button.size.height >= px(26.));
            }
            let folder = gui.bounds("title-bar-folder");
            let branch = gui.bounds("title-bar-branch");
            assert!(folder.right() <= branch.left());
            assert!(branch.right() <= smaller.left());
        }
    }
}

#[gpui::test]
fn status_line_displays_location_and_agent_updates_for_the_active_tab(cx: &mut TestAppContext) {
    let mut first = session("first");
    first.cwd = Some(Path::new(START).join("first"));
    let second = session("second");
    let mut gui = Gui::with_tabs(cx, &[first.clone(), second.clone()]);
    let status_line = gui.bounds("status-line");
    assert!(status_line.contains(&gui.bounds("label-~/first").center()));
    let labels = [
        "label-repo-name",
        "label-feature/status",
        "label-linked",
        "label-/gui/linked/subdir",
        "label-Model One",
        "label-high",
        "label-25k (13%)",
    ];
    for label in labels {
        assert!(gui.window.debug_bounds(label).is_none(), "{label}");
    }
    first.cwd = Some("/gui/linked/subdir".into());
    first.git = Some(GitInfo {
        root: "/gui/linked".into(),
        repository: "/gui/linked/.git".into(),
        repo: "repo-name".into(),
        worktree: Some("linked".into()),
        head: GitHead::Branch("feature/status".into()),
    });
    first.agent = Some(AgentStatus {
        model: Some("Model One".into()),
        effort: Some("high".into()),
        context_tokens: Some(25_000),
        context_window: Some(200_000),
        last_response_unix_ms: None,
    });
    gui.feed(HostMessage::SessionChanged(Box::new(first)));
    for label in labels {
        assert!(status_line.contains(&gui.bounds(label).center()), "{label}");
    }
    assert!(gui.window.debug_bounds("label-~/first").is_none());
    gui.click("tab-2");
    assert!(status_line.contains(&gui.bounds("label-/gui/second").center()));
    for label in labels {
        assert!(
            !gui.window
                .debug_bounds(label)
                .is_some_and(|bounds| status_line.contains(&bounds.center())),
            "{label}"
        );
    }
}

#[gpui::test]
fn status_line_follows_codex_conversation_updates_from_the_host(cx: &mut TestAppContext) {
    let mut info = session("codex");
    info.agent_program = Some(AgentProgram::Codex);
    let mut gui = Gui::with_tabs(cx, &[info.clone()]);
    let status_line = gui.bounds("status-line");
    let mut previous = None;
    for (model, tokens, labels) in [
        (
            "gpt-6.2-sol",
            180_593,
            ["label-gpt-6.2-sol", "label-181k (38%)"],
        ),
        (
            "gpt-6.2-astra",
            25_000,
            ["label-gpt-6.2-astra", "label-25k (5%)"],
        ),
    ] {
        info.agent = Some(AgentStatus {
            model: Some(model.into()),
            context_tokens: Some(tokens),
            context_window: Some(475_000),
            ..AgentStatus::default()
        });
        let mut wire = Vec::new();
        fief_core::protocol::write_message(
            &mut wire,
            &HostMessage::SessionChanged(Box::new(info.clone())),
        )
        .unwrap();
        gui.feed(read_host_message(&mut wire.as_slice()).unwrap());
        for label in previous.into_iter().flatten() {
            assert!(gui.window.debug_bounds(label).is_none(), "{label}");
        }
        for label in labels {
            assert!(status_line.contains(&gui.bounds(label).center()), "{label}");
        }
        previous = Some(labels);
    }
}

#[gpui::test]
fn status_line_shows_the_last_response_age_and_tooltip_when_recorded(cx: &mut TestAppContext) {
    let now = SystemTime::now();
    let response = (now + Duration::from_secs(600))
        .duration_since(UNIX_EPOCH)
        .unwrap();
    let response_ms = i64::try_from(response.as_millis()).unwrap();
    let tooltip = fief_model::labels::last_response_tooltip(response_ms, now).unwrap();
    let tooltip_selector: &'static str = format!("tooltip-line-{tooltip}").leak();
    let mut first = session("first");
    first.agent = Some(AgentStatus {
        model: Some("Model One".into()),
        context_tokens: Some(25_000),
        last_response_unix_ms: Some(response_ms),
        ..AgentStatus::default()
    });
    let mut gui = Gui::with_tabs(cx, &[first.clone()]);
    let context = gui.bounds("label-25k");
    let elapsed = gui.bounds("label-just now");
    assert!(context.right() <= elapsed.left());
    assert!(gui.bounds("status-line").contains(&elapsed.center()));

    let hover = gui.bounds("status-last-response").center();
    gui.window
        .simulate_mouse_move(hover, None, Modifiers::none());
    gui.refresh();
    gui.advance_clock(Duration::from_millis(500));
    assert!(gui.window.debug_bounds(tooltip_selector).is_some());

    let updated_ms = response_ms + 60_000;
    let updated_tooltip = fief_model::labels::last_response_tooltip(updated_ms, now).unwrap();
    let updated_selector: &'static str = format!("tooltip-line-{updated_tooltip}").leak();
    first.agent.as_mut().unwrap().last_response_unix_ms = Some(updated_ms);
    gui.feed(HostMessage::SessionChanged(Box::new(first.clone())));
    assert!(gui.window.debug_bounds(tooltip_selector).is_none());
    assert!(gui.window.debug_bounds(updated_selector).is_some());

    gui.window.simulate_resize(size(px(225.), px(720.)));
    gui.refresh();
    assert!(gui.window.debug_bounds("label-25k").is_some());
    assert!(gui.window.debug_bounds("status-last-response").is_none());

    gui.window.simulate_resize(size(px(950.), px(720.)));
    gui.refresh();
    assert!(gui.window.debug_bounds("status-last-response").is_some());

    first.agent.as_mut().unwrap().last_response_unix_ms = None;
    gui.feed(HostMessage::SessionChanged(Box::new(first)));
    assert!(gui.window.debug_bounds("label-25k").is_some());
    assert!(gui.window.debug_bounds("status-last-response").is_none());
    assert!(gui.window.debug_bounds(updated_selector).is_none());
}

#[gpui::test]
fn status_line_refreshes_response_age_while_hidden_for_width(cx: &mut TestAppContext) {
    let mut first = session("first");
    first.cwd = None;
    first.agent = Some(AgentStatus {
        model: Some("Model One".into()),
        context_tokens: Some(25_000),
        ..AgentStatus::default()
    });
    let mut gui = Gui::with_tabs(cx, &[first.clone()]);
    assert!(!cx.dispatcher.advance_clock_to_next_timer());

    first.agent.as_mut().unwrap().last_response_unix_ms = Some(1_735_689_600_000);
    gui.feed(HostMessage::SessionChanged(Box::new(first.clone())));
    assert!(gui.window.debug_bounds("status-last-response").is_some());

    gui.window.simulate_resize(size(px(200.), px(720.)));
    gui.refresh();
    assert!(gui.window.debug_bounds("status-last-response").is_none());

    let executor = gui.window.executor();
    for _ in 0..2 {
        let start = executor.now();
        assert!(cx.dispatcher.advance_clock_to_next_timer());
        assert_eq!(executor.now() - start, Duration::from_secs(60));
        gui.refresh();
        assert!(gui.window.debug_bounds("status-last-response").is_none());
    }

    gui.window.simulate_resize(size(px(950.), px(720.)));
    gui.refresh();
    let elapsed = gui.bounds("status-last-response");
    assert!(gui.bounds("label-25k").right() <= elapsed.left());
    assert!(gui.bounds("status-line").contains(&elapsed.center()));

    first.agent.as_mut().unwrap().last_response_unix_ms = None;
    gui.feed(HostMessage::SessionChanged(Box::new(first)));
    assert!(gui.window.debug_bounds("status-last-response").is_none());
    gui.advance_clock(Duration::from_secs(60));
    assert!(!cx.dispatcher.advance_clock_to_next_timer());
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn status_line_hides_disk_space_to_keep_agent_info_visible(cx: &mut TestAppContext) {
    let folders = StateDir::new();
    let folder = folders.0.join("created-later");
    let mut first = session("first");
    first.cwd = Some(folder.clone());
    first.process = Some("claude-alt".into());
    first.agent_program = Some(AgentProgram::Claude);
    first.agent = Some(AgentStatus {
        model: Some("Claude Opus 4.6 Extended".into()),
        effort: Some("high".into()),
        context_tokens: Some(525_000),
        context_window: Some(1_000_000),
        last_response_unix_ms: None,
    });
    let mut gui = Gui::with_tabs(cx, &[first]);
    gui.window.simulate_resize(size(px(480.), px(720.)));
    gui.refresh();

    let selectors = [
        "status-sidebar",
        "status-program",
        "status-model",
        "label-high",
        "label-525k (53%)",
        "status-floating",
    ];
    let bounds = selectors.map(|selector| gui.bounds(selector));
    assert!(
        bounds
            .windows(2)
            .all(|pair| pair[0].right() <= pair[1].left()),
        "{bounds:?}"
    );
    assert!(
        bounds[4].right() <= bounds[5].left() - px(12.),
        "{bounds:?}"
    );
    assert!(bounds[1].contains(&gui.bounds("status-program-name-claude-alt").center()));
    assert!(
        gui.window
            .debug_bounds("label-Claude Opus 4.6 Extended")
            .is_none()
    );
    assert!(gui.window.debug_bounds("status-disk-space").is_none());

    fs::create_dir(&folder).unwrap();
    gui.advance_clock(Duration::from_secs(60));
    assert_eq!(selectors.map(|selector| gui.bounds(selector)), bounds);
    assert!(gui.window.debug_bounds("status-disk-space").is_none());

    gui.window.simulate_resize(size(px(1200.), px(720.)));
    gui.refresh();
    gui.bounds("label-Claude Opus 4.6 Extended");
    let disk_space = gui.bounds("status-disk-space");
    assert!(gui.bounds("label-525k (53%)").right() <= disk_space.left());
    assert!(disk_space.right() <= gui.bounds("status-floating").left());
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn status_line_displays_and_refreshes_disk_space_for_the_focused_folder(cx: &mut TestAppContext) {
    let folders = StateDir::new();
    let mut first = session("first");
    first.cwd = Some(folders.0.clone());
    first.git = Some(GitInfo {
        root: folders.0.clone(),
        repository: folders.0.join(".git"),
        repo: "a-long-repository-name-that-takes-up-space".into(),
        worktree: None,
        head: GitHead::Branch("a-long-branch-name-that-takes-up-space".into()),
    });
    let mut second = session("second");
    second.cwd = None;
    let mut gui = Gui::with_tabs(cx, &[first, second.clone()]);
    let assert_visible = |gui: &mut Gui| {
        let status_line = gui.bounds("status-line");
        let disk_space = gui.bounds("status-disk-space");
        assert!(status_line.left() <= disk_space.left());
        assert!(disk_space.right() <= gui.bounds("status-floating").left());
        assert!(status_line.contains(&disk_space.center()));
    };
    assert_visible(&mut gui);
    gui.window.simulate_resize(size(px(240.), px(720.)));
    gui.refresh();
    assert!(gui.window.debug_bounds("status-disk-space").is_none());
    gui.window.simulate_resize(size(px(520.), px(720.)));
    gui.refresh();
    assert_visible(&mut gui);
    gui.window.simulate_resize(size(px(1200.), px(720.)));
    gui.refresh();

    gui.click("tab-2");
    gui.attachment(&second.id);
    assert!(gui.window.debug_bounds("status-disk-space").is_none());

    let new_folder = folders.0.join("created-later");
    second.cwd = Some(new_folder.clone());
    gui.feed(HostMessage::SessionChanged(Box::new(second.clone())));
    assert!(gui.window.debug_bounds("status-disk-space").is_none());

    fs::create_dir(&new_folder).unwrap();
    gui.advance_clock(Duration::from_secs(59));
    assert!(gui.window.debug_bounds("status-disk-space").is_none());
    gui.advance_clock(Duration::from_secs(1));
    assert_visible(&mut gui);

    second.cwd = None;
    gui.feed(HostMessage::SessionChanged(Box::new(second.clone())));
    assert!(gui.window.debug_bounds("status-disk-space").is_none());
    second.cwd = Some(new_folder);
    gui.feed(HostMessage::SessionChanged(Box::new(second)));
    assert_visible(&mut gui);
}

#[gpui::test]
fn sidebar_group_headers_precede_their_rows_and_fit_long_labels(cx: &mut TestAppContext) {
    let mut home = session("home");
    home.cwd = Some(START.into());
    let mut web = session("web");
    web.cwd = Some("/gui/checkouts/web/src".into());
    web.git = Some(GitInfo {
        root: "/gui/checkouts/web".into(),
        repository: "/gui/checkouts/web/.git".into(),
        repo: "project-infrastructure".into(),
        worktree: None,
        head: GitHead::Branch("feature/update-the-project-dashboard-for-mobile".into()),
    });
    web.shell = "fish".into();
    web.status = Some(ProgramStatus {
        state: ProgramState::Blocked,
        kind: Some(BlockKind::Permission),
        app: None,
        title: Some("Update the project dashboard for mobile".into()),
        message: None,
        progress: None,
        seen: false,
    });
    let mut docs = session("docs");
    docs.git = Some(GitInfo {
        root: "/gui/docs".into(),
        repository: "/gui/docs/.git".into(),
        repo: "docs".into(),
        worktree: None,
        head: GitHead::Branch("main".into()),
    });
    let mut dashboard = session("dashboard");
    dashboard.git = Some(GitInfo {
        root: "/gui/dashboard".into(),
        repository: "/gui/dashboard/.git".into(),
        repo: "customer-dashboard-infrastructure-and-deployment-tools".into(),
        worktree: None,
        head: GitHead::Branch("feature/replace-the-customer-dashboard-navigation".into()),
    });
    let mut gui = Gui::with_tabs(cx, &[home, web, docs, dashboard]);

    let mut top = gui.bounds("sidebar-sessions").top();
    for (header, name, row, label) in [
        (
            "sidebar-group-home",
            "sidebar-location-home-Folders",
            "session-home",
            "sidebar-folder-home-~",
        ),
        (
            "sidebar-group-web",
            "sidebar-location-web-project-infrastructure",
            "session-web",
            "sidebar-branch-web-feature/update-the-project-dashboard-for-mobile",
        ),
        (
            "sidebar-group-docs",
            "sidebar-location-docs-docs",
            "session-docs",
            "sidebar-branch-docs-main",
        ),
        (
            "sidebar-group-dashboard",
            "sidebar-location-dashboard-customer-dashboard-infrastructure-and-deployment-tools",
            "session-dashboard",
            "sidebar-branch-dashboard-feature/replace-the-customer-dashboard-navigation",
        ),
    ] {
        let header = gui.bounds(header);
        let name = gui.bounds(name);
        let row = gui.bounds(row);
        assert_eq!(header.top(), top);
        assert_eq!(header.bottom(), row.top());
        assert_eq!(row.size.height, px(28.));
        assert!(name.is_contained_within(&header));
        assert!(gui.bounds(label).is_contained_within(&row));
        top = row.bottom();
    }
}

#[gpui::test]
fn sidebar_shows_folder_rows_together_with_a_label_for_each_session() {
    let (paint, mut cx) = PaintTracking::with_test_context();
    let cx = &mut cx;
    let mut shell = session("shell");
    shell.cwd = Some(START.into());
    let git = GitInfo {
        root: "/gui/repo".into(),
        repository: "/gui/repo/.git".into(),
        repo: "project".into(),
        worktree: None,
        head: GitHead::Branch("feature/ui".into()),
    };
    let mut claude = session("claude");
    claude.agent_program = Some(AgentProgram::Claude);
    claude.agent_place = Some(AgentPlace {
        cwd: Path::new(START).join("notes"),
        git: None,
        edited_git: Some(git.clone()),
    });
    claude.status = Some(ProgramStatus {
        state: ProgramState::Blocked,
        kind: Some(BlockKind::Permission),
        app: None,
        title: None,
        message: None,
        progress: None,
        seen: false,
    });
    let mut unknown = session("unknown");
    unknown.cwd = None;
    let mut repo = session("repo");
    repo.git = Some(git.clone());
    let mut gui = Gui::with_tabs(cx, &[shell, unknown, repo]);
    gui.feed(HostMessage::SessionChanged(Box::new(claude)));
    gui.window.update(|window, cx| {
        window
            .root::<Root>()
            .unwrap()
            .unwrap()
            .update(cx, |root, cx| {
                root.complete_sidebar_pull_request(
                    PullRequestKey::for_git(&git).unwrap(),
                    Some(1234567),
                    cx,
                );
            });
    });
    gui.refresh();

    let header = gui.bounds("sidebar-group-shell");
    assert!(
        gui.bounds("sidebar-location-shell-Folders")
            .is_contained_within(&header)
    );
    assert!(gui.window.debug_bounds("sidebar-group-unknown").is_none());
    assert!(gui.window.debug_bounds("sidebar-group-claude").is_none());
    let mut top = header.bottom();
    for (row, icon, label) in [
        (
            "session-shell",
            "sidebar-icon-shell-shell",
            "sidebar-folder-shell-~",
        ),
        (
            "session-unknown",
            "sidebar-icon-unknown-shell",
            "sidebar-folder-unknown-Unknown folder",
        ),
        (
            "session-claude",
            "sidebar-icon-claude-claude",
            "sidebar-folder-claude-~/notes",
        ),
    ] {
        let row = gui.bounds(row);
        let icon = gui.bounds(icon);
        let label = gui.bounds(label);
        assert_eq!(row.top(), top);
        assert!(label.is_contained_within(&row));
        assert!(icon.right() <= label.left());
        top = row.bottom();
    }
    assert_eq!(gui.bounds("sidebar-group-repo").top(), top);
    let repo = gui.bounds("session-repo");
    let branch = gui.bounds("sidebar-branch-repo-feature/ui");
    let pr = gui.bounds("sidebar-pr-repo-1234567");
    assert!(branch.is_contained_within(&repo));
    assert!(pr.is_contained_within(&repo));
    assert!(branch.right() <= pr.left());
    assert!(
        gui.window
            .debug_bounds("sidebar-pr-claude-1234567")
            .is_none()
    );

    let sprites = paint.visible_sprites(&mut gui, "sidebar-folder-claude-~/notes");
    assert!(!sprites.is_empty());
    assert!(
        sprites
            .iter()
            .all(|sprite| sprite.color == hsla(Appearance::Dark.theme().text_muted))
    );
    gui.click("sidebar-group-shell");
    assert!(
        gui.bounds("sidebar-count-shell-3")
            .is_contained_within(&header)
    );
    for row in ["session-shell", "session-unknown", "session-claude"] {
        assert!(gui.window.debug_bounds(row).is_none());
    }
    gui.bounds("session-repo");
    gui.window.simulate_mouse_move(
        header.center() + point(px(1.), px(0.)),
        None,
        Modifiers::none(),
    );
    gui.advance_clock(Duration::from_secs(1));
    gui.bounds("tooltip-line-Needs approval");
    for line in ["tooltip-line-/gui/start", "tooltip-line-/gui/start/notes"] {
        assert!(gui.window.debug_bounds(line).is_none());
    }
}

#[gpui::test]
fn sidebar_uses_agent_and_shell_icons_without_program_names_or_titles(cx: &mut TestAppContext) {
    let mut editor = session("editor");
    editor.process = Some("vim".into());
    let mut claude = session("claude");
    claude.process = Some("claude".into());
    claude.agent_program = Some(AgentProgram::Claude);
    claude.title = Some("Review changes".into());
    let mut codex = session("codex");
    codex.process = Some("codex".into());
    codex.agent_program = Some(AgentProgram::Codex);
    codex.title = Some("Run tests".into());
    let main = session("main");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&main));
    gui.feed(HostMessage::Sessions(vec![main, editor, claude, codex]));
    for (row, glyph) in [
        ("session-main", "sidebar-icon-main-shell"),
        ("session-editor", "sidebar-icon-editor-shell"),
        ("session-claude", "sidebar-icon-claude-claude"),
        ("session-codex", "sidebar-icon-codex-codex"),
    ] {
        let row = gui.bounds(row);
        let glyph = gui.bounds(glyph);
        assert_eq!(glyph.size, size(px(16.), px(16.)));
        assert!(glyph.is_contained_within(&row));
    }
    for selector in [
        "label-vim",
        "label-claude",
        "label-codex",
        "label-Review changes",
        "label-Run tests",
        "sidebar-no-tab-codex",
    ] {
        assert!(gui.window.debug_bounds(selector).is_none(), "{selector}");
    }
}

#[gpui::test]
fn agent_tabs_draw_the_program_icon_and_the_status_line_names_the_launched_command(
    cx: &mut TestAppContext,
) {
    let mut claude = session("first");
    claude.process = Some("claude-alt".into());
    claude.agent_program = Some(AgentProgram::Claude);
    let mut codex = session("second");
    codex.process = Some("codex".into());
    codex.agent_program = Some(AgentProgram::Codex);
    let mut editor = session("third");
    editor.process = Some("vim".into());
    let mut gui = Gui::with_tabs(cx, &[claude, codex, editor]);
    let status_line = gui.bounds("status-line");
    for (tab, label, icon, command) in [
        (
            "tab-1",
            "label-first",
            "tab-agent-1",
            "status-program-name-claude-alt",
        ),
        (
            "tab-2",
            "label-second",
            "tab-agent-2",
            "status-program-name-codex",
        ),
    ] {
        gui.click(tab);
        let tab = gui.bounds(tab);
        let label = gui.bounds(label);
        let icon = gui.bounds(icon);
        assert!(icon.is_contained_within(&tab));
        assert!(icon.right() <= label.left());
        let program = gui.bounds("status-program");
        let command = gui.bounds(command);
        assert!(program.is_contained_within(&status_line));
        assert!(program.contains(&command.center()));
        assert!(!tab.intersects(&command));
    }
    gui.click("tab-3");
    assert!(
        gui.bounds("status-program")
            .is_contained_within(&status_line)
    );
    assert!(
        gui.bounds("status-program")
            .contains(&gui.bounds("status-program-name-vim").center())
    );
    assert!(gui.window.debug_bounds("tab-agent-3").is_none());

    let from = gui.bounds("tab-1").origin + point(px(4.), px(4.));
    gui.window
        .simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
    gui.window.simulate_mouse_move(
        from + point(px(40.), px(200.)),
        MouseButton::Left,
        Modifiers::none(),
    );
    gui.refresh();
    let preview = gui.bounds("tab-drag-preview");
    let preview_icon = gui.bounds("tab-drag-preview-agent");
    let preview_label = gui.bounds("label-first");
    assert!(preview_icon.is_contained_within(&preview));
    assert!(preview.contains(&preview_label.center()));
    assert!(preview_icon.right() <= preview_label.left());
    assert!(
        gui.window
            .debug_bounds("status-program-name-claude-alt")
            .is_none()
    );
}

#[gpui::test]
fn sidebar_shortens_the_edited_branch_before_the_pull_request_and_swaps_status_on_hover() {
    let (paint, mut cx) = PaintTracking::with_test_context();
    let cx = &mut cx;
    const BRANCH: &str = "feature/update-the-project-dashboard-for-mobile";
    const BRANCH_LABEL: &str =
        "sidebar-branch-codex-feature/update-the-project-dashboard-for-mobile";
    const PR_LABEL: &str = "sidebar-pr-codex-1234567";
    let mut codex = session("codex");
    let main = GitInfo {
        root: "/gui/recorded".into(),
        repository: "/gui/recorded/.git".into(),
        repo: "agent-project".into(),
        worktree: None,
        head: GitHead::Branch("main".into()),
    };
    let edited = GitInfo {
        root: "/gui/edited".into(),
        head: GitHead::Branch(BRANCH.into()),
        ..main.clone()
    };
    codex.process = Some("codex".into());
    codex.agent_program = Some(AgentProgram::Codex);
    codex.title = Some("Review the dashboard".into());
    codex.agent_place = Some(AgentPlace {
        cwd: "/gui/recorded/src".into(),
        git: Some(main.clone()),
        edited_git: Some(edited.clone()),
    });
    codex.status = Some(ProgramStatus {
        state: ProgramState::Blocked,
        kind: Some(BlockKind::Permission),
        app: None,
        title: None,
        message: None,
        progress: None,
        seen: false,
    });
    let mut gui = Gui::with_tabs(cx, &[session("shell"), codex.clone()]);
    let header = gui.bounds("sidebar-group-codex");
    assert!(
        gui.bounds("sidebar-location-codex-agent-project")
            .is_contained_within(&header)
    );
    assert!(
        gui.window
            .debug_bounds("sidebar-branch-codex-main")
            .is_none()
    );
    assert!(gui.window.debug_bounds(PR_LABEL).is_none());

    let unrelated = paint.tiles(&mut gui, "session-shell");
    gui.window.update(|window, cx| {
        window
            .root::<Root>()
            .unwrap()
            .unwrap()
            .update(cx, |root, cx| {
                root.complete_sidebar_pull_request(
                    PullRequestKey::for_git(&edited).unwrap(),
                    Some(1234567),
                    cx,
                );
            });
    });
    gui.refresh();
    assert_eq!(paint.tiles(&mut gui, "session-shell"), unrelated);
    let branch = gui.bounds(BRANCH_LABEL);
    let pr = gui.bounds(PR_LABEL);
    assert_eq!(paint.tiles(&mut gui, PR_LABEL).len(), "#1234567".len());

    let start = gui.bounds("sidebar-resize-edge").center();
    gui.drag(start, start + point(px(-600.), px(0.)));
    assert_eq!(
        gui.bounds("sidebar-resize-edge").right(),
        px(MIN_SIDEBAR_WIDTH)
    );
    let row = gui.bounds("session-codex");
    let shortened = gui.bounds(BRANCH_LABEL);
    let narrow_pr = gui.bounds(PR_LABEL);
    let status = gui.bounds("sidebar-status-codex");
    assert!(shortened.size.width < branch.size.width);
    assert_eq!(narrow_pr.size.width, pr.size.width);
    assert_eq!(paint.tiles(&mut gui, PR_LABEL).len(), "#1234567".len());
    assert!(shortened.right() <= narrow_pr.left());
    assert!(narrow_pr.right() <= status.left());
    assert_eq!(paint.tiles(&mut gui, "sidebar-status-codex").len(), 1);
    assert!(gui.window.debug_bounds("close-session-codex").is_none());

    gui.window
        .simulate_mouse_move(row.center(), None, Modifiers::none());
    gui.refresh();
    assert!(gui.window.debug_bounds("sidebar-status-codex").is_none());
    let close = gui.bounds("close-session-codex");
    assert!(close.is_contained_within(&row));
    assert_eq!(close.center().x, status.center().x);
    assert_eq!(gui.bounds(PR_LABEL), narrow_pr);
    gui.advance_clock(Duration::from_millis(500));
    for line in [
        "tooltip-line-/gui/recorded/src",
        "tooltip-line-feature/update-the-project-dashboard-for-mobile #1234567",
        "tooltip-line-Needs approval",
        "tooltip-line-Review the dashboard",
    ] {
        assert!(gui.bounds(line).top() > row.center().y);
    }
    gui.window
        .simulate_mouse_move(header.center(), None, Modifiers::none());
    gui.refresh();
    assert!(gui.window.debug_bounds("close-session-codex").is_none());
    assert_eq!(gui.bounds("sidebar-status-codex"), status);

    codex.agent_place.as_mut().unwrap().edited_git = None;
    gui.feed(HostMessage::SessionChanged(Box::new(codex)));
    assert!(gui.window.debug_bounds(BRANCH_LABEL).is_none());
    assert!(gui.window.debug_bounds(PR_LABEL).is_none());
    assert!(
        gui.bounds("sidebar-branch-codex-main")
            .is_contained_within(&row)
    );
}

#[gpui::test]
fn sidebar_without_status_reserves_no_space_for_the_close_button_and_mutes_unassigned_text() {
    let (paint, mut cx) = PaintTracking::with_test_context();
    let cx = &mut cx;
    const BRANCH: &str =
        "sidebar-branch-unassigned-feature/update-the-project-dashboard-for-mobile";
    let main = session("main");
    let mut unassigned = session("unassigned");
    unassigned.git = Some(GitInfo {
        root: "/gui/unassigned".into(),
        repository: "/gui/unassigned/.git".into(),
        repo: "unassigned".into(),
        worktree: None,
        head: GitHead::Branch("feature/update-the-project-dashboard-for-mobile".into()),
    });
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&main));
    gui.feed(HostMessage::Sessions(vec![main, unassigned]));
    let branch = gui.bounds(BRANCH);
    let colors = |gui: &mut Gui| {
        paint
            .visible_sprites(gui, BRANCH)
            .iter()
            .map(|sprite| sprite.color)
            .collect::<Vec<_>>()
    };
    let muted = colors(&mut gui);
    assert!(!muted.is_empty());
    assert!(
        muted
            .iter()
            .all(|color| *color == hsla(Appearance::Dark.theme().text_muted))
    );
    for (icon, color) in [
        (
            "sidebar-icon-unassigned-shell",
            Appearance::Dark.theme().text_muted,
        ),
        ("sidebar-icon-main-shell", Appearance::Dark.theme().text),
    ] {
        let sprites = paint.visible_sprites(&mut gui, icon);
        assert!(!sprites.is_empty(), "{icon}");
        assert!(
            sprites.iter().all(|sprite| sprite.color == hsla(color)),
            "{icon}"
        );
    }
    assert!(
        gui.window
            .debug_bounds("close-session-unassigned")
            .is_none()
    );
    assert!(
        gui.window
            .debug_bounds("sidebar-status-unassigned")
            .is_none()
    );
    assert!(
        gui.window
            .debug_bounds("sidebar-no-tab-unassigned")
            .is_none()
    );

    let row = gui.bounds("session-unassigned");
    gui.window
        .simulate_mouse_move(row.center(), None, Modifiers::none());
    gui.refresh();
    let close = gui.bounds("close-session-unassigned");
    let hovered_branch = gui.bounds(BRANCH);
    assert_eq!(
        branch.right() - hovered_branch.right(),
        close.size.width + px(4.)
    );
    gui.advance_clock(Duration::from_millis(500));
    gui.bounds("tooltip-line-No tab");

    gui.click("session-unassigned");
    gui.bounds("tab-2");
    let assigned = colors(&mut gui);
    assert!(!assigned.is_empty());
    assert!(
        assigned
            .iter()
            .all(|color| *color == hsla(Appearance::Dark.theme().text))
    );
}

#[gpui::test]
fn copies_the_agent_session_id_from_sidebar_tab_and_pane_only_when_known(cx: &mut TestAppContext) {
    const ITEM: &str = "context-menu-Copy Session ID";
    const CLAUDE_ID: &str = "2e8280d4-e4f2-467c-87db-b704871ea088";
    const CODEX_ID: &str = "2a3933ac-95ea-4c01-83bc-dc93ff7e844e";
    let mut claude = session("claude");
    claude.agent_program = Some(AgentProgram::Claude);
    let mut codex = session("codex");
    codex.agent_program = Some(AgentProgram::Codex);
    codex.agent_session_id = Some(CODEX_ID.into());
    let mut gui = Gui::with_tabs(cx, &[claude.clone(), codex.clone()]);

    let sidebar = gui.bounds("session-claude").center();
    gui.secondary_click(sidebar);
    assert!(gui.window.debug_bounds("context-menu").is_none());
    let tab = gui.bounds("tab-1").center();
    gui.secondary_click(tab);
    gui.bounds("context-menu-Rename Tab…");
    assert!(gui.window.debug_bounds(ITEM).is_none());
    gui.window.simulate_keystrokes("escape");
    gui.refresh();
    let body = gui.bounds("pane-body-1").center();
    gui.secondary_click(body);
    gui.bounds("context-menu-Copy");
    assert!(gui.window.debug_bounds(ITEM).is_none());
    gui.window.simulate_keystrokes("escape");
    gui.refresh();

    claude.agent_session_id = Some(CLAUDE_ID.into());
    gui.feed(HostMessage::SessionChanged(Box::new(claude)));
    let copy_from = |gui: &mut Gui, selector: &'static str, id: &str| {
        let anchor = gui.bounds(selector).center();
        gui.secondary_click(anchor);
        gui.click(ITEM);
        assert_eq!(
            cx.update(|cx| cx.read_from_clipboard().unwrap().text()),
            Some(id.into())
        );
        assert!(gui.window.debug_bounds("context-menu").is_none());
    };
    for (selector, id) in [
        ("session-claude", CLAUDE_ID),
        ("tab-1", CLAUDE_ID),
        ("session-codex", CODEX_ID),
        ("tab-2", CODEX_ID),
        ("pane-body-1", CLAUDE_ID),
    ] {
        copy_from(&mut gui, selector, id);
    }
    gui.click("tab-2");
    copy_from(&mut gui, "pane-body-1", CODEX_ID);

    gui.secondary_click(body);
    gui.bounds(ITEM);
    codex.agent_session_id = None;
    gui.feed(HostMessage::SessionChanged(Box::new(codex.clone())));
    gui.bounds("context-menu-Copy");
    assert!(gui.window.debug_bounds(ITEM).is_none());
    gui.window.simulate_keystrokes("escape");
    gui.refresh();
    codex.agent_session_id = Some(CODEX_ID.into());
    gui.feed(HostMessage::SessionChanged(Box::new(codex.clone())));

    let row = gui.bounds("session-codex").center();
    gui.window.simulate_mouse_move(row, None, Modifiers::none());
    gui.secondary_click(row);
    gui.bounds(ITEM);
    gui.advance_clock(Duration::from_secs(1));
    assert!(gui.window.debug_bounds("tooltip-line-/gui/codex").is_none());
    codex.agent_session_id = None;
    gui.feed(HostMessage::SessionChanged(Box::new(codex)));
    assert!(gui.window.debug_bounds("context-menu").is_none());
}

#[gpui::test]
fn sidebar_groups_distinct_worktrees_of_one_repository_and_shows_collapsed_status(
    cx: &mut TestAppContext,
) {
    let mut claude = session("claude");
    claude.cwd = Some("/gui/worktree/src".into());
    claude.git = Some(GitInfo {
        root: "/gui/worktree".into(),
        repository: "/gui/project/.git".into(),
        repo: "project".into(),
        worktree: Some("worktree".into()),
        head: GitHead::Branch("feature/ui".into()),
    });
    claude.process = Some("claude".into());
    claude.agent_program = Some(AgentProgram::Claude);
    let mut codex = session("codex");
    codex.cwd = Some("/gui/project/tests".into());
    codex.git = Some(GitInfo {
        root: "/gui/project".into(),
        worktree: None,
        head: GitHead::Branch("main".into()),
        ..claude.git.clone().unwrap()
    });
    codex.process = Some("codex".into());
    codex.agent_program = Some(AgentProgram::Codex);
    codex.status = Some(ProgramStatus {
        state: ProgramState::Blocked,
        kind: Some(BlockKind::Permission),
        app: None,
        title: None,
        message: None,
        progress: None,
        seen: false,
    });
    let mut gui = Gui::with_tabs(cx, &[claude, codex.clone()]);
    let header = gui.bounds("sidebar-group-claude");
    assert!(
        gui.bounds("sidebar-location-claude-project")
            .is_contained_within(&header)
    );
    assert!(
        gui.bounds("sidebar-branch-claude-feature/ui")
            .is_contained_within(&gui.bounds("session-claude"))
    );
    assert!(gui.window.debug_bounds("sidebar-group-codex").is_none());
    assert!(
        gui.bounds("sidebar-branch-codex-main")
            .is_contained_within(&gui.bounds("session-codex"))
    );
    assert_eq!(gui.bounds("session-claude").top(), header.bottom());
    assert_eq!(
        gui.bounds("session-codex").top(),
        gui.bounds("session-claude").bottom()
    );
    for (row, icon) in [
        ("session-claude", "sidebar-icon-claude-claude"),
        ("session-codex", "sidebar-icon-codex-codex"),
    ] {
        let row = gui.bounds(row);
        let icon = gui.bounds(icon);
        assert_eq!(icon.size, size(px(16.), px(16.)));
        assert!(icon.is_contained_within(&row));
    }

    gui.window
        .simulate_mouse_move(header.center(), None, Modifiers::none());
    gui.advance_clock(Duration::from_secs(1));
    gui.bounds("tooltip-line-/gui/project");
    assert!(
        gui.window
            .debug_bounds("tooltip-line-/gui/project/.git")
            .is_none()
    );
    gui.click("sidebar-group-claude");
    assert!(gui.window.debug_bounds("session-claude").is_none());
    assert!(gui.window.debug_bounds("session-codex").is_none());
    assert!(
        gui.bounds("sidebar-count-claude-2")
            .is_contained_within(&header)
    );
    let summary = gui.bounds("sidebar-summary-Needs approval");
    assert!(summary.is_contained_within(&header));
    assert_eq!(summary.size.width, px(16.));
    gui.window.simulate_mouse_move(
        header.center() + point(px(1.), px(0.)),
        None,
        Modifiers::none(),
    );
    gui.advance_clock(Duration::from_secs(1));
    gui.bounds("tooltip-line-Needs approval");
    gui.click("sidebar-group-claude");
    gui.bounds("session-claude");
    gui.bounds("session-codex");
    assert!(gui.window.debug_bounds("sidebar-count-claude-2").is_none());
    codex.agent_program = None;
    codex.process = None;
    gui.feed(HostMessage::SessionChanged(Box::new(codex)));
    gui.bounds("session-codex");
    assert!(
        gui.window
            .debug_bounds("sidebar-icon-codex-codex")
            .is_none()
    );
}

#[gpui::test]
fn sidebar_drag_respects_group_boundaries_and_persists_order_and_collapse(cx: &mut TestAppContext) {
    let a = repository_session("a");
    let mut b = session("b");
    b.cwd = a.cwd.clone();
    b.git = a.git.clone();
    let c = repository_session("c");
    let sessions = [a, b, c];
    let state = StateDir::new();
    let mut workspace = state.load_layout();
    let pane = workspace.focused().unwrap();
    assign_saved_sessions(&mut workspace, &[(TabId(1), &sessions[0].id)]);
    for session in &sessions[1..] {
        workspace.add_tab(Some(pane), session.id.clone(), None, TabState::Live);
    }
    state.store_layout(&workspace);
    let mut gui = Gui::open(cx, state, true);
    gui.feed(HostMessage::Sessions(sessions.to_vec()));

    let second = gui.bounds("session-b").center();
    let other = gui.bounds("session-c");
    gui.drag(second, point(other.center().x, other.top() + px(4.)));
    assert!(gui.bounds("session-a").top() < gui.bounds("session-b").top());

    let first = gui.bounds("session-a");
    gui.drag(second, point(first.center().x, first.top() + px(4.)));
    assert!(gui.bounds("session-b").top() < gui.bounds("session-a").top());
    let other_head = gui.bounds("sidebar-group-c");
    let moved_head = gui.bounds("sidebar-group-b");
    gui.drag(
        moved_head.center(),
        point(other_head.center().x, other_head.bottom() - px(4.)),
    );
    assert!(gui.bounds("session-c").bottom() <= gui.bounds("sidebar-group-b").top());
    assert!(gui.bounds("session-b").top() < gui.bounds("session-a").top());
    gui.click("sidebar-group-b");
    gui.advance_clock(SAVE_DELAY + Duration::from_millis(1));

    let saved = gui.state.load_layout();
    let sessions = sessions
        .into_iter()
        .map(|info| (info.id.clone(), info))
        .collect();
    let groups = saved.sidebar_groups(&sessions);
    let order: Vec<Vec<_>> = groups
        .iter()
        .map(|group| {
            group
                .entries
                .iter()
                .map(|entry| entry.info.id.0.as_str())
                .collect()
        })
        .collect();
    assert_eq!(order, [vec!["c"], vec!["b", "a"]]);
    assert!(groups[1].collapsed);
    assert!(gui.window.debug_bounds("session-a").is_none());
    assert!(gui.window.debug_bounds("session-b").is_none());
}

#[gpui::test]
fn sidebar_drags_rows_within_the_folders_group(cx: &mut TestAppContext) {
    let mut home = session("home");
    home.cwd = Some(START.into());
    let mut notes = session("notes");
    notes.cwd = Some(Path::new(START).join("notes"));
    let mut unknown = session("unknown");
    unknown.cwd = None;
    let mut gui = Gui::with_tabs(cx, &[home, notes, unknown]);
    let first = gui.bounds("session-home");
    let from = gui.bounds("session-unknown").center();
    let modifiers = Modifiers::none();
    gui.window.simulate_mouse_move(from, None, modifiers);
    gui.window
        .simulate_mouse_down(from, MouseButton::Left, modifiers);
    gui.window
        .simulate_mouse_move(from + point(px(8.), px(0.)), MouseButton::Left, modifiers);
    gui.refresh();
    gui.bounds("sidebar-preview-Unknown folder");
    let to = point(first.center().x, first.top() + px(4.));
    gui.window
        .simulate_mouse_move(to, MouseButton::Left, modifiers);
    gui.refresh();
    gui.window
        .simulate_mouse_up(to, MouseButton::Left, modifiers);
    gui.refresh();
    assert!(gui.bounds("session-unknown").top() < gui.bounds("session-home").top());
    assert!(gui.bounds("session-home").top() < gui.bounds("session-notes").top());
    assert!(
        gui.bounds("sidebar-folder-notes-~/notes")
            .is_contained_within(&gui.bounds("session-notes"))
    );
}

#[gpui::test]
fn sidebar_opens_an_unassigned_session_in_a_tab(cx: &mut TestAppContext) {
    let first = session("first");
    let mut other = session("other");
    other.cwd = first.cwd.clone();
    let mut gui = Gui::with_tabs(cx, &[first]);
    gui.feed(HostMessage::SessionChanged(Box::new(other.clone())));
    gui.bounds("session-other");
    assert!(gui.window.debug_bounds("sidebar-no-tab-other").is_none());
    assert!(gui.window.debug_bounds("sidebar-group-other").is_none());
    gui.click("session-other");
    gui.bounds("tab-2");
    assert!(gui.window.debug_bounds("sidebar-no-tab-other").is_none());
    assert!(gui.requests().iter().any(|request| {
        matches!(request, ClientMessage::Attach { session, .. } if session == &other.id)
    }));
}

#[gpui::test]
fn close_refused_restores_the_tab_opened_from_the_sidebar(cx: &mut TestAppContext) {
    let first = session("first");
    let mut other = session("other");
    other.cwd = first.cwd.clone();
    other.process = Some("editor".into());
    let mut gui = Gui::with_tabs(cx, &[first]);
    gui.feed(HostMessage::SessionChanged(Box::new(other.clone())));
    let other_row = gui.bounds("session-other");
    gui.window
        .simulate_mouse_move(other_row.center(), None, Modifiers::none());
    gui.refresh();
    gui.requests();

    gui.click("close-session-other");
    assert_eq!(
        gui.requests(),
        [ClientMessage::Close {
            sessions: vec![other.id.clone()],
        }]
    );
    gui.click("session-other");
    gui.bounds("tab-2");
    gui.window.simulate_keystrokes("up");
    assert!(!gui.requests().iter().any(|request| matches!(
        request,
        ClientMessage::Attach { session, .. } | ClientMessage::Input { session, .. }
            if session == &other.id
    )));

    gui.feed(HostMessage::CloseRefused {
        sessions: vec![other.id.clone()],
        running: vec![RunningProgram {
            session: other.id.clone(),
            program: "editor".into(),
        }],
    });
    assert!(!gui.window.has_pending_prompt());
    let grid = gui.attachment(&other.id);
    let background = 0x204090;
    let mut frame = Gui::terminal_frame(
        &other.id,
        grid,
        Mode::APP_CURSOR,
        false,
        None,
        &[("editor output", &[])],
    );
    frame.styles[0].bg = Some(background);
    gui.feed_frame(frame);
    let body = gui.bounds("pane-body-1");
    assert!(gui.window.update(|window, _| {
        let body = body.scale(window.scale_factor());
        window.painted_quads().iter().any(|quad| {
            quad.background == hsla(background).into() && body.contains(&quad.bounds.center())
        })
    }));
    assert!(gui.terminal_requests().is_empty());
    gui.window.simulate_keystrokes("down");
    assert_eq!(gui.terminal_requests(), [input(&other.id, b"\x1bOB")]);
}

#[gpui::test]
fn sidebar_row_label_keeps_the_start_and_end_of_long_branches_and_folders(cx: &mut TestAppContext) {
    const TUNING: &str = "feature/invoice-retry-backoff-tuning";
    const METRICS: &str = "feature/invoice-retry-backoff-metrics";
    const NOTES: &str = "~/notes/previous-project-research/customer-interviews";
    let mut invoice = session("invoice");
    invoice.git = Some(GitInfo {
        root: "/gui/invoice".into(),
        repository: "/gui/invoice/.git".into(),
        repo: "billing".into(),
        worktree: None,
        head: GitHead::Branch(TUNING.into()),
    });
    let mut metrics = session("metrics");
    metrics.git = Some(GitInfo {
        root: "/gui/metrics".into(),
        head: GitHead::Branch(METRICS.into()),
        ..invoice.git.clone().unwrap()
    });
    let mut notes = session("notes");
    notes.cwd = Some(Path::new(START).join("notes/previous-project-research/customer-interviews"));
    let mut gui = Gui::with_tabs(cx, &[invoice, metrics, notes]);
    for (session, row, selector, label, is_branch, prefix, suffix) in [
        (
            "invoice",
            "session-invoice",
            "sidebar-branch-invoice-feature/invoice-retry-backoff-tuning",
            TUNING,
            true,
            "feature/",
            "ing",
        ),
        (
            "metrics",
            "session-metrics",
            "sidebar-branch-metrics-feature/invoice-retry-backoff-metrics",
            METRICS,
            true,
            "feature/",
            "ics",
        ),
        (
            "notes",
            "session-notes",
            "sidebar-folder-notes-~/notes/previous-project-research/customer-interviews",
            NOTES,
            false,
            "~/notes/",
            "ews",
        ),
    ] {
        let bounds = gui.bounds(selector);
        assert!(bounds.is_contained_within(&gui.bounds(row)));

        let text = StyledText::new(label);
        let layout = text.layout().clone();
        gui.window.draw(bounds.origin, bounds.size, |_, _| {
            div()
                .flex()
                .w(bounds.size.width)
                .h(bounds.size.height)
                .text_size(px(13.))
                .child(sidebar_row_label(
                    &SessionId(session.into()),
                    is_branch,
                    label,
                    text,
                ))
        });
        let rendered = layout.text();
        let (start, end) = rendered.split_once('…').expect(&rendered);
        assert!(
            start.starts_with(prefix) && label.starts_with(start),
            "{rendered}"
        );
        assert!(end.ends_with(suffix) && label.ends_with(end), "{rendered}");
    }
}

#[gpui::test]
fn seen_done_clears_the_sidebar_and_tab_badges(cx: &mut TestAppContext) {
    let mut finished = session("finished");
    let mut gui = Gui::with_tabs(cx, &[session("first"), finished.clone()]);
    let label_inset =
        |gui: &mut Gui| gui.bounds("label-finished").left() - gui.bounds("tab-2").left();
    let bare_inset = label_inset(&mut gui);
    let location = gui.bounds("sidebar-location-first-Folders");
    finished.status = Some(ProgramStatus {
        state: ProgramState::Done,
        kind: None,
        app: Some("codex".into()),
        title: None,
        message: None,
        progress: None,
        seen: false,
    });
    gui.feed(HostMessage::SessionChanged(Box::new(finished.clone())));
    let row = gui.bounds("session-finished");
    let status = gui.bounds("sidebar-status-finished");
    assert!(row.contains(&status.center()));
    assert!((status.center().y - row.center().y).abs() <= px(1.));
    assert!(location.center().y < row.top());
    assert!(label_inset(&mut gui) > bare_inset);

    gui.requests();
    gui.click("tab-2");
    assert!(gui.requests().contains(&ClientMessage::MarkSeen {
        session: finished.id.clone(),
    }));
    finished.status.as_mut().unwrap().seen = true;
    gui.feed(HostMessage::SessionChanged(Box::new(finished)));
    assert_eq!(gui.bounds("session-finished"), row);
    assert!(gui.window.debug_bounds("sidebar-status-finished").is_none());
    assert_eq!(label_inset(&mut gui), bare_inset);

    gui.window
        .simulate_mouse_move(location.center(), None, Modifiers::none());
    gui.refresh();
    assert_eq!(gui.bounds("sidebar-location-first-Folders"), location);
}

#[gpui::test]
fn open_session_tooltips_update_without_moving_the_pointer(cx: &mut TestAppContext) {
    let mut finished = session("finished");
    finished.git = Some(GitInfo {
        root: "/gui/finished".into(),
        repository: "/gui/finished/.git".into(),
        repo: "work".into(),
        worktree: None,
        head: GitHead::Branch("feature/finished".into()),
    });
    finished.process = Some("codex".into());
    finished.status = Some(ProgramStatus {
        state: ProgramState::Done,
        kind: None,
        app: Some("codex".into()),
        title: None,
        message: None,
        progress: None,
        seen: false,
    });
    let mut gui = Gui::with_tabs(cx, &[session("first"), finished.clone()]);
    for (anchor, updated_title) in [
        ("session-finished", "tooltip-line-Updated title"),
        ("tab-2", "tooltip-line-Updated title"),
    ] {
        gui.feed(HostMessage::SessionChanged(Box::new(finished.clone())));
        let hover = gui.bounds(anchor).center();
        gui.window
            .simulate_mouse_move(hover, None, Modifiers::none());
        gui.refresh();
        gui.advance_clock(Duration::from_millis(500));

        let path = gui.bounds("tooltip-line-/gui/finished");
        let branch = gui.bounds("tooltip-line-feature/finished");
        let title = gui.bounds("tooltip-line-codex");
        let done = gui.bounds("tooltip-line-Done");
        assert!(path.top() > hover.y);
        assert!(path.bottom() <= branch.top());
        assert!(title.bottom() <= done.top());
        if anchor == "session-finished" {
            assert!(done.bottom() <= path.top());
        } else {
            assert!(branch.bottom() <= title.top());
        }

        let mut seen = finished.clone();
        seen.status.as_mut().unwrap().seen = true;
        gui.feed(HostMessage::SessionChanged(Box::new(seen.clone())));
        assert_eq!(gui.bounds("tooltip-line-/gui/finished").size, path.size);
        assert_eq!(
            gui.bounds("tooltip-line-feature/finished").size,
            branch.size
        );
        assert_eq!(gui.bounds("tooltip-line-codex"), title);
        assert!(
            gui.window.debug_bounds("tooltip-line-Done").is_none(),
            "{anchor}"
        );

        seen.cwd = Some("/gui/updated".into());
        seen.git.as_mut().unwrap().head = GitHead::Branch("feature/updated".into());
        seen.status.as_mut().unwrap().title = Some("Updated title".into());
        gui.feed(HostMessage::SessionChanged(Box::new(seen)));
        for label in [
            "tooltip-line-/gui/updated",
            "tooltip-line-feature/updated",
            updated_title,
        ] {
            assert!(gui.bounds(label).top() > hover.y);
        }
    }

    gui.feed(HostMessage::SessionRemoved(finished.id));
    assert!(
        gui.window
            .debug_bounds("tooltip-line-/gui/updated")
            .is_none()
    );
}

#[gpui::test]
fn sidebar_tooltip_shows_the_tabs_custom_name(cx: &mut TestAppContext) {
    let mut info = session("renamed");
    info.process = Some("codex".into());
    info.title = Some("Program title".into());
    let mut gui = Gui::with_tabs(cx, &[info]);
    gui.window.dispatch_action(RenameTab);
    gui.refresh();
    gui.window.simulate_input("Custom name");
    gui.window.simulate_keystrokes("enter");
    gui.refresh();

    let hover = gui.bounds("session-renamed").center();
    gui.window
        .simulate_mouse_move(hover, None, Modifiers::none());
    gui.refresh();
    gui.advance_clock(Duration::from_millis(500));

    assert!(gui.bounds("tooltip-line-Custom name").top() > hover.y);
}

#[gpui::test]
fn open_tab_tooltip_keeps_the_recorded_folder_when_session_cwd_is_missing(cx: &mut TestAppContext) {
    let mut info = session("recorded");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let hover = gui.bounds("tab-1").center();
    gui.window
        .simulate_mouse_move(hover, None, Modifiers::none());
    gui.refresh();
    gui.advance_clock(Duration::from_millis(500));
    assert!(gui.bounds("tooltip-line-/gui/recorded").top() > hover.y);

    info.cwd = None;
    info.title = Some("Updated title".into());
    gui.feed(HostMessage::SessionChanged(Box::new(info)));

    assert!(gui.bounds("tooltip-line-Updated title").top() > hover.y);
    assert!(gui.bounds("tooltip-line-/gui/recorded").top() > hover.y);
}

#[gpui::test]
fn open_tab_tooltip_follows_the_restored_session(cx: &mut TestAppContext) {
    let first = session("first");
    let original = session("original");
    let mut gui = Gui::with_tabs(cx, &[first.clone(), original.clone()]);
    let hover = gui.bounds("tab-2").center();
    gui.window
        .simulate_mouse_move(hover, None, Modifiers::none());
    gui.refresh();
    gui.advance_clock(Duration::from_millis(500));
    assert!(gui.bounds("tooltip-line-/gui/original").top() > hover.y);

    gui.feed(HostMessage::Sessions(vec![first]));
    let restored_id = gui
        .requests()
        .into_iter()
        .find_map(|request| match request {
            ClientMessage::Create { session, cwd, .. } if cwd == Path::new("/gui/original") => {
                Some(session)
            }
            _ => None,
        })
        .expect("restore requests a replacement shell");
    assert_ne!(restored_id, original.id);

    let mut restored = session("restored");
    restored.id = restored_id.clone();
    gui.feed(HostMessage::SessionChanged(Box::new(restored)));
    gui.feed(HostMessage::Created {
        session: restored_id,
        result: Ok(()),
    });

    assert!(gui.bounds("tab-2").contains(&hover));
    assert!(gui.bounds("tooltip-line-/gui/restored").top() > hover.y);
    assert!(
        gui.window
            .debug_bounds("tooltip-line-/gui/original")
            .is_none()
    );
}

#[gpui::test]
fn cached_session_chrome_updates_after_output_in_another_pane() {
    let (paint, mut cx) = PaintTracking::with_test_context();
    let cx = &mut cx;
    let first = session("first");
    let mut second = session("second");
    let mut gui = Gui::with_split(cx, &first, &second);
    let requests = gui.requests();
    let first_grid = requests
        .iter()
        .find_map(|request| match request {
            ClientMessage::Attach { session, size, .. } if *session == first.id => Some(*size),
            _ => None,
        })
        .unwrap();
    let sidebar = gui.bounds("sidebar-sessions");
    let second_tab = gui.bounds("tab-2");
    let status_line = gui.bounds("status-line");
    let chrome_color = hsla(Appearance::Dark.theme().chrome);
    let painted_chrome = |gui: &mut Gui| {
        gui.window.update(|window, _| {
            window
                .painted_quads()
                .into_iter()
                .filter(|quad| quad.background == chrome_color.into())
                .map(|quad| quad.bounds)
                .collect::<Vec<_>>()
        })
    };
    let before_output = painted_chrome(&mut gui);
    let sidebar_tiles = paint.tiles(&mut gui, "session-second");
    let tab_tiles = paint.tiles(&mut gui, "tab-2");
    let status_tiles = paint.tiles(&mut gui, "status-line");
    let mut unchanged_display = second.clone();
    unchanged_display.pid += 1;
    gui.host
        .send(HostMessage::SessionChanged(Box::new(unchanged_display)));
    gui.host.send_frame(Gui::terminal_frame(
        &first.id,
        first_grid,
        Mode::empty(),
        false,
        None,
        &[("output", &[])],
    ));
    gui.refresh();
    assert!(!before_output.is_empty());
    assert_eq!(painted_chrome(&mut gui), before_output);
    assert_eq!(paint.tiles(&mut gui, "session-second"), sidebar_tiles);
    assert_eq!(paint.tiles(&mut gui, "tab-2"), tab_tiles);
    assert_eq!(paint.tiles(&mut gui, "status-line"), status_tiles);

    second.title = Some("new conversation".into());
    gui.host
        .send(HostMessage::SessionChanged(Box::new(second.clone())));
    gui.refresh();
    assert!(gui.window.debug_bounds("label-new conversation").is_none());
    assert_eq!(paint.tiles(&mut gui, "session-second"), sidebar_tiles);

    second.cwd = Some(PathBuf::from("/gui/renamed"));
    gui.host
        .send(HostMessage::SessionChanged(Box::new(second.clone())));
    gui.refresh();
    assert!(second_tab.contains(&gui.bounds("label-renamed").center()));

    second.status = Some(ProgramStatus {
        state: ProgramState::Working,
        kind: None,
        app: None,
        title: None,
        message: None,
        progress: Some(42),
        seen: false,
    });
    gui.host
        .send(HostMessage::SessionChanged(Box::new(second.clone())));
    gui.refresh();
    assert!(second_tab.contains(&gui.bounds("working-spinner-14").center()));
    assert!(sidebar.contains(&gui.bounds("sidebar-status-second").center()));

    gui.window.simulate_keystrokes("cmd-]");
    gui.refresh();
    assert!(status_line.contains(&gui.bounds("label-/gui/renamed").center()));

    let group = gui.bounds("sidebar-group-first").center();
    gui.window.simulate_click(group, Modifiers::none());
    gui.refresh();
    second.status.as_mut().unwrap().progress = Some(78);
    gui.host.send(HostMessage::SessionChanged(Box::new(second)));
    gui.refresh();
    assert!(sidebar.contains(&gui.bounds("sidebar-summary-Working 78%").center()));
    assert!(gui.window.debug_bounds("sidebar-status-second").is_none());
    let collapsed_head = gui.bounds("working-spinner-head-16");
    gui.advance_clock(Duration::from_millis(100));
    assert_ne!(gui.bounds("working-spinner-head-16"), collapsed_head);
}

#[gpui::test]
fn cached_terminal_repaints_for_focus_font_theme_and_split_size(cx: &mut TestAppContext) {
    let first = session("first");
    let second = session("second");
    let mut gui = Gui::with_split(cx, &first, &second);
    let sidebar = gui.bounds("sidebar-sessions");
    let tab = gui.bounds("tab-bar-2");
    let status = gui.bounds("status-line");
    let left_area = gui.bounds("pane-body-1");
    let right_area = gui.bounds("pane-body-2");
    let scale = gui.window.update(|window, _| window.scale_factor());
    let requests = gui.requests();
    let mut frames = [&first, &second].map(|info| {
        let grid = requests
            .iter()
            .find_map(|request| match request {
                ClientMessage::Attach { session, size, .. } if *session == info.id => Some(*size),
                _ => None,
            })
            .unwrap();
        let mut frame =
            Gui::terminal_frame(&info.id, grid, Mode::empty(), true, None, &[("abc", &[])]);
        frame.cursor = Some(Cursor {
            row: 0,
            col: 1,
            visible_shape: Some(CursorShape::Block),
        });
        frame
    });
    let quads = |gui: &mut Gui| gui.window.update(|window, _| window.painted_quads());
    let cursors = |gui: &mut Gui| {
        let color = hsla(Appearance::Dark.theme().cursor);
        let mut cursors: Vec<_> = quads(gui)
            .into_iter()
            .filter(|quad| quad.background == color.into() || quad.border_color == color)
            .collect();
        cursors.sort_by_key(|quad| quad.bounds.left());
        cursors.dedup_by_key(|quad| quad.bounds);
        let [left, right]: [Quad; 2] = cursors.try_into().unwrap();
        (left, right)
    };
    for frame in &frames {
        gui.host.send_frame(frame.clone());
    }
    gui.refresh();
    let (left, right) = cursors(&mut gui);
    assert!(left.border_color.is_transparent());
    assert!(!right.border_color.is_transparent());

    frames[0].cursor.as_mut().unwrap().col += 1;
    gui.host.send_frame(frames[0].clone());
    gui.refresh();
    let (updated_left, cached_right) = cursors(&mut gui);
    assert!(updated_left.bounds.left() > left.bounds.left());
    assert_eq!(cached_right.bounds, right.bounds);
    assert_eq!(cached_right.border_color, right.border_color);

    let right_position = right_area.center();
    gui.window.simulate_click(right_position, Modifiers::none());
    gui.refresh();
    let (left, right) = cursors(&mut gui);
    assert!(!left.border_color.is_transparent());
    assert!(right.border_color.is_transparent());

    gui.window.simulate_keystrokes("cmd-=");
    gui.refresh();
    let (larger_left, larger_right) = cursors(&mut gui);
    assert!(larger_left.bounds.size.height > left.bounds.size.height);
    assert!(larger_right.bounds.size.height > right.bounds.size.height);

    cx.update(|cx| {
        crate::preferences::save_change(
            |settings| {
                settings.appearance = fief_model::settings::AppearanceSetting::Light;
            },
            cx,
        )
        .unwrap()
    });
    gui.refresh();
    let theme = Appearance::Light.theme();
    let light_quads = quads(&mut gui);
    for (region, area, color) in [
        ("sidebar", sidebar, theme.chrome),
        ("tab bar", tab, theme.tab_strip),
        ("status line", status, theme.chrome),
    ] {
        let center = area.center().scale(scale);
        assert!(
            light_quads
                .iter()
                .any(|quad| quad.background == hsla(color).into() && quad.bounds.contains(&center)),
            "{region} did not repaint with the light theme"
        );
    }
    for area in [left_area, right_area] {
        let area = area.scale(scale);
        assert!(light_quads.iter().any(|quad| {
            quad.background == hsla(theme.selection).into() && area.contains(&quad.bounds.center())
        }));
    }

    gui.requests();
    let divider = point(
        (left_area.right() + right_area.left()) / 2.,
        left_area.center().y,
    );
    gui.window
        .simulate_mouse_down(divider, MouseButton::Left, Modifiers::none());
    gui.window.simulate_mouse_move(
        divider + point(px(70.), px(0.)),
        Some(MouseButton::Left),
        Modifiers::none(),
    );
    gui.refresh();
    let new_left = gui.bounds("pane-body-1");
    let new_right = gui.bounds("pane-body-2");
    assert!(new_left.size.width > left_area.size.width);
    assert!(new_right.left() > right_area.left());
    let requests = gui.requests();
    for info in [first, second] {
        let id = &info.id;
        assert!(
            requests.iter().any(
                |request| matches!(request, ClientMessage::Resize { session, .. } if session == id)
            ),
            "{requests:?}"
        );
    }
}

#[derive(Default)]
struct SpinnerLayerState {
    surface: Option<Surface>,
    sprites: HashMap<SpinnerId, Sprite>,
    updates: usize,
}

#[derive(Clone, Default)]
struct RecordingSpinnerLayers(Rc<RefCell<SpinnerLayerState>>);

impl SpinnerLayers for RecordingSpinnerLayers {
    fn apply(&mut self, surface: Surface, changes: &[Change]) {
        let mut state = self.0.borrow_mut();
        state.surface = Some(surface);
        state.updates += 1;
        for change in changes {
            if let Some(sprite) = &change.sprite {
                state.sprites.insert(change.id, sprite.clone());
            } else {
                state.sprites.remove(&change.id);
            }
        }
    }
}

impl RecordingSpinnerLayers {
    fn install(gui: &mut Gui) -> Self {
        let layers = Self::default();
        gui.window.update(|window, cx| {
            SpinnerClock::install_layers(window, cx, Box::new(layers.clone()));
        });
        layers
    }

    fn sprite_at(&self, bounds: Bounds<Pixels>) -> Sprite {
        self.0
            .borrow()
            .sprites
            .values()
            .find(|sprite| sprite.bounds == bounds)
            .cloned()
            .unwrap_or_else(|| panic!("no spinner at {bounds:?}: {:?}", self.0.borrow().sprites))
    }
}

fn working_session(mut info: SessionInfo) -> SessionInfo {
    info.status = Some(ProgramStatus {
        state: ProgramState::Working,
        kind: None,
        app: None,
        title: None,
        message: None,
        progress: None,
        seen: false,
    });
    info
}

fn assert_spinner_path(
    gui: &mut Gui,
    layers: &RecordingSpinnerLayers,
    bounds: Bounds<Pixels>,
    head: &'static str,
    native: bool,
    gpui: bool,
) {
    assert_eq!(layers.sprite_at(bounds).visible, native);
    assert_eq!(
        gui.window
            .debug_bounds(head)
            .is_some_and(|dot| bounds.contains(&dot.center())),
        gpui,
        "{head} at {bounds:?}",
    );
}

#[gpui::test]
fn unobstructed_working_badges_use_native_layers_without_scheduling_frames(
    cx: &mut TestAppContext,
) {
    let mut first = session("first");
    first.cwd = None;
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&first));
    let layers = RecordingSpinnerLayers::install(&mut gui);
    let frames = Rc::new(Cell::new(0));
    gui.window.update(|window, cx| {
        let root = window.root::<Root>().unwrap().unwrap();
        window.replace_root(cx, |_, _| FrameCounter {
            root,
            frames: frames.clone(),
        });
    });
    gui.feed(HostMessage::SessionChanged(Box::new(working_session(
        first.clone(),
    ))));
    let sidebar = gui.bounds("working-spinner-16");
    let tab = gui.bounds("working-spinner-14");
    for (bounds, head) in [
        (sidebar, "working-spinner-head-16"),
        (tab, "working-spinner-head-14"),
    ] {
        assert_spinner_path(&mut gui, &layers, bounds, head, true, false);
        let sprite = layers.sprite_at(bounds);
        assert_eq!(sprite.clip, bounds);
        assert_eq!(sprite.color, Appearance::Dark.theme().working);
    }
    assert_eq!(
        layers.0.borrow().surface.unwrap().timing.interval,
        Duration::from_millis(100)
    );
    assert!(!cx.dispatcher.advance_clock_to_next_timer());
    let updates = layers.0.borrow().updates;
    let frame_count = frames.get();
    gui.advance_clock(Duration::from_millis(1200));
    assert_eq!(frames.get(), frame_count);
    assert_eq!(
        gui.window
            .update(|window, cx| window.simulate_next_frame(cx)),
        0
    );
    gui.window.update(|window, _| window.refresh());
    gui.refresh();
    assert_eq!(layers.0.borrow().updates, updates);

    cx.update(|cx| cx.global_mut::<SettingsGlobal>().0.max_refresh_rate = RefreshRate::Hz5);
    gui.refresh();
    assert_eq!(
        layers.0.borrow().surface.unwrap().timing.interval,
        Duration::from_millis(200)
    );
    assert!(!cx.dispatcher.advance_clock_to_next_timer());

    gui.window
        .simulate_visibility_change(WindowVisibility::Hidden);
    assert!(!layers.sprite_at(tab).visible);
    assert!(!cx.dispatcher.advance_clock_to_next_timer());
    gui.window
        .simulate_visibility_change(WindowVisibility::Visible);
    gui.refresh();
    assert_spinner_path(
        &mut gui,
        &layers,
        tab,
        "working-spinner-head-14",
        true,
        false,
    );
    gui.feed(HostMessage::SessionChanged(Box::new(first)));
    assert!(layers.0.borrow().sprites.is_empty());
    assert!(!cx.dispatcher.advance_clock_to_next_timer());
}

struct SpinnerFrame {
    native: Vec<Sprite>,
    dots: Vec<Bounds<Pixels>>,
}

impl SpinnerFrame {
    fn path_at(&self, bounds: Bounds<Pixels>) -> (bool, bool) {
        (
            self.native
                .iter()
                .any(|sprite| sprite.visible && sprite.bounds == bounds),
            self.dots.iter().any(|dot| bounds.contains(&dot.center())),
        )
    }
}

struct SpinnerFrameRecorder {
    root: Entity<Root>,
    layers: RecordingSpinnerLayers,
    frames: Rc<RefCell<Vec<SpinnerFrame>>>,
}

impl gpui::Render for SpinnerFrameRecorder {
    fn render(
        &mut self,
        _: &mut gpui::Window,
        _: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        let layers = self.layers.clone();
        let frames = self.frames.clone();
        div().size_full().child(self.root.clone()).child(
            canvas(
                |_, _, _| (),
                move |_, (), window, cx| {
                    let layers = layers.clone();
                    let frames = frames.clone();
                    window.defer(cx, move |window, cx| {
                        let scale = window.scale_factor();
                        let theme = crate::appearance::theme(cx);
                        let dots = window
                            .painted_quads()
                            .into_iter()
                            .filter_map(|quad| {
                                let bounds = quad.bounds.map(|p| px(p.0 / scale));
                                (quad.background == hsla(theme.working).into()
                                    && bounds.size.width <= px(4.)
                                    && bounds.size.height <= px(4.))
                                .then_some(bounds)
                            })
                            .collect();
                        frames.borrow_mut().push(SpinnerFrame {
                            native: layers.0.borrow().sprites.values().cloned().collect(),
                            dots,
                        });
                    });
                },
            )
            .absolute()
            .size_0(),
        )
    }
}

fn record_spinner_frames(
    gui: &mut Gui,
    layers: &RecordingSpinnerLayers,
) -> Rc<RefCell<Vec<SpinnerFrame>>> {
    let frames = Rc::default();
    gui.window.update(|window, cx| {
        let root = window.root::<Root>().unwrap().unwrap();
        window.replace_root(cx, |_, _| SpinnerFrameRecorder {
            root,
            layers: layers.clone(),
            frames: Rc::clone(&frames),
        });
    });
    frames
}

fn assert_native_spinner_frames(frames: &[SpinnerFrame], bounds: Bounds<Pixels>) {
    assert!(!frames.is_empty());
    for frame in frames {
        assert_eq!(frame.path_at(bounds), (true, false), "{bounds:?}");
    }
}

#[track_caller]
fn assert_native_spinner_quiet(
    gui: &mut Gui,
    layers: &RecordingSpinnerLayers,
    frames: &RefCell<Vec<SpinnerFrame>>,
) {
    let count = frames.borrow().len();
    let updates = layers.0.borrow().updates;
    gui.advance_clock(Duration::from_millis(1200));
    assert_eq!(frames.borrow().len(), count);
    assert_eq!(layers.0.borrow().updates, updates);
    assert_eq!(
        gui.window
            .update(|window, cx| window.simulate_next_frame(cx)),
        0
    );
    gui.window.update(|window, _| window.refresh());
    gui.refresh();
    assert_eq!(layers.0.borrow().updates, updates);
}

#[gpui::test]
fn tooltips_menus_and_tab_drag_previews_clip_native_working_badges(cx: &mut TestAppContext) {
    let first = session("first");
    let second = session("second");
    let mut gui = Gui::with_tabs(cx, &[first.clone(), second]);
    let layers = RecordingSpinnerLayers::install(&mut gui);
    let frames = record_spinner_frames(&mut gui, &layers);
    gui.feed(HostMessage::SessionChanged(Box::new(working_session(
        first,
    ))));
    let tab = gui.bounds("working-spinner-14");
    let sidebar = gui.bounds("working-spinner-16");
    let hover = tab.origin - point(px(3.), px(5.));
    let away = gui.bounds("pane-body-1").center();
    assert!(gui.bounds("tab-1").contains(&hover));

    gui.window
        .simulate_mouse_move(hover, None, Modifiers::none());
    gui.refresh();
    frames.borrow_mut().clear();
    gui.advance_clock(Duration::from_millis(500));
    let tooltip = gui.bounds("tooltip-line-/gui/first");
    let sprite = layers.sprite_at(tab);
    assert_eq!(sprite.bodies().len(), 1);
    assert!(sprite.bodies()[0].shape.bounds.contains(&tooltip.center()));
    assert_eq!(sprite.bodies()[0].shape.corners.top_left, px(6.));
    assert!(sprite.shades().is_empty());
    assert!(frames.borrow()[0].native.contains(&sprite));
    assert_native_spinner_frames(&frames.borrow(), tab);
    assert_native_spinner_frames(&frames.borrow(), sidebar);
    assert_native_spinner_quiet(&mut gui, &layers, &frames);

    gui.window
        .simulate_mouse_move(away, None, Modifiers::none());
    gui.refresh();
    assert!(layers.sprite_at(tab).bodies().is_empty());

    frames.borrow_mut().clear();
    gui.window
        .simulate_mouse_down(hover, MouseButton::Right, Modifiers::none());
    gui.window
        .simulate_mouse_up(hover, MouseButton::Right, Modifiers::none());
    gui.refresh();
    let menu = gui.bounds("context-menu");
    let sprite = layers.sprite_at(tab);
    assert_eq!(sprite.bodies().len(), 1);
    assert_eq!(sprite.bodies()[0].shape.bounds, menu);
    assert_eq!(sprite.bodies()[0].shape.corners.top_left, px(8.));
    assert!(matches!(sprite.shades(), [shade]
        if matches!(shade.paint, ShadePaint::Shadow { shape, offset, blur_radius, color }
            if shape.bounds == menu && offset == point(px(0.), px(4.))
                && blur_radius == px(12.) && color == crate::theme::popover_shadow(Appearance::Dark.theme())[0].color)));
    assert!(frames.borrow()[0].native.contains(&sprite));
    assert_native_spinner_frames(&frames.borrow(), tab);
    assert_native_spinner_frames(&frames.borrow(), sidebar);
    assert_native_spinner_quiet(&mut gui, &layers, &frames);
    gui.window.simulate_keystrokes("escape");
    gui.refresh();
    assert!(layers.sprite_at(tab).bodies().is_empty());
    assert!(layers.sprite_at(tab).shades().is_empty());

    let second = gui.bounds("tab-2");
    let from = second.origin + point(px(4.), px(4.));
    gui.window
        .simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
    frames.borrow_mut().clear();
    gui.window.simulate_mouse_move(
        from + point(px(8.), px(0.)),
        MouseButton::Left,
        Modifiers::none(),
    );
    gui.refresh();
    assert!(layers.sprite_at(tab).bodies().is_empty());
    assert!(layers.sprite_at(sidebar).bodies().is_empty());

    let over_tab = tab.origin + point(px(8.), px(4.));
    gui.window
        .simulate_mouse_move(over_tab, MouseButton::Left, Modifiers::none());
    gui.refresh();
    let preview = gui.bounds("tab-drag-preview");
    let sprite = layers.sprite_at(tab);
    assert_eq!(sprite.bodies().len(), 1);
    assert_eq!(sprite.bodies()[0].shape.bounds, preview);
    assert_eq!(sprite.bodies()[0].shape.corners.top_left, px(6.));
    assert!(sprite.shades().is_empty());
    assert!(layers.sprite_at(sidebar).bodies().is_empty());
    assert_native_spinner_frames(&frames.borrow(), tab);
    assert_native_spinner_frames(&frames.borrow(), sidebar);
    assert_native_spinner_quiet(&mut gui, &layers, &frames);

    gui.window
        .simulate_mouse_up(away, MouseButton::Left, Modifiers::none());
    gui.window
        .simulate_mouse_move(away, None, Modifiers::none());
    gui.refresh();
    assert!(layers.sprite_at(tab).bodies().is_empty());
}

#[gpui::test]
fn floating_frame_and_menu_apply_overlapping_covers_to_a_native_badge(cx: &mut TestAppContext) {
    let first = session("first");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&first));
    let layers = RecordingSpinnerLayers::install(&mut gui);
    let frames = record_spinner_frames(&mut gui, &layers);
    gui.feed(HostMessage::SessionChanged(Box::new(working_session(
        first,
    ))));
    let tab = gui.bounds("working-spinner-14");
    let sidebar = gui.bounds("working-spinner-16");
    gui.click("status-floating");
    assert!(layers.sprite_at(tab).bodies().is_empty());

    let original = gui.bounds("floating-pane");
    let from = gui.bounds("floating-move-area").center();
    let below_tab = from + point(tab.left(), tab.bottom() + px(12.)) - original.origin;
    gui.window
        .simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
    frames.borrow_mut().clear();
    gui.window
        .simulate_mouse_move(below_tab, MouseButton::Left, Modifiers::none());
    gui.refresh();
    assert!(gui.bounds("floating-pane").top() > tab.bottom());
    let sprite = layers.sprite_at(tab);
    assert!(sprite.bodies().is_empty());
    let [shade] = sprite.shades() else {
        panic!("expected only the wide floating shadow: {sprite:?}");
    };
    assert!(
        matches!(shade.paint, ShadePaint::Shadow { blur_radius, .. } if blur_radius == px(32.))
    );

    let over_tab = from + tab.origin + point(px(4.), px(4.)) - original.origin;
    gui.window
        .simulate_mouse_move(over_tab, MouseButton::Left, Modifiers::none());
    gui.window
        .simulate_mouse_up(over_tab, MouseButton::Left, Modifiers::none());
    gui.refresh();
    let floating = gui.bounds("floating-pane");
    let sprite = layers.sprite_at(tab);
    assert_eq!(sprite.bodies().len(), 1);
    assert_eq!(sprite.bodies()[0].shape.bounds, floating);
    assert_eq!(
        sprite.bodies()[0].shape.corners.top_left,
        crate::geometry::FLOATING_RADIUS
    );
    assert_eq!(sprite.shades().len(), 2);
    assert!(layers.sprite_at(sidebar).bodies().is_empty());
    assert_native_spinner_frames(&frames.borrow(), tab);
    assert_native_spinner_quiet(&mut gui, &layers, &frames);

    let hover = tab.origin - point(px(3.), px(5.));
    gui.window
        .simulate_mouse_down(hover, MouseButton::Right, Modifiers::none());
    gui.window
        .simulate_mouse_up(hover, MouseButton::Right, Modifiers::none());
    gui.refresh();
    let menu = gui.bounds("context-menu");
    let sprite = layers.sprite_at(tab);
    assert_eq!(
        sprite
            .bodies()
            .iter()
            .map(|body| body.shape.bounds)
            .collect::<Vec<_>>(),
        [floating, menu]
    );
    assert!(
        !sprite.bodies()[0]
            .clip
            .intersect(&sprite.bodies()[1].clip)
            .intersect(&floating)
            .intersect(&menu)
            .is_empty()
    );
    assert_eq!(
        sprite
            .shades()
            .iter()
            .map(|shade| match shade.paint {
                ShadePaint::Shadow { blur_radius, .. } => blur_radius,
                ShadePaint::Gradient { .. } => panic!("unexpected gradient"),
            })
            .collect::<Vec<_>>(),
        [px(32.), px(3.), px(12.)]
    );
    assert_native_spinner_frames(&frames.borrow(), tab);
    assert_native_spinner_quiet(&mut gui, &layers, &frames);

    gui.window.simulate_keystrokes("escape");
    gui.refresh();
    assert_eq!(layers.sprite_at(tab).bodies().len(), 1);
    gui.click("floating-hide");
    assert!(layers.sprite_at(tab).bodies().is_empty());
    assert!(layers.sprite_at(tab).shades().is_empty());
}

struct PaneControlsSpinnerView {
    root: Entity<Root>,
    bounds: Bounds<Pixels>,
    frames: Rc<Cell<usize>>,
}

impl gpui::Render for PaneControlsSpinnerView {
    fn render(
        &mut self,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        SpinnerClock::clear_view(cx.entity_id(), window, cx);
        let frames = self.frames.clone();
        div()
            .relative()
            .size_full()
            .on_children_prepainted(move |_, _, _| frames.set(frames.get() + 1))
            .child(self.root.clone())
            .child(
                div()
                    .absolute()
                    .left(self.bounds.left())
                    .top(self.bounds.top())
                    .child(WorkingSpinner {
                        size: self.bounds.size.width,
                        color: appearance::theme(cx).working,
                        region: RootRegion::TabBar(PaneId(1)),
                        floating: false,
                    }),
            )
    }
}

#[gpui::test]
fn pane_controls_cover_a_native_spinner_with_two_rounded_buttons(cx: &mut TestAppContext) {
    let mut info = session("main");
    info.cwd = None;
    let mut gui = Gui::with_tabs(cx, &[info]);
    let layers = RecordingSpinnerLayers::install(&mut gui);
    let [right, down] = ["split-right-1", "split-down-1"].map(|selector| gui.bounds(selector));
    let gap = point((right.right() + down.left()) / 2., right.center().y);
    let bounds = Bounds::from_corners(gap - point(px(7.), px(7.)), gap + point(px(7.), px(7.)));
    let frames = Rc::new(Cell::new(0));
    gui.window.update(|window, cx| {
        let root = window.root::<Root>().unwrap().unwrap();
        window.replace_root(cx, |_, _| PaneControlsSpinnerView {
            root,
            bounds,
            frames: frames.clone(),
        });
    });
    gui.refresh();

    let sprite = layers.sprite_at(bounds);
    assert!(sprite.visible);
    assert!(sprite.shades().is_empty());
    assert_eq!(sprite.bodies().len(), 2);
    for button in [right, down] {
        let body = sprite
            .bodies()
            .iter()
            .find(|body| body.shape.bounds == button)
            .unwrap();
        assert_eq!(body.shape.corners, gpui::Corners::all(px(4.)));
        assert!(!body.shape.bounds.intersect(&body.clip).contains(&gap));
    }
    let updates = layers.0.borrow().updates;
    let frame_count = frames.get();
    gui.advance_clock(Duration::from_millis(1200));
    assert_eq!(frames.get(), frame_count);
    assert_eq!(layers.0.borrow().updates, updates);
    assert_eq!(
        gui.window
            .update(|window, cx| window.simulate_next_frame(cx)),
        0
    );
}

#[gpui::test]
fn native_working_badges_follow_the_tab_strip_clip_and_edge_fade(cx: &mut TestAppContext) {
    let sessions = ["one", "two", "three", "four", "five", "six"].map(session);
    let mut gui = Gui::with_tabs(cx, &sessions);
    let layers = RecordingSpinnerLayers::install(&mut gui);
    let frames = record_spinner_frames(&mut gui, &layers);
    gui.window.simulate_resize(size(px(640.), px(720.)));
    gui.refresh();
    gui.feed(HostMessage::SessionChanged(Box::new(working_session(
        sessions[0].clone(),
    ))));
    let strip = gui.bounds("tab-strip-1");
    let tab = gui.bounds("working-spinner-14");
    let sidebar = gui.bounds("working-spinner-16");
    let shift = tab.left() - strip.left() + tab.size.width / 2.;
    assert_spinner_path(
        &mut gui,
        &layers,
        tab,
        "working-spinner-head-14",
        true,
        false,
    );

    frames.borrow_mut().clear();
    gui.wheel_over("tab-strip-1", ScrollDelta::Pixels(point(-shift, px(0.))));
    let clipped = gui.bounds("working-spinner-14");
    let clip = clipped.intersect(&strip);
    assert!(!clip.is_empty() && clip != clipped);
    let fade = gui.bounds("tab-fade-left-1");
    let sprite = layers.sprite_at(clipped);
    let theme = Appearance::Dark.theme();
    let shadow = hsla(theme.shadow).opacity(theme.tab_edge_shadow_opacity);
    assert_eq!(sprite.clip, clip);
    assert!(sprite.bodies().is_empty());
    assert!(matches!(sprite.shades(), [shade]
    if shade.clip == fade.intersect(&clip)
        && shade.paint == ShadePaint::Gradient {
            bounds: fade,
            colors: HorizontalGradient { left: shadow, right: shadow.opacity(0.) },
        }));
    assert_native_spinner_frames(&frames.borrow(), clipped);
    assert_native_spinner_frames(&frames.borrow(), sidebar);
    assert_native_spinner_quiet(&mut gui, &layers, &frames);

    frames.borrow_mut().clear();
    gui.wheel_over("tab-strip-1", ScrollDelta::Pixels(point(shift, px(0.))));
    assert!(gui.window.debug_bounds("tab-fade-left-1").is_none());
    assert!(layers.sprite_at(tab).shades().is_empty());
    assert_native_spinner_frames(&frames.borrow(), tab);

    gui.wheel_over(
        "tab-strip-1",
        ScrollDelta::Pixels(point(px(-2000.), px(0.))),
    );
    assert!(
        layers
            .0
            .borrow()
            .sprites
            .values()
            .all(|sprite| sprite.bounds != tab && sprite.bounds != clipped)
    );
    gui.click("tab-list-1");
    let in_menu = gui.bounds("working-spinner-14");
    assert!(gui.bounds("tab-list-item-1").contains(&in_menu.center()));
    assert!(layers.sprite_at(in_menu).bodies().is_empty());
    assert_spinner_path(
        &mut gui,
        &layers,
        in_menu,
        "working-spinner-head-14",
        true,
        false,
    );
    gui.window.simulate_keystrokes("escape");
    gui.refresh();
    assert!(
        layers
            .0
            .borrow()
            .sprites
            .values()
            .all(|sprite| sprite.bounds != in_menu)
    );
}

struct CachedSpinnerCover {
    renders: Rc<Cell<usize>>,
    shown: bool,
}

impl gpui::Render for CachedSpinnerCover {
    fn render(
        &mut self,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        self.renders.set(self.renders.get() + 1);
        SpinnerClock::clear_view(cx.entity_id(), window, cx);
        let shadow = hsla(Appearance::Dark.theme().shadow).opacity(0.25);
        let clear = shadow.opacity(0.);
        div().size_full().when(self.shown, |cover| {
            cover.child(SpinnerOccluder::fade(
                div().size_full().bg(linear_gradient(
                    90.,
                    linear_color_stop(shadow, 0.),
                    linear_color_stop(clear, 1.),
                )),
                Layer::TabFade,
                RootRegion::TabBar(PaneId(1)),
                HorizontalGradient {
                    left: shadow,
                    right: clear,
                },
            ))
        })
    }
}

struct SpinnerCoverLifetimeView {
    root: Entity<Root>,
    fade: Entity<CachedSpinnerCover>,
    bounds: Bounds<Pixels>,
    body_shown: bool,
}

impl gpui::Render for SpinnerCoverLifetimeView {
    fn render(
        &mut self,
        _: &mut gpui::Window,
        _: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        let position = || {
            div()
                .absolute()
                .left(self.bounds.left())
                .top(self.bounds.top())
                .w(self.bounds.size.width)
                .h(self.bounds.size.height)
        };
        div()
            .relative()
            .size_full()
            .child(self.root.clone())
            .child(self.fade.clone().cached(position().style().clone()))
            .when(self.body_shown, |root| {
                root.child(SpinnerOccluder::new(
                    position().bg(hsla(Appearance::Dark.theme().raised)),
                    Layer::Menu,
                    None,
                ))
            })
    }
}

#[gpui::test]
fn per_frame_spinner_cover_expires_while_cached_cover_persists(cx: &mut TestAppContext) {
    let mut first = session("first");
    first.cwd = None;
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&first));
    let layers = RecordingSpinnerLayers::install(&mut gui);
    gui.feed(HostMessage::SessionChanged(Box::new(working_session(
        first,
    ))));
    let tab = gui.bounds("working-spinner-14");
    let renders = Rc::new(Cell::new(0));
    let (view, fade) = gui.window.update(|window, cx| {
        let root = window.root::<Root>().unwrap().unwrap();
        let fade = cx.new(|_| CachedSpinnerCover {
            renders: renders.clone(),
            shown: true,
        });
        let view = window.replace_root(cx, |_, _| SpinnerCoverLifetimeView {
            root,
            fade: fade.clone(),
            bounds: tab,
            body_shown: true,
        });
        (view, fade)
    });
    gui.refresh();
    let covered = layers.sprite_at(tab);
    assert!(covered.visible);
    assert_eq!(covered.bodies().len(), 1);
    assert_eq!(covered.shades().len(), 1);
    assert!(!cx.dispatcher.advance_clock_to_next_timer());

    let renders_before = renders.get();
    gui.window.update(|_, cx| {
        view.update(cx, |view, cx| {
            view.body_shown = false;
            cx.notify();
        })
    });
    gui.refresh();
    assert_eq!(renders.get(), renders_before);
    let cached = layers.sprite_at(tab);
    assert!(cached.visible);
    assert!(cached.bodies().is_empty());
    assert_eq!(cached.shades(), covered.shades());
    assert!(!cx.dispatcher.advance_clock_to_next_timer());

    gui.window.update(|_, cx| {
        fade.update(cx, |fade, cx| {
            fade.shown = false;
            cx.notify();
        })
    });
    gui.refresh();
    assert_eq!(renders.get(), renders_before + 1);
    assert!(layers.sprite_at(tab).shades().is_empty());
}

#[gpui::test]
fn native_working_badges_follow_the_sidebar_clip_and_remove_scrolled_out_layers(
    cx: &mut TestAppContext,
) {
    let first = session("aaa");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&first));
    let layers = RecordingSpinnerLayers::install(&mut gui);
    let sessions = std::iter::once(working_session(first))
        .chain((0..25).map(|index| session(&format!("session-{index:02}"))))
        .collect();
    gui.feed(HostMessage::Sessions(sessions));
    let list = gui.bounds("sidebar-sessions");
    let sidebar = gui.bounds("working-spinner-16");
    let tab = gui.bounds("working-spinner-14");
    let shift = sidebar.top() - list.top() + sidebar.size.height / 2.;
    gui.wheel_over(
        "sidebar-sessions",
        ScrollDelta::Pixels(point(px(0.), -shift)),
    );
    let clipped = gui.bounds("working-spinner-16");
    let clip = clipped.intersect(&list);
    assert!(!clip.is_empty() && clip != clipped);
    assert_eq!(layers.sprite_at(clipped).clip, clip);
    assert_spinner_path(
        &mut gui,
        &layers,
        clipped,
        "working-spinner-head-16",
        true,
        false,
    );

    gui.wheel_over(
        "sidebar-sessions",
        ScrollDelta::Pixels(point(px(0.), px(-100.))),
    );
    let active: Vec<_> = layers
        .0
        .borrow()
        .sprites
        .values()
        .map(|sprite| sprite.bounds)
        .collect();
    assert_eq!(active, [tab]);
    assert_spinner_path(
        &mut gui,
        &layers,
        tab,
        "working-spinner-head-14",
        true,
        false,
    );

    gui.wheel_over(
        "sidebar-sessions",
        ScrollDelta::Pixels(point(px(0.), px(200.))),
    );
    assert_spinner_path(
        &mut gui,
        &layers,
        sidebar,
        "working-spinner-head-16",
        true,
        false,
    );
}

#[gpui::test]
fn working_badges_rotate_together_and_stop_when_idle(cx: &mut TestAppContext) {
    let mut first = session("first");
    first.cwd = None;
    let mut gui = Gui::with_tabs(cx, &[first.clone()]);
    cx.update(|cx| cx.global_mut::<SettingsGlobal>().0.max_refresh_rate = RefreshRate::Hz30);
    assert!(!cx.dispatcher.advance_clock_to_next_timer());
    first.status = Some(ProgramStatus {
        state: ProgramState::Working,
        kind: None,
        app: None,
        title: None,
        message: None,
        progress: Some(42),
        seen: false,
    });
    gui.feed(HostMessage::SessionChanged(Box::new(first.clone())));

    let sidebar = gui.bounds("working-spinner-16");
    let tab = gui.bounds("working-spinner-14");
    assert_eq!(sidebar.size, size(px(16.), px(16.)));
    assert_eq!(tab.size, size(px(14.), px(14.)));
    assert!(gui.bounds("sidebar-sessions").contains(&sidebar.center()));
    assert!(gui.bounds("tab-1").contains(&tab.center()));

    let offsets = |gui: &mut Gui| {
        let sidebar_head = gui
            .window
            .debug_bounds("working-spinner-head-16")
            .unwrap()
            .center()
            - sidebar.center();
        let tab_head = gui
            .window
            .debug_bounds("working-spinner-head-14")
            .unwrap()
            .center()
            - tab.center();
        (sidebar_head, tab_head)
    };
    let initial = offsets(&mut gui);
    gui.advance_clock(Duration::from_millis(99));
    assert_eq!(offsets(&mut gui), initial);

    gui.advance_clock(Duration::from_millis(1));
    let (sidebar_head, tab_head) = offsets(&mut gui);
    assert_ne!((sidebar_head, tab_head), initial);
    for (sidebar, tab) in [(sidebar_head.x, tab_head.x), (sidebar_head.y, tab_head.y)] {
        assert!((f32::from(sidebar) / 16. - f32::from(tab) / 14.).abs() < 0.08);
    }
    assert!(sidebar_head.x > initial.0.x && tab_head.x > initial.1.x);

    let mut previous = (sidebar_head, tab_head);
    for _ in 0..11 {
        gui.advance_clock(Duration::from_millis(100));
        let current = offsets(&mut gui);
        assert_ne!(current, previous);
        previous = current;
    }
    assert_eq!(previous, initial);

    first.status.as_mut().unwrap().state = ProgramState::Idle;
    gui.feed(HostMessage::SessionChanged(Box::new(first)));
    assert!(gui.window.debug_bounds("working-spinner-16").is_none());
    assert!(gui.window.debug_bounds("working-spinner-14").is_none());
    gui.advance_clock(Duration::from_millis(100));
    assert!(!cx.dispatcher.advance_clock_to_next_timer());
    assert_eq!(
        gui.window
            .update(|window, cx| window.simulate_next_frame(cx)),
        0
    );
}

struct FrameCounter {
    root: Entity<Root>,
    frames: Rc<Cell<usize>>,
}

impl gpui::Render for FrameCounter {
    fn render(
        &mut self,
        _: &mut gpui::Window,
        _: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        let frames = self.frames.clone();
        div().size_full().child(self.root.clone()).child(
            canvas(
                |_, _, _| (),
                move |_, (), _, _| frames.set(frames.get() + 1),
            )
            .absolute()
            .size_full(),
        )
    }
}

#[gpui::test]
fn focused_session_follows_pane_focus_tab_selection_and_close(cx: &mut TestAppContext) {
    let first = session("first");
    let second = session("second");
    let third = session("third");
    let state = StateDir::new();
    let mut workspace = state.load_layout();
    workspace
        .split(PaneId(1), Axis::Horizontal, START.into())
        .unwrap();
    workspace.add_tab(Some(PaneId(1)), third.id.clone(), None, TabState::Live);
    workspace.activate_tab(PaneId(1), TabId(1));
    PaneFocus::default().record(&mut workspace, PaneId(1));
    assign_saved_sessions(
        &mut workspace,
        &[(TabId(1), &first.id), (TabId(2), &second.id)],
    );
    state.store_layout(&workspace);

    let mut gui = Gui::open(cx, state, false);
    let assert_focus = |gui: &Gui, sessions: &[Option<SessionId>]| {
        let focused: Vec<_> = gui
            .requests()
            .into_iter()
            .filter_map(|message| match message {
                ClientMessage::SetFocusedSession(session) => Some(session),
                _ => None,
            })
            .collect();
        assert_eq!(focused, sessions);
    };
    assert_focus(&gui, &[Some(first.id.clone())]);
    gui.feed(HostMessage::Sessions(vec![
        first.clone(),
        second.clone(),
        third.clone(),
    ]));
    assert_focus(&gui, &[]);

    gui.click("pane-body-2");
    assert_focus(&gui, &[Some(second.id.clone())]);
    gui.click("pane-body-1");
    assert_focus(&gui, &[Some(first.id.clone())]);
    gui.click("tab-3");
    assert_focus(&gui, &[Some(third.id.clone())]);
    gui.click("pane-body-1");
    assert_focus(&gui, &[]);

    gui.feed(HostMessage::SessionRemoved(third.id));
    assert_focus(&gui, &[Some(first.id.clone())]);
    gui.feed(HostMessage::SessionRemoved(first.id));
    assert_focus(&gui, &[Some(second.id.clone())]);
    gui.feed(HostMessage::SessionRemoved(second.id));
    assert_focus(&gui, &[None]);
}

#[gpui::test]
fn settings_apply_refresh_rates_to_the_host_and_the_maximum_to_working_badges(
    cx: &mut TestAppContext,
) {
    let mut info = session("working");
    info.cwd = None;
    let mut gui = Gui::with_tabs(cx, &[info.clone()]);
    assert_eq!(
        gui.requests().first(),
        Some(&ClientMessage::SetRefreshRates(RefreshRates::default())),
    );

    let frames = Rc::new(Cell::new(0));
    gui.window.update(|window, cx| {
        let root = window.root::<Root>().unwrap().unwrap();
        window.replace_root(cx, |_, _| FrameCounter {
            root,
            frames: frames.clone(),
        });
    });
    info.status = Some(ProgramStatus {
        state: ProgramState::Working,
        kind: None,
        app: None,
        title: None,
        message: None,
        progress: None,
        seen: false,
    });
    gui.feed(HostMessage::SessionChanged(Box::new(info)));
    let spinner = gui.bounds("working-spinner-14").center();
    let settings_handle = open_settings_window(cx);
    let mut settings = VisualTestContext::from_window(settings_handle, cx);
    settings.update(|window, cx| window.simulate_next_frame(cx));
    for selector in [
        "max-refresh-rate-60",
        "max-refresh-rate-30",
        "max-refresh-rate-15",
        "max-refresh-rate-10",
        "max-refresh-rate-5",
    ] {
        assert!(settings.debug_bounds(selector).is_some());
    }
    let choose = |settings: &mut VisualTestContext, selector| {
        let point = settings.debug_bounds(selector).unwrap().center();
        settings.simulate_mouse_move(point, None, Modifiers::none());
        settings.simulate_click(point, Modifiers::none());
        settings.run_until_parked();
        settings.update(|window, cx| window.simulate_next_frame(cx));
    };
    choose(&mut settings, "max-refresh-rate-5");
    gui.refresh();
    assert_eq!(
        gui.requests(),
        [ClientMessage::SetRefreshRates(RefreshRates {
            max: RefreshRate::Hz5,
            ..RefreshRates::default()
        })]
    );
    let Loaded::Saved(saved) = Settings::load(&gui.state.0.join("settings.json")).unwrap() else {
        panic!("the maximum refresh rate should be saved");
    };
    assert_eq!(saved.max_refresh_rate, RefreshRate::Hz5);

    let check_phase = |gui: &mut Gui, step| {
        let angle = std::f32::consts::TAU * step as f32 / 12.;
        let expected = point(px(4.9 * angle.sin()), px(-4.9 * angle.cos()));
        let offset = gui.bounds("working-spinner-head-14").center() - spinner;
        assert!((f32::from(offset.x - expected.x)).abs() < 1.);
        assert!((f32::from(offset.y - expected.y)).abs() < 1.);
    };
    for step in [2, 4] {
        let before = frames.get();
        gui.advance_clock(Duration::from_millis(199));
        assert_eq!(frames.get(), before);
        gui.advance_clock(Duration::from_millis(1));
        assert_eq!(frames.get(), before + 1);
        check_phase(&mut gui, step);
    }

    choose(&mut settings, "max-refresh-rate-30");
    gui.refresh();
    assert_eq!(
        gui.requests(),
        [ClientMessage::SetRefreshRates(RefreshRates {
            max: RefreshRate::Hz30,
            ..RefreshRates::default()
        })]
    );
    let before = frames.get();
    gui.advance_clock(Duration::from_millis(99));
    assert_eq!(frames.get(), before);
    gui.advance_clock(Duration::from_millis(1));
    assert_eq!(frames.get(), before + 1);
    check_phase(&mut gui, 5);

    for selector in [
        "focused-output-refresh-rate-60",
        "focused-output-refresh-rate-30",
        "focused-output-refresh-rate-15",
        "focused-output-refresh-rate-10",
        "focused-output-refresh-rate-5",
        "other-output-refresh-rate-60",
        "other-output-refresh-rate-30",
        "other-output-refresh-rate-15",
        "other-output-refresh-rate-10",
        "other-output-refresh-rate-5",
    ] {
        assert!(settings.debug_bounds(selector).is_some());
    }
    let focused_changed = RefreshRates {
        max: RefreshRate::Hz30,
        focused_output: RefreshRate::Hz60,
        ..RefreshRates::default()
    };
    let both_changed = RefreshRates {
        other_output: RefreshRate::Hz60,
        ..focused_changed
    };
    for (selector, rates) in [
        ("focused-output-refresh-rate-60", focused_changed),
        ("other-output-refresh-rate-60", both_changed),
    ] {
        choose(&mut settings, selector);
        gui.refresh();
        assert_eq!(gui.requests(), [ClientMessage::SetRefreshRates(rates)]);
        let Loaded::Saved(saved) = Settings::load(&gui.state.0.join("settings.json")).unwrap()
        else {
            panic!("the refresh rates should be saved");
        };
        assert_eq!(saved.refresh_rates(), rates);
    }
}

#[gpui::test]
fn working_badges_share_frames_with_output_in_another_pane() {
    let (paint, mut cx) = PaintTracking::with_test_context();
    let cx = &mut cx;
    let mut first = session("working");
    let second = session("output");
    let mut gui = Gui::with_split(cx, &first, &second);
    cx.update(|cx| cx.global_mut::<SettingsGlobal>().0.max_refresh_rate = RefreshRate::Hz30);
    let grid = gui.attachment(&second.id);
    let frames = Rc::new(Cell::new(0));
    gui.window.update(|window, cx| {
        let root = window.root::<Root>().unwrap().unwrap();
        window.replace_root(cx, |_, _| FrameCounter {
            root,
            frames: frames.clone(),
        });
    });

    first.status = Some(ProgramStatus {
        state: ProgramState::Working,
        kind: None,
        app: None,
        title: None,
        message: None,
        progress: None,
        seen: false,
    });
    gui.feed(HostMessage::SessionChanged(Box::new(first)));
    let spinner = gui
        .window
        .debug_bounds("working-spinner-14")
        .unwrap()
        .center();
    assert!(gui.window.debug_bounds("working-spinner-head-14").is_some());
    let mut spinner_tiles = paint.tiles(&mut gui, "close-tab-1");
    let mut previous_head = gui.bounds("working-spinner-head-14");

    let mut last_repaint = 0;
    for elapsed in (20..=1_200).step_by(20) {
        let previous = frames.get();
        gui.advance_clock(Duration::from_millis(20));
        assert_eq!(frames.get(), previous, "extra frame at {elapsed} ms");
        if elapsed % 40 != 0 {
            continue;
        }
        let line = format!("output at {elapsed} ms");
        gui.frame_with_text(
            &second.id,
            grid,
            Mode::empty(),
            false,
            None,
            &[(&line, &[])],
        );
        assert_eq!(frames.get(), previous + 1, "output at {elapsed} ms");
        let head = gui.window.debug_bounds("working-spinner-head-14").unwrap();
        let tiles = paint.tiles(&mut gui, "close-tab-1");
        if elapsed - last_repaint >= 100 {
            let expected_step = elapsed / 100;
            let angle = std::f32::consts::TAU * expected_step as f32 / 12.;
            let offset = head.center() - spinner;
            let expected = point(px(4.9 * angle.sin()), px(-4.9 * angle.cos()));
            assert!(
                (f32::from(offset.x - expected.x)).abs() < 1.
                    && (f32::from(offset.y - expected.y)).abs() < 1.,
                "spinner at {elapsed} ms: {offset:?}, expected {expected:?}",
            );
            assert_ne!(tiles, spinner_tiles, "spinner view at {elapsed} ms");
            spinner_tiles = tiles;
            previous_head = head;
            last_repaint = elapsed;
        } else {
            assert_eq!(head, previous_head, "spinner moved at {elapsed} ms");
            assert_eq!(
                tiles, spinner_tiles,
                "spinner view repainted at {elapsed} ms"
            );
        }
    }

    let previous = frames.get();
    gui.advance_clock(Duration::from_millis(99));
    assert_eq!(frames.get(), previous);
    gui.advance_clock(Duration::from_millis(1));
    assert_eq!(frames.get(), previous + 1);
    assert!(gui.window.debug_bounds("working-spinner-head-14").is_some());
}

#[gpui::test]
fn working_badges_at_five_hertz_keep_their_position_between_updates(cx: &mut TestAppContext) {
    let mut first = session("working");
    let second = session("output");
    let mut gui = Gui::with_split(cx, &first, &second);
    cx.update(|cx| cx.global_mut::<SettingsGlobal>().0.max_refresh_rate = RefreshRate::Hz5);
    let grid = gui.attachment(&second.id);
    first.status = Some(ProgramStatus {
        state: ProgramState::Working,
        kind: None,
        app: None,
        title: None,
        message: None,
        progress: None,
        seen: false,
    });
    gui.feed(HostMessage::SessionChanged(Box::new(first)));
    let center = gui.bounds("working-spinner-14").center();
    let mut head = gui.bounds("working-spinner-head-14");

    for step in 1..=4 {
        gui.advance_clock(Duration::from_millis(100));
        if step % 2 == 0 {
            head = gui.bounds("working-spinner-head-14");
            let angle = std::f32::consts::TAU * step as f32 / 12.;
            let offset = head.center() - center;
            assert!((f32::from(offset.x) - 4.9 * angle.sin()).abs() < 1.);
            assert!((f32::from(offset.y) + 4.9 * angle.cos()).abs() < 1.);
        }
        let line = format!("output {step}");
        gui.frame_with_text(
            &second.id,
            grid,
            Mode::empty(),
            false,
            None,
            &[(&line, &[])],
        );
        if let Some(repainted) = gui.window.debug_bounds("working-spinner-head-14") {
            assert_eq!(repainted, head, "spinner moved after {} ms", step * 100);
        }
    }
}

#[gpui::test]
fn working_badges_leave_unrelated_views_cached_and_accept_updates() {
    let (paint, mut cx) = PaintTracking::with_test_context();
    let cx = &mut cx;
    let mut first = session("first");
    first.status = Some(ProgramStatus {
        state: ProgramState::Working,
        kind: None,
        app: None,
        title: None,
        message: None,
        progress: None,
        seen: false,
    });
    let mut second = session("second");
    let mut gui = Gui::with_split(cx, &first, &second);
    let grid = gui.attachment(&second.id);
    let right = gui.bounds("pane-body-2");
    let old_head = gui.bounds("working-spinner-head-14");

    let cell_background = 0xc06020;
    let painted_background = |gui: &mut Gui, color| {
        gui.window.update(|window, _| {
            let area = right.scale(window.scale_factor());
            window.painted_quads().iter().any(|quad| {
                quad.background == hsla(color).into() && area.contains(&quad.bounds.center())
            })
        })
    };
    let mut frame = Gui::terminal_frame(
        &second.id,
        grid,
        Mode::empty(),
        false,
        None,
        &[("https://example.com", &[])],
    );
    frame.styles[0].bg = Some(cell_background);
    gui.feed_frame(frame.clone());
    let cell = right.origin + point(px(12.), px(10.));
    gui.window
        .simulate_mouse_move(cell, None, Modifiers::none());
    gui.refresh();
    assert!(gui.window.debug_bounds("terminal-link-hover").is_some());
    assert!(painted_background(&mut gui, cell_background));

    let unchanged_tiles = [
        "session-second",
        "tab-bar-2",
        "status-line",
        "terminal-link-hover",
    ]
    .map(|selector| (selector, paint.tiles(&mut gui, selector)));
    gui.advance_clock(Duration::from_millis(100));
    let new_head = gui.window.debug_bounds("working-spinner-head-14").unwrap();
    assert_ne!(new_head, old_head);
    for (selector, tiles) in unchanged_tiles {
        assert_eq!(
            paint.tiles(&mut gui, selector),
            tiles,
            "{selector} was repainted"
        );
    }
    assert!(painted_background(&mut gui, cell_background));

    let updated_background = 0x204090;
    frame.lines[0].cells.truncate(1);
    frame.styles[0].bg = Some(updated_background);
    second.title = Some("New title".into());
    gui.host.send_frame(frame);
    gui.host.send(HostMessage::SessionChanged(Box::new(second)));
    gui.refresh();
    assert!(gui.window.debug_bounds("label-New title").is_none());
    assert!(painted_background(&mut gui, updated_background));
    assert!(!painted_background(&mut gui, cell_background));

    gui.advance_clock(Duration::from_millis(100));
    assert_ne!(gui.bounds("working-spinner-head-14"), new_head);
    assert!(painted_background(&mut gui, updated_background));
}

#[gpui::test]
fn zoomed_panes_pause_hidden_terminals_and_reattach_when_revealed(cx: &mut TestAppContext) {
    let first = session("visible");
    let mut second = session("hidden-by-zoom");
    let mut gui = Gui::with_split(cx, &first, &second);
    gui.requests();

    gui.window.simulate_keystrokes("cmd-shift-enter");
    gui.refresh();
    let requests = gui.requests();
    assert!(requests.iter().any(|request| matches!(request,
        ClientMessage::PauseFrames { session, .. } if session == &second.id
    )));
    assert!(!requests.iter().any(|request| matches!(request,
        ClientMessage::PauseFrames { session, .. } if session == &first.id
    )));
    assert!(gui.window.debug_bounds("pane-body-2").is_none());
    second.process = Some("updated-while-zoomed".into());
    gui.feed(HostMessage::SessionChanged(Box::new(second.clone())));

    gui.window
        .simulate_visibility_change(WindowVisibility::Hidden);
    gui.window.run_until_parked();
    let requests = gui.requests();
    assert!(requests.iter().any(|request| matches!(request,
        ClientMessage::PauseFrames { session, .. } if session == &first.id
    )));
    assert!(!requests.iter().any(|request| matches!(request,
        ClientMessage::PauseFrames { session, .. } if session == &second.id
    )));

    gui.window
        .simulate_visibility_change(WindowVisibility::Visible);
    gui.refresh();
    let requests = gui.requests();
    assert!(requests.iter().any(|request| matches!(request,
        ClientMessage::Attach { session, .. } if session == &first.id
    )));
    assert!(!requests.iter().any(|request| matches!(request,
        ClientMessage::Attach { session, .. } if session == &second.id
    )));

    gui.window.simulate_keystrokes("cmd-shift-enter");
    gui.refresh();
    gui.attachment(&second.id);
    gui.bounds("pane-body-2");
    assert!(
        gui.bounds("tab-2")
            .contains(&gui.bounds("label-updated-while-zoomed").center())
    );
}

#[gpui::test]
fn maximized_floating_pane_pauses_covered_terminals_until_revealed(cx: &mut TestAppContext) {
    let first = session("covered");
    let mut second = session("also-covered");
    let mut gui = Gui::with_split(cx, &first, &second);
    let before = gui.attachment(&first.id);
    gui.click("status-floating");
    let floating = gui
        .requests()
        .into_iter()
        .find_map(|message| match message {
            ClientMessage::Create { session, .. } => Some(session),
            _ => None,
        })
        .unwrap();
    gui.feed(HostMessage::Created {
        session: floating.clone(),
        result: Ok(()),
    });
    gui.attachment(&floating);

    gui.window.simulate_keystrokes("cmd-shift-enter");
    gui.refresh();
    let requests = gui.requests();
    for covered in [&first.id, &second.id] {
        assert!(
            requests.iter().any(|message| matches!(message,
                ClientMessage::PauseFrames { session, .. } if session == covered
            )),
            "{covered} was still subscribed: {requests:?}"
        );
    }
    assert!(!requests.iter().any(|message| matches!(message,
        ClientMessage::PauseFrames { session, .. } if session == &floating
    )));
    assert!(gui.window.debug_bounds("tab-bar-1").is_none());
    gui.bounds("floating-pane");
    second.process = Some("updated-while-covered".into());
    gui.feed(HostMessage::SessionChanged(Box::new(second.clone())));
    assert!(gui.window.debug_bounds("tab-bar-2").is_none());
    gui.feed(HostMessage::ClipboardPart {
        session: first.id.clone(),
        text: "copied while covered".into(),
        last: true,
    });
    assert_eq!(
        cx.update(|cx| cx.read_from_clipboard().unwrap().text())
            .as_deref(),
        Some("copied while covered")
    );
    gui.window.simulate_resize(size(px(1060.), px(640.)));
    gui.refresh();
    assert!(gui.requests().iter().all(|message| !matches!(message,
        ClientMessage::Attach { session, .. } | ClientMessage::Resize { session, .. }
            if session == &first.id || session == &second.id
    )));
    gui.window.simulate_keystrokes("cmd-shift-enter");
    gui.refresh();
    let requests = gui.requests();
    for covered in [&first.id, &second.id] {
        assert!(requests.iter().any(|message| matches!(message,
            ClientMessage::Attach { session, size, .. } if session == covered && *size != before
        )));
    }
    gui.bounds("tab-bar-1");
    assert!(
        gui.bounds("tab-2")
            .contains(&gui.bounds("label-updated-while-covered").center())
    );
}

#[gpui::test]
fn switching_tabs_clears_the_previous_output_while_waiting_for_the_next_frame(
    cx: &mut TestAppContext,
) {
    let first = session("first");
    let second = session("second");
    let mut gui = Gui::with_tabs(cx, &[first.clone(), second.clone()]);
    let grid = gui.attachment(&first.id);
    let second_tab = gui.bounds("tab-2").center();
    let body = gui.bounds("pane-body-1");
    let paints_background = |gui: &mut Gui, color| {
        gui.window.update(|window, _| {
            let body = body.scale(window.scale_factor());
            window.painted_quads().iter().any(|quad| {
                quad.background == hsla(color).into() && body.contains(&quad.bounds.center())
            })
        })
    };
    let first_background = 0xc06020;
    let mut first_frame = Gui::terminal_frame(
        &first.id,
        grid,
        Mode::empty(),
        false,
        None,
        &[("output from first", &[])],
    );
    first_frame.styles[0].bg = Some(first_background);
    gui.feed_frame(first_frame.clone());
    assert!(paints_background(&mut gui, first_background));

    gui.click_at(second_tab);
    let grid = gui.attachment(&second.id);
    assert!(
        !paints_background(&mut gui, first_background),
        "the first session's output is still painted under the second tab"
    );
    gui.feed_frame(first_frame);
    assert!(!paints_background(&mut gui, first_background));

    let second_background = 0x204090;
    let mut second_frame = Gui::terminal_frame(
        &second.id,
        grid,
        Mode::empty(),
        false,
        None,
        &[("output from second", &[])],
    );
    second_frame.styles[0].bg = Some(second_background);
    gui.feed_frame(second_frame);
    assert!(paints_background(&mut gui, second_background));
    assert!(!paints_background(&mut gui, first_background));
}

#[gpui::test]
fn switched_tabs_replay_keys_and_paste_in_order_using_the_destination_mode(
    cx: &mut TestAppContext,
) {
    let first = session("first");
    let second = session("second");
    let mut gui = Gui::with_tabs(cx, &[first.clone(), second.clone()]);
    let grid = gui.attachment(&first.id);
    let second_tab = gui.bounds("tab-2").center();
    gui.frame(&first.id, grid, Mode::empty(), false);

    gui.click_at(second_tab);
    let grid = gui.attachment(&second.id);
    gui.window.simulate_keystrokes("up");
    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("queued paste".into())));
    gui.window.dispatch_action(Paste);
    gui.window.simulate_keystrokes("down");
    gui.refresh();
    assert!(gui.terminal_requests().is_empty());

    let mut delta = Gui::terminal_frame(&second.id, grid, Mode::empty(), false, None, &[]);
    delta.full = false;
    gui.feed_frame(delta);
    assert!(gui.terminal_requests().is_empty());

    gui.frame(
        &second.id,
        grid,
        Mode::APP_CURSOR | Mode::BRACKETED_PASTE,
        false,
    );
    assert_eq!(
        gui.terminal_requests(),
        [
            input(&second.id, b"\x1bOA"),
            input(&second.id, b"\x1b[200~queued paste\x1b[201~"),
            input(&second.id, b"\x1bOB"),
        ]
    );
}

#[gpui::test]
fn terminal_pointer_events_before_the_first_frame_send_no_requests(cx: &mut TestAppContext) {
    let first = session("first");
    let second = session("second");
    let mut gui = Gui::with_tabs(cx, &[first.clone(), second.clone()]);
    let grid = gui.attachment(&first.id);
    let second_tab = gui.bounds("tab-2").center();
    gui.frame(&first.id, grid, Mode::empty(), false);
    gui.click_at(second_tab);
    let grid = gui.attachment(&second.id);
    let from = gui.cell(2, 1, grid);
    let to = gui.cell(5, 2, grid);
    gui.click_at(from);
    gui.drag(from, to);
    gui.wheel_over("pane-body-1", ScrollDelta::Lines(point(0., 2.)));
    assert!(gui.terminal_requests().is_empty());

    gui.frame(
        &second.id,
        grid,
        mouse_capture() | Mode::MOUSE_MOTION,
        false,
    );
    assert_eq!(gui.terminal_requests(), []);
}

#[gpui::test]
fn a_click_before_the_first_frame_cannot_open_a_link_menu_or_move_focus(cx: &mut TestAppContext) {
    let first = session("first");
    let second = session("second");
    let mut gui = Gui::with_split(cx, &first, &second);
    let grid = gui.attachment(&first.id);
    let hit = gui.cell(2, 0, grid);
    gui.click_at(hit);
    gui.click("pane-body-2");
    let second_focused = |gui: &mut Gui| {
        gui.window.update(|window, cx| {
            let root = window.root::<Root>().unwrap().unwrap();
            let pane = root.read(cx).pane_terminal(PaneId(2)).read(cx);
            gpui::Focusable::focus_handle(pane, cx).is_focused(window)
        })
    };
    assert!(second_focused(&mut gui));
    assert!(gui.terminal_requests().is_empty());

    gui.frame_with_text(
        &first.id,
        grid,
        Mode::empty(),
        false,
        None,
        &[("https://example.com", &[])],
    );
    assert!(gui.window.debug_bounds("context-menu").is_none());
    assert!(second_focused(&mut gui));
    assert_eq!(gui.terminal_requests(), []);
}

#[gpui::test]
fn a_delayed_snapshot_from_an_earlier_visit_cannot_release_input(cx: &mut TestAppContext) {
    let first = session("first");
    let second = session("second");
    let mut gui = Gui::with_tabs(cx, &[first.clone(), second.clone()]);
    let (earlier_grid, earlier_request) = gui.attachment_request(&first.id);
    let first_tab = gui.bounds("tab-1").center();
    gui.click("tab-2");
    let (second_grid, second_request) = gui.attachment_request(&second.id);
    gui.click_at(first_tab);
    let (current_grid, current_request) = gui.attachment_request(&first.id);

    gui.window.simulate_keystrokes("up");
    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("one\ntwo".into())));
    gui.window.dispatch_action(Paste);
    gui.window.simulate_keystrokes("down");
    assert!(gui.terminal_requests().is_empty());

    gui.feed(HostMessage::FramesAttached {
        session: first.id.clone(),
        request: earlier_request,
    });
    let mut delayed = Gui::terminal_frame(&first.id, earlier_grid, Mode::empty(), false, None, &[]);
    delayed.more_parts = true;
    gui.feed(HostMessage::Frame(delayed.clone()));
    delayed.full = false;
    delayed.more_parts = false;
    gui.feed(HostMessage::Frame(delayed));
    assert_eq!(
        gui.terminal_requests(),
        [],
        "the earlier visit released queued input"
    );
    gui.feed(HostMessage::FramesAttached {
        session: second.id.clone(),
        request: second_request,
    });
    gui.feed(HostMessage::Frame(Gui::terminal_frame(
        &second.id,
        second_grid,
        Mode::empty(),
        false,
        None,
        &[],
    )));
    assert!(gui.terminal_requests().is_empty());
    gui.feed(HostMessage::FramesAttached {
        session: first.id.clone(),
        request: current_request,
    });
    assert!(gui.terminal_requests().is_empty());
    gui.feed(HostMessage::Frame(Gui::terminal_frame(
        &first.id,
        current_grid,
        Mode::APP_CURSOR | Mode::BRACKETED_PASTE,
        false,
        None,
        &[],
    )));
    assert_eq!(
        gui.terminal_requests(),
        [
            input(&first.id, b"\x1bOA"),
            input(&first.id, b"\x1b[200~one\ntwo\x1b[201~"),
            input(&first.id, b"\x1bOB"),
        ],
    );
}

fn assert_queued_meta_key_and_ime_commit_match_live_input(
    cx: &mut TestAppContext,
    range: Option<std::ops::Range<usize>>,
    next_mark: Option<&str>,
    commit: &str,
) {
    let first = session("first");
    let second = session("second");
    let mut gui = Gui::with_tabs(cx, &[first.clone(), second.clone()]);
    let second_tab = gui.bounds("tab-2").center();
    cx.update(|cx| {
        cx.update_global::<SettingsGlobal, _>(|settings, _| {
            settings.0.option_as_meta = true;
        })
    });
    let enter_input = |gui: &mut Gui| {
        gui.window.update(|window, cx| {
            let root = window.root::<Root>().unwrap().unwrap();
            let terminal = root.read(cx).pane_terminal(PaneId(1)).clone();
            terminal.update(cx, |pane, cx| {
                pane.replace_and_mark_text_in_range(None, "한", None, window, cx);
                assert_eq!(pane.marked_text_range(window, cx), Some(0..1));
            });
            let keystroke = Keystroke::parse("alt-f").unwrap();
            window.dispatch_event(
                ModifiersChangedEvent {
                    modifiers: keystroke.modifiers,
                    ..Default::default()
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(
                KeyDownEvent {
                    keystroke,
                    is_held: false,
                    prefer_character_input: false,
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(ModifiersChangedEvent::default().to_platform_input(), cx);
            terminal.update(cx, |pane, cx| {
                let text = if let Some(mark) = next_mark {
                    pane.replace_and_mark_text_in_range(range.clone(), mark, None, window, cx);
                    ""
                } else {
                    commit
                };
                pane.replace_text_in_range(range.clone(), text, window, cx);
                assert_eq!(pane.marked_text_range(window, cx), None);
            });
        })
    };
    let grid = gui.attachment(&first.id);
    gui.frame(&first.id, grid, Mode::empty(), false);
    enter_input(&mut gui);
    assert_eq!(
        gui.terminal_requests(),
        [
            input(&first.id, "한".as_bytes()),
            input(&first.id, b"\x1bf"),
            input(&first.id, commit.as_bytes()),
        ],
        "live input"
    );

    gui.click_at(second_tab);
    let grid = gui.attachment(&second.id);
    enter_input(&mut gui);
    assert!(gui.terminal_requests().is_empty());

    gui.frame(&second.id, grid, Mode::empty(), false);
    assert_eq!(
        gui.terminal_requests(),
        [
            input(&second.id, "한".as_bytes()),
            input(&second.id, b"\x1bf"),
            input(&second.id, commit.as_bytes()),
        ],
        "queued input"
    );
}

#[gpui::test]
fn queued_meta_key_preserves_an_ime_commit_matching_the_marked_text(cx: &mut TestAppContext) {
    assert_queued_meta_key_and_ime_commit_match_live_input(cx, None, None, "한");
}

#[gpui::test]
fn queued_meta_key_preserves_an_ime_commit_differing_from_the_marked_text(cx: &mut TestAppContext) {
    assert_queued_meta_key_and_ime_commit_match_live_input(cx, None, None, "韓");
}

#[gpui::test]
fn queued_meta_key_preserves_an_ime_commit_with_a_replacement_range(cx: &mut TestAppContext) {
    assert_queued_meta_key_and_ime_commit_match_live_input(cx, Some(0..0), None, "韓");
}

#[gpui::test]
fn queued_meta_key_preserves_a_new_ime_composition(cx: &mut TestAppContext) {
    assert_queued_meta_key_and_ime_commit_match_live_input(cx, Some(1..1), Some("글"), "글");
}

fn assert_mode_dependent_meta_key_preserves_ime_input(
    cx: &mut TestAppContext,
    waiting: bool,
    commit_before_frame: bool,
) {
    for mode in [Mode::empty(), Mode::DISAMBIGUATE_ESC_CODES] {
        let info = session("mode-dependent-meta");
        let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
        let grid = gui.attachment(&info.id);
        let platform = Rc::new(RecordingPlatform::default());
        cx.update(|cx| {
            cx.set_global(AppPlatform(platform.clone()));
            cx.global_mut::<SettingsGlobal>().0.option_as_meta = true;
        });
        if !waiting {
            gui.frame(&info.id, grid, mode, false);
        }
        gui.window.update(|window, cx| {
            let root = window.root::<Root>().unwrap().unwrap();
            let terminal = root.read(cx).pane_terminal(PaneId(1)).clone();
            terminal.update(cx, |pane, cx| {
                pane.replace_and_mark_text_in_range(None, "한", None, window, cx);
            });
        });
        gui.window.simulate_event(KeyDownEvent {
            keystroke: Keystroke::parse("ctrl-alt-9").unwrap(),
            is_held: false,
            prefer_character_input: false,
        });
        let kitty = mode.contains(Mode::DISAMBIGUATE_ESC_CODES);
        let mut expected = if kitty {
            vec![
                input(&info.id, "한".as_bytes()),
                input(&info.id, b"\x1b[57;7u"),
            ]
        } else {
            vec![]
        };
        let committed = if kitty { "글" } else { "한글" };
        let commit = |gui: &mut Gui, marked_range| {
            gui.window.update(|window, cx| {
                let root = window.root::<Root>().unwrap().unwrap();
                let terminal = root.read(cx).pane_terminal(PaneId(1)).clone();
                terminal.update(cx, |pane, cx| {
                    assert_eq!(pane.marked_text_range(window, cx), marked_range);
                    pane.replace_text_in_range(Some(1..1), "글", window, cx);
                });
            });
        };
        if waiting {
            if commit_before_frame {
                commit(&mut gui, Some(0..1));
                expected.push(input(&info.id, committed.as_bytes()));
            }
            assert!(gui.terminal_requests().is_empty());
            gui.frame(&info.id, grid, mode, false);
        }
        assert_eq!(gui.terminal_requests(), expected, "mode {mode:?}");
        #[cfg(target_os = "macos")]
        assert_eq!(
            platform
                .0
                .borrow()
                .contains(&PlatformCall::DiscardMarkedText),
            kitty && !commit_before_frame
        );
        if !commit_before_frame {
            commit(&mut gui, (!kitty).then_some(0..1));
            assert_eq!(
                gui.terminal_requests(),
                [input(&info.id, committed.as_bytes())]
            );
        }
    }
}

#[gpui::test]
fn live_mode_dependent_meta_key_preserves_ime_input(cx: &mut TestAppContext) {
    assert_mode_dependent_meta_key_preserves_ime_input(cx, false, false);
}

#[gpui::test]
fn queued_mode_dependent_meta_key_preserves_ime_input(cx: &mut TestAppContext) {
    assert_mode_dependent_meta_key_preserves_ime_input(cx, true, false);
}

#[gpui::test]
fn a_commit_before_the_first_frame_uses_the_composition_left_by_the_meta_key(
    cx: &mut TestAppContext,
) {
    assert_mode_dependent_meta_key_preserves_ime_input(cx, true, true);
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn queued_meta_key_cannot_discard_the_focused_panes_composition(cx: &mut TestAppContext) {
    let first = session("first");
    let second = session("second");
    for (waiting, binding, key_bytes, expected_discards) in [
        (false, "alt-f", b"\x1b[102;3u".as_slice(), 1),
        (true, "alt-f", b"\x1b[102;3u".as_slice(), 1),
        (true, "ctrl-alt-9", b"\x1b[57;7u".as_slice(), 0),
    ] {
        let mut gui = Gui::with_split(cx, &first, &second);
        let platform = Rc::new(RecordingPlatform::default());
        cx.update(|cx| {
            cx.set_global(AppPlatform(platform.clone()));
            cx.global_mut::<SettingsGlobal>().0.option_as_meta = true;
        });
        let requests = gui.requests();
        let grid = |id: &SessionId| {
            requests
                .iter()
                .find_map(|request| match request {
                    ClientMessage::Attach { session, size, .. } if session == id => Some(*size),
                    _ => None,
                })
                .unwrap()
        };
        let mode = Mode::DISAMBIGUATE_ESC_CODES;
        gui.frame(&second.id, grid(&second.id), mode, false);
        if !waiting {
            gui.frame(&first.id, grid(&first.id), mode, false);
        }

        let mark = |gui: &mut Gui, pane_id, text: &str| {
            gui.window.update(|window, cx| {
                let root = window.root::<Root>().unwrap().unwrap();
                let terminal = root.read(cx).pane_terminal(pane_id).clone();
                terminal.update(cx, |pane, cx| {
                    assert!(gpui::Focusable::focus_handle(pane, cx).is_focused(window));
                    pane.replace_and_mark_text_in_range(None, text, None, window, cx);
                    assert_eq!(pane.marked_text_range(window, cx), Some(0..1));
                });
            });
        };
        mark(&mut gui, PaneId(1), "한");
        gui.window.simulate_event(KeyDownEvent {
            keystroke: Keystroke::parse(binding).unwrap(),
            is_held: false,
            prefer_character_input: false,
        });
        let discards = || {
            platform
                .0
                .borrow()
                .iter()
                .filter(|call| **call == PlatformCall::DiscardMarkedText)
                .count()
        };
        let before_focus_change = discards();
        let mut sent = gui.terminal_requests();
        if waiting {
            assert!(sent.is_empty());
        }
        gui.click("pane-body-2");
        mark(&mut gui, PaneId(2), "글");
        gui.terminal_requests();

        if waiting {
            gui.frame(&first.id, grid(&first.id), mode, false);
            sent = gui.terminal_requests();
        }
        assert_eq!(
            discards(),
            before_focus_change,
            "a frame for the first pane discarded the current input context of the second pane",
        );
        assert_eq!(before_focus_change, expected_discards);
        assert_eq!(
            sent,
            [
                input(&first.id, "한".as_bytes()),
                input(&first.id, key_bytes)
            ],
        );
    }
}

#[gpui::test]
fn rapid_tab_switches_only_replay_input_for_the_active_tab(cx: &mut TestAppContext) {
    let first = session("first");
    let second = session("second");
    let third = session("third");
    let mut gui = Gui::with_tabs(cx, &[first.clone(), second.clone(), third.clone()]);
    let grid = gui.attachment(&first.id);
    let second_tab = gui.bounds("tab-2").center();
    let third_tab = gui.bounds("tab-3").center();
    gui.frame(&first.id, grid, Mode::empty(), false);

    gui.click_at(second_tab);
    gui.window.simulate_keystrokes("up");
    gui.refresh();
    assert!(gui.terminal_requests().is_empty());
    gui.click_at(third_tab);
    gui.window.simulate_keystrokes("down");
    gui.refresh();
    assert!(gui.terminal_requests().is_empty());

    for session in [&first.id, &second.id] {
        gui.host.send_frame(Gui::terminal_frame(
            session,
            grid,
            Mode::empty(),
            false,
            None,
            &[],
        ));
    }
    gui.refresh();
    assert!(gui.terminal_requests().is_empty());
    gui.frame(&third.id, grid, Mode::APP_CURSOR, false);
    assert_eq!(gui.terminal_requests(), [input(&third.id, b"\x1bOB")]);
}

#[gpui::test]
fn a_tab_that_ends_while_waiting_cannot_send_its_input_to_the_surviving_tab(
    cx: &mut TestAppContext,
) {
    let first = session("first");
    let second = session("second");
    let mut gui = Gui::with_tabs(cx, &[first.clone(), second.clone()]);
    let grid = gui.attachment(&first.id);
    let second_tab = gui.bounds("tab-2").center();
    gui.frame(&first.id, grid, Mode::empty(), false);

    gui.click_at(second_tab);
    gui.window.simulate_keystrokes("up");
    gui.refresh();
    assert!(gui.terminal_requests().is_empty());

    gui.feed(HostMessage::SessionRemoved(second.id.clone()));
    assert!(gui.window.debug_bounds("tab-2").is_none());
    assert!(gui.terminal_requests().is_empty());
    gui.frame(&second.id, grid, Mode::APP_CURSOR, false);
    gui.frame(&first.id, grid, Mode::empty(), false);
    assert!(gui.terminal_requests().is_empty());

    gui.window.simulate_keystrokes("down");
    gui.refresh();
    assert_eq!(gui.terminal_requests(), [input(&first.id, b"\x1b[B")]);
}

#[gpui::test]
fn a_host_disconnect_discards_waiting_input_and_the_tab_accepts_input_after_reconnect(
    cx: &mut TestAppContext,
) {
    let first = session("first");
    let second = session("second");
    let state = StateDir::new();
    let mut workspace = state.load_layout();
    workspace.add_tab(Some(PaneId(1)), second.id.clone(), None, TabState::Live);
    workspace.activate_tab(PaneId(1), TabId(1));
    assign_saved_sessions(&mut workspace, &[(TabId(1), &first.id)]);
    state.store_layout(&workspace);

    let (connect, host) = MemoryHost::pair();
    let (reconnect, reconnected_host) = MemoryHost::pair();
    let (events, incoming) = async_channel::unbounded();
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    let mut gui = Gui::open_with_host(
        cx,
        state,
        false,
        Arc::new(move |confirmed, appearance, replaced| {
            match attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed) {
                0 => {
                    let (connection, _) = connect(confirmed, appearance, replaced)?;
                    Ok((connection, incoming.clone()))
                }
                1 => Err(std::io::Error::from(std::io::ErrorKind::ConnectionRefused).into()),
                _ => reconnect(confirmed, appearance, replaced),
            }
        }),
        host,
    );
    let sessions = vec![first.clone(), second.clone()];
    events
        .try_send(HostEvent::Message(HostMessage::Sessions(sessions.clone())))
        .unwrap();
    gui.refresh();
    let grid = gui.attachment(&first.id);
    let second_tab = gui.bounds("tab-2").center();
    events
        .try_send(HostEvent::Message(HostMessage::Frame(Gui::terminal_frame(
            &first.id,
            grid,
            Mode::empty(),
            false,
            None,
            &[],
        ))))
        .unwrap();
    gui.refresh();
    gui.click_at(second_tab);
    gui.attachment(&second.id);
    gui.window.simulate_keystrokes("up");
    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("old paste".into())));
    gui.window.dispatch_action(Paste);
    gui.refresh();
    assert!(gui.terminal_requests().is_empty());

    events
        .try_send(HostEvent::Disconnected("host connection lost".into()))
        .unwrap();
    gui.refresh();
    assert!(gui.terminal_requests().is_empty());
    gui.bounds("tab-2");

    let reconnect_button = |gui: &mut Gui| {
        gui.window.update(|window, _| {
            let theme = Appearance::Dark.theme();
            let quads = window.painted_quads();
            let banner = quads
                .iter()
                .find(|quad| quad.background == hsla(theme.error_surface).into())
                .unwrap();
            let button = quads
                .iter()
                .find(|quad| {
                    quad.border_color == hsla(theme.border_strong)
                        && banner.bounds.contains(&quad.bounds.center())
                })
                .unwrap();
            let center = button.bounds.center();
            let scale = window.scale_factor();
            point(px(center.x.0 / scale), px(center.y.0 / scale))
        })
    };
    let button = reconnect_button(&mut gui);
    gui.click_at(button);
    assert!(gui.terminal_requests().is_empty());
    let button = reconnect_button(&mut gui);
    gui.click_at(button);

    gui.host = reconnected_host;
    assert!(
        gui.requests()
            .contains(&ClientMessage::SetFocusedSession(Some(second.id.clone())))
    );
    gui.feed(HostMessage::Sessions(sessions));
    let grid = gui.attachment(&second.id);
    gui.frame(
        &second.id,
        grid,
        Mode::APP_CURSOR | Mode::BRACKETED_PASTE,
        false,
    );
    assert!(gui.terminal_requests().is_empty());

    gui.window.simulate_keystrokes("down");
    gui.refresh();
    assert_eq!(gui.terminal_requests(), [input(&second.id, b"\x1bOB")]);
}

#[gpui::test]
fn hidden_windows_replay_input_in_order_after_the_fresh_full_frame(cx: &mut TestAppContext) {
    let mut info = session("hidden-window");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    let before = gui.attachment(&info.id);
    gui.frame_with_text(
        &info.id,
        before,
        Mode::empty(),
        true,
        None,
        &[("keep", &[])],
    );
    gui.requests();

    gui.window
        .simulate_visibility_change(WindowVisibility::Hidden);
    gui.window.run_until_parked();
    let requests = gui.requests();
    let request = requests
        .iter()
        .find_map(|message| match message {
            ClientMessage::PauseFrames { session, request } if session == &info.id => {
                Some(*request)
            }
            _ => None,
        })
        .expect("hidden window pauses terminal frames");
    assert!(!requests.iter().any(|request| matches!(
        request,
        ClientMessage::Select { .. } | ClientMessage::Scroll { .. }
    )));
    info.process = Some("vim".into());
    info.git = Some(GitInfo {
        root: "/gui/hidden-window".into(),
        repository: "/gui/hidden-window/.git".into(),
        repo: "hidden-window".into(),
        worktree: None,
        head: GitHead::Detached("cab1234".into()),
    });
    gui.host
        .send(HostMessage::SessionChanged(Box::new(info.clone())));
    gui.host.send(HostMessage::ClipboardPart {
        session: info.id.clone(),
        text: "copied while hidden".into(),
        last: true,
    });
    gui.window.run_until_parked();
    assert_eq!(
        cx.update(|cx| cx.read_from_clipboard().unwrap().text())
            .as_deref(),
        Some("copied while hidden"),
    );
    gui.window.simulate_resize(size(px(1100.), px(640.)));

    gui.window
        .simulate_visibility_change(WindowVisibility::Visible);
    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("first".into())));
    gui.window.dispatch_action(Paste);
    gui.refresh();
    let (grid, attachment_request) = gui.attachment_request(&info.id);
    assert_ne!(grid, before);
    gui.bounds("status-program-name-vim");
    gui.bounds("sidebar-branch-hidden-window-@cab1234");
    let mut frame =
        Gui::terminal_frame(&info.id, grid, Mode::empty(), true, None, &[("kept", &[])]);
    gui.window.simulate_keystrokes("up a");
    gui.window.simulate_event(KeyUpEvent {
        keystroke: Keystroke::parse("a").unwrap(),
    });
    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("paste".into())));
    gui.window.dispatch_action(Paste);
    let point = gui.cell(2, 1, grid);
    gui.window
        .simulate_mouse_down(point, MouseButton::Left, Modifiers::none());
    gui.window
        .simulate_mouse_up(point, MouseButton::Left, Modifiers::none());
    gui.window.simulate_keystrokes("cmd-a cmd-c");
    assert!(gui.terminal_requests().is_empty());

    gui.feed(HostMessage::Frame(frame.clone()));
    assert!(gui.terminal_requests().is_empty());
    gui.feed(HostMessage::FramesPaused {
        session: info.id.clone(),
        request,
    });
    gui.feed(HostMessage::FramesAttached {
        session: info.id.clone(),
        request: attachment_request,
    });
    frame.full = false;
    gui.feed(HostMessage::Frame(frame.clone()));
    assert!(gui.terminal_requests().is_empty());

    frame.full = true;
    frame.more_parts = true;
    frame.mode = Mode::APP_CURSOR
        | Mode::BRACKETED_PASTE
        | Mode::REPORT_ALL_KEYS_AS_ESC
        | Mode::REPORT_EVENT_TYPES
        | mouse_capture();
    gui.feed(HostMessage::Frame(frame.clone()));
    assert!(gui.terminal_requests().is_empty());
    frame.full = false;
    frame.more_parts = false;
    frame.lines.clear();
    gui.feed(HostMessage::Frame(frame));
    assert_eq!(
        gui.terminal_requests(),
        [
            ClientMessage::Select {
                session: info.id.clone(),
                action: SelectAction::Clear,
            },
            input(&info.id, b"\x1b[200~first\x1b[201~"),
            input(&info.id, b"\x1bOA"),
            input(&info.id, b"\x1b[97u"),
            input(&info.id, b"\x1b[97;1:3u"),
            input(&info.id, b"\x1b[200~paste\x1b[201~"),
            ClientMessage::Select {
                session: info.id.clone(),
                action: SelectAction::All,
            },
            copy_selection(&info.id),
        ],
    );
}

#[gpui::test]
fn hidden_sidebar_displays_the_latest_session_when_reopened(cx: &mut TestAppContext) {
    let mut info = session("hidden-sidebar");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&info));
    gui.window.simulate_keystrokes("cmd-b");
    gui.refresh();
    assert!(gui.window.debug_bounds("sidebar-sessions").is_none());
    info.git = Some(GitInfo {
        root: "/gui/hidden-sidebar".into(),
        repository: "/gui/hidden-sidebar/.git".into(),
        repo: "hidden-sidebar".into(),
        worktree: None,
        head: GitHead::Detached("cab1234".into()),
    });
    gui.feed(HostMessage::SessionChanged(Box::new(info)));
    assert!(
        gui.window
            .debug_bounds("sidebar-branch-hidden-sidebar-@cab1234")
            .is_none()
    );

    gui.window.simulate_keystrokes("cmd-b");
    gui.refresh();
    assert!(
        gui.bounds("sidebar-sessions").contains(
            &gui.bounds("sidebar-branch-hidden-sidebar-@cab1234")
                .center()
        )
    );
}

#[gpui::test]
fn maximized_floating_pane_pauses_the_sidebar_until_revealed(cx: &mut TestAppContext) {
    let mut main = session("main");
    main.cwd = None;
    let mut working = session("sidebar-only");
    working.status = Some(ProgramStatus {
        state: ProgramState::Working,
        kind: None,
        app: None,
        title: None,
        message: None,
        progress: Some(42),
        seen: false,
    });
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&main));
    gui.feed(HostMessage::Sessions(vec![main, working.clone()]));
    let sidebar = gui.bounds("sidebar-sessions");
    assert!(sidebar.contains(&gui.bounds("sidebar-status-sidebar-only").center()));
    gui.bounds("working-spinner-head-16");
    assert!(gui.window.debug_bounds("working-spinner-14").is_none());

    gui.click("status-floating");
    gui.window.simulate_keystrokes("cmd-shift-enter");
    gui.refresh();
    let maximized = gui.bounds("floating-pane");
    assert_eq!(sidebar.intersect(&maximized), sidebar);
    gui.window
        .simulate_mouse_move(maximized.center(), None, Modifiers::none());
    working.status.as_mut().unwrap().progress = Some(78);
    gui.feed(HostMessage::SessionChanged(Box::new(working)));
    let covered_sidebar = gui.window.debug_bounds("sidebar-sessions");
    let covered_update = gui.window.debug_bounds("sidebar-status-sidebar-only");
    gui.advance_clock(Duration::from_millis(600));
    assert_eq!(
        (
            covered_sidebar,
            covered_update,
            cx.dispatcher.advance_clock_to_next_timer(),
        ),
        (None, None, false),
        "covered sidebar, updated row, and pending spinner timer"
    );

    gui.window.simulate_keystrokes("cmd-shift-enter");
    gui.refresh();
    assert_eq!(gui.bounds("sidebar-sessions"), sidebar);
    assert!(sidebar.contains(&gui.bounds("sidebar-status-sidebar-only").center()));
    let head = gui.bounds("working-spinner-head-16");
    gui.advance_clock(Duration::from_millis(100));
    assert_ne!(gui.bounds("working-spinner-head-16"), head);
}

#[gpui::test]
fn maximized_floating_pane_preserves_sidebar_scroll_position(cx: &mut TestAppContext) {
    let main = session("main");
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&main));
    let sessions = std::iter::once(main.clone())
        .chain((0..30).map(|index| {
            let mut info = session(&format!("extra-{index:02}"));
            info.cwd = main.cwd.clone();
            info
        }))
        .collect();
    gui.feed(HostMessage::Sessions(sessions));

    let floating_toggle = gui.bounds("status-floating").center();
    let before = gui.bounds("session-extra-10");
    gui.wheel_over(
        "sidebar-sessions",
        ScrollDelta::Pixels(point(px(0.), px(-60.))),
    );
    let scrolled = gui.bounds("session-extra-10");
    assert!(scrolled.top() < before.top());

    gui.click_at(floating_toggle);
    gui.window.simulate_keystrokes("cmd-shift-enter");
    gui.refresh();
    gui.window.simulate_keystrokes("cmd-shift-enter");
    gui.refresh();
    assert_eq!(gui.bounds("session-extra-10"), scrolled);

    gui.click("status-sidebar");
    gui.click("status-sidebar");
    assert_eq!(gui.bounds("session-extra-10"), before);
}

#[gpui::test]
fn working_badges_pause_when_window_is_hidden_and_resume_when_visible(cx: &mut TestAppContext) {
    let mut info = session("working");
    info.cwd = None;
    info.status = Some(ProgramStatus {
        state: ProgramState::Working,
        kind: None,
        app: None,
        title: None,
        message: None,
        progress: None,
        seen: false,
    });
    let mut gui = Gui::with_tabs(cx, &[info]);
    let head = gui.bounds("working-spinner-head-14");
    gui.window
        .simulate_visibility_change(WindowVisibility::Hidden);
    gui.advance_clock(Duration::from_millis(100));
    assert_eq!(gui.bounds("working-spinner-head-14"), head);
    assert!(!cx.dispatcher.advance_clock_to_next_timer());

    gui.window
        .simulate_visibility_change(WindowVisibility::Visible);
    gui.refresh();
    assert_eq!(gui.bounds("working-spinner-head-14"), head);
    gui.advance_clock(Duration::from_millis(100));
    assert_ne!(gui.bounds("working-spinner-head-14"), head);
}

#[gpui::test]
fn working_badges_rotate_in_tab_list_when_the_working_tab_is_clipped() {
    let (paint, mut cx) = PaintTracking::with_test_context();
    let cx = &mut cx;
    let mut sessions: [_; 12] = std::array::from_fn(|index| session(&format!("session-{index}")));
    sessions[0].cwd = None;
    sessions[11].status = Some(ProgramStatus {
        state: ProgramState::Working,
        kind: None,
        app: None,
        title: None,
        message: None,
        progress: None,
        seen: false,
    });
    let mut gui = Gui::with_tabs(cx, &sessions);
    gui.window.simulate_resize(size(px(640.), px(720.)));
    gui.refresh();
    gui.window.simulate_keystrokes("cmd-b");
    gui.refresh();
    assert!(gui.bounds("tab-strip-1").right() <= gui.bounds("tab-12").left());
    gui.advance_clock(Duration::from_millis(100));
    assert!(!cx.dispatcher.advance_clock_to_next_timer());

    gui.click("tab-list-1");
    let head = gui.bounds("working-spinner-head-14");
    assert!(gui.bounds("tab-list-item-12").contains(&head.center()));
    let tab_bar_tiles = paint.tiles(&mut gui, "tab-bar-1");
    gui.advance_clock(Duration::from_millis(100));
    assert_ne!(gui.bounds("working-spinner-head-14"), head);
    assert_eq!(paint.tiles(&mut gui, "tab-bar-1"), tab_bar_tiles);

    let body = gui.bounds("pane-body-1").center();
    gui.window
        .simulate_mouse_move(body, None, Modifiers::none());
    gui.window.simulate_keystrokes("escape");
    gui.refresh();
    assert!(gui.window.debug_bounds("context-menu").is_none());
    gui.advance_clock(Duration::from_millis(600));
    assert!(!cx.dispatcher.advance_clock_to_next_timer());
}

#[gpui::test]
fn tab_click_changes_the_attached_session(cx: &mut TestAppContext) {
    let first = session("first");
    let second = session("second");
    let mut gui = Gui::with_tabs(cx, &[first.clone(), second.clone()]);
    gui.attachment(&first.id);

    gui.click("tab-2");
    let requests = gui.requests();
    assert!(requests.contains(&ClientMessage::Detach { session: first.id }));
    assert!(requests.iter().any(|request| matches!(request,
        ClientMessage::Attach { session, .. } if session == &second.id
    )));
}

#[gpui::test]
fn closing_a_running_tab_checks_the_host_and_only_kills_after_confirmation(
    cx: &mut TestAppContext,
) {
    let mut first = session("first");
    first.process = Some("editor".into());
    let mut gui = Gui::with_tabs(cx, &[first.clone(), session("second")]);
    gui.requests();

    for answer in ["Cancel", "End Session"] {
        gui.click("close-tab-1");
        assert_eq!(
            gui.requests(),
            [ClientMessage::Close {
                sessions: vec![first.id.clone()]
            }]
        );
        gui.feed(HostMessage::CloseRefused {
            sessions: vec![first.id.clone()],
            running: vec![RunningProgram {
                session: first.id.clone(),
                program: "editor".into(),
            }],
        });
        assert_eq!(
            gui.window.pending_prompt(),
            Some((
                "editor is running in this tab.".into(),
                "Closing the tab ends it.".into(),
            ))
        );
        gui.bounds("tab-1");
        assert_eq!(gui.requests(), []);
        gui.window.simulate_prompt_answer(answer);
        gui.refresh();
        let requests = gui.requests();
        if answer == "Cancel" {
            gui.bounds("tab-1");
            assert_eq!(requests, []);
        } else {
            assert!(gui.window.debug_bounds("tab-1").is_none());
            let kills: Vec<_> = requests
                .into_iter()
                .filter(|request| matches!(request, ClientMessage::Kill { .. }))
                .collect();
            assert_eq!(
                kills,
                [ClientMessage::Kill {
                    session: first.id.clone()
                }]
            );
        }
    }
}

#[gpui::test]
fn quit_shortcut_checks_for_running_programs_and_prompts_before_shutdown(cx: &mut TestAppContext) {
    let mut first = session("first");
    first.process = Some("editor".into());
    let mut gui = Gui::with_tabs(cx, std::slice::from_ref(&first));
    gui.window.simulate_keystrokes("cmd-f");
    gui.refresh();
    gui.requests();

    for answer in ["Cancel", "Quit"] {
        gui.window.simulate_keystrokes("cmd-q");
        assert_eq!(gui.requests(), [ClientMessage::CheckQuit]);
        assert!(!gui.window.has_pending_prompt());
        gui.feed(HostMessage::QuitPrograms(vec![QuitProgram {
            program: "editor".into(),
            cwd: first.cwd.clone(),
        }]));
        let (title, detail) = gui.window.pending_prompt().expect("quit confirmation");
        assert_eq!(title, "1 program is still running. Quit Fief?");
        assert!(
            detail.contains("editor") && detail.contains("/gui/first"),
            "{detail}"
        );
        assert_eq!(gui.requests(), []);

        gui.window.simulate_prompt_answer(answer);
        gui.refresh();
        assert!(!gui.window.has_pending_prompt());
        if answer == "Cancel" {
            assert_eq!(gui.requests(), []);
            gui.bounds("tab-1");
        } else {
            assert_eq!(
                gui.requests(),
                [ClientMessage::Shutdown {
                    only_if_empty: false
                }]
            );
        }
    }
}

#[gpui::test]
fn quit_check_timeout_offers_to_wait_or_quit_the_window(cx: &mut TestAppContext) {
    let mut gui = Gui::with_tabs(cx, &[session("first")]);
    gui.window.simulate_keystrokes("cmd-f");
    gui.refresh();
    gui.requests();
    gui.window.simulate_keystrokes("cmd-q");
    assert_eq!(gui.requests(), [ClientMessage::CheckQuit]);

    let tick = Duration::from_millis(1);
    gui.advance_clock(HOST_SHUTDOWN_TIMEOUT - tick);
    assert!(gui.window.debug_bounds("keep-waiting").is_none());
    assert!(gui.window.debug_bounds("quit-window").is_none());
    assert!(!gui.window.has_pending_prompt());
    assert_eq!(gui.requests(), []);

    gui.advance_clock(tick);
    gui.bounds("keep-waiting");
    gui.bounds("quit-window");
    gui.bounds("tab-1");
    assert!(!gui.window.has_pending_prompt());
    assert!(
        gui.requests()
            .iter()
            .all(|request| matches!(request, ClientMessage::Resize { .. }))
    );

    gui.click("keep-waiting");
    assert!(gui.window.debug_bounds("keep-waiting").is_none());
    assert!(gui.window.debug_bounds("quit-window").is_none());
    assert!(
        gui.requests()
            .iter()
            .all(|request| matches!(request, ClientMessage::Resize { .. }))
    );
    gui.feed(HostMessage::QuitPrograms(vec![QuitProgram {
        program: "editor".into(),
        cwd: None,
    }]));
    let (title, _) = gui.window.pending_prompt().expect("quit confirmation");
    assert_eq!(title, "1 program is still running. Quit Fief?");
    assert_eq!(gui.requests(), []);
}

#[gpui::test]
fn startup_restores_split_ratio_tab_order_and_active_sessions(cx: &mut TestAppContext) {
    let state = StateDir::new();
    let mut workspace = state.load_layout();
    let first = session("first");
    let second = session("second");
    let third = session("third");
    let floating = session("floating");
    let left = PaneId(1);
    workspace.add_tab(Some(left), second.id.clone(), None, TabState::Live);
    workspace
        .split(left, Axis::Horizontal, START.into())
        .unwrap();
    workspace.rename_tab(TabId(2), "Saved tab");
    assert!(workspace.move_divider_to(&[], 400., 1000.));
    workspace.toggle_floating(
        || START.into(),
        WorkspaceSize {
            width: 1200.,
            height: 650.,
        },
    );
    assign_saved_sessions(
        &mut workspace,
        &[
            (TabId(1), &first.id),
            (TabId(3), &third.id),
            (TabId(4), &floating.id),
        ],
    );
    workspace.hide_floating();
    workspace.sidebar_visible = false;
    state.store_layout(&workspace);

    let mut gui = Gui::open(cx, state, false);
    gui.feed(HostMessage::Sessions(vec![
        third.clone(),
        first.clone(),
        second.clone(),
        floating.clone(),
    ]));
    let requests = gui.requests();
    let attached: Vec<_> = requests
        .iter()
        .filter_map(|request| match request {
            ClientMessage::Attach { session, .. } => Some(session),
            _ => None,
        })
        .collect();
    assert_eq!(attached, [&second.id, &third.id]);
    assert!(requests.contains(&ClientMessage::Focus {
        session: third.id.clone(),
        focused: true
    }));
    assert!(
        !requests
            .iter()
            .any(|request| matches!(request, ClientMessage::Create { .. }))
    );
    assert!(gui.window.debug_bounds("sidebar-sessions").is_none());

    let (left, right) = (gui.bounds("pane-body-1"), gui.bounds("pane-body-2"));
    assert_eq!(left.top(), right.top());
    assert!(left.right() < right.left(), "{left:?} {right:?}");
    let ratio = left.size.width / (right.right() - left.left());
    assert!((ratio - 0.4).abs() < 0.01, "{ratio}");
    let (tab_1, tab_2, tab_3) = (
        gui.bounds("tab-1"),
        gui.bounds("tab-2"),
        gui.bounds("tab-3"),
    );
    assert!(tab_1.left() < tab_2.left() && tab_2.right() < tab_3.left());
    assert!(left.left() <= tab_1.left() && tab_2.right() <= left.right());
    assert!(right.left() <= tab_3.left() && tab_3.right() <= right.right());
    assert!(tab_2.contains(&gui.bounds("label-Saved tab").center()));

    assert!(gui.window.debug_bounds("floating-pane").is_none());
    gui.click("status-floating");
    let floating_bounds = gui.bounds("floating-pane");
    assert!(floating_bounds.left() > left.left() && floating_bounds.top() > left.top());
    gui.bounds("tab-4");
    gui.attachment(&floating.id);
    gui.click("status-floating");
    assert!(gui.window.debug_bounds("tab-4").is_none());

    let divider = point((left.right() + right.left()) / 2., left.center().y);
    gui.drag(divider, divider + point(px(90.), px(0.)));
    let moved = gui.bounds("pane-body-1");
    assert!(moved.size.width > left.size.width + px(60.));
    assert_eq!(moved.top(), left.top());

    gui.click("tab-1");
    gui.attachment(&first.id);
    gui.feed(HostMessage::SessionRemoved(third.id));
    assert!(gui.window.debug_bounds("tab-3").is_none());
    assert!(gui.window.debug_bounds("pane-body-2").is_none());
    gui.bounds("tab-1");
    gui.bounds("tab-2");
}

#[gpui::test]
fn dragging_nested_dividers_resizes_only_the_target_split(cx: &mut TestAppContext) {
    let state = StateDir::new();
    let mut workspace = state.load_layout();
    let right = workspace
        .split(PaneId(1), Axis::Horizontal, START.into())
        .unwrap();
    workspace
        .split(right, Axis::Vertical, START.into())
        .unwrap();
    let sessions = [session("left"), session("top"), session("bottom")];
    assign_saved_sessions(
        &mut workspace,
        &[
            (TabId(1), &sessions[0].id),
            (TabId(2), &sessions[1].id),
            (TabId(3), &sessions[2].id),
        ],
    );
    state.store_layout(&workspace);

    let mut gui = Gui::open(cx, state, true);
    gui.feed(HostMessage::Sessions(sessions.to_vec()));
    let requests = gui.requests();
    let modifiers = Modifiers::none();
    let pane_bodies = ["pane-body-1", "pane-body-2", "pane-body-3"];
    for (info, body) in sessions.iter().zip(pane_bodies) {
        let grid = requests
            .iter()
            .find_map(|request| match request {
                ClientMessage::Attach { session, size, .. } if *session == info.id => Some(*size),
                _ => None,
            })
            .expect("each pane attaches its terminal");
        gui.frame(&info.id, grid, mouse_capture() | Mode::MOUSE_MOTION, false);
        let inside = gui.bounds(body).center();
        gui.window.simulate_mouse_move(inside, None, modifiers);
        assert!(matches!(
            gui.terminal_requests().as_slice(),
            [ClientMessage::Input { session, .. }] if *session == info.id
        ));
    }

    let pane_bounds = |gui: &mut Gui| -> [Bounds<Pixels>; 3] {
        let border = crate::geometry::PANE_BORDER;
        let inset = point(border, border);
        pane_bodies.map(|selector| {
            let body = gui.bounds(selector);
            Bounds::from_corners(
                body.origin - inset - point(px(0.), px(crate::geometry::TAB_BAR_HEIGHT)),
                body.bottom_right() + inset,
            )
        })
    };
    let [left, _, bottom] = pane_bounds(&mut gui);
    let area = left.union(&bottom);
    let divider = px(DIVIDER_THICKNESS);
    let check_panes = |gui: &mut Gui, outer_ratio, inner_ratio| {
        let x = area.left() + area.size.width * outer_ratio;
        let y = area.top() + area.size.height * inner_ratio;
        let expected = [
            Bounds::from_corners(area.origin, point(x, area.bottom())),
            Bounds::from_corners(point(x + divider, area.top()), point(area.right(), y)),
            Bounds::from_corners(point(x + divider, y + divider), area.bottom_right()),
        ];
        let actual = pane_bounds(gui);
        for (got, want) in actual.into_iter().zip(expected) {
            assert!(
                (got.left() - want.left()).abs() <= px(1.)
                    && (got.top() - want.top()).abs() <= px(1.)
                    && (got.right() - want.right()).abs() <= px(1.)
                    && (got.bottom() - want.bottom()).abs() <= px(1.),
                "pane bounds {got:?}, expected {want:?}"
            );
        }
        actual
    };
    let saved_ratios = |gui: &mut Gui| {
        gui.advance_clock(SAVE_DELAY);
        let saved = gui.state.load_layout();
        let Some(Node::Split(outer)) = saved.root() else {
            panic!("expected an outer split");
        };
        let Node::Split(inner) = outer.second() else {
            panic!("expected a nested split on the right");
        };
        (outer.ratio(), inner.ratio())
    };

    let outer_ratio = 0.625;
    let inner_ratio = 0.375;
    let [left, top, _] = check_panes(&mut gui, 0.5, 0.5);
    let from = point((left.right() + top.left()) / 2., top.center().y);
    let to = point(
        area.left() + area.size.width * outer_ratio + divider / 2.,
        from.y,
    );
    gui.drag(from, to);
    assert_eq!(gui.terminal_requests(), [], "outer divider input");
    let (outer, inner) = saved_ratios(&mut gui);
    assert!((outer - outer_ratio).abs() < 0.0001, "outer ratio {outer}");
    assert_eq!(inner, 0.5);

    let [_, top, bottom] = check_panes(&mut gui, outer_ratio, 0.5);
    let from = point(top.center().x, (top.bottom() + bottom.top()) / 2.);
    let to = point(
        from.x,
        area.top() + area.size.height * inner_ratio + divider / 2.,
    );
    gui.drag(from, to);
    assert_eq!(gui.terminal_requests(), [], "inner divider input");
    let (outer_after, inner) = saved_ratios(&mut gui);
    assert_eq!(outer_after, outer);
    assert!((inner - inner_ratio).abs() < 0.0001, "inner ratio {inner}");
    let [_, top, bottom] = check_panes(&mut gui, outer_ratio, inner_ratio);

    gui.click("status-floating");
    let handle = gui.bounds("floating-move-area").center();
    gui.drag(handle, point(area.left() - px(120.), area.top() - px(20.)));
    let from = point(top.center().x, (top.bottom() + bottom.top()) / 2.);
    let sidebar = gui.bounds("sidebar-sessions");
    let inner_ratio = 0.45;
    let to = point(
        sidebar.center().x,
        area.top() + area.size.height * inner_ratio + divider / 2.,
    );
    assert!(gui.bounds("floating-pane").contains(&to));
    gui.drag(from, to);
    assert_eq!(
        gui.terminal_requests(),
        [],
        "inner divider input over the sidebar"
    );
    check_panes(&mut gui, outer_ratio, inner_ratio);
}

#[gpui::test]
fn nested_divider_drag_follows_the_pointer_and_restores_the_ancestor(cx: &mut TestAppContext) {
    let state = StateDir::new();
    let mut workspace = state.load_layout();
    workspace.sidebar_visible = false;
    let middle = workspace
        .split(PaneId(1), Axis::Horizontal, START.into())
        .unwrap();
    workspace
        .split(middle, Axis::Horizontal, START.into())
        .unwrap();
    let sessions = [session("left"), session("middle"), session("right")];
    assign_saved_sessions(
        &mut workspace,
        &[
            (TabId(1), &sessions[0].id),
            (TabId(2), &sessions[1].id),
            (TabId(3), &sessions[2].id),
        ],
    );
    state.store_layout(&workspace);

    let mut gui = Gui::open(cx, state, false);
    gui.feed(HostMessage::Sessions(sessions.to_vec()));
    let pane_bounds = |gui: &mut Gui| {
        ["pane-body-1", "pane-body-2", "pane-body-3"].map(|selector| gui.bounds(selector))
    };
    let before = pane_bounds(&mut gui);
    let from = point(
        (before[1].right() + before[2].left()) / 2.,
        before[1].center().y,
    );
    let pushed = from - point(px(80.), px(0.));
    let modifiers = Modifiers::none();
    gui.window.simulate_mouse_move(from, None, modifiers);
    gui.window
        .simulate_mouse_down(from, MouseButton::Left, modifiers);
    gui.window
        .simulate_mouse_move(pushed, MouseButton::Left, modifiers);
    gui.refresh();
    let after_push = pane_bounds(&mut gui);
    assert!(after_push[0].right() < before[0].right() - px(10.));
    assert!(((after_push[1].right() + after_push[2].left()) / 2. - pushed.x).abs() < px(1.));
    assert_eq!(after_push[2].right(), before[2].right());

    gui.window
        .simulate_mouse_move(pushed, MouseButton::Left, modifiers);
    gui.refresh();
    assert_eq!(pane_bounds(&mut gui), after_push);

    gui.window
        .simulate_mouse_move(from, MouseButton::Left, modifiers);
    gui.refresh();
    assert_eq!(pane_bounds(&mut gui), before);

    gui.window
        .simulate_mouse_up(from, MouseButton::Left, modifiers);
    gui.refresh();
    assert_eq!(pane_bounds(&mut gui), before);
}

#[gpui::test]
fn keyboard_divider_movement_ends_an_active_mouse_drag(cx: &mut TestAppContext) {
    let state = StateDir::new();
    let mut workspace = state.load_layout();
    let top = workspace
        .split(PaneId(1), Axis::Horizontal, START.into())
        .unwrap();
    workspace.split(top, Axis::Vertical, START.into()).unwrap();
    let sessions = [session("left"), session("top"), session("bottom")];
    assign_saved_sessions(
        &mut workspace,
        &[
            (TabId(1), &sessions[0].id),
            (TabId(2), &sessions[1].id),
            (TabId(3), &sessions[2].id),
        ],
    );
    state.store_layout(&workspace);

    let mut gui = Gui::open(cx, state, false);
    gui.feed(HostMessage::Sessions(sessions.to_vec()));
    gui.click("tab-3");
    let pane_bounds = |gui: &mut Gui| {
        ["pane-body-1", "pane-body-2", "pane-body-3"].map(|selector| gui.bounds(selector))
    };
    let [left, top, _] = pane_bounds(&mut gui);
    let from = point((left.right() + top.left()) / 2., top.center().y);
    let dragged = from - point(px(40.), px(0.));
    let modifiers = Modifiers::none();
    gui.window.simulate_mouse_move(from, None, modifiers);
    gui.window
        .simulate_mouse_down(from, MouseButton::Left, modifiers);
    gui.window
        .simulate_mouse_move(dragged, MouseButton::Left, modifiers);
    gui.refresh();
    let [dragged_left, dragged_top, _] = pane_bounds(&mut gui);
    assert!(dragged_left.right() < left.right() - px(20.));

    gui.window.simulate_keystrokes("ctrl-cmd-up");
    gui.refresh();
    let after_key = pane_bounds(&mut gui);
    assert_eq!(after_key[0], dragged_left);
    assert!(after_key[1].bottom() < dragged_top.bottom() - px(10.));

    gui.window
        .simulate_mouse_move(from, MouseButton::Left, modifiers);
    gui.refresh();
    assert_eq!(pane_bounds(&mut gui), after_key);

    gui.window
        .simulate_mouse_up(from, MouseButton::Left, modifiers);
}

#[gpui::test]
fn keyboard_divider_movement_ends_an_active_sidebar_drag(cx: &mut TestAppContext) {
    let state = StateDir::new();
    let mut workspace = state.load_layout();
    let top = workspace
        .split(PaneId(1), Axis::Horizontal, START.into())
        .unwrap();
    workspace.split(top, Axis::Vertical, START.into()).unwrap();
    let sessions = [session("left"), session("top"), session("bottom")];
    assign_saved_sessions(
        &mut workspace,
        &[
            (TabId(1), &sessions[0].id),
            (TabId(2), &sessions[1].id),
            (TabId(3), &sessions[2].id),
        ],
    );
    state.store_layout(&workspace);

    let mut gui = Gui::open(cx, state, true);
    gui.feed(HostMessage::Sessions(sessions.to_vec()));
    gui.click("tab-3");
    let bounds = |gui: &mut Gui| {
        [
            "sidebar-sessions",
            "pane-body-1",
            "pane-body-2",
            "pane-body-3",
        ]
        .map(|selector| gui.bounds(selector))
    };
    let [sidebar, ..] = bounds(&mut gui);
    let from = gui.bounds("sidebar-resize-edge").center();
    let dragged = from + point(px(40.), px(0.));
    let modifiers = Modifiers::none();
    gui.window.simulate_mouse_move(from, None, modifiers);
    gui.window
        .simulate_mouse_down(from, MouseButton::Left, modifiers);
    gui.window
        .simulate_mouse_move(dragged, MouseButton::Left, modifiers);
    gui.refresh();
    let [dragged_sidebar, _, dragged_top, _] = bounds(&mut gui);
    assert_eq!(dragged_sidebar.size.width, sidebar.size.width + px(40.));

    gui.window.simulate_keystrokes("ctrl-cmd-up");
    gui.refresh();
    let after_key = bounds(&mut gui);
    assert_eq!(after_key[0], dragged_sidebar);
    assert!(after_key[2].bottom() < dragged_top.bottom() - px(10.));

    gui.window
        .simulate_mouse_move(from, MouseButton::Left, modifiers);
    gui.refresh();
    assert_eq!(bounds(&mut gui), after_key);

    gui.window
        .simulate_mouse_up(from, MouseButton::Left, modifiers);
}

#[gpui::test]
fn startup_recreates_missing_sessions_from_the_saved_tabs(cx: &mut TestAppContext) {
    let state = StateDir::new();
    let mut workspace = state.load_layout();
    let left = PaneId(1);
    let first_cwd = PathBuf::from("/gui/first");
    let second_cwd = PathBuf::from("/gui/second");
    let third_cwd = PathBuf::from("/gui/third");
    let resume = Resume {
        line: "codex resume saved-conversation".into(),
        submit: true,
        cwd: "/gui/command-folder".into(),
        program_name: Some("codex".into()),
    };
    let mut first = session(&workspace.focused_tab().unwrap().session.0);
    first.cwd = Some(first_cwd.clone());
    assert!(workspace.update_session_restore(&first) == RestoreChange::Folder);
    workspace.add_tab(
        Some(left),
        SessionId("old-second".into()),
        Some(Restore {
            cwd: second_cwd,
            resume: Some(resume.clone()),
        }),
        TabState::Live,
    );
    workspace
        .split(left, Axis::Horizontal, third_cwd.clone())
        .unwrap();
    workspace.rename_tab(TabId(2), "Saved command");
    assert!(workspace.move_divider_to(&[], 400., 1000.));
    workspace.sidebar_visible = false;
    let old_ids: HashSet<_> = workspace
        .tabs()
        .map(|(_, tab)| tab.session.clone())
        .collect();
    state.store_layout(&workspace);

    let mut gui = Gui::open(cx, state, false);
    let requests = gui.requests();
    assert!(
        !requests
            .iter()
            .any(|request| matches!(request, ClientMessage::Create { .. }))
    );
    gui.feed(HostMessage::Sessions(Vec::new()));
    let requests = gui.requests();
    let creates: Vec<_> = requests
        .iter()
        .filter_map(|request| match request {
            ClientMessage::Create {
                session,
                cwd,
                size,
                scrollback_lines,
                resume,
            } => Some((session, cwd, *size, *scrollback_lines, resume)),
            _ => None,
        })
        .collect();
    let expected = [
        (&first_cwd, None),
        (&resume.cwd, Some(resume.clone())),
        (&third_cwd, None),
    ];
    assert_eq!(creates.len(), expected.len(), "{requests:?}");
    let mut created = HashSet::new();
    let ids_and_sizes: Vec<_> = expected
        .iter()
        .map(|(expected_cwd, expected_resume)| {
            let (id, _, size, scrollback, resume) = creates
                .iter()
                .copied()
                .find(|(_, cwd, ..)| cwd == expected_cwd)
                .unwrap_or_else(|| panic!("missing Create for {expected_cwd:?} in {requests:?}"));
            assert_eq!(resume, expected_resume);
            assert_eq!(scrollback, 10_000);
            assert!(size.cols > 0 && size.rows > 0 && size.cell_width > 0 && size.cell_height > 0);
            assert!(!old_ids.contains(id), "{id}");
            assert!(created.insert(id));
            (id.clone(), size)
        })
        .collect();
    let [
        (first, first_grid),
        (second, second_grid),
        (third, third_grid),
    ] = ids_and_sizes.as_slice()
    else {
        unreachable!()
    };
    assert_eq!(first_grid, second_grid);

    let (left, right) = (gui.bounds("pane-body-1"), gui.bounds("pane-body-2"));
    let (tab_1, tab_2, tab_3) = (
        gui.bounds("tab-1"),
        gui.bounds("tab-2"),
        gui.bounds("tab-3"),
    );
    assert_eq!(left.top(), right.top());
    assert!(left.right() < right.left());
    let ratio = left.size.width / (right.right() - left.left());
    assert!((ratio - 0.4).abs() < 0.01, "{ratio}");
    assert!(left.left() <= tab_1.left() && tab_1.right() <= tab_2.left());
    assert!(tab_2.right() <= left.right());
    assert!(right.left() <= tab_3.left() && tab_3.right() <= right.right());
    assert!(tab_2.contains(&gui.bounds("label-Saved command").center()));

    gui.feed(HostMessage::Created {
        session: first.clone(),
        result: Ok(()),
    });
    assert!(
        !gui.requests()
            .iter()
            .any(|request| matches!(request, ClientMessage::Attach { .. }))
    );
    for (id, grid) in [(second, second_grid), (third, third_grid)] {
        gui.feed(HostMessage::Created {
            session: id.clone(),
            result: Ok(()),
        });
        assert_eq!(gui.attachment(id), *grid);
    }
    gui.click("tab-1");
    assert_eq!(gui.attachment(first), *first_grid);
}

#[gpui::test]
fn new_tabs_use_the_start_folder_and_splits_use_the_active_tab_folder(cx: &mut TestAppContext) {
    let state = StateDir::new();
    let start_folder = Path::new("/gui/configured-start");
    let current = session("current");
    let current_folder = current.cwd.clone().unwrap();
    fs::write(
        state.0.join("settings.json"),
        r#"{"start_folder":"/gui/configured-start"}"#,
    )
    .unwrap();
    let mut workspace = state.load_layout();
    assign_saved_sessions(&mut workspace, &[(TabId(1), &current.id)]);
    state.store_layout(&workspace);
    let mut gui = Gui::open(cx, state, false);
    gui.feed(HostMessage::Sessions(vec![current]));
    gui.requests();

    let created_folders = |gui: &Gui| {
        gui.requests()
            .into_iter()
            .filter_map(|request| match request {
                ClientMessage::Create { cwd, .. } => Some(cwd),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    gui.click("new-tab-1");
    assert_eq!(created_folders(&gui), [start_folder]);

    gui.click("tab-1");
    gui.window.simulate_keystrokes("cmd-d");
    gui.refresh();
    gui.bounds("pane-body-2");
    assert_eq!(created_folders(&gui), [current_folder]);
}

struct QuadCapture(Rc<RefCell<Vec<Quad>>>);

struct PaintTracking {
    _headless: HeadlessAppContext,
    sprites: Rc<RefCell<Vec<gpui::MonochromeSprite>>>,
}

impl PaintTracking {
    fn with_test_context() -> (Self, TestAppContext) {
        let sprites = Rc::new(RefCell::new(Vec::new()));
        let headless = HeadlessAppContext::with_platform(
            Arc::new(PaintTrackingText),
            Arc::new(crate::icons::IconAssets),
            {
                let sprites = sprites.clone();
                move || {
                    Ok(Some(Box::new(SpriteCapture {
                        sprites: sprites.clone(),
                        atlas: Arc::new(PaintTrackingAtlas::default()),
                    })))
                }
            },
        );
        let mut cx = TestAppContext::single();
        cx.app = headless.app.clone();
        cx.background_executor = headless.background_executor().clone();
        cx.foreground_executor = headless.foreground_executor().clone();
        cx.dispatcher = cx
            .foreground_executor
            .dispatcher()
            .as_test()
            .unwrap()
            .clone();
        (
            Self {
                _headless: headless,
                sprites,
            },
            cx,
        )
    }

    fn visible_sprites(
        &self,
        gui: &mut Gui,
        selector: &'static str,
    ) -> Vec<gpui::MonochromeSprite> {
        let bounds = gui.window.debug_bounds(selector).unwrap();
        let bounds = gui.window.update(|window, _| {
            window.render_to_image().unwrap();
            bounds.scale(window.scale_factor())
        });
        self.sprites
            .borrow()
            .iter()
            .filter(|sprite| {
                let center = sprite.bounds.center();
                bounds.contains(&center) && sprite.content_mask.bounds.contains(&center)
            })
            .cloned()
            .collect()
    }

    fn tiles(&self, gui: &mut Gui, selector: &'static str) -> Vec<u32> {
        let mut tiles: Vec<_> = self
            .visible_sprites(gui, selector)
            .into_iter()
            .map(|sprite| sprite.tile.tile_id.0)
            .collect();
        assert!(!tiles.is_empty(), "{selector} has no painted tiles");
        tiles.sort_unstable();
        tiles
    }
}

struct SpriteCapture {
    sprites: Rc<RefCell<Vec<gpui::MonochromeSprite>>>,
    atlas: Arc<PaintTrackingAtlas>,
}

impl PlatformHeadlessRenderer for SpriteCapture {
    fn render_scene_to_image(
        &mut self,
        scene: &Scene,
        _: Size<DevicePixels>,
    ) -> gpui::Result<image::RgbaImage> {
        self.sprites
            .borrow_mut()
            .clone_from(&scene.monochrome_sprites);
        Ok(image::RgbaImage::default())
    }

    fn render_scene(&mut self, _: &Scene, _: Size<DevicePixels>) -> gpui::Result<()> {
        Ok(())
    }

    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        self.atlas.clone()
    }
}

struct PaintTrackingText;

impl gpui::PlatformTextSystem for PaintTrackingText {
    fn add_fonts(&self, fonts: Vec<Cow<'static, [u8]>>) -> gpui::Result<()> {
        NoopTextSystem.add_fonts(fonts)
    }

    fn all_font_names(&self) -> Vec<String> {
        NoopTextSystem.all_font_names()
    }

    fn font_id(&self, descriptor: &gpui::Font) -> gpui::Result<gpui::FontId> {
        NoopTextSystem.font_id(descriptor)
    }

    fn font_metrics(&self, font_id: gpui::FontId) -> gpui::FontMetrics {
        NoopTextSystem.font_metrics(font_id)
    }

    fn typographic_bounds(
        &self,
        font_id: gpui::FontId,
        glyph_id: gpui::GlyphId,
    ) -> gpui::Result<Bounds<f32>> {
        NoopTextSystem.typographic_bounds(font_id, glyph_id)
    }

    fn advance(&self, font_id: gpui::FontId, glyph_id: gpui::GlyphId) -> gpui::Result<Size<f32>> {
        NoopTextSystem.advance(font_id, glyph_id)
    }

    fn glyph_for_char(&self, font_id: gpui::FontId, ch: char) -> Option<gpui::GlyphId> {
        NoopTextSystem.glyph_for_char(font_id, ch)
    }

    fn glyph_raster_bounds(
        &self,
        _: &gpui::RenderGlyphParams,
    ) -> gpui::Result<Bounds<DevicePixels>> {
        Ok(Bounds::new(
            point(DevicePixels(0), DevicePixels(-1)),
            size(DevicePixels(1), DevicePixels(1)),
        ))
    }

    fn rasterize_glyph(
        &self,
        _: &gpui::RenderGlyphParams,
        bounds: Bounds<DevicePixels>,
    ) -> gpui::Result<(Size<DevicePixels>, Vec<u8>)> {
        Ok((bounds.size, vec![255]))
    }

    fn layout_line(
        &self,
        text: &str,
        font_size: Pixels,
        runs: &[gpui::FontRun],
    ) -> gpui::LineLayout {
        NoopTextSystem.layout_line(text, font_size, runs)
    }

    fn recommended_rendering_mode(
        &self,
        font_id: gpui::FontId,
        font_size: Pixels,
    ) -> gpui::TextRenderingMode {
        NoopTextSystem.recommended_rendering_mode(font_id, font_size)
    }
}

#[derive(Default)]
struct PaintTrackingAtlas(AtomicU32);

impl PlatformAtlas for PaintTrackingAtlas {
    fn get_or_insert_with<'a>(
        &self,
        key: AtlasKey,
        build: &mut dyn FnMut() -> gpui::Result<Option<(Size<DevicePixels>, Cow<'a, [u8]>)>>,
    ) -> gpui::Result<Option<AtlasTile>> {
        Ok(build()?.map(|(size, _)| AtlasTile {
            texture_id: AtlasTextureId {
                index: 0,
                kind: key.texture_kind(),
            },
            tile_id: gpui::TileId(self.0.fetch_add(1, Ordering::Relaxed)),
            padding: 0,
            bounds: Bounds::new(Point::default(), size),
        }))
    }

    fn remove(&self, _: &AtlasKey) {}

    fn remove_where(&self, _: &mut dyn FnMut(&AtlasKey) -> bool) {}

    fn texture_bytes(&self, _: AtlasTextureId) -> usize {
        0
    }

    fn take_glyphs_invalidated(&self) -> bool {
        true
    }
}

impl PlatformHeadlessRenderer for QuadCapture {
    fn render_scene_to_image(
        &mut self,
        scene: &Scene,
        size: Size<DevicePixels>,
    ) -> gpui::Result<image::RgbaImage> {
        self.render_scene(scene, size)?;
        Ok(image::RgbaImage::default())
    }

    fn render_scene(&mut self, scene: &Scene, _: Size<DevicePixels>) -> gpui::Result<()> {
        self.0.borrow_mut().clone_from(&scene.quads);
        Ok(())
    }

    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        Arc::new(NoSprites)
    }
}

struct NoSprites;

impl PlatformAtlas for NoSprites {
    fn get_or_insert_with<'a>(
        &self,
        _: AtlasKey,
        _: &mut dyn FnMut() -> gpui::Result<Option<(Size<DevicePixels>, Cow<'a, [u8]>)>>,
    ) -> gpui::Result<Option<AtlasTile>> {
        Ok(None)
    }

    fn remove(&self, _: &AtlasKey) {}

    fn remove_where(&self, _: &mut dyn FnMut(&AtlasKey) -> bool) {}

    fn texture_bytes(&self, _: AtlasTextureId) -> usize {
        0
    }

    fn take_glyphs_invalidated(&self) -> bool {
        false
    }
}

#[test]
fn dragging_over_a_floating_body_edge_highlights_the_full_body() {
    let state = StateDir::new();
    let mut workspace = state.load_layout();
    workspace.toggle_floating(
        || START.into(),
        WorkspaceSize {
            width: 960.,
            height: 650.,
        },
    );
    state.store_layout(&workspace);

    let captured = Rc::new(RefCell::new(Vec::new()));
    let mut cx = HeadlessAppContext::with_platform(Arc::new(NoopTextSystem), Arc::new(()), {
        let captured = captured.clone();
        move || Ok(Some(Box::new(QuadCapture(captured.clone()))))
    });
    let (connect_host, _host) = MemoryHost::pair();
    let main = open_headless_main_window(&mut cx, &state, connect_host);
    cx.run_until_parked();
    let scale = cx
        .update_window(main.into(), |_, window, _| window.scale_factor())
        .unwrap();
    let theme = Appearance::Dark.theme();
    let bar_height = px(crate::geometry::TAB_BAR_HEIGHT).scale(scale);
    let border = crate::geometry::PANE_BORDER.scale(scale);
    cx.capture_screenshot(main.into()).unwrap();
    let quads = captured.take();
    let mut bars: Vec<_> = quads
        .iter()
        .filter(|quad| {
            quad.background == hsla(theme.tab_strip).into() && quad.bounds.size.height == bar_height
        })
        .map(|quad| quad.bounds)
        .collect();
    bars.sort_by_key(|bounds| (bounds.top(), bounds.left(), bounds.size.width));
    bars.dedup();
    let [split, floating] = bars.as_slice() else {
        panic!("expected two tab bars, got {bars:?}");
    };
    let frame = quads
        .iter()
        .find(|quad| {
            quad.border_color == hsla(theme.accent)
                && quad.bounds.left() + border == floating.left()
                && quad.bounds.top() + border == floating.top()
        })
        .expect("the floating frame should be painted")
        .bounds;
    let to_pixels = |value: gpui::ScaledPixels| px(value.as_f32() / scale);
    let from = point(
        to_pixels(split.left()) + px(30.),
        to_pixels(split.center().y),
    );
    let edge = point(
        to_pixels(floating.right()) - px(12.),
        to_pixels(floating.bottom()) + px(80.),
    );
    cx.update_window(main.into(), |_, window, cx| {
        let modifiers = Modifiers::none();
        window.dispatch_event(
            PlatformInput::MouseDown(MouseDownEvent {
                button: MouseButton::Left,
                position: from,
                modifiers,
                click_count: 1,
                first_mouse: false,
            }),
            cx,
        );
        window.dispatch_event(
            PlatformInput::MouseMove(MouseMoveEvent {
                position: from + point(px(8.), px(0.)),
                pressed_button: Some(MouseButton::Left),
                modifiers,
            }),
            cx,
        );
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(main.into(), |_, window, cx| {
        window.dispatch_event(
            PlatformInput::MouseMove(MouseMoveEvent {
                position: edge,
                pressed_button: Some(MouseButton::Left),
                modifiers: Modifiers::none(),
            }),
            cx,
        );
    })
    .unwrap();
    cx.run_until_parked();
    cx.capture_screenshot(main.into()).unwrap();
    let highlights: Vec<_> = captured
        .take()
        .into_iter()
        .filter(|quad| quad.background == hsla(theme.accent).opacity(0.2).into())
        .map(|quad| quad.bounds)
        .collect();
    let [highlight] = highlights.as_slice() else {
        panic!("expected one drop highlight, got {highlights:?}");
    };
    assert_eq!(highlight.top(), floating.bottom());
    assert_eq!(highlight.left(), floating.left());
    assert_eq!(highlight.size.width, floating.size.width);
    assert_eq!(highlight.bottom(), frame.bottom() - border);
    assert!(highlight.contains(&edge.map(|value| value.scale(scale))));
}

#[test]
fn tab_strip_paints_a_shadow_only_at_the_hidden_edge_in_each_appearance() {
    let state = StateDir::new();
    let mut workspace = state.load_layout();
    let pane = PaneId(1);
    for index in 2..=6 {
        workspace.add_tab(
            Some(pane),
            SessionId(index.to_string()),
            None,
            TabState::Live,
        );
    }
    workspace.activate_tab(pane, TabId(1));
    workspace.sidebar_visible = false;
    state.store_layout(&workspace);

    let captured = Rc::new(RefCell::new(Vec::new()));
    let mut cx = HeadlessAppContext::with_platform(Arc::new(NoopTextSystem), Arc::new(()), {
        let captured = captured.clone();
        move || Ok(Some(Box::new(QuadCapture(captured.clone()))))
    });
    let (connect_host, _host) = MemoryHost::pair();
    let main = open_headless_main_window(&mut cx, &state, connect_host);
    cx.update_window(main.into(), |_, window, cx| {
        window.resize(size(px(640.), px(720.)));
        window.bounds_changed(cx);
    })
    .unwrap();
    cx.run_until_parked();

    for appearance in [Appearance::Light, Appearance::Dark] {
        cx.update(|cx| {
            cx.set_global(appearance::GlobalAppearance(appearance));
            cx.refresh_windows();
        });
        cx.run_until_parked();
        let theme = appearance.theme();
        let bar_color = hsla(theme.tab_strip);
        let shadow = hsla(theme.shadow).opacity(theme.tab_edge_shadow_opacity);
        let scale = cx
            .update_window(main.into(), |_, window, _| window.scale_factor())
            .unwrap();
        let height = px(crate::geometry::TAB_BAR_HEIGHT).scale(scale);
        cx.capture_screenshot(main.into()).unwrap();
        let bar = captured
            .take()
            .into_iter()
            .find(|quad| {
                quad.background == bar_color.into()
                    && quad.bounds.size.height == height
                    && quad.bounds.size.width > px(220.).scale(scale)
            })
            .expect("the tab bar should be painted")
            .bounds;
        let position = bar
            .center()
            .map(|coordinate| px(coordinate.as_f32() / scale));
        for hidden_left in [false, true] {
            let angle = if hidden_left { 90. } else { 270. };
            let direction = if hidden_left { -2000. } else { 2000. };
            cx.update_window(main.into(), |_, window, cx| {
                window.dispatch_event(
                    PlatformInput::Scroll(ScrollEvent {
                        position,
                        delta: ScrollDelta::Pixels(point(px(direction), px(0.))),
                        modifiers: Modifiers::none(),
                        touch_phase: TouchPhase::Moved,
                        source: ScrollSource::Pointer,
                    }),
                    cx,
                );
            })
            .unwrap();
            cx.run_until_parked();
            cx.capture_screenshot(main.into()).unwrap();
            let quads = captured.take();
            let edges: Vec<_> = quads
                .iter()
                .filter(|quad| {
                    quad.bounds.top() == bar.top()
                        && quad.bounds.size.height == height
                        && quad.bounds.size.width >= px(8.).scale(scale)
                        && quad.bounds.size.width <= px(16.).scale(scale)
                        && bar.contains(&quad.bounds.center())
                })
                .collect();
            let [edge] = edges.as_slice() else {
                panic!("expected an edge quad only on the hidden side, found {edges:?}");
            };
            assert_eq!(edge.bounds.center().x < bar.center().x, hidden_left);
            assert_eq!(
                edge.background,
                linear_gradient(
                    angle,
                    linear_color_stop(shadow, 0.),
                    linear_color_stop(shadow.opacity(0.), 1.)
                )
            );
            assert_ne!(bar_color.blend(shadow), bar_color);
            assert!(edge.bounds.size.width >= px(12.).scale(scale));
        }
    }
}

#[test]
fn selecting_an_accent_swatch_repaints_only_the_focused_pane_border_and_saves_once() {
    let state = StateDir::new();
    let mut workspace = state.load_layout();
    workspace
        .split(PaneId(1), Axis::Horizontal, START.into())
        .unwrap();
    assert!(PaneFocus::default().record(&mut workspace, PaneId(1)));
    workspace.sidebar_visible = false;
    state.store_layout(&workspace);

    let captured = Rc::new(RefCell::new(Vec::new()));
    let mut cx = HeadlessAppContext::with_platform(Arc::new(NoopTextSystem), Arc::new(()), {
        let captured = captured.clone();
        move || Ok(Some(Box::new(QuadCapture(captured.clone()))))
    });
    let (connect_host, _host) = MemoryHost::pair();
    let main = open_headless_main_window(&mut cx, &state, connect_host);
    cx.run_until_parked();

    let painted_quads = |cx: &mut HeadlessAppContext, handle: AnyWindowHandle| {
        let (scale, viewport) = cx
            .update_window(handle, |_, window, _| {
                window.render_to_image().unwrap();
                (window.scale_factor(), window.viewport_size())
            })
            .unwrap();
        (captured.take(), scale, viewport)
    };
    let (before, scale, viewport) = painted_quads(&mut cx, main.into());
    let pane_border = crate::geometry::PANE_BORDER.scale(scale);
    let focused_pane_border = |quads: Vec<Quad>| {
        let borders: Vec<_> = quads
            .into_iter()
            .filter(|quad| {
                quad.bounds.size.width > (viewport.width / 4.).scale(scale)
                    && quad.bounds.size.height > (viewport.height / 4.).scale(scale)
                    && !quad.border_color.is_transparent()
            })
            .collect();
        let [top, bottom, left, right] = borders.as_slice() else {
            panic!("expected only the focused pane's four border strips, got {borders:?}");
        };
        let focused = *top;
        assert!(focused.bounds.center().x < (viewport.width / 2.).scale(scale));
        let bounds = focused.bounds;
        let inner_top = bounds.top() + pane_border;
        let inner_bottom = bounds.bottom() - pane_border;
        let strips = [
            Bounds::from_corners(bounds.origin, point(bounds.right(), inner_top)),
            Bounds::from_corners(point(bounds.left(), inner_bottom), bounds.bottom_right()),
            Bounds::from_corners(
                point(bounds.left(), inner_top),
                point(bounds.left() + pane_border, inner_bottom),
            ),
            Bounds::from_corners(
                point(bounds.right() - pane_border, inner_top),
                point(bounds.right(), inner_bottom),
            ),
        ];
        for border in [top, bottom, left, right] {
            assert_eq!(
                border.bounds, focused.bounds,
                "the unfocused split pane should have no visible border"
            );
            assert_eq!(border.border_color, focused.border_color);
            assert_eq!(border.background, focused.border_color.into());
        }
        for strip in strips {
            assert!(borders.iter().any(|quad| quad.content_mask.bounds == strip));
        }
        focused
    };
    let focused = focused_pane_border(before);
    let theme = Appearance::Dark.theme();
    assert_eq!(focused.border_color, hsla(theme.accent));

    cx.update(settings::open);
    cx.run_until_parked();
    let settings = cx.update(|cx| {
        cx.windows()
            .into_iter()
            .find(|window| *window != main.into())
            .expect("the settings window should open")
    });
    cx.update_window(settings, |_, window, cx| {
        window.resize(size(px(254.), px(700.)));
        window.bounds_changed(cx);
    })
    .unwrap();
    cx.run_until_parked();
    let (swatches, scale, viewport) = painted_quads(&mut cx, settings);
    let find_swatch = |accent: AccentSetting| {
        let color = hsla(accent.palette().theme(Appearance::Dark).accent);
        swatches
            .iter()
            .find(|quad| quad.background == color.into())
            .expect("the swatch should be painted")
    };
    let swatch = find_swatch(AccentSetting::Purple);
    let graphite = find_swatch(AccentSetting::Graphite);
    for swatch in [swatch, graphite] {
        assert!(swatch.bounds.size.width >= px(26.).scale(scale));
        assert!(swatch.bounds.size.height >= px(26.).scale(scale));
        assert!(swatch.bounds.right() <= viewport.width.scale(scale));
    }
    assert!(graphite.bounds.top() >= swatch.bounds.bottom());

    let center = swatch.bounds.center();
    let position = point(
        px(f64::from(center.x) as f32 / scale),
        px(f64::from(center.y) as f32 / scale),
    );
    let click_swatch = |cx: &mut HeadlessAppContext| {
        cx.update_window(settings, |_, window, cx| {
            window.dispatch_event(
                MouseMoveEvent {
                    position,
                    pressed_button: None,
                    modifiers: Modifiers::none(),
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(
                MouseDownEvent {
                    button: MouseButton::Left,
                    position,
                    modifiers: Modifiers::none(),
                    click_count: 1,
                    first_mouse: false,
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(
                MouseUpEvent {
                    button: MouseButton::Left,
                    position,
                    modifiers: Modifiers::none(),
                    click_count: 1,
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        cx.run_until_parked();
    };
    let notifications = Rc::new(Cell::new(0));
    let _subscription = cx.update(|cx| {
        let notifications = notifications.clone();
        cx.observe_global::<SettingsGlobal>(move |_| notifications.set(notifications.get() + 1))
    });
    click_swatch(&mut cx);
    let (after, _, _) = painted_quads(&mut cx, main.into());
    let repainted = focused_pane_border(after);
    assert_eq!(repainted.bounds, focused.bounds);
    assert_eq!(
        repainted.border_color,
        hsla(
            AccentSetting::Purple
                .palette()
                .theme(Appearance::Dark)
                .accent
        )
    );

    let path = state.0.join("settings.json");
    let Loaded::Saved(saved) = Settings::load(&path).unwrap() else {
        panic!("the accent should be saved to settings.json");
    };
    assert_eq!(saved.accent, AccentSetting::Purple);
    assert_eq!(notifications.get(), 1);

    let saved_json = fs::read_to_string(&path).unwrap() + "\n";
    fs::write(&path, &saved_json).unwrap();
    click_swatch(&mut cx);
    assert_eq!(fs::read_to_string(&path).unwrap(), saved_json);
    assert_eq!(notifications.get(), 1);
}

#[gpui::test]
fn consecutive_splits_are_saved_only_after_the_last_save_delay(cx: &mut TestAppContext) {
    let state = StateDir::new();
    let mut workspace = state.load_layout();
    let first = session("first");
    assign_saved_sessions(&mut workspace, &[(TabId(1), &first.id)]);
    state.store_layout(&workspace);

    let mut gui = Gui::open(cx, state, true);
    gui.feed(HostMessage::Sessions(vec![first.clone()]));
    gui.advance_clock(SAVE_DELAY);
    let path = gui.state.0.join("workspace.json");
    let before = fs::read(&path).unwrap();
    assert!(matches!(
        gui.state.load_layout().root(),
        Some(Node::Pane(_))
    ));
    gui.requests();

    gui.window.simulate_keystrokes("cmd-d");
    gui.refresh();
    let (left, right) = (gui.bounds("pane-body-1"), gui.bounds("pane-body-2"));
    assert!(left.right() < right.left());
    let gap = SAVE_DELAY / 2;
    gui.advance_clock(gap);
    assert_eq!(fs::read(&path).unwrap(), before);

    gui.window.simulate_keystrokes("cmd-shift-d");
    gui.refresh();
    let (top, bottom) = (gui.bounds("pane-body-2"), gui.bounds("pane-body-3"));
    assert!(top.bottom() < bottom.top());
    let split_sessions: Vec<_> = gui
        .requests()
        .into_iter()
        .filter_map(|request| match request {
            ClientMessage::Create { session, .. } => Some(session),
            _ => None,
        })
        .collect();
    assert_eq!(split_sessions.len(), 2);

    gui.advance_clock(SAVE_DELAY - gap);
    assert_eq!(fs::read(&path).unwrap(), before);
    let tick = Duration::from_millis(1);
    gui.advance_clock(gap - tick);
    assert_eq!(fs::read(&path).unwrap(), before);

    gui.advance_clock(tick);
    let saved = gui.state.load_layout();
    let Some(Node::Split(split)) = saved
        .root()
        .filter(|node| matches!(node, Node::Split(split) if split.axis() == Axis::Horizontal))
    else {
        panic!("expected a saved horizontal split, got {:?}", saved.root())
    };
    let (left, right) = (split.first(), split.second());
    let Node::Pane(left) = left else {
        panic!("expected a pane on the left")
    };
    let Node::Split(split) = right else {
        panic!("expected a vertical split on the right")
    };
    assert_eq!(split.axis(), Axis::Vertical);
    let (top, bottom) = (split.first(), split.second());
    let (Node::Pane(top), Node::Pane(bottom)) = (top, bottom) else {
        panic!("expected two panes on the right")
    };
    assert_eq!(left.id(), PaneId(1));
    assert_eq!(left.active_tab().session, first.id);
    assert_eq!(top.id(), PaneId(2));
    assert_eq!(top.active_tab().session, split_sessions[0]);
    assert_eq!(bottom.id(), PaneId(3));
    assert_eq!(bottom.active_tab().session, split_sessions[1]);
    assert_eq!(saved.focused(), Some(bottom.id()));

    gui.window.update(|window, _| window.remove_window());
    gui.window.run_until_parked();
}

#[gpui::test]
fn confirmed_quit_saves_the_latest_split_without_waiting_for_the_save_delay(
    cx: &mut TestAppContext,
) {
    let state = StateDir::new();
    let mut workspace = state.load_layout();
    let first = session("first");
    assign_saved_sessions(&mut workspace, &[(TabId(1), &first.id)]);
    state.store_layout(&workspace);

    let (connect, host) = MemoryHost::pair();
    let (events, incoming) = async_channel::unbounded();
    let mut gui = Gui::open_with_host(
        cx,
        state,
        true,
        Arc::new(move |confirmed, appearance, replaced| {
            let (connection, _) = connect(confirmed, appearance, replaced)?;
            Ok((connection, incoming.clone()))
        }),
        host,
    );
    events
        .try_send(HostEvent::Message(HostMessage::Sessions(vec![
            first.clone(),
        ])))
        .unwrap();
    gui.refresh();
    gui.advance_clock(SAVE_DELAY);
    let path = gui.state.0.join("workspace.json");
    let before = fs::read(&path).unwrap();
    gui.requests();

    let clock = gui.window.executor();
    let before_split = clock.now();
    gui.window.simulate_keystrokes("cmd-d");
    gui.refresh();
    let split_session = gui
        .requests()
        .into_iter()
        .find_map(|request| match request {
            ClientMessage::Create { session, .. } => Some(session),
            _ => None,
        })
        .expect("new split shell");
    gui.window.simulate_keystrokes("cmd-q");
    assert_eq!(gui.requests(), [ClientMessage::CheckQuit]);
    events
        .try_send(HostEvent::Message(HostMessage::QuitPrograms(vec![
            QuitProgram {
                program: "editor".into(),
                cwd: first.cwd,
            },
        ])))
        .unwrap();
    gui.refresh();
    assert!(gui.window.has_pending_prompt());
    gui.window.simulate_prompt_answer("Quit");
    gui.refresh();
    assert_eq!(
        gui.requests(),
        [ClientMessage::Shutdown {
            only_if_empty: false
        }]
    );
    assert_eq!(fs::read(&path).unwrap(), before);

    events
        .try_send(HostEvent::Message(HostMessage::ShutdownComplete))
        .unwrap();
    events
        .try_send(HostEvent::Disconnected("host shut down".into()))
        .unwrap();
    gui.refresh();
    assert_eq!(clock.now(), before_split);
    assert_eq!(gui.requests(), []);

    let saved = gui.state.load_layout();
    let Some(Node::Split(split)) = saved
        .root()
        .filter(|node| matches!(node, Node::Split(split) if split.axis() == Axis::Horizontal))
    else {
        panic!("expected a saved horizontal split, got {:?}", saved.root())
    };
    let (left, right) = (split.first(), split.second());
    let (Node::Pane(left), Node::Pane(right)) = (left, right) else {
        panic!("expected two saved panes")
    };
    assert_eq!(left.active_tab().session, first.id);
    assert_eq!(right.active_tab().session, split_session);
    assert_eq!(saved.focused(), Some(right.id()));

    gui.window.update(|window, _| window.remove_window());
    gui.window.run_until_parked();
}

#[gpui::test]
fn quit_after_a_layout_save_error_can_retry_or_exit(cx: &mut TestAppContext) {
    for retry in [true, false] {
        let state = StateDir::new();
        let first = session("first");
        let mut workspace = state.load_layout();
        assign_saved_sessions(&mut workspace, &[(TabId(1), &first.id)]);
        state.store_layout(&workspace);
        let (connect, host) = MemoryHost::pair();
        let (events, incoming) = async_channel::unbounded();
        let mut gui = Gui::open_with_host(
            cx,
            state,
            true,
            Arc::new(move |confirmed, appearance, replaced| {
                let (connection, _) = connect(confirmed, appearance, replaced)?;
                Ok((connection, incoming.clone()))
            }),
            host,
        );
        events
            .try_send(HostEvent::Message(HostMessage::Sessions(vec![first])))
            .unwrap();
        gui.refresh();
        gui.requests();
        let path = gui.state.0.join("workspace.json");
        let previous = fs::read(&path).unwrap();
        let blocked = path.with_extension("json.tmp");
        fs::create_dir(&blocked).unwrap();
        gui.window.simulate_keystrokes("cmd-d");
        gui.refresh();
        gui.requests();
        if retry {
            gui.window.simulate_keystrokes("cmd-q");
        } else {
            assert!(!gui.window.simulate_close());
            gui.refresh();
        }
        assert_eq!(gui.requests(), [ClientMessage::CheckQuit]);
        events
            .try_send(HostEvent::Message(HostMessage::QuitPrograms(vec![])))
            .unwrap();
        gui.refresh();
        assert_eq!(
            gui.requests(),
            [ClientMessage::Shutdown {
                only_if_empty: false
            }]
        );
        events
            .try_send(HostEvent::Message(HostMessage::ShutdownComplete))
            .unwrap();
        events
            .try_send(HostEvent::Disconnected("host shut down".into()))
            .unwrap();
        gui.refresh();

        gui.bounds("retry-layout-save");
        gui.bounds("quit-without-saving");
        assert_eq!(fs::read(&path).unwrap(), previous);
        if retry {
            gui.click("retry-layout-save");
            gui.bounds("retry-layout-save");
            fs::remove_dir(&blocked).unwrap();
            gui.click("retry-layout-save");
            assert_eq!(gui.state.load_layout().panes().len(), 2);
        } else {
            gui.click("quit-without-saving");
            assert_eq!(fs::read(&path).unwrap(), previous);
        }
        assert!(gui.window.debug_bounds("retry-layout-save").is_none());
        assert!(gui.window.debug_bounds("quit-without-saving").is_none());
        assert!(gui.requests().is_empty());
        gui.window.update(|window, _| window.remove_window());
        gui.window.run_until_parked();
    }
}

#[gpui::test]
fn fish_session_pastes_and_drops_paths_using_fish_syntax(cx: &mut TestAppContext) {
    let mut fish = session("fish");
    fish.shell = "fish".into();
    let mut gui = Gui::with_tabs(cx, &[fish.clone()]);
    let grid = gui.attachment(&fish.id);
    gui.frame(&fish.id, grid, Mode::empty(), false);
    gui.requests();
    let paths = gpui::ExternalPaths([PathBuf::from("/tmp/a\nb ${c}")].into_iter().collect());
    let expected = ClientMessage::Input {
        session: fish.id.clone(),
        bytes: br"/tmp/a\x0Ab\ \$\{c\} ".to_vec(),
    };
    let position = gui.bounds("pane-body-1").center();
    gui.window.update(|window, cx| {
        window.dispatch_event(
            gpui::FileDropEvent::Entered {
                position,
                paths: paths.clone(),
            }
            .to_platform_input(),
            cx,
        );
    });
    gui.refresh();
    gui.window.update(|window, cx| {
        window.dispatch_event(
            gpui::FileDropEvent::Submit { position }.to_platform_input(),
            cx,
        );
        cx.write_to_clipboard(gpui::ClipboardEntry::ExternalPaths(paths).into());
    });
    gui.refresh();
    let input = |gui: &Gui| {
        gui.terminal_requests()
            .into_iter()
            .filter(|request| matches!(request, ClientMessage::Input { .. }))
            .collect::<Vec<_>>()
    };
    assert_eq!(input(&gui), std::slice::from_ref(&expected));
    gui.window.simulate_keystrokes("cmd-v");
    gui.refresh();
    assert_eq!(input(&gui), std::slice::from_ref(&expected));

    fish.shell = "zsh".into();
    fish.process = Some("fish".into());
    gui.feed(HostMessage::SessionChanged(Box::new(fish.clone())));
    gui.window.simulate_keystrokes("cmd-v");
    gui.refresh();
    assert_eq!(input(&gui), [expected]);

    fish.shell = "fish".into();
    fish.process = Some("bash".into());
    let session = fish.id.clone();
    gui.feed(HostMessage::SessionChanged(Box::new(fish)));
    gui.window.simulate_keystrokes("cmd-v");
    gui.refresh();
    assert_eq!(
        input(&gui),
        [ClientMessage::Input {
            session,
            bytes: br"$'/tmp/a\x0A\x62\x20\x24\x7B\x63\x7D' ".to_vec(),
        }]
    );
}

#[gpui::test]
fn startup_opens_a_workspace_past_the_previous_split_depth(cx: &mut TestAppContext) {
    let state = StateDir::new();
    let mut workspace = state.load_layout();
    for axis in [Axis::Horizontal, Axis::Vertical]
        .into_iter()
        .cycle()
        .take(256)
    {
        workspace
            .split(workspace.focused().unwrap(), axis, START.into())
            .unwrap();
    }
    state.store_layout(&workspace);
    let mut gui = Gui::open(cx, state, false);
    assert!(gui.window.debug_bounds("pane-body-1").is_some());
    assert!(gui.window.debug_bounds("pane-body-257").is_some());
}

#[gpui::test]
fn system_quit_saves_final_info_and_keeps_the_last_confirmed_unreported_tab(
    cx: &mut TestAppContext,
) {
    let state = StateDir::new();
    let mut workspace = state.load_layout();
    let mut first = session("first");
    let second = session("second");
    let mut unreported = session("unreported-codex");
    unreported.agent_program = Some(AgentProgram::Codex);
    unreported.resume = Some(Resume {
        cwd: unreported.cwd.clone().unwrap(),
        line: "codex --profile P resume 019abcde-f012-7abc-8def-0123456789ac".into(),
        program_name: Some("codex".into()),
        submit: true,
    });
    first.resume = Some(Resume {
        cwd: first.cwd.clone().unwrap(),
        line: "codex resume 019abcde-f012-7abc-8def-0123456789ab".into(),
        program_name: Some("codex".into()),
        submit: true,
    });
    assign_saved_sessions(&mut workspace, &[(TabId(1), &first.id)]);
    workspace.update_session_restore(&first);
    workspace.add_tab(Some(PaneId(1)), second.id.clone(), None, TabState::Live);
    workspace.add_tab(
        Some(PaneId(1)),
        unreported.id.clone(),
        fief_model::workspace::restore::session_restore(&unreported),
        TabState::Live,
    );
    state.store_layout(&workspace);

    let (connect, host) = MemoryHost::pair();
    let (events, incoming) = async_channel::unbounded();
    let mut gui = Gui::open_with_host(
        cx,
        state,
        true,
        Arc::new(move |confirmed, appearance, replaced| {
            let (connection, _) = connect(confirmed, appearance, replaced)?;
            Ok((connection, incoming.clone()))
        }),
        host,
    );
    events
        .try_send(HostEvent::Message(HostMessage::Sessions(vec![
            first.clone(),
            second.clone(),
            unreported.clone(),
        ])))
        .unwrap();
    gui.refresh();
    gui.requests();

    let final_restore = Restore {
        cwd: "/gui/final".into(),
        resume: Some(Resume {
            cwd: "/gui/command".into(),
            line: "codex resume".into(),
            program_name: Some("codex".into()),
            submit: true,
        }),
    };
    let mut final_info = first;
    final_info.cwd = Some(final_restore.cwd.clone());
    final_info.resume = final_restore.resume.clone();
    gui.window
        .executor()
        .spawn(async move {
            events
                .try_send(HostEvent::Message(HostMessage::FinalSessionInfo(Box::new(
                    final_info,
                ))))
                .unwrap();
            events
                .try_send(HostEvent::Disconnected("host closed".into()))
                .unwrap();
        })
        .detach();
    cx.quit();

    assert_eq!(
        gui.requests(),
        [ClientMessage::Shutdown {
            only_if_empty: false
        }]
    );
    let saved = gui.state.load_layout();
    let pane = saved.pane(PaneId(1)).unwrap();
    assert_eq!(pane.tabs()[0].restore.as_ref(), Some(&final_restore));
    let second_cwd = second.cwd.unwrap();
    assert_eq!(
        pane.tabs()[1].restore,
        Some(Restore::shell_in(second_cwd.clone()))
    );
    let unreported_cwd = unreported.cwd.unwrap();
    let unreported_resume = unreported.resume.unwrap();
    assert_eq!(
        pane.tabs()[2].restore.as_ref().unwrap().resume.as_ref(),
        Some(&unreported_resume)
    );

    let mut restarted_app = cx.new_app();
    let mut restarted = Gui::open(&mut restarted_app, gui.state, false);
    restarted.feed(HostMessage::Sessions(vec![]));
    let creates: Vec<_> = restarted
        .requests()
        .into_iter()
        .filter_map(|request| match request {
            ClientMessage::Create { cwd, resume, .. } => Some((cwd, resume)),
            _ => None,
        })
        .collect();
    assert_eq!(
        creates,
        [
            (final_restore.shell_cwd().to_owned(), final_restore.resume),
            (second_cwd, None),
            (unreported_cwd, Some(unreported_resume)),
        ]
    );
}

#[cfg(target_os = "macos")]
pub(crate) fn xcode_cache(
    home: &std::path::Path,
    project: &str,
    modified: std::time::SystemTime,
) -> PathBuf {
    let cache = home
        .join("Library/Developer/Xcode/DerivedData")
        .join(project);
    fs::create_dir_all(&cache).unwrap();
    let plist = cache.join("info.plist");
    let workspace = home
        .join("projects")
        .join(project)
        .join("Project.xcworkspace");
    fs::write(
        &plist,
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>LastAccessedDate</key><date>2000-01-01T00:00:00Z</date>
<key>WorkspacePath</key><string>{}</string>
</dict></plist>"#,
            workspace
                .to_str()
                .unwrap()
                .replace('&', "&amp;")
                .replace('<', "&lt;")
        ),
    )
    .unwrap();
    for path in [&plist, &cache] {
        fs::File::open(path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }
    cache
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn review_caches_deletes_the_confirmed_old_cache_with_an_open_tab_in_its_repository(
    cx: &mut TestAppContext,
) {
    use fief_external::developer_caches::CacheTools;
    use fief_model::cleanup_period::{CleanupPeriod, PeriodUnit};
    use std::{num::NonZeroU32, time::SystemTime};

    let state = StateDir::new();
    let home = state.0.canonicalize().unwrap();
    let now = SystemTime::now();
    let old = now - Duration::from_secs(3 * 3_600);
    let chosen = xcode_cache(&home, "a", old);
    let other = xcode_cache(&home, "b", old);
    let recent = xcode_cache(&home, "c", now);
    let project = home.join("projects/a");
    let source = project.join("src");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir(project.join(".git")).unwrap();
    let mut session = session("cache-cleanup");
    session.cwd = Some(source);
    let mut workspace = state.load_layout();
    assign_saved_sessions(&mut workspace, &[(TabId(1), &session.id)]);
    state.store_layout(&workspace);
    let (connect_host, host) = MemoryHost::pair();
    let main = open_main_window(cx, &state, false, connect_host);
    cx.update(|cx| {
        let caches = &mut cx.global_mut::<SettingsGlobal>().0.caches;
        caches.period = CleanupPeriod {
            count: NonZeroU32::new(2).unwrap(),
            unit: PeriodUnit::Hours,
        };
        crate::developer_caches::initialize(main, CacheTools::new(home, Vec::new()), cx);
    });
    let main_window: AnyWindowHandle = main.into();
    host.send(HostMessage::Sessions(vec![session.clone()]));
    cx.run_until_parked();
    cx.dispatch_action(main_window, crate::actions::ReviewCaches);
    cx.run_until_parked();
    let cleanup = cx
        .windows()
        .into_iter()
        .find(|window| *window != main_window)
        .unwrap();
    let mut window = VisualTestContext::from_window(cleanup, cx);
    let frame = |window: &mut VisualTestContext| {
        window.run_until_parked();
        window.update(|window, cx| window.simulate_next_frame(cx));
        window.run_until_parked();
    };
    let click = |window: &mut VisualTestContext, selector| {
        let position = window.debug_bounds(selector).unwrap().center();
        window.simulate_mouse_move(position, None, Modifiers::none());
        window.simulate_click(position, Modifiers::none());
        frame(window);
    };
    frame(&mut window);
    assert!(window.debug_bounds("cache-row-0").is_some());
    assert!(window.debug_bounds("cache-row-1").is_some());
    assert!(window.debug_bounds("cache-row-2").is_none());
    click(&mut window, "delete-caches");
    assert!(!window.has_pending_prompt());
    click(&mut window, "select-cache-0");
    click(&mut window, "delete-caches");
    let (title, _) = window
        .pending_prompt()
        .expect("cache deletion confirmation");
    assert_eq!(title, "Delete 1 selected cache item?");
    assert!(chosen.join("info.plist").is_file());
    window.simulate_prompt_answer("Cancel");
    frame(&mut window);
    assert!(chosen.join("info.plist").is_file());

    click(&mut window, "delete-caches");
    let mut inside_cache = session.clone();
    inside_cache.cwd = Some(chosen.clone());
    host.send(HostMessage::SessionChanged(Box::new(inside_cache)));
    frame(&mut window);
    window.simulate_prompt_answer("Delete");
    frame(&mut window);
    assert!(!chosen.exists());
    assert!(other.join("info.plist").is_file());
    assert!(recent.join("info.plist").is_file());
    assert!(window.debug_bounds("cache-row-1").is_none());
    assert!(window.debug_bounds("cache-row-0").is_some());
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn clicking_disk_space_opens_the_cache_window(cx: &mut TestAppContext) {
    let folder = StateDir::new();
    let mut active = session("disk-space");
    active.cwd = Some(folder.0.clone());
    let mut gui = Gui::with_tabs(cx, &[active]);
    let main = cx.windows()[0];
    let handle = main.downcast::<Root>().unwrap();
    cx.update(|cx| {
        crate::developer_caches::initialize(
            handle,
            fief_external::developer_caches::CacheTools::new(folder.0.clone(), Vec::new()),
            cx,
        );
    });

    gui.click("status-disk-space");
    let mut cache = cache_window(cx, main);
    assert!(cache.debug_bounds("automatic-cache-cleanup").is_some());
    gui.click("status-disk-space");
    assert_eq!(cx.windows().len(), 2);
}

fn cache_window(cx: &mut TestAppContext, main: AnyWindowHandle) -> VisualTestContext {
    let cache = cx
        .windows()
        .into_iter()
        .find(|window| *window != main)
        .expect("the cache window should open");
    let mut cache = VisualTestContext::from_window(cache, cx);
    cache.run_until_parked();
    cache.update(|window, cx| window.simulate_next_frame(cx));
    cache
}

#[gpui::test]
fn settings_window_stays_single_when_it_receives_open_settings(cx: &mut TestAppContext) {
    let state = StateDir::new();
    let (connect_host, _host) = MemoryHost::pair();
    cx.update(|cx| {
        cx.on_action(|_: &OpenSettings, cx| settings::open(cx));
    });
    let main = open_main_window(cx, &state, false, connect_host).into();

    cx.dispatch_action(main, OpenSettings);
    let windows = cx.windows();
    assert_eq!(windows.len(), 2);
    let settings = windows.into_iter().find(|window| *window != main).unwrap();

    cx.dispatch_action(main, OpenSettings);
    assert_eq!(cx.windows().len(), 2);
    cx.dispatch_action(settings, OpenSettings);
    assert_eq!(cx.windows().len(), 2);

    cx.dispatch_action(settings, CloseWindow);
    assert_eq!(cx.windows(), vec![main]);
}

#[gpui::test]
fn cache_window_stays_single_when_it_receives_review_caches(cx: &mut TestAppContext) {
    let state = StateDir::new();
    let (connect_host, _host) = MemoryHost::pair();
    let main = open_main_window(cx, &state, false, connect_host);
    cx.update(|cx| {
        crate::developer_caches::initialize(
            main,
            fief_external::developer_caches::CacheTools::new(state.0.clone(), Vec::new()),
            cx,
        );
    });
    let main = main.into();

    cx.dispatch_action(main, ReviewCaches);
    let windows = cx.windows();
    assert_eq!(windows.len(), 2);
    let cache = windows.into_iter().find(|window| *window != main).unwrap();

    cx.dispatch_action(main, ReviewCaches);
    assert_eq!(cx.windows().len(), 2);
    cx.dispatch_action(cache, ReviewCaches);
    assert_eq!(cx.windows().len(), 2);

    cx.dispatch_action(cache, CloseWindow);
    assert_eq!(cx.windows(), vec![main]);
}

#[gpui::test]
fn cache_window_edits_the_shared_automatic_cleanup_settings(cx: &mut TestAppContext) {
    let state = StateDir::new();
    let (connect_host, _host) = MemoryHost::pair();
    let main = open_main_window(cx, &state, false, connect_host);
    cx.update(|cx| {
        crate::developer_caches::initialize(
            main,
            fief_external::developer_caches::CacheTools::new(state.0.clone(), Vec::new()),
            cx,
        );
    });
    let main = main.into();
    cx.dispatch_action(main, crate::actions::ReviewCaches);
    let mut cache = cache_window(cx, main);
    let settings_handle = open_settings_window(cx);
    let mut settings = VisualTestContext::from_window(settings_handle, cx);
    let click = |cache: &mut VisualTestContext, selector| {
        let point = cache.debug_bounds(selector).unwrap().center();
        cache.simulate_mouse_move(point, None, Modifiers::none());
        cache.simulate_click(point, Modifiers::none());
        cache.run_until_parked();
        cache.update(|window, cx| window.simulate_next_frame(cx));
    };
    assert!(cache.debug_bounds("automatic-trash-empty").is_some());
    assert!(cache.debug_bounds("trash-period-count").is_some());
    for selector in [
        "trash-period-Hours",
        "trash-period-Days",
        "trash-period-Weeks",
        "trash-period-Months",
        "trash-period-Years",
    ] {
        assert!(cache.debug_bounds(selector).is_some());
    }
    click(&mut cache, "automatic-cache-cleanup");
    let path = state.0.join("settings.json");
    let load = || {
        let Loaded::Saved(settings) = Settings::load(&path).unwrap() else {
            panic!("the cache window should save to settings.json");
        };
        settings
    };
    assert!(load().caches.automatic);
    let weeks = |count| fief_model::cleanup_period::CleanupPeriod {
        count: std::num::NonZeroU32::new(count).unwrap(),
        unit: fief_model::cleanup_period::PeriodUnit::Weeks,
    };
    click(&mut cache, "trash-period-Weeks");
    assert_eq!(load().trash.period, weeks(30));
    click(&mut cache, "trash-period-count");
    cache.simulate_keystrokes("cmd-a");
    cache.simulate_input("0");
    cache.update(|window, cx| window.simulate_next_frame(cx));
    assert_eq!(load().trash.period, weeks(30));

    cache.simulate_keystrokes("cmd-a");
    cache.simulate_input("12");
    cache.update(|window, cx| window.simulate_next_frame(cx));
    let saved = load();
    assert!(saved.caches.automatic);
    assert_eq!(saved.trash.period, weeks(12));
    assert!(!saved.trash.automatic);

    scroll_settings_to_bottom(&mut settings);
    click(&mut settings, "trash-period-count");
    settings.simulate_keystrokes("cmd-right");
    settings.simulate_input("3");
    settings.update(|window, cx| window.simulate_next_frame(cx));
    assert_eq!(load().trash.period, weeks(123));
}

#[gpui::test]
fn settings_saves_the_cache_count_and_units_and_ignores_invalid_counts(cx: &mut TestAppContext) {
    use fief_model::cleanup_period::{CleanupPeriod, PeriodUnit};
    use std::num::NonZeroU32;

    let state = StateDir::new();
    let (connect_host, _host) = MemoryHost::pair();
    open_main_window(cx, &state, false, connect_host);
    let handle = open_settings_window(cx);
    let mut settings = VisualTestContext::from_window(handle, cx);
    scroll_settings_to_bottom(&mut settings);
    let frame = |settings: &mut VisualTestContext| {
        settings.run_until_parked();
        settings.update(|window, cx| window.simulate_next_frame(cx));
    };
    let click = |settings: &mut VisualTestContext, selector| {
        let point = settings.debug_bounds(selector).unwrap().center();
        settings.simulate_mouse_move(point, None, Modifiers::none());
        settings.simulate_click(point, Modifiers::none());
        frame(settings);
    };
    let load = || {
        let Loaded::Saved(settings) = Settings::load(&state.0.join("settings.json")).unwrap()
        else {
            panic!("the cache period should be saved to settings.json");
        };
        settings
    };
    let period = |count, unit| CleanupPeriod {
        count: NonZeroU32::new(count).unwrap(),
        unit,
    };
    click(&mut settings, "cache-period-Hours");
    assert_eq!(load().caches.period, period(7, PeriodUnit::Hours));
    click(&mut settings, "cache-period-count");
    settings.simulate_keystrokes("cmd-a backspace");
    frame(&mut settings);
    assert_eq!(load().caches.period, period(7, PeriodUnit::Hours));
    for invalid in ["0", "abc"] {
        settings.simulate_keystrokes("cmd-a");
        settings.simulate_input(invalid);
        frame(&mut settings);
        assert_eq!(load().caches.period, period(7, PeriodUnit::Hours));
    }
    click(&mut settings, "cache-period-Weeks");
    assert_eq!(load().caches.period, period(7, PeriodUnit::Hours));
    click(&mut settings, "cache-period-count");
    settings.simulate_keystrokes("cmd-a");
    settings.simulate_input("12");
    frame(&mut settings);
    assert_eq!(load().caches.period, period(12, PeriodUnit::Weeks));
    for (selector, unit) in [
        ("cache-period-Months", PeriodUnit::Months),
        ("cache-period-Years", PeriodUnit::Years),
        ("cache-period-Days", PeriodUnit::Days),
    ] {
        click(&mut settings, selector);
        assert_eq!(load().caches.period, period(12, unit));
    }
    assert_eq!(load().trash, fief_model::trash::TrashSettings::default());
}

#[gpui::test]
fn enabling_automatic_trash_empty_needs_a_valid_period(cx: &mut TestAppContext) {
    let state = StateDir::new();
    let (connect_host, _host) = MemoryHost::pair();
    open_main_window(cx, &state, false, connect_host);
    let handle = open_settings_window(cx);
    let mut settings = VisualTestContext::from_window(handle, cx);
    let frame = |settings: &mut VisualTestContext| {
        settings.run_until_parked();
        settings.update(|window, cx| window.simulate_next_frame(cx));
    };
    scroll_settings_to_bottom(&mut settings);
    let click = |settings: &mut VisualTestContext, selector| {
        let point = settings.debug_bounds(selector).unwrap().center();
        settings.simulate_mouse_move(point, None, Modifiers::none());
        settings.simulate_click(point, Modifiers::none());
        frame(settings);
    };
    let current = |settings: &mut VisualTestContext| {
        settings.update(|_, cx| cx.global::<SettingsGlobal>().0.trash)
    };

    let weeks = |count| fief_model::trash::TrashSettings {
        automatic: false,
        period: fief_model::cleanup_period::CleanupPeriod {
            count: std::num::NonZeroU32::new(count).unwrap(),
            unit: fief_model::cleanup_period::PeriodUnit::Weeks,
        },
    };
    click(&mut settings, "trash-period-Weeks");
    click(&mut settings, "trash-period-count");
    settings.simulate_keystrokes("cmd-a");
    settings.simulate_input("0");
    frame(&mut settings);
    click(&mut settings, "automatic-trash-empty");
    assert_eq!(current(&mut settings), weeks(30));

    click(&mut settings, "trash-period-count");
    settings.simulate_keystrokes("cmd-a");
    settings.simulate_input("12");
    frame(&mut settings);
    assert_eq!(current(&mut settings), weeks(12));
    click(&mut settings, "automatic-trash-empty");
    let Loaded::Saved(saved) = Settings::load(&state.0.join("settings.json")).unwrap() else {
        panic!("enabling automatic Trash emptying should save the settings");
    };
    assert_eq!(current(&mut settings), saved.trash);
    assert!(saved.trash.automatic);
    assert_eq!(saved.trash.period.count.get(), 12);
    assert_eq!(
        saved.trash.period.unit,
        fief_model::cleanup_period::PeriodUnit::Weeks
    );
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn trash_deletion_failure_and_read_permission_have_distinct_settings_messages(
    cx: &mut TestAppContext,
) {
    use crate::trash_cleanup::{self, TrashCleanup};
    use fief_external::trash::TrashReport;

    let state = StateDir::new();
    let (connect_host, _host) = MemoryHost::pair();
    open_main_window(cx, &state, false, connect_host);
    cx.update(|cx| {
        cx.set_global(TrashCleanup::new(
            Arc::new(|_, _, _| TrashReport::default()),
            cx.background_executor().now(),
        ));
    });
    let handle = open_settings_window(cx);
    cx.update(|cx| cx.global_mut::<SettingsGlobal>().0.trash.automatic = true);
    let mut view = VisualTestContext::from_window(handle, cx);
    view.simulate_resize(size(px(560.), px(1200.)));
    for (report, failure, full_disk_access_denied) in [
        (
            TrashReport {
                deletion_errors: vec!["item: Operation not permitted".into()],
                ..TrashReport::default()
            },
            true,
            false,
        ),
        (
            TrashReport {
                scan_error: Some("Permission denied".into()),
                ..TrashReport::default()
            },
            true,
            false,
        ),
        (
            TrashReport {
                full_disk_access_denied: true,
                ..TrashReport::default()
            },
            false,
            true,
        ),
        (TrashReport::default(), false, false),
    ] {
        view.update(|_, cx| trash_cleanup::publish_report(report, cx));
        view.run_until_parked();
        view.update(|window, cx| window.simulate_next_frame(cx));
        assert_eq!(
            view.debug_bounds("trash-cleanup-failure").is_some(),
            failure
        );
        assert_eq!(
            view.debug_bounds("trash-full-disk-access-denied").is_some(),
            full_disk_access_denied
        );
        assert_eq!(
            view.debug_bounds("open-full-disk-access-settings")
                .is_some(),
            full_disk_access_denied
        );
    }
}

#[cfg(target_os = "macos")]
const FULL_DISK_ACCESS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles";

#[cfg(target_os = "macos")]
#[gpui::test]
fn trash_permission_denial_offers_full_disk_access_settings_in_both_windows(
    cx: &mut TestAppContext,
) {
    use crate::trash_cleanup::TrashCleanup;
    use fief_external::trash::TrashReport;

    let state = StateDir::new();
    let (connect_host, _host) = MemoryHost::pair();
    let main = open_main_window(cx, &state, false, connect_host);
    cx.update(|cx| {
        crate::developer_caches::initialize(
            main,
            fief_external::developer_caches::CacheTools::new(state.0.clone(), Vec::new()),
            cx,
        );
        cx.set_global(TrashCleanup::new(
            Arc::new(|_, _, _| TrashReport {
                full_disk_access_denied: true,
                ..TrashReport::default()
            }),
            cx.background_executor().now(),
        ));
        cx.global_mut::<SettingsGlobal>().0.trash.automatic = true;
    });
    let main = main.into();
    let settings_handle = open_settings_window(cx);
    let mut settings = VisualTestContext::from_window(settings_handle, cx);
    cx.run_until_parked();
    assert_eq!(cx.opened_url(), None);
    scroll_settings_to_bottom(&mut settings);
    click_full_disk_access_settings(&mut settings);
    assert_eq!(cx.opened_url().as_deref(), Some(FULL_DISK_ACCESS_URL));

    cx.update(|cx| cx.open_url("about:blank"));
    cx.dispatch_action(main, crate::actions::ReviewCaches);
    let cache = cx
        .windows()
        .into_iter()
        .find(|window| *window != main && *window != settings_handle)
        .unwrap();
    click_full_disk_access_settings(&mut VisualTestContext::from_window(cache, cx));
    assert_eq!(cx.opened_url().as_deref(), Some(FULL_DISK_ACCESS_URL));
}

fn scroll_settings_to_bottom(settings: &mut VisualTestContext) {
    settings.run_until_parked();
    settings.update(|window, cx| window.simulate_next_frame(cx));
    settings.simulate_event(ScrollEvent {
        position: point(px(10.), px(100.)),
        delta: ScrollDelta::Lines(point(0., -200.)),
        modifiers: Modifiers::none(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::Pointer,
    });
    settings.run_until_parked();
    settings.update(|window, cx| window.simulate_next_frame(cx));
}

#[gpui::test]
fn settings_scrollbar_follows_the_scroll_position_and_scrolls_the_settings(
    cx: &mut TestAppContext,
) {
    let state = StateDir::new();
    let (connect_host, _host) = MemoryHost::pair();
    open_main_window(cx, &state, false, connect_host);
    let handle = open_settings_window(cx);
    let mut settings = VisualTestContext::from_window(handle, cx);
    let none = Modifiers::none();
    let frame = |settings: &mut VisualTestContext| {
        settings.run_until_parked();
        settings.update(|window, cx| window.simulate_next_frame(cx));
    };
    let position =
        |settings: &mut VisualTestContext| settings.debug_bounds("option-as-meta").unwrap().top();
    frame(&mut settings);
    let top = position(&mut settings);
    let bar = settings.debug_bounds("settings-scrollbar").unwrap();
    let x = bar.center().x;

    scroll_settings_to_bottom(&mut settings);
    let bottom = position(&mut settings);
    assert!(bottom < top);

    let above_thumb = point(x, bar.top() + px(2.));
    settings.simulate_mouse_move(above_thumb, None, none);
    settings.simulate_click(above_thumb, none);
    frame(&mut settings);
    assert_eq!(position(&mut settings), (bottom + bar.size.height).min(top));

    settings.simulate_event(ScrollEvent {
        position: point(px(10.), px(100.)),
        delta: ScrollDelta::Lines(point(0., 200.)),
        modifiers: none,
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::Pointer,
    });
    frame(&mut settings);
    assert_eq!(position(&mut settings), top);

    let on_thumb = point(x, bar.top() + px(2.));
    settings.simulate_mouse_move(point(x, bar.center().y), None, none);
    settings.simulate_mouse_move(on_thumb, None, none);
    settings.simulate_mouse_down(on_thumb, MouseButton::Left, none);
    settings.simulate_mouse_move(
        point(px(10.), bar.bottom() + px(50.)),
        MouseButton::Left,
        none,
    );
    frame(&mut settings);
    assert_eq!(position(&mut settings), bottom);
    settings.simulate_mouse_move(point(x, bar.top() - px(50.)), MouseButton::Left, none);
    frame(&mut settings);
    assert_eq!(position(&mut settings), top);
    settings.simulate_mouse_up(point(x, bar.top() - px(50.)), MouseButton::Left, none);
    settings.simulate_mouse_move(point(x, bar.bottom()), None, none);
    frame(&mut settings);
    assert_eq!(position(&mut settings), top);
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn font_list_scrollbar_scrolls_the_font_list(cx: &mut TestAppContext) {
    const FAMILIES: [&str; 12] = [
        "Helvetica",
        "Times",
        "Arial",
        "Georgia",
        "Verdana",
        "Menlo",
        "Monaco",
        "Courier",
        "Courier New",
        "Andale Mono",
        "Futura",
        "Optima",
    ];
    let mut cx = TestAppContext::build_with_text_system(
        cx.dispatcher.clone(),
        cx.test_function_name(),
        settings::tests::mac_text_system(),
    );
    let state = StateDir::new();
    let (connect_host, _host) = MemoryHost::pair();
    open_main_window(&mut cx, &state, false, connect_host);
    cx.update(|cx| {
        cx.set_global(AppPlatform(Rc::new(RecordingPlatform(
            RefCell::default(),
            Arc::default(),
            FAMILIES.map(str::to_owned).to_vec(),
        ))))
    });
    let handle = open_settings_window(&mut cx);
    let mut settings = VisualTestContext::from_window(handle, &cx);
    let none = Modifiers::none();
    let frame = |settings: &mut VisualTestContext| {
        settings.run_until_parked();
        settings.update(|window, cx| window.simulate_next_frame(cx));
    };
    frame(&mut settings);
    let bar = settings.debug_bounds("font-list-scrollbar").unwrap();
    let first = settings.debug_bounds("font-family-Helvetica").unwrap();
    assert!(first.right() <= bar.left());
    assert!(settings.debug_bounds("font-family-Optima").is_none());

    let on_thumb = point(bar.center().x, bar.top() + px(2.));
    settings.simulate_mouse_move(on_thumb, None, none);
    settings.simulate_mouse_down(on_thumb, MouseButton::Left, none);
    settings.simulate_mouse_move(
        point(on_thumb.x, bar.bottom() + px(50.)),
        MouseButton::Left,
        none,
    );
    frame(&mut settings);
    settings.simulate_mouse_up(
        point(on_thumb.x, bar.bottom() + px(50.)),
        MouseButton::Left,
        none,
    );
    assert!(settings.debug_bounds("font-family-Helvetica").is_none());
    let last = settings.debug_bounds("font-family-Optima").unwrap();
    assert_eq!(last.bottom(), bar.bottom());
}

#[cfg(target_os = "macos")]
fn click_full_disk_access_settings(view: &mut VisualTestContext) {
    view.run_until_parked();
    view.update(|window, cx| window.simulate_next_frame(cx));
    assert!(view.debug_bounds("trash-full-disk-access-denied").is_some());
    let point = view
        .debug_bounds("open-full-disk-access-settings")
        .expect("the permission notice should offer to open System Settings")
        .center();
    view.simulate_mouse_move(point, None, Modifiers::none());
    view.simulate_click(point, Modifiers::none());
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn trash_is_emptied_only_without_trash_settings_open_and_five_minutes_after_a_change(
    cx: &mut TestAppContext,
) {
    use crate::{preferences, trash_cleanup::TrashCleanup};
    use fief_external::trash::TrashReport;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let state = StateDir::new();
    let (connect_host, _host) = MemoryHost::pair();
    let main = open_main_window(cx, &state, false, connect_host);
    let deleting = Arc::new(AtomicUsize::new(0));
    let reading = Arc::new(AtomicUsize::new(0));
    cx.update(|cx| {
        crate::developer_caches::initialize(
            main,
            fief_external::developer_caches::CacheTools::new(state.0.clone(), Vec::new()),
            cx,
        );
        let (deleting, reading) = (deleting.clone(), reading.clone());
        cx.set_global(TrashCleanup::new(
            Arc::new(move |_, check, _| {
                let scans = if check.is_some() { &deleting } else { &reading };
                scans.fetch_add(1, Ordering::Relaxed);
                TrashReport::default()
            }),
            cx.background_executor().now(),
        ));
    });
    let main: AnyWindowHandle = main.into();
    let deleted = || deleting.load(Ordering::Relaxed);
    let close = |cx: &mut TestAppContext, window: AnyWindowHandle| {
        VisualTestContext::from_window(window, cx).update(|window, _| window.remove_window());
        cx.run_until_parked();
    };
    let advance = |cx: &mut TestAppContext, seconds| {
        cx.background_executor
            .advance_clock(Duration::from_secs(seconds));
        cx.run_until_parked();
    };

    let settings = open_settings_window(cx);
    cx.update(|cx| {
        preferences::save_change(|settings| settings.trash.automatic = true, cx).unwrap();
    });
    cx.run_until_parked();
    assert_eq!((deleted(), reading.load(Ordering::Relaxed)), (0, 1));

    cx.dispatch_action(main, crate::actions::ReviewCaches);
    cx.run_until_parked();
    let cache = cx
        .windows()
        .into_iter()
        .find(|window| *window != main && *window != settings)
        .unwrap();
    close(cx, settings);
    close(cx, cache);
    advance(cx, 4 * 60);
    assert_eq!(deleted(), 0);
    advance(cx, 60);
    assert_eq!(deleted(), 1);

    let settings = open_settings_window(cx);
    advance(cx, 2 * 60 * 60);
    assert_eq!(deleted(), 1);
    close(cx, settings);
    assert_eq!(deleted(), 2);

    let settings = open_settings_window(cx);
    let mut view = VisualTestContext::from_window(settings, cx);
    scroll_settings_to_bottom(&mut view);
    let weeks = view.debug_bounds("trash-period-Weeks").unwrap().center();
    view.simulate_mouse_move(weeks, None, Modifiers::none());
    view.simulate_click(weeks, Modifiers::none());
    cx.run_until_parked();
    assert_eq!(
        cx.update(|cx| cx.global::<SettingsGlobal>().0.trash.period.unit),
        fief_model::cleanup_period::PeriodUnit::Weeks
    );
    close(cx, settings);
    advance(cx, 4 * 60);
    assert_eq!(deleted(), 2);
    advance(cx, 60);
    assert_eq!(deleted(), 3);
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn trash_is_not_emptied_in_the_first_five_minutes_after_launch(cx: &mut TestAppContext) {
    use crate::trash_cleanup::{self, TrashCleanup};
    use fief_external::trash::TrashReport;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let state = StateDir::new();
    let (connect_host, _host) = MemoryHost::pair();
    open_main_window(cx, &state, false, connect_host);
    let deleting = Arc::new(AtomicUsize::new(0));
    cx.update(|cx| {
        cx.global_mut::<SettingsGlobal>().0.trash.automatic = true;
        let deleting = deleting.clone();
        cx.set_global(TrashCleanup::new(
            Arc::new(move |_, check, _| {
                if check.is_some() {
                    deleting.fetch_add(1, Ordering::Relaxed);
                }
                TrashReport::default()
            }),
            cx.background_executor().now(),
        ));
        trash_cleanup::check_now(cx);
    });
    cx.run_until_parked();
    cx.background_executor
        .advance_clock(Duration::from_secs(4 * 60));
    cx.run_until_parked();
    assert_eq!(deleting.load(Ordering::Relaxed), 0);
    cx.background_executor
        .advance_clock(Duration::from_secs(60));
    cx.run_until_parked();
    assert_eq!(deleting.load(Ordering::Relaxed), 1);
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn enabling_automatic_trash_empty_opens_full_disk_access_only_for_that_check(
    cx: &mut TestAppContext,
) {
    use crate::{
        preferences,
        trash_cleanup::{self, TrashCleanup},
    };
    use fief_external::trash::TrashReport;
    use std::{
        num::NonZeroU32,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    let state = StateDir::new();
    let (connect_host, _host) = MemoryHost::pair();
    let scans = Arc::new(AtomicUsize::new(0));
    let full_disk_access_denied = Arc::new(AtomicBool::new(true));
    let main = open_main_window(cx, &state, false, connect_host).into();
    cx.update(|cx| {
        let scans = scans.clone();
        let full_disk_access_denied = full_disk_access_denied.clone();
        cx.set_global(TrashCleanup::new(
            Arc::new(move |_, _, _| {
                scans.fetch_add(1, Ordering::Relaxed);
                let full_disk_access_denied = full_disk_access_denied.load(Ordering::Relaxed);
                TrashReport {
                    full_disk_access_denied,
                    scan_error: (!full_disk_access_denied).then(|| "Permission denied".into()),
                    ..TrashReport::default()
                }
            }),
            cx.background_executor().now(),
        ));
    });
    let handle = open_settings_window(cx);
    let mut view = VisualTestContext::from_window(handle, cx);
    scroll_settings_to_bottom(&mut view);
    assert_eq!(scans.load(Ordering::Relaxed), 0);
    assert_eq!(cx.opened_url(), None);

    let point = view.debug_bounds("automatic-trash-empty").unwrap().center();
    view.simulate_mouse_move(point, None, Modifiers::none());
    view.simulate_click(point, Modifiers::none());
    cx.run_until_parked();
    assert_eq!(scans.load(Ordering::Relaxed), 1);
    assert_eq!(cx.opened_url().as_deref(), Some(FULL_DISK_ACCESS_URL));

    cx.update(|cx| cx.open_url("about:blank"));
    view.update(|window, _| window.remove_window());
    cx.run_until_parked();
    assert_eq!(cx.windows(), vec![main]);
    assert_eq!(scans.load(Ordering::Relaxed), 2);
    cx.update(settings::open);
    cx.run_until_parked();
    assert_eq!(scans.load(Ordering::Relaxed), 3);
    assert_eq!(cx.opened_url().as_deref(), Some("about:blank"));

    cx.background_executor
        .advance_clock(Duration::from_secs(3_600));
    cx.run_until_parked();
    assert_eq!(scans.load(Ordering::Relaxed), 4);
    assert_eq!(cx.opened_url().as_deref(), Some("about:blank"));

    let restart_automatic = |cx: &mut App| {
        preferences::save_change(|settings| settings.trash.automatic = false, cx).unwrap();
        preferences::save_change(|settings| settings.trash.automatic = true, cx).unwrap();
    };
    cx.update(restart_automatic);
    while cx.dispatcher.tick(true) {}
    assert_eq!(scans.load(Ordering::Relaxed), 5);
    assert_eq!(cx.opened_url().as_deref(), Some("about:blank"));

    cx.update(|cx| {
        preferences::save_change(|settings| settings.trash.period.count = NonZeroU32::MIN, cx)
            .unwrap();
    });
    cx.run_until_parked();
    assert_eq!(scans.load(Ordering::Relaxed), 5);
    assert_eq!(cx.opened_url().as_deref(), Some(FULL_DISK_ACCESS_URL));

    cx.update(|cx| cx.open_url("about:blank"));
    full_disk_access_denied.store(false, Ordering::Relaxed);
    cx.update(restart_automatic);
    cx.run_until_parked();
    assert_eq!(scans.load(Ordering::Relaxed), 6);
    assert_eq!(cx.opened_url().as_deref(), Some("about:blank"));
    assert_eq!(
        cx.update(|cx| trash_cleanup::failure_message(cx))
            .as_deref(),
        Some("Could not check the Trash. Permission denied")
    );

    full_disk_access_denied.store(true, Ordering::Relaxed);
    cx.background_executor
        .advance_clock(Duration::from_secs(3_600));
    cx.run_until_parked();
    assert_eq!(scans.load(Ordering::Relaxed), 7);
    assert_eq!(cx.opened_url().as_deref(), Some("about:blank"));
}

#[gpui::test]
fn review_caches_notification_response_opens_the_cache_window(cx: &mut TestAppContext) {
    let state = StateDir::new();
    let (connect_host, _host) = MemoryHost::pair();
    let (send, receive) = async_channel::unbounded();
    let main = open_main_window_with_responses(cx, &state, false, connect_host, receive);
    cx.update(|cx| {
        crate::developer_caches::initialize(
            main,
            fief_external::developer_caches::CacheTools::new(state.0.clone(), Vec::new()),
            cx,
        );
    });
    let main = main.into();
    send.try_send(NotificationResponse::ReviewCaches).unwrap();
    cx.run_until_parked();
    let mut cache = cache_window(cx, main);
    assert!(cache.debug_bounds("automatic-cache-cleanup").is_some());
    send.try_send(NotificationResponse::ReviewCaches).unwrap();
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 2);
}

#[cfg(target_os = "macos")]
fn fief_trash_fixture(state: &StateDir) -> (PathBuf, fief_external::fief_trash::TrashStores) {
    use fief_external::fief_trash::{Filesystem, TrashStores};

    let mount = state.0.canonicalize().unwrap();
    let home = mount.join("account");
    fs::create_dir(&home).unwrap();
    let stores = TrashStores::with_filesystem(home.clone(), &home.join("state"), move |path| {
        assert!(path.starts_with(&mount));
        fs::symlink_metadata(path)?;
        Ok(Filesystem {
            mount: mount.clone(),
            device: 1,
            available: 100_000_000_000,
        })
    });
    (home, stores)
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn fief_trash_refresh_caches_failed_size_walks(cx: &mut TestAppContext) {
    use std::{os::unix::fs::PermissionsExt, time::SystemTime};

    let fixture = StateDir::new();
    let (home, stores) = fief_trash_fixture(&fixture);
    let path = home.join("unreadable");
    fs::create_dir(&path).unwrap();
    fs::write(path.join("child"), [b'x'; 16384]).unwrap();
    let entry = stores.put(&path, &home, SystemTime::now()).unwrap();
    let item = entry.store().root().join(entry.id()).join("item");
    let set_mode = |mode| fs::set_permissions(&item, fs::Permissions::from_mode(mode)).unwrap();
    let mut gui = Gui::with_tabs(cx, &[session("fief-trash-cache-size")]);
    let main = cx.windows()[0];

    set_mode(0o000);
    let unreadable = entry.allocated_size().is_err();
    cx.update(|cx| {
        crate::fief_trash::initialize(main.downcast::<Root>().unwrap(), stores.clone(), cx)
    });
    gui.refresh();
    let read_label = |cx: &mut TestAppContext| {
        cx.update(|cx| crate::fief_trash::status(cx).unwrap().label.clone())
    };
    let first_label = read_label(cx);
    set_mode(0o700);
    assert!(unreadable);
    assert!(entry.allocated_size().unwrap() > 0);
    assert!(first_label.ends_with('+'), "{first_label}");

    gui.advance_clock(Duration::from_secs(60));
    assert_eq!(read_label(cx), first_label);

    let root = entry.store().root();
    fs::set_permissions(root, fs::Permissions::from_mode(0o000)).unwrap();
    gui.advance_clock(Duration::from_secs(60));
    let unavailable = cx.update(|cx| crate::fief_trash::status(cx).is_none());
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(unavailable);
    gui.advance_clock(Duration::from_secs(60));
    assert_eq!(read_label(cx), first_label);
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn fief_trash_refresh_reuses_listed_entries_and_discards_removed_ids(cx: &mut TestAppContext) {
    use std::time::SystemTime;

    let fixture = StateDir::new();
    let (home, stores) = fief_trash_fixture(&fixture);
    let path = home.join("first");
    fs::write(&path, "first").unwrap();
    let entry = stores.put(&path, &home, SystemTime::now()).unwrap();
    let directory = entry.store().root().join(entry.id());
    let mut gui = Gui::with_tabs(cx, &[session("fief-trash-cache-entry")]);
    let main = cx.windows()[0];
    cx.update(|cx| {
        crate::fief_trash::initialize(main.downcast::<Root>().unwrap(), stores.clone(), cx)
    });
    gui.refresh();

    let read_tooltip = |cx: &mut TestAppContext| {
        cx.update(|cx| crate::fief_trash::status(cx).unwrap().tooltip.clone())
    };
    let original = read_tooltip(cx);
    let metadata = directory.join("meta.json");
    let saved = fs::read(&metadata).unwrap();
    fs::write(&metadata, "invalid JSON").unwrap();
    gui.advance_clock(Duration::from_secs(60));
    assert_eq!(read_tooltip(cx), original);
    fs::write(&metadata, saved).unwrap();
    fs::rename(directory.join("item"), directory.join("unlisted")).unwrap();
    gui.advance_clock(Duration::from_secs(60));
    assert!(cx.update(|cx| crate::fief_trash::status(cx).is_none()));
    fs::rename(directory.join("unlisted"), directory.join("item")).unwrap();
    gui.advance_clock(Duration::from_secs(60));
    assert_eq!(read_tooltip(cx), original);

    let new_path = home.join("second");
    fs::write(&new_path, "second").unwrap();
    stores.put(&new_path, &home, SystemTime::now()).unwrap();
    gui.advance_clock(Duration::from_secs(60));
    assert!(read_tooltip(cx).contains("2 items"));
    stores.restore(&entry).unwrap();
    gui.advance_clock(Duration::from_secs(60));
    assert!(read_tooltip(cx).contains("1 item"));
    assert_eq!(fs::read_to_string(path).unwrap(), "first");
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn fief_trash_status_refreshes_and_its_window_restores_and_deletes(cx: &mut TestAppContext) {
    use std::time::SystemTime;

    let fixture = StateDir::new();
    let (home, stores) = fief_trash_fixture(&fixture);
    let active = session("fief-trash");
    let mut gui = Gui::with_tabs(cx, &[active]);
    let main = cx.windows()[0];
    cx.update(|cx| {
        crate::fief_trash::initialize(main.downcast::<Root>().unwrap(), stores.clone(), cx)
    });
    gui.refresh();
    assert!(gui.window.debug_bounds("status-fief-trash").is_none());

    let restore = home.join("restore.txt");
    let delete = home.join("delete.txt");
    let empty = home.join("empty.txt");
    let now = SystemTime::now();
    for (index, path) in [&restore, &delete, &empty].into_iter().enumerate() {
        fs::write(path, format!("item {index}")).unwrap();
        stores
            .put(path, &home, now + Duration::from_millis(index as u64))
            .unwrap();
    }
    gui.advance_clock(Duration::from_secs(60));
    assert!(gui.window.debug_bounds("status-fief-trash").is_some());
    gui.click("status-fief-trash");
    let mut trash = cache_window(cx, main);
    assert!(trash.debug_bounds("fief-trash-window").is_some());
    let frame = |window: &mut VisualTestContext| {
        window.run_until_parked();
        window.update(|window, cx| window.simulate_next_frame(cx));
        window.run_until_parked();
    };
    let click = |window: &mut VisualTestContext, selector| {
        let position = window.debug_bounds(selector).unwrap().center();
        window.simulate_mouse_move(position, None, Modifiers::none());
        window.simulate_click(position, Modifiers::none());
        frame(window);
    };

    click(&mut trash, "fief-trash-select-0");
    click(&mut trash, "fief-trash-restore");
    assert_eq!(fs::read_to_string(&restore).unwrap(), "item 0");
    assert_eq!(stores.list().unwrap().entries.len(), 2);

    click(&mut trash, "fief-trash-select-0");
    click(&mut trash, "fief-trash-delete");
    assert_eq!(trash.pending_prompt().unwrap().0, "Delete 1 selected item?");
    trash.simulate_prompt_answer("Cancel");
    frame(&mut trash);
    assert_eq!(stores.list().unwrap().entries.len(), 2);
    click(&mut trash, "fief-trash-delete");
    trash.simulate_prompt_answer("Delete");
    frame(&mut trash);
    let list = stores.list().unwrap();
    assert_eq!(list.entries.len(), 1);
    assert_eq!(list.entries[0].original(), empty);
    assert!(!delete.exists());

    click(&mut trash, "fief-trash-empty");
    assert_eq!(trash.pending_prompt().unwrap().0, "Empty Fief Trash?");
    trash.simulate_prompt_answer("Delete");
    frame(&mut trash);
    assert!(stores.list().unwrap().entries.is_empty());
    gui.refresh();
    assert!(gui.window.debug_bounds("status-fief-trash").is_none());
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn fief_trash_menu_opens_the_window_and_its_open_window_holds_cleanup(cx: &mut TestAppContext) {
    use crate::actions::OpenFiefTrash;
    use std::time::SystemTime;

    let fixture = StateDir::new();
    let (home, stores) = fief_trash_fixture(&fixture);
    let aged = home.join("aged");
    fs::write(&aged, "eight days old").unwrap();
    stores
        .put(
            &aged,
            &home,
            SystemTime::now() - Duration::from_secs(8 * 86400),
        )
        .unwrap();
    let mut gui = Gui::with_tabs(cx, &[session("fief-trash-menu")]);
    let main = cx.windows()[0];
    cx.update(|cx| {
        crate::fief_trash::initialize(main.downcast::<Root>().unwrap(), stores.clone(), cx)
    });
    gui.advance_clock(Duration::from_secs(240));
    assert_eq!(stores.list().unwrap().entries.len(), 1);
    cx.dispatch_action(main, OpenFiefTrash);
    cx.run_until_parked();
    let mut trash = cache_window(cx, main);
    assert!(trash.debug_bounds("fief-trash-window").is_some());
    let window = cx
        .windows()
        .into_iter()
        .find(|window| *window != main)
        .unwrap();
    gui.advance_clock(Duration::from_secs(60));
    assert_eq!(stores.list().unwrap().entries.len(), 1);
    cx.dispatch_action(window, CloseWindow);
    cx.run_until_parked();
    gui.advance_clock(Duration::from_secs(60));
    assert!(stores.list().unwrap().entries.is_empty());
}
