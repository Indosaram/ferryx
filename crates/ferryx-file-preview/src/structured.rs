//! Bounded large-file text slicing, archive listing, Office document extraction (`.xlsx`,
//! `.docx`, `.pptx`), and remote document relative-asset path resolution.
//!
//! Every reader here enforces hard memory, decompression, and entry limits so huge files,
//! zip/gzip bombs, or hostile XML payloads cannot exhaust memory or escape the target boundary.

use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_foundation::preview_assets::{asset_media_type, percent_decoded, MAX_CHAIN};
use ferryx_foundation::sensitive_path::is_sensitive_path;
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Default bounded text slice size (256 KiB).
pub const DEFAULT_TEXT_SLICE_BYTES: usize = 256 * 1024;
/// Maximum bounded text slice size (512 KiB).
pub const MAX_TEXT_SLICE_BYTES: usize = 512 * 1024;
/// Maximum bytes read into memory when inspecting an archive or Office container (32 MiB).
pub const MAX_STRUCTURED_CONTAINER_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum decompressed bytes read when scanning a `.tar` / `.tar.gz` stream (64 MiB).
const MAX_TAR_DECOMPRESSED_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum entries listed for a single archive.
pub const MAX_ARCHIVE_ENTRIES: usize = 2_000;
/// Maximum entries scanned in a sequential TAR stream before stopping.
const MAX_TAR_SCAN_ENTRIES: usize = MAX_ARCHIVE_ENTRIES * 4;
/// Maximum decoded bytes when previewing a single entry inside an archive.
pub const MAX_ARCHIVE_ENTRY_PREVIEW_BYTES: usize = 256 * 1024;
/// Maximum sheets parsed from an `.xlsx` workbook.
const MAX_XLSX_SHEETS: usize = 32;
/// Maximum rows parsed per `.xlsx` sheet.
const MAX_XLSX_ROWS: usize = 5_000;
/// Maximum columns parsed per `.xlsx` row.
const MAX_XLSX_COLS: usize = 200;
/// Maximum XML member bytes read from a single Office OOXML archive entry (8 MiB).
const MAX_OOXML_ENTRY_BYTES: u64 = 8 * 1024 * 1024;
/// Maximum cumulative XML bytes read across all entries of one Office document (24 MiB).
const MAX_OOXML_TOTAL_XML_BYTES: u64 = 24 * 1024 * 1024;
/// Maximum blocks returned for a `.docx` document.
const MAX_DOCX_BLOCKS: usize = 5_000;
/// Maximum rows parsed inside a single `.docx` table.
const MAX_DOCX_TABLE_ROWS: usize = 2_000;
/// Maximum cells parsed per `.docx` table row.
const MAX_DOCX_TABLE_COLS: usize = 50;
/// Maximum slides returned for a `.pptx` deck.
const MAX_PPTX_SLIDES: usize = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FilePreviewSliceMode {
    Head,
    Tail,
    Offset,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FilePreviewSliceResponse {
    pub display_name: String,
    pub resolved_path: String,
    pub text: String,
    pub byte_offset: u64,
    pub byte_length: u64,
    pub total_bytes: u64,
    pub has_more_before: bool,
    pub has_more_after: bool,
    pub line_count: usize,
    pub modified_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveEntry {
    pub path: String,
    pub size: u64,
    pub compressed_size: Option<u64>,
    pub is_dir: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveEntryPreview {
    pub path: String,
    pub text: String,
    pub byte_length: u64,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OfficeSheet {
    pub name: String,
    pub rows: Vec<Vec<String>>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum OfficeDocBlock {
    Heading { level: u8, text: String },
    Paragraph { text: String },
    ListItem { text: String },
    Table { rows: Vec<Vec<String>> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OfficeSlide {
    pub index: usize,
    pub title: Option<String>,
    pub paragraphs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum FilePreviewStructuredPayload {
    Archive {
        display_name: String,
        resolved_path: String,
        byte_length: u64,
        format: String,
        entries: Vec<ArchiveEntry>,
        total_entries: usize,
        truncated: bool,
        entry_preview: Option<ArchiveEntryPreview>,
    },
    Spreadsheet {
        display_name: String,
        resolved_path: String,
        byte_length: u64,
        sheets: Vec<OfficeSheet>,
    },
    Document {
        display_name: String,
        resolved_path: String,
        byte_length: u64,
        blocks: Vec<OfficeDocBlock>,
        truncated: bool,
    },
    Presentation {
        display_name: String,
        resolved_path: String,
        byte_length: u64,
        slides: Vec<OfficeSlide>,
        truncated: bool,
    },
}

fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'\\'
        {
            return PathBuf::from(rest);
        }
    }
    path
}

/// Opens a local file read-only without ever blocking on a FIFO swapped in at the target path.
fn open_read_only_nonblock(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    options.open(path)
}

/// Clamps requested slice byte size to `[4 KiB, MAX_TEXT_SLICE_BYTES]`.
pub fn clamp_slice_bytes(requested: Option<usize>) -> usize {
    requested
        .unwrap_or(DEFAULT_TEXT_SLICE_BYTES)
        .clamp(4 * 1024, MAX_TEXT_SLICE_BYTES)
}

/// Computes `(start_offset, read_len)` for a bounded text slice against a file of `total_bytes`.
pub fn compute_slice_window(
    total_bytes: u64,
    mode: FilePreviewSliceMode,
    offset: Option<u64>,
    max_bytes: usize,
) -> (u64, usize) {
    if total_bytes == 0 || max_bytes == 0 {
        return (0, 0);
    }
    let window = max_bytes as u64;
    let start = match mode {
        FilePreviewSliceMode::Head => 0,
        FilePreviewSliceMode::Tail => total_bytes.saturating_sub(window),
        FilePreviewSliceMode::Offset => {
            let raw = offset.unwrap_or(0);
            if raw >= total_bytes {
                total_bytes.saturating_sub(window)
            } else {
                raw
            }
        }
    };
    let len = total_bytes.saturating_sub(start).min(window) as usize;
    (start, len)
}

/// Trims incomplete leading/trailing UTF-8 continuation bytes when a slice cuts mid-codepoint,
/// then decodes lossily so log files with occasional invalid bytes stay readable.
pub fn build_text_slice_response(
    display_name: String,
    resolved_path: String,
    total_bytes: u64,
    byte_offset: u64,
    raw: &[u8],
    modified_ms: Option<u64>,
) -> FilePreviewSliceResponse {
    let mut start = 0usize;
    let mut end = raw.len();

    // If slicing in the middle of a file, skip leading UTF-8 continuation bytes (10xxxxxx).
    if byte_offset > 0 {
        while start < end && (raw[start] & 0b1100_0000) == 0b1000_0000 {
            start += 1;
        }
    }

    // If slicing before EOF, locate the start byte of the final codepoint (walking backwards
    // over up to 3 continuation bytes) and drop it if it forms an incomplete UTF-8 sequence.
    if byte_offset.saturating_add(raw.len() as u64) < total_bytes && end > start {
        let mut lead = end - 1;
        let min_lead = end.saturating_sub(4).max(start);
        while lead > min_lead && (raw[lead] & 0b1100_0000) == 0b1000_0000 {
            lead -= 1;
        }
        if let Err(err) = std::str::from_utf8(&raw[lead..end]) {
            if err.error_len().is_none() {
                end = lead;
            }
        }
    }

    let slice = &raw[start..end];
    let adjusted_offset = byte_offset.saturating_add(start as u64);
    let adjusted_len = slice.len() as u64;

    // Strip a leading UTF-8 BOM at offset 0.
    let decoded_slice = if adjusted_offset == 0 && slice.starts_with(&[0xEF, 0xBB, 0xBF]) {
        &slice[3..]
    } else {
        slice
    };
    let text = String::from_utf8_lossy(decoded_slice).into_owned();
    let line_count = if text.is_empty() {
        0
    } else {
        text.lines().count()
    };

    FilePreviewSliceResponse {
        display_name,
        resolved_path,
        text,
        byte_offset: adjusted_offset,
        byte_length: adjusted_len,
        total_bytes,
        has_more_before: adjusted_offset > 0,
        has_more_after: adjusted_offset.saturating_add(adjusted_len) < total_bytes,
        line_count,
        modified_ms,
    }
}

/// Reads a bounded head/tail/offset slice from a local regular file on a blocking thread.
pub fn read_text_slice_local(
    path: &Path,
    mode: FilePreviewSliceMode,
    offset: Option<u64>,
    max_bytes: Option<usize>,
) -> Result<FilePreviewSliceResponse, IpcError> {
    let canonical = std::fs::canonicalize(path)
        .map(strip_verbatim_prefix)
        .map_err(|e| {
            IpcError::new(
                IpcErrorCode::InvalidPath,
                format!("Could not open file slice: {e}"),
            )
        })?;
    let mut file = open_read_only_nonblock(&canonical).map_err(|e| {
        IpcError::new(
            IpcErrorCode::IoError,
            format!("Could not read file slice: {e}"),
        )
    })?;
    let meta = file.metadata().map_err(|e| {
        IpcError::new(
            IpcErrorCode::IoError,
            format!("Could not inspect file metadata: {e}"),
        )
    })?;
    if !meta.is_file() {
        return Err(IpcError::new(
            IpcErrorCode::InvalidPath,
            "Only regular files can be read as text slices",
        ));
    }
    let total_bytes = meta.len();
    let modified_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64);

    let max_len = clamp_slice_bytes(max_bytes);
    let (start, len) = compute_slice_window(total_bytes, mode, offset, max_len);

    file.seek(SeekFrom::Start(start)).map_err(|e| {
        IpcError::new(
            IpcErrorCode::IoError,
            format!("Could not seek file slice: {e}"),
        )
    })?;
    let mut buf = vec![0u8; len];
    let mut filled = 0usize;
    while filled < len {
        let n = file.read(&mut buf[filled..]).map_err(|e| {
            IpcError::new(
                IpcErrorCode::IoError,
                format!("Could not read file slice bytes: {e}"),
            )
        })?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);

    let display_name = canonical
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let resolved_path = canonical.to_string_lossy().into_owned();

    Ok(build_text_slice_response(
        display_name,
        resolved_path,
        total_bytes,
        start,
        &buf,
        modified_ms,
    ))
}

/// Returns true if `name` has an archive or Office extension supported by [`inspect_structured_bytes`].
pub fn is_structured_extension(name: &str) -> bool {
    structured_format_of(name).is_some()
}

fn structured_format_of(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        return Some("tar.gz");
    }
    match Path::new(&lower).extension().and_then(|e| e.to_str()) {
        Some("zip") => Some("zip"),
        Some("tar") => Some("tar"),
        Some("gz") => Some("gz"),
        Some("xlsx") => Some("xlsx"),
        Some("docx") => Some("docx"),
        Some("pptx") => Some("pptx"),
        _ => None,
    }
}

/// Inspects a local archive or Office document (bounded to [`MAX_STRUCTURED_CONTAINER_BYTES`]).
pub fn inspect_structured_path(
    path: &Path,
    entry_path: Option<&str>,
) -> Result<FilePreviewStructuredPayload, IpcError> {
    let canonical = std::fs::canonicalize(path)
        .map(strip_verbatim_prefix)
        .map_err(|e| {
            IpcError::new(
                IpcErrorCode::InvalidPath,
                format!("Could not open container file: {e}"),
            )
        })?;
    let file = open_read_only_nonblock(&canonical).map_err(|e| {
        IpcError::new(
            IpcErrorCode::IoError,
            format!("Could not open container file: {e}"),
        )
    })?;
    let meta = file.metadata().map_err(|e| {
        IpcError::new(
            IpcErrorCode::IoError,
            format!("Could not inspect container metadata: {e}"),
        )
    })?;
    if !meta.is_file() {
        return Err(IpcError::new(
            IpcErrorCode::InvalidPath,
            "Only regular files can be inspected",
        ));
    }
    if meta.len() > MAX_STRUCTURED_CONTAINER_BYTES {
        return Err(IpcError::new(
            IpcErrorCode::Unsupported,
            format!(
                "This file is larger than {} MiB and cannot be unpacked inline.",
                MAX_STRUCTURED_CONTAINER_BYTES / (1024 * 1024)
            ),
        ));
    }
    let display_name = canonical
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let resolved_path = canonical.to_string_lossy().into_owned();
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_STRUCTURED_CONTAINER_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| {
            IpcError::new(
                IpcErrorCode::IoError,
                format!("Could not read container file: {e}"),
            )
        })?;
    if bytes.len() as u64 > MAX_STRUCTURED_CONTAINER_BYTES {
        return Err(IpcError::new(
            IpcErrorCode::Unsupported,
            "Container grew past the inline inspection limit.",
        ));
    }
    inspect_structured_bytes(&display_name, &resolved_path, &bytes, entry_path)
}

/// Inspects in-memory bytes of an archive (`.zip`, `.tar`, `.tar.gz`, `.tgz`, `.gz`) or
/// Office OOXML document (`.xlsx`, `.docx`, `.pptx`).
pub fn inspect_structured_bytes(
    display_name: &str,
    resolved_path: &str,
    bytes: &[u8],
    entry_path: Option<&str>,
) -> Result<FilePreviewStructuredPayload, IpcError> {
    let format = structured_format_of(display_name).ok_or_else(|| {
        IpcError::new(
            IpcErrorCode::Unsupported,
            "This file format is not a supported archive or Office document.",
        )
    })?;
    let byte_length = bytes.len() as u64;
    match format {
        "zip" => inspect_zip_archive(display_name, resolved_path, byte_length, bytes, entry_path),
        "tar" => inspect_tar_archive(
            display_name,
            resolved_path,
            byte_length,
            bytes,
            false,
            entry_path,
        ),
        "tar.gz" => inspect_tar_archive(
            display_name,
            resolved_path,
            byte_length,
            bytes,
            true,
            entry_path,
        ),
        "gz" => inspect_gzip_single(display_name, resolved_path, byte_length, bytes),
        "xlsx" => inspect_xlsx(display_name, resolved_path, byte_length, bytes),
        "docx" => inspect_docx(display_name, resolved_path, byte_length, bytes),
        "pptx" => inspect_pptx(display_name, resolved_path, byte_length, bytes),
        _ => Err(IpcError::new(
            IpcErrorCode::Unsupported,
            "Unsupported structured container format.",
        )),
    }
}

fn inspect_zip_archive(
    display_name: &str,
    resolved_path: &str,
    byte_length: u64,
    bytes: &[u8],
    entry_path: Option<&str>,
) -> Result<FilePreviewStructuredPayload, IpcError> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| {
        IpcError::new(
            IpcErrorCode::ParseError,
            format!("Could not read ZIP archive: {e}"),
        )
    })?;
    let total_entries = archive.len();
    let count = total_entries.min(MAX_ARCHIVE_ENTRIES);
    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let entry = archive.by_index_raw(i).map_err(|e| {
            IpcError::new(
                IpcErrorCode::ParseError,
                format!("Could not read ZIP entry metadata: {e}"),
            )
        })?;
        let name = entry.name().to_string();
        let is_dir = name.ends_with('/') || entry.is_dir();
        entries.push(ArchiveEntry {
            path: name,
            size: entry.size(),
            compressed_size: Some(entry.compressed_size()),
            is_dir,
        });
    }

    let entry_preview = if let Some(wanted) = entry_path {
        let mut entry = archive.by_name(wanted).map_err(|e| {
            IpcError::new(
                IpcErrorCode::InvalidPath,
                format!("Archive entry not found: {e}"),
            )
        })?;
        if entry.is_dir() {
            return Err(IpcError::new(
                IpcErrorCode::InvalidRequest,
                "Cannot preview a directory entry.",
            ));
        }
        let full_size = entry.size();
        let mut buf =
            Vec::with_capacity((full_size as usize).min(MAX_ARCHIVE_ENTRY_PREVIEW_BYTES + 1));
        (&mut entry)
            .take((MAX_ARCHIVE_ENTRY_PREVIEW_BYTES + 1) as u64)
            .read_to_end(&mut buf)
            .map_err(|e| {
                IpcError::new(
                    IpcErrorCode::IoError,
                    format!("Could not extract ZIP entry: {e}"),
                )
            })?;
        let truncated = buf.len() > MAX_ARCHIVE_ENTRY_PREVIEW_BYTES;
        if truncated {
            buf.truncate(MAX_ARCHIVE_ENTRY_PREVIEW_BYTES);
        }
        if buf.contains(&0) {
            return Err(IpcError::new(
                IpcErrorCode::Unsupported,
                "This archive entry appears to be binary and cannot be previewed as text.",
            ));
        }
        Some(ArchiveEntryPreview {
            path: wanted.to_string(),
            text: String::from_utf8_lossy(&buf).into_owned(),
            byte_length: full_size,
            truncated,
        })
    } else {
        None
    };

    Ok(FilePreviewStructuredPayload::Archive {
        display_name: display_name.to_string(),
        resolved_path: resolved_path.to_string(),
        byte_length,
        format: "zip".to_string(),
        entries,
        total_entries,
        truncated: total_entries > MAX_ARCHIVE_ENTRIES,
        entry_preview,
    })
}

