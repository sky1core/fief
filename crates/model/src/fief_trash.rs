use crate::cleanup_period::{CleanupPeriod, PeriodUnit};
use fief_external::fief_trash_hook::{
    HookInput, PatchEdit, ShellCommand, resolved_edit_path, shell_commands,
};
use serde::{Deserialize, Serialize};
use std::{
    io,
    num::NonZeroU32,
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FiefTrashSettings {
    pub age_enabled: bool,
    pub period: CleanupPeriod,
    pub cap_enabled: bool,
    pub cap_gb: u32,
    pub floor_enabled: bool,
    pub floor_gb: u32,
}

impl Default for FiefTrashSettings {
    fn default() -> Self {
        Self {
            age_enabled: true,
            period: CleanupPeriod {
                count: NonZeroU32::new(7).unwrap(),
                unit: PeriodUnit::Days,
            },
            cap_enabled: false,
            cap_gb: 50,
            floor_enabled: false,
            floor_gb: 20,
        }
    }
}

const GB: u64 = 1_000_000_000;
const HOLD: Duration = Duration::from_secs(5 * 60);

pub fn auto_delete_held(
    open: bool,
    since_launch: Duration,
    since_change: Option<Duration>,
) -> bool {
    open || since_launch < HOLD || since_change.is_some_and(|elapsed| elapsed < HOLD)
}

pub struct DeletionCandidate {
    pub put_at: SystemTime,
    pub bytes: Option<u64>,
    pub failed_before: bool,
}

pub fn select_for_disk(
    entries: &[DeletionCandidate],
    free: Option<u64>,
    settings: FiefTrashSettings,
    now: SystemTime,
) -> Vec<usize> {
    let mut indexes: Vec<_> = (0..entries.len()).collect();
    indexes.sort_by_key(|&index| entries[index].put_at);
    let total = entries
        .iter()
        .filter_map(|entry| entry.bytes)
        .fold(0u64, u64::saturating_add);
    let excess = if settings.cap_enabled {
        total.saturating_sub(u64::from(settings.cap_gb) * GB)
    } else {
        0
    };
    let deficit = if settings.floor_enabled {
        free.map_or(0, |bytes| {
            (u64::from(settings.floor_gb) * GB).saturating_sub(bytes)
        })
    } else {
        0
    };
    let mut remaining = excess.max(deficit);
    indexes.retain(|&index| {
        let entry = &entries[index];
        let by_space = remaining > 0;
        if by_space && !entry.failed_before {
            remaining = match entry.bytes {
                Some(bytes) => remaining.saturating_sub(bytes),
                None => 0,
            };
        }
        by_space
            || (settings.age_enabled
                && settings
                    .period
                    .deadline(entry.put_at)
                    .is_some_and(|due| due <= now))
    });
    indexes
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookDenial {
    Delete,
    StorePath,
}

impl HookDenial {
    pub fn reason(self, executable: &str) -> String {
        match self {
            Self::Delete => format!("Use {executable} trash put <path>... to delete files."),
            Self::StorePath => format!(
                "Fief manages this trash store. Use {executable} trash list or \
                 {executable} trash restore <id> to access it. \
                 Use {executable} trash put <path>... to delete other files."
            ),
        }
    }
}

pub fn hook_denial(input: &HookInput, home_store: &Path) -> io::Result<Option<HookDenial>> {
    let denial = match input {
        HookInput::Bash(command) => {
            let raw = match command {
                ShellCommand::Script(script) => script.to_owned(),
                ShellCommand::Args(args) => args.join(" "),
            };
            let unquoted: String = raw
                .chars()
                .filter(|ch| !matches!(ch, '\'' | '"' | '\\'))
                .collect();
            if [&raw, &unquoted]
                .into_iter()
                .any(|script| script_contains_store(script, home_store))
            {
                return Ok(Some(HookDenial::StorePath));
            }
            let deletes = match command {
                ShellCommand::Script(script) => script_deletes(script, 0)?,
                ShellCommand::Args(args) => command_deletes(args, 0)?,
            };
            deletes.then_some(HookDenial::Delete)
        }
        HookInput::Patch { edits, .. } => {
            for edit in edits {
                match edit {
                    PatchEdit::Delete => return Ok(Some(HookDenial::Delete)),
                    PatchEdit::Write(path) if edit_inside_store(path, home_store)? => {
                        return Ok(Some(HookDenial::StorePath));
                    }
                    PatchEdit::Write(_) => {}
                }
            }
            None
        }
        HookInput::FileEdit(path) => {
            edit_inside_store(path, home_store)?.then_some(HookDenial::StorePath)
        }
        HookInput::Other => None,
    };
    Ok(denial)
}

fn script_contains_store(script: &str, home_store: &Path) -> bool {
    let script = script.to_ascii_lowercase();
    contains_store_marker(&script)
        || home_store
            .to_str()
            .is_some_and(|path| script.contains(&path.to_ascii_lowercase()))
}

fn contains_store_marker(lowercase_text: &str) -> bool {
    lowercase_text.contains("library/application support/fief/trash")
        || lowercase_text.contains(".fief-trash")
}

fn edit_inside_store(path: &Path, home_store: &Path) -> io::Result<bool> {
    Ok(inside_store(path, home_store) || inside_store(&resolved_edit_path(path)?, home_store))
}

fn inside_store(path: &Path, home_store: &Path) -> bool {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            _ => normalized.push(component.as_os_str()),
        }
    }
    contains_store_marker(&normalized.to_string_lossy().to_ascii_lowercase())
        || (normalized.components().count() >= home_store.components().count()
            && home_store
                .iter()
                .zip(normalized.iter())
                .all(|(a, b)| a.eq_ignore_ascii_case(b)))
}

