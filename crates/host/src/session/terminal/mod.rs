mod line_index;
mod reports;
mod selection;
mod status;

use super::{Session, SessionEvent, SessionEventHandler};
use crate::{
    frame, lock, pty,
    theme::{TerminalPalette, to_rgb},
};
use alacritty_terminal::{
    event::{Event, EventListener, WindowSize},
    grid::{Dimensions, Scroll},
    index::Line,
    term::{Config, MIN_COLUMNS, MIN_SCREEN_LINES, Term, TermMode},
    vte::ansi::{Processor, Timeout},
};
use fief_core::{
    protocol::{Frame, GridSize, HostMessage, ScrollRequest, SessionId},
    theme::Appearance,
};
use fief_external::terminal::{self, Scanner, Sequence};
use line_index::{IndexedTerm, LineIndex};
use reports::StartedCommand;
use status::Statuses;
use std::{
    cell::Cell,
    collections::{HashSet, VecDeque},
    fs::File,
    mem,
    os::fd::OwnedFd,
    path::PathBuf,
    sync::{Arc, mpsc},
    time::{Duration, Instant, SystemTime},
};

const SYNC_BUFFER_LIMIT: usize = 0x20_0000 - 1;

/// Queues terminal events; `Term` calls this while its lock is held, so it must not touch the session.
struct Listener(mpsc::Sender<Event>);

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        let _ = self.0.send(event);
    }
}

struct TermSize(GridSize);

impl Dimensions for TermSize {
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }

    fn screen_lines(&self) -> usize {
        usize::from(self.0.rows)
    }

    fn columns(&self) -> usize {
        usize::from(self.0.cols)
    }
}

/// The terminal emulator is limited to at least two columns and one line.
pub(super) fn clamp(size: GridSize) -> GridSize {
    GridSize {
        cols: size.cols.max(MIN_COLUMNS as u16),
        rows: size.rows.max(MIN_SCREEN_LINES as u16),
        ..size
    }
}

/// Effects of feeding PTY output to the emulator.
#[derive(Default)]
pub(super) struct Output {
    pty: Vec<u8>,
    clipboard: Vec<String>,
    info_changed: bool,
    clear_command_metadata: bool,
    bell: bool,
    frame_changed: bool,
}

pub(super) struct Emulator {
    term: Term<Listener>,
    damage: frame::Damage,
    frame_changed: bool,
    line_index: LineIndex,
    scrollback_lines: u32,
    appearance: Appearance,
    parser: Processor<SyncRequest>,
    sync: Option<SynchronizedUpdate>,
    pending_output: Vec<u8>,
    pending_cwds: VecDeque<(usize, Option<PathBuf>)>,
    events: mpsc::Receiver<Event>,
    scanner: Scanner,
    sequences: Vec<(usize, Sequence)>,
    sync_ends: Vec<usize>,
    statuses: Statuses,
    shell_report_key: Option<String>,
    shell_exec_watch: Option<Arc<OwnedFd>>,
    shell_reference_at: Option<SystemTime>,
    pub(super) startup_shell: Option<super::metadata::StartupShell>,
    restored_line_and_name: Option<(String, String)>,
    running_command: Option<StartedCommand>,
    history_excluded_groups: HashSet<i32>,
    history_excluded_shell_exec: bool,
    size: GridSize,
    title: Option<String>,
    title_written_at: Option<SystemTime>,
}

#[derive(Default)]
struct SyncRequest(Cell<Option<SynchronizedUpdate>>);

impl Timeout for SyncRequest {
    fn set_timeout(&mut self, duration: Duration) {
        self.0.set(Some(SynchronizedUpdate {
            deadline: Instant::now() + duration,
            duration,
        }));
    }

    fn clear_timeout(&mut self) {
        self.0.set(None);
    }

    fn pending_timeout(&self) -> bool {
        false
    }
}

struct SynchronizedUpdate {
    deadline: Instant,
    duration: Duration,
}

impl Emulator {
    #[cfg(target_os = "macos")]
    pub(super) fn title_with_time(&self) -> Option<(String, SystemTime)> {
        self.title.clone().zip(self.title_written_at)
    }

