use std::{
    ffi::{OsStr, OsString},
    os::unix::ffi::OsStringExt,
};
#[cfg(target_os = "macos")]
use std::{
    fs::{self, File},
    io::Read,
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::{Path, PathBuf},
};

pub fn program_name(argv0: &[u8]) -> Option<String> {
    let name = argv0.rsplit(|&byte| byte == b'/').next()?;
    let name = name.strip_prefix(b"-").unwrap_or(name);
    (!name.is_empty()).then(|| String::from_utf8_lossy(name).into_owned())
}

pub fn shell_quoted(word: &str) -> std::io::Result<String> {
    shlex::try_quote(word)
        .map(String::from)
        .map_err(std::io::Error::other)
}

pub fn login_shell_argument(name: &OsStr) -> OsString {
    let mut argument = OsString::from("-");
    argument.push(name);
    argument
}

#[cfg(target_os = "macos")]
pub(crate) fn shebang_interpreter(script: &Path) -> Option<String> {
    const SHEBANG_BYTES: usize = 256;
    let mut head = [0u8; SHEBANG_BYTES];
    let read = File::open(script).ok()?.read(&mut head).ok()?;
    let line = head[..read].strip_prefix(b"#!")?;
    let line = &line[..line.iter().position(|&byte| byte == b'\n')?];
    let mut words = line
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|word| !word.is_empty());
    let program = words.next()?;
    let program = if program_name(program)? == "env" {
        words.next()?
    } else {
        program
    };
    program_name(program)
}

#[cfg(target_os = "macos")]
pub(crate) fn path_lookup(path: &OsStr, name: &OsStr) -> Option<PathBuf> {
    path.as_bytes()
        .split(|&byte| byte == b':')
        .filter(|dir| !dir.is_empty())
        .map(|dir| Path::new(OsStr::from_bytes(dir)).join(name))
        .find(|candidate| {
            fs::metadata(candidate)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

pub(crate) fn typed_words<'a>(words: impl Iterator<Item = &'a OsString>) -> Option<Vec<String>> {
    words.map(|word| typed_word(word)).collect()
}

#[cfg(target_os = "macos")]
pub(crate) fn spaced(words: Vec<String>) -> String {
    words.into_iter().map(|word| format!(" {word}")).collect()
}

#[cfg(target_os = "macos")]
pub(crate) fn env_prefix(
    invocation: &crate::macos_process::Invocation,
    name: &str,
) -> Option<String> {
    match invocation.var(name) {
        Some(value) => Some(format!("{name}={} ", typed_word(value)?)),
        None => Some(String::new()),
    }
}

pub(crate) fn typed_word(word: &OsStr) -> Option<String> {
    let word = String::from_utf8(word.to_owned().into_vec()).ok()?;
    if word.chars().any(char::is_control) {
        return None;
    }
    let plain = !word.is_empty()
        && !word.starts_with('=')
        && word
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"%+,-./:=@_".contains(&byte));
    Some(if plain {
        word
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    })
}

pub(crate) fn literal_command_prefix(line: &str) -> &str {
    let mut quote = None;
    let mut escaped = false;
    let mut word_start = 0;
    for (index, byte) in line.bytes().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, byte) {
            (Some(b'\''), b'\'') | (Some(b'"'), b'"') => quote = None,
            (Some(b'\''), _) => {}
            (_, b'\\') => escaped = true,
            (None, b'\'' | b'"') => quote = Some(byte),
            (_, b'$' | b'`') | (None, b'~' | b'*' | b'?' | b'[' | b'{') => {
                return &line[..word_start];
            }
            (None, b'|' | b'&' | b';' | b'<' | b'>' | b'(' | b')' | b'\n') => {
                return &line[..index];
            }
            (None, b' ' | b'\t') => word_start = index + 1,
            _ => {}
        }
    }
    line
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    #[test]
    fn a_typed_option_value_survives_zsh_filename_expansion() {
        for value in ["=zsh", "~", "~/project"] {
            let word = typed_word(OsStr::new(value)).unwrap();
            let output = std::process::Command::new("/bin/zsh")
                .args(["-fc", &format!("printf '%s' {word}")])
                .output()
                .unwrap();
            assert!(output.status.success());
            assert_eq!(output.stdout, value.as_bytes());
        }
    }

    #[test]
    fn words_are_quoted_only_when_the_shell_would_split_or_expand_them() {
        let typed = |word: &str| typed_word(OsStr::new(word));
        assert_eq!(typed("src/main.rs").as_deref(), Some("src/main.rs"));
        assert_eq!(typed("a b").as_deref(), Some("'a b'"));
        assert_eq!(typed("it's").as_deref(), Some(r"'it'\''s'"));
        assert_eq!(typed("$HOME").as_deref(), Some("'$HOME'"));
        assert_eq!(typed("").as_deref(), Some("''"));
        assert_eq!(typed("한글").as_deref(), Some("'한글'"));
        assert_eq!(typed("line\nbreak"), None);
        assert_eq!(typed_word(OsStr::from_bytes(b"\xff")), None);
    }
}
