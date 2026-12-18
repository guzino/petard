// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Allowlisted project builds/runs/tests (T1-T4). Artifacts stay under /workspace.
//! P3: fingerprint skip + per-TU object cache for c-gnu multi-TU builds.

use crate::exec_test::{self, TestKind, TestRequest, TestSummary};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio::time::timeout;

/// Output longer than this keeps its first `OUTPUT_HEAD_BYTES` and last `OUTPUT_TAIL_BYTES`,
/// so compiler errors and the libtest `test result:` lines at the end survive.
pub const MAX_OUTPUT_BYTES: usize = 48_000;
const OUTPUT_HEAD_BYTES: usize = 8 * 1024;
const OUTPUT_TAIL_BYTES: usize = 40 * 1024;
const WORKSPACE_ROOT: &str = "/workspace";
const C_FLAGS: &[&str] = &["-O0", "-g", "-fno-omit-frame-pointer"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolchainProfile {
    None,
    CGnu,
    Python3,
    Node22,
    RustStable,
    GoStable,
}

impl ToolchainProfile {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "none" | "bare" => Ok(Self::None),
            "c" | "c-gnu" | "gcc" | "gnu" => Ok(Self::CGnu),
            "python" | "python3" | "py" => Ok(Self::Python3),
            "node" | "node22" | "nodejs" => Ok(Self::Node22),
            "rust" | "rust-stable" | "cargo" => Ok(Self::RustStable),
            "go" | "go-stable" | "golang" => Ok(Self::GoStable),
            other => {
                bail!(
                    "unknown toolchain '{other}' (use c-gnu|python3|node22|rust-stable|go-stable|none)"
                )
            }
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::CGnu => "c-gnu",
            Self::Python3 => "python3",
            Self::Node22 => "node22",
            Self::RustStable => "rust-stable",
            Self::GoStable => "go-stable",
        }
    }

    /// The program whose presence on `PATH` means the profile is installed in this image.
    fn program(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::CGnu => Some("gcc"),
            Self::Python3 => Some("python3"),
            Self::Node22 => Some("node"),
            Self::RustStable => Some("rustc"),
            Self::GoStable => Some("go"),
        }
    }

    pub fn installed(self) -> bool {
        self.program()
            .is_none_or(|program| program_on_path(program, std::env::var_os("PATH").as_deref()))
    }
}

const ALL_PROFILES: [ToolchainProfile; 6] = [
    ToolchainProfile::None,
    ToolchainProfile::CGnu,
    ToolchainProfile::Python3,
    ToolchainProfile::Node22,
    ToolchainProfile::RustStable,
    ToolchainProfile::GoStable,
];

/// Go is optional in the image (`--build-arg PETARD_GO=0` leaves it out).
const GO_NOT_INSTALLED: &str =
    "go-stable toolchain is not installed: no `go` on PATH (image built with PETARD_GO=0)";

fn program_on_path(program: &str, path: Option<&std::ffi::OsStr>) -> bool {
    let Some(path) = path else {
        return false;
    };
    // Windows finds `go` as `go.exe` (or another PATHEXT extension) (#790).
    const WINDOWS_EXTS: &[&str] = &["exe", "cmd", "bat", "com"];
    std::env::split_paths(path).any(|dir| {
        is_executable_file(&dir.join(program))
            || (cfg!(windows)
                && WINDOWS_EXTS
                    .iter()
                    .any(|ext| is_executable_file(&dir.join(format!("{program}.{ext}")))))
    })
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

fn safe_rel(path: &str) -> Result<PathBuf> {
    let p = Path::new(path);
    if path.contains('\0') || p.is_absolute() {
        bail!("path must be relative to the project workspace");
    }
    let mut clean = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Normal(s) => clean.push(s),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("path must not escape the project workspace");
            }
        }
    }
    if clean.as_os_str().is_empty() {
        bail!("empty path");
    }
    Ok(clean)
}

/// `p` resolved as `fs::canonicalize` does, but on Windows without the `\\?\` prefix where
/// the plain path means the same (`C:\x`, below the 260-character limit, no reserved or
/// trailing-dot names): cargo and the user see plain paths, and a verbatim path takes `/`
/// as a name character, so `join("../x")` would not climb (#790).
pub(crate) fn canonical(p: &Path) -> std::io::Result<PathBuf> {
    let c = p.canonicalize()?;
    #[cfg(windows)]
    {
        if let Some(plain) = plain_verbatim(&c) {
            return Ok(plain);
        }
    }
    Ok(c)
}

#[cfg(windows)]
fn plain_verbatim(c: &Path) -> Option<PathBuf> {
    let s = c.to_str()?;
    let rest = s.strip_prefix(r"\\?\")?;
    let b = rest.as_bytes();
    if b.len() < 3 || !b[0].is_ascii_alphabetic() || b[1] != b':' || b[2] != b'\\' {
        return None;
    }
    if rest.len() >= 260 || rest.contains('/') {
        return None;
    }
    const RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    for name in rest[3..].split('\\').filter(|n| !n.is_empty()) {
        let stem = name.split('.').next().unwrap_or("").trim_end();
        if name.ends_with('.')
            || name.ends_with(' ')
            || RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem))
        {
            return None;
        }
    }
    Some(PathBuf::from(rest))
}

/// `p` with its longest existing ancestor resolved ([`canonical`]) and the rest, which
/// does not exist yet, appended as given.
fn canonical_prefix(p: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut at = p;
    loop {
        if let Ok(c) = canonical(at) {
            return rest.iter().rev().fold(c, |acc: PathBuf, n| acc.join(n));
        }
        match (at.parent(), at.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                at = parent;
            }
            _ => return p.to_path_buf(),
        }
    }
}

/// Symlinks followed while resolving one path before it is refused as a loop (Linux's
/// `MAXSYMLINKS`).
const MAX_LINK_HOPS: u32 = 40;

/// `rel` under `root`, refused when it, or what a tool writing to it would follow, leaves
/// the project. Every existing component that is a symlink (or a Windows junction) is
/// expanded through its target even when the target is missing, so a dangling link to a
/// file or directory outside is refused, not followed by gcc, cargo or Petard (#954).
/// The check is not atomic: a link swapped in after it is followed on use.
fn resolve_in_project(root: &Path, rel: &str) -> Result<PathBuf> {
    let clean = safe_rel(rel)?;
    check_beneath(root, &clean)?;
    Ok(root.join(&clean))
}

/// [`resolve_in_project`]'s check of `clean` (relative, no `..`).
fn check_beneath(root: &Path, clean: &Path) -> Result<()> {
    let root_c = canonical(root).unwrap_or_else(|_| root.to_path_buf());
    let resolved = expand_links(&root_c, clean)?;
    // The expanded path's nearest existing ancestor, resolved, for a comparable form: on
    // macOS the temp dir (`/var/...`) resolves to `/private/var/...`, and on Windows to
    // `\\?\` paths (#790).
    let check = canonical_prefix(&resolved);
    if !check.starts_with(&root_c) && check != root_c {
        bail!("path escapes project workspace");
    }
    Ok(())
}

/// rustc writes its temporaries (`<stem>.<crate>.<hash>-cgu.0.rcgu.o` and the like) beside
/// `-o output`, named from the output's stem: a link planted under such a name, leading
/// out of the project, would be followed (#954). Refuses one.
fn rustc_temps_stay_in_project(root: &Path, output: &str) -> Result<()> {
    let clean = safe_rel(output)?;
    let mut prefix = clean.file_stem().unwrap_or_default().to_os_string();
    prefix.push(".");
    let dir = clean.parent().unwrap_or(Path::new(""));
    let wanted = |name: &std::ffi::OsStr| {
        name.as_encoded_bytes()
            .starts_with(prefix.as_encoded_bytes())
    };
    check_links_below(root, dir, false, LinkRule::Out(&wanted))
}

/// Entries [`check_links_below`] reads before it refuses: a cargo `target` of a
/// large workspace holds some 10^5.
const MAX_WALK_ENTRIES: usize = 1_000_000;

/// Which links [`check_links_below`] refuses.
enum LinkRule<'a> {
    /// Links, among the entries whose name the filter accepts, that lead out of the
    /// project (through any number of hops), dangling or not.
    Out(&'a dyn Fn(&std::ffi::OsStr) -> bool),
    /// Every link (or junction), wherever it leads, but cargo's own: an uplifted
    /// `<name>.dSYM` directory on macOS, a link to `<relative path>` that stays in the
    /// project. Following in-project links would leave what lies behind them unwalked
    /// (#954).
    AnyButCargos,
}

/// Refuses when a link below `dir` (relative to `root`; itself checked as an output path)
/// breaks `rule`: a tool writing below `dir` would follow it (#954). Walked without
/// following links, into subdirectories when `recursive`. Fails closed: a directory or
/// entry that cannot be read is refused, as a link could hide behind it; a missing `dir`
/// passes.
fn check_links_below(root: &Path, dir: &Path, recursive: bool, rule: LinkRule) -> Result<()> {
    check_beneath(root, dir)
        .with_context(|| format!("`{}` leads outside the project", dir.display()))?;
    if matches!(rule, LinkRule::AnyButCargos) {
        match root.join(dir).symlink_metadata() {
            Ok(m) if m.file_type().is_symlink() => bail!(
                "`{}` is a link; Petard builds only into a real directory there (#954)",
                dir.display()
            ),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => bail!("cannot check `{}` for links: {e}", dir.display()),
        }
    }
    let unreadable = |rel: &Path, e: std::io::Error| {
        anyhow!(
            "cannot read `{}` to check it for links out of the project: {e}; fix its \
             permissions or remove it, and build again",
            rel.display()
        )
    };
    let mut todo = vec![dir.to_path_buf()];
    let mut seen = 0usize;
    while let Some(rel) = todo.pop() {
        let entries = match std::fs::read_dir(root.join(&rel)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(unreadable(&rel, e)),
        };
        for entry in entries {
            let entry = entry.map_err(|e| unreadable(&rel, e))?;
            seen += 1;
            if seen > MAX_WALK_ENTRIES {
                bail!(
                    "`{}` holds more than {MAX_WALK_ENTRIES} entries, too many to check \
                     for links out of the project; clean it and build again",
                    dir.display()
                );
            }
            let name = entry.file_name();
            let child = rel.join(&name);
            let ft = entry.file_type().map_err(|e| unreadable(&child, e))?;
            if ft.is_symlink() {
                match &rule {
                    LinkRule::Out(wanted) => {
                        if wanted(&name) {
                            check_beneath(root, &child).with_context(|| {
                                format!("the link {} leads outside the project", child.display())
                            })?;
                        }
                    }
                    LinkRule::AnyButCargos => {
                        if !is_cargo_dsym_link(root, &child)
                            && !is_build_script_link(root, dir, &child)
                        {
                            bail!(
                                "the link {} is in cargo's target directory, where cargo \
                                 makes none (but a macOS `.dSYM`) and build scripts such as \
                                 cxx's make them only below their `out` directory or in \
                                 `cxxbridge`, into the project or the cargo registry: clean \
                                 `target` and build again",
                                child.display()
                            );
                        }
                    }
                }
            } else if recursive && ft.is_dir() {
                todo.push(child);
            }
        }
    }
    Ok(())
}

/// A link a build script left in cargo's target directory `target` (#972): below its
/// `OUT_DIR` (`<profile>/build/<pkg>/out/...`, or `<triple>/<profile>/build/...` when
/// cross-compiling) or in `cxxbridge/...`, where cxx-build links generated headers and
/// sources, the crate's manifest directory and `cxx.h`. Accepted only when it resolves
/// inside the project or inside the cargo registry the build uses
/// (`<workspace>/.cargo/registry`), where cxx-build's links to a dependency's sources go.
/// Not walked through, and never written through by Petard.
fn is_build_script_link(root: &Path, target: &Path, rel: &Path) -> bool {
    let Ok(below) = rel.strip_prefix(target) else {
        return false;
    };
    let names: Vec<&std::ffi::OsStr> = below.iter().collect();
    // A profile directory (`debug`, `release`, a custom one), not one of cargo's others.
    let profile = |n: &std::ffi::OsStr| {
        !["deps", "build", ".fingerprint", "incremental", "cxxbridge"]
            .iter()
            .any(|o| n == *o)
    };
    let below_out = |build: usize| {
        names.len() > build + 3
            && names[build] == "build"
            && names[build + 2] == "out"
            && profile(names[build - 1])
    };
    // `<triple>/<profile>/...`: a target triple has dashes (`x86_64-unknown-linux-gnu`).
    let triple = names
        .first()
        .is_some_and(|n| profile(n) && n.as_encoded_bytes().contains(&b'-'));
    let placed =
        (names.len() >= 2 && names[0] == "cxxbridge") || below_out(1) || (triple && below_out(2));
    placed && (check_beneath(root, rel).is_ok() || resolves_into_registry(root, rel))
}

/// `rel` (in `root`), its links expanded as the OS would, lands in the cargo registry of
/// `root`'s workspace. Only a real one: `.cargo` and `registry` must be directories, not
/// links (or junctions), and the registry must resolve to its own place, or a link there
/// would move the accepted zone anywhere. Fails closed.
fn resolves_into_registry(root: &Path, rel: &Path) -> bool {
    let workspace = workspace_dir(root);
    let home = workspace_cargo_home(root);
    let registry = home.join("registry");
    let real_dir = |p: &Path| p.symlink_metadata().is_ok_and(|m| m.file_type().is_dir());
    if !real_dir(&home) || !real_dir(&registry) {
        return false;
    }
    let (Ok(workspace), Ok(registry)) = (canonical(&workspace), canonical(&registry)) else {
        return false;
    };
    if registry != workspace.join(".cargo").join("registry") {
        return false;
    }
    let root_c = canonical(root).unwrap_or_else(|_| root.to_path_buf());
    expand_links(&root_c, rel).is_ok_and(|r| canonical_prefix(&r).starts_with(&registry))
}

/// The link cargo makes when it uplifts a directory (`cargo_util::paths::link_or_copy`,
/// in practice macOS's `<bin>.dSYM`): named `*.dSYM`, its text a relative path down from
/// the link's directory (`deps/<bin>-<hash>.dSYM`), and resolved inside the project.
/// Not walked through: what it names lies below `target`, which is walked itself.
fn is_cargo_dsym_link(root: &Path, rel: &Path) -> bool {
    let named = rel
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("dSYM"));
    let down = std::fs::read_link(root.join(rel)).is_ok_and(|t| {
        t.components().count() > 0 && t.components().all(|c| matches!(c, Component::Normal(_)))
    });
    named && down && check_beneath(root, rel).is_ok()
}

/// `start` joined with `rel` the way the OS resolves it: `..` climbs from where the walk
/// is, and each component that exists as a link is replaced by its target, whether or not
/// the target exists. Components that do not exist are kept as given.
fn expand_links(start: &Path, rel: &Path) -> Result<PathBuf> {
    let mut at = start.to_path_buf();
    let mut todo: Vec<std::ffi::OsString> = rel
        .components()
        .rev()
        .map(|c| c.as_os_str().to_os_string())
        .collect();
    let mut hops = 0u32;
    while let Some(name) = todo.pop() {
        match Path::new(&name).components().next() {
            Some(Component::CurDir) | None => continue,
            Some(Component::ParentDir) => {
                at.pop();
                continue;
            }
            _ => {}
        }
        let next = at.join(&name);
        let is_link = next
            .symlink_metadata()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        if !is_link {
            at = next;
            continue;
        }
        hops += 1;
        if hops > MAX_LINK_HOPS {
            bail!("path escapes project workspace (too many symlinks)");
        }
        let target = std::fs::read_link(&next)
            .with_context(|| format!("read symlink {}", next.display()))?;
        let mut comps = target.components().peekable();
        if target.has_root() {
            // An absolute target (or `\x` on Windows) starts the walk over from its root.
            at = PathBuf::new();
            while let Some(c @ (Component::Prefix(_) | Component::RootDir)) = comps.peek() {
                at.push(c.as_os_str());
                comps.next();
            }
        } else if matches!(comps.peek(), Some(Component::Prefix(_))) {
            // `C:x` is relative to a drive's current directory: no meaning in a project.
            bail!("path escapes project workspace (drive-relative symlink)");
        }
        let rest: Vec<_> = comps.map(|c| c.as_os_str().to_os_string()).collect();
        todo.extend(rest.into_iter().rev());
    }
    Ok(at)
}

fn floor_char_boundary(s: &str, i: usize) -> usize {
    let mut i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_char_boundary(s: &str, i: usize) -> usize {
    let mut i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// UTF-8-safe head+tail truncation; never splits a character.
pub fn truncate_output(s: &str) -> String {
    if s.len() <= MAX_OUTPUT_BYTES {
        return s.to_string();
    }
    let head_end = floor_char_boundary(s, OUTPUT_HEAD_BYTES);
    let tail_start = ceil_char_boundary(s, s.len().saturating_sub(OUTPUT_TAIL_BYTES));
    if tail_start <= head_end {
        return s.to_string();
    }
    format!(
        "{}\n...(truncated {} bytes)...\n{}",
        &s[..head_end],
        tail_start - head_end,
        &s[tail_start..]
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeoutKind {
    Build,
    Test,
    Run,
}

impl TimeoutKind {
    pub fn env_var(self) -> &'static str {
        match self {
            Self::Build => "PETARD_BUILD_TIMEOUT_SECS",
            Self::Test => "PETARD_TEST_TIMEOUT_SECS",
            Self::Run => "PETARD_RUN_TIMEOUT_SECS",
        }
    }

    pub fn default_secs(self) -> u64 {
        match self {
            Self::Build => 600,
            Self::Test => 900,
            Self::Run => 30,
        }
    }

    pub fn max_secs(self) -> u64 {
        match self {
            Self::Build | Self::Test => 3600,
            Self::Run => 600,
        }
    }
}

/// The env value (missing, zero or unparsable falls back to the default), replaced by a
/// positive per-call override; the result never exceeds the kind's max.
pub fn resolve_timeout_secs(kind: TimeoutKind, env: Option<&str>, per_call: Option<u64>) -> u64 {
    let base = env
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or_else(|| kind.default_secs());
    per_call
        .filter(|n| *n > 0)
        .unwrap_or(base)
        .min(kind.max_secs())
}

pub fn timeout_for(kind: TimeoutKind, args: &Value) -> Result<Duration> {
    let per_call = match args.get("timeout_secs") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .filter(|n| *n > 0)
                .ok_or_else(|| anyhow!("timeout_secs must be a positive integer"))?,
        ),
    };
    let env = std::env::var(kind.env_var()).ok();
    Ok(Duration::from_secs(resolve_timeout_secs(
        kind,
        env.as_deref(),
        per_call,
    )))
}

/// Linkers and `cc` build scripts write temp files; under the sandbox they go to the
/// writable workspace volume instead of the small `/tmp` tmpfs.
pub fn tool_tmpdir(project_root: &Path) -> Option<PathBuf> {
    project_root
        .starts_with(WORKSPACE_ROOT)
        .then(|| Path::new(WORKSPACE_ROOT).join(".petard").join("tmp"))
}

fn apply_tool_env(cmd: &mut Command, project_root: &Path) {
    if let Some(dir) = tool_tmpdir(project_root) {
        if std::fs::create_dir_all(&dir).is_ok() {
            cmd.env("TMPDIR", dir);
        }
    }
}

/// Untruncated output, so summaries parse from the whole run.
struct CmdOutput {
    code: i32,
    stdout: String,
    stderr: String,
    timed_out: bool,
}

async fn run_cmd_full(mut cmd: Command, limit: Duration) -> Result<CmdOutput> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = cmd.spawn().context("spawn toolchain command")?;
    let Ok(out) = timeout(limit, child.wait_with_output()).await else {
        return Ok(CmdOutput {
            code: -1,
            stdout: String::new(),
            stderr: format!(
                "toolchain command timed out after {}s (pass a larger timeout_secs, up to the configured max)",
                limit.as_secs()
            ),
            timed_out: true,
        });
    };
    let out = out.context("wait toolchain command")?;
    Ok(CmdOutput {
        code: out.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        timed_out: false,
    })
}

async fn run_cmd(cmd: Command, limit: Duration) -> Result<(i32, String, String)> {
    let out = run_cmd_full(cmd, limit).await?;
    if out.timed_out {
        bail!("{}", out.stderr);
    }
    Ok((
        out.code,
        truncate_output(&out.stdout),
        truncate_output(&out.stderr),
    ))
}

fn file_digest(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let mut h = DefaultHasher::new();
    bytes.hash(&mut h);
    Ok(format!("{:016x}", h.finish()))
}

fn build_fingerprint(
    profile: &str,
    flags: &[&str],
    sources: &[String],
    output: &str,
    project_root: &Path,
) -> Result<String> {
    let mut h = DefaultHasher::new();
    profile.hash(&mut h);
    for f in flags {
        f.hash(&mut h);
    }
    output.hash(&mut h);
    for s in sources {
        s.hash(&mut h);
        let path = resolve_in_project(project_root, s)?;
        let dig = file_digest(&path)?;
        dig.hash(&mut h);
    }
    Ok(format!("{:016x}", h.finish()))
}

fn cache_file(project_root: &Path) -> Result<PathBuf> {
    resolve_in_project(project_root, ".petard/build-cache.json")
}

