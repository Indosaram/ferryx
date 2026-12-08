//! Installs the supervisor runtime (the pinned mhc release and the bun its eval kernel needs) on
//! demand, so Ferryx ships without it. Hub setup calls [`ensure`] when neither
//! `FERRYX_HUB_MHC_BIN`, a bundled mhc nor an installed one exists; a hub whose unified intake is
//! open and that resolves no mhc at all runs it once in the background at start.
//!
//! It verifies exactly what `scripts/fetch-mhc.mjs` verifies for a bundled payload:
//! - mhc (`Indosaram/mhc`): the pinned sha256 AND the release's minisign signature with the
//!   pinned public key, whose trusted comment must name the pinned version; then every
//!   executable the release manifest lists against its recorded sha256.
//! - bun (`oven-sh/bun`): the pinned sha256 AND the line of the release's `SHASUMS256.txt`.
//!
//! Everything is downloaded and unpacked in `<root>/.staging-<triple>-<uuid>` and the finished
//! `<triple>/{mhc,bun,fetch.json}` is renamed into place, so a failed or cut-off install leaves
//! nothing behind. `<root>` is `<home>/.ferryx/hub/runtime/mhc`
//! ([`ferryx_hub::meta::supervisor::installed_mhc_dir`]); the layout and `fetch.json` stamp are
//! the bundle's, so the hub resolves it with the same `bundled_mhc_in`/`bundled_bun_dir`.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

/// The pin `scripts/fetch-mhc.mjs` uses for bundled builds.
const PIN_JSON: &str = include_str!("../resources/mhc/pin.json");
pub const GITHUB: &str = "https://github.com";
/// The setup and status code of a failed install.
pub const MHC_INSTALL_FAILED: &str = "MHC_INSTALL_FAILED";
const STAMP: &str = "fetch.json";
const STAGING_PREFIX: &str = ".staging-";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const READ_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pin {
    pub schema_version: u32,
    pub mhc: MhcPin,
    pub bun: BunPin,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MhcPin {
    pub repo: String,
    pub tag: String,
    pub public_key: String,
    pub assets: BTreeMap<String, Asset>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BunPin {
    pub repo: String,
    pub tag: String,
    pub assets: BTreeMap<String, Asset>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Asset {
    pub name: String,
    pub sha256: String,
}

/// The `fetch.json` stamp, field for field (and in order) what `fetch-mhc.mjs` writes.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
    mhc: StampPart,
    bun: StampPart,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct StampPart {
    tag: String,
    asset: String,
    sha256: String,
}

/// Why the runtime was not installed. Every variant is reported as [`MHC_INSTALL_FAILED`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MhcInstallError {
    #[error("no pinned mhc and bun release for {0}")]
    Unsupported(String),
    #[error("{asset}: download failed: {detail}")]
    Download { asset: String, detail: String },
    #[error("{asset}: sha256 {actual} does not match the pinned {expected}")]
    Checksum { asset: String, actual: String, expected: String },
    #[error("{asset}: minisign signature is not valid: {detail}")]
    Signature { asset: String, detail: String },
    #[error("{asset}: signed trusted comment \"{comment}\" does not name mhc {version}")]
    TrustedComment { asset: String, comment: String, version: String },
    #[error("{asset}: {detail}")]
    Shasums { asset: String, detail: String },
    #[error("archive: {0}")]
    Archive(String),
    #[error("{0}")]
    Io(String),
}

impl From<std::io::Error> for MhcInstallError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

/// What [`ensure`] found or did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ensured {
    /// `FERRYX_HUB_MHC_BIN` or a bundled mhc is used; nothing was installed.
    Present,
    /// The pinned runtime was already installed and verified (its stamp matches).
    Current(PathBuf),
    /// The pinned runtime was downloaded, verified and installed now.
    Installed(PathBuf),
}

pub fn pin() -> Pin {
    serde_json::from_str(PIN_JSON).expect("resources/mhc/pin.json is valid")
}

fn exe_name(triple: &str, name: &str) -> String {
    if triple.contains("windows") {
        format!("{name}.exe")
    } else {
        name.to_owned()
    }
}

/// `<root>/<triple>/mhc/mhc[.exe]` once installed.
pub fn installed_binary(root: &Path, triple: &str) -> PathBuf {
    root.join(triple).join("mhc").join(exe_name(triple, "mhc"))
}

fn expected_stamp(pin: &Pin, triple: &str) -> Option<Stamp> {
    let (mhc, bun) = (pin.mhc.assets.get(triple)?, pin.bun.assets.get(triple)?);
    Some(Stamp {
        mhc: StampPart { tag: pin.mhc.tag.clone(), asset: mhc.name.clone(), sha256: mhc.sha256.clone() },
        bun: StampPart { tag: pin.bun.tag.clone(), asset: bun.name.clone(), sha256: bun.sha256.clone() },
    })
}

/// True when `<root>/<triple>` holds exactly the pinned, previously verified install.
pub fn is_current(root: &Path, triple: &str, pin: &Pin) -> bool {
    let dir = root.join(triple);
    if !installed_binary(root, triple).is_file()
        || !dir.join("bun").join(exe_name(triple, "bun")).is_file()
        || !dir.join("mhc").join("manifest.json").is_file()
    {
        return false;
    }
    let stamp = std::fs::read_to_string(dir.join(STAMP))
        .ok()
        .and_then(|text| serde_json::from_str::<Stamp>(&text).ok());
    stamp.is_some() && stamp == expected_stamp(pin, triple)
}

static ENSURE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Makes sure the hub has an mhc of its own: `FERRYX_HUB_MHC_BIN` or a bundled mhc, else the
/// pinned runtime under [`ferryx_hub::meta::supervisor::installed_mhc_dir`], installed now when
/// it is missing or stale. One install runs at a time per process.
pub async fn ensure() -> Result<Ensured, MhcInstallError> {
    let _one = ENSURE.lock().await;
    let present = tokio::task::spawn_blocking(|| {
        ferryx_hub::meta::supervisor::find_mhc_bin(
            ferryx_hub::hub_env::var("FERRYX_HUB_MHC_BIN").ok(),
            std::env::current_exe().ok().as_deref(),
            None,
        )
        .is_some()
    })
    .await
    .map_err(|error| MhcInstallError::Io(format!("blocking task failed: {error}")))?;
    if present {
        return Ok(Ensured::Present);
    }
    let root = ferryx_hub::meta::supervisor::installed_mhc_dir()
        .ok_or_else(|| MhcInstallError::Io("neither HOME nor USERPROFILE names a home directory".into()))?;
    let client = crate::browser::engine_install::http_client(CONNECT_TIMEOUT, READ_TIMEOUT)
        .map_err(|error| MhcInstallError::Io(format!("http client: {error}")))?;
    ensure_in(&client, &root, &pin(), ferryx_hub::meta::supervisor::host_triple(), GITHUB).await
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, MhcInstallError> + Send + 'static,
) -> Result<T, MhcInstallError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| MhcInstallError::Io(format!("blocking task failed: {error}")))?
}

