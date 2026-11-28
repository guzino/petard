// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Launch intent from the command line and environment.
//!
//! Precedence (highest first): `--entry` / `PETARD_UI_ENTRY=1`, `--project <id>`,
//! `--open <path-or-url>`. Everything else is decided by the first host status poll.

use crate::app_state::LaunchIntent;

pub const ENTRY_ENV: &str = "PETARD_UI_ENTRY";

/// Parses `args` (without the program name) plus the `PETARD_UI_ENTRY` value.
/// Unknown flags and missing values become notes shown once as a toast; they never abort startup.
pub fn parse<I, S>(args: I, entry_env: Option<&str>) -> LaunchIntent
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut intent = LaunchIntent {
        force_entry: env_flag(entry_env),
        ..LaunchIntent::default()
    };
    let mut it = args.into_iter().map(Into::into).peekable();
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        match flag.as_str() {
            "--entry" => intent.force_entry = true,
            "--project" | "--open" => {
                let value = inline
                    .or_else(|| it.next_if(|next: &String| !next.starts_with("--")))
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty());
                match (flag.as_str(), value) {
                    ("--project", Some(v)) => intent.project = Some(v),
                    ("--open", Some(v)) => intent.open = Some(v),
                    (f, _) => intent.notes.push(format!("{f} needs a value; ignored.")),
                }
            }
            other => intent
                .notes
                .push(format!("Unknown option {other}; ignored.")),
        }
    }
    intent
}

/// Reads the real process arguments and environment.
pub fn from_env() -> LaunchIntent {
    parse(
        std::env::args().skip(1),
        std::env::var(ENTRY_ENV).ok().as_deref(),
    )
}

fn env_flag(value: Option<&str>) -> bool {
    matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_args_is_default_intent() {
        assert_eq!(parse(Vec::<String>::new(), None), LaunchIntent::default());
    }

    #[test]
    fn entry_flag_and_env_force_entry() {
        assert!(parse(["--entry"], None).force_entry);
        assert!(parse(Vec::<String>::new(), Some("1")).force_entry);
        assert!(parse(Vec::<String>::new(), Some(" TRUE ")).force_entry);
        assert!(!parse(Vec::<String>::new(), Some("0")).force_entry);
    }

    #[test]
    fn project_and_open_accept_separate_and_inline_values() {
        let i = parse(["--project", "proj-7", "--open=C:/src/demo"], None);
        assert_eq!(i.project.as_deref(), Some("proj-7"));
        assert_eq!(i.open.as_deref(), Some("C:/src/demo"));
        assert!(i.notes.is_empty());
    }

    #[test]
    fn missing_values_and_unknown_flags_become_notes() {
        let i = parse(["--project", "--entry", "--bogus", "--open"], None);
        assert!(i.project.is_none());
        assert!(i.open.is_none());
        assert!(
            i.force_entry,
            "a following flag is never swallowed as a value"
        );
        assert_eq!(i.notes.len(), 3, "{:?}", i.notes);
        assert!(i.notes.iter().all(|n| n.is_ascii()));
    }
}
