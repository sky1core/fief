use std::{ffi::OsString, io, os::unix::ffi::OsStringExt, path::Path, process::Command};

pub fn user_temp_dir() -> io::Result<OsString> {
    let directory = read_value("/usr/bin/getconf", &["DARWIN_USER_TEMP_DIR"])?;
    if !Path::new(&directory).is_absolute() || directory == "/var/tmp/" {
        return Err(io::Error::other("no macOS user temporary directory"));
    }
    Ok(directory)
}

pub fn ssh_auth_sock() -> io::Result<Option<OsString>> {
    let socket = read_value("/bin/launchctl", &["getenv", "SSH_AUTH_SOCK"])?;
    Ok((!socket.is_empty()).then_some(socket))
}

fn read_value(program: &str, args: &[&str]) -> io::Result<OsString> {
    let output = Command::new(program)
        .args(args)
        .env_clear()
        .output()
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("cannot run {program} {}: {error}", args.join(" ")),
            )
        })?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "{program} {} failed ({}): {}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let mut value = output.stdout;
    if value.last() == Some(&b'\n') {
        value.pop();
    }
    Ok(OsString::from_vec(value))
}
