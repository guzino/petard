// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `sweep`: run one command over a grid of parameters and say which parameter changes
//! the result.
//!
//! Debugging a value that "depends on X" goes wrong when X is only correlated with the
//! real cause (in the WavPack run, `--threads` also changed the read chunk size). A sweep
//! varies one parameter at a time with the others fixed, repeats runs to expose
//! nondeterminism, and reports for each parameter whether it alone changes the extracted
//! value, the exit code or the output.

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub const MAX_RUNS: usize = 64;
const MAX_REPEAT: u64 = 5;
const MAX_VALUES_PER_PARAM: usize = 12;
const DEFAULT_TIMEOUT_SECS: u64 = 60;

/// One parameter assignment, in parameter order.
type Combo = Vec<(String, String)>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Outcome {
    value: Option<String>,
    exit: i64,
    output_hash: String,
}

pub fn tool_schema() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "sweep",
            "description": "Differential experiment: run a shell command for every combination of parameter values (placeholders {name} in the command), extract a value from each run's output, and report which parameter alone changes the value, exit code or output (others held fixed), plus nondeterminism across repeats. Use it to test what a symptom really depends on before explaining it: vary the suspected cause AND its alternatives (input, buffer/chunk size, thread count, flags). Runs in the project root; max 64 runs.",
            "parameters": {
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command with {param} placeholders, for example \"build/tool --threads={t} {file} 2>&1 >/dev/null\"" },
                    "params": {
                        "type": "object",
                        "additionalProperties": { "type": "array", "items": { "type": ["string", "integer", "number"] } },
                        "description": "Values per parameter, for example {\"t\": [1, 2, 4], \"file\": [\"a.wv\", \"b.wv\"]}"
                    },
                    "extract": { "type": "string", "description": "Marker text; the value is the first number after it in stdout+stderr (for example \"detected in \"). Omit to compare exit codes and output only." },
                    "default": { "type": "string", "description": "Value when the marker is absent (for example \"0\")" },
                    "repeat": { "type": "integer", "description": "Runs per combination, 1-5 (default 1); >1 reports nondeterministic combinations" },
                    "timeout_secs": { "type": "integer", "description": "Per-run timeout (default 60)" }
                },
                "required": ["command", "params"]
            }
        }
    })
}

fn param_values(params: &Value) -> Result<Vec<(String, Vec<String>)>> {
    let obj = params
        .as_object()
        .ok_or_else(|| anyhow!("params must be an object of value lists"))?;
    if obj.is_empty() {
        bail!("params must name at least one parameter");
    }
    let mut out = Vec::new();
    for (name, vals) in obj {
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            bail!("parameter name `{name}` must be letters, digits or _");
        }
        let list = vals
            .as_array()
            .ok_or_else(|| anyhow!("params.{name} must be a list"))?;
        if list.is_empty() || list.len() > MAX_VALUES_PER_PARAM {
            bail!("params.{name} needs 1-{MAX_VALUES_PER_PARAM} values");
        }
        let vals: Vec<String> = list
            .iter()
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect();
        out.push((name.clone(), vals));
    }
    Ok(out)
}

fn combos(params: &[(String, Vec<String>)]) -> Vec<Combo> {
    let mut all: Vec<Combo> = vec![Vec::new()];
    for (name, vals) in params {
        all = all
            .into_iter()
            .flat_map(|c| {
                vals.iter().map(move |v| {
                    let mut c = c.clone();
                    c.push((name.clone(), v.clone()));
                    c
                })
            })
            .collect();
    }
    all
}

fn render(command: &str, combo: &Combo) -> Result<String> {
    let mut out = command.to_string();
    for (name, value) in combo {
        out = out.replace(&format!("{{{name}}}"), value);
    }
    if let Some(start) = out.find('{') {
        if let Some(len) = out[start..].find('}') {
            let inner = &out[start + 1..start + len];
            if !inner.is_empty() && inner.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                bail!("placeholder {{{inner}}} has no values in params");
            }
        }
    }
    Ok(out)
}

