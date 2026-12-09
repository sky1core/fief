use super::{
    FOREGROUND_POLL_INTERVAL, Session, SessionEvent, SessionEventHandler,
    metadata::{ForegroundProbe, StartupShell},
    restore::{StartupRestore, TYPEAHEAD_POLL, Typeahead},
};
use crate::{
    lock,
    pty::{self, Ready},
};
use fief_core::protocol::SessionInfo;
use fief_external::shell_integration::{CommandReport, ShellHooks};
use std::{
    fs::File,
    io::{self, Read, Write},
    ops::ControlFlow,
    os::{fd::OwnedFd, unix::net::UnixStream},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

const READ_BUFFER_BYTES: usize = 64 * 1024;
const FINAL_PROBE_RETRY: Duration = Duration::from_millis(10);
const PROBE_AFTER_OUTPUT: Duration = Duration::from_millis(100);
const MAX_PENDING_GENERATED_BYTES: usize = 4 * 1024 * 1024;

fn retry_final_probe<T>(
    deadline: Instant,
    mut now: impl FnMut() -> Instant,
    mut wait: impl FnMut(Duration),
    mut sample: impl FnMut() -> ControlFlow<Option<T>>,
) -> Option<T> {
    while now() < deadline {
        if let ControlFlow::Break(result) = sample() {
            return result;
        }
        let delay = FINAL_PROBE_RETRY.min(deadline.saturating_duration_since(now()));
        if delay.is_zero() {
            break;
        }
        wait(delay);
    }
    None
}

pub(super) enum PtyInput {
    Client(Vec<u8>),
    Generated(Vec<u8>),
}

impl PtyInput {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Client(bytes) | Self::Generated(bytes) => bytes,
        }
    }
}

pub(super) struct PtyInputQueue {
    sender: mpsc::Sender<PtyInput>,
    pending_generated_bytes: usize,
    stop: UnixStream,
}

impl PtyInputQueue {
    pub(super) fn channel() -> io::Result<(Self, mpsc::Receiver<PtyInput>, UnixStream)> {
        let (sender, receiver) = mpsc::channel();
        let (stop, stopped) = UnixStream::pair()?;
        Ok((
            Self {
                sender,
                pending_generated_bytes: 0,
                stop,
            },
            receiver,
            stopped,
        ))
    }

    fn push(&mut self, input: PtyInput) {
        let generated_bytes = match &input {
            PtyInput::Client(_) => 0,
            PtyInput::Generated(bytes) => bytes.len(),
        };
        if generated_bytes > MAX_PENDING_GENERATED_BYTES - self.pending_generated_bytes {
            return;
        }
        if self.sender.send(input).is_ok() {
            self.pending_generated_bytes += generated_bytes;
        }
    }

    fn generated_written(&mut self, bytes: usize) {
        self.pending_generated_bytes -= bytes;
    }
}

#[derive(Default)]
struct PtyOutputRead {
    bytes: usize,
    command_reports: bool,
}

impl Session {
    pub(crate) fn input(&self, bytes: Vec<u8>) {
        self.record_input_for_restore(&bytes);
        let mut emulator = lock(&self.emulator);
        let scrolled = emulator.scroll_to_bottom();
        if !bytes.is_empty() {
            self.queue_pty(PtyInput::Client(bytes));
        }
        self.mark_interactive(scrolled);
    }

    pub(super) fn write_pty(&self, bytes: Vec<u8>) {
        if !bytes.is_empty() {
            self.queue_pty(PtyInput::Generated(bytes));
        }
    }

    fn queue_pty(&self, bytes: PtyInput) {
        if let Some(input) = &mut *lock(&self.input) {
            input.push(bytes);
        }
    }

    pub(super) fn stop_pty_input(&self) {
        if let Some(input) = lock(&self.input).take() {
            drop(input.stop);
        }
    }