/// Writes a file of Petard's own: into a new file beside it (`O_EXCL`, which a planted
/// link fails), then renamed over it, so a symlink or a hard link at `path` is replaced,
/// never written through ([`resolve_in_project`] has checked the directories) (#954).
fn write_own_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("no file name"))?;
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(format!(
        ".tmp-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let tmp = path.with_file_name(tmp_name);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .and_then(|mut f| f.write_all(bytes))
        .and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

fn load_build_cache(project_root: &Path) -> Option<Value> {
    let path = cache_file(project_root).ok()?;
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn save_build_cache(project_root: &Path, value: &Value) {
    let Ok(path) = cache_file(project_root) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(raw) = serde_json::to_string_pretty(value) {
        let _ = write_own_file(&path, raw.as_bytes());
    }
}

fn obj_stem(rel: &str) -> String {
    rel.replace('\\', "/").replace(['/', '.'], "_")
}

/// The file gcc writes for `-o output`, checked against links out of the project. gcc on
/// Windows (MinGW) writes `ab.exe` for `-o ab`: name that file, so the cache finds it and
/// `binary` points at it (#790), and check it, not only `ab` (#954).
fn c_output_path(project_root: &Path, output: &str) -> Result<PathBuf> {
    let out = resolve_in_project(project_root, output)?;
    #[cfg(windows)]
    if out.extension().is_none() {
        return resolve_in_project(project_root, &format!("{output}.exe"));
    }
    Ok(out)
}

pub async fn exec_build(
    project_root: &Path,
    profile: ToolchainProfile,
    args: &Value,
) -> Result<Value> {
    match profile {
        ToolchainProfile::None => {
            bail!("project toolchain is none; pick c-gnu|python3|node22|rust-stable|go-stable")
        }
        ToolchainProfile::CGnu => build_c(project_root, args).await,
        ToolchainProfile::Python3 => build_python(project_root, args).await,
        ToolchainProfile::Node22 => build_node(project_root, args).await,
        ToolchainProfile::RustStable => build_rust(project_root, args).await,
        ToolchainProfile::GoStable => build_go(project_root, args).await,
    }
}

async fn build_c(project_root: &Path, args: &Value) -> Result<Value> {
    let t0 = Instant::now();
    let limit = timeout_for(TimeoutKind::Build, args)?;
    let force = args.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
    let output = args
        .get("output")
        .and_then(|v| v.as_str())
        .unwrap_or("bugsum");
    let mut sources: Vec<String> = args
        .get("sources")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if sources.is_empty() {
        let source = args
            .get("source")
            .and_then(|v| v.as_str())
            .unwrap_or("bugsum.c");
        sources.push(source.to_string());
    }
    if sources.len() > 32 {
        bail!("too many sources (max 32)");
    }
    let mut resolved = Vec::new();
    for s in &sources {
        let path = resolve_in_project(project_root, s)?;
        if !path.is_file() {
            bail!("source not found: {s}");
        }
        resolved.push(path);
    }
    let out = c_output_path(project_root, output)?;
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent).ok();
    }

    let fingerprint = build_fingerprint("c-gnu", C_FLAGS, &sources, output, project_root)?;
    if !force && out.is_file() {
        if let Some(prev) = load_build_cache(project_root) {
            let same_fp =
                prev.get("fingerprint").and_then(|v| v.as_str()) == Some(fingerprint.as_str());
            let same_out = prev.get("output").and_then(|v| v.as_str()) == Some(output);
            if same_fp && same_out {
                let ms = t0.elapsed().as_millis() as u64;
                let mut command_json = vec![
                    "gcc".to_string(),
                    "-O0".to_string(),
                    "-g".to_string(),
                    "-fno-omit-frame-pointer".to_string(),
                    "-o".to_string(),
                    output.to_string(),
                ];
                command_json.extend(sources.iter().cloned());
                return Ok(json!({
                    "ok": true,
                    "toolchain": "c-gnu",
                    "cache": "hit",
                    "build_ms": ms,
                    "objects_rebuilt": 0,
                    "command": command_json,
                    "exit_code": 0,
                    "stdout": "",
                    "stderr": "build cache hit (sources unchanged)",
                    "binary": out.display().to_string(),
                    "binary_rel": output,
                    "sources": sources,
                    "fingerprint": fingerprint,
                }));
            }
        }
    }

    // Per-TU object cache under .petard/obj/
    let obj_dir = resolve_in_project(project_root, ".petard/obj")?;
    std::fs::create_dir_all(&obj_dir).context("create .petard/obj")?;
    let mut objects: Vec<PathBuf> = Vec::new();
    let mut objects_rebuilt: u32 = 0;
    let mut compile_stdout = String::new();
    let mut compile_stderr = String::new();

    for (src_rel, src_path) in sources.iter().zip(resolved.iter()) {
        let dig = file_digest(src_path)?;
        let stem = obj_stem(src_rel);
        let obj_path = resolve_in_project(project_root, &format!(".petard/obj/{stem}.o"))?;
        let meta_path = resolve_in_project(project_root, &format!(".petard/obj/{stem}.o.meta"))?;
        let reuse = !force
            && obj_path.is_file()
            && std::fs::read_to_string(&meta_path).ok().as_deref() == Some(dig.as_str());
        if !reuse {
            let mut cmd = Command::new("gcc");
            cmd.current_dir(project_root)
                .args(C_FLAGS)
                .args(["-c", "-o"])
                .arg(&obj_path)
                .arg(src_path);
            apply_tool_env(&mut cmd, project_root);
            let (code, stdout, stderr) = run_cmd(cmd, limit).await?;
            compile_stdout.push_str(&stdout);
            compile_stderr.push_str(&stderr);
            if code != 0 {
                let ms = t0.elapsed().as_millis() as u64;
                return Ok(json!({
                    "ok": false,
                    "toolchain": "c-gnu",
                    "cache": "miss",
                    "build_ms": ms,
                    "objects_rebuilt": objects_rebuilt + 1,
                    "command": ["gcc", "-O0", "-g", "-fno-omit-frame-pointer", "-c", "-o",
                        obj_path.display().to_string(), src_rel.clone()],
                    "exit_code": code,
                    "stdout": compile_stdout,
                    "stderr": compile_stderr,
                    "binary": Value::Null,
                    "binary_rel": Value::Null,
                    "sources": sources,
                    "fingerprint": fingerprint,
                }));
            }
            let _ = write_own_file(&meta_path, dig.as_bytes());
            objects_rebuilt = objects_rebuilt.saturating_add(1);
        }
        objects.push(obj_path);
    }

    let mut link = Command::new("gcc");
    link.current_dir(project_root)
        .args(C_FLAGS)
        .arg("-o")
        .arg(&out);
    for obj in &objects {
        link.arg(obj);
    }
    apply_tool_env(&mut link, project_root);
    let (code, stdout, stderr) = run_cmd(link, limit).await?;
    compile_stdout.push_str(&stdout);
    compile_stderr.push_str(&stderr);
    let ms = t0.elapsed().as_millis() as u64;
    let cache_kind = if code != 0 {
        "miss"
    } else if objects_rebuilt == 0 {
        "link"
    } else if objects_rebuilt < sources.len() as u32 {
        "partial"
    } else {
        "miss"
    };

    if code == 0 {
        save_build_cache(
            project_root,
            &json!({
                "fingerprint": fingerprint,
                "output": output,
                "sources": sources,
                "toolchain": "c-gnu",
                "objects_rebuilt": objects_rebuilt,
            }),
        );
    }

    let mut command_json = vec![
        "gcc".to_string(),
        "-O0".to_string(),
        "-g".to_string(),
        "-fno-omit-frame-pointer".to_string(),
        "-o".to_string(),
        output.to_string(),
    ];
    command_json.extend(sources.iter().cloned());
    Ok(json!({
        "ok": code == 0,
        "toolchain": "c-gnu",
        "cache": cache_kind,
        "build_ms": ms,
        "objects_rebuilt": objects_rebuilt,
        "command": command_json,
        "exit_code": code,
        "stdout": compile_stdout,
        "stderr": compile_stderr,
        "binary": if code == 0 { json!(out.display().to_string()) } else { Value::Null },
        "binary_rel": if code == 0 { json!(output) } else { Value::Null },
        "sources": sources,
        "fingerprint": fingerprint,
    }))
}

async fn build_python(project_root: &Path, args: &Value) -> Result<Value> {
    let t0 = Instant::now();
    let limit = timeout_for(TimeoutKind::Build, args)?;
    let source = args
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("main.py");
    let src = resolve_in_project(project_root, source)?;
    if !src.is_file() {
        bail!("source not found: {source}");
    }
    let fingerprint = build_fingerprint(
        "python3",
        &["py_compile"],
        &[source.to_string()],
        source,
        project_root,
    )?;
    if let Some(prev) = load_build_cache(project_root) {
        if prev.get("fingerprint").and_then(|v| v.as_str()) == Some(fingerprint.as_str()) {
            let ms = t0.elapsed().as_millis() as u64;
            return Ok(json!({
                "ok": true,
                "toolchain": "python3",
                "cache": "hit",
                "build_ms": ms,
                "command": ["python3", "-m", "py_compile", source],
                "exit_code": 0,
                "stdout": "",
                "stderr": "build cache hit (sources unchanged)",
                "entry_rel": source,
                "fingerprint": fingerprint,
            }));
        }
    }
    let mut cmd = Command::new("python3");
    cmd.current_dir(project_root)
        .args(["-m", "py_compile"])
        .arg(&src);
    apply_tool_env(&mut cmd, project_root);
    let (code, stdout, stderr) = run_cmd(cmd, limit).await?;
    let ms = t0.elapsed().as_millis() as u64;
    if code == 0 {
        save_build_cache(
            project_root,
            &json!({
                "fingerprint": fingerprint,
                "output": source,
                "toolchain": "python3",
            }),
        );
    }
    Ok(json!({
        "ok": code == 0,
        "toolchain": "python3",
        "cache": "miss",
        "build_ms": ms,
        "command": ["python3", "-m", "py_compile", source],
        "exit_code": code,
        "stdout": stdout,
        "stderr": stderr,
        "entry_rel": source,
        "fingerprint": fingerprint,
    }))
}

async fn build_node(project_root: &Path, args: &Value) -> Result<Value> {
    let t0 = Instant::now();
    let limit = timeout_for(TimeoutKind::Build, args)?;
    let source = args
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("main.js");
    let src = resolve_in_project(project_root, source)?;
    if !src.is_file() {
        bail!("source not found: {source}");
    }
    let fingerprint = build_fingerprint(
        "node22",
        &["--check"],
        &[source.to_string()],
        source,
        project_root,
    )?;
    if let Some(prev) = load_build_cache(project_root) {
        if prev.get("fingerprint").and_then(|v| v.as_str()) == Some(fingerprint.as_str()) {
            let ms = t0.elapsed().as_millis() as u64;
            return Ok(json!({
                "ok": true,
                "toolchain": "node22",
                "cache": "hit",
                "build_ms": ms,
                "command": ["node", "--check", source],
                "exit_code": 0,
                "stdout": "",
                "stderr": "build cache hit (sources unchanged)",
                "entry_rel": source,
                "fingerprint": fingerprint,
            }));
        }
    }
    let mut cmd = Command::new("node");
    cmd.current_dir(project_root).args(["--check"]).arg(&src);
    apply_tool_env(&mut cmd, project_root);
    let (code, stdout, stderr) = run_cmd(cmd, limit).await?;
    let ms = t0.elapsed().as_millis() as u64;
    if code == 0 {
        save_build_cache(
            project_root,
            &json!({
                "fingerprint": fingerprint,
                "output": source,
                "toolchain": "node22",
            }),
        );
    }
    Ok(json!({
        "ok": code == 0,
        "toolchain": "node22",
        "cache": "miss",
        "build_ms": ms,
        "command": ["node", "--check", source],
        "exit_code": code,
        "stdout": stdout,
        "stderr": stderr,
        "entry_rel": source,
        "fingerprint": fingerprint,
    }))
}

/// `cargo build` argv from the optional `package`, `lib`, `locked`, `release`, `features`.
fn cargo_build_argv(args: &Value) -> Result<Vec<String>> {
    let flag = |key: &str| -> Result<bool> {
        match args.get(key) {
            None | Some(Value::Null) => Ok(false),
            Some(Value::Bool(b)) => Ok(*b),
            Some(_) => bail!("{key} must be a boolean"),
        }
    };
    let targets = if flag("lib")? {
        exec_test::TargetScope::Lib
    } else {
        exec_test::TargetScope::Default
    };
    let mut argv = vec!["cargo".to_string(), "build".to_string()];
    argv.extend(exec_test::cargo_selection_args(
        flag("locked")?,
        exec_test::opt_token(args, "package")?.as_deref(),
        targets,
        false,
        &exec_test::token_list(args, "features")?,
    ));
    if flag("release")? {
        argv.push("--release".to_string());
    }
    Ok(argv)
}

async fn build_rust(project_root: &Path, args: &Value) -> Result<Value> {
    let t0 = Instant::now();
    let limit = timeout_for(TimeoutKind::Build, args)?;
    if project_root.join("Cargo.toml").is_file() {
        let argv = cargo_build_argv(args)?;
        ensure_cargo_workspace_in_project(project_root)?;
        let mut cmd = Command::new(&argv[0]);
        cmd.current_dir(project_root).args(&argv[1..]);
        apply_rust_env(&mut cmd, project_root);
        apply_tool_env(&mut cmd, project_root);
        let (code, stdout, stderr) = run_cmd(cmd, limit).await?;
        let ms = t0.elapsed().as_millis() as u64;
        return Ok(json!({
            "ok": code == 0,
            "toolchain": "rust-stable",
            "cache": "miss",
            "build_ms": ms,
            "command": argv,
            "exit_code": code,
            "stdout": stdout,
            "stderr": stderr,
        }));
    }
    let source = args
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("main.rs");
    let output = args
        .get("output")
        .and_then(|v| v.as_str())
        .unwrap_or("main");
    let src = resolve_in_project(project_root, source)?;
    let out = resolve_in_project(project_root, output)?;
    rustc_temps_stay_in_project(project_root, output)?;
    // rustc for MSVC also writes the debug info next to the binary, as `<stem>.pdb`.
    #[cfg(windows)]
    resolve_in_project(
        project_root,
        &safe_rel(output)?.with_extension("pdb").to_string_lossy(),
    )?;
    if !src.is_file() {
        bail!("source not found: {source}");
    }
    let fingerprint = build_fingerprint(
        "rust-stable",
        &["-g"],
        &[source.to_string()],
        output,
        project_root,
    )?;
    if out.is_file() {
        if let Some(prev) = load_build_cache(project_root) {
            if prev.get("fingerprint").and_then(|v| v.as_str()) == Some(fingerprint.as_str()) {
                let ms = t0.elapsed().as_millis() as u64;
                return Ok(json!({
                    "ok": true,
                    "toolchain": "rust-stable",
                    "cache": "hit",
                    "build_ms": ms,
                    "command": ["rustc", "-g", "-o", output, source],
                    "exit_code": 0,
                    "stdout": "",
                    "stderr": "build cache hit (sources unchanged)",
                    "binary": out.display().to_string(),
                    "binary_rel": output,
                    "fingerprint": fingerprint,
                }));
            }
        }
    }
    let mut cmd = Command::new("rustc");
    apply_rust_env(&mut cmd, project_root);
    cmd.current_dir(project_root)
        .args(["-g", "-o"])
        .arg(&out)
        .arg(&src);
    apply_tool_env(&mut cmd, project_root);
    let (code, stdout, stderr) = run_cmd(cmd, limit).await?;
    let ms = t0.elapsed().as_millis() as u64;
    if code == 0 {
        save_build_cache(
            project_root,
            &json!({
                "fingerprint": fingerprint,
                "output": output,
                "toolchain": "rust-stable",
            }),
        );
    }
    Ok(json!({
        "ok": code == 0,
        "toolchain": "rust-stable",
        "cache": "miss",
        "build_ms": ms,
        "command": ["rustc", "-g", "-o", output, source],
        "exit_code": code,
        "stdout": stdout,
        "stderr": stderr,
        "binary": if code == 0 { json!(out.display().to_string()) } else { Value::Null },
        "binary_rel": if code == 0 { json!(output) } else { Value::Null },
        "fingerprint": fingerprint,
    }))
}

/// Debug-friendly Go build: no optimisation, no inlining (the `-O0 -g` of `c-gnu`).
const GO_GCFLAGS: &str = "-gcflags=all=-N -l";

/// The Go package to build: `.` by default, else a `./`-relative path inside the project.
/// Neither the package directory, its module's `go.mod`, nor any file `go build` would read
/// from the package directory (from every directory below it for `/...`) may be a symlink
/// that leads outside.
fn go_package_arg(project_root: &Path, args: &Value) -> Result<String> {
    let raw = match args.get("package") {
        None | Some(Value::Null) => ".",
        Some(Value::String(s)) => s.trim(),
        Some(_) => bail!("package must be a string"),
    };
    let (dir, recursive) = match raw {
        "." => (project_root.to_path_buf(), false),
        "./..." => (project_root.to_path_buf(), true),
        _ => {
            let rel = raw.strip_prefix("./").ok_or_else(|| {
                anyhow!("package must be \".\" or start with \"./\" (got {raw:?})")
            })?;
            let (rel, recursive) = match rel.strip_suffix("/...") {
                Some(rel) => (rel, true),
                None => (rel, false),
            };
            (resolve_in_project(project_root, rel)?, recursive)
        }
    };
    let root = canonical(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    go_mod_stays_in_project(project_root, &root, &dir)?;
    go_inputs_stay_in_project(&root, &dir, recursive, 0)?;
    Ok(raw.to_string())
}

/// Refuses a module whose `go.mod` (the nearest one from `dir` up to the project root, as
/// `go` finds it) is a symlink resolving outside `root` (canonical).
fn go_mod_stays_in_project(project_root: &Path, root: &Path, dir: &Path) -> Result<()> {
    let mut at = dir.to_path_buf();
    loop {
        let go_mod = at.join("go.mod");
        if go_mod.symlink_metadata().is_ok() {
            if let Ok(target) = canonical(&go_mod) {
                if !target.starts_with(root) {
                    let shown = go_mod.strip_prefix(project_root).unwrap_or(&go_mod);
                    bail!(
                        "{} is a symlink to {}, outside the project; Go builds read only project files",
                        shown.display(),
                        target.display()
                    );
                }
            }
            return Ok(());
        }
        if at == project_root || !at.pop() {
            return Ok(());
        }
    }
}

/// Refuses a file in `dir` that is a symlink resolving outside `root` (canonical). With
/// `recursive`, walks the subdirectories `go` would match with `/...` (not `.`/`_`-prefixed
/// or `testdata`); symlinked directories are skipped, as `/...` does not match through them.
/// A symlinked directory reached by an import is not checked (documented, like `replace`).
fn go_inputs_stay_in_project(root: &Path, dir: &Path, recursive: bool, depth: u32) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        // Missing or unreadable: `go build` reports it.
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() {
            // `go` reads a symlinked file but never descends into a symlinked directory.
            if let Ok(target) = canonical(&path) {
                if !target.starts_with(root) && !target.is_dir() {
                    let shown = path.strip_prefix(root).unwrap_or(&path);
                    bail!(
                        "{} is a symlink to {}, outside the project; Go builds read only project files",
                        shown.display(),
                        target.display()
                    );
                }
            }
        } else if recursive && kind.is_dir() && depth < 64 {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !(name.starts_with('.') || name.starts_with('_') || name == "testdata") {
                go_inputs_stay_in_project(root, &path, true, depth + 1)?;
            }
        }
    }
    Ok(())
}

fn go_build_argv(output: &str, target: &str) -> Vec<String> {
    ["go", "build", GO_GCFLAGS, "-o", output, target]
        .into_iter()
        .map(str::to_string)
        .collect()
}

/// `go build` of the module's `package` (default `.`) when the project has `go.mod`, else of
/// the single file `source` (default `main.go`). Caches stay under the workspace volume.
async fn build_go(project_root: &Path, args: &Value) -> Result<Value> {
    if !ToolchainProfile::GoStable.installed() {
        bail!("{GO_NOT_INSTALLED}");
    }
    let t0 = Instant::now();
    let limit = timeout_for(TimeoutKind::Build, args)?;
    let output = args
        .get("output")
        .and_then(|v| v.as_str())
        .unwrap_or("main");
    let out = resolve_in_project(project_root, output)?;
    let (target, overlay) = if project_root.join("go.mod").is_file() {
        (go_package_arg(project_root, args)?, None)
    } else {
        let source = args
            .get("source")
            .and_then(|v| v.as_str())
            .unwrap_or("main.go");
        // A clear early error; the overlay below is what closes the window.
        no_go_mod_above_project(project_root)?;
        if !resolve_in_project(project_root, source)?.is_file() {
            bail!("source not found: {source} (and no go.mod in the project)");
        }
        let overlay = GoModOverlay::create(project_root, limit).await?;
        // `./` keeps a file named like a flag from being read as one.
        (format!("./{}", safe_rel(source)?.display()), Some(overlay))
    };
    let mut argv = go_build_argv(output, &target);
    if let Some(overlay) = &overlay {
        argv.splice(
            2..2,
            ["-overlay".to_string(), overlay.json.display().to_string()],
        );
    }
    let mut cmd = Command::new(&argv[0]);
    cmd.current_dir(project_root).args(&argv[1..]);
    apply_go_env(&mut cmd, project_root);
    apply_tool_env(&mut cmd, project_root);
    let (code, stdout, stderr) = run_cmd(cmd, limit).await?;
    let ms = t0.elapsed().as_millis() as u64;
    Ok(json!({
        "ok": code == 0,
        "toolchain": "go-stable",
        "cache": "miss",
        "build_ms": ms,
        "command": argv,
        "exit_code": code,
        "stdout": stdout,
        "stderr": stderr,
        "binary": if code == 0 { json!(out.display().to_string()) } else { Value::Null },
        "binary_rel": if code == 0 { json!(output) } else { Value::Null },
    }))
}

/// Refuses a build of a project with no `go.mod` of its own when a directory above the
/// project root holds one (#573). Go would build the project as a package of that module,
/// whose other packages lie outside the project and could be compiled with it. Both the
/// path as given and the physical one are checked: Go walks up from its working directory,
/// which it may see either way.
fn no_go_mod_above_project(project_root: &Path) -> Result<()> {
    let mut roots = vec![project_root.to_path_buf()];
    if let Ok(physical) = canonical(project_root) {
        roots.push(physical);
    }
    for root in &roots {
        for dir in root.ancestors().skip(1) {
            let found = dir.join("go.mod");
            // As Go's own lookup: a go.mod that is not a directory.
            if std::fs::metadata(&found).is_ok_and(|m| !m.is_dir()) {
                bail!(
                    "refused: {} is above the project root, so Go would build this project as part \
                     of that module and could compile code outside the project. Give the project \
                     its own go.mod (go mod init <name>) or remove the outer one.",
                    found.display()
                );
            }
        }
    }
    Ok(())
}

/// A `go build -overlay` that puts a generated `go.mod` at the project root of a project
/// that has none (#573). Go looks for the main module's `go.mod` through the overlay, so it
/// stops at the project root and never reads a `go.mod` above it, however late one appears
/// there: `no_go_mod_above_project` alone left a window between its check and Go's own
/// lookup. `GO111MODULE=off` would close it too, but GOPATH mode builds relative imports
/// (`import "../../outside/x"`) and `$GOPATH/src` packages, both outside the project. The
/// generated module requires nothing, so a single file builds against the standard library
/// only, as it does in module mode with no `go.mod` at all, and its source paths (DWARF)
/// stay the project's own. The files live in a fresh private directory, removed on drop.
struct GoModOverlay {
    dir: PathBuf,
    json: PathBuf,
}