fn script_deletes(script: &str, depth: usize) -> io::Result<bool> {
    for command in shell_commands(script)? {
        if command_deletes(&command.0, depth)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn command_deletes(mut words: &[String], depth: usize) -> io::Result<bool> {
    if depth >= 64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "too many nested commands",
        ));
    }
    while let Some((word, args)) = words.split_first() {
        let program = word
            .rsplit('/')
            .next()
            .expect("a split string always has a part");
        words = match program {
            "rm" | "trash" => return Ok(true),
            "if" | "then" | "elif" | "else" | "while" | "until" | "do" | "!" => args,
            _ if assignment(word) => args,
            "find" => {
                for (index, arg) in args.iter().enumerate() {
                    if matches!(arg.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir")
                        && command_deletes(&args[index + 1..], depth + 1)?
                    {
                        return Ok(true);
                    }
                }
                return Ok(false);
            }
            "eval" => return script_deletes(&args.join(" "), depth + 1),
            "sh" | "bash" | "zsh" | "dash" | "ksh" => {
                let mut options = args.iter();
                while let Some(option) = options.next() {
                    if option == "--" || !option.starts_with('-') {
                        break;
                    }
                    if matches!(option.as_str(), "--rcfile" | "--init-file" | "-o" | "-O") {
                        options.next();
                        continue;
                    }
                    if !option.starts_with("--") && option[1..].contains('c') {
                        return match options.next() {
                            Some(script) => script_deletes(script, depth + 1),
                            None => Ok(false),
                        };
                    }
                }
                return Ok(false);
            }
            "sudo" | "doas" | "env" | "command" | "builtin" | "exec" | "nohup" | "time"
            | "nice" | "xargs" | "timeout" | "gtimeout" | "caffeinate" | "stdbuf" | "gstdbuf"
            | "arch" => {
                let mut rest = args;
                while let Some((option, tail)) = rest.split_first() {
                    if option == "--" {
                        rest = tail;
                        break;
                    }
                    if !option.starts_with('-') || option == "-" {
                        break;
                    }
                    if program == "command" && matches!(option.as_str(), "-v" | "-V") {
                        return Ok(false);
                    }
                    if program == "env" {
                        let split = if option == "--split-string" || option == "-S" {
                            tail.first().map(|arg| (arg.as_str(), &tail[1..]))
                        } else {
                            option
                                .strip_prefix("--split-string=")
                                .or_else(|| option.strip_prefix("-S"))
                                .map(|value| (value, tail))
                        };
                        if let Some((script, remaining)) = split {
                            return script_deletes(
                                &format!("{script} {}", remaining.join(" ")),
                                depth + 1,
                            );
                        }
                    }
                    rest = if takes_next_argument(program, option) && !tail.is_empty() {
                        &tail[1..]
                    } else {
                        tail
                    };
                }
                if matches!(program, "timeout" | "gtimeout") {
                    let Some((_, command)) = rest.split_first() else {
                        return Ok(false);
                    };
                    command
                } else {
                    rest
                }
            }
            _ => return Ok(false),
        };
    }
    Ok(false)
}

