// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Chat attachments (issue #173): files and images sent with a user message.
//!
//! `POST /chat` takes an optional `attachments` array:
//! - `{ "kind": "workspace_file", "path": "src/bugsum.c" }`: a file in the project (read in
//!   place, never copied).
//! - `{ "kind": "file", "label": "notes.txt", "media_type": "text/plain", "encoding":
//!   "base64", "data": "..." }`: a file from outside the project.
//! - `{ "kind": "image", "label": "screenshot.png", "media_type": "image/png", "encoding":
//!   "base64", "data": "..." }`: a picture (png, jpeg, webp, gif).
//!
//! Everything is validated before the turn starts (count, sizes, image types, the workspace
//! jail). Uploaded bytes are staged under `.petard/attachments/` in the project, never in
//! `chat.json`, settings or Recent Projects: the user message keeps only [`ChatAttachment`]
//! metadata. Vision models get images as content parts; other models get an honest text
//! note. Text files are inlined (bounded) so any model can read them.

use crate::facts::store;
use crate::provider::ImagePart;
use crate::workspace_fs;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::Path;

pub const MAX_ATTACHMENTS: usize = 8;
pub const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_FILE_BYTES: usize = 256 * 1024;
pub const MAX_TOTAL_BYTES: usize = 8 * 1024 * 1024;
/// Text inlined into the prompt per file; longer files point at `workspace_read`.
pub const INLINE_TEXT_CHARS: usize = 24_000;
/// Images resent per model request (newest first), so history cannot balloon a request.
pub const MAX_IMAGES_PER_REQUEST: usize = 8;
pub const STAGING_DIR: &str = ".petard/attachments";
pub const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    WorkspaceFile,
    File,
    Image,
}

/// What a user message keeps about an attachment (persisted in `chat.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatAttachment {
    /// `att-<hash>`; also names the staged file.
    pub id: String,
    pub kind: AttachmentKind,
    pub label: String,
    pub media_type: String,
    pub bytes: u64,
    /// Project-relative path of a `workspace_file`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Project-relative path of the staged copy (`.petard/attachments/att-....ext`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged: Option<String>,
}

impl ChatAttachment {
    pub fn is_image(&self) -> bool {
        IMAGE_TYPES.contains(&self.media_type.as_str())
    }

    /// Where the bytes live, relative to the project root.
    pub fn rel_path(&self) -> Option<&str> {
        self.staged.as_deref().or(self.path.as_deref())
    }
}

/// A rejected attachment: `POST /chat` answers 400 with this message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachError {
    pub index: Option<usize>,
    pub message: String,
}

fn reject(index: Option<usize>, message: impl Into<String>) -> AttachError {
    AttachError {
        index,
        message: message.into(),
    }
}

/// One attachment after validation, before staging.
struct Incoming {
    kind: AttachmentKind,
    label: String,
    media_type: String,
    path: Option<String>,
    /// Uploaded bytes to stage (`None` for workspace files).
    data: Option<Vec<u8>>,
    bytes: usize,
    hash: u64,
}

/// Validates and stages `raw` (the `attachments` JSON array) for the project at `root`.
pub fn accept(root: &Path, raw: &Value) -> Result<Vec<ChatAttachment>, AttachError> {
    let incoming = validate(root, raw)?;
    stage(root, incoming)
}

fn validate(root: &Path, raw: &Value) -> Result<Vec<Incoming>, AttachError> {
    let items = match raw {
        Value::Null => return Ok(Vec::new()),
        Value::Array(a) => a,
        _ => return Err(reject(None, "attachments must be an array")),
    };
    if items.len() > MAX_ATTACHMENTS {
        return Err(reject(
            None,
            format!("at most {MAX_ATTACHMENTS} attachments per message"),
        ));
    }
    let mut out = Vec::with_capacity(items.len());
    let mut total = 0usize;
    for (i, item) in items.iter().enumerate() {
        let at = Some(i);
        let kind = match item.get("kind").and_then(Value::as_str) {
            Some("workspace_file") => AttachmentKind::WorkspaceFile,
            Some("file") => AttachmentKind::File,
            Some("image") => AttachmentKind::Image,
            _ => return Err(reject(at, "kind must be workspace_file, file or image")),
        };
        let inc = match kind {
            AttachmentKind::WorkspaceFile => workspace_file(root, item, at)?,
            _ => uploaded(kind, item, at)?,
        };
        total += inc.bytes;
        if total > MAX_TOTAL_BYTES {
            return Err(reject(
                at,
                format!(
                    "attachments exceed {} MiB in total",
                    MAX_TOTAL_BYTES / (1024 * 1024)
                ),
            ));
        }
        out.push(inc);
    }
    Ok(out)
}