/// First number (optionally signed, with a decimal part) after `marker` in `text`.
pub fn extract_after(text: &str, marker: &str) -> Option<String> {
    let rest = &text[text.find(marker)? + marker.len()..];
    let start = rest.find(|c: char| c.is_ascii_digit() || c == '-')?;
    let tail = &rest[start..];
    let mut end = 0;
    for (i, c) in tail.char_indices() {
        if c.is_ascii_digit() || (i == 0 && c == '-') || (c == '.' && end > 0) {
            end = i + c.len_utf8();
        } else {
            break;
        }
    }
    let num = tail[..end].trim_end_matches('.');
    (!num.is_empty() && num != "-").then(|| num.to_string())
}

fn fnv(text: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

fn combo_json(combo: &Combo) -> Value {
    Value::Object(
        combo
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect::<Map<String, Value>>(),
    )
}

/// For each parameter: does changing only it change the outcome? Compares runs that
/// differ in exactly that parameter.
fn analyze(params: &[(String, Vec<String>)], results: &[(Combo, Outcome)]) -> Value {
    let mut per_param = Map::new();
    for (idx, (name, _)) in params.iter().enumerate() {
        let mut groups: BTreeMap<Vec<String>, Vec<(&str, &Outcome)>> = BTreeMap::new();
        for (combo, outcome) in results {
            let rest: Vec<String> = combo
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != idx)
                .map(|(_, (_, v))| v.clone())
                .collect();
            groups
                .entry(rest)
                .or_default()
                .push((combo[idx].1.as_str(), outcome));
        }
        let (mut value, mut exit, mut output) = (false, false, false);
        let mut example = Value::Null;
        for (rest, runs) in &groups {
            let values: BTreeSet<_> = runs.iter().map(|(_, o)| o.value.clone()).collect();
            let exits: BTreeSet<_> = runs.iter().map(|(_, o)| o.exit).collect();
            let outs: BTreeSet<_> = runs.iter().map(|(_, o)| o.output_hash.clone()).collect();
            if values.len() > 1 && example.is_null() {
                let others: Map<String, Value> = params
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i != idx)
                    .map(|(_, (n, _))| n.clone())
                    .zip(rest.iter().map(|v| Value::String(v.clone())))
                    .collect();
                example = json!({
                    "holding": others,
                    "values": runs
                        .iter()
                        .map(|(v, o)| json!({ name.clone(): v, "value": o.value }))
                        .collect::<Vec<_>>(),
                });
            }
            value |= values.len() > 1;
            exit |= exits.len() > 1;
            output |= outs.len() > 1;
        }
        per_param.insert(
            name.clone(),
            json!({
                "changes_value": value,
                "changes_exit": exit,
                "changes_output": output,
                "example": example,
            }),
        );
    }
    Value::Object(per_param)
}

