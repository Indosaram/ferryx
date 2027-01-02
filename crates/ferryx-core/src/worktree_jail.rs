//! Pure slice/string-component lexical normalization and root-jail containment kernel.
//!
//! Intentionally avoids `std::path::PathBuf` so verification stays free of
//! OS-specific path representation differences and symbolic blowup.

use std::fmt;

/// Structured errors returned when validating or containing a path against a root jail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JailError {
    EmptyPath,
    NotAbsolute,
    ParentTraversal,
    LeadingDashComponent,
    ControlCharacter,
    OutsideRoot,
}

impl fmt::Display for JailError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPath => write!(f, "path cannot be empty"),
            Self::NotAbsolute => write!(f, "path must be absolute"),
            Self::ParentTraversal => write!(f, "parent traversal ('..') is forbidden"),
            Self::LeadingDashComponent => write!(f, "path component cannot start with a dash"),
            Self::ControlCharacter => write!(f, "path component cannot contain control characters"),
            Self::OutsideRoot => write!(f, "path is outside workspace root"),
        }
    }
}

impl std::error::Error for JailError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathPrefix<'a> {
    PosixRoot,
    WindowsDrive(u8),
    WindowsUnc(&'a str),
}

fn find_sep(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'/' || bytes[i] == b'\\' {
            return Some(i);
        }
        i += 1;
    }
    None
}

struct ComponentIter<'a> {
    rest: &'a str,
}

impl<'a> Iterator for ComponentIter<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        let bytes = self.rest.as_bytes();
        let mut start = 0;
        while start < bytes.len() && (bytes[start] == b'/' || bytes[start] == b'\\') {
            start += 1;
        }
        if start >= bytes.len() {
            self.rest = "";
            return None;
        }
        let mut end = start;
        while end < bytes.len() && bytes[end] != b'/' && bytes[end] != b'\\' {
            end += 1;
        }
        let seg = &self.rest[start..end];
        self.rest = &self.rest[end..];
        Some(seg)
    }
}