fn workspace_file(root: &Path, item: &Value, at: Option<usize>) -> Result<Incoming, AttachError> {
    let rel = item
        .get("path")
        .and_then(Value::as_str)
        .map(|p| p.trim().trim_start_matches("./").replace('\\', "/"))
        .filter(|p| !p.is_empty())
        .ok_or_else(|| reject(at, "workspace_file needs a path"))?;
    let full = workspace_fs::resolve_existing_file(root, &rel)
        .map_err(|e| reject(at, format!("{rel}: {e}")))?;
    let bytes = fs::read(&full).map_err(|e| reject(at, format!("{rel}: {e}")))?;
    let media_type = sniff(&bytes, &rel);
    let cap = if IMAGE_TYPES.contains(&media_type) {
        MAX_IMAGE_BYTES
    } else {
        MAX_FILE_BYTES
    };
    if bytes.len() > cap {
        return Err(too_large(at, &rel, cap));
    }
    let label = rel.rsplit('/').next().unwrap_or(&rel).to_string();
    Ok(Incoming {
        kind: AttachmentKind::WorkspaceFile,
        label,
        media_type: media_type.to_string(),
        path: Some(rel),
        data: None,
        bytes: bytes.len(),
        hash: fnv64(&bytes),
    })
}

fn uploaded(
    kind: AttachmentKind,
    item: &Value,
    at: Option<usize>,
) -> Result<Incoming, AttachError> {
    match item.get("encoding").and_then(Value::as_str) {
        None | Some("base64") => {}
        Some(other) => return Err(reject(at, format!("unsupported encoding {other}"))),
    }
    let data = item
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| reject(at, "data required"))?;
    let bytes = base64_decode(data).map_err(|_| reject(at, "data is not valid base64"))?;
    let label = item
        .get("label")
        .and_then(Value::as_str)
        .map(sanitize_label)
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| match kind {
            AttachmentKind::Image => "image".into(),
            _ => "file".into(),
        });
    let media_type = sniff(&bytes, &label);
    let is_image = IMAGE_TYPES.contains(&media_type);
    if kind == AttachmentKind::Image && !is_image {
        return Err(reject(
            at,
            format!("{label}: images must be PNG, JPEG, WebP or GIF"),
        ));
    }
    let cap = if is_image {
        MAX_IMAGE_BYTES
    } else {
        MAX_FILE_BYTES
    };
    if bytes.len() > cap {
        return Err(too_large(at, &label, cap));
    }
    Ok(Incoming {
        kind: if is_image {
            AttachmentKind::Image
        } else {
            AttachmentKind::File
        },
        label,
        media_type: media_type.to_string(),
        path: None,
        bytes: bytes.len(),
        hash: fnv64(&bytes),
        data: Some(bytes),
    })
}

fn too_large(at: Option<usize>, label: &str, cap: usize) -> AttachError {
    let limit = if cap >= 1024 * 1024 {
        format!("{} MiB", cap / (1024 * 1024))
    } else {
        format!("{} KiB", cap / 1024)
    };
    reject(at, format!("{label} is larger than {limit}"))
}

/// Keeps a display name: no directories, control characters or path separators.
fn sanitize_label(raw: &str) -> String {
    let name = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    name.chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect::<String>()
        .trim()
        .to_string()
}

/// Media type from magic bytes; otherwise text (valid UTF-8 without NULs) or binary.
pub fn sniff(bytes: &[u8], name: &str) -> &'static str {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return "image/png";
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return "image/jpeg";
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return "image/gif";
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return "image/webp";
    }
    if std::str::from_utf8(bytes).is_ok() && !bytes.contains(&0) {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".md") || lower.ends_with(".markdown") {
            return "text/markdown";
        }
        if lower.ends_with(".json") {
            return "application/json";
        }
        return "text/plain";
    }
    "application/octet-stream"
}

fn extension(media_type: &str, label: &str) -> String {
    match media_type {
        "image/png" => "png".into(),
        "image/jpeg" => "jpg".into(),
        "image/gif" => "gif".into(),
        "image/webp" => "webp".into(),
        _ => label
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .filter(|e| {
                !e.is_empty() && e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric())
            })
            .unwrap_or_else(|| "bin".into()),
    }
}

