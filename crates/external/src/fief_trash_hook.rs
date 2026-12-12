use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::{self, Read},
    path::{Path, PathBuf},
};

#[derive(Debug)]
pub enum HookInput {
    Bash(ShellCommand),
    Patch { cwd: PathBuf, edits: Vec<PatchEdit> },
    FileEdit(PathBuf),
    Other,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum ShellCommand {
    Script(String),
    Args(Vec<String>),
}

#[derive(Debug)]
pub enum PatchEdit {
    Delete,
    Write(PathBuf),
}

pub fn read_hook_input(read: impl Read) -> io::Result<HookInput> {
    #[derive(Deserialize)]
    struct Payload {
        tool_name: String,
        tool_input: Value,
        cwd: PathBuf,
    }

    let input: Payload = serde_json::from_reader(read)?;
    if !input.cwd.is_absolute() || !input.tool_input.is_object() {
        return Err(malformed(
            "expected an absolute cwd and an object for tool_input",
        ));
    }
    let command = || {
        input
            .tool_input
            .get("command")
            .cloned()
            .ok_or_else(|| malformed("missing command"))
    };
    Ok(match input.tool_name.as_str() {
        "Bash" => HookInput::Bash(serde_json::from_value(command()?)?),
        "apply_patch" => {
            let text: String = serde_json::from_value(command()?)?;
            let mut edits = Vec::new();
            for line in text.lines() {
                if line.starts_with("*** Delete File:") {
                    edits.push(PatchEdit::Delete);
                    continue;
                }
                for prefix in ["*** Add File:", "*** Update File:", "*** Move to:"] {
                    if let Some(path) = line.strip_prefix(prefix) {
                        let path = path.trim();
                        if path.is_empty() {
                            return Err(malformed("the patch edit has no path"));
                        }
                        edits.push(PatchEdit::Write(input.cwd.join(path)));
                        break;
                    }
                }
            }
            HookInput::Patch {
                cwd: input.cwd,
                edits,
            }
        }
        "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
            let field = if input.tool_name == "NotebookEdit" {
                "notebook_path"
            } else {
                "file_path"
            };
            let path = input
                .tool_input
                .get(field)
                .and_then(Value::as_str)
                .filter(|path| !path.is_empty() && !path.contains('\0'))
                .ok_or_else(|| malformed(&format!("expected a path in {field}")))?;
            HookInput::FileEdit(input.cwd.join(path))
        }
        _ => HookInput::Other,
    })
}

fn malformed(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

pub fn deny_output(reason: &str) -> Value {
    json!({"hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "deny",
        "permissionDecisionReason": reason
    }})
}

pub fn hook_settings(executable: &str) -> io::Result<String> {
    let quoted = crate::unix_command::shell_quoted(executable)?;
    let settings = |matcher| {
        serde_json::to_string_pretty(&json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": matcher,
                    "hooks": [{
                        "type": "command",
                        "command": format!("{quoted} hook || exit 2"),
                        "timeout": 10,
                        "onFailure": "block"
                    }]
                }]
            }
        }))
    };
    Ok(format!(
        "Claude Code — ~/.claude/settings.json\n{}\n\n\
         Codex — ~/.codex/hooks.json\n{}\n\n\
         Codex — ~/.codex/rules/default.rules\n\
         prefix_rule(pattern=[[\"rm\", \"/bin/rm\", \"trash\", \"/usr/bin/trash\"]], decision=\"forbidden\")\n\n\
         Codex runs a new or changed hook only after you trust it in Codex's hook review.\n",
        settings("Bash|Write|Edit|MultiEdit|NotebookEdit")?,
        settings("^(Bash|apply_patch)$")?,
    ))
}

