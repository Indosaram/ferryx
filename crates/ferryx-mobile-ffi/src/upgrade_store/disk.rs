//! The files of the store. Each write goes to a temporary file, is synced and renamed over the old
//! one, so a crash leaves the old content or the new one. Errors never carry a path or a value.
//!
//! A sealed file is `FXUPGR`, the format, a head, a nonce and the ciphertext. The head is readable
//! without the key and authenticated with it. The head of the store keeps its place and meaning in
//! every later format: an older build still has to see whose the data is.

use std::io::Write;
use std::path::{Path, PathBuf};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::rngs::OsRng;
use rand::RngCore;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::keys::Databases;
use super::StoreError;

const MAGIC: &[u8; 6] = b"FXUPGR";
const PREFIX: usize = MAGIC.len() + 2;
const NONCE: usize = 24;
/// The layout of the store file. A build that must not be read by older ones raises it.
pub const FORMAT: u16 = 1;

pub type Key = Zeroizing<[u8; 32]>;

/// The app whose data counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// The web app. Its localStorage and IndexedDB are the truth and the store is their copy.
    Web,
    /// The React Native app, which has no other storage.
    Native,
}

/// The readable start of the store file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Head {
    pub owner: Owner,
    /// Changes whenever the owner does, and when the page gets its data back.
    pub id: Uuid,
    /// Counts the owner's changes, so that two whole copies can be ordered.
    pub edit: u64,
    /// Databases the page could not take back yet.
    pub restore_pending: Databases,
}

impl Head {
    const SIZE: usize = 1 + 16 + 8 + 1;

    fn bytes(&self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        bytes[0] = match self.owner {
            Owner::Web => 1,
            Owner::Native => 2,
        };
        bytes[1..17].copy_from_slice(self.id.as_bytes());
        bytes[17..25].copy_from_slice(&self.edit.to_be_bytes());
        bytes[25] = self.restore_pending.0;
        bytes
    }

    /// Reads the head of a store file of any format, without the key.
    pub fn read(sealed: &[u8]) -> Option<Self> {
        let rest = sealed.strip_prefix(MAGIC.as_slice())?.get(2..)?;
        let bytes = rest.first_chunk::<{ Self::SIZE }>()?;
        Some(Self {
            owner: match bytes[0] {
                1 => Owner::Web,
                2 => Owner::Native,
                _ => return None,
            },
            id: Uuid::from_slice(&bytes[1..17]).ok()?,
            edit: u64::from_be_bytes(bytes[17..25].try_into().ok()?),
            restore_pending: Databases(bytes[25]),
        })
    }
}

/// Why a sealed file gave no content.
#[derive(Debug, PartialEq, Eq)]
pub enum Unsealed {
    /// A newer build wrote it.
    Newer,
    /// It is damaged, or its key is another one.
    Unreadable,
}

fn prefix(format: u16) -> [u8; PREFIX] {
    let mut header = [0; PREFIX];
    header[..MAGIC.len()].copy_from_slice(MAGIC);
    header[MAGIC.len()..].copy_from_slice(&format.to_be_bytes());
    header
}

/// `context` names what is sealed, so one file cannot stand in for another.
pub fn seal(
    key: &Key,
    context: &str,
    head: Option<&Head>,
    plaintext: &[u8],
) -> Result<Vec<u8>, StoreError> {
    let mut nonce = [0; NONCE];
    OsRng
        .try_fill_bytes(&mut nonce)
        .map_err(|_| StoreError::KeyUnavailable)?;
    let mut sealed = prefix(FORMAT).to_vec();
    if let Some(head) = head {
        sealed.extend_from_slice(&head.bytes());
    }
    let aad = [&sealed, context.as_bytes()].concat();
    let ciphertext = XChaCha20Poly1305::new(key.as_slice().into())
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: plaintext,
                aad: &aad,
            },
        )
        .map_err(|_| StoreError::InvalidRequest)?;
    sealed.extend_from_slice(&nonce);
    sealed.extend_from_slice(&ciphertext);
    Ok(sealed)
}