fn release_url(base: &str, repo: &str, tag: &str, name: &str) -> String {
    format!("{}/{repo}/releases/download/{tag}/{name}", base.trim_end_matches('/'))
}

/// [`ensure`] for an explicit install root, pin, triple and release host.
pub async fn ensure_in(
    client: &reqwest::Client,
    root: &Path,
    pin: &Pin,
    triple: &str,
    base: &str,
) -> Result<Ensured, MhcInstallError> {
    let (Some(mhc), Some(bun)) = (pin.mhc.assets.get(triple).cloned(), pin.bun.assets.get(triple).cloned()) else {
        return Err(MhcInstallError::Unsupported(triple.to_owned()));
    };
    let current = {
        let (root, pin, triple) = (root.to_path_buf(), pin.clone(), triple.to_owned());
        blocking(move || Ok(is_current(&root, &triple, &pin))).await?
    };
    if current {
        return Ok(Ensured::Current(installed_binary(root, triple)));
    }
    let staging = {
        let (root, triple) = (root.to_path_buf(), triple.to_owned());
        blocking(move || {
            std::fs::create_dir_all(&root)?;
            remove_stale_staging(&root);
            let staging = root.join(format!("{STAGING_PREFIX}{triple}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&staging)?;
            Ok(staging)
        })
        .await?
    };
    let result = async {
        let mhc_archive = staging.join(&mhc.name);
        download_to(client, &release_url(base, &pin.mhc.repo, &pin.mhc.tag, &mhc.name), &mhc_archive, &mhc.name).await?;
        let signature_name = format!("{}.minisig", mhc.name);
        let signature = download_text(client, &release_url(base, &pin.mhc.repo, &pin.mhc.tag, &signature_name), &signature_name).await?;
        let bun_archive = staging.join(&bun.name);
        download_to(client, &release_url(base, &pin.bun.repo, &pin.bun.tag, &bun.name), &bun_archive, &bun.name).await?;
        let shasums = download_text(client, &release_url(base, &pin.bun.repo, &pin.bun.tag, "SHASUMS256.txt"), "SHASUMS256.txt").await?;
        let (root, staging, pin, triple) = (root.to_path_buf(), staging.clone(), pin.clone(), triple.to_owned());
        blocking(move || {
            verify_mhc_archive(&std::fs::read(&mhc_archive)?, &signature, &pin, &triple)?;
            verify_bun_archive(&file_sha256(&bun_archive)?, &shasums, &pin, &triple)?;
            install_from(&staging, &mhc_archive, &bun_archive, &root, &pin, &triple)
        })
        .await
    }
    .await;
    let (cleanup_root, cleanup_staging) = (root.to_path_buf(), staging);
    blocking(move || {
        if let Err(error) = std::fs::remove_dir_all(&cleanup_staging) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(dir = %cleanup_staging.display(), %error, "mhc install staging dir was not removed");
            }
        }
        // A root that only ever held this failed attempt goes too; a populated one stays.
        let _ = std::fs::remove_dir(&cleanup_root);
        Ok(())
    })
    .await?;
    result.map(Ensured::Installed)
}

