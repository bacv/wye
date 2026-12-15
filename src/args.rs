use std::{ffi::OsString, slice, str::FromStr};

const END_OF_FLAGS: &str = "--";

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ArgsError {
    #[error("unknown flag {0}; see wye --help")]
    UnknownFlag(String),
    #[error("{0} needs a value")]
    MissingValue(String),
    #[error("too many arguments; see wye --help")]
    TooManyArguments,
    #[error("{flag} takes {expected}, not {value:?}")]
    BadValue {
        flag: String,
        expected: &'static str,
        value: String,
    },
}

/// A flag's names, the first being the one to ask for it by.
pub struct Flag {
    pub names: &'static [&'static str],
    pub takes_value: bool,
}

pub struct Args {
    pub positional: Vec<OsString>,
    given: Vec<Given>,
}

struct Given {
    name: &'static str,
    value: Option<OsString>,
}

impl Flag {
    #[must_use]
    pub const fn switch(names: &'static [&'static str]) -> Self {
        assert!(!names.is_empty(), "a flag needs a name");

        Self {
            names,
            takes_value: false,
        }
    }

    #[must_use]
    pub const fn with_value(names: &'static [&'static str]) -> Self {
        assert!(!names.is_empty(), "a flag needs a name");

        Self {
            names,
            takes_value: true,
        }
    }

    const fn name(&self) -> &'static str {
        self.names[0]
    }

    fn is_called(&self, arg: &OsString) -> bool {
        self.names.iter().any(|name| arg == name)
    }
}

impl Args {
    /// Flags and up to `max_positional` other arguments, in any order.
    pub fn parse(
        args: &[OsString],
        known_flags: &[Flag],
        max_positional: usize,
    ) -> Result<Self, ArgsError> {
        let parsed = Self::parse_flags(args, known_flags, false)?;
        if parsed.positional.len() > max_positional {
            return Err(ArgsError::TooManyArguments);
        }

        Ok(parsed)
    }

    /// Flags up to the first other argument, which starts a command line
    /// that is kept as it is.
    pub fn parse_command(args: &[OsString], known_flags: &[Flag]) -> Result<Self, ArgsError> {
        Self::parse_flags(args, known_flags, true)
    }

    #[must_use]
    pub fn has(&self, flag: &str) -> bool {
        self.given.iter().any(|given| given.name == flag)
    }

    pub fn value<T: FromStr>(
        &self,
        flag: &str,
        expected: &'static str,
    ) -> Result<Option<T>, ArgsError> {
        let Some(raw) = self.last_value(flag) else {
            return Ok(None);
        };

        parse_value(raw, flag, expected).map(Some)
    }

    /// The value of a flag as it was given.
    #[must_use]
    pub fn raw(&self, flag: &str) -> Option<&OsString> {
        self.last_value(flag)
    }

    /// The first positional argument, parsed.
    pub fn first<T: FromStr>(&self, expected: &'static str) -> Result<Option<T>, ArgsError> {
        self.nth(0, expected)
    }

    /// The positional argument at `index`, parsed.
    pub fn nth<T: FromStr>(
        &self,
        index: usize,
        expected: &'static str,
    ) -> Result<Option<T>, ArgsError> {
        let Some(raw) = self.positional.get(index) else {
            return Ok(None);
        };

        parse_value(raw, "the argument", expected).map(Some)
    }

    fn parse_flags(
        args: &[OsString],
        known_flags: &[Flag],
        command_follows: bool,
    ) -> Result<Self, ArgsError> {
        let mut parsed = Self {
            positional: Vec::new(),
            given: Vec::new(),
        };
        let mut rest = args.iter();
        while let Some(arg) = rest.next() {
            if arg == END_OF_FLAGS {
                parsed.positional.extend(rest.cloned());
                break;
            }
            if looks_like_flag(arg) {
                parsed.given.push(take_flag(arg, &mut rest, known_flags)?);
            } else {
                parsed.positional.push(arg.clone());
                if command_follows {
                    parsed.positional.extend(rest.cloned());
                    break;
                }
            }
        }

        Ok(parsed)
    }

