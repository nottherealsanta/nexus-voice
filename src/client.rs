//! Blocking transport primitives for the voice protocol.
use crate::protocol::{self, Control, ServerMessage};
use std::{io, net::TcpStream, time::Duration};
use tungstenite::{client::IntoClientRequest, stream::MaybeTlsStream, Message, WebSocket};

pub struct Client {
    socket: WebSocket<MaybeTlsStream<TcpStream>>,
    pub rate: u32,
    pub trelis: bool,
}
#[derive(Debug)]
pub enum Incoming {
    Json(ServerMessage),
    Audio { turn: u32, samples: Vec<i16> },
    Closed,
}

impl Client {
    pub fn connect(url: &str, headers: &[(String, String)]) -> Result<Self, String> {
        let mut request = url.into_client_request().map_err(|e| e.to_string())?;
        for (name, value) in headers {
            let name = tungstenite::http::header::HeaderName::from_bytes(name.as_bytes())
                .map_err(|e| e.to_string())?;
            let value = tungstenite::http::header::HeaderValue::from_str(value)
                .map_err(|e| e.to_string())?;
            request.headers_mut().insert(name, value);
        }
        let (mut socket, _) = tungstenite::connect(request).map_err(|e| e.to_string())?;
        let ready = socket.read().map_err(|e| e.to_string())?;
        match serde_json::from_str(ready.to_text().map_err(|e| e.to_string())?)
            .map_err(|e: serde_json::Error| e.to_string())?
        {
            ServerMessage::Ready { rate, trelis } => Ok(Self {
                socket,
                rate,
                trelis,
            }),
            _ => Err("expected ready message".into()),
        }
    }
    pub fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        match self.socket.get_mut() {
            MaybeTlsStream::Plain(s) => s.set_read_timeout(timeout),
            MaybeTlsStream::NativeTls(s) => s.get_mut().set_read_timeout(timeout),
            _ => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "unknown TLS transport",
            )),
        }
    }
    pub fn send_turn(&mut self, turn: u32, samples: &[f32]) -> Result<(), String> {
        self.socket
            .send(Message::Binary(
                protocol::encode_turn(turn, samples)?.into(),
            ))
            .map_err(|e| e.to_string())
    }
    pub fn send_barge(&mut self, turn: u32, samples: &[i16; 320]) -> Result<(), String> {
        self.socket
            .send(Message::Binary(
                protocol::encode_barge(turn, samples)?.into(),
            ))
            .map_err(|e| e.to_string())
    }
    pub fn control(&mut self, control: Control) -> Result<(), String> {
        self.socket
            .send(Message::Text(
                serde_json::to_string(&control)
                    .map_err(|e| e.to_string())?
                    .into(),
            ))
            .map_err(|e| e.to_string())
    }
    /// Returns `None` on a read timeout or a control frame.
    pub fn receive(&mut self) -> Result<Option<Incoming>, String> {
        match self.socket.read() {
            Ok(Message::Text(text)) => Ok(Some(Incoming::Json(
                serde_json::from_str(&text).map_err(|e| e.to_string())?,
            ))),
            Ok(Message::Binary(bytes)) => {
                let (turn, samples) = protocol::decode_audio(&bytes)?;
                Ok(Some(Incoming::Audio { turn, samples }))
            }
            Ok(Message::Close(_)) | Err(tungstenite::Error::ConnectionClosed) => {
                Ok(Some(Incoming::Closed))
            }
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e.to_string()),
            _ => Ok(None),
        }
    }
}

/// Sends raw 16 kHz float32 little-endian samples to TurnSense with a one-second timeout.
pub fn turn_check(
    url: &str,
    headers: &[(String, String)],
    samples: &[f32],
    trailing_ms: u32,
) -> Result<bool, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(1))
        .build();
    let separator = if url.contains('?') { '&' } else { '?' };
    let mut request = agent
        .post(&format!("{url}{separator}trailing_ms={trailing_ms}"))
        .set("Content-Type", "application/octet-stream");
    for (name, value) in headers {
        request = request.set(name, value);
    }
    let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let response = request.send_bytes(&bytes).map_err(|e| e.to_string())?;
    let value: serde_json::Value = response.into_json().map_err(|e| e.to_string())?;
    value
        .get("finished")
        .and_then(|x| x.as_bool())
        .ok_or_else(|| "missing finished field".into())
}