/// Staging dirs a crashed earlier install left behind.
fn remove_stale_staging(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        if entry.file_name().to_string_lossy().starts_with(STAGING_PREFIX) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

async fn download_to(client: &reqwest::Client, url: &str, path: &Path, asset: &str) -> Result<(), MhcInstallError> {
    let failed = |detail: String| MhcInstallError::Download { asset: asset.to_owned(), detail };
    let response = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|error| failed(error.to_string()))?;
    let expected = response.content_length();
    let mut file = tokio::fs::File::create(path).await?;
    let mut received = 0u64;
    let mut body = response.bytes_stream();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|error| failed(error.to_string()))?;
        received += chunk.len() as u64;
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    if let Some(expected) = expected.filter(|expected| *expected != received) {
        return Err(failed(format!("received {received} of {expected} bytes")));
    }
    Ok(())
}

async fn download_text(client: &reqwest::Client, url: &str, asset: &str) -> Result<String, MhcInstallError> {
    let failed = |error: reqwest::Error| MhcInstallError::Download { asset: asset.to_owned(), detail: error.to_string() };
    client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(failed)?
        .text()
        .await
        .map_err(failed)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn file_sha256(path: &Path) -> Result<String, MhcInstallError> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

/// The pinned sha256, then minisign with the pinned key, then a trusted comment naming the
/// pinned version (`verifyMhcArchive` in `fetch-mhc.mjs`).
pub fn verify_mhc_archive(archive: &[u8], signature: &str, pin: &Pin, triple: &str) -> Result<(), MhcInstallError> {
    let asset = pin.mhc.assets.get(triple).ok_or_else(|| MhcInstallError::Unsupported(triple.to_owned()))?;
    let actual = hex(&Sha256::digest(archive));
    if actual != asset.sha256 {
        return Err(MhcInstallError::Checksum { asset: asset.name.clone(), actual, expected: asset.sha256.clone() });
    }
    let bad = |detail: String| MhcInstallError::Signature { asset: asset.name.clone(), detail };
    let key = minisign_verify::PublicKey::decode(pin.mhc.public_key.trim()).map_err(|error| bad(format!("pinned public key: {error}")))?;
    let signature = minisign_verify::Signature::decode(signature.trim()).map_err(|error| bad(error.to_string()))?;
    // Legacy (non-prehashed) signatures are accepted as the build-time verifier accepts them.
    key.verify(archive, &signature, true).map_err(|error| bad(error.to_string()))?;
    let version = pin.mhc.tag.trim_start_matches('v');
    let comment = signature.trusted_comment();
    if !comment.split_whitespace().any(|word| word == version) {
        return Err(MhcInstallError::TrustedComment {
            asset: asset.name.clone(),
            comment: comment.to_owned(),
            version: version.to_owned(),
        });
    }
    Ok(())
}

/// The pinned sha256 and the release's `SHASUMS256.txt` line (`verifyBunArchive`).
pub fn verify_bun_archive(actual: &str, shasums: &str, pin: &Pin, triple: &str) -> Result<(), MhcInstallError> {
    let asset = pin.bun.assets.get(triple).ok_or_else(|| MhcInstallError::Unsupported(triple.to_owned()))?;
    if actual != asset.sha256 {
        return Err(MhcInstallError::Checksum { asset: asset.name.clone(), actual: actual.to_owned(), expected: asset.sha256.clone() });
    }
    let listed = shasums.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let sum = fields.next()?;
        (fields.next()?.trim_start_matches('*') == asset.name).then(|| sum.to_ascii_lowercase())
    });
    let shasums_error = |detail: String| MhcInstallError::Shasums { asset: asset.name.clone(), detail };
    match listed {
        None => Err(shasums_error(format!("missing from {} SHASUMS256.txt", pin.bun.tag))),
        Some(sum) if sum != asset.sha256 => Err(shasums_error(format!("SHASUMS256.txt lists {sum}, pinned {}", asset.sha256))),
        Some(_) => Ok(()),
    }
}

