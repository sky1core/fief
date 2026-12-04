use crate::shell::Shell;
use fief_core::protocol::{GridSize, Resume};
#[cfg(target_os = "macos")]
use fief_external::macos_process::watch_exec;
use fief_external::{
    process_terminal::{self, InputMode},
    shell_integration::{ShellHooks, ShellIntegration},
    terminal,
};
use std::{
    fs::{self, File},
    io,
    mem::MaybeUninit,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{fs::PermissionsExt, net::UnixStream, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command},
    ptr,
    sync::{Mutex, PoisonError},
    time::Instant,
};

/// Serializes PTY creation and fork so no other spawned child can inherit a PTY descriptor
/// before it is marked close-on-exec.
static SPAWN: Mutex<()> = Mutex::new(());

pub(crate) struct Pty {
    pub(crate) master: File,
    pub(crate) child: Child,
    pub(crate) exec_watch: Option<OwnedFd>,
    pub(crate) shell_hooks: Option<ShellHooks>,
    pub(crate) cwd: PathBuf,
    pub(crate) shell_executable: Option<PathBuf>,
}

pub(crate) fn spawn(
    shell: &Shell,
    cwd: &Path,
    size: GridSize,
    integration: Option<&ShellIntegration>,
    shell_name: &str,
    restore: Option<&Resume>,
) -> io::Result<Pty> {
    let cwd = working_directory(cwd)?;
    let _spawning = SPAWN.lock().unwrap_or_else(PoisonError::into_inner);
    let (master, slave) = open(size)?;
    let mut command = Command::new(&shell.program);
    command
        .arg0(&shell.arg0)
        .env_clear()
        .envs(shell.env.iter().map(|(key, value)| (key, value)))
        .current_dir(&cwd)
        .stdin(slave.try_clone()?)
        .stdout(slave.try_clone()?)
        .stderr(slave);
    terminal::configure_command(&mut command, "fief", env!("CARGO_PKG_VERSION"));
    let shell_hooks = match integration {
        Some(integration) => {
            integration.prepare(&mut command, shell_name, &shell.arg0, &shell.args, restore)?
        }
        None => None,
    };
    let shell_executable = shell_hooks
        .as_ref()
        .and_then(|_| shell_executable(shell, &cwd));
    command.args(&shell.args);
    let setup = || {
        unsafe {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            for signal in [
                libc::SIGCHLD,
                libc::SIGHUP,
                libc::SIGINT,
                libc::SIGQUIT,
                libc::SIGTERM,
                libc::SIGALRM,
                libc::SIGPIPE,
            ] {
                libc::signal(signal, libc::SIG_DFL);
            }
        }
        Ok(())
    };
    unsafe { command.pre_exec(setup) };
    let child = command.spawn().map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("cannot start {}: {error}", shell.program.display()),
        )
    })?;
    #[cfg(target_os = "macos")]
    let exec_watch = if shell_hooks.is_some() {
        match watch_exec(child.id()) {
            Ok(watch) => Some(watch),
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => None,
            Err(error) => {
                let mut child = child;
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::new(
                    error.kind(),
                    format!("cannot watch the shell for exec: {error}"),
                ));
            }
        }
    } else {
        None
    };
    #[cfg(not(target_os = "macos"))]
    let exec_watch = None;
    Ok(Pty {
        master: File::from(master),
        child,
        exec_watch,
        shell_hooks,
        cwd,
        shell_executable,
    })
}