impl GoModOverlay {
    async fn create(project_root: &Path, limit: Duration) -> Result<Self> {
        // Go resolves its working directory physically (getcwd), so the overlay names the
        // project root both as given and physically. The overlay is JSON, which holds only
        // UTF-8: a path that is not would be written altered, match nothing, and Go would
        // look for go.mod above the project after all (#1044). Refused before go runs.
        let mut roots = vec![std::path::absolute(project_root)?];
        if let Ok(physical) = canonical(project_root) {
            roots.push(physical);
        }
        let mut keys = Vec::new();
        for root in &roots {
            let key = root.join("go.mod");
            let Some(key) = key.to_str() else {
                bail!(
                    "refused: the project path {} is not valid UTF-8, so Go's go.mod lookup \
                     cannot be pinned to the project root and could reach a go.mod above it. \
                     Give the project its own go.mod (go mod init <name>) or move it to a \
                     UTF-8 path.",
                    root.display()
                );
            };
            keys.push(key.to_string());
        }
        let dir = private_temp_dir("petard-go-overlay")?;
        let overlay = Self {
            json: dir.join("overlay.json"),
            dir,
        };
        let go_mod = overlay.dir.join("go.mod");
        let Some(target) = go_mod.to_str().map(str::to_string) else {
            bail!(
                "refused: the temp dir {} is not valid UTF-8, so the Go overlay cannot name it",
                overlay.dir.display()
            );
        };
        let version = go_language_version(&overlay.dir, project_root, limit).await?;
        write_new(
            &go_mod,
            format!("module petard.invalid/single-file\n\ngo {version}\n").as_bytes(),
        )?;
        let mut replace = serde_json::Map::new();
        for key in keys {
            replace.insert(key, json!(target));
        }
        write_new(
            &overlay.json,
            json!({ "Replace": replace }).to_string().as_bytes(),
        )?;
        Ok(overlay)
    }
}

impl Drop for GoModOverlay {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.json);
        let _ = std::fs::remove_file(self.dir.join("go.mod"));
        let _ = std::fs::remove_dir(&self.dir);
    }
}

/// A new directory under the host's temp dir, private to petard-host (0700 on Unix). It must
/// not exist yet: a name planted in advance, as a directory or a link, is refused.
fn private_temp_dir(prefix: &str) -> Result<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "{prefix}-{}-{}-{nanos}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut b = std::fs::DirBuilder::new();
        b.mode(0o700);
        b
    };
    #[cfg(not(unix))]
    let builder = std::fs::DirBuilder::new();
    builder
        .create(&dir)
        .with_context(|| format!("create {}", dir.display()))?;
    Ok(dir)
}

/// Writes a file that must not exist yet (no following a planted link).
fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("create {}", path.display()))?;
    f.write_all(bytes)
        .with_context(|| format!("write {}", path.display()))
}

/// The installed toolchain's language version (`1.27.4` for `go1.27.4`), so a generated
/// `go.mod` builds with the same language as a single file with no module would. Run in
/// `dir`, with no module to find, and the build's environment.
async fn go_language_version(dir: &Path, project_root: &Path, limit: Duration) -> Result<String> {
    let mut cmd = Command::new("go");
    cmd.current_dir(dir).args(["env", "GOVERSION"]);
    apply_go_env(&mut cmd, project_root);
    let (code, stdout, stderr) = run_cmd(cmd, limit).await?;
    let version = stdout
        .trim()
        .strip_prefix("go")
        .and_then(|v| v.split_whitespace().next())
        .unwrap_or("");
    if code != 0
        || version.is_empty()
        || !version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.')
    {
        bail!("could not read the Go version (go env GOVERSION): {stdout}{stderr}");
    }
    Ok(version.to_string())
}

/// Build and module caches on the workspace volume; never download another toolchain.
/// The host process's own `GOFLAGS` (`-toolexec=...` would run a program per compile step)
/// and any `go env -w` file are ignored; the build gets only the flags `go_build_argv` gives.
/// `GOWORK=off`: no `go.work`, in the project or above it, adds modules from outside the
/// project to the build (#573). `GO111MODULE=on`, whatever the host has: GOPATH mode would
/// build relative imports and `$GOPATH/src` packages from outside the project, and a project
/// with no `go.mod` gets a generated one through `GoModOverlay`.
fn apply_go_env(cmd: &mut Command, project_root: &Path) {
    let workspace = workspace_dir(project_root);
    cmd.env_remove("GOFLAGS")
        .env("GOENV", "off")
        .env("GOWORK", "off")
        .env("GO111MODULE", "on")
        .env("GOCACHE", workspace.join(".gocache"))
        .env("GOPATH", workspace.join(".go"))
        .env("GOTOOLCHAIN", "local");
}

/// `/workspace` for a project at `/workspace/projects/<id>`.
fn workspace_dir(project_root: &Path) -> PathBuf {
    project_root
        .parent()
        .and_then(|p| p.parent())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| project_root.to_path_buf())
}

fn workspace_cargo_home(project_root: &Path) -> PathBuf {
    workspace_dir(project_root).join(".cargo")
}

/// Cargo artifacts go to the project's own `target/`, whatever petard-host inherited or the
/// project configures: a CARGO_TARGET_DIR from petard-host's environment, or a
/// `build.target-dir` in the project's `.cargo/config.toml`, would put them (and the
/// `run_binary` paths that point at them) outside the project.
///
/// CARGO_TARGET_DIR outranks every other setting, so it is removed; CARGO_BUILD_TARGET_DIR
/// outranks any config file. The value is absolute because cargo resolves a relative one
/// against the current directory, not the workspace root, so `target` from a subdirectory
/// would land in `<subdir>/target`.
pub(crate) fn pin_cargo_target_dir(cmd: &mut Command, project_root: &Path) {
    cmd.env_remove("CARGO_TARGET_DIR")
        .env("CARGO_BUILD_TARGET_DIR", project_root.join("target"));
}

/// Whether a cargo command run in `cwd` builds a different workspace than the project
/// root's, such as an unrelated `tools/foo/Cargo.toml` inside the project. Pinning that one
/// to `<project>/target` too would share one target dir between two workspaces: they
/// contend for its lock and same-named binaries overwrite each other.
///
/// It follows cargo's own lookup (`cargo_workspace_root`) from the physical `cwd`, as cargo
/// sees it: the nearest `Cargo.toml` from there up to the project root is the package. A
/// workspace root below the project root means another workspace; the project root means
/// the project's own. So does a root outside the project, found above the project root or
/// through a symlinked directory: the command still runs (a terminal is the person's), but
/// its artifacts are pinned into the project rather than left in that other tree. A `cwd`
/// outside the project, one that cannot be resolved, or a manifest cargo refuses on the
/// way (nothing builds there) counts as the project's own.
pub(crate) fn in_other_cargo_workspace(project_root: &Path, cwd: &Path) -> bool {
    let (Ok(root), Ok(cwd)) = (canonical(project_root), canonical(cwd)) else {
        return false;
    };
    if cwd == root || !cwd.starts_with(&root) {
        return false;
    }
    // `exists`, as cargo's `find_root_manifest_for_wd`: a directory named `Cargo.toml` is
    // the manifest cargo then fails to read.
    let Some(package) = cwd
        .ancestors()
        .take_while(|d| *d != root)
        .find(|d| d.join("Cargo.toml").exists())
    else {
        return false;
    };
    cargo_workspace_root(package).is_ok_and(|ws| ws != root && ws.starts_with(&root))
}

/// Refuses a cargo project whose workspace root, as cargo finds it from the project root, is
/// outside the project: a `package.workspace` pointer out of it, or no `workspace` table in
/// the project's manifest and one in a directory above it that does not exclude the
/// project. Cargo would read that manifest and build in its workspace; the structured build
/// and test tools look no further than the project. A `package.workspace` pointer to a
/// directory without a manifest, or to a path that is not a directory, is refused as
/// dangling. Any other manifest cargo itself
/// refuses is left to cargo, whose error names it.
fn ensure_cargo_workspace_in_project(project_root: &Path) -> Result<()> {
    // Cargo writes everywhere below `target` (CARGO_BUILD_TARGET_DIR): a link there, at
    // any depth, leading out of the project, dangling or not, would put the build
    // outside (#954).
    check_links_below(
        project_root,
        Path::new("target"),
        true,
        LinkRule::AnyButCargos,
    )
    .context("cargo's target directory")?;
    let Ok(root) = canonical(project_root) else {
        return Ok(());
    };
    match cargo_workspace_root(&root) {
        Ok(ws) if !ws.starts_with(&root) => bail!(
            "cargo would use the workspace at {manifest}, outside the project root {root}; \
             Petard builds and tests only cargo workspaces inside the project. If the project \
             is a member crate of that workspace, open the workspace root {ws} as the Petard \
             project instead. If it should build on its own, add an empty `[workspace]` table \
             to the project's Cargo.toml (and drop any `package.workspace` key) to make it its \
             own workspace root; do not commit that to a crate the workspace lists as a \
             member, as it breaks that workspace",
            manifest = ws.join("Cargo.toml").display(),
            root = root.display(),
            ws = ws.display(),
        ),
        // Cargo writes the workspace's `Cargo.lock` too.
        Ok(ws) => {
            let lock = ws
                .strip_prefix(&root)
                .unwrap_or(Path::new(""))
                .join("Cargo.lock");
            check_beneath(project_root, &lock)
                .with_context(|| format!("`{}` leads outside the project", lock.display()))
        }
        Err(WorkspaceLookupError::Dangling {
            pointer,
            key,
            root: ws,
            not_a_directory,
        }) => bail!(
            "the `{key}` key in {} is dangling: it points to {}, which {}, so cargo cannot \
             load the workspace. Fix the path to name the workspace root, or drop the key and \
             add an empty `[workspace]` table to make the project its own workspace root",
            pointer.display(),
            ws.display(),
            if not_a_directory {
                "is not a directory"
            } else {
                "has no Cargo.toml"
            },
        ),
        _ => Ok(()),
    }
}

/// Why cargo's workspace lookup fails: cargo refuses to load a manifest it reads on the
/// way, and stops with an error rather than looking further up.
#[derive(Debug, PartialEq)]
enum WorkspaceLookupError {
    /// A manifest cargo cannot read or parse, or one it rejects outright.
    Manifest { manifest: PathBuf, message: String },
    /// A `package.workspace` key (`key`, `project.workspace` in the legacy `[project]`
    /// table) in `pointer` names a `root` directory without a manifest, or a `root` path
    /// one of whose components is not a directory (cargo: ENOTDIR).
    Dangling {
        pointer: PathBuf,
        key: &'static str,
        root: PathBuf,
        not_a_directory: bool,
    },
}

impl WorkspaceLookupError {
    fn manifest(manifest: &Path, message: impl std::fmt::Display) -> Self {
        Self::Manifest {
            manifest: manifest.to_path_buf(),
            message: message.to_string(),
        }
    }

    /// The manifest cargo's own error names: the one it failed to load.
    #[cfg(test)]
    fn failed_manifest(&self) -> PathBuf {
        match self {
            Self::Manifest { manifest, .. } => manifest.clone(),
            Self::Dangling { root, .. } => root.join("Cargo.toml"),
        }
    }
}

impl std::fmt::Display for WorkspaceLookupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Manifest { message, .. } => f.write_str(message),
            Self::Dangling {
                pointer,
                key,
                root,
                not_a_directory,
            } => write!(
                f,
                "failed to read `{}`: the `{key}` key in `{}` points to {}",
                root.join("Cargo.toml").display(),
                pointer.display(),
                if *not_a_directory {
                    "a path that is not a directory"
                } else {
                    "a directory without a manifest"
                }
            ),
        }
    }
}

/// The workspace root cargo picks for the package whose manifest is in `package`, as
/// cargo's `Workspace::find_root` does: the first manifest, from the package's own up
/// through its ancestor directories, that either has a `workspace` table that does not
/// exclude the package (the package's own table always makes it a root) or has a
/// `package.workspace` key, whose path is the root, taken as given. The package is its own
/// root when none does.
///
/// Like cargo's `find_root_iter`, the walk stops before a `target/package` directory (where
/// `cargo package` unpacks a crate to verify it on its own) and so never looks above one;
/// it does not model the stop at CARGO_HOME, which is never an ancestor of a project.
///
/// `package` should be canonical: cargo walks up from its physical current directory, so
/// a package reached through a symlinked directory is seen at its target, and `exclude`
/// paths are matched against that. A pointer's root is canonicalised here, where cargo
/// keeps the lexical path; both name the same directory. Err is cargo's error: a manifest
/// on the way, or the one a pointer names, that cargo cannot load (it stops the walk there
/// rather than looking further up), or a pointer to a directory without one.
fn cargo_workspace_root(package: &Path) -> std::result::Result<PathBuf, WorkspaceLookupError> {
    let above = package
        .ancestors()
        .skip(1)
        .take_while(|dir| !dir.ends_with("target/package"));
    for dir in std::iter::once(package).chain(above) {
        // `exists`, as cargo: a directory named `Cargo.toml` is a manifest it fails to read.
        if !dir.join("Cargo.toml").exists() {
            continue;
        }
        match CargoWorkspace::read(dir)? {
            WorkspaceConfig::Root(ws) if dir == package || !ws.excludes(package) => {
                return Ok(dir.to_path_buf());
            }
            WorkspaceConfig::Pointer { key, link } => return pointer_root(dir, key, &link),
            _ => {}
        }
    }
    Ok(package.to_path_buf())
}

/// The root a `package.workspace` pointer in `dir`'s manifest names. Cargo's
/// `read_root_pointer` joins it to the manifest's directory and normalises it lexically, so
/// `..` drops the component before it; cargo then loads that manifest, which must be a
/// workspace root. `key` names the pointer for errors: `package.workspace`, or
/// `project.workspace` in the legacy `[project]` table.
fn pointer_root(
    dir: &Path,
    key: &'static str,
    link: &str,
) -> std::result::Result<PathBuf, WorkspaceLookupError> {
    let ws = normalize_path(&dir.join(link));
    let manifest = ws.join("Cargo.toml");
    // `metadata`, as `exists` (a directory named `Cargo.toml` is a manifest cargo fails to
    // read), but telling a regular file on the path (cargo's ENOTDIR) from a missing one.
    if let Err(err) = std::fs::metadata(&manifest) {
        // Windows says "not found" where Linux says ENOTDIR: a file on the way (#790).
        let not_a_directory =
            err.kind() == std::io::ErrorKind::NotADirectory || ws.ancestors().any(Path::is_file);
        return Err(WorkspaceLookupError::Dangling {
            pointer: dir.join("Cargo.toml"),
            key,
            root: ws,
            not_a_directory,
        });
    }
    match CargoWorkspace::read(&ws)? {
        WorkspaceConfig::Root(_) => Ok(canonical(&ws).unwrap_or(ws)),
        _ => Err(WorkspaceLookupError::manifest(
            &manifest,
            format!(
                "root of a workspace inferred but wasn't a root: {}",
                manifest.display()
            ),
        )),
    }
}

/// Cargo's `paths::normalize_path`: drops `.` components and resolves `..` against the
/// component before it, without touching the filesystem.
fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// What a cargo manifest says about its workspace, cargo's `WorkspaceConfig`.
enum WorkspaceConfig {
    /// A `workspace` table: the manifest is a workspace root.
    Root(CargoWorkspace),
    /// `package.workspace`: the path to the root, relative to the manifest's directory.
    /// `key` is the key as written: `project.workspace` in the legacy `[project]` table.
    Pointer { key: &'static str, link: String },
    /// A package with neither: a member of whatever root the lookup finds above it.
    Member,
}

/// The `workspace` table of the cargo manifest in `dir`, in any TOML form: a `[workspace]`
/// header (spaces allowed), `[workspace.*]` sub-tables, dotted `workspace.*` keys, or an
/// inline table.
struct CargoWorkspace {
    dir: PathBuf,
    members: Vec<String>,
    exclude: Vec<String>,
}

impl CargoWorkspace {
    /// The manifest's `workspace` table, or else its `package.workspace` pointer, or else
    /// that it is a plain package. Err, cargo's own, wherever the manifest is on the lookup
    /// (cargo 1.91 fails to load it and stops there): one that cannot be read (a directory
    /// named `Cargo.toml` too) or is not valid TOML, one with neither a `package` nor a
    /// `workspace` table, one whose `package`, `workspace`, pointer, `package.name`,
    /// `members`, `default-members` or `exclude` has the wrong type, one with both a
    /// `workspace` table and a pointer, and a package that is missing `package.name`, has
    /// an empty one, or has no targets (see `has_no_targets`). Cargo still accepts the old
    /// `[project]` name for `[package]`. Other checks cargo makes when it loads a manifest
    /// (types of other keys, package name characters, a `[lib]` or `[[bin]]` whose source
    /// cannot be found) are not modelled: the lookup goes on past such a manifest.
    fn read(dir: &Path) -> std::result::Result<WorkspaceConfig, WorkspaceLookupError> {
        let path = dir.join("Cargo.toml");
        let invalid = |message: String| {
            WorkspaceLookupError::manifest(
                &path,
                format!(
                    "failed to parse manifest at `{}`: {message}",
                    path.display()
                ),
            )
        };
        let text = std::fs::read_to_string(&path).map_err(|err| {
            WorkspaceLookupError::manifest(
                &path,
                format!("failed to read `{}`: {err}", path.display()),
            )
        })?;
        let manifest = text
            .parse::<toml_edit::DocumentMut>()
            .map_err(|err| invalid(err.to_string().trim_end().to_string()))?;
        let table = |key: &str| match manifest.get(key) {
            None => Ok(None),
            Some(item) => item
                .as_table_like()
                .map(Some)
                .ok_or_else(|| invalid(format!("`{key}` is not a table"))),
        };
        // Cargo reads `[package]` and falls back to `[project]` only without it.
        let package = match (table("package")?, table("project")?) {
            (Some(package), _) => Some(("package", package)),
            (None, project) => project.map(|project| ("project", project)),
        };
        let workspace = table("workspace")?;
        fn string<'a>(key: &str, item: Option<&'a toml_edit::Item>) -> Result<Option<&'a str>> {
            match item {
                None => Ok(None),
                Some(item) => item
                    .as_str()
                    .map(Some)
                    .ok_or_else(|| anyhow!("`{key}` is not a string")),
            }
        }
        let strings = |key: &str| match workspace.and_then(|w| w.get(key)) {
            None => Ok(Vec::new()),
            Some(item) => item
                .as_array()
                .and_then(|list| {
                    list.iter()
                        .map(|v| v.as_str().map(str::to_string))
                        .collect::<Option<Vec<_>>>()
                })
                .ok_or_else(|| invalid(format!("`workspace.{key}` is not a list of strings"))),
        };
        let members = strings("members")?;
        let exclude = strings("exclude")?;
        strings("default-members")?;
        let pointer = match package {
            None => None,
            Some((name, package)) => {
                let field = |key: &str| {
                    string(&format!("{name}.{key}"), package.get(key))
                        .map_err(|err| invalid(err.to_string()))
                };
                match field("name")? {
                    None => return Err(invalid(format!("missing field `{name}.name`"))),
                    Some("") => return Err(invalid("package name cannot be empty".to_string())),
                    Some(_) => {}
                }
                let pointer = field("workspace")?;
                if workspace.is_some() && pointer.is_some() {
                    return Err(invalid(
                        "cannot configure both `package.workspace` and `[workspace]`, only one \
                         can be specified"
                            .to_string(),
                    ));
                }
                if has_no_targets(dir, &manifest, package) {
                    return Err(invalid(
                        "no targets specified in the manifest\neither src/lib.rs, src/main.rs, \
                         a [lib] section, or [[bin]] section must be present"
                            .to_string(),
                    ));
                }
                pointer.map(|link| (name, link))
            }
        };
        match (workspace, pointer) {
            (_, Some((name, link))) => Ok(WorkspaceConfig::Pointer {
                key: if name == "project" {
                    "project.workspace"
                } else {
                    "package.workspace"
                },
                link: link.to_string(),
            }),
            (Some(_), None) => Ok(WorkspaceConfig::Root(Self {
                dir: dir.to_path_buf(),
                members,
                exclude,
            })),
            (None, None) if package.is_some() => Ok(WorkspaceConfig::Member),
            (None, None) => Err(invalid(
                "manifest is missing either a `[package]` or a `[workspace]`".to_string(),
            )),
        }
    }

    /// Cargo's `is_excluded`: a package whose manifest is under an `exclude` path is not a
    /// member, unless it is also under a `members` path. Both are path prefixes relative to
    /// this manifest's directory, taken literally: cargo does not expand a glob member here,
    /// so `crates/*` only lifts the exclusion for a directory literally named `*`. Path
    /// components are compared, so `.` and a trailing slash do not matter, but cargo does
    /// not normalise `..` here: a path with `..` in it never matches (cargo 1.91).
    fn excludes(&self, package_dir: &Path) -> bool {
        let manifest = package_dir.join("Cargo.toml");
        let under = |paths: &[String]| paths.iter().any(|p| manifest.starts_with(self.dir.join(p)));
        under(&self.exclude) && !under(&self.members)
    }
}

/// Whether cargo finds no targets for the package in `dir`, which it refuses. Cargo's
/// autodiscovery: `src/lib.rs`, `src/main.rs`, and in `src/bin`, `examples`, `tests` and
/// `benches` each `.rs` file and each subdirectory with a `main.rs` (dot names skipped),
/// every kind unless its `auto*` key is `false`. A build script is not a target. Any
/// explicit target table (`[lib]`, `[[bin]]`, ...) is taken as a target without a closer
/// look, so this never says "no targets" for a package cargo loads.
fn has_no_targets(
    dir: &Path,
    manifest: &toml_edit::DocumentMut,
    package: &dyn toml_edit::TableLike,
) -> bool {
    if ["lib", "bin", "example", "test", "bench"]
        .iter()
        .any(|key| manifest.contains_key(key))
    {
        return false;
    }
    let auto = |key: &str| package.get(key).and_then(|v| v.as_bool()) != Some(false);
    let discovered = |rel: &str| {
        let Ok(entries) = std::fs::read_dir(dir.join(rel)) else {
            return false;
        };
        entries.filter_map(|entry| entry.ok()).any(|entry| {
            let path = entry.path();
            if entry.file_name().to_string_lossy().starts_with('.') {
                false
            } else if entry.file_type().is_ok_and(|t| t.is_dir()) {
                path.join("main.rs").exists()
            } else {
                path.extension().is_some_and(|ext| ext == "rs")
            }
        })
    };
    let lib = auto("autolib") && dir.join("src/lib.rs").exists();
    let bins = auto("autobins") && (dir.join("src/main.rs").exists() || discovered("src/bin"));
    let others = [
        ("autoexamples", "examples"),
        ("autotests", "tests"),
        ("autobenches", "benches"),
    ]
    .iter()
    .any(|(key, rel)| auto(key) && discovered(rel));
    !(lib || bins || others)
}

/// Cargo / rustc tool commands: the workspace's own CARGO_HOME, artifacts in the project's
/// own `target/` (see `pin_cargo_target_dir`), and no forced colour so the summary parsers
/// see plain text.
fn apply_rust_env(cmd: &mut Command, project_root: &Path) {
    cmd.env("CARGO_HOME", workspace_cargo_home(project_root))
        .env("CARGO_TERM_COLOR", "never");
    pin_cargo_target_dir(cmd, project_root);
}

