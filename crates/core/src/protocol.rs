use crate::theme::Appearance;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    hash::{DefaultHasher, Hasher},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

pub const PROTOCOL_VERSION: u32 = 30;
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_LINK_BYTES: usize = 4096;
pub const MAX_SCROLLBACK_LINES: u32 = 100_000;
const MESSAGE_CONTINUES: u32 = 1 << 31;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
#[repr(u32)]
pub enum RefreshRate {
    #[default]
    Hz60 = 60,
    Hz30 = 30,
    Hz15 = 15,
    Hz10 = 10,
    Hz5 = 5,
}

impl RefreshRate {
    pub const ALL: [Self; 5] = [Self::Hz60, Self::Hz30, Self::Hz15, Self::Hz10, Self::Hz5];

    pub const fn interval(self) -> Duration {
        Duration::from_nanos(1_000_000_000_u64.div_ceil(self as u64))
    }
}

impl From<RefreshRate> for u32 {
    fn from(rate: RefreshRate) -> Self {
        rate as Self
    }
}

impl TryFrom<u32> for RefreshRate {
    type Error = &'static str;

    fn try_from(hz: u32) -> Result<Self, Self::Error> {
        Self::ALL
            .into_iter()
            .find(|&rate| u32::from(rate) == hz)
            .ok_or("unsupported refresh rate")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefreshRates {
    pub max: RefreshRate,
    pub focused_output: RefreshRate,
    pub other_output: RefreshRate,
}

impl RefreshRates {
    pub const DEFAULT_FOCUSED_OUTPUT: RefreshRate = RefreshRate::Hz10;
    pub const DEFAULT_OTHER_OUTPUT: RefreshRate = RefreshRate::Hz5;
}

impl Default for RefreshRates {
    fn default() -> Self {
        Self {
            max: RefreshRate::default(),
            focused_output: Self::DEFAULT_FOCUSED_OUTPUT,
            other_output: Self::DEFAULT_OTHER_OUTPUT,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SessionId(pub String);

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GridSize {
    pub cols: u16,
    pub rows: u16,
    pub cell_width: u16,
    pub cell_height: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScrollRequest {
    Lines(i32),
    PageUp,
    PageDown,
    Top,
    Bottom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SelectionKind {
    Simple,
    Word,
    Line,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CellSide {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewPoint {
    pub row: u16,
    pub col: u16,
    pub side: CellSide,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SelectAction {
    Start { kind: SelectionKind, at: ViewPoint },
    Extend { to: ViewPoint },
    Clear,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FindStep {
    Refine,
    Older,
    Newer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectionSpan {
    pub start: (u16, u16),
    pub end: (u16, u16),
}

impl SelectionSpan {
    pub fn contains(&self, row: u16, col: u16) -> bool {
        (self.start..=self.end).contains(&(row, col))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ClientMessage {
    Hello {
        version: u32,
    },
    Create {
        session: SessionId,
        cwd: PathBuf,
        size: GridSize,
        scrollback_lines: u32,
        resume: Option<Resume>,
    },
    Attach {
        session: SessionId,
        size: GridSize,
        request: u64,
    },
    Detach {
        session: SessionId,
    },
    PauseFrames {
        session: SessionId,
        request: u64,
    },
    Input {
        session: SessionId,
        bytes: Vec<u8>,
    },
    Focus {
        session: SessionId,
        focused: bool,
    },
    Resize {
        session: SessionId,
        size: GridSize,
    },
    Scroll {
        session: SessionId,
        scroll: ScrollRequest,
    },
    Select {
        session: SessionId,
        action: SelectAction,
    },
    CopySelection {
        session: SessionId,
        allow_program_input: bool,
    },
    MarkSeen {
        session: SessionId,
    },
    Close {
        sessions: Vec<SessionId>,
    },
    Kill {
        session: SessionId,
    },
    ForwardImagePaste {
        session: SessionId,
    },
    ClearAboveCursor {
        session: SessionId,
    },
    Find {
        session: SessionId,
        query: String,
        step: FindStep,
    },
    CheckQuit,
    Shutdown {
        only_if_empty: bool,
    },
    SetAppearance(Appearance),
    SetRefreshRates(RefreshRates),
    SetFocusedSession(Option<SessionId>),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum HostMessage {
    Hello {
        version: u32,
    },
    Sessions(Vec<SessionInfo>),
    SessionChanged(Box<SessionInfo>),
    SessionRemoved(SessionId),
    CloseRefused {
        sessions: Vec<SessionId>,
        running: Vec<RunningProgram>,
    },
    Created {
        session: SessionId,
        result: Result<(), String>,
    },
    Frame(Frame),
    FramesAttached {
        session: SessionId,
        request: u64,
    },
    FramesPaused {
        session: SessionId,
        request: u64,
    },
    ClipboardPart {
        session: SessionId,
        text: String,
        last: bool,
    },
    Error {
        session: Option<SessionId>,
        message: String,
    },
    FindResult {
        session: SessionId,
        found: bool,
    },
    Bell {
        session: SessionId,
    },
    Identity {
        executable: u64,
    },
    QuitPrograms(Vec<QuitProgram>),
    ShutdownRefused,
    FinalSessionInfo(Box<SessionInfo>),
    ShutdownComplete,
    ShuttingDown,
    ShutdownIncomplete(Vec<QuitProgram>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuitProgram {
    pub program: String,
    pub cwd: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningProgram {
    pub session: SessionId,
    pub program: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: SessionId,
    pub cwd: Option<PathBuf>,
    pub git: Option<GitInfo>,
    pub agent_place: Option<AgentPlace>,
    pub agent: Option<AgentStatus>,
    pub agent_program: Option<AgentProgram>,
    pub agent_session_id: Option<String>,
    pub pid: u32,
    pub created_unix_ms: u64,
    pub title: Option<String>,
    pub process: Option<String>,
    pub shell: String,
    pub status: Option<ProgramStatus>,
    pub working: bool,
    pub exit: Option<ExitInfo>,
    pub resume: Option<Resume>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPlace {
    pub cwd: PathBuf,
    pub git: Option<GitInfo>,
    pub edited_git: Option<GitInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitInfo {
    pub root: PathBuf,
    pub repository: PathBuf,
    pub repo: String,
    pub worktree: Option<String>,
    pub head: GitHead,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentProgram {
    Claude,
    Codex,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentStatus {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub context_tokens: Option<u64>,
    pub context_window: Option<u64>,
    pub last_response_unix_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GitHead {
    Branch(String),
    Detached(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resume {
    pub line: String,
    pub submit: bool,
    pub cwd: PathBuf,
    #[serde(default)]
    pub program_name: Option<String>,
}

pub fn valid_resume_line(line: &str) -> bool {
    !line
        .chars()
        .any(|ch| ch.is_control() && ch != '\n' && ch != '\t')
}

pub fn valid_program_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 16 * 1024
        && !name.contains('/')
        && !name.chars().any(char::is_control)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExitInfo {
    Code(i32),
    Signal(i32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProgramState {
    Idle,
    Working,
    Done,
    Blocked,
    Error,
    Attention,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BlockKind {
    Permission,
    Question,
    Auth,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramStatus {
    pub state: ProgramState,
    pub kind: Option<BlockKind>,
    pub app: Option<String>,
    pub title: Option<String>,
    pub message: Option<String>,
    pub progress: Option<u8>,
    pub seen: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CursorShape {
    Block,
    Underline,
    Beam,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub row: u16,
    pub col: u16,
    pub visible_shape: Option<CursorShape>,
}

pub mod style_flags {
    pub const BOLD: u16 = 1 << 0;
    pub const ITALIC: u16 = 1 << 1;
    pub const DIM: u16 = 1 << 2;
    pub const UNDERLINE: u16 = 1 << 3;
    pub const DOUBLE_UNDERLINE: u16 = 1 << 4;
    pub const UNDERCURL: u16 = 1 << 5;
    pub const DOTTED_UNDERLINE: u16 = 1 << 6;
    pub const DASHED_UNDERLINE: u16 = 1 << 7;
    pub const STRIKEOUT: u16 = 1 << 8;
    pub const HIDDEN: u16 = 1 << 9;
    pub const WIDE: u16 = 1 << 10;
    pub const WIDE_SPACER: u16 = 1 << 11;
    pub const ANY_UNDERLINE: u16 =
        UNDERLINE | DOUBLE_UNDERLINE | UNDERCURL | DOTTED_UNDERLINE | DASHED_UNDERLINE;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Style {
    pub fg: u32,
    pub bg: Option<u32>,
    pub flags: u16,
    pub underline_color: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cell {
    pub ch: char,
    pub style: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hyperlink {
    pub start_col: u16,
    pub end_col: u16,
    pub uri: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameLine {
    pub row: u16,
    pub wrap: LineWrap,
    pub cells: Vec<Cell>,
    pub zerowidth: Vec<(u16, String)>,
    pub links: Vec<Hyperlink>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineWrap {
    #[default]
    None,
    AtLastCell,
    BeforeWideChar,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TerminalMode(u32);

impl TerminalMode {
    pub const ALT_SCREEN: Self = Self(1 << 0);
    pub const ALTERNATE_SCROLL: Self = Self(1 << 1);
    pub const APP_CURSOR: Self = Self(1 << 2);
    pub const BRACKETED_PASTE: Self = Self(1 << 3);
    pub const MOUSE_REPORT_CLICK: Self = Self(1 << 4);
    pub const MOUSE_DRAG: Self = Self(1 << 5);
    pub const MOUSE_MOTION: Self = Self(1 << 6);
    pub const SGR_MOUSE: Self = Self(1 << 7);
    pub const UTF8_MOUSE: Self = Self(1 << 8);
    pub const DISAMBIGUATE_ESC_CODES: Self = Self(1 << 9);
    pub const REPORT_EVENT_TYPES: Self = Self(1 << 10);
    pub const REPORT_ALTERNATE_KEYS: Self = Self(1 << 11);
    pub const REPORT_ALL_KEYS_AS_ESC: Self = Self(1 << 12);
    pub const REPORT_ASSOCIATED_TEXT: Self = Self(1 << 13);
    pub const KITTY_KEYBOARD_PROTOCOL: Self = Self(
        Self::DISAMBIGUATE_ESC_CODES.0
            | Self::REPORT_EVENT_TYPES.0
            | Self::REPORT_ALTERNATE_KEYS.0
            | Self::REPORT_ALL_KEYS_AS_ESC.0
            | Self::REPORT_ASSOCIATED_TEXT.0,
    );

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn contains(self, flags: Self) -> bool {
        self.0 & flags.0 == flags.0
    }

    pub const fn intersects(self, flags: Self) -> bool {
        self.0 & flags.0 != 0
    }
}

impl Default for TerminalMode {
    fn default() -> Self {
        Self::ALTERNATE_SCROLL
    }
}

impl std::ops::BitOr for TerminalMode {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    pub session: SessionId,
    pub cols: u16,
    pub rows: u16,
    pub display_offset: u32,
    pub history_size: u32,
    pub first_row_continues: bool,
    pub cwd_change_line: u32,
    pub cwd: Option<PathBuf>,
    pub cursor: Option<Cursor>,
    pub mode: TerminalMode,
    pub background: u32,
    pub foreground: u32,
    pub cursor_color: u32,
    pub selection: Option<SelectionSpan>,
    pub has_selection: bool,
    pub full: bool,
    pub more_parts: bool,
    pub styles: Vec<Style>,
    pub lines: Vec<FrameLine>,
}

pub fn write_message<W: Write, T: Serialize>(writer: &mut W, message: &T) -> io::Result<()> {
    write_records(writer, message, false)?;
    writer.flush()
}

pub fn write_frame<W: Write>(writer: &mut W, frame: Frame) -> io::Result<()> {
    write_frame_unflushed(writer, frame)?;
    writer.flush()
}

pub fn write_frame_unflushed<W: Write>(writer: &mut W, frame: Frame) -> io::Result<()> {
    write_records(writer, &HostMessage::Frame(frame), true)
}

struct WireBuffer<'a>(&'a mut Vec<u8>);

impl postcard::ser_flavors::Flavor for WireBuffer<'_> {
    type Output = ();

    fn try_push(&mut self, byte: u8) -> postcard::Result<()> {
        self.0.push(byte);
        Ok(())
    }

    fn try_extend(&mut self, bytes: &[u8]) -> postcard::Result<()> {
        self.0.extend_from_slice(bytes);
        Ok(())
    }

    fn finalize(self) -> postcard::Result<()> {
        Ok(())
    }
}

pub fn append_host_message(wire: &mut Vec<u8>, message: &HostMessage) -> io::Result<()> {
    let start = wire.len();
    let body_start = start + size_of::<u32>();
    wire.resize(body_start, 0);
    if let Err(error) = postcard::serialize_with_flavor(message, WireBuffer(wire)) {
        wire.truncate(start);
        return Err(io::Error::other(error));
    }
    let len = wire.len() - body_start;
    if len > MAX_MESSAGE_BYTES && !matches!(message, HostMessage::Frame(_)) {
        wire.truncate(start);
        return Err(message_too_large());
    }

    let records = len.div_ceil(MAX_MESSAGE_BYTES).max(1);
    wire.resize(wire.len() + (records - 1) * size_of::<u32>(), 0);
    for record in (0..records).rev() {
        let offset = record * MAX_MESSAGE_BYTES;
        let count = (len - offset).min(MAX_MESSAGE_BYTES);
        let src = body_start + offset;
        let dest = src + record * size_of::<u32>();
        if record != 0 {
            wire.copy_within(src..src + count, dest);
        }
        wire[dest - size_of::<u32>()..dest]
            .copy_from_slice(&record_header(count, record + 1 < records));
    }
    Ok(())
}

fn message_too_large() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "message too large")
}

fn record_header(len: usize, continues: bool) -> [u8; 4] {
    let flags = if continues { MESSAGE_CONTINUES } else { 0 };
    (len as u32 | flags).to_le_bytes()
}

pub fn write_client_message<W: Write>(writer: &mut W, message: &ClientMessage) -> io::Result<()> {
    write_records(
        writer,
        message,
        matches!(message, ClientMessage::Input { .. }),
    )?;
    writer.flush()
}

fn write_records(
    writer: &mut impl Write,
    message: &impl Serialize,
    allow_continuation: bool,
) -> io::Result<()> {
    let body = postcard::to_stdvec(message).map_err(io::Error::other)?;
    if !allow_continuation && body.len() > MAX_MESSAGE_BYTES {
        return Err(message_too_large());
    }
    if body.is_empty() {
        writer.write_all(&0u32.to_le_bytes())?;
    }
    let mut chunks = body.chunks(MAX_MESSAGE_BYTES).peekable();
    while let Some(chunk) = chunks.next() {
        writer.write_all(&record_header(chunk.len(), chunks.peek().is_some()))?;
        writer.write_all(chunk)?;
    }
    Ok(())
}

pub fn read_message<R: Read, T: DeserializeOwned>(reader: &mut R) -> io::Result<T> {
    let mut body = Vec::new();
    read_record(reader, &mut body, false)?;
    decode_message(&body)
}

pub fn read_host_message<R: Read>(reader: &mut R) -> io::Result<HostMessage> {
    read_fragmentable(reader, |message| matches!(message, HostMessage::Frame(_)))
}

pub fn read_client_message<R: Read>(reader: &mut R) -> io::Result<ClientMessage> {
    read_fragmentable(reader, |message| {
        matches!(message, ClientMessage::Input { .. })
    })
}

fn read_fragmentable<T: DeserializeOwned>(
    reader: &mut impl Read,
    can_fragment: impl FnOnce(&T) -> bool,
) -> io::Result<T> {
    let mut body = Vec::new();
    let fragmented = read_record(reader, &mut body, true)?;
    if fragmented {
        while read_record(reader, &mut body, true)? {}
    }
    let message = decode_message(&body)?;
    if fragmented && !can_fragment(&message) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "this message cannot span records",
        ));
    }
    Ok(message)
}

fn read_record(
    reader: &mut impl Read,
    body: &mut Vec<u8>,
    allow_continuation: bool,
) -> io::Result<bool> {
    let mut header = [0u8; 4];
    reader.read_exact(&mut header)?;
    let header = u32::from_le_bytes(header);
    let continues = allow_continuation && header & MESSAGE_CONTINUES != 0;
    let len = if continues {
        header & !MESSAGE_CONTINUES
    } else {
        header
    } as usize;
    if len > MAX_MESSAGE_BYTES || (continues && len != MAX_MESSAGE_BYTES) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid message record length",
        ));
    }
    let start = body.len();
    body.resize(start + len, 0);
    reader.read_exact(&mut body[start..])?;
    Ok(continues)
}

fn decode_message<T: DeserializeOwned>(body: &[u8]) -> io::Result<T> {
    postcard::from_bytes(body).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

pub fn state_dir(home: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    let dir = home.join("Library/Application Support/fief");
    #[cfg(not(target_os = "macos"))]
    let dir = home.join(".local/state/fief");
    dir
}

pub fn socket_path(state_dir: &Path) -> PathBuf {
    state_dir.join("host.sock")
}

pub fn executable_identity(path: &Path) -> io::Result<u64> {
    let mut hash = DefaultHasher::new();
    hash.write(&std::fs::read(path)?);
    Ok(hash.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_hello_messages_keep_the_version_13_wire_format() {
        let previous = [2, 0, 0, 0, 0, 13];
        assert_eq!(
            read_message::<_, ClientMessage>(&mut previous.as_slice()).unwrap(),
            ClientMessage::Hello { version: 13 }
        );
        assert_eq!(
            read_message::<_, HostMessage>(&mut previous.as_slice()).unwrap(),
            HostMessage::Hello { version: 13 }
        );
        let current = [2, 0, 0, 0, 0, PROTOCOL_VERSION as u8];
        let mut client = Vec::new();
        let mut host = Vec::new();
        write_message(
            &mut client,
            &ClientMessage::Hello {
                version: PROTOCOL_VERSION,
            },
        )
        .unwrap();
        write_message(
            &mut host,
            &HostMessage::Hello {
                version: PROTOCOL_VERSION,
            },
        )
        .unwrap();
        assert_eq!(client, current);
        assert_eq!(host, current);
    }

    #[test]
    fn client_refresh_rates_round_trip_and_unsupported_values_are_rejected() {
        for rate in RefreshRate::ALL {
            let message = ClientMessage::SetRefreshRates(RefreshRates {
                max: rate,
                ..RefreshRates::default()
            });
            let mut wire = Vec::new();
            write_client_message(&mut wire, &message).unwrap();
            assert_eq!(read_client_message(&mut wire.as_slice()).unwrap(), message);

            for offset in wire.len() - 3..wire.len() {
                let mut invalid = wire.clone();
                invalid[offset] = 24;
                assert_eq!(
                    read_client_message(&mut invalid.as_slice())
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::InvalidData,
                );
            }
        }
    }

    #[test]
    fn client_focused_session_round_trips() {
        for session in [None, Some(SessionId("shell".into()))] {
            let message = ClientMessage::SetFocusedSession(session);
            let mut wire = Vec::new();
            write_client_message(&mut wire, &message).unwrap();
            assert_eq!(read_client_message(&mut wire.as_slice()).unwrap(), message);
        }
    }

    #[test]
    fn create_round_trips_with_a_scrollback_limit() {
        let message = ClientMessage::Create {
            session: SessionId("shell".into()),
            cwd: "/tmp".into(),
            size: GridSize {
                cols: 80,
                rows: 24,
                cell_width: 8,
                cell_height: 16,
            },
            scrollback_lines: MAX_SCROLLBACK_LINES,
            resume: Some(Resume {
                cwd: "/tmp".into(),
                line: "pwd".into(),
                submit: false,
                program_name: Some("wrapper".into()),
            }),
        };
        let mut bytes = Vec::new();
        write_message(&mut bytes, &message).unwrap();
        let decoded: ClientMessage = read_message(&mut bytes.as_slice()).unwrap();
        assert_eq!(decoded, message);
    }

    #[test]
    fn messages_round_trip_through_frames() {
        let message = HostMessage::Frame(Frame {
            session: SessionId("a".into()),
            cols: 3,
            rows: 1,
            display_offset: 0,
            history_size: 0,
            cwd_change_line: 0,
            cwd: None,
            first_row_continues: true,
            cursor: Some(Cursor {
                row: 0,
                col: 2,
                visible_shape: Some(CursorShape::Beam),
            }),
            mode: TerminalMode::ALT_SCREEN
                | TerminalMode::ALTERNATE_SCROLL
                | TerminalMode::APP_CURSOR,
            background: 0x102030,
            foreground: 0,
            cursor_color: 0,
            selection: Some(SelectionSpan {
                start: (0, 1),
                end: (0, 2),
            }),
            has_selection: true,
            full: true,
            more_parts: false,
            styles: vec![Style {
                fg: 0xffffff,
                bg: None,
                flags: style_flags::WIDE,
                underline_color: None,
            }],
            lines: vec![FrameLine {
                row: 0,
                wrap: LineWrap::AtLastCell,
                cells: vec![
                    Cell {
                        ch: '한', style: 0
                    },
                    Cell { ch: ' ', style: 0 },
                    Cell { ch: 'x', style: 0 },
                ],
                zerowidth: vec![(2, "\u{301}".into())],
                links: vec![],
            }],
        });
        let mut bytes = Vec::new();
        write_message(&mut bytes, &message).unwrap();
        let decoded: HostMessage = read_message(&mut bytes.as_slice()).unwrap();
        assert_eq!(decoded, message);
    }

    #[test]
    fn clipboard_parts_round_trip_through_frames() {
        let session = SessionId("a".into());
        for (text, last) in [("한", false), ("글", true)] {
            let message = HostMessage::ClipboardPart {
                session: session.clone(),
                text: text.into(),
                last,
            };
            let mut bytes = Vec::new();
            write_message(&mut bytes, &message).unwrap();
            let decoded: HostMessage = read_message(&mut bytes.as_slice()).unwrap();
            assert_eq!(decoded, message);
        }
    }

    #[test]
    fn client_messages_round_trip_through_frames() {
        let session = SessionId("a".into());
        for message in [
            ClientMessage::Close {
                sessions: vec![session.clone(), SessionId("b".into())],
            },
            ClientMessage::ForwardImagePaste {
                session: session.clone(),
            },
            ClientMessage::Select {
                session: session.clone(),
                action: SelectAction::All,
            },
            ClientMessage::ClearAboveCursor {
                session: session.clone(),
            },
        ]
        .into_iter()
        .chain(
            [FindStep::Refine, FindStep::Older, FindStep::Newer].map(|step| ClientMessage::Find {
                session: session.clone(),
                query: "한글".into(),
                step,
            }),
        ) {
            let mut bytes = Vec::new();
            write_message(&mut bytes, &message).unwrap();
            let decoded: ClientMessage = read_message(&mut bytes.as_slice()).unwrap();
            assert_eq!(decoded, message);
        }
    }

    #[test]
    fn large_input_reaches_the_host_as_one_message() {
        let input = ClientMessage::Input {
            session: SessionId("paste".into()),
            bytes: vec![b'x'; MAX_MESSAGE_BYTES + 1],
        };
        let mut wire = Vec::new();
        write_client_message(&mut wire, &input).unwrap();
        write_client_message(&mut wire, &ClientMessage::CheckQuit).unwrap();

        let mut reader = wire.as_slice();
        assert_eq!(read_client_message(&mut reader).unwrap(), input);
        assert_eq!(
            read_client_message(&mut reader).unwrap(),
            ClientMessage::CheckQuit
        );
        assert!(reader.is_empty());
    }

    #[test]
    fn close_refusal_and_bell_round_trip_through_frames() {
        let idle = SessionId("idle".into());
        let busy = SessionId("busy".into());
        for message in [
            HostMessage::CloseRefused {
                sessions: vec![idle, busy.clone()],
                running: vec![RunningProgram {
                    session: busy.clone(),
                    program: "sleep".into(),
                }],
            },
            HostMessage::Bell { session: busy },
        ] {
            let mut bytes = Vec::new();
            write_message(&mut bytes, &message).unwrap();
            let decoded: HostMessage = read_message(&mut bytes.as_slice()).unwrap();
            assert_eq!(decoded, message);
        }
    }

    #[test]
    fn find_results_round_trip_through_frames() {
        for found in [true, false] {
            let message = HostMessage::FindResult {
                session: SessionId("a".into()),
                found,
            };
            let mut bytes = Vec::new();
            write_message(&mut bytes, &message).unwrap();
            let decoded: HostMessage = read_message(&mut bytes.as_slice()).unwrap();
            assert_eq!(decoded, message);
        }
    }
}