    pub(super) fn new(size: GridSize, scrollback_lines: u32, appearance: Appearance) -> Emulator {
        let (sender, events) = mpsc::channel();
        let config = Config {
            scrolling_history: scrollback_lines as usize,
            kitty_keyboard: true,
            ..Default::default()
        };
        let mut damage = frame::Damage::default();
        damage.resize(size.rows);
        Emulator {
            damage,
            frame_changed: false,
            term: Term::new(config, &TermSize(size), Listener(sender)),
            line_index: LineIndex::new(size.rows),
            scrollback_lines,
            appearance,
            parser: Processor::new(),
            sync: None,
            pending_output: Vec::new(),
            pending_cwds: VecDeque::new(),
            events,
            scanner: Scanner::new(status::REPORT_PREFIX),
            sequences: Vec::new(),
            sync_ends: Vec::new(),
            statuses: Statuses::default(),
            shell_report_key: None,
            shell_exec_watch: None,
            shell_reference_at: None,
            startup_shell: None,
            restored_line_and_name: None,
            running_command: None,
            history_excluded_groups: HashSet::new(),
            history_excluded_shell_exec: false,
            size,
            title: None,
            title_written_at: None,
        }
    }

    pub(super) fn sync_deadline(&self) -> Option<Instant> {
        self.sync.as_ref().map(|update| update.deadline)
    }

    pub(super) fn stop_sync_if_due(&mut self, out: &mut Output, now: Instant) {
        if self.sync_deadline().is_some_and(|deadline| deadline <= now) {
            self.finish_sync();
            self.flush(out);
        }
    }

    fn finish_sync(&mut self) {
        self.sync = None;
        self.replay_pending_output(self.pending_output.len());
        self.parser.sync_timeout().0.take();
    }

    fn frames(&mut self, session: &SessionId, sent: &mut Option<frame::Sent>) -> Vec<Frame> {
        self.damage.collect(&mut self.term);
        frame::build(
            &self.term,
            session,
            sent,
            self.appearance.theme(),
            self.scrollback_lines,
            (
                self.line_index.change_in_grid(&self.term),
                self.line_index.cwd.as_ref(),
            ),
            &self.damage,
        )
    }

    fn set_link_cwd(&mut self, cwd: Option<PathBuf>) {
        if self.sync.is_none() {
            self.frame_changed |= self.line_index.set_cwd(&self.term, cwd);
            return;
        }
        let effective_cwd = match self.pending_cwds.back() {
            Some((_, cwd)) => cwd,
            None => &self.line_index.cwd,
        };
        if *effective_cwd != cwd {
            self.pending_cwds
                .push_back((self.pending_output.len(), cwd));
        }
    }

    fn advance_terminal(
        &mut self,
        bytes: &[u8],
        mut start: usize,
        end: usize,
        sync_ends: &mut &[usize],
    ) {
        let count = sync_ends.partition_point(|&candidate| candidate <= end);
        let (candidates, rest) = sync_ends.split_at(count);
        *sync_ends = rest;
        let mut candidates = candidates.iter().copied();
        while start < end {
            if self.sync.is_some() {
                if self.pending_output.len() + end - start < SYNC_BUFFER_LIMIT {
                    self.buffer_sync_output(&bytes[start..end]);
                    return;
                }
                self.finish_sync();
            }
            let Some(next) = candidates.next() else {
                self.apply_terminal_bytes(&bytes[start..end]);
                return;
            };
            self.apply_terminal_bytes(&bytes[start..next]);
            self.sync = self.parser.sync_timeout().0.take();
            start = next;
        }
    }

    fn buffer_sync_output(&mut self, bytes: &[u8]) {
        self.pending_output.extend_from_slice(bytes);
        let update = self.sync.as_mut().unwrap();
        match terminal::buffered_sync_update(&self.pending_output, bytes.len()) {
            terminal::SyncUpdate::Pending => {}
            terminal::SyncUpdate::Extended => update.deadline = Instant::now() + update.duration,
            terminal::SyncUpdate::Finished => self.finish_sync(),
            terminal::SyncUpdate::RestartedAt(offset) => {
                update.deadline = Instant::now() + update.duration;
                self.replay_pending_output(offset);
                if let Some(update) = self.parser.sync_timeout().0.take() {
                    self.sync = Some(update);
                }
            }
        }
    }

    fn replay_pending_output(&mut self, len: usize) {
        if len == 0 && self.pending_cwds.is_empty() {
            return;
        }
        let mut pending = mem::take(&mut self.pending_output);
        let mut start = 0;
        while self
            .pending_cwds
            .front()
            .is_some_and(|(end, _)| *end <= len)
        {
            let (end, cwd) = self.pending_cwds.pop_front().unwrap();
            self.apply_terminal_bytes(&pending[start..end]);
            self.frame_changed |= self.line_index.set_cwd(&self.term, cwd);
            start = end;
        }
        self.apply_terminal_bytes(&pending[start..len]);
        pending.drain(..len);
        self.pending_output = pending;
        for (end, _) in &mut self.pending_cwds {
            *end -= len;
        }
    }