/// The format a sealed file names, without its key.
pub fn check_format(sealed: &[u8]) -> Result<(), Unsealed> {
    let format = sealed
        .strip_prefix(MAGIC.as_slice())
        .and_then(|rest| rest.first_chunk::<2>())
        .map(|format| u16::from_be_bytes(*format))
        .ok_or(Unsealed::Unreadable)?;
    match format {
        FORMAT => Ok(()),
        newer if newer > FORMAT => Err(Unsealed::Newer),
        _ => Err(Unsealed::Unreadable),
    }
}

pub fn unseal(
    key: &Key,
    context: &str,
    has_head: bool,
    sealed: &[u8],
) -> Result<Zeroizing<Vec<u8>>, Unsealed> {
    check_format(sealed)?;
    let head = PREFIX + if has_head { Head::SIZE } else { 0 };
    let (start, rest) = sealed.split_at_checked(head).ok_or(Unsealed::Unreadable)?;
    let (nonce, ciphertext) = rest.split_at_checked(NONCE).ok_or(Unsealed::Unreadable)?;
    let aad = [start, context.as_bytes()].concat();
    XChaCha20Poly1305::new(key.as_slice().into())
        .decrypt(
            XNonce::from_slice(nonce),
            Payload {
                msg: ciphertext,
                aad: &aad,
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| Unsealed::Unreadable)
}

pub fn read(path: &Path) -> Result<Option<Vec<u8>>, StoreError> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub fn exists(path: &Path) -> Result<bool, StoreError> {
    Ok(path.try_exists()?)
}

fn temporary(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".tmp");
    PathBuf::from(name)
}

pub fn write(path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    let temporary = temporary(path);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    crash::point()?;
    let mut file = options.open(&temporary)?;
    let (first, second) = bytes.split_at(bytes.len() / 2);
    file.write_all(first)?;
    crash::point()?;
    file.write_all(second)?;
    file.sync_all()?;
    drop(file);
    crash::point()?;
    rename(&temporary, path)
}

pub fn rename(from: &Path, to: &Path) -> Result<(), StoreError> {
    std::fs::rename(from, to)?;
    crash::point()?;
    #[cfg(unix)]
    if let Some(directory) = to.parent() {
        std::fs::File::open(directory)?.sync_all()?;
    }
    crash::point()
}

pub fn remove(path: &Path) -> Result<(), StoreError> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    crash::point()
}

/// Where a test can end the process: each point returns an error once the budget is used up, and no
/// caller cleans up after an error, so the files stay as a crash would leave them.
#[cfg(not(test))]
mod crash {
    #[inline(always)]
    pub fn point() -> Result<(), super::StoreError> {
        Ok(())
    }
}

#[cfg(test)]
pub mod crash {
    use std::cell::Cell;

    use super::StoreError;

    thread_local! {
        static LEFT: Cell<Option<u32>> = const { Cell::new(None) };
    }

    pub fn point() -> Result<(), StoreError> {
        LEFT.with(|left| match left.get() {
            None => Ok(()),
            Some(0) => Err(StoreError::Storage {
                kind: "crash".to_string(),
            }),
            Some(count) => {
                left.set(Some(count - 1));
                Ok(())
            }
        })
    }

    /// Runs `work` and stops it at its `points`th crash point. `false` when it got past all.
    pub fn at<T>(points: u32, work: impl FnOnce() -> Result<T, StoreError>) -> bool {
        LEFT.with(|left| left.set(Some(points)));
        let outcome = work();
        LEFT.with(|left| left.set(None));
        match outcome {
            Ok(_) => false,
            Err(StoreError::Storage { kind }) if kind == "crash" => true,
            Err(error) => panic!("the crash became another error: {error}"),
        }
    }
}