fn stage(root: &Path, incoming: Vec<Incoming>) -> Result<Vec<ChatAttachment>, AttachError> {
    let mut out = Vec::with_capacity(incoming.len());
    for (i, inc) in incoming.into_iter().enumerate() {
        let id = format!("att-{:016x}", inc.hash ^ (inc.bytes as u64).rotate_left(17));
        let staged = match &inc.data {
            None => None,
            Some(bytes) => {
                let rel = format!(
                    "{STAGING_DIR}/{id}.{}",
                    extension(&inc.media_type, &inc.label)
                );
                write_staged(root, &rel, bytes)
                    .map_err(|e| reject(Some(i), format!("could not store {}: {e}", inc.label)))?;
                Some(rel)
            }
        };
        out.push(ChatAttachment {
            id,
            kind: inc.kind,
            label: inc.label,
            media_type: inc.media_type,
            bytes: inc.bytes as u64,
            path: inc.path,
            staged,
        });
    }
    Ok(out)
}

fn write_staged(root: &Path, rel: &str, bytes: &[u8]) -> std::io::Result<()> {
    let full = store::safe_path(root, rel, true)?;
    if fs::metadata(&full).is_ok_and(|m| m.is_file() && m.len() == bytes.len() as u64) {
        return Ok(()); // Same content hash: already staged.
    }
    let _ = store::ensure_git_exclude(root);
    store::write_atomic(&full, bytes)
}

/// Reads an attachment's bytes back (staged copy or workspace file), jailed to `root`.
pub fn read_bytes(root: &Path, a: &ChatAttachment) -> Option<Vec<u8>> {
    let rel = a.rel_path()?;
    let full = workspace_fs::resolve_existing_file(root, rel).ok()?;
    let bytes = fs::read(full).ok()?;
    (bytes.len() as u64 == a.bytes || a.kind == AttachmentKind::WorkspaceFile).then_some(bytes)
}

/// Image content part for a vision model, or `None` when the bytes are gone.
pub fn image_part(root: &Path, a: &ChatAttachment) -> Option<ImagePart> {
    if !a.is_image() {
        return None;
    }
    let bytes = read_bytes(root, a)?;
    Some(ImagePart {
        media_type: a.media_type.clone(),
        data_base64: base64_encode(&bytes),
    })
}

/// The text the model reads for these attachments, appended to the user's message.
pub fn model_text(root: &Path, list: &[ChatAttachment], vision: bool) -> String {
    let mut out = String::new();
    for a in list {
        out.push_str("\n\n");
        let size = human_bytes(a.bytes);
        let place = a.rel_path().unwrap_or("");
        if a.is_image() {
            if vision {
                out.push_str(&format!(
                    "[Attached image {} ({}, {size}); it is included below.]",
                    a.label, a.media_type
                ));
            } else {
                out.push_str(&format!(
                    "[Attached image {} ({}, {size}), saved at {place}. The current model \
                     cannot see images: if the picture matters, say so and ask the user to \
                     describe it or to switch to a vision model.]",
                    a.label, a.media_type
                ));
            }
            continue;
        }
        let bytes = read_bytes(root, a).unwrap_or_default();
        match std::str::from_utf8(&bytes) {
            Ok(text) if a.media_type != "application/octet-stream" => {
                let where_ = match a.kind {
                    AttachmentKind::WorkspaceFile => format!("workspace file {place}"),
                    _ => format!("file {} (saved at {place})", a.label),
                };
                let inline: String = text.chars().take(INLINE_TEXT_CHARS).collect();
                let cut = inline.len() < text.len();
                out.push_str(&format!("[Attached {where_}, {size}]\n```\n{inline}\n```"));
                if cut {
                    out.push_str(&format!(
                        "\n(truncated; read the rest with workspace_read path={place})"
                    ));
                }
            }
            _ => {
                let head: Vec<String> = bytes.iter().take(48).map(|b| format!("{b:02x}")).collect();
                out.push_str(&format!(
                    "[Attached binary file {} ({size}), saved at {place}. First bytes: {}]",
                    a.label,
                    head.join(" ")
                ));
            }
        }
    }
    out
}

fn human_bytes(n: u64) -> String {
    if n >= 1024 * 1024 {
        format!("{:.1} MiB", n as f64 / (1024.0 * 1024.0))
    } else if n >= 1024 {
        format!("{:.1} KiB", n as f64 / 1024.0)
    } else {
        format!("{n} B")
    }
}

