// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `update_todos` (#166): the coordinator's todo list for the current turn.
//!
//! Each call sends the whole list and replaces the last one. It lives on the turn's assistant
//! chat message (like `delegations`) and reaches the app with the normal chat updates, so it
//! needs no route or store of its own. The next turn starts with none.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const TOOL_NAME: &str = "update_todos";

/// At most this many items, each at most this many characters.
pub const MAX_TODOS: usize = 20;
pub const MAX_TODO_CHARS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Todo {
    pub content: String,
    pub status: TodoStatus,
}

pub fn schema() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": TOOL_NAME,
            "description": "Show the user your plan for this turn as a live checklist in chat. Send the whole list every time; it replaces the last one. Use it for work with three or more steps, keep it current as steps finish (mark one item in_progress at a time), and skip it for one-step answers. The list belongs to this turn only.",
            "parameters": {
                "type": "object",
                "properties": {
                    "todos": {
                        "type": "array",
                        "maxItems": MAX_TODOS,
                        "items": {
                            "type": "object",
                            "properties": {
                                "content": { "type": "string", "description": "The step, short and imperative" },
                                "status": { "type": "string", "enum": ["pending", "in_progress", "completed"] }
                            },
                            "required": ["content", "status"]
                        }
                    }
                },
                "required": ["todos"]
            }
        }
    })
}

/// The list in `args`, or why it is refused.
pub fn parse(args: &Value) -> Result<Vec<Todo>, String> {
    let items = args
        .get("todos")
        .and_then(Value::as_array)
        .ok_or("todos must be an array")?;
    if items.len() > MAX_TODOS {
        return Err(format!("at most {MAX_TODOS} todos"));
    }
    let mut out = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let content = item
            .get("content")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .ok_or_else(|| format!("todo {} needs a non-empty content", i + 1))?;
        if content.chars().count() > MAX_TODO_CHARS {
            return Err(format!(
                "todo {} is longer than {MAX_TODO_CHARS} characters",
                i + 1
            ));
        }
        let status: TodoStatus = item
            .get("status")
            .cloned()
            .and_then(|s| serde_json::from_value(s).ok())
            .ok_or_else(|| {
                format!(
                    "todo {} needs a status of pending, in_progress or completed",
                    i + 1
                )
            })?;
        out.push(Todo {
            content: content.to_string(),
            status,
        });
    }
    if out
        .iter()
        .filter(|t| t.status == TodoStatus::InProgress)
        .count()
        > 1
    {
        return Err("at most one todo may be in_progress".into());
    }
    Ok(out)
}

/// The tool result the model sees.
pub fn result(todos: &[Todo]) -> Value {
    let done = todos
        .iter()
        .filter(|t| t.status == TodoStatus::Completed)
        .count();
    json!({ "ok": true, "total": todos.len(), "completed": done })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_valid_list_parses_and_reports_progress() {
        let todos = parse(&json!({ "todos": [
            { "content": " Reproduce the abort ", "status": "completed" },
            { "content": "Find the double free", "status": "in_progress" },
            { "content": "Prove the fix", "status": "pending" }
        ]}))
        .unwrap();
        assert_eq!(todos[0].content, "Reproduce the abort");
        assert_eq!(todos[1].status, TodoStatus::InProgress);
        assert_eq!(
            result(&todos),
            json!({ "ok": true, "total": 3, "completed": 1 })
        );
        assert_eq!(parse(&json!({ "todos": [] })).unwrap(), Vec::new());
    }

    #[test]
    fn bad_lists_are_refused_with_a_reason() {
        let cases = [
            (json!({}), "todos must be an array"),
            (json!({ "todos": "x" }), "todos must be an array"),
            (
                json!({ "todos": [{ "content": " ", "status": "pending" }] }),
                "non-empty content",
            ),
            (
                json!({ "todos": [{ "content": "a", "status": "doing" }] }),
                "needs a status",
            ),
            (json!({ "todos": [{ "content": "a" }] }), "needs a status"),
            (
                json!({ "todos": [
                    { "content": "a", "status": "in_progress" },
                    { "content": "b", "status": "in_progress" }
                ]}),
                "at most one todo may be in_progress",
            ),
            (
                json!({ "todos": [{ "content": "x".repeat(MAX_TODO_CHARS + 1), "status": "pending" }] }),
                "longer than",
            ),
            (
                json!({ "todos": vec![json!({ "content": "a", "status": "pending" }); MAX_TODOS + 1] }),
                "at most 20 todos",
            ),
        ];
        for (args, want) in cases {
            let err = parse(&args).unwrap_err();
            assert!(err.contains(want), "{args}: {err}");
        }
    }

    #[test]
    fn the_schema_names_the_tool_and_its_statuses() {
        let s = schema();
        assert_eq!(s["function"]["name"], TOOL_NAME);
        assert_eq!(
            s["function"]["parameters"]["properties"]["todos"]["items"]["properties"]["status"]
                ["enum"],
            json!(["pending", "in_progress", "completed"])
        );
    }
}
