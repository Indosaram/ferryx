//! The watcher's keys: the transport private keys phones seal to, and the managed key that wraps
//! the per-record data keys. Neither lives in the database directory.

use std::collections::HashMap;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use ferryx_mail_seal::Credentials;
use rand::rngs::OsRng;
use rand::RngCore as _;
use zeroize::Zeroizing;

pub type Key = Zeroizing<[u8; 32]>;

const NONCE_LEN: usize = 12;
/// Well inside the 30 seconds the relay waits for a registration.
const KEY_COMMAND_DEADLINE: Duration = Duration::from_secs(10);
const EXIT_POLL: Duration = Duration::from_millis(5);

fn failed(what: &str) -> io::Error {
    io::Error::other(what.to_string())
}

fn encrypt(key: &[u8; 32], aad: &[u8], plaintext: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = vec![0u8; NONCE_LEN];
    OsRng.fill_bytes(&mut out);
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| failed("bad key"))?;
    let sealed = cipher
        .encrypt(
            Nonce::from_slice(&out),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| failed("encryption failed"))?;
    out.extend_from_slice(&sealed);
    Ok(out)
}

fn decrypt(key: &[u8; 32], aad: &[u8], data: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
    if data.len() < NONCE_LEN {
        return Err(failed("sealed data is truncated"));
    }
    let (nonce, sealed) = data.split_at(NONCE_LEN);
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| failed("bad key"))?;
    cipher
        .decrypt(Nonce::from_slice(nonce), Payload { msg: sealed, aad })
        .map(Zeroizing::new)
        .map_err(|_| failed("sealed data does not open"))
}

/// The managed key. Calls block.
pub trait KeyWrapper: Send + Sync {
    fn wrap(&self, data_key: &[u8; 32]) -> io::Result<Vec<u8>>;
    fn unwrap(&self, wrapped: &[u8]) -> io::Result<Key>;
}

/// A key held in a local file. For tests and staging only: production keeps the key off the host.
pub struct LocalKeyWrapper(pub Key);

impl KeyWrapper for LocalKeyWrapper {
    fn wrap(&self, data_key: &[u8; 32]) -> io::Result<Vec<u8>> {
        encrypt(&self.0, b"data-key", data_key)
    }

    fn unwrap(&self, wrapped: &[u8]) -> io::Result<Key> {
        to_key(&decrypt(&self.0, b"data-key", wrapped)?)
    }
}

/// A managed key service reached through an operator-provided program: `<program> wrap` and
/// `<program> unwrap` read the input on stdin and write the result to stdout. A program still
/// running at the deadline is killed; processes it started itself are not.
pub struct CommandKeyWrapper {
    program: PathBuf,
    deadline: Duration,
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "key command timed out")
}

fn exchange(
    mut stdin: ChildStdin,
    mut stdout: ChildStdout,
    input: &[u8],
) -> io::Result<Zeroizing<Vec<u8>>> {
    stdin.write_all(input)?;
    drop(stdin);
    let mut output = Zeroizing::new(Vec::new());
    stdout.read_to_end(&mut output)?;
    Ok(output)
}

/// Waits for a program that already closed its output, which normally ends it at once.
fn wait_for_exit(child: &mut Child, until: Instant) -> io::Result<()> {
    while child.try_wait()?.is_none() {
        if Instant::now() >= until {
            return Err(timed_out());
        }
        std::thread::sleep(EXIT_POLL);
    }
    Ok(())
}

impl CommandKeyWrapper {
    pub fn new(program: PathBuf) -> Self {
        Self {
            program,
            deadline: KEY_COMMAND_DEADLINE,
        }
    }

    fn run(&self, verb: &str, input: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
        let until = Instant::now() + self.deadline;
        let mut child = Command::new(&self.program)
            .arg(verb)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let (stdin, stdout) = child
            .stdin
            .take()
            .zip(child.stdout.take())
            .ok_or_else(|| failed("key command has no pipes"))?;
        let input = Zeroizing::new(input.to_vec());
        let (sender, output) = mpsc::channel();
        // Pipes have no deadline, so they get a thread of their own; killing the program ends it.
        std::thread::spawn(move || {
            // Nobody listens any more once the deadline has passed.
            let _ = sender.send(exchange(stdin, stdout, &input));
        });
        let finished = output
            .recv_timeout(self.deadline)
            .unwrap_or_else(|_| Err(timed_out()))
            .and_then(|output| wait_for_exit(&mut child, until).map(|()| output));
        if finished.is_err() {
            child.kill()?;
        }
        // Also reaps a program that was just killed.
        let status = child.wait()?;
        let output = finished?;
        if !status.success() || output.is_empty() {
            return Err(failed("key command failed"));
        }
        Ok(output)
    }
}

