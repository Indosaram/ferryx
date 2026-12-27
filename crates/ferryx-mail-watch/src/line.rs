//! CRLF line protocol over a stream, with a size limit and a read timeout.

use std::io;
use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::net::BoxStream;

const MAX_LINE: usize = 16 * 1024;
pub const IO_TIMEOUT: Duration = Duration::from_secs(60);

pub struct Lines {
    stream: BoxStream,
    buffer: Vec<u8>,
}

impl Lines {
    pub fn new(stream: BoxStream) -> Self {
        Self {
            stream,
            buffer: Vec::new(),
        }
    }

    /// Cancel safe: bytes already received stay buffered.
    pub async fn read(&mut self) -> io::Result<String> {
        loop {
            if let Some(end) = self.buffer.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=end).collect();
                return Ok(String::from_utf8_lossy(&line)
                    .trim_end_matches(['\r', '\n'])
                    .to_string());
            }
            if self.buffer.len() > MAX_LINE {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
            }
            let mut chunk = [0u8; 2048];
            let read = self.stream.read(&mut chunk).await?;
            if read == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.buffer.extend_from_slice(&chunk[..read]);
        }
    }

    pub async fn line(&mut self) -> io::Result<String> {
        tokio::time::timeout(IO_TIMEOUT, self.read())
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
    }

    pub async fn send(&mut self, data: &[u8]) -> io::Result<()> {
        tokio::time::timeout(IO_TIMEOUT, async {
            self.stream.write_all(data).await?;
            self.stream.flush().await
        })
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
    }

    /// Hands the stream to TLS. Bytes sent before the handshake would be read as if they were
    /// protected, so any are an error.
    pub fn into_stream(self) -> io::Result<BoxStream> {
        if !self.buffer.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "data before the TLS handshake",
            ));
        }
        Ok(self.stream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn plain_text_injected_behind_the_starttls_reply_is_refused() {
        let (client, mut server) = tokio::io::duplex(1024);
        server
            .write_all(b"a1 OK begin TLS\r\n* OK injected\r\n")
            .await
            .unwrap();
        let mut lines = Lines::new(Box::new(client));
        assert_eq!(lines.line().await.unwrap(), "a1 OK begin TLS");
        assert!(lines.into_stream().is_err());
    }
}