fn assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let name = name.strip_suffix('+').unwrap_or(name);
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn takes_next_argument(program: &str, option: &str) -> bool {
    if program == "arch" {
        return matches!(option, "-arch" | "-e" | "-d");
    }
    if option.starts_with("--") {
        return option_value(program, option);
    }
    let flags = &option.as_bytes()[1..];
    for (index, &flag) in flags.iter().enumerate() {
        if str::from_utf8(&[b'-', flag]).is_ok_and(|option| option_value(program, option)) {
            return index + 1 == flags.len();
        }
    }
    false
}

fn option_value(program: &str, option: &str) -> bool {
    match program {
        "sudo" => matches!(
            option,
            "-u" | "-g"
                | "-h"
                | "-p"
                | "-C"
                | "-R"
                | "-T"
                | "-r"
                | "-t"
                | "-D"
                | "--user"
                | "--group"
                | "--host"
                | "--prompt"
                | "--close-from"
                | "--chroot"
                | "--command-timeout"
                | "--role"
                | "--type"
                | "--chdir"
        ),
        "doas" => matches!(option, "-u" | "-C"),
        "env" => matches!(option, "-u" | "-C" | "--unset" | "--chdir" | "--argv0"),
        "exec" => option == "-a",
        "time" => matches!(option, "-f" | "-o" | "--format" | "--output"),
        "nice" => matches!(option, "-n" | "--adjustment"),
        "timeout" | "gtimeout" => matches!(option, "-s" | "-k" | "--signal" | "--kill-after"),
        "caffeinate" => matches!(option, "-t" | "-w"),
        "stdbuf" | "gstdbuf" => matches!(
            option,
            "-i" | "-o" | "-e" | "--input" | "--output" | "--error"
        ),
        "xargs" => matches!(
            option,
            "-a" | "-d"
                | "-E"
                | "-I"
                | "-J"
                | "-L"
                | "-n"
                | "-P"
                | "-R"
                | "-S"
                | "-s"
                | "--arg-file"
                | "--delimiter"
                | "--eof"
                | "--replace"
                | "--max-lines"
                | "--max-args"
                | "--max-procs"
                | "--max-chars"
                | "--process-slot-var"
        ),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fief_external::fief_trash_hook::read_hook_input;
    use std::time::UNIX_EPOCH;

    const HOME_STORE: &str = "/unused-hook-test/home-store";

    #[test]
    fn deletion_combines_three_conditions_and_uses_oldest_first_per_disk() {
        let day = Duration::from_secs(86400);
        let now = UNIX_EPOCH + day * 30;
        let entries = [(1, 3), (9, 1), (3, 2)].map(|(days, gb)| DeletionCandidate {
            put_at: now - day * days,
            bytes: Some(gb * GB),
            failed_before: false,
        });
        let settings = FiefTrashSettings::default();
        assert_eq!(select_for_disk(&entries, None, settings, now), [1]);
        let mut settings = FiefTrashSettings {
            age_enabled: false,
            cap_enabled: true,
            cap_gb: 4,
            ..settings
        };
        assert_eq!(select_for_disk(&entries, None, settings, now), [1, 2]);
        settings.cap_enabled = false;
        settings.floor_enabled = true;
        settings.floor_gb = 10;
        assert_eq!(select_for_disk(&entries, Some(9 * GB), settings, now), [1]);
        assert_eq!(
            select_for_disk(&entries, Some(6 * GB), settings, now),
            [1, 2, 0]
        );
        assert!(select_for_disk(&entries, Some(10 * GB), settings, now).is_empty());
        settings.cap_enabled = true;
        settings.cap_gb = 4;
        settings.age_enabled = true;
        assert_eq!(
            select_for_disk(&entries, Some(9 * GB), settings, now),
            [1, 2]
        );
        let other_disk = [DeletionCandidate {
            put_at: now,
            bytes: Some(GB),
            failed_before: false,
        }];
        assert!(select_for_disk(&other_disk, Some(10 * GB), settings, now).is_empty());
    }

    #[test]
    fn age_deadline_is_inclusive_and_does_not_require_a_size() {
        let started = UNIX_EPOCH + Duration::from_secs(10 * 86400);
        let entries = [DeletionCandidate {
            put_at: started,
            bytes: None,
            failed_before: false,
        }];
        let deadline = started + Duration::from_secs(7 * 86400);
        let settings = FiefTrashSettings::default();
        assert!(
            select_for_disk(&entries, None, settings, deadline - Duration::from_nanos(1))
                .is_empty()
        );
        assert_eq!(select_for_disk(&entries, None, settings, deadline), [0]);
    }

    #[test]
    fn cap_uses_known_bytes_and_stops_space_selection_at_the_first_unknown() {
        let day = Duration::from_secs(86400);
        let now = UNIX_EPOCH + day * 30;
        let entries = [(1, Some(3)), (3, None), (4, Some(1)), (2, Some(2))].map(|(days, gb)| {
            DeletionCandidate {
                put_at: now - day * days,
                bytes: gb.map(|gb| gb * GB),
                failed_before: false,
            }
        });
        let mut settings = FiefTrashSettings {
            cap_enabled: true,
            cap_gb: 4,
            ..FiefTrashSettings::default()
        };
        assert_eq!(select_for_disk(&entries, None, settings, now), [2, 1]);
        settings.cap_gb = 5;
        assert_eq!(select_for_disk(&entries, None, settings, now), [2]);
        settings.cap_gb = 6;
        assert!(select_for_disk(&entries, None, settings, now).is_empty());
    }

    #[test]
    fn floor_selects_unknown_sizes_and_age_selection_continues_after_them() {
        let day = Duration::from_secs(86400);
        let now = UNIX_EPOCH + day * 30;
        let entries = [(1, Some(3)), (9, Some(2)), (10, None), (8, None)].map(|(days, gb)| {
            DeletionCandidate {
                put_at: now - day * days,
                bytes: gb.map(|gb| gb * GB),
                failed_before: false,
            }
        });
        let mut settings = FiefTrashSettings {
            age_enabled: false,
            floor_enabled: true,
            floor_gb: 10,
            ..FiefTrashSettings::default()
        };
        assert_eq!(select_for_disk(&entries, Some(GB), settings, now), [2]);
        assert!(select_for_disk(&entries, None, settings, now).is_empty());
        settings.age_enabled = true;
        assert_eq!(
            select_for_disk(&entries, Some(GB), settings, now),
            [2, 1, 3]
        );
        settings.age_enabled = false;
        let mut entries = entries;
        entries[2].failed_before = true;
        assert_eq!(
            select_for_disk(&entries, Some(GB), settings, now),
            [2, 1, 3]
        );
    }

    #[test]
    fn automatic_cleanup_has_independent_launch_change_and_window_holds() {
        let early = HOLD - Duration::from_nanos(1);
        assert!(auto_delete_held(false, early, None));
        assert!(!auto_delete_held(false, HOLD, None));
        assert!(auto_delete_held(false, HOLD, Some(early)));
        assert!(!auto_delete_held(false, HOLD, Some(HOLD)));
        assert!(auto_delete_held(true, HOLD, Some(HOLD)));
    }

    #[test]
    fn bash_blocks_deletion_commands_and_preserves_non_command_words() {
        let cases = [
            ("rm file", true),
            ("/bin/rm file", true),
            (r"\rm file", true),
            (r"'r'm file", true),
            ("trash folder", true),
            ("git rm file", false),
            ("echo rm file", false),
            ("echo '(rm file); trash folder'", false),
            ("echo x # rm file", false),
            ("cat <<'END'\nrm file\nEND", false),
            ("cat <<'END'\n$(rm file)\nEND", false),
            ("cat <<END\n$(rm file)\nEND", true),
            ("cat <<END\nrm file\nEND\nrm file", true),
            (
                "/Applications/Fief.app/Contents/MacOS/fief trash put file",
                false,
            ),
            ("VAR=one OTHER=two /bin/rm file", true),
            ("sudo rm file", true),
            ("sudo -u someone rm file", true),
            ("sudo -nu someone rm file", true),
            ("doas -u someone rm file", true),
            ("env -i -u NAME NAME=value rm file", true),
            ("command -p rm file", true),
            ("command -v rm", false),
            ("builtin rm file", true),
            ("exec -a name rm file", true),
            ("nohup rm file", true),
            ("time -p rm file", true),
            ("nice -n 5 rm file", true),
            ("xargs rm", true),
            ("xargs -0 -n 1 rm", true),
            ("xargs -0n 1 rm", true),
            (r"find . -exec /bin/rm {} \;", true),
            (r"find . -execdir rm {} +", true),
            (r"find . -ok rm {} \;", true),
            (r"find . -okdir rm {} \;", true),
            (r"find . -exec echo rm {} \;", false),
            (r"find . -exec echo rm {} \; -exec rm {} \;", true),
            (r#"bash -lc "rm file""#, true),
            ("zsh -ec 'trash folder'", true),
            ("sh -c 'echo rm'", false),
            ("eval 'rm file'", true),
            ("echo ok; rm file", true),
            ("echo ok && rm file", true),
            ("echo ok || rm file", true),
            ("echo ok | rm file", true),
            ("echo ok & rm file", true),
            ("echo ok\nrm file", true),
            ("( rm file )", true),
            ("{ rm file; }", true),
            ("echo \"$(rm file)\"", true),
            ("echo \x60rm file\x60", true),
            ("if test -f file; then rm file; fi", true),
        ];
        for (script, deny) in cases {
            assert_eq!(
                hook_denial(
                    &HookInput::Bash(ShellCommand::Script(script.into())),
                    Path::new(HOME_STORE)
                )
                .unwrap(),
                deny.then_some(HookDenial::Delete),
                "{script}",
            );
        }
        let input = HookInput::Bash(ShellCommand::Args(vec!["/bin/rm".into(), "a file".into()]));
        assert_eq!(
            hook_denial(&input, Path::new(HOME_STORE)).unwrap(),
            Some(HookDenial::Delete)
        );
    }

    #[test]
    fn bash_blocks_store_paths_in_raw_and_unquoted_forms() {
        let home_store = Path::new("/tmp/fief test/trash");
        for script in [
            r"cd ~/Library/Application\ Support/fief/trash",
            r#"echo "/tmp/fief test/trash""#,
            r"ls /tmp/fief\ test/trash",
            r"ls $DISK/.fief-trash/501",
        ] {
            let input = HookInput::Bash(ShellCommand::Script(script.to_owned()));
            assert_eq!(
                hook_denial(&input, home_store).unwrap(),
                Some(HookDenial::StorePath)
            );
        }
        let input = HookInput::Bash(ShellCommand::Script("echo fief-trash".into()));
        assert!(hook_denial(&input, home_store).unwrap().is_none());
    }

    #[test]
    fn bash_checks_the_command_after_wrapper_options_and_timeout_duration() {
        for script in [
            "timeout 60 rm -rf build",
            "timeout -s TERM --kill-after=2s 60 /bin/rm x",
            "gtimeout --signal TERM -k 2s -- 60 trash x",
            "gtimeout -sTERM -k2s 60 rm x",
            "caffeinate -i rm x",
            "caffeinate -it 5 -w 42 rm x",
            "stdbuf -o0 rm x",
            "stdbuf -i 0 -oL -e B rm x",
            "stdbuf --output L rm x",
            "gstdbuf -o0 rm x",
            "arch -arm64 rm x",
            "arch -x86_64h -arch arm64e -e VAR=value -d VAR rm x",
            "arch -arm64 caffeinate -w 42 timeout -s TERM 60 stdbuf -o0 rm x",
        ] {
            let input = HookInput::Bash(ShellCommand::Script(script.into()));
            assert_eq!(
                hook_denial(&input, Path::new(HOME_STORE)).unwrap(),
                Some(HookDenial::Delete),
                "{script}"
            );
        }
        for script in [
            "timeout 60 cargo test",
            "gtimeout --signal=TERM 60 echo rm",
            "caffeinate -t 5 -w 42 echo rm",
            "stdbuf -o 0 echo rm",
            "arch -arm64e -e VAR=value echo rm",
        ] {
            let input = HookInput::Bash(ShellCommand::Script(script.into()));
            assert_eq!(
                hook_denial(&input, Path::new(HOME_STORE)).unwrap(),
                None,
                "{script}"
            );
        }
    }

    #[test]
    fn patches_block_delete_and_writes_inside_a_store() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let home_store = root.join("hook-fixture-store");
        for (patch, expected) in [
            ("*** Delete File: unrelated", Some(HookDenial::Delete)),
            (
                "*** Add File: hook-fixture-store/a",
                Some(HookDenial::StorePath),
            ),
            (
                "*** Update File: hook-fixture-store/b",
                Some(HookDenial::StorePath),
            ),
            (
                "*** Move to: sub/../hook-fixture-store/c",
                Some(HookDenial::StorePath),
            ),
            (
                "*** Add File: disk/.FiEf-TrAsH/501/item",
                Some(HookDenial::StorePath),
            ),
            (
                "*** Update File: account/Library/Application Support/Fief/Trash-Volumes/mount",
                Some(HookDenial::StorePath),
            ),
            ("*** Add File: hook-fixture-store-neighbor/a", None),
            ("*** Update File: unrelated", None),
            ("+*** Delete File: unrelated", None),
        ] {
            let input = serde_json::json!({
                "tool_name": "apply_patch", "tool_input": {"command": patch}, "cwd": root,
            });
            let input = read_hook_input(input.to_string().as_bytes()).unwrap();
            assert_eq!(
                hook_denial(&input, &home_store).unwrap(),
                expected,
                "{patch}"
            );
        }
        assert!(
            hook_denial(&HookInput::Other, &home_store)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn claude_edits_check_the_tool_path_against_the_working_directory_and_store_aliases() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let home_store = root.join("hook-fixture-store");
        std::fs::create_dir(&home_store).unwrap();
        std::os::unix::fs::symlink(&home_store, root.join("alias")).unwrap();
        for (tool, field) in [
            ("Write", "file_path"),
            ("Edit", "file_path"),
            ("MultiEdit", "file_path"),
            ("NotebookEdit", "notebook_path"),
        ] {
            for (path, expected) in [
                (home_store.join("item"), Some(HookDenial::StorePath)),
                ("alias/item".into(), Some(HookDenial::StorePath)),
                (
                    "sub/../HOOK-FIXTURE-STORE/item".into(),
                    Some(HookDenial::StorePath),
                ),
                (
                    "disk/.FIEF-TRASH/501/item".into(),
                    Some(HookDenial::StorePath),
                ),
                (
                    "account/Library/Application Support/Fief/Trash-Volumes/mount".into(),
                    Some(HookDenial::StorePath),
                ),
                ("hook-fixture-store-neighbor/item".into(), None),
                ("ordinary/item".into(), None),
            ] {
                let input = serde_json::json!({
                    "tool_name": tool, "tool_input": {(field): path}, "cwd": root,
                });
                let input = read_hook_input(input.to_string().as_bytes()).unwrap();
                assert_eq!(
                    hook_denial(&input, &home_store).unwrap(),
                    expected,
                    "{tool} {path:?}"
                );
            }
        }
    }
}
