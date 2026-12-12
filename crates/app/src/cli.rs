use fief_core::protocol::state_dir;
use fief_external::{
    agent_skill::install_skill,
    fief_trash::{TrashStores, local_put_time},
    fief_trash_hook::{deny_output, hook_settings, read_hook_input},
    login_account::login_account,
};
use fief_model::{
    cli::{Command, SKILL_NAME, TrashCommand, parse, skill, usage},
    fief_trash::hook_denial,
};
use std::{
    ffi::OsString,
    io::{self, Read, Write},
    path::Path,
    time::SystemTime,
};

pub(super) fn run(args: &[OsString]) -> i32 {
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let Some((command, arguments)) = parse(args) else {
        let _ = writeln!(stderr, "{}", usage());
        return 2;
    };
    let result = match command {
        Command::Hook => {
            let result = (|| {
                let executable = executable()?;
                let stores = account_stores()?;
                run_hook(&stores, &executable, io::stdin().lock(), &mut stdout)
            })();
            match result {
                Ok(()) => return 0,
                Err(error) => {
                    let _ = writeln!(stderr, "fief: hook: {error}");
                    return 2;
                }
            }
        }
        Command::Hooks => executable()
            .and_then(|path| hook_settings(&path))
            .and_then(|settings| stdout.write_all(settings.as_bytes()))
            .map(|()| 0),
        Command::Skill => executable()
            .and_then(|path| skill(&path))
            .and_then(|document| {
                if let Some(folder) = arguments.first() {
                    let path = install_skill(Path::new(folder), SKILL_NAME, &document)?;
                    stdout.write_all(path.as_os_str().as_encoded_bytes())?;
                    stdout.write_all(b"\n")
                } else {
                    stdout.write_all(document.as_bytes())
                }
            })
            .map(|()| 0),
        Command::Trash(operation) => account_stores().and_then(|stores| {
            run_trash(
                &stores,
                operation,
                arguments,
                &std::env::current_dir()?,
                &mut stdout,
                &mut stderr,
            )
        }),
    };
    result.unwrap_or_else(|error| {
        let _ = writeln!(stderr, "fief: {error}");
        1
    })
}

fn executable() -> io::Result<String> {
    let path = std::env::current_exe()?.canonicalize()?;
    path.into_os_string()
        .into_string()
        .map_err(|_| io::Error::other("the executable path is not valid UTF-8"))
}

fn account_stores() -> io::Result<TrashStores> {
    let home = login_account()?.home;
    let state = state_dir(&home);
    Ok(TrashStores::new(home, &state))
}

fn run_hook(
    stores: &TrashStores,
    executable: &str,
    stdin: impl Read,
    mut stdout: impl Write,
) -> io::Result<()> {
    let input = read_hook_input(stdin)?;
    if let Some(denial) = hook_denial(&input, stores.home_store_path())? {
        writeln!(stdout, "{}", deny_output(&denial.reason(executable)))?;
    }
    Ok(())
}

fn tsv_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\r', "\\r")
        .replace('\n', "\\n")
}

fn run_trash(
    stores: &TrashStores,
    operation: TrashCommand,
    items: &[OsString],
    cwd: &Path,
    mut out: impl Write,
    mut err: impl Write,
) -> io::Result<i32> {
    let (verb, put) = match operation {
        TrashCommand::Put => ("put", true),
        TrashCommand::Restore => ("restore", false),
        TrashCommand::List => {
            let report = stores.list()?;
            for problem in report.errors {
                writeln!(err, "fief: {problem}")?;
            }
            for item in report.entries {
                writeln!(
                    out,
                    "{}\t{}\t{}",
                    item.id(),
                    local_put_time(item.put_at())?,
                    tsv_path(item.original())
                )?;
            }
            return Ok(0);
        }
    };
    let mut failed = false;
    for item in items {
        let result = if put {
            stores
                .put(Path::new(item), cwd, SystemTime::now())
                .map(Some)
        } else {
            item.to_str()
                .ok_or_else(|| io::Error::other("the ID is not valid UTF-8"))
                .and_then(|id| stores.restore_id(id))
                .map(|()| None)
        };
        match result {
            Ok(Some(entry)) => writeln!(out, "{}\t{}", entry.id(), tsv_path(entry.original()))?,
            Ok(None) => {}
            Err(error) => {
                failed = true;
                writeln!(
                    err,
                    "fief: cannot {verb} {}: {error}",
                    Path::new(item).display()
                )?;
            }
        }
    }
    Ok(i32::from(failed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn malformed_volume_registry_does_not_affect_hook_decisions() {
        let home = std::env::temp_dir().join(format!("fief-hook-{}", uuid::Uuid::new_v4()));
        let state = state_dir(&home);
        let registry = state.join("trash-volumes");
        fs::create_dir_all(&registry).unwrap();
        fs::write(registry.join("mount"), "not an absolute mount").unwrap();
        let stores = TrashStores::new(home.clone(), &state);
        assert!(stores.locations().is_err());
        let mut allowed = Vec::new();
        let mut denied = Vec::new();
        let allowed_result = run_hook(
            &stores,
            "/test/fief",
            br#"{"tool_name":"Bash","tool_input":{"command":"cargo test"},"cwd":"/unused-hook-test"}"#.as_slice(),
            &mut allowed,
        );
        let denied_result = run_hook(
            &stores,
            "/test/fief",
            br#"{"tool_name":"Bash","tool_input":{"command":"ls /example/.FIEF-TRASH/501"},"cwd":"/unused-hook-test"}"#.as_slice(),
            &mut denied,
        );
        fs::remove_dir_all(home).unwrap();
        allowed_result.unwrap();
        denied_result.unwrap();
        assert!(allowed.is_empty());
        assert!(
            String::from_utf8(denied)
                .unwrap()
                .contains(r#""permissionDecision":"deny""#)
        );
    }
}
