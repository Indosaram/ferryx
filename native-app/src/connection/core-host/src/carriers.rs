//! The transports that are not dialed by the core itself: a relay on loopback, and a channel that the
//! TypeScript process owns.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use base64::{engine::general_purpose::STANDARD, Engine};
use ferryx_mobile_ffi::tunnel::{ByteCarrier, CarrierError};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio::sync::{oneshot, Mutex as AsyncMutex};
use tokio_tungstenite::{tungstenite::Message, MaybeTlsStream, WebSocketStream};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn failed(error: impl ToString) -> CarrierError {
    CarrierError::Failed {
        message: error.to_string(),
    }
}

/// The opaque session of a relay without TLS. The app dials a relay over TLS only and trusts the
/// public roots, which no loopback relay can satisfy; everything above the socket is the app's.
pub struct LoopbackRelay {
    writer: AsyncMutex<SplitSink<Socket, Message>>,
    reader: AsyncMutex<SplitStream<Socket>>,
    closed: tokio::sync::Notify,
}

impl LoopbackRelay {
    pub async fn dial(origin: &str, session_id: &str) -> Option<Arc<Self>> {
        let url = format!(
            "{}/tunnel/opaque/{session_id}",
            origin.replacen("http", "ws", 1)
        );
        let (socket, _) = tokio_tungstenite::connect_async(url).await.ok()?;
        let (writer, reader) = socket.split();
        Some(Arc::new(Self {
            writer: AsyncMutex::new(writer),
            reader: AsyncMutex::new(reader),
            closed: tokio::sync::Notify::new(),
        }))
    }
}

#[async_trait::async_trait]
impl ByteCarrier for LoopbackRelay {
    async fn receive(&self) -> Result<Option<Vec<u8>>, CarrierError> {
        let mut reader = self.reader.lock().await;
        loop {
            let message = tokio::select! {
                message = reader.next() => message,
                () = self.closed.notified() => return Ok(None),
            };
            match message {
                Some(Ok(Message::Binary(bytes))) => return Ok(Some(bytes.to_vec())),
                Some(Ok(Message::Close(_))) | None => return Ok(None),
                Some(Ok(_)) => {}
                Some(Err(error)) => return Err(failed(error)),
            }
        }
    }

    async fn send(&self, bytes: Vec<u8>) -> Result<(), CarrierError> {
        let mut writer = self.writer.lock().await;
        writer
            .send(Message::Binary(bytes.into()))
            .await
            .map_err(failed)
    }

    fn close(&self) {
        self.closed.notify_one();
    }
}

/// The calls that wait for the TypeScript process.
#[derive(Default)]
pub struct Asked {
    last: AtomicU64,
    waiting: Mutex<HashMap<u64, oneshot::Sender<Value>>>,
}

impl Asked {
    pub fn answer(&self, answer: &Value) {
        let id = answer["ask"].as_u64().unwrap_or_default();
        if let Some(waiting) = self.waiting.lock().unwrap().remove(&id) {
            let _ = waiting.send(answer.clone());
        }
    }
}

/// A channel of the TypeScript process, such as a WebRTC data channel.
pub struct ForeignChannel {
    pub channel: u64,
    pub asked: Arc<Asked>,
}

impl ForeignChannel {
    async fn ask(&self, what: &str, data: Option<String>) -> Result<Value, CarrierError> {
        let ask = self.asked.last.fetch_add(1, Ordering::Relaxed);
        let (tell, told) = oneshot::channel();
        self.asked.waiting.lock().unwrap().insert(ask, tell);
        println!(
            "{}",
            json!({ "ask": ask, "channel": self.channel, "what": what, "data": data })
        );
        let answer = told.await.map_err(failed)?;
        match answer["error"].as_str() {
            Some(error) => Err(failed(error)),
            None => Ok(answer["data"].clone()),
        }
    }
}

#[async_trait::async_trait]
impl ByteCarrier for ForeignChannel {
    async fn receive(&self) -> Result<Option<Vec<u8>>, CarrierError> {
        let data = self.ask("receive", None).await?;
        data.as_str()
            .map(|data| STANDARD.decode(data).map_err(failed))
            .transpose()
    }

    async fn send(&self, bytes: Vec<u8>) -> Result<(), CarrierError> {
        self.ask("send", Some(STANDARD.encode(bytes)))
            .await
            .map(|_| ())
    }

    fn close(&self) {
        println!("{}", json!({ "channel": self.channel, "what": "close" }));
    }
}
