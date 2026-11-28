// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `/command` expansion for `POST /chat`: a leading `/slug args` (or an explicit
//! `command: { id, args }`) runs a linked, enabled, trusted Facts command. Built-in
//! composer commands win on collision; every command also answers to `/<origin>:<slug>`.

use super::model::{FactItem, FactKind, FactsIndex};
use serde_json::{json, Value};

/// Slash commands the composer handles itself (`crates/ui/src/chat/popover.rs`).
pub const BUILTIN_COMMANDS: [&str; 6] = ["new", "stop", "mode", "export", "clear", "help"];

pub fn is_builtin(slug: &str) -> bool {
    BUILTIN_COMMANDS.contains(&slug)
}

/// What the user sent versus what the model gets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expansion {
    pub id: String,
    /// The form recorded in history (`/review` or `/claude:review`).
    pub invocation: String,
    pub rel_path: String,
    pub args: String,
    /// The user message as shown in chat: `/slug args`.
    pub display: String,
    /// The prompt the turn runs with.
    pub prompt: String,
}

impl Expansion {
    pub fn summary(&self) -> Value {
        json!({
            "id": self.id,
            "invocation": self.invocation,
            "rel_path": self.rel_path,
            "args": self.args,
            "expanded_chars": self.prompt.chars().count(),
        })
    }
}

fn invocable(i: &FactItem) -> bool {
    i.kind == FactKind::Command && i.enabled && i.body.is_some() && i.command_meta.is_some()
}

/// `/token rest` at the very start of `message`.
pub fn parse_leading(message: &str) -> Option<(&str, &str)> {
    let rest = message.strip_prefix('/')?;
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let token = &rest[..end];
    (!token.is_empty()).then(|| (token, rest[end..].trim()))
}

/// The enabled command `token` names: `<origin>:<slug>` always, bare `<slug>` unless it
/// is a built-in. Items are in precedence order, so the strongest match wins.
pub fn find_by_invocation<'a>(idx: &'a FactsIndex, token: &str) -> Option<(&'a FactItem, String)> {
    idx.items.iter().filter(|i| invocable(i)).find_map(|i| {
        let meta = i.command_meta.as_ref()?;
        if meta.namespaced_invocation == format!("/{token}") {
            return Some((i, meta.namespaced_invocation.clone()));
        }
        let bare = !meta.collides_with_builtin && !is_builtin(token);
        (bare && meta.invocation == format!("/{token}")).then(|| (i, meta.invocation.clone()))
    })
}

pub fn find_by_id<'a>(idx: &'a FactsIndex, id: &str) -> Option<(&'a FactItem, String)> {
    let i = idx.items.iter().find(|i| i.id == id && invocable(i))?;
    let meta = i.command_meta.as_ref()?;
    let inv = if meta.collides_with_builtin {
        meta.namespaced_invocation.clone()
    } else {
        meta.invocation.clone()
    };
    Some((i, inv))
}

/// Substitutes `$ARGUMENTS` / `{{input}}`; arguments with no placeholder are appended.
pub fn expand(item: &FactItem, invocation: &str, args: &str) -> Expansion {
    let body = item.body.as_deref().unwrap_or("").trim();
    let has_slot = body.contains("$ARGUMENTS") || body.contains("{{input}}");
    let mut text = body.replace("$ARGUMENTS", args).replace("{{input}}", args);
    if !has_slot && !args.is_empty() {
        text.push_str("\n\nArguments: ");
        text.push_str(args);
    }
    let display = if args.is_empty() {
        invocation.to_string()
    } else {
        format!("{invocation} {args}")
    };
    Expansion {
        id: item.id.clone(),
        invocation: invocation.to_string(),
        rel_path: item.rel_path.clone(),
        args: args.to_string(),
        display,
        prompt: format!(
            "[Facts command {invocation} from {}]\n{text}",
            item.rel_path
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leading_token_is_split_from_args() {
        assert_eq!(
            parse_leading("/review  src/a.rs "),
            Some(("review", "src/a.rs"))
        );
        assert_eq!(parse_leading("/fe:component"), Some(("fe:component", "")));
        assert_eq!(parse_leading("/ x"), None);
        assert_eq!(parse_leading("hi /review"), None);
    }
}
