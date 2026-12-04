use crate::process_terminal::ProcessTerminal;
use std::{
    ffi::{CStr, OsStr, OsString},
    io,
    mem::MaybeUninit,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::PathBuf,
    ptr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub fn watch_exec(pid: u32) -> io::Result<OwnedFd> {
    let fd = unsafe { libc::kqueue() };
    check(fd)?;
    let watch = unsafe { OwnedFd::from_raw_fd(fd) };
    check(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) })?;
    let event = libc::kevent {
        ident: pid as _,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD | libc::EV_ONESHOT,
        fflags: libc::NOTE_EXEC,
        data: 0,
        udata: ptr::null_mut(),
    };
    check(unsafe { libc::kevent(fd, &event, 1, ptr::null_mut(), 0, ptr::null()) })?;
    Ok(watch)
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(crate) struct Process {
    pub(crate) pid: i32,
    pub(crate) ppid: i32,
    pub(crate) group: i32,
    pub(crate) euid: u32,
    pub(crate) did_exec: bool,
    pub(crate) started_unix_us: u64,
    pub(crate) command: String,
}

impl Process {
    pub(crate) fn started_at(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_micros(self.started_unix_us)
    }
}

pub(crate) struct Execution {
    pid: i32,
    group: i32,
    started_at: SystemTime,
    exec: OwnedFd,
}

impl Execution {
    pub(crate) fn watch(pid: i32, group: i32, started_at: SystemTime) -> Option<Self> {
        Some(Self {
            pid,
            group,
            started_at,
            exec: watch_exec(pid as u32).ok()?,
        })
    }

    pub(crate) fn matches(&self, pid: i32, group: i32, started_at: SystemTime) -> bool {
        if (pid, group, started_at) != (self.pid, self.group, self.started_at) {
            return false;
        }
        let mut fd = libc::pollfd {
            fd: self.exec.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe { libc::poll(&mut fd, 1, 0) == 0 }
    }
}

pub struct ProcessIdentity {
    pid: i32,
    started_unix_us: u64,
}

impl From<&Process> for ProcessIdentity {
    fn from(process: &Process) -> Self {
        Self {
            pid: process.pid,
            started_unix_us: process.started_unix_us,
        }
    }
}

impl ProcessIdentity {
    pub fn force_kill(&self) {
        if self.running_name().is_some() {
            unsafe { libc::kill(self.pid, libc::SIGKILL) };
        }
    }