    fn last_value(&self, flag: &str) -> Option<&OsString> {
        self.given
            .iter()
            .rev()
            .find(|given| given.name == flag)?
            .value
            .as_ref()
    }
}

fn parse_value<T: FromStr>(
    raw: &OsString,
    flag: &str,
    expected: &'static str,
) -> Result<T, ArgsError> {
    let bad_value = || ArgsError::BadValue {
        flag: flag.to_owned(),
        expected,
        value: raw.to_string_lossy().into_owned(),
    };

    raw.to_str()
        .ok_or_else(bad_value)?
        .parse()
        .map_err(|_| bad_value())
}

fn looks_like_flag(arg: &OsString) -> bool {
    let bytes = arg.as_encoded_bytes();

    bytes.len() > 1 && bytes.starts_with(b"-")
}

fn take_flag(
    arg: &OsString,
    rest: &mut slice::Iter<'_, OsString>,
    known_flags: &[Flag],
) -> Result<Given, ArgsError> {
    let flag = known_flags
        .iter()
        .find(|flag| flag.is_called(arg))
        .ok_or_else(|| ArgsError::UnknownFlag(arg.to_string_lossy().into_owned()))?;
    let value = if flag.takes_value {
        let value = rest
            .next()
            .ok_or_else(|| ArgsError::MissingValue(arg.to_string_lossy().into_owned()))?;

        Some(value.clone())
    } else {
        None
    };

    Ok(Given {
        name: flag.name(),
        value,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FLAGS: [Flag; 2] = [
        Flag::switch(&["-d", "--detached"]),
        Flag::with_value(&["-s", "--session"]),
    ];

    fn words(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn parse(args: &[&str]) -> Result<Args, ArgsError> {
        Args::parse(&words(args), &FLAGS, 1)
    }

    #[test]
    fn flags_and_positionals_mix_in_any_order() {
        let args = parse(&["-s", "3", "x", "--detached"]).unwrap();

        assert_eq!(args.positional, words(&["x"]));
        assert!(args.has("-d"));
        assert_eq!(args.value::<u32>("-s", "a number").unwrap(), Some(3));
    }

    #[test]
    fn absent_flags_have_no_value() {
        let args = parse(&[]).unwrap();

        assert!(!args.has("-d"));
        assert_eq!(args.value::<u32>("-s", "a number").unwrap(), None);
        assert_eq!(args.first::<u32>("a number").unwrap(), None);
    }

    #[test]
    fn the_last_of_repeated_values_wins() {
        let args = parse(&["-s", "1", "-s", "2"]).unwrap();

        assert_eq!(args.value::<u32>("-s", "a number").unwrap(), Some(2));
    }

    #[test]
    fn everything_after_double_dash_is_positional() {
        let args = parse(&["--", "-d"]).unwrap();

        assert_eq!(args.positional, words(&["-d"]));
        assert!(!args.has("-d"));
    }

    #[test]
    fn a_command_line_keeps_its_own_flags() {
        let args = Args::parse_command(&words(&["-d", "ls", "-l", "-s"]), &FLAGS).unwrap();

        assert!(args.has("-d"));
        assert_eq!(args.positional, words(&["ls", "-l", "-s"]));
    }

    #[test]
    fn the_first_positional_is_parsed() {
        assert_eq!(parse(&["7"]).unwrap().first::<u32>("a number"), Ok(Some(7)));
        assert!(parse(&["x"]).unwrap().first::<u32>("a number").is_err());
    }

    #[test]
    fn mistakes_are_named() {
        assert_eq!(
            parse(&["--write"]).err(),
            Some(ArgsError::UnknownFlag("--write".to_owned()))
        );
        assert_eq!(
            parse(&["-s"]).err(),
            Some(ArgsError::MissingValue("-s".to_owned()))
        );
        assert_eq!(parse(&["a", "b"]).err(), Some(ArgsError::TooManyArguments));
        assert_eq!(
            parse(&["-s", "x"])
                .unwrap()
                .value::<u32>("-s", "a number")
                .err(),
            Some(ArgsError::BadValue {
                flag: "-s".to_owned(),
                expected: "a number",
                value: "x".to_owned(),
            })
        );
    }
}
