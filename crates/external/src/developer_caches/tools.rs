use super::{
    directory,
    files::{DirectoryCache, GoBuildCache},
};
use serde::Deserialize;
use std::{
    env,
    fs::{self, Metadata},
    io::{self, Read, Seek},
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub(super) const QUERY_TIMEOUT: Duration = Duration::from_secs(20);
pub(super) const CLEANUP_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone)]
pub struct CacheTools {
    home: PathBuf,
    search_path: Vec<PathBuf>,
}

impl CacheTools {
    pub fn new(home: PathBuf, search_path: Vec<PathBuf>) -> Self {
        Self { home, search_path }
    }

    pub fn for_account(home: PathBuf) -> Self {
        let search_path = env::var_os("PATH");
        let search_path = search_path
            .iter()
            .flat_map(env::split_paths)
            .filter(|path| path.is_absolute())
            .chain([
                home.join(".cargo/bin"),
                "/opt/homebrew/bin".into(),
                "/usr/local/bin".into(),
                "/usr/local/go/bin".into(),
                "/Applications/Docker.app/Contents/Resources/bin".into(),
            ])
            .collect();
        Self::new(home, search_path)
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub(crate) fn command(&self, name: &str, cwd: &Path) -> Option<Command> {
        let executable = self
            .search_path
            .iter()
            .map(|dir| dir.join(name))
            .find(|path| {
                fs::metadata(path)
                    .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            })?;
        let mut cmd = Command::new(executable);
        cmd.current_dir(cwd)
            .env("HOME", &self.home)
            .env("PATH", env::join_paths(&self.search_path).ok()?);
        Some(cmd)
    }

    pub fn go(&self) -> Option<GoCaches> {
        let output = run(
            go(self)?.args(["env", "-json", "GOCACHE", "GOMODCACHE"]),
            QUERY_TIMEOUT,
        )
        .ok()?
        .success()
        .ok()?;
        let env: GoEnv = serde_json::from_slice(&output).ok()?;
        Some(GoCaches {
            build: GoBuildCache::open(&env.build),
            modules: directory(&env.modules).filter(|path| {
                fs::symlink_metadata(path.join("cache/download")).is_ok_and(|meta| meta.is_dir())
                    && path
                        .join("cache/download")
                        .canonicalize()
                        .is_ok_and(|resolved| resolved == path.join("cache/download"))
            }),
        })
    }

    pub fn clean_go_modules(&self, cache: &DirectoryCache) -> io::Result<bool> {
        let Some(path) = cache.current_go_module_path() else {
            return Ok(false);
        };
        let mut cmd = go(self).ok_or_else(|| io::Error::other("Go is unavailable"))?;
        run(
            cmd.env("GOMODCACHE", path).args(["clean", "-modcache"]),
            CLEANUP_TIMEOUT,
        )?
        .success()?;
        match fs::symlink_metadata(path) {
            Ok(_) => Err(io::Error::other("Go did not remove the module cache")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error),
        }
    }
}

pub(crate) struct CommandOutput {
    pub stdout: Vec<u8>,
    pub error: Option<io::Error>,
}

impl CommandOutput {
    pub fn success(self) -> io::Result<Vec<u8>> {
        self.error.map_or(Ok(self.stdout), Err)
    }
}

pub(crate) fn run(command: &mut Command, timeout: Duration) -> io::Result<CommandOutput> {
    let mut stdout = tempfile::tempfile()?;
    let mut stderr = tempfile::tempfile()?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?)
        .process_group(0)
        .spawn()?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
            result => {
                unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
                child.wait()?;
                break Err(result.err().unwrap_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("{:?} timed out", command.get_program()),
                    )
                }));
            }
        }
    };
    stdout.rewind()?;
    let mut bytes = Vec::new();
    stdout.read_to_end(&mut bytes)?;
    let error = match status {
        Ok(status) if status.success() => None,
        Ok(status) => {
            stderr.rewind()?;
            let mut diagnostics = Vec::new();
            stderr.read_to_end(&mut diagnostics)?;
            let diagnostics = String::from_utf8_lossy(&diagnostics);
            let diagnostics = diagnostics.trim();
            Some(io::Error::other(if diagnostics.is_empty() {
                format!("{:?} exited with {status}", command.get_program())
            } else {
                diagnostics.to_owned()
            }))
        }
        Err(error) => Some(error),
    };
    Ok(CommandOutput {
        stdout: bytes,
        error,
    })
}

fn go(tools: &CacheTools) -> Option<Command> {
    let mut command = tools.command("go", &tools.home)?;
    command
        .env("GOTOOLCHAIN", "local")
        .env("GOTELEMETRY", "off")
        .env("GOWORK", "off")
        .env_remove("GOFLAGS");
    Some(command)
}

pub struct GoCaches {
    pub build: Option<GoBuildCache>,
    pub modules: Option<PathBuf>,
}

#[derive(Deserialize)]
struct GoEnv {
    #[serde(rename = "GOCACHE")]
    build: PathBuf,
    #[serde(rename = "GOMODCACHE")]
    modules: PathBuf,
}

pub(super) fn same_file(left: &Metadata, right: &Metadata) -> bool {
    left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_timeout_returns_partial_output_even_with_a_live_subprocess() {
        let started = Instant::now();
        let output = run(
            Command::new("/bin/sh").args(["-c", "printf before; /bin/sleep 10 & wait"]),
            Duration::from_millis(500),
        )
        .unwrap();
        assert_eq!(output.stdout, b"before");
        assert_eq!(output.error.unwrap().kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