pub async fn run_tool(project_root: &Path, args: &Value) -> Result<Value> {
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("command required"))?;
    let params = param_values(args.get("params").unwrap_or(&Value::Null))?;
    let marker = args
        .get("extract")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let default = args.get("default").and_then(Value::as_str);
    let repeat = args
        .get("repeat")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .clamp(1, MAX_REPEAT);
    let timeout = args
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_TIMEOUT_SECS);
    let grid = combos(&params);
    if grid.len() as u64 * repeat > MAX_RUNS as u64 {
        bail!(
            "{} combinations x {repeat} repeats is more than {MAX_RUNS} runs; narrow params",
            grid.len()
        );
    }

    let mut results: Vec<(Combo, Outcome)> = Vec::new();
    let mut rows = Vec::new();
    let mut nondeterministic = Vec::new();
    for combo in grid {
        let cmd = render(command, &combo)?;
        let mut seen: Vec<Outcome> = Vec::new();
        for _ in 0..repeat {
            let out = crate::terminal::run_tool(
                project_root,
                &json!({ "command": cmd, "timeout_secs": timeout }),
                None,
            )
            .await?;
            let stdout = out["stdout"].as_str().unwrap_or("");
            let stderr = out["stderr"].as_str().unwrap_or("");
            let text = format!("{stdout}\n{stderr}");
            let value = marker
                .and_then(|m| extract_after(&text, m))
                .or_else(|| marker.and(default).map(str::to_string));
            seen.push(Outcome {
                value,
                exit: out["exit_code"].as_i64().unwrap_or(-1),
                output_hash: fnv(stdout),
            });
        }
        let distinct: BTreeSet<_> = seen.iter().map(|o| (o.value.clone(), o.exit)).collect();
        if distinct.len() > 1 {
            nondeterministic.push(json!({
                "params": combo_json(&combo),
                "values": seen.iter().map(|o| o.value.clone()).collect::<Vec<_>>(),
            }));
        }
        let first = seen.swap_remove(0);
        rows.push(json!({
            "params": combo_json(&combo),
            "value": first.value,
            "exit": first.exit,
            "stdout_hash": first.output_hash,
        }));
        results.push((combo, first));
    }
    let values: BTreeSet<_> = results.iter().map(|(_, o)| o.value.clone()).collect();
    Ok(json!({
        "command": command,
        "extract": marker,
        "runs": results.len() as u64 * repeat,
        "distinct_values": values.into_iter().collect::<Vec<_>>(),
        "by_param": analyze(&params, &results),
        "nondeterministic": nondeterministic,
        "table": rows,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_takes_the_first_number_after_the_marker() {
        let text = "noise 3\nmissing data or crc errors detected in 101 block(s)!";
        assert_eq!(extract_after(text, "detected in ").as_deref(), Some("101"));
        assert_eq!(extract_after("x=-4.5;", "x=").as_deref(), Some("-4.5"));
        assert_eq!(extract_after("no marker here", "detected in "), None);
    }

    #[test]
    fn render_rejects_unfilled_placeholders() {
        let combo = vec![("t".to_string(), "4".to_string())];
        assert_eq!(
            render("run --threads={t}", &combo).unwrap(),
            "run --threads=4"
        );
        assert!(render("run {t} {chunk}", &combo).is_err());
        assert_eq!(
            render("awk '{print $1}'", &combo).unwrap(),
            "awk '{print $1}'"
        );
    }

    #[test]
    fn analysis_names_the_parameter_that_actually_matters() {
        // The value follows `chunk`; `threads` only correlates with it in the original run.
        let params = vec![
            ("threads".to_string(), vec!["1".into(), "4".into()]),
            ("chunk".to_string(), vec!["4096".into(), "192000".into()]),
        ];
        let mut results = Vec::new();
        for combo in combos(&params) {
            let chunk = combo[1].1.clone();
            let value = if chunk == "4096" { "101" } else { "69" };
            results.push((
                combo,
                Outcome {
                    value: Some(value.into()),
                    exit: 1,
                    output_hash: "h".into(),
                },
            ));
        }
        let a = analyze(&params, &results);
        assert_eq!(a["threads"]["changes_value"], false);
        assert_eq!(a["chunk"]["changes_value"], true);
        assert_eq!(a["chunk"]["changes_output"], false);
        assert_eq!(a["chunk"]["example"]["holding"]["threads"], "1");
    }

    #[tokio::test]
    async fn sweep_runs_the_grid_and_flags_the_varying_parameter() {
        let dir = std::env::temp_dir().join(format!("petard-sweep-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // The terminal runs `sh` here and `cmd.exe` on Windows.
        let command = if cfg!(windows) {
            "echo errors: {b}& rem {a}"
        } else {
            "echo \"errors: $(( {a} * 0 + {b} ))\""
        };
        let out = run_tool(
            &dir,
            &json!({
                "command": command,
                "params": { "a": [1, 2], "b": [5, 7] },
                "extract": "errors: ",
                "repeat": 2
            }),
        )
        .await
        .unwrap();
        assert_eq!(out["runs"], 8);
        assert_eq!(out["by_param"]["a"]["changes_value"], false);
        assert_eq!(out["by_param"]["b"]["changes_value"], true);
        assert_eq!(out["nondeterministic"].as_array().unwrap().len(), 0);
        assert_eq!(out["distinct_values"], json!(["5", "7"]));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