    fn apply_terminal_bytes(&mut self, bytes: &[u8]) {
        self.parser.advance(
            &mut IndexedTerm {
                term: &mut self.term,
                index: &mut self.line_index,
                damage: &mut self.damage,
                frame_changed: &mut self.frame_changed,
                input_line: None,
            },
            bytes,
        );
    }

    fn flush(&mut self, out: &mut Output) {
        out.frame_changed |= mem::take(&mut self.frame_changed);
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Bell => {
                    out.bell = true;
                    out.info_changed |= self.statuses.record_bell();
                }
                Event::PtyWrite(text) => out.pty.extend_from_slice(text.as_bytes()),
                Event::ColorRequest(index, format) => {
                    let color = to_rgb(self.appearance.theme().color_at(self.term.colors(), index));
                    out.pty.extend_from_slice(format(color).as_bytes());
                }
                Event::TextAreaSizeRequest(format) => {
                    let size = WindowSize {
                        num_lines: self.size.rows,
                        num_cols: self.size.cols,
                        cell_width: self.size.cell_width,
                        cell_height: self.size.cell_height,
                    };
                    out.pty.extend_from_slice(format(size).as_bytes());
                }
                Event::Title(title) => {
                    self.title_written_at = Some(SystemTime::now());
                    if self.title.as_ref() != Some(&title) {
                        self.title = Some(title);
                        out.info_changed = true;
                    }
                }
                Event::ResetTitle => {
                    self.title_written_at = None;
                    out.info_changed |= self.title.take().is_some();
                }
                Event::ClipboardStore(_, text) => out.clipboard.push(text),
                _ => {}
            }
        }
    }

    fn resize(&mut self, size: GridSize) {
        if (size.cols, size.rows) != (self.size.cols, self.size.rows) {
            self.damage.resize(size.rows);
        }
        self.line_index.resize(
            &mut self.term,
            TermSize(size),
            self.scrollback_lines as usize,
        );
        self.size = size;
    }

    fn clear_above_cursor(&mut self) -> bool {
        if self.term.mode().contains(TermMode::ALT_SCREEN) {
            return false;
        }
        let grid = self.term.grid_mut();
        let cursor_line = grid.cursor.point.line;
        if cursor_line != Line(0) {
            let screen = Line(0)..Line(grid.screen_lines() as i32);
            grid.scroll_up(&screen, cursor_line.0 as usize);
            grid.cursor.point.line = Line(0);
            self.line_index.scroll(cursor_line.0 as usize);
        }
        grid.clear_history();
        self.term.selection = None;
        self.damage.invalidate_all();
        true
    }

    fn scroll_display(&mut self, scroll: Scroll) -> bool {
        let offset = self.term.grid().display_offset();
        self.term.scroll_display(scroll);
        let changed = self.term.grid().display_offset() != offset;
        if changed {
            self.damage.invalidate_all();
        }
        changed
    }

    pub(super) fn scroll_to_bottom(&mut self) -> bool {
        self.term.grid().display_offset() != 0 && self.scroll_display(Scroll::Bottom)
    }

    fn set_appearance(&mut self, appearance: Appearance) -> bool {
        if self.appearance == appearance {
            return false;
        }
        self.appearance = appearance;
        self.damage.invalidate_all();
        true
    }

    pub(super) fn bracketed_paste_enabled(&self) -> bool {
        self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }
}

impl Session {
    pub(crate) fn focus(&self, focused: bool) {
        let emulator = lock(&self.emulator);
        if emulator.term.mode().contains(TermMode::FOCUS_IN_OUT) {
            self.write_pty(terminal::focus_report(focused));
        }
    }

    pub(crate) fn resize(&self, size: GridSize) {
        let size = clamp(size);
        {
            let mut emulator = lock(&self.emulator);
            if emulator.size == size {
                return;
            }
            emulator.resize(size);
            if let Some(master) = &*lock(&self.master) {
                let _ = pty::set_size(master, size);
            }
        }
        self.mark_dirty();
    }

    pub(crate) fn scroll(&self, request: ScrollRequest) {
        let scroll = match request {
            ScrollRequest::Lines(lines) => Scroll::Delta(lines),
            ScrollRequest::PageUp => Scroll::PageUp,
            ScrollRequest::PageDown => Scroll::PageDown,
            ScrollRequest::Top => Scroll::Top,
            ScrollRequest::Bottom => Scroll::Bottom,
        };
        let mut emulator = lock(&self.emulator);
        self.mark_interactive(emulator.scroll_display(scroll));
    }

    pub(crate) fn clear_above_cursor(&self) {
        let changed = lock(&self.emulator).clear_above_cursor();
        if changed {
            self.mark_dirty();
        }
    }

    pub(crate) fn set_appearance(&self, appearance: Appearance) {
        if lock(&self.emulator).set_appearance(appearance) {
            self.mark_dirty();
        }
    }