fn inspect_tar_archive(
    display_name: &str,
    resolved_path: &str,
    byte_length: u64,
    bytes: &[u8],
    gzipped: bool,
    entry_path: Option<&str>,
) -> Result<FilePreviewStructuredPayload, IpcError> {
    // Hard decompression ceiling so a crafted `.tar.gz` gzip bomb cannot pin the blocking pool.
    let reader: Box<dyn Read> = if gzipped {
        Box::new(GzDecoder::new(Cursor::new(bytes)).take(MAX_TAR_DECOMPRESSED_BYTES))
    } else {
        Box::new(Cursor::new(bytes).take(MAX_TAR_DECOMPRESSED_BYTES))
    };
    let mut archive = tar::Archive::new(reader);
    let mut entries = Vec::new();
    let mut total_entries = 0usize;
    let mut truncated = false;
    let mut entry_preview = None;
    let mut matched_requested = false;

    let iter = archive.entries().map_err(|e| {
        IpcError::new(
            IpcErrorCode::ParseError,
            format!("Could not read TAR archive: {e}"),
        )
    })?;

    for item in iter {
        let mut entry = match item {
            Ok(entry) => entry,
            Err(_) if entries.len() >= MAX_ARCHIVE_ENTRIES => {
                // Hit our decompression ceiling after collecting a full listing.
                truncated = true;
                break;
            }
            Err(e) => {
                return Err(IpcError::new(
                    IpcErrorCode::ParseError,
                    format!("Could not read TAR entry: {e}"),
                ))
            }
        };
        let path_str = entry
            .path()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let size = entry.size();
        let is_dir = entry.header().entry_type().is_dir();

        if entry_preview.is_none() && entry_path == Some(path_str.as_str()) {
            if is_dir {
                return Err(IpcError::new(
                    IpcErrorCode::InvalidRequest,
                    "Cannot preview a directory entry.",
                ));
            }
            matched_requested = true;
            let mut buf =
                Vec::with_capacity((size as usize).min(MAX_ARCHIVE_ENTRY_PREVIEW_BYTES + 1));
            (&mut entry)
                .take((MAX_ARCHIVE_ENTRY_PREVIEW_BYTES + 1) as u64)
                .read_to_end(&mut buf)
                .map_err(|e| {
                    IpcError::new(
                        IpcErrorCode::IoError,
                        format!("Could not extract TAR entry: {e}"),
                    )
                })?;
            let preview_truncated = buf.len() > MAX_ARCHIVE_ENTRY_PREVIEW_BYTES;
            if preview_truncated {
                buf.truncate(MAX_ARCHIVE_ENTRY_PREVIEW_BYTES);
            }
            if buf.contains(&0) {
                return Err(IpcError::new(
                    IpcErrorCode::Unsupported,
                    "This archive entry appears to be binary and cannot be previewed as text.",
                ));
            }
            entry_preview = Some(ArchiveEntryPreview {
                path: path_str.clone(),
                text: String::from_utf8_lossy(&buf).into_owned(),
                byte_length: size,
                truncated: preview_truncated,
            });
        }

        total_entries += 1;
        if entries.len() < MAX_ARCHIVE_ENTRIES {
            entries.push(ArchiveEntry {
                path: path_str,
                size,
                compressed_size: None,
                is_dir,
            });
        } else {
            truncated = true;
            // Stop scanning once we have our listing and either no entry was requested or we found it.
            if entry_path.is_none() || matched_requested || total_entries >= MAX_TAR_SCAN_ENTRIES {
                break;
            }
        }
    }

    if entry_path.is_some() && !matched_requested {
        return Err(IpcError::new(
            IpcErrorCode::InvalidPath,
            "Archive entry not found.",
        ));
    }

    Ok(FilePreviewStructuredPayload::Archive {
        display_name: display_name.to_string(),
        resolved_path: resolved_path.to_string(),
        byte_length,
        format: if gzipped { "tar.gz" } else { "tar" }.to_string(),
        entries,
        total_entries,
        truncated,
        entry_preview,
    })
}

