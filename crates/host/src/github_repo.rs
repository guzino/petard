// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! GitHub `owner/repo` from a clone URL or remote, for choosing the read token (#979).
//! Petard writes nothing to GitHub: this only names the repository a read is for.

/// `(owner, repo)` for a `github.com` clone URL or remote (`https://`, `git@github.com:`,
/// `ssh://git@github.com/`). An `https` URL that carries an `@` (credentials) names none.
pub fn parse_github_repo(source: &str) -> Option<(String, String)> {
    let source = source.trim();
    let (owner, repo) = if let Some(rest) = source.strip_prefix("git@github.com:") {
        split_owner_repo(rest)
    } else if let Some(rest) = source.strip_prefix("ssh://git@github.com/") {
        split_owner_repo(rest)
    } else if let Some(rest) = source
        .strip_prefix("https://github.com/")
        .or_else(|| source.strip_prefix("http://github.com/"))
    {
        if source.contains('@') {
            return None;
        }
        split_owner_repo(rest)
    } else {
        None
    }?;
    (segment_ok(&owner) && segment_ok(&repo)).then_some((owner, repo))
}

fn split_owner_repo(path: &str) -> Option<(String, String)> {
    let path = path.trim().trim_matches('/');
    let mut parts = path.split('/');
    let owner = parts.next()?.trim();
    let repo = parts.next()?.trim();
    // `.git`, `.GIT` and other spellings name the same clone (#970).
    let repo = match repo.len().checked_sub(4) {
        Some(cut) if repo.is_char_boundary(cut) && repo[cut..].eq_ignore_ascii_case(".git") => {
            &repo[..cut]
        }
        _ => repo,
    };
    if parts.next().is_some() || owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

fn segment_ok(value: &str) -> bool {
    value != "."
        && value != ".."
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_sources_name_owner_and_repo() {
        let want = Some(("guzino".to_string(), "petard".to_string()));
        for source in [
            "https://github.com/guzino/petard",
            "https://github.com/guzino/petard.git",
            "https://github.com/guzino/petard.GIT",
            "git@github.com:guzino/petard.git",
            "ssh://git@github.com/guzino/petard.gIt/",
            " https://github.com/guzino/petard/ ",
        ] {
            assert_eq!(parse_github_repo(source), want, "{source}");
        }
        let with_credentials = format!("https://{}:{}@github.com/guzino/petard", "u", "p");
        for source in [
            with_credentials.as_str(),
            "https://example.com/guzino/petard",
            "https://github.com/guzino/petard/tree/main",
            "https://github.com/../petard",
            "https://github.com/guzino/.GIT",
            "",
        ] {
            assert_eq!(parse_github_repo(source), None, "{source}");
        }
    }
}