fn is_windows_drive_prefix(bytes: &[u8]) -> bool {
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

enum VerbatimPrefix<'a> {
    None(&'a str),
    Unc(&'a str),
    Drive(&'a str),
    Invalid,
}

fn strip_windows_verbatim_str(path: &str) -> VerbatimPrefix<'_> {
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        if rest
            .as_bytes()
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(br"UNC\"))
        {
            return VerbatimPrefix::Unc(&rest[4..]);
        }
        if is_windows_drive_prefix(rest.as_bytes()) {
            return VerbatimPrefix::Drive(rest);
        }
        return VerbatimPrefix::Invalid;
    }
    if let Some(rest) = path.strip_prefix(r"\\.\") {
        if is_windows_drive_prefix(rest.as_bytes()) {
            return VerbatimPrefix::Drive(rest);
        }
        return VerbatimPrefix::Invalid;
    }
    VerbatimPrefix::None(path)
}

fn split_unc_rest(rest: &str) -> Result<(PathPrefix<'_>, &str), JailError> {
    let (server, after_server) = match find_sep(rest) {
        Some(pos) => (&rest[..pos], &rest[pos + 1..]),
        None => (rest, ""),
    };
    let share = match find_sep(after_server) {
        Some(pos) => &after_server[..pos],
        None => after_server,
    };
    if !server.is_empty() && !share.is_empty() {
        if server == ".." || share == ".." {
            return Err(JailError::ParentTraversal);
        }
        if has_control_char(server) || has_control_char(share) {
            return Err(JailError::ControlCharacter);
        }
        if server == "." || share == "." || server == "?" || share == "?" {
            return Err(JailError::NotAbsolute);
        }
        let prefix_len = server.len() + 1 + share.len();
        let tail = rest.get(prefix_len..).unwrap_or("");
        let tail = tail
            .strip_prefix('\\')
            .or_else(|| tail.strip_prefix('/'))
            .unwrap_or(tail);
        return Ok((PathPrefix::WindowsUnc(&rest[..prefix_len]), tail));
    }
    Err(JailError::NotAbsolute)
}

fn split_prefix_and_rest(path: &str) -> Result<(PathPrefix<'_>, &str), JailError> {
    if path.is_empty() {
        return Err(JailError::EmptyPath);
    }
    let effective = match strip_windows_verbatim_str(path) {
        VerbatimPrefix::Invalid => return Err(JailError::NotAbsolute),
        VerbatimPrefix::Unc(rest) => return split_unc_rest(rest),
        VerbatimPrefix::Drive(rest) => {
            let bytes = rest.as_bytes();
            return Ok((
                PathPrefix::WindowsDrive(bytes[0].to_ascii_uppercase()),
                &rest[3..],
            ));
        }
        VerbatimPrefix::None(raw) => raw,
    };
    let bytes = effective.as_bytes();
    if bytes.is_empty() {
        return Err(JailError::NotAbsolute);
    }
    if bytes[0] == b'/' {
        return Ok((PathPrefix::PosixRoot, &effective[1..]));
    }
    if is_windows_drive_prefix(bytes) {
        return Ok((
            PathPrefix::WindowsDrive(bytes[0].to_ascii_uppercase()),
            &effective[3..],
        ));
    }
    if effective.starts_with("\\\\") {
        return split_unc_rest(&effective[2..]);
    }
    Err(JailError::NotAbsolute)
}

fn split_components(rest: &str) -> ComponentIter<'_> {
    ComponentIter { rest }
}

/// Equivalent to `s.chars().any(char::is_control)` for all valid UTF-8 strings:
/// Unicode `Cc` (control) characters are exactly U+0000..=U+001F, U+007F, and
/// U+0080..=U+009F (encoded in UTF-8 as `[0xC2, 0x80..=0x9F]`).
fn has_control_char(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x20 || b == 0x7f {
            return true;
        }
        if b == 0xc2 && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if (0x80..=0x9f).contains(&next) {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Validates lexical path components without touching the filesystem:
/// - must be non-empty and absolute (POSIX `/` or Windows drive/UNC)
/// - rejects any `..` parent traversal segment
/// - rejects control characters in any component
/// - rejects a final non-`.` component starting with `-`
pub fn validate_lexical_components(path: &str) -> Result<(), JailError> {
    let (_, rest) = split_prefix_and_rest(path)?;
    let mut last = None;
    for seg in split_components(rest) {
        if seg == ".." {
            return Err(JailError::ParentTraversal);
        }
        if has_control_char(seg) {
            return Err(JailError::ControlCharacter);
        }
        if seg != "." {
            last = Some(seg);
        }
    }
    if let Some(name) = last {
        if name.starts_with('-') {
            return Err(JailError::LeadingDashComponent);
        }
    }
    Ok(())
}

/// Validates and lexically normalizes an absolute path into canonical `/` form
/// (rejecting `..` traversal, control characters, and leading-dash leaf names).
pub fn normalize_lexical_abs(path: &str) -> Result<String, JailError> {
    validate_lexical_components(path)?;
    let (prefix, rest) = split_prefix_and_rest(path)?;
    let mut parts: Vec<&str> = Vec::new();
    for seg in split_components(rest) {
        if seg == "." {
            continue;
        }
        parts.push(seg);
    }
    match prefix {
        PathPrefix::PosixRoot => {
            if parts.is_empty() {
                Ok("/".to_string())
            } else {
                let mut out = String::from("/");
                for (i, part) in parts.iter().enumerate() {
                    if i > 0 {
                        out.push('/');
                    }
                    out.push_str(part);
                }
                Ok(out)
            }
        }
        PathPrefix::WindowsDrive(drive) => {
            let mut out = String::new();
            out.push(drive as char);
            out.push_str(":/");
            for (i, part) in parts.iter().enumerate() {
                if i > 0 {
                    out.push('/');
                }
                out.push_str(part);
            }
            Ok(out)
        }
        PathPrefix::WindowsUnc(unc) => {
            let mut out = String::from("//");
            out.push_str(&unc.replace('\\', "/"));
            for part in parts {
                out.push('/');
                out.push_str(part);
            }
            Ok(out)
        }
    }
}

fn unc_prefixes_equal(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut i = 0;
    while i < ab.len() {
        let ca = if ab[i] == b'\\' {
            b'/'
        } else {
            ab[i].to_ascii_lowercase()
        };
        let cb = if bb[i] == b'\\' {
            b'/'
        } else {
            bb[i].to_ascii_lowercase()
        };
        if ca != cb {
            return false;
        }
        i += 1;
    }
    true
}

fn prefixes_equal(a: PathPrefix<'_>, b: PathPrefix<'_>) -> bool {
    match (a, b) {
        (PathPrefix::PosixRoot, PathPrefix::PosixRoot) => true,
        (PathPrefix::WindowsDrive(da), PathPrefix::WindowsDrive(db)) => da == db,
        (PathPrefix::WindowsUnc(ua), PathPrefix::WindowsUnc(ub)) => unc_prefixes_equal(ua, ub),
        _ => false,
    }
}

fn next_significant_component<'a>(iter: &mut ComponentIter<'a>) -> Option<&'a str> {
    for seg in iter.by_ref() {
        if seg != "." {
            return Some(seg);
        }
    }
    None
}

/// Returns `Ok(true)` if `candidate` is lexically equal to or strictly inside `root`
/// on a component boundary (e.g. `/repo-evil` is NOT inside `/repo`).
///
/// Allocation-free so both runtime callers and Kani bounded model checking
/// evaluate the exact same containment kernel without heap overhead.
pub fn is_within_root(root: &str, candidate: &str) -> Result<bool, JailError> {
    validate_lexical_components(root)?;
    validate_lexical_components(candidate)?;
    let (root_prefix, root_rest) = split_prefix_and_rest(root)?;
    let (cand_prefix, cand_rest) = split_prefix_and_rest(candidate)?;
    if !prefixes_equal(root_prefix, cand_prefix) {
        return Ok(false);
    }
    let case_insensitive = matches!(
        root_prefix,
        PathPrefix::WindowsDrive(_) | PathPrefix::WindowsUnc(_)
    );
    let mut root_iter = split_components(root_rest);
    let mut cand_iter = split_components(cand_rest);
    while let Some(r_seg) = next_significant_component(&mut root_iter) {
        match next_significant_component(&mut cand_iter) {
            Some(c_seg)
                if c_seg == r_seg || (case_insensitive && c_seg.eq_ignore_ascii_case(r_seg)) => {}
            _ => return Ok(false),
        }
    }
    Ok(true)
}

/// Validates and returns the normalized `candidate` path if it resides within `root`,
/// otherwise returns `Err(JailError::OutsideRoot)`.
pub fn ensure_within_root(root: &str, candidate: &str) -> Result<String, JailError> {
    if !is_within_root(root, candidate)? {
        return Err(JailError::OutsideRoot);
    }
    normalize_lexical_abs(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_valid_child_and_equal_paths() {
        assert_eq!(is_within_root("/repo", "/repo"), Ok(true));
        assert_eq!(is_within_root("/repo", "/repo/sub/dir"), Ok(true));
        assert_eq!(
            ensure_within_root("/repo", "/repo/./sub//dir"),
            Ok("/repo/sub/dir".to_string())
        );
    }

    #[test]
    fn rejects_traversal_and_prefix_confusion() {
        assert_eq!(
            ensure_within_root("/repo", "/repo/../escape"),
            Err(JailError::ParentTraversal)
        );
        assert_eq!(
            ensure_within_root("/repo", "../escape"),
            Err(JailError::NotAbsolute)
        );
        assert_eq!(is_within_root("/repo", "/repo-evil"), Ok(false));
        assert_eq!(
            ensure_within_root("/repo", "/repo-evil/file"),
            Err(JailError::OutsideRoot)
        );
    }

    #[test]
    fn rejects_leading_dash_and_control_chars() {
        assert_eq!(
            validate_lexical_components("/repo/-rf"),
            Err(JailError::LeadingDashComponent)
        );
        assert_eq!(
            validate_lexical_components("/repo/-rf/."),
            Err(JailError::LeadingDashComponent)
        );
        assert_eq!(
            ensure_within_root("/repo", "/repo/-rf/./."),
            Err(JailError::LeadingDashComponent)
        );
        assert_eq!(
            validate_lexical_components("/repo/bad\nname"),
            Err(JailError::ControlCharacter)
        );
    }

    #[test]
    fn rejects_invalid_unc_server_and_share() {
        assert_eq!(
            validate_lexical_components(r"\\server\..\share"),
            Err(JailError::ParentTraversal)
        );
        assert_eq!(
            validate_lexical_components(r"\\..\share\file"),
            Err(JailError::ParentTraversal)
        );
        assert_eq!(
            validate_lexical_components("\\\\bad\x00\\share"),
            Err(JailError::ControlCharacter)
        );
        assert_eq!(
            validate_lexical_components("\\\\server\\bad\x00"),
            Err(JailError::ControlCharacter)
        );
        assert_eq!(
            validate_lexical_components(r"\\.\share"),
            Err(JailError::NotAbsolute)
        );
        assert_eq!(
            validate_lexical_components(r"\\server\."),
            Err(JailError::NotAbsolute)
        );
    }

    #[test]
    fn normalizes_windows_verbatim_paths_and_matches_case_insensitively() {
        assert_eq!(
            is_within_root(
                r"C:\Users\Dev\Repo",
                r"\\?\c:\users\dev\repo\.ferryx-worktrees\ws\slug"
            ),
            Ok(true)
        );
        assert_eq!(
            is_within_root(
                r"\\?\C:\Users\Dev\Repo",
                r"C:/Users/Dev/Repo/.ferryx-worktrees/ws/slug"
            ),
            Ok(true)
        );
        assert_eq!(
            ensure_within_root(r"\\?\C:\Repo", r"\\?\c:\REPO\.ferryx-worktrees\ws\slug"),
            Ok("C:/REPO/.ferryx-worktrees/ws/slug".to_string())
        );
        assert_eq!(
            is_within_root(r"\\server\Share\Repo", r"\\?\UNC\SERVER\share\repo\sub"),
            Ok(true)
        );
        assert_eq!(
            is_within_root(r"\\?\C:\Repo", r"\\?\C:\Repo-evil\sub"),
            Ok(false)
        );
        // Verbatim prefix must not smuggle POSIX roots, nested device prefixes, or split UTF-8.
        assert_eq!(
            is_within_root("/repo", r"\\?\/repo/sub"),
            Err(JailError::NotAbsolute)
        );
        assert_eq!(
            validate_lexical_components(r"\\?\\\?\C:\outside"),
            Err(JailError::NotAbsolute)
        );
        assert_eq!(
            validate_lexical_components(r"\\?\ab한"),
            Err(JailError::NotAbsolute)
        );
        assert_eq!(
            validate_lexical_components(r"\\?\share\file"),
            Err(JailError::NotAbsolute)
        );
    }
}