pub fn resolved_edit_path(path: &Path) -> io::Result<PathBuf> {
    match path.canonicalize() {
        Ok(path) => return Ok(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let parent = path
        .parent()
        .ok_or_else(|| malformed("invalid edit path"))?;
    let parent = resolved_edit_path(parent)?;
    match path.components().next_back() {
        Some(std::path::Component::ParentDir) => Ok(parent.parent().unwrap_or(&parent).to_owned()),
        Some(std::path::Component::Normal(name)) => Ok(parent.join(name)),
        _ => Err(malformed("invalid edit path")),
    }
}

#[derive(Debug)]
pub struct SimpleCommand(pub Vec<String>);

pub fn shell_commands(script: &str) -> io::Result<Vec<SimpleCommand>> {
    let mut parser = ShellWords {
        chars: script.chars().peekable(),
        commands: Vec::new(),
    };
    parser.commands_until(None, 0)?;
    Ok(parser.commands)
}

struct ShellWords<'a> {
    chars: std::iter::Peekable<std::str::Chars<'a>>,
    commands: Vec<SimpleCommand>,
}

#[derive(Default)]
struct CommandWords {
    words: Vec<String>,
    word: Option<String>,
    quoted: bool,
    redirect: Option<Redirect>,
    here_documents: Vec<HereDocument>,
}

enum Redirect {
    File,
    HereDocument { strip_tabs: bool },
}

struct HereDocument {
    delimiter: String,
    strip_tabs: bool,
    expand: bool,
}

impl CommandWords {
    fn push(&mut self, ch: char) {
        self.word.get_or_insert_default().push(ch);
    }

    fn finish_word(&mut self) {
        let Some(word) = self.word.take() else { return };
        let quoted = std::mem::take(&mut self.quoted);
        match self.redirect.take() {
            Some(Redirect::File) => {}
            Some(Redirect::HereDocument { strip_tabs }) => {
                self.here_documents.push(HereDocument {
                    delimiter: word,
                    strip_tabs,
                    expand: !quoted,
                });
            }
            None => self.words.push(word),
        }
    }

    fn finish_command(&mut self, commands: &mut Vec<SimpleCommand>) {
        self.finish_word();
        if !self.words.is_empty() {
            commands.push(SimpleCommand(std::mem::take(&mut self.words)));
        }
    }

    fn in_delimiter(&self) -> bool {
        matches!(self.redirect, Some(Redirect::HereDocument { .. }))
    }
}

impl ShellWords<'_> {
    fn commands_until(&mut self, closer: Option<char>, depth: usize) -> io::Result<()> {
        if depth > 64 {
            return Err(malformed("shell nesting exceeds 64 levels"));
        }
        let mut command = CommandWords::default();
        let mut quote = None;
        while let Some(ch) = self.chars.next() {
            if quote.is_none() && Some(ch) == closer {
                command.finish_command(&mut self.commands);
                return Ok(());
            }
            match (quote, ch) {
                (Some('\''), '\'') | (Some('"'), '"') => quote = None,
                (Some('\''), _) => command.push(ch),
                (None, '\'' | '"') => {
                    quote = Some(ch);
                    command.word.get_or_insert_default();
                    command.quoted = true;
                }
                (_, '\\') => match self.chars.next() {
                    Some('\n') => {}
                    Some(next) => {
                        command.quoted = true;
                        if quote == Some('"') && !matches!(next, '"' | '\\' | '$' | '\x60') {
                            command.push('\\');
                        }
                        command.push(next);
                    }
                    None => return Err(malformed("incomplete shell escape")),
                },
                (_, '$') if !command.in_delimiter() && self.chars.next_if_eq(&'(').is_some() => {
                    self.commands_until(Some(')'), depth + 1)?;
                    command.push('$');
                }
                (_, '\x60') if !command.in_delimiter() => {
                    self.commands_until(Some('\x60'), depth + 1)?;
                    command.push('$');
                }
                (_, _) if quote.is_some() => command.push(ch),
                (None, '#') if command.word.is_none() => {
                    while self.chars.next_if(|ch| *ch != '\n').is_some() {}
                }
                (None, '(') => {
                    command.finish_command(&mut self.commands);
                    self.commands_until(Some(')'), depth + 1)?;
                }
                (None, '\n') => {
                    command.finish_command(&mut self.commands);
                    self.read_here_documents(std::mem::take(&mut command.here_documents), depth)?;
                }
                (None, ';' | '&' | '|' | ')') => command.finish_command(&mut self.commands),
                (None, '{' | '}')
                    if command.word.is_none()
                        && self.chars.peek().is_none_or(|next| {
                            next.is_ascii_whitespace()
                                || matches!(next, ';' | '&' | '|' | '(' | ')')
                        }) =>
                {
                    command.finish_command(&mut self.commands)
                }
                (None, '<' | '>') => {
                    if !command.quoted
                        && command.redirect.is_none()
                        && command
                            .word
                            .as_ref()
                            .is_some_and(|w| w.bytes().all(|b| b.is_ascii_digit()))
                    {
                        command.word = None;
                    }
                    command.finish_word();
                    command.redirect = Some(self.redirect(ch));
                }
                (None, ' ' | '\t' | '\r') => command.finish_word(),
                _ => command.push(ch),
            }
        }
        if quote.is_some() || closer.is_some() {
            return Err(malformed("unclosed shell quote or group"));
        }
        command.finish_command(&mut self.commands);
        self.read_here_documents(command.here_documents, depth)
    }

    fn redirect(&mut self, ch: char) -> Redirect {
        if ch == '<'
            && self.chars.next_if_eq(&'<').is_some()
            && self.chars.next_if_eq(&'<').is_none()
        {
            return Redirect::HereDocument {
                strip_tabs: self.chars.next_if_eq(&'-').is_some(),
            };
        }
        while self
            .chars
            .next_if(|next| matches!(next, '<' | '>' | '&' | '|'))
            .is_some()
        {}
        Redirect::File
    }

    fn read_here_documents(
        &mut self,
        documents: Vec<HereDocument>,
        depth: usize,
    ) -> io::Result<()> {
        for doc in documents {
            let mut body = String::new();
            while self.chars.peek().is_some() {
                let line: String = self.chars.by_ref().take_while(|ch| *ch != '\n').collect();
                let content = if doc.strip_tabs {
                    line.trim_start_matches('\t')
                } else {
                    &line
                };
                if content == doc.delimiter {
                    break;
                }
                if doc.expand {
                    body.push_str(content);
                    body.push('\n');
                }
            }
            if doc.expand {
                let mut parser = ShellWords {
                    chars: body.chars().peekable(),
                    commands: Vec::new(),
                };
                while let Some(ch) = parser.chars.next() {
                    match ch {
                        '\\' => {
                            parser.chars.next();
                        }
                        '$' if parser.chars.next_if_eq(&'(').is_some() => {
                            parser.commands_until(Some(')'), depth + 1)?;
                        }
                        '\x60' => parser.commands_until(Some('\x60'), depth + 1)?,
                        _ => {}
                    }
                }
                self.commands.append(&mut parser.commands);
            }
        }
        Ok(())
    }
}
