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

/// Whether `host` is GitHub in any spelling git would still reach it by: any case, a
/// trailing dot, a default port (`:443`, `:80`, `:22`), a `www.` prefix, or a subdomain of
/// `github.com`. The read-token rule keys on this, so no spelling slips a classic token
/// past it (#1000 review).
pub fn is_github_host(host: &str) -> bool {
    let mut h = host.trim().to_ascii_lowercase();
    if let Some(at) = h.rfind('@') {
        h = h[at + 1..].to_string();
    }
    if h.starts_with('[') {
        // An IPv6 literal is never a GitHub name.
        return false;
    }
    if let Some((name, port)) = h.rsplit_once(':') {
        if port.chars().all(|c| c.is_ascii_digit()) {
            h = name.to_string();
        }
    }
    let h = h.trim_end_matches('.');
    // GitHub's git host only: the stored read token goes to no other `*.github.com`
    // (#1000 review).
    h == "github.com" || h == "www.github.com"
}

/// The host of a clone URL or remote: `scheme://[user@]host[:port]/...`, or the scp form
/// `user@host:path`. `None` when there is none.
pub fn url_host(url: &str) -> Option<String> {
    let url = url.trim();
    if let Some((_, rest)) = url.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        return (!host.is_empty()).then(|| host.to_string());
    }
    // scp-like `git@github.com:owner/repo`.
    let (before, _) = url.split_once(':')?;
    let host = before.rsplit_once('@').map_or(before, |(_, h)| h);
    (!host.is_empty() && !host.contains('/')).then(|| host.to_string())
}

/// Whether a clone URL or remote points at GitHub, in any host spelling.
pub fn is_github_url(url: &str) -> bool {
    parse_github_repo(url).is_some() || url_host(url).is_some_and(|h| is_github_host(&h))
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
    #[test]
    fn every_github_host_spelling_is_github() {
        for host in [
            "github.com",
            "GitHub.com",
            "GITHUB.COM",
            "www.github.com",
            "github.com:443",
            "github.com.",
            "github.com.:443",
            "x-access-token:t@GitHub.com",
            "WWW.GitHub.com.:443",
        ] {
            assert!(super::is_github_host(host), "{host}");
        }
        for host in [
            "gist.github.com",
            "api.github.com",
            "codeload.github.com",
            "gitlab.com",
            "github.com.evil.example",
            "notgithub.com",
            "[::1]",
            "",
        ] {
            assert!(!super::is_github_host(host), "{host}");
        }
        assert!(super::is_github_url("git@GitHub.com:o/r.git"));
        assert!(super::is_github_url("HTTPS://www.GitHub.com./o/r"));
        assert!(!super::is_github_url("https://gitlab.com/o/r"));
    }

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