/// Unpacks both verified archives in `staging`, checks the mhc release manifest, writes the
/// stamp and renames the finished triple dir to `<root>/<triple>`. Returns the mhc binary.
fn install_from(
    staging: &Path,
    mhc_archive: &Path,
    bun_archive: &Path,
    root: &Path,
    pin: &Pin,
    triple: &str,
) -> Result<PathBuf, MhcInstallError> {
    let mhc_extract = staging.join("mhc-extract");
    extract(mhc_archive, &mhc_extract)?;
    let bun_extract = staging.join("bun-extract");
    extract(bun_archive, &bun_extract)?;

    let out = staging.join("out");
    std::fs::create_dir_all(out.join("bun"))?;
    std::fs::rename(single_top_dir(&mhc_extract)?, out.join("mhc"))?;
    verify_mhc_manifest(&out.join("mhc"), triple)?;
    let bun_name = exe_name(triple, "bun");
    let bun = out.join("bun").join(&bun_name);
    std::fs::rename(single_top_dir(&bun_extract)?.join(&bun_name), &bun)
        .map_err(|error| MhcInstallError::Archive(format!("{}: no {bun_name}: {error}", pin.bun.tag)))?;
    make_executable(&bun)?;
    let stamp = expected_stamp(pin, triple).ok_or_else(|| MhcInstallError::Unsupported(triple.to_owned()))?;
    let text = serde_json::to_string_pretty(&stamp).map_err(|error| MhcInstallError::Io(error.to_string()))?;
    std::fs::write(out.join(STAMP), format!("{text}\n"))?;

    let target = root.join(triple);
    if target.exists() {
        std::fs::remove_dir_all(&target)?;
    }
    std::fs::rename(&out, &target)?;
    Ok(installed_binary(root, triple))
}

fn extract(archive: &Path, dest: &Path) -> Result<(), MhcInstallError> {
    let bad = |detail: String| MhcInstallError::Archive(format!("{}: {detail}", archive.display()));
    std::fs::create_dir_all(dest)?;
    let file = std::fs::File::open(archive)?;
    if archive.to_string_lossy().ends_with(".zip") {
        // Entries are confined to `dest` (enclosed names only).
        zip::ZipArchive::new(file)
            .and_then(|mut zip| zip.extract(dest))
            .map_err(|error| bad(error.to_string()))
    } else {
        // `tar` refuses entries that would land outside `dest`.
        tar::Archive::new(flate2::read::GzDecoder::new(file))
            .unpack(dest)
            .map_err(|error| bad(error.to_string()))
    }
}

/// The single top-level dir of an extracted archive.
fn single_top_dir(dir: &Path) -> Result<PathBuf, MhcInstallError> {
    let entries: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(Result::ok)
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .map(|entry| entry.path())
        .collect();
    match entries.as_slice() {
        [only] if only.is_dir() => Ok(only.clone()),
        _ => Err(MhcInstallError::Archive(format!(
            "expected one top-level folder in the archive, found {:?}",
            entries.iter().filter_map(|path| path.file_name()).collect::<Vec<_>>()
        ))),
    }
}