fn inspect_gzip_single(
    display_name: &str,
    resolved_path: &str,
    byte_length: u64,
    bytes: &[u8],
) -> Result<FilePreviewStructuredPayload, IpcError> {
    let mut decoder = GzDecoder::new(Cursor::new(bytes));
    let mut buf = Vec::new();
    (&mut decoder)
        .take((MAX_ARCHIVE_ENTRY_PREVIEW_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| {
            IpcError::new(
                IpcErrorCode::ParseError,
                format!("Could not decompress gzip file: {e}"),
            )
        })?;
    let truncated = buf.len() > MAX_ARCHIVE_ENTRY_PREVIEW_BYTES;
    if truncated {
        buf.truncate(MAX_ARCHIVE_ENTRY_PREVIEW_BYTES);
    }
    let inner_name = display_name
        .strip_suffix(".gz")
        .or_else(|| display_name.strip_suffix(".GZ"))
        .unwrap_or(display_name)
        .to_string();
    let entry_preview = if buf.contains(&0) {
        None
    } else {
        Some(ArchiveEntryPreview {
            path: inner_name.clone(),
            text: String::from_utf8_lossy(&buf).into_owned(),
            byte_length: buf.len() as u64,
            truncated,
        })
    };
    Ok(FilePreviewStructuredPayload::Archive {
        display_name: display_name.to_string(),
        resolved_path: resolved_path.to_string(),
        byte_length,
        format: "gz".to_string(),
        entries: vec![ArchiveEntry {
            path: inner_name,
            size: buf.len() as u64,
            compressed_size: Some(byte_length),
            is_dir: false,
        }],
        total_entries: 1,
        truncated,
        entry_preview,
    })
}

fn read_ooxml_text(
    archive: &mut zip::ZipArchive<Cursor<&[u8]>>,
    name: &str,
    remaining_budget: &mut u64,
) -> Result<Option<String>, IpcError> {
    if *remaining_budget == 0 {
        return Err(IpcError::new(
            IpcErrorCode::Unsupported,
            "Office document XML size exceeds inline inspection budget.",
        ));
    }
    let mut entry = match archive.by_name(name) {
        Ok(entry) => entry,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(e) => {
            return Err(IpcError::new(
                IpcErrorCode::ParseError,
                format!("Could not read OOXML entry {name}: {e}"),
            ))
        }
    };
    let cap = MAX_OOXML_ENTRY_BYTES.min(*remaining_budget);
    let mut buf = Vec::new();
    (&mut entry)
        .take(cap + 1)
        .read_to_end(&mut buf)
        .map_err(|e| {
            IpcError::new(
                IpcErrorCode::ParseError,
                format!("Could not extract OOXML entry {name}: {e}"),
            )
        })?;
    if buf.len() as u64 > cap {
        return Err(IpcError::new(
            IpcErrorCode::Unsupported,
            format!("OOXML member {name} exceeds inline inspection limit."),
        ));
    }
    *remaining_budget = remaining_budget.saturating_sub(buf.len() as u64);
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

fn normalize_ooxml_target(base_dir: &str, target: &str) -> Option<String> {
    let normalized = target.replace('\\', "/");
    let mut parts: Vec<&str> = if let Some(abs) = normalized.strip_prefix('/') {
        abs.split('/').collect()
    } else {
        let mut v: Vec<&str> = base_dir.split('/').filter(|s| !s.is_empty()).collect();
        v.extend(normalized.split('/'));
        v
    };
    let mut stack: Vec<&str> = Vec::new();
    for seg in parts.drain(..) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            stack.pop()?;
        } else {
            stack.push(seg);
        }
    }
    if stack.is_empty() {
        None
    } else {
        Some(stack.join("/"))
    }
}