    pub(super) fn write_loop(
        &self,
        mut master: &File,
        stopped: &UnixStream,
        inputs: mpsc::Receiver<PtyInput>,
    ) {
        'writer: for input in inputs {
            let mut bytes = input.bytes();
            while !bytes.is_empty() {
                if !matches!(pty::wait_writable(master, stopped), Ok(true)) {
                    break 'writer;
                }
                match master.write(bytes) {
                    Ok(0) => break 'writer,
                    Ok(written) => {
                        bytes = &bytes[written..];
                        if matches!(input, PtyInput::Generated(_))
                            && let Some(queue) = &mut *lock(&self.input)
                        {
                            queue.generated_written(written);
                        }
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                        ) => {}
                    Err(_) => break 'writer,
                }
            }
        }
        lock(&self.input).take();
    }

    fn read_output(
        self: &Arc<Self>,
        events: &SessionEventHandler<'_>,
        master: &File,
        buffer: &mut [u8],
        typeahead_pending: &mut bool,
    ) -> io::Result<PtyOutputRead> {
        let read = loop {
            match (&*master).read(buffer) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                result => break result?,
            }
        };
        let mut command_reports = false;
        if read != 0 {
            self.emulate(events, master, |emulator, out| {
                emulator.process(
                    &buffer[..read],
                    || pty::foreground_group(master),
                    out,
                    |report| {
                        command_reports |= !matches!(report, CommandReport::WorkingDirectory(_));
                        *typeahead_pending |= self.record_shell_report_for_restore(report);
                    },
                )
            });
            events(SessionEvent::RequestMetadataRefresh(self));
        }
        Ok(PtyOutputRead {
            bytes: read,
            command_reports,
        })
    }

    fn drain_readable_output(
        self: &Arc<Self>,
        events: &SessionEventHandler<'_>,
        master: &File,
        buffer: &mut [u8],
        typeahead_pending: &mut bool,
    ) -> io::Result<PtyOutputRead> {
        let pending = pty::pending_output_bytes(master)?;
        let mut drained = PtyOutputRead::default();
        while drained.bytes < pending {
            if !pty::read_pending(master) {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let count = (pending - drained.bytes).min(buffer.len());
            let read = self.read_output(events, master, &mut buffer[..count], typeahead_pending)?;
            if read.bytes == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            drained.bytes += read.bytes;
            drained.command_reports |= read.command_reports;
        }
        Ok(drained)
    }

    pub(crate) fn probe_final_info(
        self: &Arc<Self>,
        events: &SessionEventHandler<'_>,
        deadline: Instant,
    ) -> (Option<libc::pid_t>, SessionInfo) {
        *lock(&self.finalizing_pty) = true;
        let mut buffer = vec![0; READ_BUFFER_BYTES];
        let mut typeahead_pending = self.restore_needs_typeahead();
        let mut group = None;
        let probed = retry_final_probe(deadline, Instant::now, thread::sleep, || {
            let Some(master) = lock(&self.master).clone() else {
                return ControlFlow::Break(Some(self.info()));
            };
            let sampled = pty::foreground_group(&master);
            let mode = pty::input_mode(&master);
            let exec_pending = lock(&self.emulator).shell_exec_pending();
            if self
                .drain_readable_output(events, &master, &mut buffer, &mut typeahead_pending)
                .is_err()
            {
                return ControlFlow::Break(None);
            }
            if exec_pending {
                if !self.handle_shell_replacement() {
                    self.cancel_restore_on_shell_exec(typeahead_pending);
                    typeahead_pending = false;
                }
            } else if lock(&self.emulator).shell_exec_pending() {
                return ControlFlow::Continue(());
            }
            let target = self.foreground_target(&master, sampled);
            group = target.running_group().filter(|&group| {
                group != self.pid || lock(&self.emulator).active_shell_reference_at().is_none()
            });
            drop(master);
            if self
                .probe(
                    events,
                    target,
                    mode,
                    |master| {
                        self.drain_readable_output(
                            events,
                            master,
                            &mut buffer,
                            &mut typeahead_pending,
                        )
                        .is_ok_and(|output| !output.command_reports)
                    },
                    &mut ForegroundProbe::final_lookup(),
                )
                .is_some()
            {
                return ControlFlow::Break(Some(self.info()));
            }
            ControlFlow::Continue(())
        });
        if let Some(info) = probed {
            return (group, info);
        }
        let mut info = self.info();
        let Some(master) = lock(&self.master).clone() else {
            return (group, info);
        };
        let target = self.foreground_target(&master, pty::foreground_group(&master));
        drop(master);
        info.resume = self.recorded_codex_picker(target);
        if let Some(cwd) = target
            .cwd()
            .or_else(|| info.resume.as_ref().map(|resume| resume.cwd.clone()))
        {
            info.cwd = Some(cwd);
        }
        info.process = None;
        info.agent_program = None;
        info.agent = None;
        info.agent_place = None;
        (group, info)
    }

    /// Output schedules a foreground/cwd probe at most every `FOREGROUND_POLL_INTERVAL` and no
    /// sooner than `PROBE_AFTER_OUTPUT` after it. Another probe follows if output arrived since
    /// the previous one or the shell runs a command away from its line editor, so a program
    /// started without output is still seen.
    pub(super) fn read_loop(
        self: &Arc<Self>,
        events: &SessionEventHandler<'_>,
        stopped: &UnixStream,
        mut exec_watch: Option<Arc<OwnedFd>>,
        mut shell_hooks: Option<ShellHooks>,
    ) {
        let mut buffer = vec![0; READ_BUFFER_BYTES];
        let mut foreground_probe = ForegroundProbe::default();
        let mut last_probe = Instant::now();
        let (mut probe_due, mut replaced_before_watch) = {
            let emulator = lock(&self.emulator);
            (
                emulator
                    .startup_shell_replaced(self.pid)
                    .then_some(last_probe),
                matches!(emulator.startup_shell, Some(StartupShell::Replaced)),
            )
        };
        let mut output_since_probe = false;
        let mut typeahead_pending = self.restore_needs_typeahead();
        let mut typeahead_due = typeahead_pending.then(Instant::now);
        let mut startup_target = None;
        loop {
            let Some(master) = lock(&self.master).clone() else {
                return;
            };
            let sync_due = lock(&self.emulator).sync_deadline();
            let due = [sync_due, probe_due, typeahead_due];
            let mut shell_replaced = false;
            let mut read_output = false;
            let ready = if std::mem::take(&mut replaced_before_watch) {
                Ok(Ready::ShellExec)
            } else {
                match pty::wait(
                    &master,
                    stopped,
                    exec_watch.as_deref(),
                    due.into_iter().flatten().min(),
                ) {
                    Ok(Ready::ShellExec) if pty::read_pending(&*master) => Ok(Ready::Output),
                    ready => ready,
                }
            };
            let finalizing = lock(&self.finalizing_pty);
            if *finalizing {
                return;
            }
            match ready {
                Ok(Ready::Output) => {
                    match self.read_output(events, &master, &mut buffer, &mut typeahead_pending) {
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                        Ok(PtyOutputRead { bytes: 0, .. }) | Err(_) => return,
                        Ok(_) => {
                            output_since_probe = true;
                            read_output = true;
                            probe_due.get_or_insert(
                                (last_probe + FOREGROUND_POLL_INTERVAL)
                                    .max(Instant::now() + PROBE_AFTER_OUTPUT),
                            );
                        }
                    }
                }
                Ok(Ready::ShellExec) => {
                    let startup_replaced = self.handle_shell_replacement();
                    exec_watch = None;
                    shell_hooks.take();
                    shell_replaced = true;
                    if startup_replaced {
                        let now = Instant::now();
                        startup_target = Some(StartupRestore::new(now));
                        typeahead_pending = self.prepare_startup_replacement_restore();
                        typeahead_due = typeahead_pending.then_some(now);
                    } else {
                        self.cancel_restore_on_shell_exec(typeahead_pending);
                        typeahead_pending = false;
                        typeahead_due = None;
                    }
                }
                Ok(Ready::Timeout) => {}
                Ok(Ready::Stopped) | Err(_) => return,
            }
            let now = Instant::now();
            if sync_due.is_some_and(|due| due <= now) {
                self.emulate(events, &master, |emulator, out| {
                    emulator.stop_sync_if_due(out, now)
                });
            }
            if typeahead_pending
                && (typeahead_due.is_some_and(|due| due <= now)
                    || (read_output && (startup_target.is_none() || typeahead_due.is_none())))
            {
                let result = self.type_restored_line(&master, startup_target.as_mut(), now);
                typeahead_due = (result == Typeahead::Waiting).then_some(now + TYPEAHEAD_POLL);
                typeahead_pending = result != Typeahead::Ended;
            }
            if shell_replaced || probe_due.is_some_and(|due| due <= now) {
                let mut drain = |master: &File| {
                    let output = self.drain_readable_output(
                        events,
                        master,
                        &mut buffer,
                        &mut typeahead_pending,
                    )?;
                    if output.bytes != 0 {
                        output_since_probe = true;
                        if typeahead_pending {
                            if startup_target.is_none() {
                                typeahead_due = Some(now);
                            } else {
                                typeahead_due.get_or_insert(now);
                            }
                        }
                    }
                    Ok::<_, io::Error>(output)
                };
                let probe_again = drain(&master)
                    .ok()
                    .and_then(|_| {
                        let group = pty::foreground_group(&master);
                        let mode = pty::input_mode(&master);
                        let target = self.foreground_target(&master, group);
                        drop(master);
                        drop(finalizing);
                        self.probe(
                            events,
                            target,
                            mode,
                            |master| drain(master).is_ok_and(|output| !output.command_reports),
                            &mut foreground_probe,
                        )
                    })
                    .unwrap_or(true);
                probe_due =
                    (output_since_probe || probe_again).then_some(now + FOREGROUND_POLL_INTERVAL);
                output_since_probe = false;
                last_probe = now;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::Shell;
    use fief_core::{protocol::GridSize, theme::Appearance};
    use std::{
        mem::MaybeUninit,
        os::fd::AsRawFd,
        path::Path,
        sync::atomic::{AtomicUsize, Ordering},
    };

    const SIZE: GridSize = GridSize {
        cols: 20,
        rows: 5,
        cell_width: 8,
        cell_height: 16,
    };

    fn session_with_master(pid: i32, master: Arc<File>, stop: UnixStream) -> Arc<Session> {
        use crate::session::tests::{info, session};
        session(info().id, pid, Some(master), stop, SIZE)
    }

    #[test]
    fn final_probe_rechecks_after_mismatches_and_stops_at_the_original_deadline() {
        use std::cell::Cell;

        let start = Instant::now();
        let current = Cell::new(start);
        let deadline = start + Duration::from_secs(1);
        let result = retry_final_probe(
            deadline,
            || current.get(),
            |delay| current.set(current.get() + delay),
            || {
                if current.get() < start + FINAL_PROBE_RETRY * 2 {
                    ControlFlow::Continue(())
                } else {
                    ControlFlow::Break(Some(42))
                }
            },
        );
        assert_eq!(result, Some(42));
        assert_eq!(current.get(), start + FINAL_PROBE_RETRY * 2);

        current.set(deadline - Duration::from_millis(3));
        let result = retry_final_probe::<i32>(
            deadline,
            || current.get(),
            |delay| current.set(current.get() + delay),
            || ControlFlow::Continue(()),
        );
        assert_eq!(result, None);
        assert_eq!(current.get(), deadline);
    }

    #[test]
    fn final_probe_replaces_cached_resume_without_a_periodic_reader() {
        let (master, _slave) = pty::open(SIZE).unwrap();
        let (stop, _stopped) = UnixStream::pair().unwrap();
        let session = session_with_master(-1, Arc::new(File::from(master)), stop);
        lock(&session.info).resume = Some(fief_core::protocol::Resume {
            line: "codex resume 019abcde-f012-7abc-8def-0123456789ab".into(),
            cwd: "/".into(),
            submit: true,
            program_name: None,
        });
        let changed = AtomicUsize::new(0);
        let (_, final_info) = session.probe_final_info(
            &|event| {
                if matches!(event, SessionEvent::Changed(_)) {
                    changed.fetch_add(1, Ordering::Relaxed);
                }
            },
            Instant::now() + Duration::from_secs(1),
        );
        assert_eq!(changed.load(Ordering::Relaxed), 1);
        assert_eq!(final_info.resume, None);
        assert_eq!(session.info().resume, None);
    }

    #[test]
    fn a_live_probe_cannot_publish_after_the_final_probe_takes_the_pty() {
        let (master, _slave) = pty::open(SIZE).unwrap();
        let master = Arc::new(File::from(master));
        let (stop, _stopped) = UnixStream::pair().unwrap();
        let session = session_with_master(-1, master.clone(), stop);
        let target = session.foreground_target(&master, pty::foreground_group(&master));
        let (_, final_info) =
            session.probe_final_info(&|_| {}, Instant::now() + Duration::from_secs(1));

        assert_eq!(
            session.probe(
                &|_| panic!("a live probe published after the PTY handoff"),
                target,
                pty::input_mode(&master),
                |_| true,
                &mut ForegroundProbe::default(),
            ),
            None
        );
        assert_eq!(session.info(), final_info);
    }

    #[test]
    fn pending_client_input_does_not_consume_the_generated_input_limit() {
        let (master, _peer) = UnixStream::pair().unwrap();
        let (stop, _stopped) = UnixStream::pair().unwrap();
        let master = Arc::new(File::from(OwnedFd::from(master)));
        let session = session_with_master(-1, master.clone(), stop);
        let (input, inputs, _writer_stopped) = PtyInputQueue::channel().unwrap();
        *lock(&session.input) = Some(input);
        let color_reply = b"\x1b]11;rgb:1d1d/1f1f/2424\x07";
        session.input(vec![b'x'; MAX_PENDING_GENERATED_BYTES + 1]);
        session.emulate(&|_| {}, &master, |emulator, out| {
            emulator.process(b"\x1b]11;?\x07", || None, out, |_| {});
        });
        session.write_pty(vec![b'y'; MAX_PENDING_GENERATED_BYTES - color_reply.len()]);
        session.write_pty(vec![b'!']);
        session.input(vec![0x03]);

        assert!(matches!(inputs.try_recv(), Ok(PtyInput::Client(bytes))
            if bytes.len() == MAX_PENDING_GENERATED_BYTES + 1 && bytes.iter().all(|&byte| byte == b'x')));
        assert!(
            matches!(inputs.try_recv(), Ok(PtyInput::Generated(bytes)) if bytes == color_reply)
        );
        assert!(matches!(inputs.try_recv(), Ok(PtyInput::Generated(bytes))
            if bytes.len() == MAX_PENDING_GENERATED_BYTES - color_reply.len()));
        assert!(matches!(inputs.try_recv(), Ok(PtyInput::Client(bytes)) if bytes == [0x03]));
        assert!(matches!(inputs.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn written_generated_bytes_make_room_for_new_generated_input() {
        let (master, mut peer) = UnixStream::pair().unwrap();
        master.set_nonblocking(true).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let (stop, _stopped) = UnixStream::pair().unwrap();
        let master = Arc::new(File::from(OwnedFd::from(master)));
        let session = session_with_master(-1, master.clone(), stop);
        *lock(&session.shell_exited) = true;
        let (input, inputs, writer_stopped) = PtyInputQueue::channel().unwrap();
        *lock(&session.input) = Some(input);
        session.write_pty(vec![b'g']);
        session.input(vec![b'x'; MAX_PENDING_GENERATED_BYTES + 1]);
        session.write_pty(vec![b'g'; MAX_PENDING_GENERATED_BYTES - 1]);
        let writer = {
            let session = session.clone();
            std::thread::spawn(move || session.write_loop(&master, &writer_stopped, inputs))
        };
        let mut first = [0; 2];
        let mut last = [0; 2];
        let result = (|| {
            peer.read_exact(&mut first)?;
            session.write_pty(vec![b'y']);
            session.write_pty(vec![b'!']);
            session.input(vec![b'z']);
            let remaining = (2 * MAX_PENDING_GENERATED_BYTES - 1) as u64;
            io::copy(&mut (&mut peer).take(remaining), &mut io::sink())?;
            peer.read_exact(&mut last)
        })();
        session.close();
        writer.join().unwrap();
        result.unwrap();
        assert_eq!(first, *b"gx");
        assert_eq!(last, *b"yz");
    }

    #[test]
    fn close_releases_a_blocked_writer_with_the_slave_still_open() {
        let (master, slave) = pty::open(SIZE).unwrap();
        let mut mode = MaybeUninit::<libc::termios>::uninit();
        assert_eq!(
            unsafe { libc::tcgetattr(slave.as_raw_fd(), mode.as_mut_ptr()) },
            0
        );
        let mut mode = unsafe { mode.assume_init() };
        unsafe { libc::cfmakeraw(&mut mode) };
        assert_eq!(
            unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &mode) },
            0
        );
        let master = Arc::new(File::from(master));
        let mut pending = 0;
        loop {
            match (&*master).write(&[0; 4096]) {
                Ok(written) => {
                    assert!(written > 0);
                    pending += written;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("could not fill the PTY: {error}"),
            }
        }
        assert!(pending > 0);
        let weak_master = Arc::downgrade(&master);
        let (stop, _stopped) = UnixStream::pair().unwrap();
        let session = session_with_master(-1, master.clone(), stop);
        *lock(&session.shell_exited) = true;
        let (input, inputs, writer_stopped) = PtyInputQueue::channel().unwrap();
        *lock(&session.input) = Some(input);
        session.write_pty(vec![b'x'; MAX_PENDING_GENERATED_BYTES]);
        let (finished, done) = mpsc::channel();
        let writer = {
            let session = session.clone();
            std::thread::spawn(move || {
                session.write_loop(&master, &writer_stopped, inputs);
                finished.send(()).unwrap();
            })
        };
        let while_full = done.recv_timeout(Duration::from_millis(50));
        session.close();
        let result = done.recv_timeout(Duration::from_secs(1));
        drop(slave);
        writer.join().unwrap();
        assert_eq!(while_full, Err(mpsc::RecvTimeoutError::Timeout));
        result.unwrap();
        assert!(weak_master.upgrade().is_none());
    }

    #[test]
    fn pty_output_requests_metadata_even_before_a_foreground_probe() {
        for (bytes, expected) in [(b"".as_slice(), 0), (b"output".as_slice(), 1)] {
            let (master, mut writer) = UnixStream::pair().unwrap();
            writer.write_all(bytes).unwrap();
            drop(writer);
            let (stop, stopped) = UnixStream::pair().unwrap();
            let session =
                session_with_master(-1, Arc::new(File::from(OwnedFd::from(master))), stop);
            let requests = AtomicUsize::new(0);
            session.read_loop(
                &|event| {
                    if matches!(event, SessionEvent::RequestMetadataRefresh(_)) {
                        requests.fetch_add(1, Ordering::Relaxed);
                    }
                },
                &stopped,
                None,
                None,
            );
            assert_eq!(requests.load(Ordering::Relaxed), expected);
        }
    }

    #[test]
    fn only_shell_reports_change_the_directory_for_relative_file_links() {
        let shell = Shell::new("/bin/sh", vec!["-c".into(), "read -r line".into()], vec![]);
        let (exited, exit) = mpsc::channel();
        let session = Session::spawn(
            super::super::SpawnOptions {
                shell: &shell,
                shell_integration: None,
                appearance: Appearance::Dark,
                id: super::super::tests::info().id,
                cwd: Path::new("/"),
                size: SIZE,
                scrollback_lines: 0,
                resume: None,
            },
            &|| {
                let exited = exited.clone();
                Box::new(move |event| {
                    if matches!(event, SessionEvent::Remove(_)) {
                        let _ = exited.send(());
                    }
                })
            },
        )
        .unwrap();
        let pid = session.pid;
        let master = lock(&session.master).clone().unwrap();
        lock(&session.info).cwd = Some("/A".into());
        let events = |_: SessionEvent<'_>| {};
        session.emulate(&events, &master, |emulator, out| {
            emulator.process(b"startup.rs\r\n", || Some(pid), out, |_| {});
        });
        let before_report = session.frames(&mut None).0.remove(0);
        session.emulate(&events, &master, |emulator, out| {
            emulator.process(
                b"\x1b]7;file:///A\x07before.rs\r\n",
                || Some(pid),
                out,
                |_| {},
            );
        });
        let before_probe = session.frames(&mut None).0.remove(0);
        let probed = session.probe(
            &events,
            session.foreground_target(&master, Some(pid)),
            pty::input_mode(&master),
            |_| true,
            &mut ForegroundProbe::default(),
        );
        let after_probe = session.frames(&mut None).0.remove(0);
        session.emulate(&events, &master, |emulator, out| {
            emulator.process(b"\x1b]7;file:///C\x07after.rs", || Some(pid), out, |_| {});
        });
        let frame = session.frames(&mut None).0.remove(0);
        session.write_pty(b"\n".to_vec());
        let shell_exit = exit.recv_timeout(Duration::from_secs(2));
        session.close();
        shell_exit.unwrap();

        assert_eq!(before_report.cwd, None);
        assert!(probed.is_some());
        assert_eq!(session.info().cwd.as_deref(), Some(Path::new("/")));
        assert_eq!(before_probe.cwd.as_deref(), Some(Path::new("/A")));
        assert_eq!(before_probe.cwd_change_line, 1);
        assert_eq!(
            (after_probe.cwd, after_probe.cwd_change_line),
            (before_probe.cwd, before_probe.cwd_change_line),
        );

        assert_eq!(frame.cwd.as_deref(), Some(Path::new("/C")));
        assert_eq!(frame.cwd_change_line, 2);
    }
}
