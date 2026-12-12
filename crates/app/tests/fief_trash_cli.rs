#![cfg(target_os = "macos")]

use std::{
    fs,
    io::Write,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::{Command, Output, Stdio},
};

const FIEF: &str = env!("CARGO_BIN_EXE_fief");

fn invoke_hook(payload: &str) -> Output {
    let mut invocation = Command::new(FIEF)
        .arg("hook")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    invocation
        .stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    invocation.wait_with_output().unwrap()
}

#[test]
fn malformed_hook_input_fails_closed_and_usage_errors_exit_two() {
    for payload in std::iter::once("not json".to_owned()).chain(
        ["Write", "Edit", "MultiEdit", "NotebookEdit"].map(|tool| {
            format!(r#"{{"tool_name":"{tool}","tool_input":{{}},"cwd":"/unused-hook-test"}}"#)
        }),
    ) {
        let output = invoke_hook(&payload);
        assert_eq!(output.status.code(), Some(2), "{payload}");
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .contains("fief: hook:")
        );
    }
    for args in [
        vec!["trash", "put"],
        vec!["trash", "delete"],
        vec!["unknown"],
    ] {
        let output = Command::new(FIEF).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .starts_with("usage:")
        );
    }
}

#[test]
fn hook_instructions_use_the_running_executables_absolute_path() {
    let path = Path::new(FIEF).canonicalize().unwrap();
    let path = path.to_str().unwrap();
    let output = Command::new(FIEF).arg("hooks").output().unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains(path), "{text}");
    assert_eq!(text.matches("hook || exit 2").count(), 2);
    assert_eq!(text.matches(r#""onFailure": "block""#).count(), 2);
    assert!(text.contains(
        r#"prefix_rule(pattern=[["rm", "/bin/rm", "trash", "/usr/bin/trash"]], decision="forbidden")"#
    ));
    assert!(!text.contains(r#"decision="allow""#));
}

#[test]
fn hook_instructions_match_claude_shell_and_file_edits() {
    let output = Command::new(FIEF).arg("hooks").output().unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains(r#""matcher": "Bash|Write|Edit|MultiEdit|NotebookEdit""#));
}

#[test]
fn skill_prints_the_document_for_the_running_executable() {
    let output = Command::new(FIEF).arg("skill").output().unwrap();
    assert!(output.status.success());
    let executable = Path::new(FIEF).canonicalize().unwrap();
    let expected = fief_model::cli::skill(executable.to_str().unwrap()).unwrap();
    assert_eq!(output.stdout, expected.as_bytes());
}

#[test]
fn skill_covers_every_command_in_usage() {
    let usage = Command::new(FIEF).arg("unknown").output().unwrap();
    assert_eq!(usage.status.code(), Some(2));
    let usage = String::from_utf8(usage.stderr).unwrap();
    let usage = usage.trim_end().strip_prefix("usage: ").unwrap();
    let output = Command::new(FIEF).arg("skill").output().unwrap();
    assert!(output.status.success());
    let skill = String::from_utf8(output.stdout).unwrap();
    let executable = skill
        .lines()
        .find_map(|line| {
            line.strip_prefix("The Fief command is `")?
                .strip_suffix("`.")
        })
        .unwrap();
    let usage_commands: Vec<_> = usage
        .split(" | ")
        .map(|command| command.strip_prefix("fief ").unwrap())
        .collect();
    let executable_prefix = format!("- `{executable} ");
    let skill_commands: Vec<_> = skill
        .lines()
        .filter_map(|line| {
            let (invocation, _) = line.strip_prefix(&executable_prefix)?.split_once("`: ")?;
            Some(invocation)
        })
        .collect();
    assert_eq!(skill_commands, usage_commands);
}

#[test]
fn skill_installs_and_replaces_only_its_document() {
    let scratch = tempfile::tempdir().unwrap();
    let scratch_path = scratch.path().canonicalize().unwrap();
    let skills = scratch_path.join("agent skills");
    fs::create_dir(&skills).unwrap();
    let output = Command::new(FIEF)
        .current_dir(&skills)
        .arg("skill")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(fs::read_dir(&skills).unwrap().next().is_none());

    let directory = skills.join("fief");
    let document = directory.join("SKILL.md");
    let install = || {
        let installed = Command::new(FIEF)
            .current_dir(&scratch_path)
            .args(["skill", "agent skills"])
            .output()
            .unwrap();
        assert!(installed.status.success(), "{:?}", installed.stderr);
        let reported = String::from_utf8(installed.stdout).unwrap();
        let reported = Path::new(reported.strip_suffix('\n').unwrap());
        assert!(reported.is_absolute());
        assert_eq!(reported, document);
        assert_eq!(fs::read(&document).unwrap(), output.stdout);
        assert_eq!(
            fs::metadata(&document).unwrap().permissions().mode() & 0o7777,
            0o644
        );
        assert!(output.stdout.starts_with(b"---\nname: fief\n"));
        for (parent, expected) in [(&skills, &directory), (&directory, &document)] {
            let entries: Vec<_> = fs::read_dir(parent)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            assert_eq!(entries.as_slice(), std::slice::from_ref(expected));
        }
    };

    install();
    fs::write(&document, "outdated skill").unwrap();
    fs::set_permissions(&document, fs::Permissions::from_mode(0o600)).unwrap();
    let previous = scratch_path.join("previous skill");
    fs::hard_link(&document, &previous).unwrap();
    install();
    assert_eq!(fs::read_to_string(&previous).unwrap(), "outdated skill");
}

#[test]
fn skill_creates_a_missing_nested_skills_folder() {
    let scratch = tempfile::tempdir().unwrap();
    let scratch_path = scratch.path().canonicalize().unwrap();
    let skills = scratch_path.join("agent").join("skills");
    let document = skills.join("fief").join("SKILL.md");

    let installed = Command::new(FIEF)
        .arg("skill")
        .arg(&skills)
        .output()
        .unwrap();
    assert!(installed.status.success(), "{:?}", installed.stderr);
    assert_eq!(
        installed.stdout,
        format!("{}\n", document.display()).as_bytes()
    );
    let printed = Command::new(FIEF).arg("skill").output().unwrap();
    assert!(printed.status.success());
    assert_eq!(fs::read(document).unwrap(), printed.stdout);
}

#[test]
fn skill_rejects_invalid_install_destinations_and_extra_arguments() {
    let scratch = tempfile::tempdir().unwrap();
    let install = |folder: &Path, expected_in_error: &Path| {
        let output = Command::new(FIEF)
            .arg("skill")
            .arg(folder)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(
            error.contains(expected_in_error.to_str().unwrap()),
            "{error}"
        );
    };
    let extra = Command::new(FIEF)
        .arg("skill")
        .arg(scratch.path())
        .arg("extra")
        .output()
        .unwrap();
    let unknown = Command::new(FIEF).arg("unknown").output().unwrap();
    assert_eq!(extra.status.code(), Some(2));
    assert!(extra.stdout.is_empty());
    assert_eq!(extra.stderr, unknown.stderr);
    assert!(fs::read_dir(scratch.path()).unwrap().next().is_none());

    let skills_file = scratch.path().join("skills");
    let fief_file = scratch.path().join("fief");
    fs::write(&skills_file, "skills path is a file").unwrap();
    fs::write(&fief_file, "fief path is a file").unwrap();
    install(&skills_file, &skills_file);
    install(scratch.path(), &fief_file);
    assert_eq!(
        fs::read_to_string(&skills_file).unwrap(),
        "skills path is a file"
    );
    assert_eq!(
        fs::read_to_string(&fief_file).unwrap(),
        "fief path is a file"
    );
    assert_eq!(fs::read_dir(scratch.path()).unwrap().count(), 2);
}

#[test]
fn skill_installs_into_a_symlinked_directory() {
    let scratch = tempfile::tempdir().unwrap();
    let scratch_path = scratch.path().canonicalize().unwrap();
    let skills = scratch_path.join("skills");
    let target = scratch_path.join("shared");
    fs::create_dir(&skills).unwrap();
    fs::create_dir(&target).unwrap();
    let link = skills.join("fief");
    symlink(&target, &link).unwrap();

    let output = Command::new(FIEF)
        .arg("skill")
        .arg(&skills)
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    assert_eq!(
        output.stdout,
        format!("{}\n", link.join("SKILL.md").display()).as_bytes()
    );
    assert_eq!(fs::read_link(&link).unwrap(), target);
    let printed = Command::new(FIEF).arg("skill").output().unwrap();
    assert!(printed.status.success());
    assert_eq!(fs::read(target.join("SKILL.md")).unwrap(), printed.stdout);
    assert_eq!(fs::read_dir(&target).unwrap().count(), 1);
}

#[test]
fn skill_rejects_a_dangling_symlink_without_changing_it() {
    let scratch = tempfile::tempdir().unwrap();
    let link = scratch.path().join("fief");
    let missing = scratch.path().join("missing");
    symlink(&missing, &link).unwrap();

    let output = Command::new(FIEF)
        .arg("skill")
        .arg(scratch.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains(link.to_str().unwrap())
    );
    assert_eq!(fs::read_link(&link).unwrap(), missing);
    assert_eq!(fs::read_dir(scratch.path()).unwrap().count(), 1);
}