impl KeyWrapper for CommandKeyWrapper {
    fn wrap(&self, data_key: &[u8; 32]) -> io::Result<Vec<u8>> {
        Ok(self.run("wrap", data_key)?.to_vec())
    }

    fn unwrap(&self, wrapped: &[u8]) -> io::Result<Key> {
        to_key(&self.run("unwrap", wrapped)?)
    }
}

fn to_key(bytes: &[u8]) -> io::Result<Key> {
    let key: [u8; 32] = bytes
        .try_into()
        .map_err(|_| failed("key is not 32 bytes"))?;
    Ok(Zeroizing::new(key))
}

/// A record at rest: its wrapped data key and the credentials under that key.
pub struct SealedRecord {
    pub wrapped_key: Vec<u8>,
    pub sealed: Vec<u8>,
}

pub fn seal_record(
    wrapper: &dyn KeyWrapper,
    handle: &str,
    credentials: &Credentials,
) -> io::Result<SealedRecord> {
    let mut data_key = Zeroizing::new([0u8; 32]);
    OsRng.fill_bytes(data_key.as_mut_slice());
    let plaintext = Zeroizing::new(serde_json::to_vec(credentials)?);
    Ok(SealedRecord {
        wrapped_key: wrapper.wrap(&data_key)?,
        sealed: encrypt(&data_key, handle.as_bytes(), &plaintext)?,
    })
}

pub fn open_record(
    wrapper: &dyn KeyWrapper,
    handle: &str,
    record: &SealedRecord,
) -> io::Result<Credentials> {
    let data_key = wrapper.unwrap(&record.wrapped_key)?;
    let plaintext = decrypt(&data_key, handle.as_bytes(), &record.sealed)?;
    // A parse error could quote a decrypted value, so it is not passed on.
    serde_json::from_slice(&plaintext).map_err(|_| failed("sealed record does not parse"))
}

/// Reads a base64 32-byte key from a file only its owner can access.
pub fn read_key_file(path: &Path) -> io::Result<Key> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if std::fs::metadata(path)?.permissions().mode() & 0o077 != 0 {
            return Err(failed("key file is accessible to others"));
        }
    }
    let text = Zeroizing::new(std::fs::read_to_string(path)?);
    let bytes = Zeroizing::new(
        BASE64
            .decode(text.trim())
            .map_err(|_| failed("key file is not base64"))?,
    );
    to_key(&bytes)
}

/// The transport private keys by key ID. During a rotation both the old and the new key are here.
#[derive(Default)]
pub struct KeyRing(HashMap<String, Key>);

impl KeyRing {
    pub fn insert(&mut self, key_id: &str, private_key: [u8; 32]) {
        self.0
            .insert(key_id.to_string(), Zeroizing::new(private_key));
    }

    pub fn get(&self, key_id: &str) -> Option<&[u8; 32]> {
        self.0.get(key_id).map(|key| &**key)
    }

    /// Loads every `<key id>.key` in `dir`, which must not be inside the database directory:
    /// a backup of one must never hold the other.
    pub fn load(dir: &Path, data_dir: &Path) -> io::Result<Self> {
        if dir.canonicalize()?.starts_with(data_dir.canonicalize()?) {
            return Err(failed("transport keys must not be in the data directory"));
        }
        let mut ring = Self::default();
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == "key") {
                if let Some(id) = path.file_stem().and_then(|s| s.to_str()) {
                    ring.0.insert(id.to_string(), read_key_file(&path)?);
                }
            }
        }
        if ring.0.is_empty() {
            return Err(failed("no transport key found"));
        }
        Ok(ring)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    #[test]
    fn a_hung_key_command_is_killed_at_its_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("keys");
        let script = "#!/bin/sh\n[ \"$1\" = wrap ] && exec cat\nexec sleep 600\n";
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut keys = CommandKeyWrapper::new(program);
        keys.deadline = Duration::from_secs(60);
        assert_eq!(keys.wrap(&[7; 32]).unwrap(), [7; 32]);
        // Returns only after the program was killed and reaped.
        keys.deadline = Duration::from_millis(50);
        let error = keys.unwrap(&[7; 32]).err().map(|error| error.kind());
        assert_eq!(error, Some(io::ErrorKind::TimedOut));
    }
}
