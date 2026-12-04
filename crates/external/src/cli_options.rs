use std::{ffi::OsString, os::unix::ffi::OsStrExt};

#[derive(Clone, Copy)]
pub(crate) enum Takes {
    Nothing,
    Value,
    OptionalValue,
    Values,
    ConversationId,
}

fn option(word: &OsString) -> bool {
    word.as_bytes().starts_with(b"-") && word != "-" && word != "--"
}

pub(crate) fn option_name(word: &OsString) -> &[u8] {
    let bytes = word.as_bytes();
    bytes.split(|&byte| byte == b'=').next().unwrap_or(bytes)
}

pub(crate) fn conversation_id(word: &OsString) -> bool {
    word.to_str()
        .is_some_and(|word| uuid::Uuid::parse_str(word).is_ok())
}

pub(crate) fn listed(names: &[&str], name: &[u8]) -> bool {
    names.iter().any(|listed| listed.as_bytes() == name)
}

pub(crate) fn option_groups(
    args: &[OsString],
    takes: impl Fn(&[u8]) -> Takes,
) -> Option<Vec<&[OsString]>> {
    let mut groups = Vec::new();
    let mut start = 0;
    while let Some(word) = args.get(start) {
        if !option(word) {
            return None;
        }
        let value_at = |at: usize| args.get(at).filter(|next| !option(next));
        let mut end = start + 1;
        if !word.as_bytes().contains(&b'=') {
            match takes(option_name(word)) {
                Takes::Nothing => {}
                Takes::Value => end = (end + 1).min(args.len()),
                Takes::OptionalValue => end += usize::from(value_at(end).is_some()),
                Takes::Values => {
                    while value_at(end).is_some() {
                        end += 1;
                    }
                }
                Takes::ConversationId => {
                    end += usize::from(args.get(end).is_some_and(conversation_id))
                }
            }
        }
        groups.push(&args[start..end]);
        start = end;
    }
    Some(groups)
}