fn excel_col_index(cell_ref: &str) -> Option<usize> {
    let mut col = 0usize;
    let mut seen = false;
    for b in cell_ref.bytes() {
        if b.is_ascii_alphabetic() {
            seen = true;
            col = col
                .checked_mul(26)?
                .checked_add((b.to_ascii_uppercase() - b'A') as usize + 1)?;
        } else {
            break;
        }
    }
    if seen && col > 0 {
        Some(col - 1)
    } else {
        None
    }
}

fn is_tag(node: roxmltree::Node<'_, '_>, local: &str) -> bool {
    node.is_element() && node.tag_name().name() == local
}

fn collect_xml_text(node: roxmltree::Node<'_, '_>, out: &mut String) {
    if node.is_text() {
        if let Some(t) = node.text() {
            out.push_str(t);
        }
        return;
    }
    for child in node.children() {
        collect_xml_text(child, out);
    }
}

fn inspect_xlsx(
    display_name: &str,
    resolved_path: &str,
    byte_length: u64,
    bytes: &[u8],
) -> Result<FilePreviewStructuredPayload, IpcError> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| {
        IpcError::new(
            IpcErrorCode::ParseError,
            format!("Could not read Excel workbook: {e}"),
        )
    })?;
    let mut budget = MAX_OOXML_TOTAL_XML_BYTES;

    // 1. Shared strings table (optional).
    let mut shared_strings: Vec<String> = Vec::new();
    if let Some(ss_xml) = read_ooxml_text(&mut archive, "xl/sharedStrings.xml", &mut budget)? {
        if let Ok(doc) = roxmltree::Document::parse(&ss_xml) {
            for si in doc.descendants().filter(|n| is_tag(*n, "si")) {
                let mut text = String::new();
                for t in si.descendants().filter(|n| is_tag(*n, "t")) {
                    if let Some(s) = t.text() {
                        text.push_str(s);
                    }
                }
                shared_strings.push(text);
            }
        }
    }

    // 2. Workbook relationships: rId -> normalized archive path relative to `xl/`.
    let mut rels: HashMap<String, String> = HashMap::new();
    if let Some(rels_xml) =
        read_ooxml_text(&mut archive, "xl/_rels/workbook.xml.rels", &mut budget)?
    {
        if let Ok(doc) = roxmltree::Document::parse(&rels_xml) {
            for rel in doc.descendants().filter(|n| is_tag(*n, "Relationship")) {
                if rel
                    .attribute("TargetMode")
                    .is_some_and(|m| m.eq_ignore_ascii_case("external"))
                {
                    continue;
                }
                if let (Some(id), Some(target)) = (rel.attribute("Id"), rel.attribute("Target")) {
                    if let Some(normalized) = normalize_ooxml_target("xl", target) {
                        rels.insert(id.to_string(), normalized);
                    }
                }
            }
        }
    }

    // 3. Sheet list from xl/workbook.xml.
    let mut sheet_specs: Vec<(String, String)> = Vec::new();
    if let Some(wb_xml) = read_ooxml_text(&mut archive, "xl/workbook.xml", &mut budget)? {
        let doc = roxmltree::Document::parse(&wb_xml).map_err(|e| {
            IpcError::new(
                IpcErrorCode::ParseError,
                format!("Could not parse workbook.xml: {e}"),
            )
        })?;
        for (idx, sheet) in doc
            .descendants()
            .filter(|n| is_tag(*n, "sheet"))
            .take(MAX_XLSX_SHEETS)
            .enumerate()
        {
            let name = sheet
                .attribute("name")
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("Sheet {}", idx + 1));
            let rid = sheet
                .attributes()
                .find(|a| {
                    a.name() == "id"
                        && a.namespace()
                            .is_some_and(|ns| ns.ends_with("/relationships"))
                })
                .or_else(|| sheet.attributes().find(|a| a.name() == "id"))
                .map(|a| a.value());
            let target = rid
                .and_then(|id| rels.get(id).cloned())
                .unwrap_or_else(|| format!("xl/worksheets/sheet{}.xml", idx + 1));
            sheet_specs.push((name, target));
        }
    }

    if sheet_specs.is_empty() {
        sheet_specs.push((
            "Sheet 1".to_string(),
            "xl/worksheets/sheet1.xml".to_string(),
        ));
    }

    let mut sheets = Vec::with_capacity(sheet_specs.len());
    for (sheet_name, target) in sheet_specs {
        let Some(xml) = read_ooxml_text(&mut archive, &target, &mut budget)? else {
            continue;
        };
        let doc = roxmltree::Document::parse(&xml).map_err(|e| {
            IpcError::new(
                IpcErrorCode::ParseError,
                format!("Could not parse worksheet {sheet_name}: {e}"),
            )
        })?;
        let mut rows: Vec<Vec<String>> = Vec::new();
        let mut truncated = false;
        let mut max_cols = 0usize;

        for row_node in doc.descendants().filter(|n| is_tag(*n, "row")) {
            if rows.len() >= MAX_XLSX_ROWS {
                truncated = true;
                break;
            }
            let mut row: Vec<String> = Vec::new();
            let mut next_col = 0usize;
            for cell in row_node.children().filter(|n| is_tag(*n, "c")) {
                let col = cell
                    .attribute("r")
                    .and_then(excel_col_index)
                    .unwrap_or(next_col);
                if col >= MAX_XLSX_COLS {
                    continue;
                }
                while row.len() <= col {
                    row.push(String::new());
                }
                next_col = col + 1;
                let cell_type = cell.attribute("t").unwrap_or("");
                let value = match cell_type {
                    "s" => cell
                        .children()
                        .find(|n| is_tag(*n, "v"))
                        .and_then(|v| v.text())
                        .and_then(|s| s.trim().parse::<usize>().ok())
                        .and_then(|idx| shared_strings.get(idx))
                        .cloned()
                        .unwrap_or_default(),
                    "inlineStr" => {
                        let mut text = String::new();
                        for is_node in cell.children().filter(|n| is_tag(*n, "is")) {
                            collect_xml_text(is_node, &mut text);
                        }
                        text
                    }
                    "b" => match cell
                        .children()
                        .find(|n| is_tag(*n, "v"))
                        .and_then(|v| v.text())
                        .map(str::trim)
                    {
                        Some("1") => "TRUE".to_string(),
                        Some("0") => "FALSE".to_string(),
                        _ => String::new(),
                    },
                    _ => cell
                        .children()
                        .find(|n| is_tag(*n, "v"))
                        .and_then(|v| v.text())
                        .map(|s| s.to_string())
                        .unwrap_or_default(),
                };
                row[col] = value;
            }
            max_cols = max_cols.max(row.len());
            rows.push(row);
        }

        for row in &mut rows {
            if row.len() < max_cols {
                row.resize(max_cols, String::new());
            }
        }

        sheets.push(OfficeSheet {
            name: sheet_name,
            rows,
            truncated,
        });
    }

    Ok(FilePreviewStructuredPayload::Spreadsheet {
        display_name: display_name.to_string(),
        resolved_path: resolved_path.to_string(),
        byte_length,
        sheets,
    })
}