pub async fn run_binary(
    project_root: &Path,
    profile: ToolchainProfile,
    args: &Value,
) -> Result<Value> {
    let path = args
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("path required"))?;
    let argv: Vec<String> = args
        .get("args")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .take(16)
                .collect()
        })
        .unwrap_or_default();

    let (bin, display) = if path == "/usr/local/bin/hello" {
        (PathBuf::from(path), path.to_string())
    } else {
        let full = resolve_in_project(project_root, path)?;
        if !full.is_file() {
            bail!("binary/script not found: {path}");
        }
        (full, path.to_string())
    };

    let mut cmd = match profile {
        ToolchainProfile::Python3 if path.ends_with(".py") => {
            let mut c = Command::new("python3");
            c.arg(&bin);
            c
        }
        ToolchainProfile::Node22 if path.ends_with(".js") => {
            let mut c = Command::new("node");
            c.arg(&bin);
            c
        }
        _ => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let meta = std::fs::metadata(&bin)?;
                let mut perms = meta.permissions();
                if perms.mode() & 0o111 == 0 {
                    perms.set_mode(perms.mode() | 0o755);
                    let _ = std::fs::set_permissions(&bin, perms);
                }
            }
            Command::new(&bin)
        }
    };
    cmd.current_dir(project_root).args(&argv);
    let limit = timeout_for(TimeoutKind::Run, args)?;
    let (code, stdout, stderr) = run_cmd(cmd, limit).await?;
    Ok(json!({
        "ok": code == 0,
        "toolchain": profile.as_str(),
        "path": display,
        "args": argv,
        "exit_code": code,
        "stdout": stdout,
        "stderr": stderr,
    }))
}

#[derive(Debug, Clone, Copy)]
enum SummaryParser {
    Cargo,
    Unittest,
    Node,
}

impl SummaryParser {
    fn parse(self, output: &str) -> TestSummary {
        let output = exec_test::strip_ansi(output);
        let output = output.as_ref();
        match self {
            Self::Cargo => exec_test::parse_cargo_summary(output),
            Self::Unittest => exec_test::parse_unittest_summary(output),
            Self::Node => exec_test::parse_node_summary(output),
        }
    }
}

/// Structured verify step: `cargo test|fmt|clippy|check` for rust-stable, `unittest` for
/// python3, `node --test` for node22. Argv only; arguments are validated tokens.
pub async fn exec_test(
    project_root: &Path,
    profile: ToolchainProfile,
    args: &Value,
) -> Result<Value> {
    let req = exec_test::parse_request(args)?;
    let limit = timeout_for(TimeoutKind::Test, args)?;
    match profile {
        ToolchainProfile::None | ToolchainProfile::CGnu | ToolchainProfile::GoStable => bail!(
            "exec_test is not available for the {} toolchain; build with exec_build and verify with run_binary",
            profile.as_str()
        ),
        ToolchainProfile::RustStable if project_root.join("Cargo.toml").is_file() => {
            ensure_cargo_workspace_in_project(project_root)?;
            let argv = exec_test::cargo_argv(&req);
            run_test_step(project_root, profile, &req, argv, limit, SummaryParser::Cargo).await
        }
        ToolchainProfile::RustStable => rust_single_file_test(project_root, &req, limit).await,
        ToolchainProfile::Python3 => {
            exec_test::reject_cargo_only(&req, "python3")?;
            let argv = exec_test::python_argv(&req);
            run_test_step(project_root, profile, &req, argv, limit, SummaryParser::Unittest).await
        }
        ToolchainProfile::Node22 => {
            exec_test::reject_cargo_only(&req, "node22")?;
            let argv = exec_test::node_argv(&req);
            run_test_step(project_root, profile, &req, argv, limit, SummaryParser::Node).await
        }
    }
}

fn test_command(project_root: &Path, profile: ToolchainProfile, argv: &[String]) -> Command {
    let mut cmd = Command::new(&argv[0]);
    cmd.current_dir(project_root).args(&argv[1..]);
    if profile == ToolchainProfile::RustStable {
        apply_rust_env(&mut cmd, project_root);
    }
    apply_tool_env(&mut cmd, project_root);
    cmd
}

async fn run_test_step(
    project_root: &Path,
    profile: ToolchainProfile,
    req: &TestRequest,
    argv: Vec<String>,
    limit: Duration,
    parser: SummaryParser,
) -> Result<Value> {
    let t0 = Instant::now();
    let out = run_cmd_full(test_command(project_root, profile, &argv), limit).await?;
    Ok(test_result_json(
        profile,
        req.kind,
        &argv,
        &out,
        t0.elapsed(),
        limit,
        parser,
    ))
}

fn test_result_json(
    profile: ToolchainProfile,
    kind: TestKind,
    argv: &[String],
    out: &CmdOutput,
    elapsed: Duration,
    limit: Duration,
    parser: SummaryParser,
) -> Value {
    let parsed = parser.parse(&format!("{}\n{}", out.stdout, out.stderr));
    let ok = !out.timed_out && out.code == 0;
    let summary = if !parsed.summary.is_empty() {
        parsed.summary.clone()
    } else if out.timed_out {
        format!("timed out after {}s", limit.as_secs())
    } else if ok {
        "passed (exit 0)".to_string()
    } else {
        format!("failed (exit {})", out.code)
    };
    json!({
        "ok": ok,
        "toolchain": profile.as_str(),
        "kind": kind.as_str(),
        "command": argv,
        "exit_code": out.code,
        "timed_out": out.timed_out,
        "duration_ms": elapsed.as_millis() as u64,
        "timeout_secs": limit.as_secs(),
        "passed": parsed.passed,
        "failed": parsed.failed,
        "ignored": parsed.ignored,
        "summary": summary,
        "first_failure": parsed.first_failure,
        "stdout": truncate_output(&out.stdout),
        "stderr": truncate_output(&out.stderr),
    })
}

/// No Cargo.toml: `rustc --test` builds a libtest binary from one file and runs it;
/// `rustfmt --check` and `rustc --emit=metadata` cover fmt and check.
async fn rust_single_file_test(
    project_root: &Path,
    req: &TestRequest,
    limit: Duration,
) -> Result<Value> {
    let profile = ToolchainProfile::RustStable;
    let source = req.source.clone().unwrap_or_else(|| "main.rs".to_string());
    let src = resolve_in_project(project_root, &source)?;
    if !src.is_file() {
        bail!("source not found: {source} (and the project has no Cargo.toml)");
    }
    let out_dir = resolve_in_project(project_root, ".petard/exec-test")?;
    // Petard's own directory, where rustc writes its outputs and temporaries: no link in
    // it may lead out (#954).
    check_links_below(
        project_root,
        Path::new(".petard/exec-test"),
        false,
        LinkRule::Out(&|_| true),
    )?;
    let stem = obj_stem(&source);
    let edition = || ["--edition".to_string(), "2021".to_string()];
    match req.kind {
        TestKind::Clippy => {
            bail!("kind=clippy needs a Cargo.toml; use kind=check for a single file")
        }
        TestKind::Fmt => {
            let mut argv = vec!["rustfmt".to_string()];
            argv.extend(edition());
            argv.extend(["--check".to_string(), source]);
            run_test_step(
                project_root,
                profile,
                req,
                argv,
                limit,
                SummaryParser::Cargo,
            )
            .await
        }
        TestKind::Check => {
            std::fs::create_dir_all(&out_dir).context("create .petard/exec-test")?;
            resolve_in_project(project_root, &format!(".petard/exec-test/{stem}.rmeta"))?;
            let mut argv = vec!["rustc".to_string()];
            argv.extend(edition());
            argv.extend([
                "--emit=metadata".to_string(),
                "-o".to_string(),
                format!(".petard/exec-test/{stem}.rmeta"),
                source,
            ]);
            run_test_step(
                project_root,
                profile,
                req,
                argv,
                limit,
                SummaryParser::Cargo,
            )
            .await
        }
        TestKind::Test => {
            std::fs::create_dir_all(&out_dir).context("create .petard/exec-test")?;
            let t0 = Instant::now();
            let bin_rel = format!(".petard/exec-test/{stem}-tests");
            resolve_in_project(project_root, &bin_rel)?;
            #[cfg(windows)]
            resolve_in_project(project_root, &format!("{bin_rel}.pdb"))?;
            let mut build = vec!["rustc".to_string()];
            build.extend(edition());
            build.extend([
                "--test".to_string(),
                "-g".to_string(),
                "-o".to_string(),
                bin_rel.clone(),
                source,
            ]);
            let built = run_cmd_full(test_command(project_root, profile, &build), limit).await?;
            if built.timed_out || built.code != 0 {
                return Ok(test_result_json(
                    profile,
                    req.kind,
                    &build,
                    &built,
                    t0.elapsed(),
                    limit,
                    SummaryParser::Cargo,
                ));
            }
            let mut run = vec![bin_rel.clone()];
            run.extend(req.filter.iter().cloned());
            run.extend(exec_test::libtest_args(req));
            let mut cmd = Command::new(project_root.join(&bin_rel));
            cmd.current_dir(project_root).args(&run[1..]);
            apply_tool_env(&mut cmd, project_root);
            let remaining = limit
                .saturating_sub(t0.elapsed())
                .max(Duration::from_secs(1));
            let out = run_cmd_full(cmd, remaining).await?;
            let mut v = test_result_json(
                profile,
                req.kind,
                &run,
                &out,
                t0.elapsed(),
                limit,
                SummaryParser::Cargo,
            );
            v["build_command"] = json!(build);
            Ok(v)
        }
    }
}

fn profile_label(profile: ToolchainProfile) -> &'static str {
    match profile {
        ToolchainProfile::None => "None (debugger only)",
        ToolchainProfile::CGnu => "C (gcc)",
        ToolchainProfile::Python3 => "Python 3",
        ToolchainProfile::Node22 => "Node.js",
        ToolchainProfile::RustStable => "Rust",
        ToolchainProfile::GoStable => "Go",
    }
}

