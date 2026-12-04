use std::{
    path::Path,
    process::{Command, Stdio},
};

pub fn system_locale() -> Option<String> {
    let locale = Command::new("/usr/bin/defaults")
        .args(["read", "-g", "AppleLocale"])
        .env_clear()
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok());
    locale
        .and_then(|locale| {
            locale
                .trim()
                .split('@')
                .next()
                .map(|locale| format!("{locale}.UTF-8"))
        })
        .filter(|lang| Path::new("/usr/share/locale").join(lang).is_dir())
}