fn extract_docx_paragraph(node: roxmltree::Node<'_, '_>) -> Option<OfficeDocBlock> {
    let mut text = String::new();
    for desc in node.descendants() {
        if is_tag(desc, "t") {
            if let Some(s) = desc.text() {
                text.push_str(s);
            }
        } else if is_tag(desc, "tab") {
            text.push('\t');
        } else if is_tag(desc, "br") || is_tag(desc, "cr") {
            text.push('\n');
        }
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }

    let ppr = node.children().find(|n| is_tag(*n, "pPr"));
    let style = ppr
        .and_then(|p| p.children().find(|n| is_tag(*n, "pStyle")))
        .and_then(|s| s.attributes().find(|a| a.name() == "val"))
        .map(|a| a.value().to_ascii_lowercase());
    let has_num = ppr
        .and_then(|p| p.children().find(|n| is_tag(*n, "numPr")))
        .is_some();

    if let Some(ref st) = style {
        if st == "title" {
            return Some(OfficeDocBlock::Heading {
                level: 1,
                text: trimmed.to_string(),
            });
        }
        if st == "subtitle" {
            return Some(OfficeDocBlock::Heading {
                level: 2,
                text: trimmed.to_string(),
            });
        }
        if let Some(rest) = st.strip_prefix("heading") {
            if let Ok(level) = rest.trim().parse::<u8>() {
                return Some(OfficeDocBlock::Heading {
                    level: level.clamp(1, 6),
                    text: trimmed.to_string(),
                });
            }
        }
    }

    if has_num {
        return Some(OfficeDocBlock::ListItem {
            text: trimmed.to_string(),
        });
    }

    Some(OfficeDocBlock::Paragraph {
        text: trimmed.to_string(),
    })
}