    pub fn running_name(&self) -> Option<String> {
        let process = process(self.pid)?;
        (process.started_unix_us == self.started_unix_us).then_some(process.command)
    }
}

const KINFO_PROC_SIZE: usize = 648;
const KINFO_PROC_START_SECONDS: usize = 0;
const KINFO_PROC_START_MICROS: usize = 8;
const KINFO_PROC_FLAGS: usize = 32;
const KINFO_PROC_STAT: usize = 36;
const KINFO_PROC_PID: usize = 40;
const KINFO_PROC_COMM: std::ops::Range<usize> = 243..260;
const KINFO_PROC_EUID: usize = 420;
const KINFO_PROC_PPID: usize = 560;
const KINFO_PROC_PGID: usize = 564;
const KINFO_PROC_TDEV: usize = 572;
const KINFO_PROC_TPGID: usize = 576;
const P_CONTROLT: u32 = 0x00000002;
const P_EXEC: u32 = 0x00004000;
const ZOMBIE: u8 = 5;

pub(crate) fn group_processes(group: i32) -> Option<Vec<Process>> {
    kernel_processes(&[libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PGRP, group])
}

pub(crate) fn processes() -> Option<Vec<Process>> {
    kernel_processes(&[libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_ALL])
}

fn process(pid: i32) -> Option<Process> {
    kernel_processes(&[libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid])?
        .into_iter()
        .next()
}

pub fn process_executable(pid: i32) -> Option<PathBuf> {
    let mut path = [0; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let size = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
    (size > 0).then_some(())?;
    let path = CStr::from_bytes_until_nul(&path).ok()?;
    Some(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
}

pub fn child_terminals(parent: i32) -> Option<Vec<ProcessTerminal>> {
    const PROC_PPID_ONLY: u32 = 6;
    Some(
        listed_pids(PROC_PPID_ONLY, parent as u32)?
            .into_iter()
            .filter_map(|pid| child_terminal(parent, pid))
            .collect(),
    )
}

pub fn child_terminal(parent: i32, pid: i32) -> Option<ProcessTerminal> {
    let mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    let terminal = kernel_entries(&mib, |entry| {
        let bytes = |at: usize| -> [u8; 4] { entry[at..at + 4].try_into().unwrap() };
        let flags = u32::from_ne_bytes(bytes(KINFO_PROC_FLAGS));
        let device = u32::from_ne_bytes(bytes(KINFO_PROC_TDEV));
        if entry[KINFO_PROC_STAT] == ZOMBIE
            || i32::from_ne_bytes(bytes(KINFO_PROC_PPID)) != parent
            || flags & P_CONTROLT == 0
            || device == u32::MAX
        {
            return None;
        }
        let foreground_group = i32::from_ne_bytes(bytes(KINFO_PROC_TPGID));
        Some(ProcessTerminal {
            pid,
            device: u64::from(device),
            foreground_group: (foreground_group > 0).then_some(foreground_group),
        })
    })?
    .into_iter()
    .next()?;
    (session_id(pid) == Some(pid)).then_some(terminal)
}

pub(crate) struct UserProcess {
    pub(crate) pid: i32,
    pub(crate) group: i32,
    pub(crate) has_controlling_terminal: bool,
    pub(crate) started_at: SystemTime,
}

pub(crate) fn session_id(pid: i32) -> Option<i32> {
    let session = unsafe { libc::getsid(pid) };
    (session > 0).then_some(session)
}

const PROC_FLAG_CONTROLT: u32 = 0x80;

pub(crate) fn user_processes(euid: u32, command: &str) -> Option<Vec<UserProcess>> {
    let mib = [
        libc::CTL_KERN,
        libc::KERN_PROC,
        libc::KERN_PROC_UID,
        euid as i32,
    ];
    let candidates = kernel_entries(&mib, |entry| {
        let name = CStr::from_bytes_until_nul(&entry[KINFO_PROC_COMM])
            .ok()?
            .to_bytes();
        let name = &name[..name.len().min(libc::MAXCOMLEN - 1)];
        (name == command.as_bytes() && entry[KINFO_PROC_STAT] != ZOMBIE).then(|| {
            i32::from_ne_bytes(
                entry[KINFO_PROC_PID..KINFO_PROC_PID + 4]
                    .try_into()
                    .unwrap(),
            )
        })
    })?;
    Some(
        candidates
            .into_iter()
            .filter_map(|pid| user_process(pid, euid, Some(command)))
            .collect(),
    )
}

fn listed_pids(kind: u32, argument: u32) -> Option<Vec<i32>> {
    let list = |buffer, size| unsafe { libc::proc_listpids(kind, argument, buffer, size) };
    let bytes = list(ptr::null_mut(), 0);
    if bytes <= 0 {
        return None;
    }
    let pid_size = size_of::<libc::pid_t>() as i32;
    let mut capacity = bytes / pid_size + 16;
    loop {
        let mut pids = vec![0; capacity as usize];
        let size = capacity.checked_mul(pid_size)?;
        let written = list(pids.as_mut_ptr().cast(), size);
        if written < 0 || written > size || written % pid_size != 0 {
            return None;
        }
        if written < size {
            pids.truncate((written / pid_size) as usize);
            return Some(pids);
        }
        capacity = capacity.checked_mul(2)?;
    }
}

pub(crate) fn process_for_user(pid: i32, euid: u32) -> Option<UserProcess> {
    user_process(pid, euid, None)
}

fn user_process(pid: i32, euid: u32, command: Option<&str>) -> Option<UserProcess> {
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    let info = unsafe { info.assume_init() };
    let name = info.pbi_comm.map(|byte| byte as u8);
    (info.pbi_uid == euid
        && info.pbi_status != u32::from(ZOMBIE)
        && command.is_none_or(|command| {
            CStr::from_bytes_until_nul(&name)
                .is_ok_and(|name| name.to_bytes() == command.as_bytes())
        }))
    .then_some(UserProcess {
        pid,
        group: info.pbi_pgid as i32,
        has_controlling_terminal: info.pbi_flags & PROC_FLAG_CONTROLT != 0
            && info.e_tdev != u32::MAX,
        started_at: UNIX_EPOCH
            + Duration::from_secs(info.pbi_start_tvsec)
            + Duration::from_micros(info.pbi_start_tvusec),
    })
}

const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;

const FWRITE: u32 = 0x2;

#[repr(C)]
struct ProcFileInfo {
    open_flags: u32,
    status: u32,
    offset: libc::off_t,
    file_type: i32,
    guard_flags: u32,
}

#[repr(C)]
struct VnodeFdInfoWithPath {
    file: ProcFileInfo,
    vnode: libc::vnode_info_path,
}

pub(crate) fn writable_files(pid: i32) -> Option<impl Iterator<Item = PathBuf>> {
    Some(
        file_descriptors(pid)?
            .into_iter()
            .filter(|fd| fd.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32)
            .filter_map(move |fd| regular_file_path_open_for_writing(pid, fd.proc_fd)),
    )
}

fn file_descriptors(pid: i32) -> Option<Vec<libc::proc_fdinfo>> {
    let list =
        |buffer, size| unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, buffer, size) };
    let mut capacity = 64i32;
    loop {
        let mut fds = Vec::<libc::proc_fdinfo>::with_capacity(capacity as usize);
        let size = capacity.checked_mul(libc::PROC_PIDLISTFD_SIZE)?;
        let written = list(fds.as_mut_ptr().cast(), size);
        if written <= 0 || written > size {
            return None;
        }
        if written < size {
            unsafe { fds.set_len((written / libc::PROC_PIDLISTFD_SIZE) as usize) };
            return Some(fds);
        }
        capacity = capacity.checked_mul(2)?;
    }
}

fn regular_file_path_open_for_writing(pid: i32, fd: i32) -> Option<PathBuf> {
    let mut info = MaybeUninit::<VnodeFdInfoWithPath>::zeroed();
    let size = size_of::<VnodeFdInfoWithPath>() as libc::c_int;
    let written = unsafe {
        libc::proc_pidfdinfo(
            pid,
            fd,
            PROC_PIDFDVNODEPATHINFO,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    let info = unsafe { info.assume_init() };
    if info.file.open_flags & FWRITE == 0
        || info.vnode.vip_vi.vi_stat.vst_mode & libc::S_IFMT != libc::S_IFREG
    {
        return None;
    }
    vnode_path(&info.vnode)
}

fn kernel_processes(mib: &[libc::c_int]) -> Option<Vec<Process>> {
    kernel_entries(mib, kernel_process)
}

fn kernel_entries<T>(
    mib: &[libc::c_int],
    mut parse: impl FnMut(&[u8]) -> Option<T>,
) -> Option<Vec<T>> {
    let mut size: libc::size_t = 0;
    let sysctl = |buffer: *mut libc::c_void, size: &mut libc::size_t| unsafe {
        libc::sysctl(
            mib.as_ptr().cast_mut(),
            mib.len() as libc::c_uint,
            buffer,
            size,
            std::ptr::null_mut(),
            0,
        )
    };
    if sysctl(std::ptr::null_mut(), &mut size) != 0 {
        return None;
    }
    let mut buffer = vec![0u8; size];
    if sysctl(buffer.as_mut_ptr().cast(), &mut size) != 0 || !size.is_multiple_of(KINFO_PROC_SIZE) {
        return None;
    }
    let (entries, _) = buffer[..size].as_chunks::<KINFO_PROC_SIZE>();
    Some(entries.iter().filter_map(|entry| parse(entry)).collect())
}

fn kernel_process(entry: &[u8]) -> Option<Process> {
    if entry[KINFO_PROC_STAT] == ZOMBIE {
        return None;
    }
    let bytes = |at: usize| -> [u8; 4] { entry[at..at + 4].try_into().unwrap() };
    let seconds = i64::from_ne_bytes(
        entry[KINFO_PROC_START_SECONDS..KINFO_PROC_START_SECONDS + 8]
            .try_into()
            .unwrap(),
    );
    let micros = i32::from_ne_bytes(bytes(KINFO_PROC_START_MICROS));
    let command = &entry[KINFO_PROC_COMM];
    let command = &command[..command.iter().position(|&byte| byte == 0)?];
    Some(Process {
        pid: i32::from_ne_bytes(bytes(KINFO_PROC_PID)),
        ppid: i32::from_ne_bytes(bytes(KINFO_PROC_PPID)),
        group: i32::from_ne_bytes(bytes(KINFO_PROC_PGID)),
        euid: u32::from_ne_bytes(bytes(KINFO_PROC_EUID)),
        did_exec: u32::from_ne_bytes(bytes(KINFO_PROC_FLAGS)) & P_EXEC != 0,
        started_unix_us: u64::try_from(seconds).ok()? * 1_000_000 + u64::try_from(micros).ok()?,
        command: String::from_utf8_lossy(command).into_owned(),
    })
}

pub(crate) struct Invocation {
    pub(crate) argv: Vec<OsString>,
    pub(crate) env: Vec<OsString>,
}

impl Invocation {
    pub(crate) fn var(&self, name: &str) -> Option<&OsStr> {
        self.env.iter().find_map(|entry| {
            let entry = entry.as_bytes();
            let value = entry.strip_prefix(name.as_bytes())?.strip_prefix(b"=")?;
            Some(OsStr::from_bytes(value))
        })
    }
}

pub(crate) fn invocation(pid: i32) -> Option<Invocation> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 0;
    let probe = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if probe != 0 || size <= size_of::<libc::c_int>() {
        return None;
    }
    let mut buffer = vec![0u8; size];
    let read = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if read != 0 || size <= size_of::<libc::c_int>() {
        return None;
    }
    let argc = libc::c_int::from_ne_bytes(buffer[..size_of::<libc::c_int>()].try_into().ok()?);
    let rest = &buffer[size_of::<libc::c_int>()..size];
    let after_path = rest.iter().position(|&byte| byte == 0)?;
    let strings = &rest[after_path..];
    let start = strings.iter().position(|&byte| byte != 0)?;
    let mut words = strings[start..]
        .split(|&byte| byte == 0)
        .map(|word| OsStr::from_bytes(word).to_owned());
    let argv: Vec<OsString> = words.by_ref().take(usize::try_from(argc).ok()?).collect();
    if argv.is_empty() || argv.len() != argc as usize {
        return None;
    }
    let env = words.take_while(|word| !word.is_empty()).collect();
    Some(Invocation { argv, env })
}

pub fn process_cwd(pid: i32) -> Option<PathBuf> {
    let mut info = MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
    let size = size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    let info = unsafe { info.assume_init() };
    vnode_path(&info.pvi_cdir)
}

fn vnode_path(info: &libc::vnode_info_path) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let path: Vec<u8> = info
        .vip_path
        .as_flattened()
        .iter()
        .take_while(|&&byte| byte != 0)
        .map(|&byte| byte as u8)
        .collect();
    (!path.is_empty()).then(|| PathBuf::from(OsString::from_vec(path)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unix_command::program_name;
    use std::{
        os::unix::process::CommandExt,
        process::{Command, Stdio},
    };

    fn now_us() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_micros() as u64
    }

    #[test]
    fn kernel_entries_carry_the_process_identity_and_start_time() {
        let before = now_us();
        let mut child = Command::new("/bin/sleep")
            .arg0("/usr/local/bin/my-agent")
            .arg("5")
            .spawn()
            .unwrap();
        let after = now_us();
        let pid = child.id() as i32;
        let found = process(pid);
        let listed = user_processes(unsafe { libc::geteuid() }, "sleep");
        let invocation = invocation(pid);
        let group = group_processes(unsafe { libc::getpgrp() }).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();

        let found = found.unwrap();
        assert_eq!(found.pid, pid);
        assert_eq!(found.ppid, std::process::id() as i32);
        assert_eq!(found.group, unsafe { libc::getpgrp() });
        assert_eq!(found.euid, unsafe { libc::geteuid() });
        assert!(found.did_exec);
        assert_eq!(found.command, "sleep");
        assert!((before..=after).contains(&found.started_unix_us));
        let listed = listed.unwrap();
        let listed = listed.iter().find(|process| process.pid == pid).unwrap();
        assert_eq!(
            listed
                .started_at
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_micros(),
            u128::from(found.started_unix_us)
        );
        assert!(group.iter().any(|process| process.pid == pid));

        let invocation = invocation.unwrap();
        assert_eq!(invocation.argv, ["/usr/local/bin/my-agent", "5"]);
        assert_eq!(
            program_name(invocation.argv[0].as_bytes()).as_deref(),
            Some("my-agent")
        );
        let own = super::invocation(std::process::id() as i32).unwrap();
        assert_eq!(own.var("PATH"), std::env::var_os("PATH").as_deref());
        assert_eq!(own.var("PAT"), None);
    }

    #[test]
    fn processes_of_another_user_carry_their_kernel_command_name() {
        let mut child = Command::new("/usr/bin/top")
            .args(["-l", "2", "-s", "1"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let found = process(child.id() as i32);
        child.wait().unwrap();
        let found = found.unwrap();
        assert_eq!((found.euid, found.command.as_str()), (0, "top"));
    }

    #[test]
    fn group_members_leave_out_exited_processes() {
        let mut child = Command::new("/usr/bin/true")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let mut info = MaybeUninit::<libc::siginfo_t>::uninit();
        let waited = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        let members = group_processes(pid);
        child.wait().unwrap();
        assert_eq!(waited, 0);
        assert!(members.unwrap().is_empty());
    }
}
