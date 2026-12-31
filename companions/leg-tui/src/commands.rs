//! The commands a person types in the composer, as in `/help`.

use super::PaletteAction;

/// What a command does. Most run the palette action of the same purpose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CommandAction {
    Palette(PaletteAction),
    Status,
    CopyAnswer,
    AddDirectory,
    Model,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Command {
    pub(super) name: &'static str,
    /// Another name that works but is not listed.
    alias: Option<&'static str>,
    /// The argument the list shows after the name; empty when it takes none,
    /// and in brackets when the command also runs without it.
    pub(super) argument: &'static str,
    /// The list row next to the name; at most 27 columns, for 48-column frames.
    pub(super) summary: &'static str,
    pub(super) action: CommandAction,
}

impl Command {
    /// Whether the command cannot run without its argument.
    pub(super) fn needs_argument(&self) -> bool {
        self.argument.starts_with('<')
    }
}

const fn command(name: &'static str, summary: &'static str, action: CommandAction) -> Command {
    Command {
        name,
        alias: None,
        argument: "",
        summary,
        action,
    }
}

/// Every command, in the order the list shows them.
pub(super) const COMMANDS: [Command; 11] = [
    Command {
        alias: Some("/clear"),
        ..command(
            "/new",
            "Start a new session",
            CommandAction::Palette(PaletteAction::NewConversation),
        )
    },
    command(
        "/resume",
        "Open another session",
        CommandAction::Palette(PaletteAction::Sessions),
    ),
    command(
        "/rename",
        "Rename this session",
        CommandAction::Palette(PaletteAction::Rename),
    ),
    Command {
        argument: "[name]",
        ..command("/model", "Show or set the model", CommandAction::Model)
    },
    command("/status", "Show model and session", CommandAction::Status),
    command("/copy", "Copy the last answer", CommandAction::CopyAnswer),
    command(
        "/export",
        "Export the transcript",
        CommandAction::Palette(PaletteAction::Export),
    ),
    command(
        "/settings",
        "Provider settings",
        CommandAction::Palette(PaletteAction::ProviderSettings),
    ),
    Command {
        argument: "<path>",
        ..command("/add-dir", "Add a folder", CommandAction::AddDirectory)
    },
    command(
        "/help",
        "Keyboard help",
        CommandAction::Palette(PaletteAction::Help),
    ),
    Command {
        alias: Some("/exit"),
        ..command(
            "/quit",
            "Save drafts and exit",
            CommandAction::Palette(PaletteAction::Exit),
        )
    },
];

/// A draft that is a command and not a prompt.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ParsedCommand<'a> {
    Known {
        command: &'static Command,
        argument: &'a str,
    },
    Unknown(&'a str),
}

/// Reads a one-line draft whose first word is `/` and a lowercase name.
/// `None` means the draft is a prompt, as `/tmp/x.md` is.
pub(super) fn parse(draft: &str) -> Option<ParsedCommand<'_>> {
    if draft.contains(['\n', '\r']) {
        return None;
    }
    let blank = [' ', '\t'];
    let text = draft.trim_matches(blank);
    let (name, argument) = text.split_once(blank).unwrap_or((text, ""));
    if !name
        .strip_prefix('/')?
        .starts_with(|c: char| c.is_ascii_lowercase())
        || !is_partial_name(name)
    {
        return None;
    }
    Some(
        match COMMANDS
            .iter()
            .find(|command| command.name == name || command.alias == Some(name))
        {
            Some(command) => ParsedCommand::Known {
                command,
                argument: argument.trim_matches(blank),
            },
            None => ParsedCommand::Unknown(name),
        },
    )
}

/// Whether the draft is `/` and the start of a name, which filters the list.
pub(super) fn is_partial_name(draft: &str) -> bool {
    draft.strip_prefix('/').is_some_and(|name| {
        name.chars()
            .all(|character| character.is_ascii_lowercase() || character == '-')
    })
}

/// The commands whose name starts with the draft, then those whose other name
/// does.
pub(super) fn matching(draft: &str) -> Vec<&'static Command> {
    let by_name = |command: &&Command| command.name.starts_with(draft);
    let by_alias = |command: &&Command| {
        !by_name(command) && command.alias.is_some_and(|alias| alias.starts_with(draft))
    };
    COMMANDS
        .iter()
        .filter(by_name)
        .chain(COMMANDS.iter().filter(by_alias))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{COMMANDS, ParsedCommand, matching, parse};

    fn names(draft: &str) -> Vec<&'static str> {
        matching(draft).iter().map(|command| command.name).collect()
    }

    #[test]
    fn a_first_word_of_lowercase_letters_is_a_command() {
        for (draft, name, argument) in [
            ("/help", "/help", ""),
            ("  /help ", "/help", ""),
            ("/help me  now", "/help", "me  now"),
            ("/clear", "/new", ""),
            ("/exit", "/quit", ""),
            ("/add-dir a b", "/add-dir", "a b"),
        ] {
            match parse(draft) {
                Some(ParsedCommand::Known {
                    command,
                    argument: found,
                }) => assert_eq!((command.name, found), (name, argument), "{draft:?}"),
                other => panic!("{draft:?} is {other:?}"),
            }
        }
        for (draft, name) in [("/hepl", "/hepl"), ("/tmp is full", "/tmp"), ("/a-", "/a-")] {
            assert_eq!(
                parse(draft),
                Some(ParsedCommand::Unknown(name)),
                "{draft:?}"
            );
        }
    }

    #[test]
    fn everything_else_is_a_prompt() {
        for draft in [
            "",
            "/",
            "/ help",
            "//help",
            "/-help",
            "/Help",
            "/help2",
            "/help.",
            "/tmp/x.md",
            "/home/a do this",
            "please /help",
            "/help\nme",
            "/help\n",
            "/help\u{F0000}",
        ] {
            assert_eq!(parse(draft), None, "{draft:?}");
        }
    }

    #[test]
    fn letters_filter_by_name_before_the_other_name() {
        assert_eq!(names("/").len(), COMMANDS.len());
        assert_eq!(names("/re"), ["/resume", "/rename"]);
        assert_eq!(names("/c"), ["/copy", "/new"]);
        assert_eq!(names("/ex"), ["/export", "/quit"]);
        assert_eq!(names("/exit"), ["/quit"]);
        assert!(names("/hepl").is_empty());
    }
}