fn inspect_docx(
    display_name: &str,
    resolved_path: &str,
    byte_length: u64,
    bytes: &[u8],
) -> Result<FilePreviewStructuredPayload, IpcError> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| {
        IpcError::new(
            IpcErrorCode::ParseError,
            format!("Could not read Word document: {e}"),
        )
    })?;
    let mut budget = MAX_OOXML_TOTAL_XML_BYTES;
    let Some(xml) = read_ooxml_text(&mut archive, "word/document.xml", &mut budget)? else {
        return Err(IpcError::new(
            IpcErrorCode::ParseError,
            "Word document is missing word/document.xml.",
        ));
    };
    let doc = roxmltree::Document::parse(&xml).map_err(|e| {
        IpcError::new(
            IpcErrorCode::ParseError,
            format!("Could not parse word/document.xml: {e}"),
        )
    })?;

    let mut blocks = Vec::new();
    let mut truncated = false;
    if let Some(body) = doc.descendants().find(|n| is_tag(*n, "body")) {
        for child in body.children() {
            if blocks.len() >= MAX_DOCX_BLOCKS {
                truncated = true;
                break;
            }
            if is_tag(child, "p") {
                if let Some(block) = extract_docx_paragraph(child) {
                    blocks.push(block);
                }
            } else if is_tag(child, "tbl") {
                let mut rows = Vec::new();
                for tr in child.children().filter(|n| is_tag(*n, "tr")) {
                    if rows.len() >= MAX_DOCX_TABLE_ROWS {
                        truncated = true;
                        break;
                    }
                    let mut cells = Vec::new();
                    for tc in tr
                        .children()
                        .filter(|n| is_tag(*n, "tc"))
                        .take(MAX_DOCX_TABLE_COLS)
                    {
                        let mut cell_parts = Vec::new();
                        for p in tc.children().filter(|n| is_tag(*n, "p")) {
                            let mut t = String::new();
                            for desc in p.descendants() {
                                if is_tag(desc, "t") {
                                    if let Some(s) = desc.text() {
                                        t.push_str(s);
                                    }
                                }
                            }
                            if !t.trim().is_empty() {
                                cell_parts.push(t.trim().to_string());
                            }
                        }
                        cells.push(cell_parts.join("\n"));
                    }
                    if !cells.is_empty() {
                        rows.push(cells);
                    }
                }
                if !rows.is_empty() {
                    blocks.push(OfficeDocBlock::Table { rows });
                }
            }
        }
    }

    Ok(FilePreviewStructuredPayload::Document {
        display_name: display_name.to_string(),
        resolved_path: resolved_path.to_string(),
        byte_length,
        blocks,
        truncated,
    })
}

fn inspect_pptx(
    display_name: &str,
    resolved_path: &str,
    byte_length: u64,
    bytes: &[u8],
) -> Result<FilePreviewStructuredPayload, IpcError> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| {
        IpcError::new(
            IpcErrorCode::ParseError,
            format!("Could not read PowerPoint presentation: {e}"),
        )
    })?;
    let mut budget = MAX_OOXML_TOTAL_XML_BYTES;

    let mut slide_entries: Vec<(usize, String)> = Vec::new();
    for i in 0..archive.len() {
        let Ok(entry) = archive.by_index_raw(i) else {
            continue;
        };
        let name = entry.name();
        if let Some(rest) = name.strip_prefix("ppt/slides/slide") {
            if let Some(num_str) = rest.strip_suffix(".xml") {
                if let Ok(num) = num_str.parse::<usize>() {
                    slide_entries.push((num, name.to_string()));
                }
            }
        }
    }
    slide_entries.sort_by_key(|(num, _)| *num);
    let mut truncated = slide_entries.len() > MAX_PPTX_SLIDES;
    slide_entries.truncate(MAX_PPTX_SLIDES);

    let mut slides = Vec::with_capacity(slide_entries.len());
    for (num, entry_name) in slide_entries {
        if budget == 0 {
            truncated = true;
            break;
        }
        let Some(xml) = read_ooxml_text(&mut archive, &entry_name, &mut budget)? else {
            continue;
        };
        let Ok(doc) = roxmltree::Document::parse(&xml) else {
            continue;
        };
        let mut paragraphs = Vec::new();
        for p in doc.descendants().filter(|n| is_tag(*n, "p")) {
            let mut text = String::new();
            for desc in p.descendants() {
                if is_tag(desc, "t") {
                    if let Some(s) = desc.text() {
                        text.push_str(s);
                    }
                } else if is_tag(desc, "br") {
                    text.push('\n');
                }
            }
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                paragraphs.push(trimmed.to_string());
            }
        }
        let title = if !paragraphs.is_empty() {
            Some(paragraphs.remove(0))
        } else {
            None
        };
        slides.push(OfficeSlide {
            index: num,
            title,
            paragraphs,
        });
    }

    Ok(FilePreviewStructuredPayload::Presentation {
        display_name: display_name.to_string(),
        resolved_path: resolved_path.to_string(),
        byte_length,
        slides,
        truncated,
    })
}

