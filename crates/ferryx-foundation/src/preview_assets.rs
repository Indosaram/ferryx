//! Which assets a Markdown, HTML or CSS document references, and whether one may be read for
//! it. The gateway and the desktop preview both verify a requested asset here by reading the
//! document themselves; a caller's claim that something is referenced is never used.
use crate::sensitive_path::is_sensitive_path;
use std::collections::HashSet;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// Document, stylesheet and nested stylesheet hops one request may name.
pub const MAX_CHAIN: usize = 6;
/// Ceiling of a document or stylesheet read to find references.
pub const MAX_DOCUMENT_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssetError {
    /// The document does not reference it.
    Unreferenced,
    /// Outside the document's tree without a literal `..`, or a symlink leading out.
    Outside,
    /// Not an image, font, stylesheet, script or media file.
    Type,
    Sensitive,
    Cycle,
    Missing,
    TooLarge,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asset {
    /// Canonical path of a regular file.
    pub path: PathBuf,
    pub media_type: &'static str,
}

pub fn asset_media_type(path: &Path) -> Option<&'static str> {
    Some(
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "gif" => "image/gif",
            "webp" => "image/webp",
            "avif" => "image/avif",
            "bmp" => "image/bmp",
            "ico" => "image/x-icon",
            "svg" => "image/svg+xml",
            "woff" => "font/woff",
            "woff2" => "font/woff2",
            "ttf" => "font/ttf",
            "otf" => "font/otf",
            "css" => "text/css",
            "js" | "mjs" => "text/javascript",
            "vtt" => "text/vtt",
            "mp3" => "audio/mpeg",
            "wav" => "audio/wav",
            "ogg" | "oga" => "audio/ogg",
            "m4a" => "audio/mp4",
            "aac" => "audio/aac",
            "flac" => "audio/flac",
            "opus" => "audio/opus",
            "mp4" | "m4v" => "video/mp4",
            "mov" => "video/quicktime",
            "webm" => "video/webm",
            "ogv" => "video/ogg",
            _ => return None,
        },
    )
}

