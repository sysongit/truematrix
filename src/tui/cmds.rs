//! The `/commands`: one table for the dispatcher's documentation, the help
//! screen, the faded hints in the composer and Tab completion.

pub struct Cmd {
    pub name: &'static str,
    /// Other names that work too.
    pub aliases: &'static [&'static str],
    /// Argument syntax, e.g. "<path>" or "[@user:server]".
    pub args: &'static str,
    pub help: &'static str,
}

pub const COMMANDS: &[Cmd] = &[
    Cmd {
        name: "me",
        aliases: &[],
        args: "<text>",
        help: "send an action (* you text)",
    },
    Cmd {
        name: "join",
        aliases: &[],
        args: "[#room:server]",
        help: "join a room, or accept the invite you're looking at",
    },
    Cmd {
        name: "leave",
        aliases: &["part"],
        args: "",
        help: "leave this room (asks first), or decline the invite",
    },
    Cmd {
        name: "dm",
        aliases: &["query"],
        args: "<@user:server>",
        help: "direct message someone (reuses an existing one)",
    },
    Cmd {
        name: "invite",
        aliases: &[],
        args: "<@user:server>",
        help: "invite someone to this room",
    },
    Cmd {
        name: "create",
        aliases: &[],
        args: "<name>",
        help: "new private, encrypted room",
    },
    Cmd {
        name: "upload",
        aliases: &["attach", "file"],
        args: "<path>",
        help: "send a file (as a reply when replying)",
    },
    Cmd {
        name: "export",
        aliases: &[],
        args: "",
        help: "save this room's history as markdown in your downloads",
    },
    Cmd {
        name: "nick",
        aliases: &[],
        args: "<@user:server> [name]",
        help: "your own name for someone (no name: remove it)",
    },
    Cmd {
        name: "label",
        aliases: &[],
        args: "[name]",
        help: "your own name for this room (no name: remove it)",
    },
    Cmd {
        name: "verify",
        aliases: &[],
        args: "[@user:server]",
        help: "verify this device, or someone else",
    },
    Cmd {
        name: "encryption",
        aliases: &["e2ee"],
        args: "",
        help: "encryption panel (C-x e)",
    },
    Cmd {
        name: "help",
        aliases: &[],
        args: "",
        help: "keys and commands (F1)",
    },
    Cmd {
        name: "quit",
        aliases: &[],
        args: "",
        help: "quit (C-x C-c)",
    },
];

impl std::fmt::Debug for Cmd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "/{}", self.name)
    }
}

impl PartialEq for Cmd {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

/// The command a name (or alias) refers to.
pub fn find(name: &str) -> Option<&'static Cmd> {
    COMMANDS
        .iter()
        .find(|c| c.name == name || c.aliases.contains(&name))
}

/// Commands whose name starts with `prefix`.
pub fn matching(prefix: &str) -> Vec<&'static Cmd> {
    COMMANDS
        .iter()
        .filter(|c| c.name.starts_with(prefix))
        .collect()
}

/// What to show, faded, after what's typed in the composer.
#[derive(Debug, PartialEq)]
pub enum Hint {
    /// Typing a command name: the rest of the (first) matching name, its
    /// arguments and help; `others` are further matches.
    Name {
        rest: &'static str,
        cmd: &'static Cmd,
        others: Vec<&'static str>,
    },
    /// After a complete command and a space, before any argument.
    Args(&'static Cmd),
}

pub fn hint(text: &str) -> Option<Hint> {
    let line = text.strip_prefix('/')?;
    if line.starts_with('/') || line.contains('\n') {
        return None;
    }
    match line.split_once(' ') {
        None => {
            let found = matching(line);
            let (first, others) = found.split_first()?;
            Some(Hint::Name {
                rest: &first.name[line.len()..],
                cmd: first,
                others: others.iter().map(|c| c.name).collect(),
            })
        }
        Some((name, "")) => find(name).filter(|c| !c.args.is_empty()).map(Hint::Args),
        Some(_) => None,
    }
}

/// Tab on a partial command name: the text to insert (the common part of
/// the matches, plus a space when only one is left).
pub fn complete(text: &str) -> Option<String> {
    let line = text.strip_prefix('/')?;
    if line.contains(' ') || line.contains('\n') || line.starts_with('/') {
        return None;
    }
    let found = matching(line);
    match found.as_slice() {
        [] => None,
        [one] => Some(format!("{} ", &one.name[line.len()..])),
        many => {
            let first = many[0].name;
            let common = (line.len()..=first.len())
                .rev()
                .find(|&n| many.iter().all(|c| c.name.starts_with(&first[..n])))
                .unwrap_or(line.len());
            Some(first[line.len()..common].to_owned()).filter(|s| !s.is_empty())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hints() {
        match hint("/up") {
            Some(Hint::Name { rest, cmd, others }) => {
                assert_eq!(rest, "load");
                assert_eq!(cmd.name, "upload");
                assert!(others.is_empty());
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(hint("/upload "), Some(Hint::Args(c)) if c.name == "upload"));
        assert!(matches!(hint("/file "), Some(Hint::Args(c)) if c.name == "upload"));
        assert_eq!(hint("/upload x"), None);
        assert_eq!(hint("/leave "), None);
        assert_eq!(hint("hello"), None);
        assert_eq!(hint("//x"), None);
        assert_eq!(hint("/zzz"), None);
    }

    #[test]
    fn completion() {
        assert_eq!(complete("/up").as_deref(), Some("load "));
        // leave and label share only "l": nothing to add.
        assert_eq!(complete("/l"), None);
        // encryption and export share only "e".
        assert_eq!(complete("/e"), None);
        assert_eq!(complete("/en").as_deref(), Some("cryption "));
        assert_eq!(complete("/ex").as_deref(), Some("port "));
        assert_eq!(complete("/upload x"), None);
    }
}