    pub(crate) fn frames(&self, sent: &mut Option<frame::Sent>) -> (Vec<Frame>, u64) {
        let mut emulator = lock(&self.emulator);
        (emulator.frames(&self.id, sent), self.interaction_revision())
    }

    pub(super) fn emulate(
        &self,
        events: &SessionEventHandler<'_>,
        master: &File,
        step: impl FnOnce(&mut Emulator, &mut Output),
    ) {
        let mut out = Output::default();
        let changed = {
            let mut emulator = lock(&self.emulator);
            step(&mut emulator, &mut out);
            if emulator.statuses.has_active_group()
                && let Some(foreground) = pty::foreground_group(master)
                && emulator.statuses.drop_active_of_ended(|group| {
                    group != foreground && (foreground == self.pid || !pty::process_exists(group))
                })
            {
                out.info_changed = true;
            }
            self.write_pty(mem::take(&mut out.pty));
            (out.info_changed || out.clear_command_metadata) && {
                let mut info = lock(&self.info);
                let status = emulator.statuses.aggregate();
                let title_changed = info.title != emulator.title;
                let status_changed = info.status != status;
                let mut changed = title_changed || status_changed;
                if title_changed {
                    info.title.clone_from(&emulator.title);
                }
                if status_changed {
                    info.status = status;
                }
                if out.clear_command_metadata {
                    lock(&self.conversation).take();
                    changed |= info.agent.take().is_some();
                    changed |= info.resume.take().is_some();
                    changed |= info.process.take().is_some();
                    changed |= info.agent_program.take().is_some();
                }
                changed
            }
        };
        let has_events = out.bell || !out.clipboard.is_empty();
        if out.frame_changed && !has_events {
            self.mark_dirty();
        } else if has_events {
            let subscribers = lock(&self.subscribers);
            if out.frame_changed {
                for outbox in subscribers.frames() {
                    outbox.mark_dirty(&self.id);
                }
            }
            for outbox in subscribers.events() {
                if out.bell {
                    outbox.send(HostMessage::Bell {
                        session: self.id.clone(),
                    });
                }
                for text in &out.clipboard {
                    outbox.send_clipboard(&self.id, text);
                }
            }
        }
        if changed {
            events(SessionEvent::Changed(self));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fief_core::protocol::SelectAction;

    pub(super) fn emulator() -> Emulator {
        Emulator::new(
            GridSize {
                cols: 20,
                rows: 5,
                cell_width: 8,
                cell_height: 16,
            },
            10_000,
            Appearance::Dark,
        )
    }

    pub(super) fn process(emulator: &mut Emulator, bytes: &[u8]) -> Output {
        let mut out = Output::default();
        emulator.process(bytes, || None, &mut out, |_| {});
        out
    }

    #[test]
    fn damage_frames_match_full_comparison_at_two_subscriber_speeds() {
        use fief_core::protocol::write_frame_unflushed;

        let id = SessionId("damage".into());
        let mut terminal = emulator();
        let mut sent = [None, None];
        let mut reference = [None, None];
        let mut full = frame::Damage::default();
        full.resize(terminal.size.rows);
        let mut reference_terminal = emulator();
        let to_wire = |frames: Vec<Frame>| {
            let mut wire = Vec::new();
            for frame in frames {
                write_frame_unflushed(&mut wire, frame).unwrap();
            }
            wire
        };
        let wide = format!("{}界", "a".repeat(19));
        let steps: &[&[u8]] = &[
            b"first\r\nsecond\r\nthird\r\nfourth\r\nfifth",
            b"\x1b[2;1HX",
            b"\x1b[1;3H",
            b"\x1b[?2004h",
            b"\x1b[4;1H",
            wide.as_bytes(),
            b"\x1b[5;1HQ",
            b"\x1b[5;3H\r\nscroll",
            b"\x1b[1;3H",
            "e\u{301}".as_bytes(),
            b"\x1b[31;44m\x1b]8;;https://example.com\x07link\x1b]8;;\x07\x1b[0m",
            b"\x1b]7;file:///new/cwd\x07",
            b"\x1b]4;1;#123456\x07",
            b"\x1b[2J",
            b"\x1b[?1049h\x1b[Halt",
            b"\x1b[?1049l\x1b[?2004l",
        ];
        for step in 0..=steps.len() {
            for emulator in [&mut terminal, &mut reference_terminal] {
                match step {
                    7 => assert!(emulator.select(SelectAction::All)),
                    8 => assert!(emulator.scroll_display(Scroll::Top)),
                    10 => assert!(emulator.scroll_display(Scroll::Bottom)),
                    11 => assert!(emulator.set_appearance(Appearance::Light)),
                    12 => assert!(emulator.clear_above_cursor()),
                    _ => {}
                }
                if let Some(bytes) = steps.get(step) {
                    process(emulator, bytes);
                }
            }
            for subscriber in 0..2 {
                if subscriber == 1 && step % 3 != 0 && step != steps.len() {
                    continue;
                }
                let actual = terminal.frames(&id, &mut sent[subscriber]);
                if step == 1 && subscriber == 0 {
                    assert_eq!(
                        actual[0]
                            .lines
                            .iter()
                            .map(|line| line.row)
                            .collect::<Vec<_>>(),
                        [1]
                    );
                }
                if step == 6 && subscriber == 0 {
                    assert_eq!(
                        actual[0]
                            .lines
                            .iter()
                            .map(|line| line.row)
                            .collect::<Vec<_>>(),
                        [3, 4]
                    );
                }
                full.invalidate_all();
                full.collect(&mut reference_terminal.term);
                let expected = frame::build(
                    &reference_terminal.term,
                    &id,
                    &mut reference[subscriber],
                    reference_terminal.appearance.theme(),
                    reference_terminal.scrollback_lines,
                    (
                        reference_terminal
                            .line_index
                            .change_in_grid(&reference_terminal.term),
                        reference_terminal.line_index.cwd.as_ref(),
                    ),
                    &full,
                );
                assert_eq!(
                    to_wire(actual),
                    to_wire(expected),
                    "step {step}, subscriber {subscriber}"
                );
            }
        }
    }

    #[test]
    fn a_wide_overwrite_updates_the_previous_history_row_while_scrolled_back() {
        use fief_core::protocol::LineWrap;

        let mut terminal = Emulator::new(
            GridSize {
                cols: 3,
                rows: 1,
                cell_width: 8,
                cell_height: 16,
            },
            10,
            Appearance::Dark,
        );
        let id = SessionId("wide-history".into());
        process(&mut terminal, "ab界".as_bytes());
        assert!(terminal.scroll_display(Scroll::Top));
        let mut sent = None;
        let before = terminal.frames(&id, &mut sent).remove(0);
        assert_eq!(before.lines[0].wrap, LineWrap::BeforeWideChar);
        process(&mut terminal, b"\rX");
        let after = terminal.frames(&id, &mut sent).remove(0);
        assert_eq!(after.lines[0].wrap, LineWrap::AtLastCell);
        assert!(!after.full);
    }

    #[test]
    fn a_scroll_at_the_limit_keeps_the_last_frame_and_real_movement_changes_it() {
        let mut terminal = emulator();
        let id = SessionId("scroll".into());
        process(&mut terminal, b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix");
        let mut sent = None;
        assert_eq!(terminal.frames(&id, &mut sent)[0].display_offset, 0);
        assert!(!terminal.scroll_display(Scroll::PageDown));
        assert!(terminal.frames(&id, &mut sent).is_empty());
        assert!(terminal.scroll_display(Scroll::PageUp));
        assert_eq!(terminal.frames(&id, &mut sent)[0].display_offset, 1);
        assert!(!terminal.scroll_display(Scroll::Delta(10)));
        assert!(terminal.frames(&id, &mut sent).is_empty());
    }

    #[test]
    fn terminal_output_respects_the_scrollback_limit() {
        let size = GridSize {
            cols: 20,
            rows: 5,
            cell_width: 8,
            cell_height: 16,
        };
        for lines in [0, 3] {
            let mut emulator = Emulator::new(size, lines, Appearance::Dark);
            process(&mut emulator, b"output\r\n".repeat(20).as_slice());
            let frames = emulator.frames(&SessionId("shell".into()), &mut None);
            assert_eq!(frames[0].history_size, lines);
            assert_eq!(frames[0].first_row_continues, lines == 0);
        }
    }

    #[test]
    fn the_oldest_retained_row_is_conservatively_marked_at_the_history_limit() {
        let mut terminal = Emulator::new(emulator().size, 3, Appearance::Dark);
        let session = SessionId("shell".into());
        process(&mut terminal, &b"old/path\r\n".repeat(6));
        terminal.term.scroll_display(Scroll::Top);
        let frame = terminal.frames(&session, &mut None).remove(0);
        assert_eq!(frame.history_size, 2);
        assert!(!frame.first_row_continues);

        process(&mut terminal, b"old/path\r\n");
        let frame = terminal.frames(&session, &mut None).remove(0);
        assert_eq!((frame.display_offset, frame.history_size), (3, 3));
        assert!(frame.first_row_continues);
        terminal.term.scroll_display(Scroll::Bottom);
        assert!(!terminal.frames(&session, &mut None)[0].first_row_continues);
    }

    #[test]
    fn cwd_boundary_follows_output_when_old_scrollback_is_evicted() {
        let mut terminal = Emulator::new(emulator().size, 3, Appearance::Dark);
        let session = SessionId("shell".into());
        let mut sent = None;
        process(&mut terminal, b"\x1b]7;file:///old\x07");
        process(&mut terminal, &b"before.rs\r\n".repeat(10));
        let before = terminal.frames(&session, &mut sent).remove(0);
        assert_eq!(before.cwd.as_deref(), Some(std::path::Path::new("/old")));
        assert_eq!(before.cwd_change_line, 0);

        process(&mut terminal, b"\x1b]7;file://localhost/new%20dir\x1b\\");
        let changed = terminal.frames(&session, &mut sent).remove(0);
        assert_eq!(
            changed.cwd.as_deref(),
            Some(std::path::Path::new("/new dir"))
        );
        assert_eq!(changed.cwd_change_line, 7);
        assert!(changed.lines.is_empty());

        process(&mut terminal, b"after.rs\r\nnext.rs\r\n");
        terminal.term.scroll_display(Scroll::Top);
        let scrolled = terminal.frames(&session, &mut sent).remove(0);
        assert_eq!((scrolled.display_offset, scrolled.history_size), (3, 3));
        assert_eq!(scrolled.cwd_change_line, 5);

        process(&mut terminal, &b"more.rs\r\n".repeat(7));
        assert_eq!(terminal.frames(&session, &mut sent)[0].cwd_change_line, 0);
    }

    #[test]
    fn width_changes_exclude_all_preceding_output_from_the_current_directory() {
        let mut terminal = emulator();
        let session = SessionId("shell".into());
        process(
            &mut terminal,
            b"\x1b]7;file:///old\x07\x1b[?2026hold-long-name.rs\r\n",
        );
        let deadline = terminal.sync_deadline().unwrap();
        process(&mut terminal, b"\x1b]7;file:///new\x1b");
        process(&mut terminal, b"\\new.rs\r\n");
        assert_eq!(terminal.sync_deadline(), Some(deadline));
        let pending = terminal.frames(&session, &mut None).remove(0);
        assert_eq!(pending.cwd.as_deref(), Some(std::path::Path::new("/old")));
        assert!(
            pending
                .lines
                .iter()
                .flat_map(|line| &line.cells)
                .all(|cell| cell.ch == ' ')
        );
        process(&mut terminal, b"\x1b[?2026l");
        assert_eq!(terminal.frames(&session, &mut None)[0].cwd_change_line, 1);
        terminal.resize(GridSize {
            cols: 8,
            ..terminal.size
        });
        let frame = terminal.frames(&session, &mut None).remove(0);
        assert_eq!(frame.cwd.as_deref(), Some(std::path::Path::new("/new")));
        assert_eq!(frame.cwd_change_line, 3);
        process(&mut terminal, b"after.rs");
        let frame = terminal.frames(&session, &mut None).remove(0);
        let row = frame.cwd_change_line - frame.history_size + frame.display_offset;
        let first_current_line: String = frame.lines[row as usize]
            .cells
            .iter()
            .map(|cell| cell.ch)
            .collect();
        assert_eq!(first_current_line.trim_end(), "after.rs");
    }

    #[test]
    fn a_cwd_report_preserves_the_boundary_in_a_restarted_synchronized_update() {
        let mut terminal = emulator();
        let session = SessionId("shell".into());
        process(&mut terminal, b"\x1b]7;file:///old\x07\x1b[?25;20");
        process(&mut terminal, b"26hold.rs\r\n\x1b[?202");
        process(&mut terminal, b"6l\x1b[?2026hother.rs\r\n");
        let deadline = terminal.sync_deadline().unwrap();
        process(&mut terminal, b"\x1b]7;file:///new\x07new.rs");
        assert_eq!(terminal.sync_deadline(), Some(deadline));
        let pending = terminal.frames(&session, &mut None).remove(0);
        assert_eq!(pending.cwd.as_deref(), Some(std::path::Path::new("/old")));
        let lines: Vec<String> = pending
            .lines
            .iter()
            .map(|line| line.cells.iter().map(|cell| cell.ch).collect())
            .collect();
        assert_eq!(lines[0].trim_end(), "old.rs");
        assert!(lines[1].trim_end().is_empty());

        process(&mut terminal, b"\x1b[?2026l");
        assert_eq!(terminal.sync_deadline(), None);
        let frame = terminal.frames(&session, &mut None).remove(0);
        assert_eq!(frame.cwd.as_deref(), Some(std::path::Path::new("/new")));
        assert_eq!(frame.cwd_change_line, 2);
        let text: String = frame.lines[2].cells.iter().map(|cell| cell.ch).collect();
        assert_eq!(text.trim_end(), "new.rs");
    }

    #[test]
    fn cell_size_changes_preserve_the_cwd_boundary_after_a_partial_scroll() {
        let mut terminal = emulator();
        process(
            &mut terminal,
            b"\x1b]7;file:///old\x07\x1b[5;1Hold.rs\x1b]7;file:///new\x07\x1b[1;3r",
        );
        terminal.resize(GridSize {
            cell_width: 9,
            cell_height: 18,
            ..terminal.size
        });
        process(&mut terminal, b"\x1b[S");

        let frame = terminal
            .frames(&SessionId("shell".into()), &mut None)
            .remove(0);
        let row = 4;
        let text: String = frame.lines[row].cells.iter().map(|cell| cell.ch).collect();
        assert_eq!(text.trim_end(), "old.rs");
        assert_eq!(frame.cwd.as_deref(), Some(std::path::Path::new("/new")));
        assert!(frame.history_size + (row as u32) < frame.cwd_change_line);
    }

    #[test]
    fn a_tab_at_a_pending_wrap_scrolls_the_cwd_boundary() {
        let mut terminal = emulator();
        process(
            &mut terminal,
            b"\x1b]7;file:///old\x07\x1b[5;1Habcdefghijklmnopqrst\x1b]7;file:///new\x07",
        );
        process(&mut terminal, b"\tnew.rs");
        let frame = terminal
            .frames(&SessionId("shell".into()), &mut None)
            .remove(0);
        assert_eq!(frame.history_size, 1);
        assert_eq!(frame.cwd_change_line, 5);
    }

    #[test]
    fn width_changes_exclude_earlier_output_on_both_screens() {
        let session = SessionId("shell".into());
        let mut terminal = emulator();
        process(
            &mut terminal,
            b"\x1b]7;file:///old\x07old-long-name.rs\r\n\x1b]7;file:///new\x07new.rs\r\n\x1b[?1049h\x1b[1;1Halt.rs\r\n",
        );
        terminal.resize(GridSize {
            cols: 8,
            ..terminal.size
        });
        assert_eq!(terminal.frames(&session, &mut None)[0].cwd_change_line, 1);
        process(&mut terminal, b"\x1b[?1049l");
        assert_eq!(terminal.frames(&session, &mut None)[0].cwd_change_line, 3);
    }

    #[test]
    fn an_unrecorded_command_start_sets_the_working_directory() {
        let mut terminal = emulator();
        terminal.shell_report_key = Some("test".into());
        process(
            &mut terminal,
            b"\x1b]7;file:///old\x07before.rs\r\n\x1b]7502;event=start:nonce=test:cwd=2f6e6577\x07after.rs",
        );
        let frame = terminal
            .frames(&SessionId("shell".into()), &mut None)
            .remove(0);
        assert_eq!(frame.cwd.as_deref(), Some(std::path::Path::new("/new")));
        assert_eq!(frame.cwd_change_line, 1);
    }

    #[test]
    fn resizing_an_alternate_screen_tracks_scrollback_evicted_from_the_primary_screen() {
        let mut terminal = Emulator::new(emulator().size, 3, Appearance::Dark);
        process(&mut terminal, &b"old.rs\r\n".repeat(7));
        process(
            &mut terminal,
            b"last-old.rs\x1b]7;file:///new\x07\x1b[?1049h",
        );
        for rows in [3, 7] {
            terminal.resize(GridSize {
                rows,
                ..terminal.size
            });
        }
        process(&mut terminal, b"\x1b[?1049l");
        let frame = terminal
            .frames(&SessionId("shell".into()), &mut None)
            .remove(0);
        assert_eq!((frame.history_size, frame.cwd_change_line), (0, 6));
        let last_old = &frame.lines[5];
        let text: String = last_old.cells.iter().map(|cell| cell.ch).collect();
        assert_eq!(text.trim_end(), "last-old.rs");
    }

    #[test]
    fn color_queries_use_active_colors_and_keep_program_overrides() {
        let mut emulator = emulator();
        let queries = b"\x1b]11;?\x07\x1b]4;1;?\x07\x1b]10;?\x07\x1b]12;?\x07";
        assert_eq!(
            process(&mut emulator, queries).pty,
            b"\x1b]11;rgb:1d1d/1f1f/2424\x07\x1b]4;1;rgb:e0e0/6c6c/7575\x07\x1b]10;rgb:dcdc/dfdf/e4e4\x07\x1b]12;rgb:e8e8/e8e8/e8e8\x07",
        );

        emulator.set_appearance(Appearance::Light);
        assert_eq!(
            process(&mut emulator, queries).pty,
            b"\x1b]11;rgb:ffff/ffff/ffff\x07\x1b]4;1;rgb:cfcf/2222/2e2e\x07\x1b]10;rgb:1f1f/2323/2828\x07\x1b]12;rgb:1f1f/2323/2828\x07",
        );

        process(&mut emulator, b"\x1b]4;1;#123456\x07\x1b]12;#234567\x07");
        emulator.set_appearance(Appearance::Dark);
        assert_eq!(
            process(&mut emulator, b"\x1b]4;1;?\x07\x1b]12;?\x07").pty,
            b"\x1b]4;1;rgb:1212/3434/5656\x07\x1b]12;rgb:2323/4545/6767\x07",
        );
    }

    #[test]
    fn text_area_size_reply_uses_current_size() {
        let mut emulator = emulator();
        emulator.resize(GridSize {
            cols: 30,
            rows: 10,
            cell_width: 7,
            cell_height: 14,
        });
        let out = process(&mut emulator, b"\x1b[14t\x1b[18t");
        assert_eq!(out.pty, b"\x1b[4;140;210t\x1b[8;10;30t");
    }

    #[test]
    fn clear_above_cursor_keeps_the_cursor_row_and_rows_below() {
        let mut terminal = emulator();
        process(
            &mut terminal,
            b"history\r\nold\r\nabove\r\nprompt> \r\nbelow one\r\nbelow two\x1b[3;9H",
        );
        terminal.term.scroll_display(Scroll::Top);
        terminal.select(SelectAction::All);
        let id = SessionId("clear".into());
        let mut sent = None;
        let before = terminal.frames(&id, &mut sent).remove(0);
        assert!(before.history_size > 0);
        assert!(before.display_offset > 0);
        assert!(before.selection.is_some());

        assert!(terminal.clear_above_cursor());
        let after = terminal.frames(&id, &mut sent).remove(0);
        assert_eq!((after.history_size, after.display_offset), (0, 0));
        assert_eq!(after.selection, None);
        let cursor = after.cursor.unwrap();
        assert_eq!((cursor.row, cursor.col), (0, 8));
        let lines: Vec<String> = after
            .lines
            .iter()
            .map(|line| {
                let text: String = line.cells.iter().map(|cell| cell.ch).collect();
                text.trim_end().to_owned()
            })
            .collect();
        assert_eq!(lines, ["prompt>", "below one", "below two", "", ""]);

        let mut out = Output::default();
        terminal.flush(&mut out);
        assert!(out.pty.is_empty());
    }

    #[test]
    fn clear_above_cursor_preserves_both_buffers_on_the_alternate_screen() {
        let mut terminal = emulator();
        process(
            &mut terminal,
            b"history\r\none\r\ntwo\r\nthree\r\nfour\r\nfive",
        );
        terminal.term.scroll_display(Scroll::Top);
        let id = SessionId("clear-alt".into());
        let primary = terminal.frames(&id, &mut None);
        assert!(primary[0].history_size > 0);

        process(&mut terminal, b"\x1b[?1049h\x1b[3;1Halternate");
        terminal.select(SelectAction::All);
        let mut sent = None;
        let alternate = terminal.frames(&id, &mut sent);
        assert!(alternate[0].selection.is_some());
        assert!(!terminal.clear_above_cursor());
        assert!(terminal.frames(&id, &mut sent).is_empty());

        process(&mut terminal, b"\x1b[?1049l");
        assert_eq!(terminal.frames(&id, &mut None), primary);
        terminal.select(SelectAction::All);
        assert_eq!(
            terminal.selection_text().as_deref(),
            Some("history\none\ntwo\nthree\nfour\nfive")
        );
    }

    #[test]
    fn synchronized_update_is_applied_when_its_timeout_passes() {
        let mut emulator = emulator();
        process(&mut emulator, b"\x1b[?2026hhidden");
        assert_eq!(
            emulator.term.grid()[alacritty_terminal::index::Line(0)]
                [alacritty_terminal::index::Column(0)]
            .c,
            ' '
        );
        let deadline = emulator
            .sync_deadline()
            .expect("synchronized update pending");
        let mut early = Output::default();
        emulator.stop_sync_if_due(&mut early, deadline - Duration::from_millis(1));
        assert!(!early.frame_changed);
        let mut due = Output::default();
        emulator.stop_sync_if_due(&mut due, deadline);
        assert!(due.frame_changed);
        assert_eq!(emulator.sync_deadline(), None);
        assert_eq!(
            emulator.term.grid()[alacritty_terminal::index::Line(0)]
                [alacritty_terminal::index::Column(0)]
            .c,
            'h'
        );
    }
}