pub fn percent_decoded(value: &str) -> Option<String> {
    if !value.contains('%') {
        return None;
    }
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = (bytes[index] == b'%')
            .then(|| value.get(index + 1..index + 3))
            .flatten()
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        match byte {
            Some(byte) => {
                out.push(byte);
                index += 3;
            }
            None => {
                out.push(bytes[index]);
                index += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn decoded(value: &str) -> String {
    percent_decoded(value).unwrap_or_else(|| value.to_string())
}

/// The local file a reference names, or `None` for remote, data and fragment-only references.
/// Also used for `<base href>`, which is why a trailing slash keeps the directory itself.
fn local_target(reference: &str, base_dir: &Path) -> Option<PathBuf> {
    let reference = reference.trim();
    let mut value = reference.split(['?', '#']).next().unwrap_or_default();
    if let Some(rest) = value.strip_prefix("file://") {
        value = rest.strip_prefix("localhost").unwrap_or(rest);
        if value.as_bytes().get(2) == Some(&b':') {
            value = &value[1..];
        }
    } else if let Some((scheme, _)) = value.split_once(':') {
        // A single letter is a Windows drive, not a URL scheme.
        if scheme.len() > 1
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(&b))
        {
            return None;
        }
    }
    if value.is_empty() || value.starts_with("//") || value.starts_with("\\\\") {
        return None;
    }
    let value = decoded(value);
    if value.chars().any(char::is_control) {
        return None;
    }
    let mut out = PathBuf::new();
    for component in base_dir.join(value).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    Some(out)
}

/// What a document references, and the directory its relative references start from.
#[derive(Debug)]
pub struct DocumentReferences {
    pub references: Vec<String>,
    pub base_dir: PathBuf,
}

pub fn document_references(path: &Path, text: &str) -> DocumentReferences {
    let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    let mut references = Vec::new();
    let mut base_dir = dir.clone();
    match extension.as_deref() {
        Some("md" | "markdown" | "mdx") => {
            markdown_references(text, &mut references);
            // The viewer renders an `<img>` in Markdown as an image.
            html_references(text, &mut references);
        }
        Some("html" | "htm" | "xhtml") => {
            if let Some(base) = html_references(text, &mut references) {
                match local_target(&base, &dir) {
                    Some(target) if base.ends_with('/') => base_dir = target,
                    Some(target) => {
                        base_dir = target.parent().map(Path::to_path_buf).unwrap_or_default();
                    }
                    // A remote base makes every relative reference remote.
                    None => references.retain(|r| Path::new(r).is_absolute()),
                }
            }
        }
        Some("css") => css_references(text, &mut references),
        _ => {}
    }
    DocumentReferences {
        references,
        base_dir,
    }
}

fn markdown_references(text: &str, out: &mut Vec<String>) {
    let mut fenced = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        // Reference definition: `[label]: target "title"`.
        if let Some((_, rest)) = trimmed
            .strip_prefix('[')
            .and_then(|rest| rest.split_once("]:"))
        {
            out.extend(markdown_destination(rest.trim_start(), false));
        }
        for rest in line.split("](").skip(1) {
            out.extend(markdown_destination(rest.trim_start(), true));
        }
    }
}

fn markdown_destination(rest: &str, inline: bool) -> Option<String> {
    if let Some(angled) = rest.strip_prefix('<') {
        return angled.split_once('>').map(|(target, _)| target.to_string());
    }
    let mut depth = 0usize;
    let end = rest
        .char_indices()
        .find(|(_, c)| match c {
            '(' => {
                depth += 1;
                false
            }
            ')' if inline && depth == 0 => true,
            ')' => {
                depth = depth.saturating_sub(1);
                false
            }
            c => c.is_whitespace(),
        })
        .map(|(index, _)| index)
        .unwrap_or(rest.len());
    (end > 0).then(|| rest[..end].to_string())
}

fn css_references(css: &str, out: &mut Vec<String>) {
    let mut clean = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(start) = rest.find("/*") {
        clean.push_str(&rest[..start]);
        rest = rest[start + 2..]
            .find("*/")
            .map_or("", |end| &rest[start + 2 + end + 2..]);
    }
    clean.push_str(rest);
    let lower = clean.to_ascii_lowercase();
    for (index, _) in lower.match_indices("url(") {
        let body = clean[index + 4..].trim_start();
        let value = match body.chars().next() {
            Some(quote @ ('"' | '\'')) => body[1..].split(quote).next(),
            _ => body.split(')').next(),
        };
        out.extend(value.map(|value| value.trim().to_string()));
    }
    for (index, _) in lower.match_indices("@import") {
        let body = clean[index + 7..].trim_start();
        if let Some(quote @ ('"' | '\'')) = body.chars().next() {
            out.extend(body[1..].split(quote).next().map(str::to_string));
        }
    }
}

fn entities(value: &str) -> String {
    value
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Collects asset attributes and inline CSS, returning the first `<base href>`.
fn html_references(html: &str, out: &mut Vec<String>) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let mut base = None;
    let mut at = 0;
    while let Some(found) = lower[at..].find('<') {
        let start = at + found;
        if lower[start..].starts_with("<!--") {
            at = lower[start..]
                .find("-->")
                .map_or(lower.len(), |end| start + end + 3);
            continue;
        }
        let name: String = lower[start + 1..]
            .chars()
            .take_while(char::is_ascii_alphanumeric)
            .collect();
        let mut index = start + 1 + name.len();
        if name.is_empty() {
            at = index;
            continue;
        }
        let bytes = html.as_bytes();
        let mut attributes: Vec<(String, String)> = Vec::new();
        while index < bytes.len() && bytes[index] != b'>' {
            if bytes[index].is_ascii_whitespace() || bytes[index] == b'/' {
                index += 1;
                continue;
            }
            let key_start = index;
            index += 1;
            while index < bytes.len()
                && !bytes[index].is_ascii_whitespace()
                && !b"=>/".contains(&bytes[index])
            {
                index += 1;
            }
            let key = lower[key_start..index].to_string();
            while index < bytes.len() && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            let mut value = String::new();
            if bytes.get(index) == Some(&b'=') {
                index += 1;
                while index < bytes.len() && bytes[index].is_ascii_whitespace() {
                    index += 1;
                }
                let (from, to, next) = match bytes.get(index) {
                    Some(&quote @ (b'"' | b'\'')) => {
                        let end = bytes[index + 1..]
                            .iter()
                            .position(|b| *b == quote)
                            .map_or(bytes.len(), |end| index + 1 + end);
                        (index + 1, end, (end + 1).min(bytes.len()))
                    }
                    _ => {
                        let end = bytes[index..]
                            .iter()
                            .position(|b| b.is_ascii_whitespace() || *b == b'>')
                            .map_or(bytes.len(), |end| index + end);
                        (index, end, end)
                    }
                };
                value = entities(&html[from..to]);
                index = next;
            }
            attributes.push((key, value));
        }
        for (key, value) in &attributes {
            match (name.as_str(), key.as_str()) {
                ("base", "href") => {
                    base.get_or_insert_with(|| value.clone());
                }
                (_, "style") => css_references(value, out),
                ("img" | "source" | "video" | "audio" | "track" | "script", "src")
                | ("video", "poster")
                | ("link", "href") => out.push(value.trim().to_string()),
                ("img" | "source", "srcset") => out.extend(
                    value
                        .split(',')
                        .filter_map(|item| item.split_whitespace().next())
                        .map(str::to_string),
                ),
                _ => {}
            }
        }
        at = (index + 1).min(lower.len());
        if name == "style" || name == "script" {
            let end = lower[at..]
                .find(&format!("</{name}"))
                .map_or(lower.len(), |end| at + end);
            if name == "style" {
                css_references(&html[at..end], out);
            }
            at = end;
        }
    }
    base
}

/// Reads a document or stylesheet for its references: a regular file of bounded size.
pub fn read_document_text(path: &Path) -> Result<String, AssetError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = options.open(path).map_err(|_| AssetError::Missing)?;
    if !file.metadata().map_err(|_| AssetError::Missing)?.is_file() {
        return Err(AssetError::Missing);
    }
    let mut bytes = Vec::new();
    file.take(MAX_DOCUMENT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| AssetError::Missing)?;
    if bytes.len() as u64 > MAX_DOCUMENT_BYTES {
        return Err(AssetError::TooLarge);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Ceiling of one asset handed to a document viewer.
pub const MAX_ASSET_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetBody {
    pub media_type: &'static str,
    pub data_base64: String,
}

/// Reads a resolved asset without following a symlink swapped in after resolution. Blocking.
pub fn read_asset(asset: &Asset) -> Result<AssetBody, AssetError> {
    use base64::Engine as _;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = options.open(&asset.path).map_err(|_| AssetError::Missing)?;
    if !file.metadata().map_err(|_| AssetError::Missing)?.is_file() {
        return Err(AssetError::Missing);
    }
    let mut bytes = Vec::new();
    file.take(MAX_ASSET_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| AssetError::Missing)?;
    if bytes.len() as u64 > MAX_ASSET_BYTES {
        return Err(AssetError::TooLarge);
    }
    Ok(AssetBody {
        media_type: asset.media_type,
        data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
    })
}

/// Follows `chain` from the canonical `document`: each entry must be referenced by the file
/// before it, and every file after the document must be an allowed asset inside `tree` (or
/// named with a literal `..`). `private` additionally refuses sensitive targets. Blocking.
pub fn resolve_asset_chain(
    document: &Path,
    tree: &Path,
    private: bool,
    chain: &[String],
) -> Result<Asset, AssetError> {
    if chain.is_empty() || chain.len() > MAX_CHAIN {
        return Err(AssetError::Unreferenced);
    }
    let tree = std::fs::canonicalize(tree).map_err(|_| AssetError::Missing)?;
    let mut current = document.to_path_buf();
    let mut media_type = "";
    let mut seen =
        HashSet::from([std::fs::canonicalize(document).map_err(|_| AssetError::Missing)?]);
    for wanted in chain {
        let found = document_references(&current, &read_document_text(&current)?);
        let wanted = decoded(wanted.trim());
        let reference = found
            .references
            .iter()
            .find(|reference| decoded(reference.trim()) == wanted)
            .ok_or(AssetError::Unreferenced)?;
        let target = local_target(reference, &found.base_dir).ok_or(AssetError::Unreferenced)?;
        media_type = asset_media_type(&target).ok_or(AssetError::Type)?;
        let climbs = decoded(reference)
            .split(['/', '\\'])
            .any(|part| part == "..");
        // Compared through the canonical parent, so a symlinked spelling of the tree counts.
        let parent = target
            .parent()
            .and_then(|parent| std::fs::canonicalize(parent).ok())
            .ok_or(AssetError::Missing)?;
        let inside = parent.starts_with(&tree);
        if !inside && !climbs {
            return Err(AssetError::Outside);
        }
        if private && is_sensitive_path(&target) {
            return Err(AssetError::Sensitive);
        }
        let meta = std::fs::symlink_metadata(&target).map_err(|_| AssetError::Missing)?;
        if meta.file_type().is_symlink() {
            return Err(AssetError::Outside);
        }
        if !meta.is_file() {
            return Err(AssetError::Missing);
        }
        let canonical = std::fs::canonicalize(&target).map_err(|_| AssetError::Missing)?;
        if private && is_sensitive_path(&canonical) {
            return Err(AssetError::Sensitive);
        }
        if inside && !canonical.starts_with(&tree) {
            return Err(AssetError::Outside);
        }
        if !seen.insert(canonical.clone()) {
            return Err(AssetError::Cycle);
        }
        current = canonical;
    }
    Ok(Asset {
        path: current,
        media_type,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        dir
    }

    fn resolve(
        dir: &tempfile::TempDir,
        document: &str,
        chain: &[&str],
    ) -> Result<Asset, AssetError> {
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let document = root.join(document);
        let chain: Vec<String> = chain.iter().map(|s| s.to_string()).collect();
        resolve_asset_chain(&document, document.parent().unwrap(), true, &chain)
    }

    #[test]
    fn markdown_assets_are_relative_parent_encoded_or_missing() {
        let dir = tree(&[
            ("doc/a.md", "<img src=\"img/tag.png\"> ![a](img/x.png) ![b](../up.png) ![c](my%20pic.png) ![d](<my pic.png>)\n![e](gone.png)\n[r]: ref.svg\n"),
            ("doc/img/x.png", "x"),
            ("doc/img/tag.png", "x"),
            ("up.png", "x"),
            ("doc/my pic.png", "x"),
            ("doc/ref.svg", "x"),
            ("doc/sibling.png", "x"),
        ]);
        for reference in [
            "img/x.png",
            "img/tag.png",
            "../up.png",
            "my%20pic.png",
            "my pic.png",
            "ref.svg",
        ] {
            assert!(
                resolve(&dir, "doc/a.md", &[reference]).is_ok(),
                "{reference}"
            );
        }
        assert_eq!(
            resolve(&dir, "doc/a.md", &["gone.png"]),
            Err(AssetError::Missing)
        );
        assert_eq!(
            resolve(&dir, "doc/a.md", &["sibling.png"]),
            Err(AssetError::Unreferenced)
        );
    }

    #[test]
    fn a_referenced_sensitive_file_or_type_is_refused() {
        let dir = tree(&[
            ("a.md", "![k](.ssh/key.png) ![e](notes.txt)"),
            (".ssh/key.png", "x"),
            ("notes.txt", "x"),
        ]);
        assert_eq!(
            resolve(&dir, "a.md", &[".ssh/key.png"]),
            Err(AssetError::Sensitive)
        );
        assert_eq!(resolve(&dir, "a.md", &["notes.txt"]), Err(AssetError::Type));
    }

    #[test]
    fn html_base_srcset_and_nested_css_are_followed() {
        let dir = tree(&[
            ("a.html", "<base href=\"s/\"><link rel=stylesheet href=\"a.css\"><img srcset=\"one.png 1x, two.png 2x\">"),
            ("s/a.css", "@import \"b.css\"; /* url(no.png) */"),
            ("s/b.css", "@import 'a.css'; body{background:url(\"bg.png\")}"),
            ("s/bg.png", "x"),
            ("s/two.png", "x"),
            ("s/no.png", "x"),
        ]);
        assert!(resolve(&dir, "a.html", &["two.png"]).is_ok());
        assert!(resolve(&dir, "a.html", &["a.css", "b.css", "bg.png"]).is_ok());
        assert_eq!(
            resolve(&dir, "a.html", &["a.css", "no.png"]),
            Err(AssetError::Unreferenced)
        );
        assert_eq!(
            resolve(&dir, "a.html", &["a.css", "b.css", "a.css"]),
            Err(AssetError::Cycle)
        );
    }

    #[test]
    fn an_oversized_stylesheet_is_not_parsed() {
        let dir = tree(&[("a.html", "<link href=big.css>")]);
        std::fs::write(
            dir.path().join("big.css"),
            vec![b' '; MAX_DOCUMENT_BYTES as usize + 1],
        )
        .unwrap();
        assert_eq!(
            resolve(&dir, "a.html", &["big.css", "x.png"]),
            Err(AssetError::TooLarge)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_referenced_symlink_and_an_unwritten_climb_are_refused() {
        let dir = tree(&[("doc/a.md", "![l](link.png)"), ("secret.png", "x")]);
        std::os::unix::fs::symlink(
            dir.path().join("secret.png"),
            dir.path().join("doc/link.png"),
        )
        .unwrap();
        assert_eq!(
            resolve(&dir, "doc/a.md", &["link.png"]),
            Err(AssetError::Outside)
        );
        assert_eq!(
            resolve(&dir, "doc/a.md", &["../secret.png"]),
            Err(AssetError::Unreferenced)
        );
    }
}
