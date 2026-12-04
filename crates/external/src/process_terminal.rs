use std::{
    ffi::{CStr, OsStr},
    fs::{self, OpenOptions},
    io,
    mem::MaybeUninit,
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
        },
    },
    path::PathBuf,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProcessTerminal {
    pub pid: i32,
    pub device: u64,
    pub foreground_group: Option<i32>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct InputMode {
    pub canonical: bool,
    pub cr_to_nl: bool,
    pub nl_to_cr: bool,
}

pub fn input_mode(terminal: &impl AsRawFd) -> io::Result<InputMode> {
    let mut termios = MaybeUninit::<libc::termios>::uninit();
    if unsafe { libc::tcgetattr(terminal.as_raw_fd(), termios.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let termios = unsafe { termios.assume_init() };
    Ok(InputMode {
        canonical: termios.c_lflag & libc::ICANON != 0,
        cr_to_nl: termios.c_iflag & libc::ICRNL != 0,
        nl_to_cr: termios.c_iflag & libc::INLCR != 0,
    })
}

pub fn device_input_mode(device: u64) -> io::Result<InputMode> {
    let terminal = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(terminal_device_path(device)?)?;
    let metadata = terminal.metadata()?;
    if !metadata.file_type().is_char_device() || metadata.rdev() != device {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "terminal path does not match the device number",
        ));
    }
    input_mode(&terminal)
}

#[cfg(target_os = "macos")]
fn terminal_device_path(device: u64) -> io::Result<PathBuf> {
    unsafe extern "C" {
        fn devname_r(
            device: libc::dev_t,
            mode: libc::mode_t,
            buffer: *mut libc::c_char,
            len: libc::c_int,
        ) -> *mut libc::c_char;
    }

    let mut name = [0; libc::MAXPATHLEN as usize];
    let result = unsafe {
        devname_r(
            device as libc::dev_t,
            libc::S_IFCHR,
            name.as_mut_ptr().cast(),
            name.len() as libc::c_int,
        )
    };
    if result.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "terminal device has no name",
        ));
    }
    let name = CStr::from_bytes_until_nul(&name).map_err(io::Error::other)?;
    Ok(PathBuf::from("/dev").join(OsStr::from_bytes(name.to_bytes())))
}

#[cfg(target_os = "linux")]
fn terminal_device_path(device: u64) -> io::Result<PathBuf> {
    const UNIX98_PTY_SLAVE_MAJOR: u32 = 136;
    if libc::major(device) != UNIX98_PTY_SLAVE_MAJOR {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "terminal device is not a Unix98 PTY slave",
        ));
    }
    Ok(PathBuf::from("/dev/pts").join(libc::minor(device).to_string()))
}

pub fn pty_device(master: &impl AsRawFd) -> Option<u64> {
    let mut name = [0; 128];
    #[cfg(target_os = "macos")]
    let result = unsafe {
        libc::ioctl(
            master.as_raw_fd(),
            libc::TIOCPTYGNAME as _,
            name.as_mut_ptr(),
        )
    };
    #[cfg(target_os = "linux")]
    let result =
        unsafe { libc::ptsname_r(master.as_raw_fd(), name.as_mut_ptr().cast(), name.len()) };
    if result != 0 {
        return None;
    }
    let name = CStr::from_bytes_until_nul(&name).ok()?;
    Some(
        fs::metadata(OsStr::from_bytes(name.to_bytes()))
            .ok()?
            .rdev(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use crate::linux_process as process;
    #[cfg(target_os = "macos")]
    use crate::macos_process as process;
    use std::{
        io::Write,
        os::{
            fd::{FromRawFd, OwnedFd},
            unix::process::CommandExt,
        },
        path::Path,
        process::{Command, Stdio},
        ptr, thread,
        time::{Duration, Instant},
    };

    fn open_pty() -> (OwnedFd, OwnedFd) {
        let mut master = -1;
        let mut slave = -1;
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        assert_eq!(opened, 0);
        unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) }
    }

    #[test]
    fn reads_canonical_and_raw_input_modes_by_pty_device() {
        let (master, slave) = open_pty();
        let device = pty_device(&master).unwrap();
        let mut mode = MaybeUninit::<libc::termios>::uninit();
        let fd = slave.as_raw_fd();
        assert_eq!(unsafe { libc::tcgetattr(fd, mode.as_mut_ptr()) }, 0);
        let mut mode = unsafe { mode.assume_init() };
        mode.c_lflag |= libc::ICANON;
        mode.c_iflag = (mode.c_iflag | libc::ICRNL) & !libc::INLCR;
        assert_eq!(unsafe { libc::tcsetattr(fd, libc::TCSANOW, &mode) }, 0);
        assert_eq!(
            device_input_mode(device).unwrap(),
            InputMode {
                canonical: true,
                cr_to_nl: true,
                nl_to_cr: false,
            }
        );

        unsafe { libc::cfmakeraw(&mut mode) };
        assert_eq!(unsafe { libc::tcsetattr(fd, libc::TCSANOW, &mode) }, 0);
        assert_eq!(
            device_input_mode(device).unwrap(),
            InputMode {
                canonical: false,
                cr_to_nl: false,
                nl_to_cr: false,
            }
        );
    }

    #[test]
    fn script_child_reports_its_terminal_and_foreground_group() {
        let (master, _slave) = open_pty();
        let outer_device = pty_device(&master).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let mut command = Command::new("/usr/bin/script");
        #[cfg(target_os = "macos")]
        command.args(["-q", "/dev/null", "/bin/sh", "-i"]);
        #[cfg(target_os = "linux")]
        command.args(["-q", "-c", "exec /bin/sh -i", "/dev/null"]);
        let mut script = command
            .arg0("zsh")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("SHELL", "/bin/sh")
            .current_dir(directory.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let wrapper = script.id() as i32;
        let mut input = script.stdin.take().unwrap();
        writeln!(
            input,
            "/bin/sh -c 'echo $$ > job; read -r line'; echo $$ > idle"
        )
        .unwrap();
        let job = await_pid(&directory.path().join("job"));
        let busy = process::child_terminals(wrapper);
        let executable = process::process_executable(wrapper);
        writeln!(input).unwrap();
        let shell = await_pid(&directory.path().join("idle"));
        let idle = process::child_terminals(wrapper);
        let refreshed = shell.and_then(|pid| process::child_terminal(wrapper, pid));
        writeln!(input, "exit").unwrap();
        drop(input);
        assert!(script.wait().unwrap().success());

        assert_eq!(
            executable,
            Some(fs::canonicalize("/usr/bin/script").unwrap())
        );
        let busy = busy.unwrap();
        let idle = idle.unwrap();
        let [busy] = busy.as_slice() else {
            panic!("expected one child terminal: {busy:?}")
        };
        let [idle] = idle.as_slice() else {
            panic!("expected one child terminal: {idle:?}")
        };
        assert_ne!(idle.device, outer_device);
        assert_eq!(busy.device, idle.device);
        assert_eq!(Some(busy.pid), shell);
        assert_eq!(busy.foreground_group, Some(job.unwrap()));
        assert_eq!(idle.foreground_group, shell);
        assert_eq!(refreshed, Some(*idle));
    }

    fn await_pid(path: &Path) -> Option<i32> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(value) = fs::read_to_string(path)
                && let Ok(pid) = value.trim().parse()
            {
                return Some(pid);
            }
            thread::sleep(Duration::from_millis(10));
        }
        None
    }
}