fn shell_executable(shell: &Shell, cwd: &Path) -> Option<PathBuf> {
    if shell.program.is_absolute() || shell.program.components().count() > 1 {
        return fs::canonicalize(cwd.join(&shell.program)).ok();
    }
    let (_, path) = shell.env.iter().find(|(key, _)| key == "PATH")?;
    std::env::split_paths(path).find_map(|directory| {
        let path = cwd.join(directory).join(&shell.program);
        let metadata = fs::metadata(&path).ok()?;
        (metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
            .then(|| fs::canonicalize(path).ok())
            .flatten()
    })
}

fn working_directory(path: &Path) -> io::Result<PathBuf> {
    let failed = |kind, message: String| io::Error::new(kind, message);
    if !path.is_absolute() {
        return Err(failed(
            io::ErrorKind::InvalidInput,
            format!("working directory is not absolute: {}", path.display()),
        ));
    }
    let metadata = fs::metadata(path).map_err(|error| {
        failed(
            error.kind(),
            format!(
                "working directory {} is not accessible: {error}",
                path.display()
            ),
        )
    })?;
    if !metadata.is_dir() {
        return Err(failed(
            io::ErrorKind::InvalidInput,
            format!("working directory is not a directory: {}", path.display()),
        ));
    }
    fs::canonicalize(path).map_err(|error| {
        failed(
            error.kind(),
            format!(
                "cannot resolve working directory {}: {error}",
                path.display()
            ),
        )
    })
}

fn winsize(size: GridSize) -> libc::winsize {
    libc::winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: size.cols.saturating_mul(size.cell_width),
        ws_ypixel: size.rows.saturating_mul(size.cell_height),
    }
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(crate) fn open(size: GridSize) -> io::Result<(OwnedFd, OwnedFd)> {
    let (mut master, mut slave) = (-1, -1);
    let mut winsize = winsize(size);
    check(unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut winsize,
        )
    })?;
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    for fd in [&master, &slave] {
        check(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) })?;
    }
    let nonblocking: libc::c_int = 1;
    check(unsafe { libc::ioctl(master.as_raw_fd(), libc::FIONBIO, &raw const nonblocking) })?;
    let mut termios = MaybeUninit::<libc::termios>::uninit();
    check(unsafe { libc::tcgetattr(slave.as_raw_fd(), termios.as_mut_ptr()) })?;
    let mut termios = unsafe { termios.assume_init() };
    termios.c_iflag |= libc::IUTF8;
    check(unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &termios) })?;
    Ok((master, slave))
}

pub(crate) fn set_size(master: &File, size: GridSize) -> io::Result<()> {
    let winsize = winsize(size);
    check(unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ as _, &winsize) })
}

pub(crate) enum Ready {
    Output,
    ShellExec,
    Stopped,
    Timeout,
}

pub(crate) fn read_pending(file: &impl AsRawFd) -> bool {
    let mut fd = libc::pollfd {
        fd: file.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let ready = unsafe { libc::poll(&mut fd, 1, 0) };
        if ready >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return ready != 0;
        }
    }
}

pub(crate) fn pending_output_bytes(master: &File) -> io::Result<usize> {
    let mut bytes: libc::c_int = 0;
    #[cfg(target_os = "macos")]
    let request = libc::TIOCOUTQ;
    #[cfg(not(target_os = "macos"))]
    let request = libc::FIONREAD;
    check(unsafe { libc::ioctl(master.as_raw_fd(), request, &mut bytes) })?;
    Ok(bytes as usize)
}

pub(crate) fn wait(
    master: &File,
    stop: &UnixStream,
    exec_watch: Option<&OwnedFd>,
    deadline: Option<Instant>,
) -> io::Result<Ready> {
    let timeout = deadline.map_or(-1, |deadline| {
        let micros = deadline
            .saturating_duration_since(Instant::now())
            .as_micros();
        micros.div_ceil(1000).min(i32::MAX as u128) as libc::c_int
    });
    let poll = |fd: libc::c_int| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let mut fds = [
        poll(master.as_raw_fd()),
        poll(stop.as_raw_fd()),
        poll(exec_watch.map_or(-1, AsRawFd::as_raw_fd)),
    ];
    match unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) } {
        0 => Ok(Ready::Timeout),
        -1 => {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                Ok(Ready::Timeout)
            } else {
                Err(error)
            }
        }
        _ if fds[1].revents != 0 => Ok(Ready::Stopped),
        _ if fds[0].revents & libc::POLLIN != 0 => Ok(Ready::Output),
        _ if fds[2].revents & libc::POLLIN != 0 => Ok(Ready::ShellExec),
        _ => Ok(Ready::Output),
    }
}

pub(crate) fn wait_writable(master: &File, stopped: &UnixStream) -> io::Result<bool> {
    let mut fds = [
        libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        },
        libc::pollfd {
            fd: stopped.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) } >= 0 {
            return Ok(fds[1].revents == 0 && fds[0].revents & libc::POLLOUT != 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

pub(crate) fn foreground_group(master: &File) -> Option<i32> {
    let group = unsafe { libc::tcgetpgrp(master.as_raw_fd()) };
    (group > 0).then_some(group)
}

pub(crate) fn process_exists(pid: i32) -> bool {
    let signaled = unsafe { libc::kill(pid, 0) } == 0;
    signaled || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

pub(crate) fn input_mode(master: &File) -> Option<InputMode> {
    process_terminal::input_mode(master).ok()
}
