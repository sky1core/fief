use fief_core::protocol::{Resume, valid_program_name, valid_resume_line};
use std::{
    ffi::{OsStr, OsString},
    fs::{self, OpenOptions, Permissions},
    io::{self, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::Command,
};

const MAX_COMMAND_BYTES: usize = 16 * 1024;
const MAX_ENCODED_COMMAND_BYTES: usize = 2 * MAX_COMMAND_BYTES;
pub(crate) const MAX_SEQUENCE_BYTES: usize =
    crate::terminal::MAX_SEQUENCE_BYTES + 2 * MAX_ENCODED_COMMAND_BYTES;
pub(crate) const REPORT_PREFIX: &[u8] = b"7502;";

pub struct ShellIntegration(PathBuf);

impl ShellIntegration {
    pub fn install(dir: &Path) -> io::Result<Option<Self>> {
        if cfg!(target_os = "macos") {
            install_hooks(dir).map(|path| Some(Self(path)))
        } else {
            Ok(None)
        }
    }

    pub fn prepare(
        &self,
        command: &mut Command,
        shell_name: &str,
        arg0: &OsStr,
        args: &[OsString],
        restore: Option<&Resume>,
    ) -> io::Result<Option<ShellHooks>> {
        for key in [
            "FIEF_SHELL_NONCE",
            "FIEF_ZSH_ZDOTDIR",
            "FIEF_ZSH_RESTORE_LINE",
            "FIEF_BASH_ENV",
            "FIEF_BASH_ORIGINAL_ENV",
            "FIEF_BASH_ORIGINAL_HISTFILE",
            "FIEF_BASH_ORIGINAL_PROMPT_COMMAND",
        ] {
            command.env_remove(key);
        }
        if matches!(shell_name, "bash" | "fish")
            && !args.iter().all(|arg| {
                matches!(arg.to_str(), Some("-i" | "-l" | "-li" | "-il" | "--login"))
                    || (shell_name == "fish"
                        && matches!(arg.to_str(), Some("--interactive" | "--private" | "-P")))
            })
        {
            return Ok(None);
        }

        let report_key = uuid::Uuid::new_v4().simple().to_string();
        let script = match shell_name {
            "zsh" => {
                if let Some(original) = command_env(command, "ZDOTDIR") {
                    command.env("FIEF_ZSH_ZDOTDIR", original);
                }
                command
                    .env("ZDOTDIR", self.0.join("zsh"))
                    .env("FIEF_SHELL_NONCE", &report_key);
                if let Some(restore) = restore.filter(|restore| restore.line.contains(['\n', '\t']))
                {
                    command.env("FIEF_ZSH_RESTORE_LINE", &restore.line);
                }
                return Ok(Some(ShellHooks {
                    report_key,
                    restore: MultilineRestore::Shell,
                    _script: None,
                }));
            }
            "bash"
                if command_env(command, "POSIXLY_CORRECT").is_none()
                    && !bash_option(command, "SHELLOPTS", b"posix") =>
            {
                let login = arg0.as_bytes().starts_with(b"-")
                    || args
                        .iter()
                        .any(|arg| matches!(arg.to_str(), Some("-l" | "-il" | "-li" | "--login")));
                let apple_login = login
                    && fs::canonicalize(command.get_program())
                        .is_ok_and(|program| program == Path::new("/bin/bash"));
                let mut body = format!("\\builtin export -n _fief_nonce={report_key}\n");
                if login {
                    if apple_login {
                        for (key, saved) in [
                            ("HISTFILE", "FIEF_BASH_ORIGINAL_HISTFILE"),
                            ("PROMPT_COMMAND", "FIEF_BASH_ORIGINAL_PROMPT_COMMAND"),
                        ] {
                            if let Some(original) = command_env(command, key) {
                                command.env(saved, original);
                            }
                        }
                        command.arg("--noprofile").env("HISTFILE", "").env(
                            "PROMPT_COMMAND",
                            r#"\builtin source "$FIEF_BASH_ENV"; \builtin eval "$PROMPT_COMMAND""#,
                        );
                        body.push_str(include_str!("bash_apple_login"));
                        for key in ["HISTSIZE", "HISTFILESIZE"] {
                            if command_env(command, key).is_none() {
                                body.push_str(&format!("\\builtin unset {key}\n"));
                            }
                        }
                    } else {
                        if let Some(original) = command_env(command, "ENV") {
                            command.env("FIEF_BASH_ORIGINAL_ENV", original);
                        }
                        command.arg("--posix").env("ENV", "${FIEF_BASH_ENV}");
                        body.push_str(include_str!("bash_login_env"));
                        body.push_str("\\builtin set +o posix\n");
                        if command_env(command, "HISTFILE").is_none() {
                            body.push_str("\\builtin export -n HISTFILE=~/.bash_history\n");
                        }
                        if !bash_option(command, "BASHOPTS", b"inherit_errexit") {
                            body.push_str(
                                "\\builtin shopt -u inherit_errexit 2>/dev/null || \\builtin :\n",
                            );
                        }
                    }
                    let managed =
                        "/private/var/db/ManagedConfigurationFiles/com.apple.bash/etc/profile";
                    if apple_login && Path::new(managed).exists() {
                        body.push_str(&format!("\\builtin source {managed}\n"));
                    } else {
                        body.push_str(
                            "if [[ -r /etc/profile ]]; then \\builtin source /etc/profile; fi\n",
                        );
                    }
                    body.push_str(include_str!("bash_profile"));
                } else {
                    body.push_str("if [[ -r ~/.bashrc && ! -d ~/.bashrc ]]; then \\builtin source ~/.bashrc; fi\n");
                }
                body.push_str(
                    r#"\builtin export -n _fief_original_debug="$(
    { \builtin trap -p DEBUG >&3; } 3>&1 >&2
)"
\builtin trap - DEBUG
"#,
                );
                if apple_login {
                    body.push_str(include_str!("bash_apple_history"));
                }
                if let Some(restore) =
                    restore.filter(|restore| restore.submit && !restore.line.contains(['\n', '\t']))
                {
                    body.push_str("\\builtin export -n _fief_auto_restore_line='");
                    body.push_str(&restore.line.replace('\'', "'\\''"));
                    body.push_str("'\n");
                }
                body.push_str(include_str!("bashenv"));
                let script = SessionScript::create(&self.0, body.as_bytes())?;
                if login {
                    command.env("FIEF_BASH_ENV", &script.0);
                } else {
                    command.arg("--rcfile").arg(&script.0);
                }
                script
            }
            "fish" => {
                let body = format!(
                    "builtin set --global --unexport _fief_nonce {report_key}\n{}",
                    include_str!("fish.fish")
                );
                let script = SessionScript::create(&self.0, body.as_bytes())?;
                let mut source = b"builtin source '".to_vec();
                for &byte in script.0.as_os_str().as_bytes() {
                    if matches!(byte, b'\\' | b'\'') {
                        source.push(b'\\');
                    }
                    source.push(byte);
                }
                source.push(b'\'');
                command
                    .arg("--init-command")
                    .arg(OsStr::from_bytes(&source));
                script
            }
            _ => return Ok(None),
        };
        Ok(Some(ShellHooks {
            report_key,
            restore: MultilineRestore::Paste,
            _script: Some(script),
        }))
    }
}