/// Safely resolves a relative asset `chain` anchored inside `remote_document_path`'s parent
/// directory (POSIX, home-relative `~/`, Windows drive, or Windows UNC) and returns
/// `(resolved_remote_path, allowlisted_media_type)`. Refuses URL schemes, colons, absolute
/// paths, directory escapes above the document's parent directory, control bytes, sensitive
/// paths, and non-asset extensions.
pub fn resolve_remote_asset_path(
    remote_document_path: &str,
    chain: &[String],
) -> Result<(String, &'static str), IpcError> {
    if chain.is_empty() || chain.len() > MAX_CHAIN {
        return Err(IpcError::new(
            IpcErrorCode::InvalidRequest,
            "Invalid document asset reference chain",
        ));
    }

    let is_windows = remote_document_path.contains('\\')
        || (remote_document_path.len() >= 2
            && remote_document_path.as_bytes()[0].is_ascii_alphabetic()
            && remote_document_path.as_bytes()[1] == b':');
    let sep = if is_windows { '\\' } else { '/' };

    let normalized_doc = remote_document_path.replace('\\', "/");
    let (prefix, rest): (String, &str) = if let Some(unc_rest) = normalized_doc.strip_prefix("//") {
        // Windows UNC path: `//server/share/...` — lock `//server/share` as root prefix.
        let mut parts = unc_rest.splitn(3, '/');
        let server = parts.next().unwrap_or("");
        let share = parts.next().unwrap_or("");
        let tail = parts.next().unwrap_or("");
        if server.is_empty() || share.is_empty() {
            return Err(IpcError::new(
                IpcErrorCode::InvalidPath,
                "Invalid UNC remote document path",
            ));
        }
        (format!("//{server}/{share}"), tail)
    } else if is_windows
        && normalized_doc.len() >= 2
        && normalized_doc.as_bytes()[0].is_ascii_alphabetic()
        && normalized_doc.as_bytes()[1] == b':'
    {
        (normalized_doc[..2].to_string(), &normalized_doc[2..])
    } else if let Some(home_rest) = normalized_doc.strip_prefix("~/") {
        ("~".to_string(), home_rest)
    } else if normalized_doc == "~" {
        ("~".to_string(), "")
    } else if normalized_doc.starts_with('/') {
        ("/".to_string(), &normalized_doc[1..])
    } else {
        (String::new(), normalized_doc.as_str())
    };

    let mut stack: Vec<String> = rest
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .map(ToOwned::to_owned)
        .collect();
    // Pop the document filename to anchor at its parent directory.
    if !stack.is_empty() {
        stack.pop();
    }
    // Enforce containment inside the document's parent directory (matching local preview_assets).
    let doc_dir_depth = stack.len();

    for (idx, raw_hop) in chain.iter().enumerate() {
        let trimmed = raw_hop.trim();
        let without_query = trimmed.split(['?', '#']).next().unwrap_or("");
        let decoded = percent_decoded(without_query).unwrap_or_else(|| without_query.to_string());
        if decoded.is_empty() || decoded.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n') {
            return Err(IpcError::new(
                IpcErrorCode::InvalidPath,
                "Invalid remote asset path",
            ));
        }
        // Reject URL schemes, NTFS alternate data streams (`:stream`), and drive prefixes.
        if decoded.contains(':') {
            return Err(IpcError::new(
                IpcErrorCode::InvalidPath,
                "Absolute or URL remote asset paths are not permitted",
            ));
        }
        let hop_norm = decoded.replace('\\', "/");
        if hop_norm.starts_with('/') {
            return Err(IpcError::new(
                IpcErrorCode::InvalidPath,
                "Absolute remote asset paths are not permitted",
            ));
        }

        // For nested hops (e.g. CSS -> image), step into the previous asset's parent directory.
        if idx > 0 && stack.len() > doc_dir_depth {
            stack.pop();
        }

        for seg in hop_norm.split('/') {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg == ".." {
                if stack.len() <= doc_dir_depth {
                    return Err(IpcError::new(
                        IpcErrorCode::InvalidPath,
                        "Remote asset path escapes document directory",
                    ));
                }
                stack.pop();
            } else {
                stack.push(seg.to_string());
            }
        }
    }

    if stack.len() <= doc_dir_depth {
        return Err(IpcError::new(
            IpcErrorCode::InvalidPath,
            "Remote asset path does not name a file",
        ));
    }

    let joined_posix = if prefix == "/" {
        format!("/{}", stack.join("/"))
    } else if !prefix.is_empty() {
        format!("{prefix}/{}", stack.join("/"))
    } else {
        stack.join("/")
    };

    let candidate_path = PathBuf::from(&joined_posix);
    if is_sensitive_path(&candidate_path) {
        return Err(IpcError::new(
            IpcErrorCode::Unsupported,
            "Sensitive remote asset paths cannot be read",
        ));
    }
    let media_type = asset_media_type(&candidate_path).ok_or_else(|| {
        IpcError::new(
            IpcErrorCode::Unsupported,
            "This remote asset type cannot be loaded inline",
        )
    })?;

    let final_path = if is_windows {
        joined_posix.replace('/', &sep.to_string())
    } else {
        joined_posix
    };
    Ok((final_path, media_type))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn text_slice_reads_head_tail_and_utf8_boundaries_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.log");
        let body = format!("header\n{}\ntail-end", "한글로그라인\n".repeat(400));
        std::fs::write(&path, &body).unwrap();

        let head =
            read_text_slice_local(&path, FilePreviewSliceMode::Head, None, Some(4096)).unwrap();
        assert_eq!(head.byte_offset, 0);
        assert!(head.text.starts_with("header\n"));
        assert!(!head.has_more_before);
        assert!(head.has_more_after);
        assert!(!head.text.contains('\u{FFFD}'));

        let tail =
            read_text_slice_local(&path, FilePreviewSliceMode::Tail, None, Some(4096)).unwrap();
        assert!(tail.text.ends_with("tail-end"));
        assert!(tail.has_more_before);
        assert!(!tail.has_more_after);
        assert!(!tail.text.contains('\u{FFFD}'));

        // Every single mid-character offset/window cut on 3-byte UTF-8 text must avoid U+FFFD.
        let sample = "가나다라마바사아자차카타파하".as_bytes();
        for start in 0..sample.len() {
            for len in 1..=(sample.len() - start) {
                let resp = build_text_slice_response(
                    "sample.log".into(),
                    "/tmp/sample.log".into(),
                    sample.len() as u64,
                    start as u64,
                    &sample[start..start + len],
                    None,
                );
                assert!(
                    !resp.text.contains('\u{FFFD}'),
                    "corrupted UTF-8 at start={start}, len={len}: {:?}",
                    resp.text
                );
            }
        }
    }

    #[test]
    fn zip_archive_lists_entries_and_previews_text_member() {
        let mut buf = Vec::new();
        {
            let mut writer = zip::ZipWriter::new(Cursor::new(&mut buf));
            let opts = zip::write::SimpleFileOptions::default();
            writer.start_file("dir/hello.txt", opts).unwrap();
            writer.write_all(b"hello inside zip").unwrap();
            writer.finish().unwrap();
        }
        let parsed =
            inspect_structured_bytes("bundle.zip", "/tmp/bundle.zip", &buf, Some("dir/hello.txt"))
                .unwrap();
        match parsed {
            FilePreviewStructuredPayload::Archive {
                format,
                entries,
                entry_preview,
                ..
            } => {
                assert_eq!(format, "zip");
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].path, "dir/hello.txt");
                assert_eq!(entry_preview.unwrap().text, "hello inside zip");
            }
            other => panic!("unexpected payload: {other:?}"),
        }
    }

    #[test]
    fn xlsx_docx_and_pptx_parse_namespaced_ooxml_structures() {
        // Real default-namespaced XLSX with `./worksheets/sheet1.xml` relationship target.
        let mut xlsx = Vec::new();
        {
            let mut w = zip::ZipWriter::new(Cursor::new(&mut xlsx));
            let opts = zip::write::SimpleFileOptions::default();
            w.start_file("xl/workbook.xml", opts).unwrap();
            w.write_all(br#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Sales" r:id="rId1"/></sheets></workbook>"#).unwrap();
            w.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
            w.write_all(br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Target="./worksheets/sheet1.xml"/></Relationships>"#).unwrap();
            w.start_file("xl/sharedStrings.xml", opts).unwrap();
            w.write_all(br#"<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><si><t>Item</t></si><si><t>Widget</t></si></sst>"#).unwrap();
            w.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
            w.write_all(br#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row><c r="A1" t="s"><v>0</v></c><c r="B1"><v>42</v></c></row><row><c r="A2" t="s"><v>1</v></c><c r="B2"><v>99</v></c></row></sheetData></worksheet>"#).unwrap();
            w.finish().unwrap();
        }
        match inspect_structured_bytes("report.xlsx", "/tmp/report.xlsx", &xlsx, None).unwrap() {
            FilePreviewStructuredPayload::Spreadsheet { sheets, .. } => {
                assert_eq!(sheets.len(), 1);
                assert_eq!(sheets[0].name, "Sales");
                assert_eq!(sheets[0].rows[0], vec!["Item", "42"]);
                assert_eq!(sheets[0].rows[1], vec!["Widget", "99"]);
            }
            other => panic!("unexpected xlsx payload: {other:?}"),
        }

        // Minimal DOCX
        let mut docx = Vec::new();
        {
            let mut w = zip::ZipWriter::new(Cursor::new(&mut docx));
            let opts = zip::write::SimpleFileOptions::default();
            w.start_file("word/document.xml", opts).unwrap();
            w.write_all(br#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Spec</w:t></w:r></w:p><w:p><w:r><w:t>Body text</w:t></w:r></w:p></w:body></w:document>"#).unwrap();
            w.finish().unwrap();
        }
        match inspect_structured_bytes("spec.docx", "/tmp/spec.docx", &docx, None).unwrap() {
            FilePreviewStructuredPayload::Document { blocks, .. } => {
                assert_eq!(blocks.len(), 2);
                assert_eq!(
                    blocks[0],
                    OfficeDocBlock::Heading {
                        level: 1,
                        text: "Spec".to_string()
                    }
                );
                assert_eq!(
                    blocks[1],
                    OfficeDocBlock::Paragraph {
                        text: "Body text".to_string()
                    }
                );
            }
            other => panic!("unexpected docx payload: {other:?}"),
        }

        // Minimal PPTX
        let mut pptx = Vec::new();
        {
            let mut w = zip::ZipWriter::new(Cursor::new(&mut pptx));
            let opts = zip::write::SimpleFileOptions::default();
            w.start_file("ppt/slides/slide1.xml", opts).unwrap();
            w.write_all(br#"<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>Kickoff</a:t></a:r></a:p><a:p><a:r><a:t>Agenda item</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#).unwrap();
            w.finish().unwrap();
        }
        match inspect_structured_bytes("deck.pptx", "/tmp/deck.pptx", &pptx, None).unwrap() {
            FilePreviewStructuredPayload::Presentation { slides, .. } => {
                assert_eq!(slides.len(), 1);
                assert_eq!(slides[0].title.as_deref(), Some("Kickoff"));
                assert_eq!(slides[0].paragraphs, vec!["Agenda item"]);
            }
            other => panic!("unexpected pptx payload: {other:?}"),
        }
    }

    #[test]
    fn remote_asset_resolution_enforces_containment_unc_home_and_secrets() {
        let (path, mime) =
            resolve_remote_asset_path("/srv/docs/readme.md", &["./img/hero.png".to_string()])
                .unwrap();
        assert_eq!(path, "/srv/docs/img/hero.png");
        assert_eq!(mime, "image/png");

        let (nested, css_img) = resolve_remote_asset_path(
            "/srv/site/index.html",
            &["assets/app.css".to_string(), "../img/bg.webp".to_string()],
        )
        .unwrap();
        assert_eq!(nested, "/srv/site/img/bg.webp");
        assert_eq!(css_img, "image/webp");

        // UNC and home-relative documents stay anchored with intact prefixes.
        let (unc, _) =
            resolve_remote_asset_path(r"\\filesrv\share\docs\readme.md", &["pic.png".to_string()])
                .unwrap();
        assert_eq!(unc, r"\\filesrv\share\docs\pic.png");

        let (home, _) =
            resolve_remote_asset_path("~/docs/readme.md", &["pic.png".to_string()]).unwrap();
        assert_eq!(home, "~/docs/pic.png");

        // Escapes above document directory, schemes, colons, absolute paths, and secrets are rejected.
        assert!(
            resolve_remote_asset_path("/srv/docs/readme.md", &["../secret.png".to_string()])
                .is_err()
        );
        assert!(
            resolve_remote_asset_path("~/docs/readme.md", &["../../secret.png".to_string()])
                .is_err()
        );
        assert!(
            resolve_remote_asset_path("/srv/docs/readme.md", &[":stream.png".to_string()]).is_err()
        );
        assert!(
            resolve_remote_asset_path("/srv/docs/readme.md", &["/etc/passwd".to_string()]).is_err()
        );
        assert!(resolve_remote_asset_path(
            "/srv/docs/readme.md",
            &["https://evil/a.png".to_string()]
        )
        .is_err());
        assert!(
            resolve_remote_asset_path("/srv/docs/readme.md", &[".ssh/id.png".to_string()]).is_err()
        );
        assert!(
            resolve_remote_asset_path("/srv/docs/readme.md", &["notes.txt".to_string()]).is_err()
        );
    }
}
