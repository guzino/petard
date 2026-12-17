// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Defaults for the Commit sheet and the Commit and Create PR sheet. Each sheet
//! starts from the approved revision. The request posts the text the human confirmed,
//! including the destination `owner/repo` the sheet showed: the request is signed, and
//! petard-host publishes only there (#947).

use crate::review::feed::ProjectionViewDto;
use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrDraft {
    /// `owner/repo` shown in the sheet; the signed request names it (#947).
    pub repo: String,
    pub base_branch: String,
    pub head_branch: String,
    pub commit_message: String,
    pub title: String,
    pub body: String,
    pub draft: bool,
    pub update_existing: bool,
}

/// `owner/repo` of a GitHub source URL (`.git` dropped), or `None` for anything else,
/// including a URL with credentials in it.
pub fn github_repo(source: &str) -> Option<String> {
    let source = source.trim();
    let path = if let Some(rest) = source.strip_prefix("git@github.com:") {
        rest
    } else if let Some(rest) = source.strip_prefix("ssh://git@github.com/") {
        rest
    } else {
        // An http(s) URL with an `@` carries credentials: never a destination.
        source
            .strip_prefix("https://github.com/")
            .or_else(|| source.strip_prefix("http://github.com/"))
            .filter(|_| !source.contains('@'))?
    };
    let mut parts = path.trim_matches('/').split('/');
    let owner = parts.next().unwrap_or("");
    let repo = parts.next().unwrap_or("");
    // `.git` in any case, as petard-host strips it (#970).
    let repo = match repo.len().checked_sub(4) {
        Some(cut) if repo.is_char_boundary(cut) && repo[cut..].eq_ignore_ascii_case(".git") => {
            &repo[..cut]
        }
        _ => repo,
    };
    (parts.next().is_none() && segment_ok(owner) && segment_ok(repo))
        .then(|| format!("{owner}/{repo}"))
}

/// `owner/repo` exactly, as petard-host takes it for a pin or a publish (#968): one slash,
/// no URL, and names GitHub can hold. The owner is 1 to 39 ASCII letters, digits, `-` or
/// `_`, starting with a letter or digit (older accounts may end in `-`, #970); the
/// repository is 1 to 100 ASCII letters, digits, `-`, `_` or `.`, not `.` or `..`, without
/// a `.git` suffix.
pub fn parse_owner_repo(text: &str) -> Option<String> {
    let text = text.trim();
    let (owner, repo) = text.split_once('/')?;
    let owner_ok = (1..=39).contains(&owner.len())
        && owner.starts_with(|c: char| c.is_ascii_alphanumeric())
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    let repo_ok = (1..=100).contains(&repo.len())
        && !repo.to_ascii_lowercase().ends_with(".git")
        && segment_ok(repo);
    (owner_ok && repo_ok).then(|| text.to_string())
}

/// The signed body of a pin: the repository the person typed, and the base branch on the
/// sheet as the branch the next dialogs start from.
pub fn pin_request(repo: &str, base_branch: &str) -> Value {
    let base = base_branch.trim();
    json!({
        "repo": repo.trim(),
        "base_branch": if base.is_empty() { Value::Null } else { json!(base) },
    })
}