#[derive(Deserialize)]
struct Manifest {
    layout: Option<ManifestLayout>,
    #[serde(default)]
    executables: Vec<ManifestExecutable>,
}

#[derive(Deserialize)]
struct ManifestLayout {
    binary: Option<String>,
}

#[derive(Deserialize)]
struct ManifestExecutable {
    path: String,
    sha256: String,
}

/// Every executable the mhc release manifest lists matches its recorded sha256
/// (`verifyMhcManifest`), and the release's binary is this platform's.
fn verify_mhc_manifest(mhc_dir: &Path, triple: &str) -> Result<(), MhcInstallError> {
    let bad = |detail: String| MhcInstallError::Archive(format!("mhc manifest: {detail}"));
    let text = std::fs::read_to_string(mhc_dir.join("manifest.json")).map_err(|error| bad(error.to_string()))?;
    let manifest: Manifest = serde_json::from_str(&text).map_err(|error| bad(error.to_string()))?;
    let expected = exe_name(triple, "mhc");
    let binary = manifest.layout.and_then(|layout| layout.binary);
    if binary.as_deref() != Some(expected.as_str()) {
        return Err(bad(format!("layout.binary is {binary:?}, expected {expected:?}")));
    }
    for executable in &manifest.executables {
        let relative = Path::new(&executable.path);
        if !relative.components().all(|part| matches!(part, Component::Normal(_))) {
            return Err(bad(format!("unsafe executable path {}", executable.path)));
        }
        let file = mhc_dir.join(relative);
        let actual = file_sha256(&file)?;
        if actual != executable.sha256 {
            return Err(bad(format!("{} sha256 {actual} != {}", executable.path, executable.sha256)));
        }
        make_executable(&file)?;
    }
    if !mhc_dir.join(&expected).is_file() {
        return Err(bad(format!("the release lacks {expected}")));
    }
    Ok(())
}