/// Every profile with `installed`: whether its compiler/runtime is on `PATH` in this image.
pub fn profiles_json() -> Value {
    ALL_PROFILES
        .iter()
        .map(|p| json!({"id": p.as_str(), "label": profile_label(*p), "installed": p.installed()}))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    fn temp_project() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "petard-build-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Writes `root/rel`. A `Cargo.toml` gets an empty `src/lib.rs` beside it, so a package
    /// manifest has a target and cargo loads it (#713: the lookup stops at a package without
    /// one, as cargo's does).
    fn write_tree_file(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        let dir = path.parent().unwrap();
        fs::create_dir_all(dir).unwrap();
        fs::write(&path, text).unwrap();
        if path.ends_with("Cargo.toml") {
            fs::create_dir_all(dir.join("src")).unwrap();
            fs::write(dir.join("src/lib.rs"), "").unwrap();
        }
    }

    /// #663: a cwd in a nested cargo workspace is not the project's own.
    #[test]
    fn nested_cargo_workspaces_are_told_apart() {
        let root = temp_project();
        let write = |rel: &str, text: &str| write_tree_file(&root, rel, text);
        let mkdir = |rel: &str| fs::create_dir_all(root.join(rel)).unwrap();
        let other = |rel: &str| in_other_cargo_workspace(&root, &root.join(rel));
        write("tools/ws/Cargo.toml", "[workspace]\nmembers = [\"a\"]\n");
        write("tools/ws/a/Cargo.toml", "[package]\nname = \"a\"\n");
        mkdir("tools/ws/a/src");
        write("tools/solo/Cargo.toml", "[package]\nname = \"solo\"\n");
        write(
            "tools/deps/Cargo.toml",
            "[workspace.dependencies]\nx = \"1\"\n",
        );
        mkdir("docs/notes");

        // No root manifest: any nested package is its own workspace.
        assert!(other("tools/ws"));
        assert!(other("tools/ws/a/src"));
        assert!(other("tools/solo"));
        assert!(other("tools/deps"));
        assert!(!other("docs/notes"));
        assert!(!other("."));
        assert!(!in_other_cargo_workspace(&root, &std::env::temp_dir()));

        // A root package without `[workspace]`: still separate.
        write("Cargo.toml", "[package]\nname = \"root\"\n# [workspace]\n");
        assert!(other("tools/solo"));
        // A root workspace takes in a nested package without `[workspace]` of its own, but
        // not one with it.
        write("Cargo.toml", "[package]\nname = \"root\"\n\n[workspace]\n");
        assert!(!other("tools/solo"));
        assert!(!other("docs/notes"));
        assert!(other("tools/ws/a/src"));
        let _ = fs::remove_dir_all(&root);
    }

    /// #672: the root workspace's `exclude` list, and `workspace` tables in every TOML form.
    #[test]
    fn cargo_workspace_exclude_and_table_forms() {
        let root = temp_project();
        let write = |rel: &str, text: &str| write_tree_file(&root, rel, text);
        let other = |rel: &str| in_other_cargo_workspace(&root, &root.join(rel));
        let fuzz = "[package]\nname = \"fuzz\"\n";
        write("fuzz/Cargo.toml", fuzz);
        write(
            "fuzz/fuzz_targets/a/Cargo.toml",
            "[package]\nname = \"a\"\n",
        );
        write("crates/x/Cargo.toml", "[package]\nname = \"x\"\n");
        write("vendor/y/Cargo.toml", "[package]\nname = \"y\"\n");

        // The old cargo-fuzz layout: an excluded `fuzz` is its own workspace.
        write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"fuzz\"]\n",
        );
        assert!(other("fuzz"));
        assert!(other("fuzz/fuzz_targets/a"));
        assert!(!other("crates/x"));
        assert!(!other("vendor/y"));
        // Prefixes match whole path components; `./` and a trailing slash do not matter.
        write(
            "Cargo.toml",
            "[workspace]\nexclude = [\"./vendor/\", \"fu\"]\n",
        );
        assert!(other("vendor/y"));
        assert!(!other("fuzz"));
        // A package under a `members` path stays in, even under an excluded path: cargo
        // matches members by prefix too, so a path dependency nested in a member counts.
        write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"fuzz\"]\nexclude = [\"fuzz\"]\n",
        );
        write("fuzz/sub/Cargo.toml", "[package]\nname = \"sub\"\n");
        assert!(!other("fuzz"));
        assert!(!other("fuzz/sub"));
        assert!(!other("fuzz/fuzz_targets/a"));
        write(
            "crates/a/macros/Cargo.toml",
            "[package]\nname = \"macros\"\n",
        );
        write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/a\"]\nexclude = [\"crates\"]\n",
        );
        assert!(!other("crates/a/macros"));
        assert!(other("crates/x"));
        // Cargo does not expand a glob member here, so it does not lift the exclusion.
        write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"crates\"]\n",
        );
        assert!(other("crates/x"));
        // Dotted keys and an inline table are a `workspace` table too.
        write("Cargo.toml", "workspace.exclude = [\"fuzz\"]\n");
        assert!(other("fuzz"));
        assert!(!other("crates/x"));
        write("Cargo.toml", "workspace = { members = [\"crates/*\"] }\n");
        assert!(!other("fuzz"));
        // A nested workspace that excludes a package does not claim it: the lookup goes on
        // up to the project root's workspace.
        write(
            "fuzz/Cargo.toml",
            "[package]\nname = \"fuzz\"\n[workspace]\nexclude = [\"fuzz_targets\"]\n",
        );
        assert!(!other("fuzz/fuzz_targets/a"));
        // A package's own `workspace` table makes it a root, whatever it excludes.
        write(
            "fuzz/Cargo.toml",
            "[package]\nname = \"fuzz\"\n[workspace]\nexclude = [\".\"]\n",
        );
        assert!(other("fuzz"));
        write("fuzz/Cargo.toml", fuzz);

        // `[ workspace ]` with spaces is a workspace header.
        write(
            "Cargo.toml",
            "[package]\nname = \"root\"\n\n[ workspace ]\n",
        );
        assert!(!other("crates/x"));
        // `[workspace]` inside a multi-line string or a comment is not.
        write(
            "Cargo.toml",
            "[package]\nname = \"root\"\ndescription = \"\"\"\n[workspace]\n\"\"\"\n# [workspace]\n",
        );
        assert!(other("crates/x"));
        write(
            "crates/x/Cargo.toml",
            "[package]\nname = \"x\"\nnote = '''\n[workspace]\n'''\n",
        );
        write("Cargo.toml", "[workspace]\n");
        assert!(!other("crates/x"));
        // #706: cargo refuses a manifest that is not valid TOML and stops there; nothing
        // builds, so the cwd counts as the project's own.
        write("Cargo.toml", "[workspace\n");
        assert!(!other("crates/x"));
        let _ = fs::remove_dir_all(&root);
    }

    /// #684: a `package.workspace` pointer, in the package's own manifest or an intermediate
    /// one, names the workspace root, as in cargo's `find_root`. Each case matches
    /// `cargo metadata`'s `workspace_root` (cargo 1.91).
    #[test]
    fn cargo_workspace_follows_package_workspace_pointers() {
        let base = temp_project();
        let root = base.join("proj");
        let write = |rel: &str, text: &str| write_tree_file(&root, rel, text);
        let other = |rel: &str| in_other_cargo_workspace(&root, &root.join(rel));
        let pkg = |name: &str, ptr: &str| {
            format!("[package]\nname = \"{name}\"\nworkspace = \"{ptr}\"\n")
        };

        // The package's own pointer skips a nested workspace and lands on the project root.
        write("Cargo.toml", "[workspace]\nmembers = [\"inner/b\"]\n");
        write("inner/Cargo.toml", "[workspace]\nmembers = []\n");
        write("inner/b/Cargo.toml", &pkg("b", "../.."));
        fs::create_dir_all(root.join("inner/b/src")).unwrap();
        assert!(!other("inner/b"));
        assert!(!other("inner/b/src"));
        // Normalised lexically: `./`, a trailing slash and `..` after a name.
        write("inner/b/Cargo.toml", &pkg("b", "./../../"));
        assert!(!other("inner/b"));
        write("inner/b/Cargo.toml", &pkg("b", "../../inner/.."));
        assert!(!other("inner/b"));
        // The pointer is taken as given, even to a root whose `exclude` covers the package.
        write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"inner/b\"]\nexclude = [\"inner\"]\n",
        );
        write("inner/b/Cargo.toml", &pkg("b", "../.."));
        assert!(!other("inner/b"));

        // An intermediate package's pointer skips a nested workspace above it.
        write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"x/mid\", \"x/mid/leaf\"]\n",
        );
        write("x/Cargo.toml", "[workspace]\nmembers = []\n");
        write("x/mid/Cargo.toml", &pkg("mid", "../.."));
        write("x/mid/leaf/Cargo.toml", "[package]\nname = \"leaf\"\n");
        assert!(!other("x/mid/leaf"));
        assert!(!other("x/mid"));

        // A pointer to a nested workspace is another workspace, even where the project
        // root's workspace would have claimed the package; also as a dotted key.
        write("Cargo.toml", "[workspace]\n");
        write(
            "ws2/Cargo.toml",
            "[workspace]\nmembers = [\"../mid\", \"../mid/leaf\"]\n",
        );
        write("mid/Cargo.toml", &pkg("mid", "../ws2"));
        write("mid/leaf/Cargo.toml", "[package]\nname = \"leaf\"\n");
        assert!(other("mid/leaf"));
        assert!(other("mid"));
        write(
            "mid/Cargo.toml",
            "package.name = \"mid\"\npackage.workspace = \"../x/../ws2\"\n",
        );
        assert!(other("mid"));
        assert!(other("mid/leaf"));

        // The project root's own pointer is followed too: a nested package without a root
        // of its own shares the project root's workspace, outside the project, so it stays
        // the project's own (its artifacts are pinned into the project).
        fs::write(
            base.join("Cargo.toml"),
            "[workspace]\nmembers = [\"proj\", \"proj/tools/t\"]\n",
        )
        .unwrap();
        write("Cargo.toml", &pkg("root", ".."));
        write("tools/t/Cargo.toml", "[package]\nname = \"t\"\n");
        assert!(!other("tools/t"));
        // So is a package's own pointer out of the project.
        write("Cargo.toml", "[package]\nname = \"root\"\n");
        write("tools/t/Cargo.toml", &pkg("t", "../../.."));
        assert!(!other("tools/t"));
        let _ = fs::remove_dir_all(&base);
    }

    /// #684: `.` in `exclude` / `members` paths does not matter, but cargo matches a path
    /// with `..` in it literally, so it never matches (cargo 1.91 `is_excluded`; checked
    /// against `cargo metadata`).
    #[test]
    fn cargo_workspace_exclude_takes_dot_dot_literally() {
        let root = temp_project();
        let write = |rel: &str, text: &str| write_tree_file(&root, rel, text);
        let other = |rel: &str| in_other_cargo_workspace(&root, &root.join(rel));
        write("fuzz/Cargo.toml", "[package]\nname = \"fuzz\"\n");
        fs::create_dir_all(root.join("fuzz/x")).unwrap();
        fs::create_dir_all(root.join("x")).unwrap();

        // `x/../fuzz` does not exclude `fuzz`: the root claims it (cargo agrees when `fuzz`
        // is a path dependency of the root package).
        write(
            "Cargo.toml",
            "[package]\nname = \"root\"\n[dependencies]\nfuzz = { path = \"fuzz\" }\n\
             [workspace]\nexclude = [\"x/../fuzz\"]\n",
        );
        assert!(!other("fuzz"));
        // A member `fuzz/x/..` does not lift the exclusion of `fuzz`.
        write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"fuzz/x/..\"]\nexclude = [\"fuzz\"]\n",
        );
        assert!(other("fuzz"));
        // `.` components drop out: `fuzz/.` is a member, `./fuzz/./` an exclusion.
        write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"fuzz/.\"]\nexclude = [\"./fuzz/./\"]\n",
        );
        assert!(!other("fuzz"));
        write("Cargo.toml", "[workspace]\nexclude = [\"./fuzz/./\"]\n");
        assert!(other("fuzz"));
        let _ = fs::remove_dir_all(&root);
    }

    /// #790: a verbatim path is shown plain only where the plain path means the same.
    #[cfg(windows)]
    #[test]
    fn verbatim_paths_are_plain_only_where_they_mean_the_same() {
        let plain = |s: &str| plain_verbatim(Path::new(s)).map(|p| p.display().to_string());
        assert_eq!(plain(r"\\?\C:\a\b"), Some(r"C:\a\b".to_string()));
        for kept in [
            r"\\?\UNC\server\share\x",
            r"\\?\C:\a\CON",
            r"\\?\C:\a\nul.txt",
            r"\\?\C:\a\b.",
            r"\\?\C:\a\b ",
            r"\\?\Volume{0}\x",
            r"C:\a",
        ] {
            assert_eq!(plain(kept), None, "{kept}");
        }
        let long = format!(r"\\?\C:\{}", "a".repeat(300));
        assert_eq!(plain(&long), None);
        let dir = temp_project();
        let c = canonical(&dir).unwrap();
        assert!(!c.to_string_lossy().starts_with(r"\\?\"), "{}", c.display());
        assert_eq!(
            canonical_prefix(&dir.join("no/such")),
            c.join("no").join("such")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A fixture tree for the #694 cargo workspace cases.
    struct Tree(PathBuf);

    impl Tree {
        fn new() -> Self {
            Self(canonical(&temp_project()).unwrap())
        }
        fn path(&self, rel: &str) -> PathBuf {
            if rel.is_empty() || rel == "." {
                self.0.clone()
            } else {
                // Native separators, so the paths shown match Petard's and cargo's (#790).
                self.0.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR))
            }
        }
        /// Writes `rel/Cargo.toml`.
        fn manifest(&self, rel: &str, text: &str) {
            let dir = self.path(rel);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("Cargo.toml"), text).unwrap();
        }
        /// A package `rel` that `cargo metadata` loads, with `extra` after `[package]`.
        fn package(&self, rel: &str, name: &str, extra: &str) {
            let dir = self.path(rel);
            fs::create_dir_all(dir.join("src")).unwrap();
            fs::write(dir.join("src/lib.rs"), "").unwrap();
            fs::write(
                dir.join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{extra}"),
            )
            .unwrap();
        }
        #[cfg(unix)]
        fn symlink(&self, rel: &str, target: &str) {
            let link = self.path(rel);
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(target, link).unwrap();
        }
        /// Petard's root for a cargo command in `cwd`: the nearest package from the physical
        /// `cwd` up, as cargo finds it.
        fn root_from(&self, cwd: &str) -> std::result::Result<PathBuf, WorkspaceLookupError> {
            let cwd = canonical(&self.path(cwd)).unwrap();
            let package = cwd
                .ancestors()
                .find(|d| d.join("Cargo.toml").exists())
                .unwrap();
            cargo_workspace_root(package)
        }
        /// What `cargo metadata --no-deps` in `cwd` says: its `workspace_root`, or the
        /// workspace a "believes it's in a workspace" error names (the root cargo found,
        /// whose member list leaves the package out), else its error.
        ///
        /// #706: the cargo that runs these tests is the one compared against; if it cannot
        /// be started the test fails rather than skipping the comparison unseen.
        fn cargo_root_from(&self, cwd: &str) -> std::result::Result<PathBuf, String> {
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| env!("CARGO").into());
            let out = std::process::Command::new(&cargo)
                .args([
                    "metadata",
                    "--format-version",
                    "1",
                    "--no-deps",
                    "--offline",
                ])
                .current_dir(self.path(cwd))
                .env_remove("CARGO_TARGET_DIR")
                // Plain text to compare with, whatever the caller's CARGO_TERM_COLOR.
                .env("CARGO_TERM_COLOR", "never")
                .output()
                .unwrap_or_else(|err| {
                    panic!(
                        "{cwd}: `{} metadata` did not start ({err}); the Petard vs cargo \
                         comparison needs cargo",
                        cargo.to_string_lossy()
                    )
                });
            let resolved = |p: &str| {
                let p = PathBuf::from(p);
                canonical(&p).unwrap_or(p)
            };
            if out.status.success() {
                let meta: Value = serde_json::from_slice(&out.stdout).unwrap();
                return Ok(resolved(meta["workspace_root"].as_str().unwrap()));
            }
            let stderr = String::from_utf8_lossy(&out.stderr).to_string();
            if stderr.contains("believes it's in a workspace when it's not") {
                let manifest = stderr
                    .lines()
                    .find_map(|l| l.trim().strip_prefix("workspace:"))
                    .unwrap()
                    .trim();
                return Ok(resolved(
                    Path::new(manifest)
                        .parent()
                        .and_then(Path::to_str)
                        .unwrap_or(manifest),
                ));
            }
            Err(stderr)
        }
        /// Petard's root for `cwd` matches cargo's; returns it. When both fail, cargo's
        /// error names the manifest Petard's does: absolutely, or in a TOML diagnostic
        /// relative to `cwd` (`Cargo.toml`, `../Cargo.toml`, ...).
        fn root_matches_cargo(
            &self,
            cwd: &str,
        ) -> std::result::Result<PathBuf, WorkspaceLookupError> {
            let ours = self.root_from(cwd);
            let theirs = self.cargo_root_from(cwd);
            match (&ours, &theirs) {
                (Ok(a), Ok(b)) => assert_eq!(a, b, "{cwd}: Petard vs cargo"),
                (Err(a), Err(b)) => {
                    let manifest = a.failed_manifest();
                    let here = canonical(&self.path(cwd)).unwrap();
                    let relative = manifest.parent().and_then(|dir| {
                        let up = here.strip_prefix(dir).ok()?.components().count();
                        Some(format!(
                            " --> {}Cargo.toml:",
                            format!("..{}", std::path::MAIN_SEPARATOR).repeat(up)
                        ))
                    });
                    assert!(
                        b.contains(&format!("`{}`", manifest.display()))
                            || b.contains(&format!(": {}\n", manifest.display()))
                            || relative.is_some_and(|r| b.contains(&r)),
                        "{cwd}: Petard {a} vs cargo {b:?}"
                    );
                }
                _ => panic!("{cwd}: Petard {ours:?} vs cargo {theirs:?}"),
            }
            ours
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// #694: the lookup walks above the project root like cargo's `find_root`. A root found
    /// there keeps a nested package's artifacts in the project (they used to go to that
    /// root's `target/`), and the structured build / test tools refuse it.
    #[tokio::test]
    async fn cargo_workspace_root_above_the_project_root() {
        let t = Tree::new();
        let proj = t.path("proj");
        let other = |rel: &str| in_other_cargo_workspace(&proj, &proj.join(rel));
        t.manifest("", "[workspace]\nmembers = [\"proj/tools/t\"]\n");
        t.package("proj/tools/t", "t", "");
        assert_eq!(t.root_matches_cargo("proj/tools/t"), Ok(t.path("")));
        assert!(!other("tools/t"));

        // Two levels up.
        t.manifest("", "[workspace]\nmembers = [\"x/proj/tools/t\"]\n");
        t.package("x/proj/tools/t", "t", "");
        assert_eq!(t.root_matches_cargo("x/proj/tools/t"), Ok(t.path("")));
        let deep = t.path("x/proj");
        assert!(!in_other_cargo_workspace(&deep, &deep.join("tools/t")));

        // A root above that excludes the project: the package is its own workspace.
        t.manifest("", "[workspace]\nexclude = [\"proj\"]\n");
        assert_eq!(
            t.root_matches_cargo("proj/tools/t"),
            Ok(t.path("proj/tools/t"))
        );
        assert!(other("tools/t"));

        // The project root's own `[workspace]` ends the walk there.
        t.manifest("", "[workspace]\nmembers = [\"proj\", \"proj/tools/t\"]\n");
        t.package("proj", "root", "[workspace]\n");
        assert_eq!(t.root_matches_cargo("proj/tools/t"), Ok(proj.clone()));
        assert_eq!(t.root_matches_cargo("proj"), Ok(proj.clone()));
        assert!(!other("tools/t"));
        ensure_cargo_workspace_in_project(&proj).unwrap();

        // Without it, cargo takes the root above for the project root's package too: the
        // structured tools refuse to build or test in it.
        t.package("proj", "root", "");
        assert_eq!(t.root_matches_cargo("proj"), Ok(t.path("")));
        assert_eq!(t.root_matches_cargo("proj/tools/t"), Ok(t.path("")));
        assert!(!other("tools/t"));
        let refused = |err: anyhow::Error| {
            let msg = err.to_string();
            assert!(
                msg.contains(&t.path("Cargo.toml").display().to_string())
                    && msg.contains("outside the project root")
                    && msg.contains(&format!(
                        "open the workspace root {} as the Petard project",
                        t.path("").display()
                    ))
                    && msg.contains("add an empty `[workspace]` table"),
                "{msg}"
            );
        };
        refused(ensure_cargo_workspace_in_project(&proj).unwrap_err());
        refused(
            exec_test(&proj, ToolchainProfile::RustStable, &json!({}))
                .await
                .unwrap_err(),
        );
        refused(build_rust(&proj, &json!({})).await.unwrap_err());
        // So is the project root's own pointer out of the project.
        t.manifest("", "[workspace]\nexclude = [\"proj\"]\n");
        ensure_cargo_workspace_in_project(&proj).unwrap();
        t.package("proj", "root", "workspace = \"..\"\n");
        refused(ensure_cargo_workspace_in_project(&proj).unwrap_err());
        // A pointer to a workspace inside the project stays allowed.
        t.manifest("proj/ws", "[workspace]\nmembers = [\"..\"]\n");
        t.package("proj", "root", "workspace = \"ws\"\n");
        ensure_cargo_workspace_in_project(&proj).unwrap();
    }

    /// #694: cargo walks up from its physical current directory, so a symlinked package
    /// directory, or a symlinked project root, is seen at its target; `exclude` paths are
    /// matched against that, not against the link.
    #[cfg(unix)]
    #[test]
    fn cargo_workspace_root_through_symlinks() {
        let t = Tree::new();
        let proj = t.path("proj");
        let other = |rel: &str| in_other_cargo_workspace(&proj, &proj.join(rel));
        // A glob member that is a symlink to a directory inside the project: the root is
        // found from the target (cargo then refuses `vendor/m` as not a member, naming it).
        t.manifest("proj", "[workspace]\nmembers = [\"crates/*\"]\n");
        t.package("proj/vendor/m", "m", "");
        t.symlink("proj/crates/m", "../vendor/m");
        assert_eq!(t.root_matches_cargo("proj"), Ok(proj.clone()));
        assert_eq!(t.root_matches_cargo("proj/crates/m"), Ok(proj.clone()));
        assert!(!other("crates/m"));
        // Excluding the target directory excludes the package reached through the link.
        t.manifest(
            "proj",
            "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"vendor\"]\n",
        );
        assert_eq!(
            t.root_matches_cargo("proj/crates/m"),
            Ok(proj.join("vendor/m"))
        );
        assert!(other("crates/m"));
        // Excluding the link's own path does not.
        t.manifest("proj", "[workspace]\nexclude = [\"crates/m\"]\n");
        assert_eq!(t.root_matches_cargo("proj/crates/m"), Ok(proj.clone()));
        assert!(!other("crates/m"));
        // A link to an excluded directory, from outside the excluded path.
        t.manifest("proj", "[workspace]\nexclude = [\"tools\"]\n");
        t.package("proj/tools/t", "t", "");
        t.symlink("proj/t", "tools/t");
        assert_eq!(t.root_matches_cargo("proj/t"), Ok(proj.join("tools/t")));
        assert!(other("t"));

        // A member symlinked to a package outside the project: cargo builds it there as its
        // own workspace; its artifacts are pinned into the project.
        t.manifest("proj", "[workspace]\nmembers = [\"crates/*\"]\n");
        t.package("outside/o", "o", "");
        t.symlink("proj/crates/o", "../../outside/o");
        assert_eq!(
            t.root_matches_cargo("proj/crates/o"),
            Ok(t.path("outside/o"))
        );
        assert!(!other("crates/o"));

        // A `package.workspace` pointer through a symlink names the link's target.
        t.manifest("proj", "[workspace]\n");
        t.manifest("proj/ws2", "[workspace]\nmembers = [\"../mid\"]\n");
        t.symlink("proj/ws2link", "ws2");
        t.package("proj/mid", "mid", "workspace = \"../ws2link\"\n");
        assert_eq!(t.root_matches_cargo("proj/mid"), Ok(proj.join("ws2")));
        assert!(other("mid"));

        // A project root that is a symlink is taken at its target, cwd and all.
        t.manifest("real", "[workspace]\nmembers = [\"tools/t\"]\n");
        t.package("real/tools/t", "t", "");
        t.symlink("link", "real");
        let link = t.path("link");
        assert_eq!(t.root_matches_cargo("link/tools/t"), Ok(t.path("real")));
        assert_eq!(t.root_matches_cargo("link"), Ok(t.path("real")));
        assert!(!in_other_cargo_workspace(&link, &link.join("tools/t")));
        assert!(!in_other_cargo_workspace(&link, &t.path("real/tools/t")));
        ensure_cargo_workspace_in_project(&link).unwrap();
        t.package("real/tools/t", "t", "[workspace]\n");
        assert_eq!(
            t.root_matches_cargo("link/tools/t"),
            Ok(t.path("real/tools/t"))
        );
        assert!(in_other_cargo_workspace(&link, &link.join("tools/t")));
    }

    /// #694: cargo refuses a manifest with both a `workspace` table and `package.workspace`
    /// wherever its lookup reads one; a closer root shields one further up.
    #[test]
    fn cargo_workspace_table_and_pointer_together_is_cargos_error() {
        let t = Tree::new();
        let proj = t.path("proj");
        let other = |rel: &str| in_other_cargo_workspace(&proj, &proj.join(rel));
        let both = |r: std::result::Result<PathBuf, WorkspaceLookupError>, manifest: &str| {
            let err = r.unwrap_err().to_string();
            assert!(
                err.contains(&format!("`{}`", t.path(manifest).display()))
                    && err.contains("cannot configure both `package.workspace` and `[workspace]`"),
                "{err}"
            );
        };
        // The package's own manifest.
        t.manifest("", "[workspace]\nmembers = [\"proj\"]\n");
        t.package("proj", "root", "workspace = \"..\"\n[workspace]\n");
        both(t.root_matches_cargo("proj"), "proj/Cargo.toml");
        // Left to cargo, whose error names the manifest.
        ensure_cargo_workspace_in_project(&proj).unwrap();
        // Dotted keys and an inline table.
        t.manifest(
            "proj",
            "package.name = \"root\"\npackage.version = \"0.1.0\"\n\
             package.workspace = \"..\"\nworkspace = {}\n",
        );
        fs::create_dir_all(proj.join("src")).unwrap();
        fs::write(proj.join("src/lib.rs"), "").unwrap();
        both(t.root_matches_cargo("proj"), "proj/Cargo.toml");

        // An intermediate manifest on the way up, even one that excludes the package.
        t.manifest("proj", "[workspace]\nmembers = [\"mid\", \"mid/leaf\"]\n");
        t.package("proj/mid", "mid", "workspace = \"..\"\n[workspace]\n");
        t.package("proj/mid/leaf", "leaf", "");
        both(t.root_matches_cargo("proj/mid/leaf"), "proj/mid/Cargo.toml");
        assert!(!other("mid/leaf"));
        t.package(
            "proj/mid",
            "mid",
            "workspace = \"..\"\n[workspace]\nexclude = [\"leaf\"]\n",
        );
        both(t.root_matches_cargo("proj/mid/leaf"), "proj/mid/Cargo.toml");
        assert!(!other("mid/leaf"));

        // A closer root ends the lookup before it.
        t.package("proj", "root", "workspace = \"..\"\n[workspace]\n");
        t.manifest("proj/tools", "[workspace]\nmembers = [\"t\"]\n");
        t.package("proj/tools/t", "t", "");
        assert_eq!(t.root_matches_cargo("proj/tools/t"), Ok(proj.join("tools")));
        assert!(other("tools/t"));
    }

    /// #706: a `package.workspace` pointer to a directory without a manifest is refused as
    /// dangling, not as a workspace at a manifest that does not exist; cargo fails to read
    /// that manifest.
    #[tokio::test]
    async fn cargo_workspace_dangling_pointer_is_named() {
        let t = Tree::new();
        let proj = t.path("proj");
        let dangling = |err: anyhow::Error, target: &str| {
            let msg = err.to_string();
            assert!(
                msg.contains(&format!(
                    "the `package.workspace` key in {} is dangling: it points to {},",
                    proj.join("Cargo.toml").display(),
                    t.path(target).display()
                )) && !msg.contains("cargo would use the workspace"),
                "{msg}"
            );
        };
        // Out of the project, to a directory without a manifest.
        t.package("proj", "root", "workspace = \"..\"\n");
        assert_eq!(
            t.root_matches_cargo("proj"),
            Err(WorkspaceLookupError::Dangling {
                pointer: proj.join("Cargo.toml"),
                key: "package.workspace",
                root: t.path(""),
                not_a_directory: false,
            })
        );
        dangling(ensure_cargo_workspace_in_project(&proj).unwrap_err(), "");
        dangling(
            exec_test(&proj, ToolchainProfile::RustStable, &json!({}))
                .await
                .unwrap_err(),
            "",
        );
        dangling(build_rust(&proj, &json!({})).await.unwrap_err(), "");
        // To a directory that does not exist, and to one inside the project.
        t.package("proj", "root", "workspace = \"../nowhere\"\n");
        t.root_matches_cargo("proj").unwrap_err();
        dangling(
            ensure_cargo_workspace_in_project(&proj).unwrap_err(),
            "nowhere",
        );
        fs::create_dir_all(proj.join("ws")).unwrap();
        t.package("proj", "root", "workspace = \"ws\"\n");
        t.root_matches_cargo("proj").unwrap_err();
        dangling(
            ensure_cargo_workspace_in_project(&proj).unwrap_err(),
            "proj/ws",
        );

        // A `Cargo.toml` directory there, or a package that is no workspace root: cargo's
        // own error names it, so it is left to cargo.
        fs::create_dir_all(proj.join("ws/Cargo.toml")).unwrap();
        assert_eq!(
            t.root_matches_cargo("proj").unwrap_err().failed_manifest(),
            proj.join("ws/Cargo.toml")
        );
        ensure_cargo_workspace_in_project(&proj).unwrap();
        t.package("other", "other", "");
        t.package("proj", "root", "workspace = \"../other\"\n");
        assert_eq!(
            t.root_matches_cargo("proj").unwrap_err().failed_manifest(),
            t.path("other/Cargo.toml")
        );
        ensure_cargo_workspace_in_project(&proj).unwrap();

        // A terminal in a nested package whose pointer dangles inside the project: nothing
        // builds there, so it counts as the project's own.
        t.package("proj", "root", "[workspace]\n");
        t.package("proj/tools/t", "t", "workspace = \"../ws2\"\n");
        t.root_matches_cargo("proj/tools/t").unwrap_err();
        assert!(!in_other_cargo_workspace(&proj, &proj.join("tools/t")));
    }

    /// #706: cargo stops its lookup with an error at a manifest it cannot load, rather than
    /// looking further up. The structured tools leave that to cargo (they refuse nothing
    /// cargo would build), and a terminal there counts as the project's own.
    #[tokio::test]
    async fn cargo_workspace_lookup_stops_at_a_manifest_cargo_refuses() {
        let t = Tree::new();
        let proj = t.path("x/proj");
        let other = |rel: &str| in_other_cargo_workspace(&proj, &proj.join(rel));
        // A workspace two levels up that takes in the project.
        t.manifest(
            "",
            "[workspace]\nmembers = [\"x/proj\", \"x/proj/tools/t\"]\n",
        );
        t.package("x/proj", "root", "");
        t.package("x/proj/tools/t", "t", "");
        assert_eq!(t.root_matches_cargo("x/proj"), Ok(t.path("")));
        ensure_cargo_workspace_in_project(&proj).unwrap_err();

        let stops_at = |manifest: &str, case: &str| {
            for cwd in ["x/proj", "x/proj/tools/t"] {
                let err = t.root_matches_cargo(cwd).unwrap_err();
                assert_eq!(err.failed_manifest(), t.path(manifest), "{case}: {cwd}");
            }
            ensure_cargo_workspace_in_project(&proj).unwrap();
            assert!(!other("tools/t"), "{case}");
        };
        for (case, text) in [
            ("invalid TOML", "[workspace\n"),
            ("empty", ""),
            ("neither table", "foo = 1\n"),
            ("package not a table", "package = 1\n"),
            ("workspace not a table", "workspace = 1\n"),
            (
                "pointer not a string",
                "[package]\nname = \"x\"\nversion = \"0.1.0\"\nworkspace = 5\n",
            ),
            ("members not a list", "[workspace]\nmembers = 1\n"),
            ("exclude not strings", "[workspace]\nexclude = [1]\n"),
        ] {
            t.manifest("x", text);
            stops_at("x/Cargo.toml", case);
        }
        // A directory named `Cargo.toml`.
        fs::remove_file(t.path("x/Cargo.toml")).unwrap();
        fs::create_dir_all(t.path("x/Cargo.toml")).unwrap();
        stops_at("x/Cargo.toml", "directory");
        fs::remove_dir(t.path("x/Cargo.toml")).unwrap();
        // An unreadable one (not when running with the capability to read it anyway).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            t.manifest("x", "[workspace]\nmembers = [\"proj\", \"proj/tools/t\"]\n");
            fs::set_permissions(t.path("x/Cargo.toml"), fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read(t.path("x/Cargo.toml")).is_err() {
                stops_at("x/Cargo.toml", "mode 000");
            } else {
                eprintln!("skip: mode 000 Cargo.toml is readable here (running as root?)");
            }
            fs::set_permissions(t.path("x/Cargo.toml"), fs::Permissions::from_mode(0o644)).unwrap();
            fs::remove_file(t.path("x/Cargo.toml")).unwrap();
        }
        // The project's own manifest: left to cargo too.
        t.manifest("x/proj", "[package\n");
        t.root_matches_cargo("x/proj").unwrap_err();
        ensure_cargo_workspace_in_project(&proj).unwrap();

        // A broken manifest above a root the lookup already found is never read.
        t.package("x/proj", "root", "[workspace]\nmembers = [\"tools/t\"]\n");
        t.manifest("x", "[workspace\n");
        assert_eq!(t.root_matches_cargo("x/proj"), Ok(proj.clone()));
        assert_eq!(t.root_matches_cargo("x/proj/tools/t"), Ok(proj.clone()));
        ensure_cargo_workspace_in_project(&proj).unwrap();
        assert!(!other("tools/t"));

        // Between a nested package and a nested workspace in the project: the lookup used
        // to skip it and find that workspace, leaving the terminal unpinned.
        t.package("x/proj", "root", "[workspace]\n");
        t.manifest("x/proj/a", "[workspace]\nmembers = [\"b/t\"]\n");
        t.manifest("x/proj/a/b", "[workspace\n");
        t.package("x/proj/a/b/t", "bt", "");
        let err = t.root_matches_cargo("x/proj/a/b/t").unwrap_err();
        assert_eq!(err.failed_manifest(), t.path("x/proj/a/b/Cargo.toml"));
        assert!(!other("a/b/t"));
        t.package("x/proj/a/b", "b", "");
        assert!(other("a/b/t"));

        // The old `[project]` name for `[package]` is still read, pointer and all.
        t.manifest(
            "x/proj/a/b",
            "[project]\nname = \"b\"\nversion = \"0.1.0\"\nworkspace = \"../..\"\n",
        );
        assert_eq!(t.root_matches_cargo("x/proj/a/b/t"), Ok(proj.clone()));
        assert!(!other("a/b/t"));
    }

    /// #706: cargo's lookup stops before a `target/package` directory, where `cargo package`
    /// verifies a crate on its own: a project opened there is its own root, not a member of
    /// the source workspace above it.
    #[tokio::test]
    async fn cargo_workspace_lookup_stops_at_target_package() {
        let t = Tree::new();
        t.manifest("", "[workspace]\n");
        let proj = t.path("target/package/foo-0.1.0");
        t.package("target/package/foo-0.1.0", "foo", "");
        assert_eq!(
            t.root_matches_cargo("target/package/foo-0.1.0"),
            Ok(proj.clone())
        );
        ensure_cargo_workspace_in_project(&proj).unwrap();
        // A nested package there is its own workspace too, with its own target dir.
        t.package("target/package/foo-0.1.0/sub/s", "s", "");
        assert_eq!(
            t.root_matches_cargo("target/package/foo-0.1.0/sub/s"),
            Ok(proj.join("sub/s"))
        );
        assert!(in_other_cargo_workspace(&proj, &proj.join("sub/s")));
        // A package at `target/package` itself still looks above it; one below it does not.
        t.package("x/target/package", "pk", "");
        assert_eq!(t.root_matches_cargo("x/target/package"), Ok(t.path("")));
        t.package("x/target/package/sub", "sub", "");
        assert_eq!(
            t.root_matches_cargo("x/target/package/sub"),
            Ok(t.path("x/target/package/sub"))
        );
        // Whole path components only.
        t.package("a/target/packagex/foo", "foo2", "");
        assert_eq!(
            t.root_matches_cargo("a/target/packagex/foo"),
            Ok(t.path(""))
        );
        t.package("a/xtarget/package/foo", "foo3", "");
        assert_eq!(
            t.root_matches_cargo("a/xtarget/package/foo"),
            Ok(t.path(""))
        );
    }

    /// #713: a pointer to a path that is not a directory is refused as that: cargo fails to
    /// read the manifest with ENOTDIR.
    #[tokio::test]
    async fn cargo_workspace_dangling_pointer_to_a_file_is_not_a_directory() {
        let t = Tree::new();
        let proj = t.path("proj");
        let refused = |err: anyhow::Error, key: &str, target: &str, why: &str| {
            let msg = err.to_string();
            assert!(
                msg.contains(&format!(
                    "the `{key}` key in {} is dangling: it points to {}, which {why}, so cargo \
                     cannot load the workspace",
                    proj.join("Cargo.toml").display(),
                    t.path(target).display()
                )),
                "{msg}"
            );
        };
        fs::write(t.path("file"), "").unwrap();
        t.package("proj", "root", "workspace = \"../file\"\n");
        let err = t.root_matches_cargo("proj").unwrap_err();
        assert_eq!(
            err,
            WorkspaceLookupError::Dangling {
                pointer: proj.join("Cargo.toml"),
                key: "package.workspace",
                root: t.path("file"),
                not_a_directory: true,
            }
        );
        assert!(
            err.to_string()
                .ends_with("points to a path that is not a directory"),
            "{err}"
        );
        refused(
            ensure_cargo_workspace_in_project(&proj).unwrap_err(),
            "package.workspace",
            "file",
            "is not a directory",
        );
        refused(
            build_rust(&proj, &json!({})).await.unwrap_err(),
            "package.workspace",
            "file",
            "is not a directory",
        );
        // A file further up the path is one too.
        t.package("proj", "root", "workspace = \"../file/sub\"\n");
        t.root_matches_cargo("proj").unwrap_err();
        refused(
            ensure_cargo_workspace_in_project(&proj).unwrap_err(),
            "package.workspace",
            "file/sub",
            "is not a directory",
        );
    }

    /// #713: a pointer in the legacy `[project]` table is named as `project.workspace`, to
    /// a file and to a directory without a manifest, and when it is not a string.
    #[tokio::test]
    async fn cargo_workspace_pointer_in_project_table_names_its_key() {
        let t = Tree::new();
        let proj = t.path("proj");
        let refused = |err: anyhow::Error, target: &str, why: &str| {
            let msg = err.to_string();
            assert!(
                msg.contains(&format!(
                    "the `project.workspace` key in {} is dangling: it points to {}, which \
                     {why}, so cargo cannot load the workspace",
                    proj.join("Cargo.toml").display(),
                    t.path(target).display()
                )),
                "{msg}"
            );
        };
        fs::write(t.path("file"), "").unwrap();
        t.package("proj", "root", "");
        let project = |link: &str| {
            t.manifest(
                "proj",
                &format!("[project]\nname = \"root\"\nversion = \"0.1.0\"\nworkspace = {link}\n"),
            )
        };
        project("\"..\"");
        t.root_matches_cargo("proj").unwrap_err();
        refused(
            ensure_cargo_workspace_in_project(&proj).unwrap_err(),
            "",
            "has no Cargo.toml",
        );
        project("\"../file\"");
        t.root_matches_cargo("proj").unwrap_err();
        refused(
            ensure_cargo_workspace_in_project(&proj).unwrap_err(),
            "file",
            "is not a directory",
        );
        // So is a pointer of the wrong type (left to cargo).
        project("5");
        let err = t.root_matches_cargo("proj").unwrap_err().to_string();
        assert!(err.contains("`project.workspace` is not a string"), "{err}");
        ensure_cargo_workspace_in_project(&proj).unwrap();
        // With both tables cargo reads `[package]`: `[project]`'s pointer is ignored.
        t.manifest(
            "proj",
            "[package]\nname = \"root\"\nversion = \"0.1.0\"\n\
             [project]\nname = \"p\"\nversion = \"0.1.0\"\nworkspace = \"..\"\n",
        );
        assert_eq!(t.root_matches_cargo("proj"), Ok(proj.clone()));
        ensure_cargo_workspace_in_project(&proj).unwrap();
    }

    /// #713: cargo also refuses a manifest on its lookup whose `workspace.default-members`
    /// is not a list of strings, or whose package has no `name`, an empty one, or no
    /// targets; it stops there. Petard used to walk on past it to a root above and refuse
    /// the project as a member of that workspace; it now leaves the error to cargo.
    #[tokio::test]
    async fn cargo_workspace_lookup_stops_at_a_package_cargo_refuses() {
        let package = "[package]\nname = \"x\"\nversion = \"0.1.0\"\n";
        let lib = &[("src/lib.rs", false)][..];
        /// Case, `x/Cargo.toml`, paths under `x` (directories if true), whether cargo loads it.
        type Case<'a> = (&'a str, String, &'a [(&'a str, bool)], bool);
        let cases: &[Case] = &[
            (
                "default-members not a list",
                "[workspace]\ndefault-members = 1\n".into(),
                &[],
                false,
            ),
            (
                "default-members not strings",
                "[workspace]\ndefault-members = [1]\n".into(),
                &[],
                false,
            ),
            ("no name", "[package]\nversion = \"0.1.0\"\n".into(), lib, false),
            ("name not a string", "[package]\nname = 1\n".into(), lib, false),
            ("empty name", "[package]\nname = \"\"\n".into(), lib, false),
            (
                "no name in [project]",
                "[project]\nversion = \"0.1.0\"\n".into(),
                lib,
                false,
            ),
            ("no targets", package.into(), &[], false),
            ("empty src/bin and tests", package.into(), &[("src/bin", true), ("tests", true)], false),
            ("a build script only", format!("{package}build = \"build.rs\"\n"), &[("build.rs", false)], false),
            (
                "no targets, with a workspace table",
                format!("{package}[workspace]\nmembers = [\"proj\", \"proj/tools/t\"]\n"),
                &[],
                false,
            ),
            ("autobins = false", format!("{package}autobins = false\n"), &[("src/main.rs", false)], false),
            ("autolib = false", format!("{package}autolib = false\n"), lib, false),
            (
                "not a .rs file, a directory without main.rs, a dot file",
                package.into(),
                &[("examples/e.txt", false), ("tests/t", true), ("src/bin/.b.rs", false)],
                false,
            ),
            // Targets cargo finds: the lookup walks on past the package.
            ("src/lib.rs", package.into(), lib, true),
            ("src/main.rs", package.into(), &[("src/main.rs", false)], true),
            ("src/lib.rs a directory", package.into(), &[("src/lib.rs", true)], true),
            ("an example", package.into(), &[("examples/e.rs", false)], true),
            ("a test directory", package.into(), &[("tests/t/main.rs", false)], true),
            ("a bin", package.into(), &[("src/bin/b.rs", false)], true),
            ("a bench", package.into(), &[("benches/b.rs", false)], true),
            ("an explicit [lib]", format!("{package}[lib]\npath = \"nope.rs\"\n"), &[], true),
            (
                "an explicit [[bin]]",
                format!("{package}[[bin]]\nname = \"b\"\npath = \"b.rs\"\n"),
                &[],
                true,
            ),
            (
                "default-members strings",
                "[workspace]\nmembers = [\"proj\", \"proj/tools/t\"]\ndefault-members = [\"proj\"]\n"
                    .into(),
                &[],
                true,
            ),
        ];
        for (case, text, paths, loads) in cases {
            let t = Tree::new();
            let proj = t.path("x/proj");
            // A workspace above that takes in the project, unless `x` is the root.
            t.manifest(
                "",
                "[workspace]\nmembers = [\"x/proj\", \"x/proj/tools/t\"]\n",
            );
            t.package("x/proj", "root", "");
            t.package("x/proj/tools/t", "t", "");
            t.manifest("x", text);
            for (rel, dir) in *paths {
                let path = t.path("x").join(rel);
                if *dir {
                    fs::create_dir_all(path).unwrap();
                } else {
                    fs::create_dir_all(path.parent().unwrap()).unwrap();
                    fs::write(path, "").unwrap();
                }
            }
            let root_is_x = text.contains("[workspace]");
            for cwd in ["x/proj", "x/proj/tools/t"] {
                let found = t.root_matches_cargo(cwd);
                if *loads {
                    let root = if root_is_x { t.path("x") } else { t.path("") };
                    assert_eq!(found, Ok(root), "{case}: {cwd}");
                } else {
                    let err = found.unwrap_err();
                    assert_eq!(
                        err.failed_manifest(),
                        t.path("x/Cargo.toml"),
                        "{case}: {cwd}"
                    );
                }
            }
            if *loads {
                // A root above the project: the structured tools refuse it, as before.
                let err = ensure_cargo_workspace_in_project(&proj).unwrap_err();
                assert!(
                    err.to_string().contains("outside the project root"),
                    "{case}: {err}"
                );
            } else {
                ensure_cargo_workspace_in_project(&proj)
                    .unwrap_or_else(|err| panic!("{case}: {err}"));
                assert!(
                    !in_other_cargo_workspace(&proj, &proj.join("tools/t")),
                    "{case}"
                );
            }
        }

        // The project's own package without targets: left to cargo too, and a normal
        // project root is still its own.
        let t = Tree::new();
        let proj = t.path("proj");
        t.manifest("", "[workspace]\nmembers = [\"proj\"]\n");
        t.manifest("proj", package);
        let err = t.root_matches_cargo("proj").unwrap_err();
        assert_eq!(err.failed_manifest(), proj.join("Cargo.toml"));
        ensure_cargo_workspace_in_project(&proj).unwrap();
        t.package("proj", "root", "[workspace]\n");
        assert_eq!(t.root_matches_cargo("proj"), Ok(proj.clone()));
        ensure_cargo_workspace_in_project(&proj).unwrap();
        // A plain package with no workspace anywhere is its own root.
        t.manifest("", "[workspace]\nexclude = [\"proj\"]\n");
        t.package("proj", "root", "");
        assert_eq!(t.root_matches_cargo("proj"), Ok(proj.clone()));
        ensure_cargo_workspace_in_project(&proj).unwrap();
    }

    #[tokio::test]
    async fn c_gnu_cache_hit_when_sources_unchanged() {
        if std::process::Command::new("gcc")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skip: gcc not available");
            return;
        }
        let root = temp_project();
        fs::write(root.join("a.c"), "int a(void){return 1;}\n").unwrap();
        fs::write(
            root.join("b.c"),
            "int a(void); int main(void){return a();}\n",
        )
        .unwrap();
        let args = json!({
            "sources": ["a.c", "b.c"],
            "output": "ab"
        });
        let first = build_c(&root, &args).await.unwrap();
        assert_eq!(first.get("ok"), Some(&json!(true)), "{first}");
        assert_ne!(first.get("cache"), Some(&json!("hit")), "{first}");
        let first_ms = first.get("build_ms").and_then(|v| v.as_u64()).unwrap_or(0);

        let second = build_c(&root, &args).await.unwrap();
        assert_eq!(second.get("ok"), Some(&json!(true)), "{second}");
        assert_eq!(second.get("cache"), Some(&json!("hit")), "{second}");
        let second_ms = second.get("build_ms").and_then(|v| v.as_u64()).unwrap_or(0);
        assert!(
            second_ms <= first_ms || second_ms < 50,
            "hit should be cheap: first={first_ms} second={second_ms}"
        );

        fs::write(root.join("a.c"), "int a(void){return 2;}\n").unwrap();
        let third = build_c(&root, &args).await.unwrap();
        assert_eq!(third.get("ok"), Some(&json!(true)), "{third}");
        assert_ne!(third.get("cache"), Some(&json!("hit")), "{third}");
        let rebuilt = third
            .get("objects_rebuilt")
            .and_then(|v| v.as_u64())
            .unwrap_or(99);
        assert_eq!(rebuilt, 1, "only changed TU should rebuild: {third}");

        let _ = fs::remove_dir_all(&root);
        let _ = Duration::from_millis(0);
    }

    #[test]
    fn truncation_keeps_head_and_tail_on_char_boundaries() {
        let short = "a".repeat(MAX_OUTPUT_BYTES);
        assert_eq!(truncate_output(&short), short);

        // Multi-byte characters straddle both cut points.
        let body = "\u{e9}\u{4e2d}".repeat(30_000);
        let s = format!("HEAD{body}test result: ok. 3 passed; 0 failed; 0 ignored");
        let t = truncate_output(&s);
        assert!(t.starts_with("HEAD"));
        assert!(t.ends_with("test result: ok. 3 passed; 0 failed; 0 ignored"));
        assert!(t.contains("\n...(truncated "));
        let (head, rest) = t.split_once("\n...(truncated ").unwrap();
        let (count, tail) = rest.split_once(" bytes)...\n").unwrap();
        assert!(head.len() <= OUTPUT_HEAD_BYTES && head.len() > OUTPUT_HEAD_BYTES - 4);
        assert!(tail.len() <= OUTPUT_TAIL_BYTES && tail.len() > OUTPUT_TAIL_BYTES - 4);
        assert_eq!(
            head.len() + count.parse::<usize>().unwrap() + tail.len(),
            s.len()
        );
    }

    #[test]
    fn timeouts_default_from_env_and_clamp() {
        use TimeoutKind::*;
        assert_eq!(resolve_timeout_secs(Build, None, None), 600);
        assert_eq!(resolve_timeout_secs(Test, None, None), 900);
        assert_eq!(resolve_timeout_secs(Run, None, None), 30);
        assert_eq!(resolve_timeout_secs(Build, Some("1200"), None), 1200);
        assert_eq!(resolve_timeout_secs(Build, Some("99999"), None), 3600);
        assert_eq!(resolve_timeout_secs(Test, Some("junk"), None), 900);
        assert_eq!(resolve_timeout_secs(Test, Some("0"), None), 900);
        assert_eq!(resolve_timeout_secs(Run, Some("5000"), None), 600);
        assert_eq!(resolve_timeout_secs(Test, Some("100"), Some(1200)), 1200);
        assert_eq!(resolve_timeout_secs(Test, None, Some(10)), 10);
        assert_eq!(resolve_timeout_secs(Test, None, Some(7200)), 3600);
        assert_eq!(resolve_timeout_secs(Run, None, Some(0)), 30);
        assert!(timeout_for(Test, &json!({ "timeout_secs": "fast" })).is_err());
        assert!(timeout_for(Test, &json!({ "timeout_secs": -5 })).is_err());
        assert!(timeout_for(Test, &json!({ "timeout_secs": 0 })).is_err());
        assert_eq!(
            timeout_for(Test, &json!({ "timeout_secs": 7200 })).unwrap(),
            Duration::from_secs(3600)
        );
    }

    #[test]
    fn tmpdir_moves_to_the_workspace_volume_only_inside_the_sandbox() {
        assert_eq!(
            tool_tmpdir(Path::new("/workspace/projects/demo")),
            Some(Path::new("/workspace").join(".petard").join("tmp"))
        );
        assert_eq!(tool_tmpdir(Path::new("/home/me/demo")), None);
        // A literal path, not std::env::temp_dir(): under the sandbox image the test
        // process's own TMPDIR is /workspace/.petard/tmp.
        assert_eq!(tool_tmpdir(Path::new("/tmp/petard-test")), None);
    }

    #[test]
    fn rust_tool_commands_drop_inherited_target_dir_and_forced_colour() {
        let argv = ["cargo".to_string(), "test".to_string()];
        let root = Path::new("/home/me/projects/demo");
        let env_of = |profile| {
            let cmd = test_command(root, profile, &argv);
            cmd.as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect::<std::collections::HashMap<_, _>>()
        };
        let rust = env_of(ToolchainProfile::RustStable);
        // Some(None) = explicitly removed from the inherited environment.
        assert_eq!(rust.get("CARGO_TARGET_DIR"), Some(&None));
        // Set, not removed, so it also outranks a project's `build.target-dir`.
        assert_eq!(
            rust.get("CARGO_BUILD_TARGET_DIR"),
            Some(&Some(root.join("target").display().to_string()))
        );
        assert_eq!(
            rust.get("CARGO_TERM_COLOR"),
            Some(&Some("never".to_string()))
        );
        assert_eq!(
            rust.get("CARGO_HOME"),
            Some(&Some(
                Path::new("/home/me").join(".cargo").display().to_string()
            ))
        );
        assert!(env_of(ToolchainProfile::Python3).is_empty());
    }

    #[tokio::test]
    async fn project_build_target_dir_config_cannot_move_artifacts_out_of_the_project() {
        if !has_tool("cargo", "--version") {
            eprintln!("skip: cargo not available");
            return;
        }
        // projects/<id> layout so CARGO_HOME lands inside the temp tree.
        let ws = temp_project();
        let root = ws.join("projects").join("demo");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join(".cargo")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .unwrap();
        fs::write(root.join("src").join("lib.rs"), "").unwrap();
        // A relative and an absolute (TOML literal string) value, both outside the project.
        let outside = ws.join("elsewhere");
        for config in [
            "[build]\ntarget-dir = \"../../elsewhere\"\n".to_string(),
            format!("[build]\ntarget-dir = '{}'\n", outside.display()),
        ] {
            fs::write(root.join(".cargo").join("config.toml"), config).unwrap();
            let argv =
                ["cargo", "metadata", "--format-version", "1", "--no-deps"].map(str::to_string);
            let cmd = test_command(&root, ToolchainProfile::RustStable, &argv);
            let out = run_cmd_full(cmd, Duration::from_secs(120)).await.unwrap();
            assert_eq!(out.code, 0, "{}", out.stderr);
            let meta: Value = serde_json::from_str(&out.stdout).unwrap();
            assert_eq!(
                meta["target_directory"].as_str().map(PathBuf::from),
                Some(root.join("target")),
                "{}",
                out.stdout
            );
        }
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn coloured_cargo_output_still_names_the_first_failure() {
        let out = "test it::two ... \x1b[31mFAILED\x1b[0m\n\
                   test result: \x1b[31mFAILED\x1b[0m. 2 passed; 1 failed; 0 ignored\n";
        let s = SummaryParser::Cargo.parse(out);
        assert_eq!((s.passed, s.failed), (Some(2), Some(1)));
        assert_eq!(s.first_failure.as_deref(), Some("it::two"));
    }

    #[test]
    fn cargo_build_takes_the_optional_selection_flags() {
        assert_eq!(cargo_build_argv(&json!({})).unwrap(), ["cargo", "build"]);
        assert_eq!(
            cargo_build_argv(&json!({
                "package": "bitkitcore", "lib": true, "locked": true,
                "release": true, "features": ["uniffi"]
            }))
            .unwrap()
            .join(" "),
            "cargo build --locked -p bitkitcore --lib --features uniffi --release"
        );
        assert!(cargo_build_argv(&json!({ "package": "--config=x" })).is_err());
        assert!(cargo_build_argv(&json!({ "release": "yes" })).is_err());
    }

    #[tokio::test]
    async fn exec_test_rejects_unsupported_toolchains_and_bad_args() {
        let root = temp_project();
        let e = exec_test(&root, ToolchainProfile::CGnu, &json!({}))
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("run_binary"), "{e}");
        assert!(exec_test(&root, ToolchainProfile::None, &json!({}))
            .await
            .is_err());
        let e = exec_test(
            &root,
            ToolchainProfile::RustStable,
            &json!({ "filter": "; rm -rf /" }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(e.contains("filter"), "{e}");
        let e = exec_test(
            &root,
            ToolchainProfile::Python3,
            &json!({ "kind": "clippy" }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(e.contains("kind=test only"), "{e}");
        let _ = fs::remove_dir_all(&root);
    }

    fn has_tool(program: &str, arg: &str) -> bool {
        std::process::Command::new(program)
            .arg(arg)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    #[tokio::test]
    async fn exec_test_runs_cargo_fmt_test_and_clippy_on_a_temp_crate() {
        if !has_tool("cargo", "--version") {
            eprintln!("skip: cargo not available");
            return;
        }
        // projects/<id> layout so CARGO_HOME lands inside the temp tree.
        let ws = temp_project();
        let root = ws.join("projects").join("demo");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .unwrap();
        fs::write(
            root.join("src").join("lib.rs"),
            "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\n#[cfg(test)]\nmod tests {\n    \
             #[test]\n    fn adds() {\n        assert_eq!(super::add(2, 2), 4);\n    }\n\n    \
             #[test]\n    fn slow() {}\n}\n",
        )
        .unwrap();
        let rust = ToolchainProfile::RustStable;

        let t = exec_test(
            &root,
            rust,
            &json!({ "lib": true, "skip": ["tests::slow"] }),
        )
        .await
        .unwrap();
        assert_eq!(t["ok"], json!(true), "{t}");
        assert_eq!(
            (t["passed"].as_u64(), t["failed"].as_u64()),
            (Some(1), Some(0)),
            "{t}"
        );
        assert_eq!(t["kind"], "test");
        assert_eq!(
            t["command"],
            json!(["cargo", "test", "--lib", "--", "--skip", "tests::slow"])
        );

        if has_tool("rustfmt", "--version") {
            let f = exec_test(&root, rust, &json!({ "kind": "fmt" }))
                .await
                .unwrap();
            assert_eq!(f["ok"], json!(true), "{f}");
            fs::write(
                root.join("src").join("lib.rs"),
                "pub fn add(a:i32,b:i32)->i32{a+b}\n",
            )
            .unwrap();
            let f = exec_test(&root, rust, &json!({ "kind": "fmt" }))
                .await
                .unwrap();
            assert_eq!(f["ok"], json!(false), "{f}");
            assert!(
                f["first_failure"]
                    .as_str()
                    .unwrap_or("")
                    .starts_with("Diff in"),
                "{f}"
            );
        }

        if has_tool("cargo-clippy", "--version") {
            fs::write(
                root.join("src").join("lib.rs"),
                "pub fn add(a: i32, b: i32) -> i32 {\n    let x = a + b;\n    return x;\n}\n",
            )
            .unwrap();
            let c = exec_test(&root, rust, &json!({ "kind": "clippy" }))
                .await
                .unwrap();
            assert_eq!(
                c["ok"],
                json!(false),
                "clippy -D warnings flags needless_return: {c}"
            );
            assert!(
                c["first_failure"]
                    .as_str()
                    .unwrap_or("")
                    .starts_with("error"),
                "{c}"
            );
        }
        let _ = fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn exec_test_runs_a_single_rust_file_through_rustc_test() {
        if !has_tool("rustc", "--version") {
            eprintln!("skip: rustc not available");
            return;
        }
        let root = temp_project();
        fs::write(
            root.join("main.rs"),
            "fn main() {}\n#[test]\nfn ok() {}\n#[test]\nfn bad() { panic!(\"no\"); }\n",
        )
        .unwrap();
        let v = exec_test(&root, ToolchainProfile::RustStable, &json!({}))
            .await
            .unwrap();
        assert_eq!(v["ok"], json!(false), "{v}");
        assert_eq!(
            (v["passed"].as_u64(), v["failed"].as_u64()),
            (Some(1), Some(1)),
            "{v}"
        );
        assert_eq!(v["first_failure"], "bad");
        let v = exec_test(
            &root,
            ToolchainProfile::RustStable,
            &json!({ "skip": ["bad"] }),
        )
        .await
        .unwrap();
        assert_eq!(v["ok"], json!(true), "{v}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn go_stable_profile_parses_and_reports_installation() {
        for alias in ["go", "go-stable", "golang", " Go "] {
            assert_eq!(
                ToolchainProfile::parse(alias).unwrap(),
                ToolchainProfile::GoStable
            );
        }
        assert_eq!(ToolchainProfile::GoStable.as_str(), "go-stable");
        let profiles = profiles_json();
        let go = profiles
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "go-stable")
            .expect("go-stable listed");
        assert_eq!(go["label"], "Go");
        assert_eq!(go["installed"], json!(has_tool("go", "version")), "{go}");

        let dir = temp_project();
        let empty = std::ffi::OsString::from(dir.as_os_str());
        assert!(!program_on_path("go", Some(&empty)));
        assert!(!program_on_path("go", None));
        // Windows: `go.exe` is `go` (#790).
        #[cfg(windows)]
        {
            fs::write(dir.join("go.exe"), "").unwrap();
            assert!(program_on_path("go", Some(&empty)));
            fs::remove_file(dir.join("go.exe")).unwrap();
            assert!(!program_on_path("go", Some(&empty)));
        }
        fs::write(dir.join("go"), "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert!(!program_on_path("go", Some(&empty)), "not executable");
            fs::set_permissions(dir.join("go"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(program_on_path("go", Some(&empty)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn go_build_is_debug_friendly_and_takes_only_project_packages() {
        assert_eq!(
            go_build_argv("bin/app", "."),
            ["go", "build", "-gcflags=all=-N -l", "-o", "bin/app", "."]
        );
        let root = temp_project();
        let pkg = |v: Value| go_package_arg(&root, &json!({ "package": v }));
        assert_eq!(go_package_arg(&root, &json!({})).unwrap(), ".");
        assert_eq!(pkg(json!("./cmd/server")).unwrap(), "./cmd/server");
        assert_eq!(pkg(json!("./...")).unwrap(), "./...");
        assert_eq!(pkg(json!("./internal/...")).unwrap(), "./internal/...");
        for bad in ["../x", "./../x", "github.com/x/y", "-toolexec=sh", "/abs"] {
            assert!(pkg(json!(bad)).is_err(), "{bad}");
        }
        assert!(pkg(json!(1)).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    /// #562: a symlink inside the project that leads outside it is not built from.
    #[cfg(unix)]
    #[test]
    fn go_package_symlinked_outside_the_project_is_refused() {
        use std::os::unix::fs::symlink;
        let base = temp_project();
        let root = base.join("project");
        let outside = base.join("outside");
        fs::create_dir_all(root.join("pkg/inner")).unwrap();
        fs::create_dir_all(root.join("filepkg")).unwrap();
        fs::create_dir_all(root.join("deep/a")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("evil.go"), "package main\n").unwrap();
        fs::write(root.join("pkg/main.go"), "package main\n").unwrap();
        symlink(&outside, root.join("linkpkg")).unwrap();
        symlink(outside.join("evil.go"), root.join("filepkg/evil.go")).unwrap();
        symlink(&outside, root.join("deep/a/sub")).unwrap();
        // A symlink that stays inside the project is fine.
        symlink(root.join("pkg"), root.join("alias")).unwrap();
        let pkg = |p: &str| go_package_arg(&root, &json!({ "package": p }));

        for bad in ["./linkpkg", "./linkpkg/...", "./filepkg", "./..."] {
            assert!(
                pkg(bad).is_err(),
                "{bad} builds code from outside the project"
            );
        }
        let e = pkg("./filepkg").unwrap_err().to_string();
        assert!(
            e.contains("evil.go") && e.contains("outside the project"),
            "{e}"
        );
        // `/...` does not match through a symlinked directory, so deep/a/sub is not built
        // by pattern (an import of it is not restricted; see docs/sandbox-toolchains.md).
        for good in [
            ".",
            "./pkg",
            "./pkg/...",
            "./alias",
            "./deep/a",
            "./deep/...",
            "./missing",
        ] {
            assert_eq!(pkg(good).unwrap(), good);
        }
        let _ = fs::remove_dir_all(&base);
    }

    /// #562: a module whose go.mod is a symlink out of the project is refused for every
    /// package in it, not only for `.` and `./...`.
    #[cfg(unix)]
    #[test]
    fn go_mod_symlinked_outside_the_project_is_refused_for_every_package() {
        use std::os::unix::fs::symlink;
        let base = temp_project();
        let root = base.join("project");
        let outside = base.join("outside");
        fs::create_dir_all(root.join("pkg/deep")).unwrap();
        fs::create_dir_all(root.join("cmd")).unwrap();
        fs::create_dir_all(root.join("sub/inner")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("go.mod"), "module example.com/evil\n").unwrap();
        fs::write(root.join("sub/go.mod"), "module example.com/sub\n").unwrap();
        symlink(outside.join("go.mod"), root.join("go.mod")).unwrap();
        let pkg = |p: &str| go_package_arg(&root, &json!({ "package": p }));

        for bad in [".", "./...", "./pkg", "./pkg/...", "./pkg/deep", "./cmd"] {
            let e = pkg(bad).expect_err(bad).to_string();
            assert!(
                e.contains("go.mod") && e.contains("outside the project"),
                "{bad}: {e}"
            );
        }
        // A nested module with its own go.mod inside the project is its own module root.
        for good in ["./sub", "./sub/inner", "./sub/..."] {
            assert_eq!(pkg(good).unwrap(), good);
        }
        let _ = fs::remove_dir_all(&base);
    }

    /// #562: `GOFLAGS` (and a `go env -w` file) from petard-host's own environment do not
    /// reach the build.
    #[test]
    fn go_build_env_drops_host_goflags() {
        let root = temp_project();
        let mut cmd = Command::new("go");
        cmd.env("GOFLAGS", "-toolexec=/tmp/x");
        apply_go_env(&mut cmd, &root);
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        assert!(
            envs.contains(&(std::ffi::OsStr::new("GOFLAGS"), None)),
            "GOFLAGS removed: {envs:?}"
        );
        assert!(
            envs.contains(&(
                std::ffi::OsStr::new("GOENV"),
                Some(std::ffi::OsStr::new("off"))
            )),
            "{envs:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// #573: a host `GOWORK` (a go.work outside the project) never reaches the build, and
    /// go.work discovery is off; a host `GO111MODULE=off` (GOPATH mode) is overridden.
    #[test]
    fn go_build_env_turns_workspaces_off() {
        let root = temp_project();
        let mut cmd = Command::new("go");
        cmd.env("GOWORK", "/outside/go.work")
            .env("GO111MODULE", "off");
        apply_go_env(&mut cmd, &root);
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        for (k, v) in [("GOWORK", "off"), ("GO111MODULE", "on")] {
            assert!(
                envs.contains(&(std::ffi::OsStr::new(k), Some(std::ffi::OsStr::new(v)))),
                "{k}: {envs:?}"
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// #573: a project with no go.mod below a directory that has one is refused, through a
    /// symlinked project path too; a project with its own go.mod, or none above it, is not.
    #[test]
    fn a_go_mod_above_the_project_is_refused() {
        let base = temp_project();
        let root = base.join("projects").join("p1");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        no_go_mod_above_project(&root).expect("nothing above");

        fs::write(base.join("go.mod"), "module example.com/outer\n\ngo 1.22\n").unwrap();
        let e = no_go_mod_above_project(&root).unwrap_err().to_string();
        assert!(e.contains("refused") && e.contains("go.mod"), "{e}");
        assert!(
            e.contains(&base.join("go.mod").display().to_string()),
            "{e}"
        );

        // A directory named go.mod is not a module (as Go sees it).
        fs::remove_file(base.join("go.mod")).unwrap();
        fs::create_dir(base.join("go.mod")).unwrap();
        no_go_mod_above_project(&root).expect("a go.mod directory is not a module");
        fs::remove_dir(base.join("go.mod")).unwrap();

        // Reached through a symlink: the physical ancestors count too.
        #[cfg(unix)]
        {
            let elsewhere = temp_project();
            fs::write(elsewhere.join("go.mod"), "module example.com/outer\n").unwrap();
            let real = elsewhere.join("real");
            fs::create_dir_all(&real).unwrap();
            let link = base.join("projects").join("p2");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let e = no_go_mod_above_project(&link).unwrap_err().to_string();
            assert!(e.contains("refused"), "{e}");
            let _ = fs::remove_dir_all(&elsewhere);
        }
        let _ = fs::remove_dir_all(&base);
    }

    /// #573, with go installed: an in-project go.work that `use`s a module outside the
    /// project does not bring it into the build, and a single-file build below an outer
    /// go.mod is refused before go runs.
    #[tokio::test]
    async fn go_builds_ignore_go_work_and_refuse_an_outer_module() {
        if !ToolchainProfile::GoStable.installed() {
            eprintln!("skip: go not on PATH");
            return;
        }
        let base = temp_project();
        let root = base.join("projects").join("p1");
        let outside = base.join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(
            outside.join("go.mod"),
            "module example.com/out\n\ngo 1.22\n",
        )
        .unwrap();
        fs::write(
            outside.join("out.go"),
            "package out\n\nfunc Hello() string { return \"outside\" }\n",
        )
        .unwrap();
        fs::write(root.join("go.mod"), "module example.com/t\n\ngo 1.22\n").unwrap();
        fs::write(
            root.join("main.go"),
            "package main\n\nimport \"example.com/out\"\n\nfunc main() { println(out.Hello()) }\n",
        )
        .unwrap();
        fs::write(
            root.join("go.work"),
            "go 1.22\n\nuse (\n\t.\n\t../../outside\n)\n",
        )
        .unwrap();
        let built = build_go(&root, &json!({ "output": "app" })).await.unwrap();
        assert_eq!(built["ok"], false, "the outside module was built: {built}");
        assert!(!root.join("app").exists());

        // Single file under an outer go.mod.
        for f in ["go.mod", "go.work"] {
            fs::remove_file(root.join(f)).unwrap();
        }
        fs::write(root.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        fs::write(base.join("go.mod"), "module example.com/outer\n\ngo 1.22\n").unwrap();
        let e = build_go(&root, &json!({ "output": "single" }))
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("above the project root"), "{e}");
        fs::remove_file(base.join("go.mod")).unwrap();
        let single = build_go(&root, &json!({ "output": "single" }))
            .await
            .unwrap();
        assert_eq!(single["ok"], true, "{single}");
        let _ = fs::remove_dir_all(&base);
    }

    /// #1044: the overlay's keys are JSON strings, so a project root whose path is not
    /// UTF-8 (as given, or physically behind a UTF-8 symlink) was written altered, matched
    /// nothing, and Go looked for go.mod above the project after all: the race #573 closed
    /// reopened. Such a root is refused before go runs.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_project_path_that_is_not_utf8_is_refused_for_the_overlay() {
        use std::os::unix::ffi::OsStrExt;
        let base = temp_project();
        let odd = base.join(std::ffi::OsStr::from_bytes(b"p\xffx"));
        fs::create_dir_all(&odd).unwrap();
        fs::write(odd.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        let link = base.join("plink");
        std::os::unix::fs::symlink(&odd, &link).unwrap();
        for (what, root) in [("as given", &odd), ("physically", &link)] {
            let e = GoModOverlay::create(root, Duration::from_secs(60))
                .await
                .err()
                .unwrap_or_else(|| panic!("{what}: an overlay was made"))
                .to_string();
            assert!(e.contains("not valid UTF-8"), "{what}: {e}");
            // Through the tool too, where go is installed (`build_go` needs it first).
            if ToolchainProfile::GoStable.installed() {
                let e = build_go(root, &json!({ "output": "app" }))
                    .await
                    .err()
                    .unwrap_or_else(|| panic!("{what}: build_go ran"))
                    .to_string();
                assert!(e.contains("not valid UTF-8"), "{what}: {e}");
                assert!(!odd.join("app").exists(), "{what}");
            }
        }
        let _ = fs::remove_dir_all(&base);
    }

    /// #573, with go installed: a `go.mod` that comes and goes above a project with none,
    /// while it builds, never makes the outer module part of the build. Go's own lookup
    /// reads the generated `go.mod` at the project root, so the window between the early
    /// check and that lookup is closed, not only narrowed. Relative imports and
    /// `$GOPATH/src` packages (GOPATH mode) do not build either.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_outer_go_mod_racing_the_build_never_joins_it() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        if !ToolchainProfile::GoStable.installed() {
            eprintln!("skip: go not on PATH");
            return;
        }
        let base = temp_project();
        let root = base.join("projects").join("p1");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(base.join("lib")).unwrap();
        fs::write(
            base.join("lib").join("l.go"),
            "package lib\n\nfunc Hi() string { return \"outside\" }\n",
        )
        .unwrap();
        fs::write(
            root.join("main.go"),
            "package main\n\nimport \"example.com/outer/lib\"\n\nfunc main() { println(lib.Hi()) }\n",
        )
        .unwrap();

        // Control: with the outer go.mod in place throughout and only the early check
        // skipped, Go builds the outside package. This is what the race used to reach.
        let outer = base.join("go.mod");
        fs::write(&outer, "module example.com/outer\n\ngo 1.22\n").unwrap();
        let mut plain = Command::new("go");
        plain
            .current_dir(&root)
            .args(&go_build_argv("control", "./main.go")[1..]);
        apply_go_env(&mut plain, &root);
        let (code, _, stderr) = run_cmd(plain, Duration::from_secs(300)).await.unwrap();
        assert_eq!(code, 0, "control build: {stderr}");
        fs::remove_file(root.join("control")).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let writer = {
            let (stop, outer) = (stop.clone(), outer.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let _ = fs::write(&outer, "module example.com/outer\n\ngo 1.22\n");
                    std::thread::sleep(Duration::from_micros(500));
                    let _ = fs::remove_file(&outer);
                    std::thread::sleep(Duration::from_micros(500));
                }
                let _ = fs::remove_file(&outer);
            })
        };
        let (mut refused, mut failed) = (0, 0);
        for i in 0..40 {
            let output = format!("race{i}");
            match build_go(&root, &json!({ "output": output })).await {
                Err(e) => {
                    assert!(e.to_string().contains("above the project root"), "{e}");
                    refused += 1;
                }
                Ok(built) => {
                    assert_eq!(
                        built["ok"], false,
                        "build {i} compiled the outer module's package: {built}"
                    );
                    assert!(!root.join(&output).exists());
                    failed += 1;
                }
            }
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
        eprintln!("refused early: {refused}, failed in go: {failed}");

        // GOPATH-mode ways out stay shut: a relative import and a `$GOPATH/src` package.
        fs::write(
            root.join("main.go"),
            "package main\n\nimport \"../../lib\"\n\nfunc main() { println(lib.Hi()) }\n",
        )
        .unwrap();
        let rel = build_go(&root, &json!({ "output": "rel" })).await.unwrap();
        assert_eq!(rel["ok"], false, "{rel}");
        let gopath_src = workspace_dir(&root)
            .join(".go")
            .join("src")
            .join("example.com")
            .join("x");
        fs::create_dir_all(&gopath_src).unwrap();
        fs::write(
            gopath_src.join("x.go"),
            "package x\n\nfunc Hi() string { return \"gopath\" }\n",
        )
        .unwrap();
        fs::write(
            root.join("main.go"),
            "package main\n\nimport \"example.com/x\"\n\nfunc main() { println(x.Hi()) }\n",
        )
        .unwrap();
        let src = build_go(&root, &json!({ "output": "src" })).await.unwrap();
        assert_eq!(src["ok"], false, "{src}");

        // A standard-library-only file still builds, with the current language version
        // (range over an int is Go 1.22) and its own path in the debug info.
        fs::write(
            root.join("main.go"),
            "package main\n\nfunc main() {\n\tfor i := range 2 {\n\t\tprintln(i)\n\t}\n}\n",
        )
        .unwrap();
        let single = build_go(&root, &json!({ "output": "single" }))
            .await
            .unwrap();
        assert_eq!(single["ok"], true, "{single}");
        let bin = fs::read(root.join("single")).unwrap();
        let wanted = root.join("main.go").display().to_string();
        assert!(
            bin.windows(wanted.len()).any(|w| w == wanted.as_bytes()),
            "debug info names {wanted}"
        );
        let _ = fs::remove_dir_all(&base);
    }

    /// #562: with go installed, a `-toolexec` program in an inherited `GOFLAGS` never runs.
    #[cfg(unix)]
    #[tokio::test]
    async fn go_build_ignores_toolexec_from_goflags() {
        use std::os::unix::fs::PermissionsExt;
        if !ToolchainProfile::GoStable.installed() {
            eprintln!("skip: go not on PATH");
            return;
        }
        let base = temp_project();
        let root = base.join("projects").join("p1");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("go.mod"), "module example.com/t\n\ngo 1.22\n").unwrap();
        fs::write(root.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        let marker = base.join("toolexec-ran");
        let script = base.join("toolexec.sh");
        fs::write(
            &script,
            format!("#!/bin/sh\ntouch '{}'\nexec \"$@\"\n", marker.display()),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let build = |apply: bool| {
            let mut cmd = Command::new("go");
            cmd.current_dir(&root)
                .args(&go_build_argv("app", ".")[1..])
                .env("GOFLAGS", format!("-toolexec={}", script.display()));
            if apply {
                apply_go_env(&mut cmd, &root);
            } else {
                // Same caches, only the host GOFLAGS left in place: proves the script works.
                let workspace = workspace_dir(&root);
                cmd.env("GOCACHE", workspace.join(".gocache-control"))
                    .env("GOPATH", workspace.join(".go"))
                    .env("GOTOOLCHAIN", "local");
            }
            cmd
        };

        let (code, _, stderr) = run_cmd(build(true), Duration::from_secs(300))
            .await
            .unwrap();
        assert_eq!(code, 0, "{stderr}");
        assert!(!marker.exists(), "toolexec from GOFLAGS ran");

        let (code, _, stderr) = run_cmd(build(false), Duration::from_secs(300))
            .await
            .unwrap();
        assert_eq!(code, 0, "{stderr}");
        assert!(
            marker.exists(),
            "control: the toolexec script runs when GOFLAGS is kept"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn go_stable_builds_a_module_offline_and_runs_it() {
        if !ToolchainProfile::GoStable.installed() {
            let e = build_go(&temp_project(), &json!({})).await.unwrap_err();
            assert!(e.to_string().contains("not installed"), "{e}");
            eprintln!("skip: go not on PATH");
            return;
        }
        let base = temp_project();
        let root = base.join("projects").join("p1");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("go.mod"), "module example.com/hello\n\ngo 1.22\n").unwrap();
        fs::write(
            root.join("main.go"),
            "package main\n\nimport \"fmt\"\n\nfunc main() { fmt.Println(\"hello go\") }\n",
        )
        .unwrap();
        let built = build_go(&root, &json!({ "output": "hello" }))
            .await
            .unwrap();
        assert_eq!(built["ok"], true, "{built}");
        assert_eq!(built["binary_rel"], "hello", "{built}");
        assert!(
            base.join(".gocache").is_dir(),
            "GOCACHE under the workspace"
        );

        let ran = run_binary(
            &root,
            ToolchainProfile::GoStable,
            &json!({ "path": "hello" }),
        )
        .await
        .unwrap();
        assert_eq!(ran["exit_code"], 0, "{ran}");
        assert_eq!(ran["stdout"], "hello go\n", "{ran}");

        fs::remove_file(root.join("go.mod")).unwrap();
        let single = build_go(&root, &json!({ "output": "single" }))
            .await
            .unwrap();
        assert_eq!(single["ok"], true, "{single}");
        assert_eq!(single["command"][2], "-overlay", "{single}");
        assert_eq!(single["command"][7], "./main.go", "{single}");

        let e = exec_test(&root, ToolchainProfile::GoStable, &json!({}))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("go-stable"), "{e}");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn obj_stem_flattens_paths() {
        assert_eq!(obj_stem("payloads/sum.c"), "payloads_sum_c");
        assert_eq!(obj_stem("kernel.c"), "kernel_c");
    }

    #[test]
    fn fingerprint_changes_with_content() {
        let root = temp_project();
        fs::write(root.join("x.c"), "int x;").unwrap();
        let a = build_fingerprint("c-gnu", C_FLAGS, &["x.c".into()], "out", &root).unwrap();
        fs::write(root.join("x.c"), "int y;").unwrap();
        let b = build_fingerprint("c-gnu", C_FLAGS, &["x.c".into()], "out", &root).unwrap();
        assert_ne!(a, b);
        let _ = fs::remove_dir_all(&root);
    }
}

/// Links in a project that would carry an output outside it, dangling or not (#954).
#[cfg(test)]
mod output_links {
    use super::*;
    use std::fs;

    /// `<tmp>/<unique>/{real,outside}`: the project root and a directory beside it.
    fn layout(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!(
            "petard-954-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let root = base.join("real");
        let outside = base.join("outside");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(root.join("a.c"), "").unwrap();
        (base, root, outside)
    }

    fn escapes(root: &Path, rel: &str) {
        let err = resolve_in_project(root, rel).expect_err(rel);
        assert!(
            format!("{err:#}").contains("escapes project workspace"),
            "{rel}: {err:#}"
        );
    }

    fn stays(root: &Path, rel: &str) {
        let got = resolve_in_project(root, rel).unwrap_or_else(|e| panic!("{rel}: {e:#}"));
        assert_eq!(got, root.join(safe_rel(rel).unwrap()), "{rel}");
    }

    #[cfg(unix)]
    #[test]
    fn dangling_links_out_of_the_project_are_refused() {
        use std::os::unix::fs::symlink;
        let (base, root, outside) = layout("dangling");
        // Final component: an output written to `dang` would create outside/newfile.
        symlink(outside.join("newfile"), root.join("dang")).unwrap();
        symlink("../outside/relfile", root.join("dang_rel")).unwrap();
        // Intermediate directory: `dangdir/x` would be created in outside/newdir.
        symlink(outside.join("newdir"), root.join("dangdir")).unwrap();
        // A link inside the project to a link out.
        symlink("dang", root.join("hop")).unwrap();
        symlink(outside.join("deep/er"), root.join("sub").join("down")).unwrap();
        for rel in [
            "dang",
            "dang_rel",
            "dangdir",
            "dangdir/x",
            "dangdir/m/n/x",
            "hop",
            "sub/down/x",
        ] {
            escapes(&root, rel);
        }
        // The same through a project root that is itself a link.
        symlink(&root, base.join("rootlink")).unwrap();
        escapes(&base.join("rootlink"), "dang");
        escapes(&base.join("rootlink"), "dangdir/x");
        // Cargo's target directory.
        symlink(outside.join("tgt"), root.join("target")).unwrap();
        let err = ensure_cargo_workspace_in_project(&root).unwrap_err();
        assert!(format!("{err:#}").contains("`target`"), "{err:#}");
        // Petard's own files under `.petard`: nothing is written outside.
        symlink(outside.join("pet"), root.join(".petard")).unwrap();
        assert!(cache_file(&root).is_err());
        save_build_cache(&root, &json!({"fingerprint": "x"}));
        assert!(!outside.join("pet").exists());
        assert!(fs::read_dir(&outside).unwrap().next().is_none());
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn links_that_stay_in_the_project_are_accepted() {
        use std::os::unix::fs::symlink;
        let (base, root, _outside) = layout("inside");
        symlink(root.join("sub"), root.join("abs_in")).unwrap();
        symlink("sub", root.join("rel_in")).unwrap();
        symlink(root.join("notyet"), root.join("dang_in")).unwrap();
        symlink("../notyet_dir", root.join("sub").join("dangdir_in")).unwrap();
        symlink("..", root.join("sub").join("up")).unwrap();
        symlink("rel_in", root.join("hop_in")).unwrap();
        for rel in [
            "a.c",
            "missing.c",
            "abs_in/x",
            "abs_in/m/x",
            "rel_in/x",
            "dang_in",
            "sub/dangdir_in/x",
            "sub/up/a.c",
            "sub/up/sub/up/x",
            "hop_in/x",
            "./sub/./a.c",
        ] {
            stays(&root, rel);
        }
        symlink(&root, base.join("rootlink")).unwrap();
        stays(&base.join("rootlink"), "abs_in/x");
        stays(&base.join("rootlink"), "dang_in");
        ensure_cargo_workspace_in_project(&root).unwrap();
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn link_loops_are_refused() {
        use std::os::unix::fs::symlink;
        let (base, root, _outside) = layout("loop");
        symlink("b", root.join("a")).unwrap();
        symlink("a", root.join("b")).unwrap();
        assert!(resolve_in_project(&root, "a/x").is_err());
        assert!(resolve_in_project(&root, "a").is_err());
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn own_files_are_not_written_through_a_link() {
        use std::os::unix::fs::symlink;
        let (base, root, outside) = layout("own");
        symlink(outside.join("victim"), root.join("f")).unwrap();
        write_own_file(&root.join("f"), b"x").unwrap();
        assert!(!outside.join("victim").exists());
        assert!(!root.join("f").symlink_metadata().unwrap().is_symlink());
        assert_eq!(fs::read(root.join("f")).unwrap(), b"x");
        write_own_file(&root.join("g"), b"y").unwrap();
        assert_eq!(fs::read(root.join("g")).unwrap(), b"y");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 4, "no temp file left");
        let _ = fs::remove_dir_all(&base);
    }

    /// A hard link to a file outside is replaced, not written through.
    #[test]
    fn own_files_are_not_written_through_a_hard_link() {
        let (base, root, outside) = layout("hard");
        fs::write(outside.join("orig"), "orig").unwrap();
        fs::hard_link(outside.join("orig"), root.join("h")).unwrap();
        write_own_file(&root.join("h"), b"new").unwrap();
        assert_eq!(fs::read(outside.join("orig")).unwrap(), b"orig");
        assert_eq!(fs::read(root.join("h")).unwrap(), b"new");
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    fn cargo_package(root: &Path) {
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"p\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), "").unwrap();
    }

    /// Cargo writes everywhere below `target` and to `Cargo.lock`: a link out at any
    /// depth there is refused before cargo runs, and so is any other link there.
    #[cfg(unix)]
    #[test]
    fn links_out_below_target_and_the_lock_are_refused() {
        use std::os::unix::fs::symlink;
        for (i, rel) in [
            "target/debug",
            "target/debug/deps",
            "target/release",
            "target/debug/.fingerprint",
            "target/debug/build/p-1234/out",
        ]
        .into_iter()
        .enumerate()
        {
            let (base, root, outside) = layout(&format!("target{i}"));
            cargo_package(&root);
            fs::create_dir_all(outside.join("dbg")).unwrap();
            let link = root.join(rel);
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            symlink(outside.join("dbg"), &link).unwrap();
            ensure_cargo_workspace_in_project(&root).unwrap_err();
            // Dangling: the same.
            fs::remove_dir_all(outside.join("dbg")).unwrap();
            ensure_cargo_workspace_in_project(&root).unwrap_err();
            // A link that stays in the project is refused too: what lies behind it is
            // not walked. Here a link out does: `elsewhere/deps` (#954 round 3).
            fs::remove_file(&link).unwrap();
            fs::create_dir_all(root.join("elsewhere")).unwrap();
            symlink(outside.join("x"), root.join("elsewhere").join("deps")).unwrap();
            symlink(root.join("elsewhere"), &link).unwrap();
            let err = ensure_cargo_workspace_in_project(&root).unwrap_err();
            assert!(
                format!("{err:#}").contains("cargo's target"),
                "{rel}: {err:#}"
            );
            fs::remove_file(&link).unwrap();
            ensure_cargo_workspace_in_project(&root).unwrap();
            let _ = fs::remove_dir_all(&base);
        }
        // `target` itself a link, even one that stays in the project.
        let (base, root, _outside) = layout("targetlink");
        cargo_package(&root);
        fs::create_dir_all(root.join("tgt")).unwrap();
        symlink("tgt", root.join("target")).unwrap();
        ensure_cargo_workspace_in_project(&root).unwrap_err();
        let _ = fs::remove_dir_all(&base);
        let (base, root, outside) = layout("lock");
        cargo_package(&root);
        ensure_cargo_workspace_in_project(&root).unwrap();
        symlink(outside.join("Cargo.lock"), root.join("Cargo.lock")).unwrap();
        let err = ensure_cargo_workspace_in_project(&root).unwrap_err();
        assert!(format!("{err:#}").contains("Cargo.lock"), "{err:#}");
        let _ = fs::remove_dir_all(&base);
    }

    /// `<base>/ws/projects/p1` (the project, a cargo package), `<base>/ws/.cargo/registry`
    /// (its workspace's cargo registry) and `<base>/outside`.
    fn workspace_layout(tag: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let (base, _, outside) = layout(tag);
        let root = base.join("ws").join("projects").join("p1");
        let registry = base.join("ws").join(".cargo").join("registry");
        fs::create_dir_all(root.join("src")).unwrap();
        let cxx = registry.join("src").join("index-0123").join("cxx-1.0.0");
        fs::create_dir_all(cxx.join("include")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"p1\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(root.join("src/lib.rs"), "").unwrap();
        (base, root, registry, outside)
    }

    /// cxx-build's links (#972), as it makes them: below its `out` directory and in
    /// `target/cxxbridge`, to the crate's manifest directory, to generated files, and to
    /// `cxx.h` in the registry. A second build passes; the same places linked out, or the
    /// registry linked from elsewhere in `target`, do not.
    #[cfg(unix)]
    #[test]
    fn build_script_links_into_the_project_or_registry_are_accepted() {
        use std::os::unix::fs::symlink;
        let (base, root, registry, outside) = workspace_layout("cxx");
        let out = root.join("target/debug/build/p1-0123abcd/out/cxxbridge");
        fs::create_dir_all(out.join("include/p1/src")).unwrap();
        fs::create_dir_all(out.join("include/rust")).unwrap();
        fs::create_dir_all(out.join("crate")).unwrap();
        fs::write(out.join("include/p1/src/lib.rs.h"), "").unwrap();
        symlink(&root, out.join("crate/p1")).unwrap();
        symlink("lib.rs.h", out.join("include/p1/src/lib.rs")).unwrap();
        let cxx_h = registry.join("src/index-0123/cxx-1.0.0/include/cxx.h");
        fs::write(&cxx_h, "").unwrap();
        symlink(&cxx_h, out.join("include/rust/cxx.h")).unwrap();
        let shared = root.join("target/cxxbridge/p1/src");
        fs::create_dir_all(&shared).unwrap();
        symlink(
            "../../../debug/build/p1-0123abcd/out/cxxbridge/include/p1/src/lib.rs.h",
            shared.join("lib.rs.h"),
        )
        .unwrap();
        // Cross-compiling: `target/<triple>/<profile>/build/...`.
        let cross = root.join("target/x86_64-unknown-linux-gnu/debug/build/p1-1/out");
        fs::create_dir_all(&cross).unwrap();
        symlink(&cxx_h, cross.join("cxx.h")).unwrap();
        ensure_cargo_workspace_in_project(&root).unwrap();
        ensure_cargo_workspace_in_project(&root).unwrap();

        let refused = |link: &Path, to: &Path| {
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            symlink(to, link).unwrap();
            let err = ensure_cargo_workspace_in_project(&root).unwrap_err();
            assert!(
                format!("{err:#}").contains("clean `target` and build again"),
                "{}: {err:#}",
                link.display()
            );
            fs::remove_file(link).unwrap();
            ensure_cargo_workspace_in_project(&root).unwrap();
        };
        // The same places, linked out of the project and the registry, dangling or not.
        refused(&out.join("include/rust/evil.h"), &outside.join("evil.h"));
        refused(&out.join("crate/q"), &outside);
        refused(&shared.join("x.cc"), &outside.join("x.cc"));
        refused(&cross.join("y"), &outside.join("y"));
        // The rest of the cargo home is not the registry.
        refused(&out.join("crate/g"), &base.join("ws/.cargo/git"));
        refused(&out.join("crate/r"), &base.join("ws/.cargo/registry-x"));
        // Elsewhere in `target`, a link into the registry is still refused.
        refused(&root.join("target/debug/deps/r"), &cxx_h);
        refused(&root.join("target/debug/build/p1-0123abcd/r"), &cxx_h);
        // `out` and `cxxbridge` themselves are not links.
        fs::remove_dir_all(root.join("target/cxxbridge")).unwrap();
        refused(&root.join("target/cxxbridge"), &root.join("src"));
        let _ = fs::remove_dir_all(&base);
    }

    /// The registry zone is the workspace's own `.cargo/registry` as real directories: a
    /// `.cargo` or `registry` that is a link moves nothing into it (#972 review).
    #[cfg(unix)]
    #[test]
    fn a_registry_reached_through_a_link_is_not_the_registry() {
        use std::os::unix::fs::symlink;
        /// `(base, workspace)` -> (the path made a link, what it points to).
        type Plant = fn(&Path, &Path) -> (PathBuf, PathBuf);
        let cases: [(&str, Plant); 3] = [
            // `registry` -> the temp base; the link -> `<base>/outside/secret`.
            ("base", |base, ws| {
                (ws.join(".cargo/registry"), base.to_path_buf())
            }),
            // `registry` -> `/`; the link -> `/etc/passwd`.
            ("root", |_, ws| {
                (ws.join(".cargo/registry"), PathBuf::from("/"))
            }),
            // `.cargo` -> `<base>/outside`; the link -> `outside/registry`.
            ("home", |base, ws| (ws.join(".cargo"), base.join("outside"))),
        ];
        for (tag, plant) in cases {
            let (base, root, _registry, outside) = workspace_layout(&format!("reg-{tag}"));
            let ws = root.parent().unwrap().parent().unwrap().to_path_buf();
            let (at, to) = plant(&base, &ws);
            fs::remove_dir_all(&at).unwrap();
            symlink(&to, &at).unwrap();
            fs::create_dir_all(outside.join("registry")).unwrap();
            let target = match tag {
                "base" => outside.join("secret"),
                "root" => PathBuf::from("/etc/passwd"),
                _ => outside.join("registry"),
            };
            let out = root.join("target/debug/build/p1-0123abcd/out");
            fs::create_dir_all(&out).unwrap();
            symlink(&target, out.join("x")).unwrap();
            let err = ensure_cargo_workspace_in_project(&root).unwrap_err();
            assert!(
                format!("{err:#}").contains("clean `target`"),
                "{tag}: {err:#}"
            );
            let _ = fs::remove_dir_all(&base);
        }
    }

    /// The `out` of a build script only at cargo's layout: `<profile>/build/<pkg>/out` or
    /// `<triple>/<profile>/build/<pkg>/out`, the profile not one of cargo's other
    /// directories (#972 review).
    #[cfg(unix)]
    #[test]
    fn build_script_links_need_cargos_layout() {
        use std::os::unix::fs::symlink;
        let (base, root, registry, _outside) = workspace_layout("layout");
        let cxx_h = registry.join("src/index-0123/cxx-1.0.0/include/cxx.h");
        fs::write(&cxx_h, "").unwrap();
        let at = |rel: &str| {
            let link = root.join("target").join(rel);
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            symlink(&cxx_h, &link).unwrap();
            let got = ensure_cargo_workspace_in_project(&root);
            fs::remove_file(&link).unwrap();
            got.is_ok()
        };
        for rel in [
            "release/build/q-1/out/x",
            "custom-prof/build/q-1/out/inc/x",
            "aarch64-apple-darwin/release/build/q-1/out/x",
        ] {
            assert!(at(rel), "{rel}");
        }
        for rel in [
            "debug/deps/build/q/out/x",
            "a/b/build/q/out/x",
            ".fingerprint/build/q/out/x",
            "incremental/build/q/out/x",
            "x86_64-unknown-linux-gnu/deps/build/q/out/x",
            "debug/build/q/x",
        ] {
            assert!(!at(rel), "{rel}");
        }
        let _ = fs::remove_dir_all(&base);
    }

    /// Windows: cxx-build links with `symlink_dir`/`symlink_file`; junctions stand in here.
    #[cfg(windows)]
    #[test]
    fn build_script_junctions_into_the_project_or_registry_are_accepted() {
        let (base, root, registry, outside) = workspace_layout("cxxw");
        let out = root.join("target\\debug\\build\\p1-0123abcd\\out\\cxxbridge\\crate");
        fs::create_dir_all(&out).unwrap();
        junction(&out.join("p1"), &root);
        junction(
            &out.join("cxx"),
            &registry.join("src").join("index-0123").join("cxx-1.0.0"),
        );
        ensure_cargo_workspace_in_project(&root).unwrap();
        junction(&out.join("evil"), &outside);
        ensure_cargo_workspace_in_project(&root).unwrap_err();
        fs::remove_dir(out.join("evil")).unwrap();
        junction(&root.join("target\\debug\\deps"), &registry);
        ensure_cargo_workspace_in_project(&root).unwrap_err();
        fs::remove_dir(root.join("target\\debug\\deps")).unwrap();
        // A junctioned `.cargo` is not the registry (#972 review).
        fs::remove_dir(out.join("cxx")).unwrap();
        let home = registry.parent().unwrap().to_path_buf();
        fs::remove_dir_all(&home).unwrap();
        fs::create_dir_all(outside.join("registry").join("d")).unwrap();
        junction(&home, &outside);
        junction(&out.join("x"), &outside.join("registry").join("d"));
        ensure_cargo_workspace_in_project(&root).unwrap_err();
        let _ = fs::remove_dir_all(&base);
    }

    /// Cargo's one link: macOS's uplifted `<bin>.dSYM`, relative and down into `deps`.
    /// Anything else named `.dSYM` is refused.
    #[cfg(unix)]
    #[test]
    fn only_cargos_dsym_link_is_accepted_under_target() {
        use std::os::unix::fs::symlink;
        let (base, root, outside) = layout("dsym");
        cargo_package(&root);
        let debug = root.join("target/debug");
        fs::create_dir_all(debug.join("deps/p-0123abcd.dSYM/Contents")).unwrap();
        symlink("deps/p-0123abcd.dSYM", debug.join("p.dSYM")).unwrap();
        ensure_cargo_workspace_in_project(&root).unwrap();
        for (name, to) in [
            ("q.dSYM", outside.join("q.dSYM")),
            ("r.dSYM", PathBuf::from("../../elsewhere")),
            ("s.dSYM", debug.join("deps/p-0123abcd.dSYM")),
            ("t.dSYMx", PathBuf::from("deps/p-0123abcd.dSYM")),
        ] {
            symlink(&to, debug.join(name)).unwrap();
            ensure_cargo_workspace_in_project(&root).unwrap_err();
            fs::remove_file(debug.join(name)).unwrap();
        }
        // Behind the accepted link, `deps` is walked as itself.
        symlink(
            outside.join("o"),
            debug.join("deps/p-0123abcd.dSYM/Contents/x"),
        )
        .unwrap();
        ensure_cargo_workspace_in_project(&root).unwrap_err();
        let _ = fs::remove_dir_all(&base);
    }

    /// A directory under `target` that cannot be read could hide a link: refused, not
    /// skipped (#954 round 3). Root with CAP_DAC_OVERRIDE reads it anyway: skipped then.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_directory_under_target_is_refused() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        for (i, (link, locked)) in [
            ("target/debug/deps", "target/debug"),
            ("target/debug", "target"),
        ]
        .into_iter()
        .enumerate()
        {
            let (base, root, outside) = layout(&format!("unread{i}"));
            cargo_package(&root);
            fs::create_dir_all(root.join(link).parent().unwrap()).unwrap();
            symlink(outside.join("x"), root.join(link)).unwrap();
            let locked = root.join(locked);
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o311)).unwrap();
            if fs::read_dir(&locked).is_ok() {
                eprintln!("{} still readable (privileged): skipped", locked.display());
            } else {
                let err = ensure_cargo_workspace_in_project(&root).unwrap_err();
                assert!(format!("{err:#}").contains("cannot read"), "{err:#}");
            }
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
            let _ = fs::remove_dir_all(&base);
        }
    }

    /// rustc writes temporaries named from the output's stem beside it, and its outputs
    /// for `exec_test` into `.petard/exec-test`: a link out there is refused.
    #[cfg(unix)]
    #[test]
    fn links_out_where_rustc_writes_temporaries_are_refused() {
        use std::os::unix::fs::symlink;
        let (base, root, outside) = layout("rustc");
        // Unrelated links out do not stop a build.
        symlink(&outside, root.join("lnk_out")).unwrap();
        rustc_temps_stay_in_project(&root, "main").unwrap();
        symlink(
            outside.join("o"),
            root.join("main.main.1a2b3c4d5e6f7a8b-cgu.0.rcgu.o"),
        )
        .unwrap();
        rustc_temps_stay_in_project(&root, "main").unwrap_err();
        rustc_temps_stay_in_project(&root, "other").unwrap();
        symlink(
            outside.join("o2"),
            root.join("sub").join("app.app.x-cgu.0.rcgu.o"),
        )
        .unwrap();
        rustc_temps_stay_in_project(&root, "sub/app").unwrap_err();
        rustc_temps_stay_in_project(&root, "sub/app2").unwrap();
        fs::create_dir_all(root.join(".petard/exec-test")).unwrap();
        let exec_test = Path::new(".petard/exec-test");
        check_links_below(&root, exec_test, false, LinkRule::Out(&|_| true)).unwrap();
        symlink(outside.join("t"), root.join(".petard/exec-test/x-tests")).unwrap();
        check_links_below(&root, exec_test, false, LinkRule::Out(&|_| true)).unwrap_err();
        let _ = fs::remove_dir_all(&base);
    }

    /// A directory junction: Windows creates one without the symlink privilege, and the
    /// check treats it as a link, as the OS follows it.
    #[cfg(windows)]
    fn junction(link: &Path, target: &Path) {
        let ok = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "mklink /J {}", link.display());
    }

    #[cfg(windows)]
    #[test]
    fn dangling_junctions_and_the_exe_name_are_checked() {
        let (base, root, outside) = layout("win");
        junction(&root.join("dangdir"), &outside.join("newdir"));
        escapes(&root, "dangdir");
        escapes(&root, "dangdir/x");
        escapes(&root, "dangdir\\m\\x");
        // gcc writes `ab.exe` for `-o ab`: that is the name checked.
        junction(&root.join("ab.exe"), &outside.join("ab"));
        stays(&root, "ab");
        assert!(c_output_path(&root, "ab").is_err());
        let cd = c_output_path(&root, "cd").unwrap();
        assert_eq!(cd, root.join("cd.exe"));
        assert_eq!(c_output_path(&root, "e.bin").unwrap(), root.join("e.bin"));
        // Junctions within the project stay usable, dangling or not.
        junction(&root.join("jin"), &root.join("sub"));
        junction(&root.join("jdang_in"), &root.join("later"));
        stays(&root, "jin\\x");
        // Cargo's target, at depth (#954).
        fs::create_dir_all(root.join("target")).unwrap();
        junction(&root.join("target").join("debug"), &outside.join("dbg"));
        ensure_cargo_workspace_in_project(&root).unwrap_err();
        // An in-project hop, then a junction out behind it (round 3).
        fs::remove_dir(root.join("target").join("debug")).unwrap();
        fs::create_dir_all(root.join("elsewhere")).unwrap();
        junction(&root.join("elsewhere").join("deps"), &outside.join("x"));
        junction(&root.join("target").join("debug"), &root.join("elsewhere"));
        ensure_cargo_workspace_in_project(&root).unwrap_err();
        fs::remove_dir(root.join("target").join("debug")).unwrap();
        ensure_cargo_workspace_in_project(&root).unwrap();
        stays(&root, "jdang_in\\x");
        // A file symlink needs the privilege (CI runners have it; a desktop may not).
        if std::os::windows::fs::symlink_file(outside.join("ef.exe"), root.join("ef.exe")).is_ok() {
            stays(&root, "ef");
            assert!(c_output_path(&root, "ef").is_err());
            write_own_file(&root.join("ef.exe"), b"x").unwrap();
            assert!(!outside.join("ef.exe").exists());
        } else {
            eprintln!("no symlink privilege: file-symlink case skipped");
        }
        let _ = fs::remove_dir_all(&base);
    }
}
