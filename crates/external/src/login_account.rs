use std::{
    ffi::{CStr, OsStr, OsString},
    io,
    mem::MaybeUninit,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    ptr,
};

pub struct LoginAccount {
    pub home: PathBuf,
    pub name: OsString,
    pub shell: PathBuf,
}

pub fn login_account() -> io::Result<LoginAccount> {
    let mut buffer = vec![0 as libc::c_char; 4096];
    loop {
        let mut entry = MaybeUninit::<libc::passwd>::uninit();
        let mut result = ptr::null_mut();
        let status = unsafe {
            libc::getpwuid_r(
                libc::getuid(),
                entry.as_mut_ptr(),
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut result,
            )
        };
        if status == libc::ERANGE {
            buffer.resize(buffer.len() * 2, 0);
            continue;
        }
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status));
        }
        if result.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no passwd entry for the current user",
            ));
        }
        let entry = unsafe { entry.assume_init() };
        let field = |value: *const libc::c_char, name| {
            if !value.is_null() {
                let value = unsafe { CStr::from_ptr(value) }.to_bytes();
                if !value.is_empty() {
                    return Ok(OsStr::from_bytes(value).to_owned());
                }
            }
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("the passwd entry has no {name}"),
            ))
        };
        return Ok(LoginAccount {
            home: field(entry.pw_dir, "home directory")?.into(),
            name: field(entry.pw_name, "user name")?,
            shell: field(entry.pw_shell, "login shell")?.into(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn account_home_is_available_without_home_in_the_environment() {
        if std::env::var_os("HOME").is_some() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "login_account::tests::account_home_is_available_without_home_in_the_environment",
                ])
                .env_remove("HOME")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let account = login_account().unwrap();
        assert!(account.home.is_absolute());
    }
}