/// GitHub names compare without case.
pub fn same_repo(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

/// The danger line the sheet shows when the project record (agent-writable) names another
/// GitHub repository than the pin (#965); petard-host refuses the publish then. `None` when
/// they agree, or when the record names no GitHub repository: the pin alone decides then.
pub fn record_warning(pinned: &str, record: &str) -> Option<String> {
    let pinned = pinned.trim();
    let record = record.trim();
    if pinned.is_empty() || record.is_empty() || same_repo(pinned, record) {
        return None;
    }
    Some(format!(
        "The project record names {record}, not the pinned {pinned}. Petard will not publish until they agree."
    ))
}

/// The sentence the sheet shows above its fields: where the person's click will publish.
/// It names the repository and branches the signed request carries.
pub fn destination_text(repo: &str, base_branch: &str, head_branch: &str, is_pr: bool) -> String {
    let repo = repo.trim();
    if repo.is_empty() {
        return "This project has no GitHub repository to publish to.".to_string();
    }
    let base = base_branch.trim();
    let head = head_branch.trim();
    if is_pr {
        format!("Commits to {head} on {repo} and opens a pull request into {base}.")
    } else {
        format!("Commits to {head} on {repo}, based on {base}. No pull request is opened.")
    }
}

fn segment_ok(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub fn pr_defaults(view: &ProjectionViewDto, base_branch: &str) -> PrDraft {
    let summary = view.provenance.summary.trim();
    let title = if summary.is_empty() {
        format!("Revision {}", view.revision)
    } else {
        summary.to_string()
    };
    let base = {
        let base = base_branch.trim();
        if base.is_empty() {
            "main".to_string()
        } else {
            base.to_string()
        }
    };
    PrDraft {
        repo: String::new(),
        base_branch: base,
        head_branch: format!("petard/rev-{}-{}", view.revision, slug(summary)),
        commit_message: title.clone(),
        title: title.clone(),
        body: default_body(view, &title),
        draft: false,
        update_existing: false,
    }
}

pub fn pr_defaults_with_branch(
    view: &ProjectionViewDto,
    base_branch: &str,
    last_published_branch: Option<&str>,
) -> PrDraft {
    let mut draft = pr_defaults(view, base_branch);
    if let Some(branch) = last_published_branch
        .map(str::trim)
        .filter(|b| !b.is_empty() && *b != draft.base_branch)
    {
        draft.head_branch = branch.to_string();
        draft.update_existing = true;
    }
    draft
}

/// The JSON Commit posts. Title, body, and draft are omitted so the host stops
/// before the pull request. A token is included only when the caller has one.
pub fn confirmed_commit_request(
    draft: &PrDraft,
    view: &ProjectionViewDto,
    token: Option<&str>,
) -> Value {
    let mut body = json!({
        "revision": view.revision,
        "worktree_hash": view.tree_hash,
        "tree_hash": view.tree_hash,
        "repo": draft.repo,
        "base_branch": draft.base_branch,
        "head_branch": draft.head_branch,
        "commit_message": draft.commit_message,
        "update_existing": draft.update_existing,
    });
    attach_token(&mut body, token);
    body
}

/// The JSON the Commit and Create PR confirm button posts. A token is included
/// only when the caller has one, and this value is wiped after the request is sent.
pub fn confirmed_request(draft: &PrDraft, view: &ProjectionViewDto, token: Option<&str>) -> Value {
    let mut body = json!({
        "revision": view.revision,
        "worktree_hash": view.tree_hash,
        "tree_hash": view.tree_hash,
        "repo": draft.repo,
        "base_branch": draft.base_branch,
        "head_branch": draft.head_branch,
        "commit_message": draft.commit_message,
        "title": draft.title,
        "body": draft.body,
        "draft": draft.draft,
        "update_existing": draft.update_existing,
    });
    attach_token(&mut body, token);
    body
}

fn attach_token(body: &mut Value, token: Option<&str>) {
    if let Some(token) = token.map(str::trim).filter(|token| !token.is_empty()) {
        body["token"] = json!(token);
    }
}

fn default_body(view: &ProjectionViewDto, title: &str) -> String {
    let mut body = String::new();
    let rationale = view.provenance.rationale.trim();
    if !rationale.is_empty() {
        body.push_str(rationale);
        body.push_str("\n\n");
    }
    if !view.tests.is_empty()
        || !view.provenance.ir_node_ids.is_empty()
        || !view.provenance.evidence_ops.is_empty()
    {
        body.push_str("## Verification\n");
        for test in &view.tests {
            body.push_str(&format!("- {} {}\n", test.result, test.name));
        }
        for chip in &view.provenance.ir_node_ids {
            body.push_str(&format!("- {} {}\n", chip.kind, chip.label));
        }
        for op in &view.provenance.evidence_ops {
            body.push_str(&format!("- {} {}\n", op.tool, op.summary));
        }
        body.push('\n');
    }
    if let Some(number) = issue_number(&format!("{title}\n{rationale}")) {
        let line = format!("Closes #{number}");
        if !body.contains(&line) {
            body.push_str(&line);
            body.push('\n');
        }
    }
    body
}

fn issue_number(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'#' {
            let start = index + 1;
            let mut end = start;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end > start {
                if let Ok(number) = std::str::from_utf8(&bytes[start..end])
                    .unwrap_or("")
                    .parse::<u64>()
                {
                    if number > 0 {
                        return Some(number);
                    }
                }
            }
        }
        index += 1;
    }
    None
}

fn slug(summary: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for ch in summary.chars() {
        if out.len() >= 40 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            dash = false;
        } else if !out.is_empty() && !dash {
            out.push('-');
            dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "change".to_string()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::feed::{EvidenceChipDto, OpChipDto, TestResultItemDto};

    #[test]
    fn sheet_starts_from_the_revision_and_posts_the_human_text() {
        let mut view = ProjectionViewDto {
            revision: 4,
            tree_hash: "5fbd6dc6aa6b".into(),
            ..ProjectionViewDto::default()
        };
        view.provenance.summary = "Fix issue 160".into();
        view.provenance.rationale = "The gate was wrong. See #160.".into();
        view.tests.push(TestResultItemDto {
            id: "t1".into(),
            name: "gate".into(),
            result: "pass".into(),
            ..TestResultItemDto::default()
        });
        view.provenance.ir_node_ids.push(EvidenceChipDto {
            id: "n1".into(),
            kind: "test".into(),
            label: "gate passed".into(),
            ..EvidenceChipDto::default()
        });
        view.provenance.evidence_ops.push(OpChipDto {
            op_id: "op1".into(),
            tool: "exec_test".into(),
            summary: "cargo test gate".into(),
        });
        let mut draft = pr_defaults(&view, "main");
        assert_eq!(draft.title, "Fix issue 160");
        assert_eq!(draft.commit_message, "Fix issue 160");
        assert_eq!(draft.head_branch, "petard/rev-4-fix-issue-160");
        assert!(draft.body.contains("The gate was wrong."));
        assert!(draft.body.contains("- pass gate"));
        assert!(draft.body.contains("- test gate passed"));
        assert!(draft.body.contains("- exec_test cargo test gate"));
        assert!(draft.body.contains("Closes #160"));
        draft.title = "Human title".into();
        draft.body = "Human body".into();
        let posted = confirmed_request(&draft, &view, None);
        assert_eq!(posted["title"], "Human title");
        assert_eq!(posted["body"], "Human body");
        assert_eq!(posted["commit_message"], "Fix issue 160");
        assert_eq!(posted["worktree_hash"], "5fbd6dc6aa6b");
        assert!(posted.get("token").is_none());
        let commit = confirmed_commit_request(&draft, &view, None);
        assert_eq!(commit["commit_message"], "Fix issue 160");
        assert_eq!(commit["head_branch"], draft.head_branch);
        assert!(commit.get("title").is_none());
        assert!(commit.get("body").is_none());
        assert!(commit.get("draft").is_none());
        assert!(commit.get("token").is_none());
        assert!(!format!("{draft:?}").contains("ghp_"));
        assert!(github_repo("https://github.com/guzino/petard.git").is_some());
        assert!(github_repo("https://user:ghp_secret@github.com/guzino/petard.git").is_none());
        assert!(github_repo("https://example.com/guzino/petard").is_none());
    }

    /// #947: both requests carry the `owner/repo` the sheet showed, inside the body the app
    /// signs, and the sheet says in words where the click publishes.
    #[test]
    fn signed_requests_name_the_destination_the_sheet_shows() {
        let view = ProjectionViewDto {
            revision: 4,
            tree_hash: "5fbd6dc6aa6b".into(),
            ..ProjectionViewDto::default()
        };
        let mut draft = pr_defaults(&view, "release/2.x");
        assert_eq!(draft.repo, "", "no destination until the sheet sets one");
        draft.repo = "guzino/petard".into();
        let pr = confirmed_request(&draft, &view, None);
        let commit = confirmed_commit_request(&draft, &view, None);
        for body in [&pr, &commit] {
            assert_eq!(body["repo"], "guzino/petard");
            assert_eq!(body["base_branch"], "release/2.x");
            assert_eq!(body["head_branch"], draft.head_branch);
        }

        for (source, want) in [
            (
                "https://github.com/guzino/petard.git",
                Some("guzino/petard"),
            ),
            ("https://github.com/guzino/petard", Some("guzino/petard")),
            ("git@github.com:guzino/petard.git", Some("guzino/petard")),
            // #970: `.git` in any case.
            (
                "https://github.com/guzino/petard.GIT",
                Some("guzino/petard"),
            ),
            ("git@github.com:guzino/petard.Git", Some("guzino/petard")),
            ("ssh://git@github.com/guzino/petard", Some("guzino/petard")),
            ("https://github.com/guzino/petard/tree/main", None),
            ("https://example.com/guzino/petard", None),
            ("https://github.com/../petard", None),
            ("", None),
        ] {
            assert_eq!(github_repo(source).as_deref(), want, "{source}");
        }
        let with_credentials = format!("https://{}:{}@github.com/guzino/petard", "u", "p");
        assert_eq!(github_repo(&with_credentials), None);

        assert_eq!(
            destination_text("guzino/petard", "main", "petard/rev-4-fix", true),
            "Commits to petard/rev-4-fix on guzino/petard and opens a pull request into main."
        );
        assert_eq!(
            destination_text("guzino/petard", "main", "petard/rev-4-fix", false),
            "Commits to petard/rev-4-fix on guzino/petard, based on main. No pull request is opened."
        );
        assert_eq!(
            destination_text(" ", "main", "petard/rev-4-fix", true),
            "This project has no GitHub repository to publish to."
        );

        // #965: only exactly owner/repo pins; names compare without case.
        assert_eq!(
            parse_owner_repo(" guzino/petard "),
            Some("guzino/petard".into())
        );
        for bad in [
            "https://github.com/guzino/petard",
            "guzino",
            "a/b/c",
            "../x",
            "a/ b",
            "guzino/petard.git",
            "-/-",
            "-guzino/x",
        ] {
            assert_eq!(parse_owner_repo(bad), None, "{bad}");
        }
        // #970: a legacy owner ending in `-` pins, as petard-host takes it.
        assert_eq!(parse_owner_repo("guzino-/x"), Some("guzino-/x".into()));
        assert_eq!(record_warning("guzino/petard", "Guzino/Petard"), None);
        assert_eq!(record_warning("", "evil/other"), None);
        assert_eq!(
            record_warning("guzino/petard", "guzino/petard-").as_deref(),
            Some("The project record names guzino/petard-, not the pinned guzino/petard. Petard will not publish until they agree.")
        );
        assert_eq!(
            record_warning("guzino/petard", ""),
            None,
            "no record: the pin decides"
        );
        assert_eq!(
            pin_request("guzino/petard", " ")["base_branch"],
            Value::Null
        );
    }

    #[test]
    fn defaults_with_branch_reuses_last_published_branch_and_enables_update_existing() {
        let mut view = ProjectionViewDto {
            revision: 2,
            tree_hash: "abc123def456".into(),
            ..ProjectionViewDto::default()
        };
        view.provenance.summary = "Follow up fix".into();

        let fresh = pr_defaults_with_branch(&view, "main", None);
        assert_eq!(fresh.head_branch, "petard/rev-2-follow-up-fix");
        assert!(!fresh.update_existing);

        let reused = pr_defaults_with_branch(&view, "main", Some("fix/open-pr"));
        assert_eq!(reused.head_branch, "fix/open-pr");
        assert!(reused.update_existing);
        assert_eq!(
            confirmed_commit_request(&reused, &view, None)["update_existing"],
            true
        );
        assert_eq!(
            confirmed_request(&reused, &view, None)["update_existing"],
            true
        );

        let base_ignored = pr_defaults_with_branch(&view, "main", Some("main"));
        assert_eq!(base_ignored.head_branch, "petard/rev-2-follow-up-fix");
        assert!(!base_ignored.update_existing);
    }
}