#[derive(Clone, Copy)]
pub enum MultilineRestore {
    Shell,
    Paste,
}

pub struct ShellHooks {
    pub report_key: String,
    pub restore: MultilineRestore,
    _script: Option<SessionScript>,
}

fn command_env(command: &Command, name: &str) -> Option<OsString> {
    command
        .get_envs()
        .find(|(key, _)| *key == name)
        .and_then(|(_, value)| value.map(OsStr::to_owned))
}

fn bash_option(command: &Command, variable: &str, option: &[u8]) -> bool {
    command_env(command, variable).is_some_and(|options| {
        options
            .as_bytes()
            .split(|&b| b == b':')
            .any(|name| name == option)
    })
}

struct SessionScript(PathBuf);

impl SessionScript {
    fn create(dir: &Path, body: &[u8]) -> io::Result<Self> {
        let path = dir.join(format!("startup-{}", uuid::Uuid::new_v4().simple()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let script = Self(path);
        file.set_permissions(Permissions::from_mode(0o600))?;
        file.write_all(body)?;
        Ok(script)
    }
}

impl Drop for SessionScript {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn install_hooks(dir: &Path) -> io::Result<PathBuf> {
    let integration = dir.join("shell-integration");
    let zsh = integration.join("zsh");
    for folder in [&integration, &zsh] {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)?;
        fs::set_permissions(folder, Permissions::from_mode(0o700))?;
    }
    let pending = SessionScript::create(&zsh, include_bytes!("zshenv"))?;
    fs::rename(&pending.0, zsh.join(".zshenv"))?;
    fs::canonicalize(integration)
}

#[derive(Debug, PartialEq)]
pub struct CommandSequence(pub(crate) Vec<u8>);

impl CommandSequence {
    pub fn decode(&self, report_key: &str) -> Option<CommandReport> {
        parse_command_report(&self.0, report_key)
    }
}

#[derive(Debug, PartialEq)]
pub enum RunningCommand {
    Recorded(Resume),
    Unrecorded { cwd: PathBuf },
    HistoryExcluded,
}

#[derive(Debug, PartialEq)]
pub enum CommandReport {
    Start(RunningCommand),
    HistoryExcluded(PathBuf),
    RestoredDuplicate(PathBuf),
    JobStarted(i32),
    End(Option<i32>),
    WorkingDirectory(PathBuf),
}

fn parse_command_report(body: &[u8], nonce: &str) -> Option<CommandReport> {
    let (mut event, mut reported_nonce, mut cwd, mut cmd, mut name, mut status, mut pid) =
        (None, None, None, None, None, None, None);
    for pair in body.split(|&byte| byte == b':') {
        let (key, value) = parse_pair(pair)?;
        let field = match key {
            b"event" => &mut event,
            b"nonce" => &mut reported_nonce,
            b"cwd" => &mut cwd,
            b"cmd" => &mut cmd,
            b"name" => &mut name,
            b"status" => &mut status,
            b"pid" => &mut pid,
            _ => continue,
        };
        if field.replace(value).is_some() {
            return None;
        }
    }
    if reported_nonce? != nonce {
        return None;
    }
    if let Some(pid) = pid {
        if (event?, cwd, cmd, name, status) != ("job", None, None, None, None)
            || !pid.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        let pid = pid.parse::<i32>().ok()?;
        return (pid > 0).then_some(CommandReport::JobStarted(pid));
    }
    match (event?, cwd, cmd, name, status) {
        ("end", None, None, None, None) => Some(CommandReport::End(None)),
        ("end", None, None, None, Some(status)) => {
            let digits = status.strip_prefix('-').unwrap_or(status);
            if !(1..=10).contains(&digits.len())
                || !digits.bytes().all(|byte| byte.is_ascii_digit())
            {
                return None;
            }
            Some(CommandReport::End(Some(status.parse().ok()?)))
        }
        ("start", Some(cwd), cmd, name, None) => {
            let cwd = decode_cwd(cwd)?;
            let command = match cmd {
                Some(value) => {
                    let bytes = decode_hex(value)?;
                    match String::from_utf8(bytes) {
                        Ok(line)
                            if !line.is_empty()
                                && line.len() <= MAX_COMMAND_BYTES
                                && valid_resume_line(&line) =>
                        {
                            let name = name
                                .and_then(decode_hex)
                                .and_then(|bytes| String::from_utf8(bytes).ok())
                                .filter(|name| valid_program_name(name));
                            RunningCommand::Recorded(Resume {
                                line,
                                submit: false,
                                cwd,
                                program_name: name,
                            })
                        }
                        _ => RunningCommand::Unrecorded { cwd },
                    }
                }
                None => RunningCommand::Unrecorded { cwd },
            };
            Some(CommandReport::Start(command))
        }
        ("excluded", Some(cwd), None, None, None) => {
            Some(CommandReport::HistoryExcluded(decode_cwd(cwd)?))
        }
        ("restored_duplicate", Some(cwd), None, None, None) => {
            Some(CommandReport::RestoredDuplicate(decode_cwd(cwd)?))
        }
        ("cwd", Some(cwd), None, None, None) => {
            Some(CommandReport::WorkingDirectory(decode_cwd(cwd)?))
        }
        _ => None,
    }
}

fn decode_cwd(value: &str) -> Option<PathBuf> {
    let decoded = String::from_utf8(decode_hex(value)?).ok()?;
    let path = PathBuf::from(&decoded);
    (path.is_absolute() && !decoded.contains('\0')).then_some(path)
}

fn decode_hex(value: &str) -> Option<Vec<u8>> {
    let (pairs, remainder) = value.as_bytes().as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    pairs
        .iter()
        .map(|&[high, low]| Some((hex_digit(high)? << 4) | hex_digit(low)?))
        .collect()
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

fn parse_pair(pair: &[u8]) -> Option<(&[u8], &str)> {
    let split = pair.iter().position(|&byte| byte == b'=')?;
    let (key, value) = (&pair[..split], &pair[split + 1..]);
    if key.is_empty() || key.len() > 16 || !key.iter().all(u8::is_ascii_lowercase) {
        return None;
    }
    if !value
        .iter()
        .all(|&byte| byte.is_ascii_alphanumeric() || b"_.,+/=-".contains(&byte))
    {
        return None;
    }
    Some((key, std::str::from_utf8(value).ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::{Sequence, tests::scan_all};

    #[test]
    fn script_invocations_and_explicit_bash_startup_options_are_untouched() {
        let integration = ShellIntegration(PathBuf::new());
        for shell in ["bash", "fish"] {
            for args in [
                &["-c", "true"][..],
                &["-i", "-c", "true"],
                &["-ic", "true"],
                &["script"],
                &["-i", "script"],
                &["--", "script"],
            ] {
                let args: Vec<_> = args.iter().map(OsString::from).collect();
                let mut command = Command::new(shell);
                assert!(
                    integration
                        .prepare(&mut command, shell, OsStr::new(shell), &args, None)
                        .unwrap()
                        .is_none()
                );
                assert_eq!(command.get_args().count(), 0);
                assert!(command.get_envs().all(|(key, value)| {
                    key.as_bytes().starts_with(b"FIEF_") && value.is_none()
                }));
            }
        }
        for arg in ["--noprofile", "--norc", "--rcfile"] {
            assert!(
                integration
                    .prepare(
                        &mut Command::new("bash"),
                        "bash",
                        OsStr::new("bash"),
                        &[arg.into()],
                        None,
                    )
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn zsh_integration_is_prepared_for_shell_options_and_scripts() {
        let integration = ShellIntegration(PathBuf::new());
        for args in [&["-o", "NO_BEEP"][..], &["-c", "true"], &["script"]] {
            let args: Vec<_> = args.iter().map(OsString::from).collect();
            assert!(
                integration
                    .prepare(
                        &mut Command::new("zsh"),
                        "zsh",
                        OsStr::new("zsh"),
                        &args,
                        None,
                    )
                    .unwrap()
                    .is_some()
            );
        }
    }

    #[test]
    fn prepare_removes_inherited_shell_startup_variables() {
        let integration = ShellIntegration(std::env::temp_dir());
        let variables = [
            "FIEF_SHELL_NONCE",
            "FIEF_ZSH_ZDOTDIR",
            "FIEF_ZSH_RESTORE_LINE",
            "FIEF_BASH_ENV",
            "FIEF_BASH_ORIGINAL_ENV",
            "FIEF_BASH_ORIGINAL_HISTFILE",
            "FIEF_BASH_ORIGINAL_PROMPT_COMMAND",
        ];
        for (program, shell, login, replaced) in [
            ("/bin/zsh", "zsh", false, Some("FIEF_SHELL_NONCE")),
            ("/bin/bash", "bash", false, None),
            ("/bin/bash", "bash", true, Some("FIEF_BASH_ENV")),
            ("/missing/bash", "bash", true, Some("FIEF_BASH_ENV")),
            ("fish", "fish", false, None),
            ("/bin/sh", "sh", false, None),
        ] {
            let args = if login { vec!["-l".into()] } else { vec![] };
            let mut command = Command::new(program);
            command.envs(variables.map(|key| (key, "stale")));
            integration
                .prepare(&mut command, shell, OsStr::new(shell), &args, None)
                .unwrap();
            for key in variables {
                let value = command
                    .get_envs()
                    .find(|(name, _)| *name == key)
                    .expect("startup variable must be explicitly managed")
                    .1;
                if Some(key) == replaced {
                    assert!(
                        value.is_some_and(|value| value != "stale"),
                        "{shell}: {key}"
                    );
                } else {
                    assert_eq!(value, None, "{shell}: {key}");
                }
            }
        }
    }

    fn hex(text: &str) -> String {
        use std::fmt::Write;

        let mut encoded = String::with_capacity(text.len() * 2);
        for byte in text.bytes() {
            write!(encoded, "{byte:02x}").unwrap();
        }
        encoded
    }

    #[test]
    fn command_reports_preserve_text_and_require_the_session_nonce() {
        let nonce = "7db0fde5fb4f443dbe93f79bc1c97b6e";
        let cwd = "/tmp/프로젝트 a";
        let line = "  while true; do\n\tsleep  1\ndone  ";
        let name = "agent-wrap";
        let body = format!(
            "event=start:nonce={nonce}:cwd={}:cmd={}:name={}",
            hex(cwd),
            hex(line),
            hex(name),
        );
        assert_eq!(
            parse_command_report(body.as_bytes(), nonce),
            Some(CommandReport::Start(RunningCommand::Recorded(Resume {
                line: line.into(),
                submit: false,
                cwd: cwd.into(),
                program_name: Some(name.into()),
            })))
        );
        assert_eq!(parse_command_report(body.as_bytes(), "other"), None);
        let end = format!("event=end:nonce={nonce}");
        assert_eq!(
            parse_command_report(end.as_bytes(), nonce),
            Some(CommandReport::End(None))
        );
        assert_eq!(parse_command_report(end.as_bytes(), "other"), None);
    }

    #[test]
    fn recorded_commands_with_missing_or_invalid_names_save_no_program_name() {
        let start = "event=start:nonce=test:cwd=2f:cmd=736c656570";
        for suffix in [
            String::new(),
            ":name=".into(),
            format!(":name={}", hex("bin/sleep")),
        ] {
            let body = format!("{start}{suffix}");
            assert_eq!(
                parse_command_report(body.as_bytes(), "test"),
                Some(CommandReport::Start(RunningCommand::Recorded(Resume {
                    line: "sleep".into(),
                    submit: false,
                    cwd: "/".into(),
                    program_name: None,
                })))
            );
        }
    }

    #[test]
    fn history_exclusion_is_reported_without_any_command_text() {
        let body = "event=excluded:nonce=test:cwd=2f";
        assert_eq!(
            parse_command_report(body.as_bytes(), "test"),
            Some(CommandReport::HistoryExcluded("/".into()))
        );
        for suffix in [":cmd=78", ":name=78"] {
            assert_eq!(
                parse_command_report(format!("{body}{suffix}").as_bytes(), "test"),
                None
            );
        }
    }

    #[test]
    fn job_reports_require_a_positive_pid_and_the_session_nonce() {
        let report = b"event=job:nonce=test:pid=123";
        assert_eq!(
            parse_command_report(report, "test"),
            Some(CommandReport::JobStarted(123))
        );
        assert_eq!(parse_command_report(report, "other"), None);
        for body in [
            "event=job:nonce=test:pid=-1",
            "event=job:nonce=test:pid=0",
            "event=job:nonce=test:pid=2147483648",
            "event=job:nonce=test:pid=123:pid=456",
            "event=job:nonce=test:pid=123:status=0",
            "event=end:nonce=test:pid=123",
        ] {
            assert_eq!(
                parse_command_report(body.as_bytes(), "test"),
                None,
                "{body}"
            );
        }
    }

    #[test]
    fn command_end_accepts_only_decimal_exit_statuses_in_range() {
        let end = "event=end:nonce=test";
        for status in [0, 255, 256, -1, i32::MAX, i32::MIN] {
            let report = format!("{end}:status={status}");
            assert_eq!(
                parse_command_report(report.as_bytes(), "test"),
                Some(CommandReport::End(Some(status)))
            );
        }
        for status in [
            "2147483648",
            "-2147483649",
            "+1",
            "-",
            "--1",
            "1.0",
            "",
            "00000000001",
            "ff",
            "0:status=1",
        ] {
            let report = format!("{end}:status={status}");
            assert_eq!(parse_command_report(report.as_bytes(), "test"), None);
        }
        assert_eq!(
            parse_command_report(b"event=start:nonce=test:cwd=2f:status=0", "test"),
            None
        );
    }

    #[test]
    fn command_reports_reject_malformed_events_and_cannot_record_unsafe_lines() {
        let nonce = "7db0fde5fb4f443dbe93f79bc1c97b6e";
        for body in [
            format!("event=start:nonce={nonce}"),
            format!("event=start:nonce={nonce}:cwd=2f:nonce={nonce}"),
            format!("event=start:nonce={nonce}:cwd=737562:cmd=78"),
            format!("event=end:nonce={nonce}:cwd=2f"),
            format!("event=busy:nonce={nonce}"),
        ] {
            assert_eq!(parse_command_report(body.as_bytes(), nonce), None, "{body}");
        }
        let start = format!("event=start:nonce={nonce}:cwd=2f");
        for body in [
            start.clone(),
            format!("{start}:cmd="),
            format!("{start}:cmd={}", hex("ls\rrm x")),
            format!("{start}:cmd={}", hex("a\u{0085}b")),
            format!("{start}:cmd={}", hex(&"a".repeat(MAX_COMMAND_BYTES + 1))),
        ] {
            assert_eq!(
                parse_command_report(body.as_bytes(), nonce),
                Some(CommandReport::Start(RunningCommand::Unrecorded {
                    cwd: "/".into(),
                })),
            );
        }
    }

    #[test]
    fn command_reports_reject_odd_length_and_non_lowercase_hex_fields() {
        let nonce = "7db0fde5fb4f443dbe93f79bc1c97b6e";
        for (cwd, cmd) in [("2", "61"), ("2F", "61"), ("2f", "6"), ("2f", "6g")] {
            let body = format!("event=start:nonce={nonce}:cwd={cwd}:cmd={cmd}");
            assert_eq!(parse_command_report(body.as_bytes(), nonce), None, "{body}");
        }
    }

    #[test]
    fn scanner_accepts_the_full_command_limit_and_discards_oversized_sequences() {
        let nonce = "7db0fde5fb4f443dbe93f79bc1c97b6e";
        let line = format!("echo {}", "a".repeat(MAX_COMMAND_BYTES - "echo ".len()));
        let body = format!("event=start:nonce={nonce}:cwd=2f:cmd={}", hex(&line));
        let osc = format!("\x1b]7502;{body}\x1b\\");
        let chunks: Vec<_> = osc.as_bytes().chunks(2048).collect();
        let found = scan_all(&chunks);
        let [(_, _, Sequence::CommandReport(body))] = found.as_slice() else {
            panic!("expected exactly one command report");
        };
        assert_eq!(
            body.decode(nonce),
            Some(CommandReport::Start(RunningCommand::Recorded(Resume {
                line,
                submit: false,
                cwd: "/".into(),
                program_name: None,
            }))),
        );
        let oversized = format!("\x1b]7502;cmd={}\x07", "a".repeat(MAX_SEQUENCE_BYTES));
        assert!(scan_all(&[oversized.as_bytes()]).is_empty());
    }

    #[test]
    fn zsh_reports_prompt_directories_as_utf8_bytes() {
        let output = std::process::Command::new("/bin/zsh")
            .args([
                "-f",
                "-c",
                r#"
                    source "$1"
                    setopt multibyte
                    PWD=/café
                    _fief_precmd 2>/dev/null
                    print -r -- "$_fief_reported_cwd_hex"
                "#,
                "zsh",
                concat!(env!("CARGO_MANIFEST_DIR"), "/src/zshenv"),
            ])
            .env_clear()
            .env("LC_ALL", "en_US.UTF-8")
            .env("FIEF_ZSH_ZDOTDIR", "/dev/null")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"2f636166c3a9\n");
    }

    #[test]
    fn zsh_selects_the_only_program_name_in_the_typed_line() {
        let cases = [
            ("sleep 30", "sleep"),
            ("FOO=1 sleep 30", "sleep"),
            ("FOO+=1 BAR=2 /bin/sleep 30", "sleep"),
            ("~/bin/agent-wrap --x", "agent-wrap"),
            ("'/bin/sleep' 30", "sleep"),
            ("cd /tmp && sleep 30", "sleep"),
            ("bg %1; sleep 30", "sleep"),
            ("myalias 3", "myalias"),
            ("myfn 1", "myfn"),
            (r#"echo "a;b" && sleep 3"#, "sleep"),
            ("sleep 3 > out 2>&1", "sleep"),
            ("env FOO=1 sleep 3", "env"),
            ("cd /tmp\nsleep 30", "sleep"),
            ("builtin fg", "-"),
            ("sleep 30 & fg %1", "-"),
            ("command sleep 30", "-"),
            ("exec sleep 1", "-"),
            ("sleep 1 && sleep 2", "-"),
            ("sleep 1 | cat", "-"),
            ("(sleep 30)", "-"),
            ("{ sleep 30 }", "-"),
            ("time sleep 30", "-"),
            ("if true; then sleep 30; fi", "-"),
            ("FOO=1", "-"),
            ("nosuchcommand-xyz 1", "-"),
            ("$EDITOR x", "-"),
        ];
        let zdotdir = std::env::temp_dir().join(format!("fief-zsh-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&zdotdir).unwrap();
        let output = std::process::Command::new("/bin/zsh")
            .args([
                "-f",
                "-c",
                r#"
                    source "$1"
                    shift
                    alias myalias='FOO=1 sleep'
                    myfn() { sleep "$@" }
                    for line; do
                        name=''
                        if _fief_command_name "$line" name; then
                            print -r -- "$name"
                        else
                            print -r -- "-"
                        fi
                    done
                "#,
                "zsh",
                concat!(env!("CARGO_MANIFEST_DIR"), "/src/zshenv"),
            ])
            .args(cases.iter().map(|(line, _)| line))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("ZDOTDIR", &zdotdir)
            .env("FIEF_ZSH_ZDOTDIR", &zdotdir)
            .output();
        fs::remove_dir(&zdotdir).unwrap();
        let output = output.unwrap();
        assert!(
            output.status.success() && output.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let mut names = stdout.lines();
        for (line, expected) in cases {
            assert_eq!(names.next(), Some(expected), "{line:?}");
        }
        assert_eq!(names.next(), None);
    }
}
