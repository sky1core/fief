use fief_external::{agent_skill::render_skill, unix_command::shell_quoted};
use std::{ffi::OsString, io};

pub const SKILL_NAME: &str = "fief";
const SKILL_DESCRIPTION: &str = "Use the Fief command line. Use it to delete files and folders through Fief Trash instead of rm or trash, and for the other Fief commands listed here.";

#[derive(Clone, Copy)]
pub enum Command {
    Trash(TrashCommand),
    Hooks,
    Hook,
    Skill,
}

#[derive(Clone, Copy)]
pub enum TrashCommand {
    Put,
    List,
    Restore,
}

#[derive(Clone, Copy)]
enum Arguments {
    None,
    OneOrMore(&'static str),
    Optional(&'static str),
}

impl Arguments {
    fn accepts(self, arguments: &[OsString]) -> bool {
        match self {
            Self::None => arguments.is_empty(),
            Self::OneOrMore(_) => !arguments.is_empty(),
            Self::Optional(_) => arguments.len() <= 1,
        }
    }
}

struct CommandSpec {
    command: Command,
    words: &'static [&'static str],
    arguments: Arguments,
    text: &'static str,
}

impl CommandSpec {
    fn invocation(&self, executable: &str) -> String {
        let words = self.words.join(" ");
        match self.arguments {
            Arguments::OneOrMore(argument) => format!("{executable} {words} <{argument}>..."),
            Arguments::Optional(argument) => format!("{executable} {words} [<{argument}>]"),
            Arguments::None => format!("{executable} {words}"),
        }
    }
}

const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        command: Command::Trash(TrashCommand::Put),
        words: &["trash", "put"],
        arguments: Arguments::OneOrMore("path"),
        text: "Deletes files and folders by moving them to Fief Trash. Use it instead of `rm` and `trash`: `rm` deletes permanently, and `trash` uses the macOS Trash, which Fief does not manage. Report any failure with the reason Fief prints. In the Codex sandbox, `put` and `restore` write outside the workspace and need the user's approval. Leave the Fief store folders untouched.",
    },
    CommandSpec {
        command: Command::Trash(TrashCommand::List),
        words: &["trash", "list"],
        arguments: Arguments::None,
        text: "Lists stored items with their IDs.",
    },
    CommandSpec {
        command: Command::Trash(TrashCommand::Restore),
        words: &["trash", "restore"],
        arguments: Arguments::OneOrMore("id"),
        text: "Puts stored items back where they were. Items stay restorable until the user deletes them in Fief or Fief's automatic deletion removes them.",
    },
    CommandSpec {
        command: Command::Hooks,
        words: &["hooks"],
        arguments: Arguments::None,
        text: "Prints hook settings for Claude Code and Codex. Applying them is the user's decision; do not change agent settings unless the user asks.",
    },
    CommandSpec {
        command: Command::Hook,
        words: &["hook"],
        arguments: Arguments::None,
        text: "The command those hooks run. Do not run it directly.",
    },
    CommandSpec {
        command: Command::Skill,
        words: &["skill"],
        arguments: Arguments::Optional("skills folder"),
        text: "Prints this skill, or installs it as `<skills folder>/fief/SKILL.md` when a folder is given.",
    },
];

pub fn parse(args: &[OsString]) -> Option<(Command, &[OsString])> {
    COMMANDS.iter().find_map(|spec| {
        let (words, arguments) = args.split_at_checked(spec.words.len())?;
        let matches = words
            .iter()
            .zip(spec.words)
            .all(|(word, name)| word == *name);
        (matches && spec.arguments.accepts(arguments)).then_some((spec.command, arguments))
    })
}

pub fn usage() -> String {
    let commands: Vec<_> = COMMANDS
        .iter()
        .map(|spec| spec.invocation("fief"))
        .collect();
    format!("usage: {}", commands.join(" | "))
}

pub fn skill(executable: &str) -> io::Result<String> {
    let executable = shell_quoted(executable)?;
    let mut body = format!("# Fief CLI\n\nThe Fief command is `{executable}`.\n\n");
    for spec in COMMANDS {
        let invocation = spec.invocation(&executable);
        body.push_str(&format!("- `{invocation}`: {}\n", spec.text));
    }
    Ok(render_skill(SKILL_NAME, SKILL_DESCRIPTION, &body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skill_renders_the_prescribed_document() {
        let document = skill("/Applications/Fief App.app/Contents/MacOS/fief").unwrap();
        let fief = "'/Applications/Fief App.app/Contents/MacOS/fief'";
        assert_eq!(
            document,
            format!(
                r#"---
name: fief
description: Use the Fief command line. Use it to delete files and folders through Fief Trash instead of rm or trash, and for the other Fief commands listed here.
---

# Fief CLI

The Fief command is `{fief}`.

- `{fief} trash put <path>...`: Deletes files and folders by moving them to Fief Trash. Use it instead of `rm` and `trash`: `rm` deletes permanently, and `trash` uses the macOS Trash, which Fief does not manage. Report any failure with the reason Fief prints. In the Codex sandbox, `put` and `restore` write outside the workspace and need the user's approval. Leave the Fief store folders untouched.
- `{fief} trash list`: Lists stored items with their IDs.
- `{fief} trash restore <id>...`: Puts stored items back where they were. Items stay restorable until the user deletes them in Fief or Fief's automatic deletion removes them.
- `{fief} hooks`: Prints hook settings for Claude Code and Codex. Applying them is the user's decision; do not change agent settings unless the user asks.
- `{fief} hook`: The command those hooks run. Do not run it directly.
- `{fief} skill [<skills folder>]`: Prints this skill, or installs it as `<skills folder>/fief/SKILL.md` when a folder is given.
"#
            )
        );
    }
}
