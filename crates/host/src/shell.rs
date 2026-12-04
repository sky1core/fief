#[cfg(target_os = "macos")]
use fief_external::macos_login_session::{ssh_auth_sock, user_temp_dir};
use fief_external::{
    login_account::LoginAccount,
    macos_locale::system_locale,
    unix_command::{login_shell_argument, program_name},
};
use std::{ffi::OsString, io, os::unix::ffi::OsStrExt, path::PathBuf};

const DEFAULT_LANG: &str = "en_US.UTF-8";

/// The program started in every new session, with the environment it receives before
/// the terminal variable setup changes it.
pub struct Shell {
    pub(super) program: PathBuf,
    pub(super) arg0: OsString,
    pub(super) args: Vec<OsString>,
    pub(super) env: Vec<(OsString, OsString)>,
}

impl Shell {
    pub(crate) fn login(account: LoginAccount) -> io::Result<Shell> {
        let LoginAccount {
            home,
            name: user,
            shell: program,
        } = account;
        let name = program.file_name().ok_or_else(|| {
            io::Error::other(format!(
                "login shell has no file name: {}",
                program.display()
            ))
        })?;
        let arg0 = login_shell_argument(name);
        let env = vec![
            ("HOME".into(), home.into_os_string()),
            ("USER".into(), user.clone()),
            ("LOGNAME".into(), user),
            ("SHELL".into(), program.clone().into_os_string()),
            ("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin".into()),
            (
                "LANG".into(),
                system_locale()
                    .unwrap_or_else(|| DEFAULT_LANG.to_owned())
                    .into(),
            ),
            #[cfg(target_os = "macos")]
            ("TMPDIR".into(), user_temp_dir()?),
        ];
        #[cfg(target_os = "macos")]
        let env = if let Some(socket) = ssh_auth_sock()? {
            let mut env = env;
            env.push(("SSH_AUTH_SOCK".into(), socket));
            env
        } else {
            env
        };
        Ok(Shell {
            program,
            arg0,
            args: Vec::new(),
            env,
        })
    }

    /// `program` with `args`, receiving `env` as changed by the terminal variable setup.
    pub fn new(
        program: impl Into<PathBuf>,
        args: Vec<OsString>,
        env: Vec<(OsString, OsString)>,
    ) -> Shell {
        let program = program.into();
        Shell {
            arg0: program.clone().into_os_string(),
            program,
            args,
            env,
        }
    }

    pub fn name(&self) -> Option<String> {
        program_name(self.arg0.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_environment_contains_only_account_and_login_session_values() {
        use std::collections::BTreeMap;

        use fief_external::login_account::login_account;

        let shell = Shell::login(login_account().unwrap()).unwrap();
        let account = login_account().unwrap();
        assert_eq!(shell.program, account.shell);
        let mut expected = BTreeMap::from([
            ("HOME", account.home.into_os_string()),
            ("USER", account.name.clone()),
            ("LOGNAME", account.name),
            ("SHELL", account.shell.into_os_string()),
            ("PATH", "/usr/bin:/bin:/usr/sbin:/sbin".into()),
        ]);
        expected.insert(
            "LANG",
            system_locale()
                .unwrap_or_else(|| "en_US.UTF-8".to_owned())
                .into(),
        );
        #[cfg(target_os = "macos")]
        {
            let read = |program, args: &[&str]| {
                let output = std::process::Command::new(program)
                    .args(args)
                    .env_clear()
                    .output()
                    .unwrap();
                assert!(output.status.success());
                let bytes = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
                std::ffi::OsStr::from_bytes(bytes).to_owned()
            };
            expected.insert(
                "TMPDIR",
                read("/usr/bin/getconf", &["DARWIN_USER_TEMP_DIR"]),
            );
            let socket = read("/bin/launchctl", &["getenv", "SSH_AUTH_SOCK"]);
            if !socket.is_empty() {
                expected.insert("SSH_AUTH_SOCK", socket);
            }
        }
        assert_eq!(shell.env.len(), expected.len());
        let actual: BTreeMap<_, _> = shell
            .env
            .iter()
            .map(|(key, value)| (key.to_str().unwrap(), value.clone()))
            .collect();
        assert_eq!(actual, expected);
    }
}
