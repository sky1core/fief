use super::{
    Session, SessionEvent, SessionEventHandler, ShutdownForeground, SpawnOptions,
    metadata::{PRIVATE_PROGRAM_LABEL, StartupShell},
    pty_io::PtyInputQueue,
    restore::Restoring,
    terminal::{Emulator, Output, clamp},
};
use crate::{lock, pty};
use fief_core::protocol::{ExitInfo, QuitProgram, SessionInfo};
#[cfg(target_os = "linux")]
use fief_external::linux_process::process_cwd;
#[cfg(target_os = "macos")]
use fief_external::macos_process::process_cwd;
use fief_external::{foreground, shell_integration::MultilineRestore, terminal};
use std::{
    io, mem,
    net::Shutdown,
    os::unix::{net::UnixStream, process::ExitStatusExt},
    process::Child,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

impl Session {
    pub(crate) fn spawn(
        options: SpawnOptions<'_>,
        event_handler: &dyn Fn() -> Box<SessionEventHandler<'static>>,
    ) -> io::Result<Arc<Session>> {
        let SpawnOptions {
            shell,
            shell_integration,
            #[cfg(target_os = "macos")]
            codex_claims,
            appearance,
            id,
            cwd,
            size,
            scrollback_lines,
            resume,
        } = options;
        let size = clamp(size);
        let shell_name = shell
            .name()
            .ok_or_else(|| io::Error::other("the shell has no program name"))?;
        let (stop, stopped) = UnixStream::pair()?;
        let (input, inputs, writer_stopped) = PtyInputQueue::channel()?;
        let shell_restore_line = resume
            .as_ref()
            .filter(|resume| resume.line.contains(['\n', '\t']))
            .map(|resume| resume.line.as_str());
        let pty::Pty {
            master,
            child,
            exec_watch,
            shell_hooks,
            cwd,
            shell_executable,
        } = pty::spawn(
            shell,
            cwd,
            size,
            shell_integration,
            &shell_name,
            resume.as_ref(),
        )?;
        let master = Arc::new(master);
        let pid = child.id() as i32;
        let created_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_millis() as u64);
        let mut emulator = Emulator::new(size, scrollback_lines, appearance);
        let (cwd, startup_shell) = match shell_executable {
            Some(executable) => (Some(cwd), Some(StartupShell::sample(pid, executable))),
            None => (process_cwd(pid), None),
        };
        let exec_watch = exec_watch.map(Arc::new);
        emulator.startup_shell = startup_shell;
        if let Some((watch, hooks)) = exec_watch.as_ref().zip(shell_hooks.as_ref()) {
            emulator.set_shell_integration(hooks.report_key.clone(), watch.clone());
        }
        let multiline_restore = shell_restore_line
            .and(shell_hooks.as_ref())
            .map(|hooks| hooks.restore);
        if let Some(resume) = &resume {
            if matches!(multiline_restore, Some(MultilineRestore::Shell)) {
                emulator.expect_restored_name(resume);
            }
            let notice = terminal::dim_terminal_text(&format!(
                "Restored from the last session: {}",
                resume.line
            ));
            emulator.process(notice.as_bytes(), || None, &mut Output::default(), |_| {});
        }
        let restoring = resume
            .clone()
            .map(|resume| Restoring::new(resume, multiline_restore));
        let info = SessionInfo {
            id: id.clone(),
            cwd,
            git: None,
            agent_program: None,
            agent: None,
            pid: pid as u32,
            created_unix_ms,
            title: None,
            process: None,
            shell: shell_name.clone(),
            status: None,
            exit: None,
            resume,
        };
        let session = Arc::new(Session {
            id,
            pid,
            shell_name,
            emulator: Mutex::new(emulator),
            interaction_revision: Default::default(),
            info: Mutex::new(info),
            conversation: Mutex::default(),
            transcript: Mutex::default(),
            master: Mutex::new(Some(master.clone())),
            input: Mutex::new(Some(input)),
            #[cfg(target_os = "macos")]
            codex_claims,
            shell_exited: Mutex::new(false),
            finalizing_pty: Mutex::new(false),
            foreground_probe: Mutex::default(),
            restoring: Mutex::new(restoring),
            typed: AtomicBool::new(false),
            stop,
            subscribers: Mutex::default(),
        });

        #[cfg(target_os = "macos")]
        session.codex_claims.register(pid, &session.id);
        let (waiting, waiter_events) = (session.clone(), event_handler());
        if let Err(error) = thread::Builder::new()
            .name("session waiter".into())
            .spawn(move || waiting.wait_loop(&*waiter_events, child))
        {
            #[cfg(target_os = "macos")]
            session.codex_claims.unregister(pid, &session.id);
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, std::ptr::null_mut(), 0);
            }
            return Err(error);
        }
        let (reading, reader_events) = (session.clone(), event_handler());
        let started = thread::Builder::new()
            .name("session reader".into())
            .spawn(move || reading.read_loop(&*reader_events, &stopped, exec_watch, shell_hooks))
            .and_then(|_| {
                let writing = session.clone();
                thread::Builder::new()
                    .name("session writer".into())
                    .spawn(move || writing.write_loop(&master, &writer_stopped, inputs))
            });
        if let Err(error) = started {
            session.close();
            return Err(error);
        }
        Ok(session)
    }

    pub(crate) fn shutdown_survivors(
        &self,
        foreground: Option<&ShutdownForeground>,
        probed_program: Option<&(libc::pid_t, String)>,
    ) -> Vec<QuitProgram> {
        let mut remaining = Vec::new();
        let shell_running = !self.shell_has_exited();
        if !shell_running && foreground.is_none() {
            return remaining;
        }
        let cwd = lock(&self.info).cwd.clone();
        let probed_name = |pid| {
            probed_program
                .filter(|(group, _)| *group == pid)
                .map(|(_, program)| program.as_str())
        };
        if shell_running {
            remaining.push(QuitProgram {
                program: if self.history_excluded_program(self.pid) {
                    PRIVATE_PROGRAM_LABEL
                } else {
                    probed_name(self.pid).unwrap_or(&self.shell_name)
                }
                .to_owned(),
                cwd: cwd.clone(),
            });
        }
        match foreground {
            None => {}
            Some(ShutdownForeground::Group(group)) => {
                if let Some(mut program) =
                    foreground::surviving_group_name(*group, probed_name(*group))
                {
                    if self.history_excluded_program(*group) {
                        program = PRIVATE_PROGRAM_LABEL.into();
                    }
                    remaining.push(QuitProgram { program, cwd });
                }
            }
            #[cfg(target_os = "macos")]
            Some(ShutdownForeground::Processes(processes)) => {
                remaining.extend(processes.iter().filter_map(|process| {
                    Some(QuitProgram {
                        program: {
                            let name = process.running_name()?;
                            if self.history_excluded_program(self.pid) {
                                PRIVATE_PROGRAM_LABEL.into()
                            } else {
                                name
                            }
                        },
                        cwd: cwd.clone(),
                    })
                }));
            }
        }
        remaining
    }

    pub(crate) fn close(&self) {
        self.signal_shell(libc::SIGHUP);
        self.release_pty();
        let _ = self.stop.shutdown(Shutdown::Both);
    }

    fn release_pty(&self) {
        self.stop_pty_input();
        #[cfg(target_os = "macos")]
        self.codex_claims.unregister(self.pid, &self.id);
        lock(&self.master).take();
    }

    pub(crate) fn signal_shell(&self, signal: libc::c_int) {
        if !*lock(&self.shell_exited) {
            unsafe { libc::kill(self.pid, signal) };
        }
    }

    pub(crate) fn shell_has_exited(&self) -> bool {
        *lock(&self.shell_exited)
    }

    fn reap_shell(&self, mut child: Child) -> io::Result<std::process::ExitStatus> {
        let mut status = mem::MaybeUninit::<libc::siginfo_t>::uninit();
        let observed_exit = loop {
            if unsafe {
                libc::waitid(
                    libc::P_PID,
                    child.id() as _,
                    status.as_mut_ptr(),
                    libc::WEXITED | libc::WNOWAIT,
                )
            } == 0
            {
                break Ok(());
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                break Err(error);
            }
        };
        let mut exited = lock(&self.shell_exited);
        let result = observed_exit.and_then(|()| child.wait());
        *exited = true;
        result
    }

    fn wait_loop(&self, events: &SessionEventHandler<'_>, child: Child) {
        let status = match self.reap_shell(child) {
            Ok(status) => status,
            Err(error) => {
                self.release_pty();
                eprintln!("fief-host: waiting for session {} failed: {error}", self.id);
                return;
            }
        };
        let Some(exit) = status
            .code()
            .map(ExitInfo::Code)
            .or_else(|| status.signal().map(ExitInfo::Signal))
        else {
            self.release_pty();
            return;
        };
        if exit == ExitInfo::Code(0) || self.typed.load(Ordering::Acquire) {
            events(SessionEvent::Remove(self));
            return;
        }
        self.release_pty();
        if self.record_exit(exit) {
            events(SessionEvent::Changed(self));
        }
    }
}