fn make_executable(path: &Path) -> Result<(), MhcInstallError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use blake2::Blake2b512;
    use ed25519_dalek::{Signer, SigningKey};
    use std::collections::HashMap;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const TRIPLE: &str = "aarch64-apple-darwin";
    const KEY_ID: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn public_key(key: &SigningKey) -> String {
        let mut bytes = b"Ed".to_vec();
        bytes.extend(KEY_ID);
        bytes.extend(key.verifying_key().to_bytes());
        format!("untrusted comment: minisign public key 0807060504030201\n{}\n", b64(&bytes))
    }

    /// A prehashed (`ED`) minisign signature, as `minisign -S` makes by default.
    fn minisig(key: &SigningKey, data: &[u8], comment: &str) -> String {
        let signature = key.sign(&Blake2b512::digest(data)).to_bytes();
        let mut line = b"ED".to_vec();
        line.extend(KEY_ID);
        line.extend(signature);
        let mut global = signature.to_vec();
        global.extend(comment.as_bytes());
        format!(
            "untrusted comment: signature from minisign secret key\n{}\ntrusted comment: {comment}\n{}\n",
            b64(&line),
            b64(&key.sign(&global).to_bytes())
        )
    }

    fn sha(bytes: &[u8]) -> String {
        hex(&Sha256::digest(bytes))
    }

    /// An mhc release tarball: `mhc-test/{mhc,manifest.json,skills/SKILL.md}`.
    fn mhc_tarball() -> Vec<u8> {
        let binary = b"#!/bin/sh\necho 'mhc 2026.11.01'\n";
        let manifest = format!(
            r#"{{"layout":{{"binary":"mhc"}},"executables":[{{"path":"mhc","sha256":"{}"}}]}}"#,
            sha(binary)
        );
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
        for (path, body, mode) in [
            ("mhc-test/mhc", binary.as_slice(), 0o755),
            ("mhc-test/manifest.json", manifest.as_bytes(), 0o644),
            ("mhc-test/skills/SKILL.md", b"skill".as_slice(), 0o644),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(mode);
            header.set_cksum();
            builder.append_data(&mut header, path, body).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    fn bun_zip() -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(&mut out);
        writer
            .start_file("bun-test/bun", zip::write::SimpleFileOptions::default().unix_permissions(0o755))
            .unwrap();
        writer.write_all(b"bun").unwrap();
        writer.finish().unwrap();
        out.into_inner()
    }

    struct Release {
        key: SigningKey,
        mhc: Vec<u8>,
        bun: Vec<u8>,
    }

    impl Release {
        fn new() -> Self {
            Self { key: SigningKey::from_bytes(&[7; 32]), mhc: mhc_tarball(), bun: bun_zip() }
        }

        fn pin(&self) -> Pin {
            let asset = |name: &str, bytes: &[u8]| BTreeMap::from([(TRIPLE.to_owned(), Asset { name: name.to_owned(), sha256: sha(bytes) })]);
            Pin {
                schema_version: 1,
                mhc: MhcPin {
                    repo: "o/mhc".into(),
                    tag: "v2026.11.01".into(),
                    public_key: public_key(&self.key),
                    assets: asset("mhc-test.tar.gz", &self.mhc),
                },
                bun: BunPin { repo: "o/bun".into(), tag: "bun-v1.4.4".into(), assets: asset("bun-test.zip", &self.bun) },
            }
        }

        /// The routes of a release whose mhc is signed by `key` with `comment`.
        fn routes(&self, key: &SigningKey, comment: &str) -> HashMap<String, Route> {
            HashMap::from([
                ("/o/mhc/releases/download/v2026.11.01/mhc-test.tar.gz".to_owned(), Route::Body(self.mhc.clone())),
                (
                    "/o/mhc/releases/download/v2026.11.01/mhc-test.tar.gz.minisig".to_owned(),
                    Route::Body(minisig(key, &self.mhc, comment).into_bytes()),
                ),
                ("/o/bun/releases/download/bun-v1.4.4/bun-test.zip".to_owned(), Route::Body(self.bun.clone())),
                (
                    "/o/bun/releases/download/bun-v1.4.4/SHASUMS256.txt".to_owned(),
                    Route::Body(format!("{}  other.zip\n{}  bun-test.zip\n", sha(b"x"), sha(&self.bun)).into_bytes()),
                ),
            ])
        }

        fn good_routes(&self) -> HashMap<String, Route> {
            self.routes(&self.key, "timestamp:1700000000\tfile:mhc-test.tar.gz\tmhc 2026.11.01")
        }
    }

    #[derive(Clone)]
    enum Route {
        Body(Vec<u8>),
        /// Announces `declared` bytes, sends `sent` and closes the connection.
        CutOff { declared: usize, sent: Vec<u8> },
    }

    struct Fixture {
        base: String,
        hits: Arc<AtomicUsize>,
        server: tokio::task::JoinHandle<()>,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    /// A local HTTP/1.1 release host serving `routes` (404 for anything else).
    async fn serve(routes: HashMap<String, Route>) -> Fixture {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let (routes, counter) = (Arc::new(routes), Arc::clone(&hits));
        let server = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else { return };
                let (routes, counter) = (Arc::clone(&routes), Arc::clone(&counter));
                tokio::spawn(async move {
                    let mut reader = BufReader::new(socket);
                    let mut request_line = String::new();
                    if reader.read_line(&mut request_line).await.is_err() {
                        return;
                    }
                    loop {
                        let mut line = String::new();
                        match reader.read_line(&mut line).await {
                            Ok(0) | Err(_) => return,
                            Ok(_) if line == "\r\n" => break,
                            Ok(_) => {}
                        }
                    }
                    counter.fetch_add(1, Ordering::SeqCst);
                    let path = request_line.split_whitespace().nth(1).unwrap_or("/").to_owned();
                    let mut socket = reader.into_inner();
                    let (status, declared, body) = match routes.get(&path).cloned() {
                        Some(Route::Body(body)) => ("200 OK", body.len(), body),
                        Some(Route::CutOff { declared, sent }) => ("200 OK", declared, sent),
                        None => ("404 Not Found", 0, Vec::new()),
                    };
                    let head = format!("HTTP/1.1 {status}\r\nContent-Length: {declared}\r\nConnection: close\r\n\r\n");
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        Fixture { base, hits, server }
    }

    fn client() -> reqwest::Client {
        crate::browser::engine_install::http_client(Duration::from_secs(5), Duration::from_secs(5)).unwrap()
    }

    fn entries(root: &Path) -> Vec<String> {
        std::fs::read_dir(root)
            .map(|dir| dir.filter_map(Result::ok).map(|entry| entry.file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn a_good_install_lands_in_place_and_a_second_ensure_is_a_no_op() {
        let release = Release::new();
        let fixture = serve(release.good_routes()).await;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("runtime/mhc");
        let pin = release.pin();

        let installed = ensure_in(&client(), &root, &pin, TRIPLE, &fixture.base).await.unwrap();
        let binary = installed_binary(&root, TRIPLE);
        assert_eq!(installed, Ensured::Installed(binary.clone()));
        assert!(binary.is_file());
        assert!(root.join(TRIPLE).join("mhc/skills/SKILL.md").is_file(), "release siblings stay next to mhc");
        assert!(root.join(TRIPLE).join("bun/bun").is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for file in [&binary, &root.join(TRIPLE).join("bun/bun")] {
                assert_eq!(std::fs::metadata(file).unwrap().permissions().mode() & 0o111, 0o111, "{}", file.display());
            }
        }
        // The same stamp fetch-mhc.mjs writes, and the layout the hub resolves.
        let stamp: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(root.join(TRIPLE).join(STAMP)).unwrap()).unwrap();
        assert_eq!(stamp["mhc"]["tag"], "v2026.11.01");
        assert_eq!(stamp["mhc"]["asset"], "mhc-test.tar.gz");
        assert_eq!(stamp["bun"]["sha256"], sha(&release.bun));
        assert_eq!(entries(&root), vec![TRIPLE.to_owned()], "no staging dir is left");
        if ferryx_hub::meta::supervisor::host_triple() == TRIPLE {
            assert_eq!(ferryx_hub::meta::supervisor::bundled_mhc_in(&root), Some(binary.clone()));
            assert_eq!(ferryx_hub::meta::supervisor::bundled_bun_dir(&binary), Some(root.join(TRIPLE).join("bun")));
        }

        let hits = fixture.hits.load(Ordering::SeqCst);
        assert_eq!(hits, 4);
        let again = ensure_in(&client(), &root, &pin, TRIPLE, &fixture.base).await.unwrap();
        assert_eq!(again, Ensured::Current(binary));
        assert_eq!(fixture.hits.load(Ordering::SeqCst), hits, "a current stamp downloads nothing");
    }

    #[tokio::test]
    async fn a_sha_mismatch_is_refused_and_leaves_nothing_on_disk() {
        let release = Release::new();
        let fixture = serve(release.good_routes()).await;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("runtime/mhc");
        let mut pin = release.pin();
        pin.mhc.assets.get_mut(TRIPLE).unwrap().sha256 = "0".repeat(64);

        let error = ensure_in(&client(), &root, &pin, TRIPLE, &fixture.base).await.unwrap_err();
        assert!(matches!(error, MhcInstallError::Checksum { ref asset, .. } if asset == "mhc-test.tar.gz"), "{error}");
        assert!(!root.exists(), "nothing is left: {:?}", entries(&root));

        let mut pin = release.pin();
        pin.bun.assets.get_mut(TRIPLE).unwrap().sha256 = "0".repeat(64);
        let error = ensure_in(&client(), &root, &pin, TRIPLE, &fixture.base).await.unwrap_err();
        assert!(matches!(error, MhcInstallError::Checksum { ref asset, .. } if asset == "bun-test.zip"), "{error}");
        assert!(!root.exists());
    }

    #[tokio::test]
    async fn a_signature_from_another_key_is_refused() {
        let release = Release::new();
        let other = SigningKey::from_bytes(&[9; 32]);
        let fixture = serve(release.routes(&other, "timestamp:1\tfile:mhc-test.tar.gz\tmhc 2026.11.01")).await;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("runtime/mhc");

        let error = ensure_in(&client(), &root, &release.pin(), TRIPLE, &fixture.base).await.unwrap_err();
        assert!(matches!(error, MhcInstallError::Signature { .. }), "{error}");
        assert!(!root.exists());
    }

    #[tokio::test]
    async fn a_trusted_comment_naming_another_version_is_refused() {
        let release = Release::new();
        let fixture = serve(release.routes(&release.key, "timestamp:1\tfile:mhc-test.tar.gz\tmhc 2026.10.01")).await;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("runtime/mhc");

        let error = ensure_in(&client(), &root, &release.pin(), TRIPLE, &fixture.base).await.unwrap_err();
        assert!(matches!(error, MhcInstallError::TrustedComment { ref version, .. } if version == "2026.11.01"), "{error}");
        assert!(!root.exists());
    }

    #[tokio::test]
    async fn a_bun_missing_from_shasums_is_refused() {
        let release = Release::new();
        let mut routes = release.good_routes();
        routes.insert(
            "/o/bun/releases/download/bun-v1.4.4/SHASUMS256.txt".into(),
            Route::Body(format!("{}  other.zip\n", sha(b"x")).into_bytes()),
        );
        let fixture = serve(routes).await;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("runtime/mhc");

        let error = ensure_in(&client(), &root, &release.pin(), TRIPLE, &fixture.base).await.unwrap_err();
        assert!(matches!(error, MhcInstallError::Shasums { .. }), "{error}");
        assert!(!root.exists());
    }

    #[tokio::test]
    async fn an_interrupted_download_leaves_no_staging_dir() {
        let release = Release::new();
        let mut routes = release.good_routes();
        let path = "/o/bun/releases/download/bun-v1.4.4/bun-test.zip".to_owned();
        routes.insert(path, Route::CutOff { declared: release.bun.len(), sent: release.bun[..release.bun.len() / 2].to_vec() });
        let fixture = serve(routes).await;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("runtime/mhc");
        // An earlier good install stays untouched by a failed upgrade attempt.
        std::fs::create_dir_all(root.join("keep")).unwrap();

        let error = ensure_in(&client(), &root, &release.pin(), TRIPLE, &fixture.base).await.unwrap_err();
        assert!(matches!(error, MhcInstallError::Download { ref asset, .. } if asset == "bun-test.zip"), "{error}");
        assert_eq!(entries(&root), vec!["keep".to_owned()], "no staging dir and no partial triple");
    }

    #[test]
    fn the_compiled_pin_names_every_release_triple() {
        let pin = pin();
        assert_eq!(pin.schema_version, 1);
        for triple in ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu", "x86_64-pc-windows-msvc"] {
            assert!(expected_stamp(&pin, triple).is_some(), "{triple}");
        }
        assert!(minisign_verify::PublicKey::decode(pin.mhc.public_key.trim()).is_ok());
    }
}

/// Live QA against the real pinned releases: `cargo test --lib mhc_install::live -- --ignored`
/// with `HOME` set to a temp dir and `FERRYX_HUB_MHC_BIN` unset.
#[cfg(test)]
mod live {
    use super::*;

    #[tokio::test]
    #[ignore = "downloads the pinned mhc and bun releases from GitHub"]
    async fn installs_the_pinned_runtime_from_github() {
        assert!(std::env::var_os("FERRYX_HUB_MHC_BIN").is_none(), "unset FERRYX_HUB_MHC_BIN");
        let root = ferryx_hub::meta::supervisor::installed_mhc_dir().expect("HOME");
        assert!(!root.exists(), "HOME must be a fresh temp dir: {}", root.display());
        let triple = ferryx_hub::meta::supervisor::host_triple();
        let binary = installed_binary(&root, triple);

        assert_eq!(ensure().await.unwrap(), Ensured::Installed(binary.clone()));
        assert_eq!(ferryx_hub::meta::supervisor::mhc_bin(), binary.to_string_lossy());
        let output = std::process::Command::new(&binary).arg("--version").output().unwrap();
        let version = String::from_utf8_lossy(&output.stdout);
        println!("installed {} -> {}", binary.display(), version.trim());
        assert!(output.status.success());
        assert!(version.contains(pin().mhc.tag.trim_start_matches('v')), "{version}");
        assert_eq!(ensure().await.unwrap(), Ensured::Current(binary));
    }

    #[tokio::test]
    #[ignore = "downloads the pinned mhc release from GitHub"]
    async fn refuses_the_real_release_against_an_altered_pin() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("runtime/mhc");
        let triple = ferryx_hub::meta::supervisor::host_triple();
        let mut pin = pin();
        pin.mhc.assets.get_mut(triple).unwrap().sha256 = "0".repeat(64);
        let client = crate::browser::engine_install::http_client(CONNECT_TIMEOUT, READ_TIMEOUT).unwrap();

        let error = ensure_in(&client, &root, &pin, triple, GITHUB).await.unwrap_err();
        println!("refused: {error}");
        assert!(matches!(error, MhcInstallError::Checksum { .. }), "{error}");
        assert!(!root.exists());
    }
}