fn fnv64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding.
pub fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = (chunk[0] as u32) << 16
            | (*chunk.get(1).unwrap_or(&0) as u32) << 8
            | *chunk.get(2).unwrap_or(&0) as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Standard or URL-safe base64; padding and whitespace optional. A `data:...;base64,` prefix
/// is accepted.
pub fn base64_decode(text: &str) -> Result<Vec<u8>, ()> {
    let text = text.split_once(";base64,").map_or(text, |(_, d)| d);
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0u32;
    for c in text.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return Err(()),
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, b'I', b'H', b'D', b'R', 0, 0,
        0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1F, 0x15, 0xC4, 0x89,
    ];

    fn tmp_root(name: &str) -> std::path::PathBuf {
        let root =
            std::env::temp_dir().join(format!("petard-attach-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/bugsum.c"), "int main(void) { return 0; }\n").unwrap();
        root
    }

    #[test]
    fn base64_round_trips() {
        for data in [&b""[..], b"a", b"ab", b"abc", b"abcd", PNG_1X1] {
            assert_eq!(base64_decode(&base64_encode(data)).unwrap(), data);
        }
        assert_eq!(base64_encode(b"hi"), "aGk=");
        assert_eq!(
            base64_decode("data:image/png;base64,aGk=").unwrap(),
            b"hi".to_vec()
        );
        assert!(base64_decode("not*base64").is_err());
    }

    #[test]
    fn accepts_workspace_files_uploads_and_images_and_stages_bytes() {
        let root = tmp_root("ok");
        let raw = json!([
            { "kind": "workspace_file", "path": "./src/bugsum.c" },
            { "kind": "file", "label": "../../notes.txt", "data": base64_encode(b"remember the guard") },
            { "kind": "image", "label": "shot.png", "media_type": "image/png", "encoding": "base64", "data": base64_encode(PNG_1X1) },
        ]);
        let list = accept(&root, &raw).expect("accepted");
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].kind, AttachmentKind::WorkspaceFile);
        assert_eq!(list[0].path.as_deref(), Some("src/bugsum.c"));
        assert!(list[0].staged.is_none(), "workspace files are not copied");
        assert_eq!(
            list[1].label, "notes.txt",
            "directories are stripped from labels"
        );
        assert_eq!(list[1].media_type, "text/plain");
        let staged = list[2].staged.as_deref().unwrap();
        assert!(staged.starts_with(".petard/attachments/att-") && staged.ends_with(".png"));
        assert_eq!(fs::read(root.join(staged)).unwrap(), PNG_1X1);
        assert!(list[2].is_image());

        let text = model_text(&root, &list, false);
        assert!(text.contains("int main(void)"), "workspace text is inlined");
        assert!(text.contains("remember the guard"));
        assert!(
            text.contains("cannot see images"),
            "honest fallback without vision"
        );
        let with_vision = model_text(&root, &list, true);
        assert!(with_vision.contains("included below"));
        let part = image_part(&root, &list[2]).expect("image part");
        assert_eq!(part.media_type, "image/png");
        assert_eq!(base64_decode(&part.data_base64).unwrap(), PNG_1X1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_escapes_bad_types_oversize_and_too_many() {
        let root = tmp_root("bad");
        let err = |raw: Value| accept(&root, &raw).unwrap_err().message;
        assert!(
            err(json!([{ "kind": "workspace_file", "path": "../etc/passwd" }])).contains("escape")
        );
        assert!(
            err(json!([{ "kind": "workspace_file", "path": "missing.c" }])).contains("missing.c")
        );
        assert!(
            err(json!([{ "kind": "image", "data": base64_encode(b"plain text") }]))
                .contains("PNG, JPEG, WebP or GIF")
        );
        let big = base64_encode(&vec![b'a'; MAX_FILE_BYTES + 1]);
        assert!(
            err(json!([{ "kind": "file", "label": "big.txt", "data": big }]))
                .contains("larger than 256 KiB")
        );
        let many: Vec<Value> = (0..=MAX_ATTACHMENTS)
            .map(|_| json!({ "kind": "file", "data": "aGk=" }))
            .collect();
        assert!(err(Value::Array(many)).contains("at most 8"));
        assert!(err(json!([{ "kind": "video", "data": "aGk=" }])).contains("kind must be"));
        assert!(err(json!({ "kind": "file" })).contains("array"));
        assert!(accept(&root, &Value::Null).unwrap().is_empty());
        let _ = fs::remove_dir_all(&root);
    }
}
