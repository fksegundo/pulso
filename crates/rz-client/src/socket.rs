//! Transporte websocket com framing WA: header inicial único, comprimento de
//! 3 bytes big-endian por frame, frames podem atravessar mensagens WS.

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Bytes, Message};
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

use crate::error::{ClientError, Result};

pub const WS_URL: &str = "wss://web.whatsapp.com/ws/chat";
pub const WS_ORIGIN: &str = "https://web.whatsapp.com";
pub const FRAME_MAX_SIZE: usize = 1 << 24;

pub type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub async fn connect_ws() -> Result<WsStream> {
    // rustls exige um provedor criptográfico de processo; ring é o padrão.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut request = WS_URL
        .into_client_request()
        .map_err(ClientError::WebSocket)?;
    let headers = request.headers_mut();
    #[allow(clippy::expect_used)]
    headers.insert("Origin", WS_ORIGIN.parse().expect("origem válida"));
    #[allow(clippy::expect_used)]
    headers.insert("Cache-Control", "no-cache".parse().expect("válido"));
    #[allow(clippy::expect_used)]
    headers.insert("Pragma", "no-cache".parse().expect("válido"));
    let (stream, _response) = connect_async(request).await?;
    Ok(stream)
}

/// Envia um frame com o prefixo de comprimento. `header` (o WA_CONN_HEADER)
/// é anexado apenas uma vez, antes do primeiro frame.
pub fn encode_frame(data: &[u8], include_header: bool) -> Vec<u8> {
    let header_len = if include_header { 4 } else { 0 };
    let mut frame = Vec::with_capacity(header_len + 3 + data.len());
    if include_header {
        frame.extend_from_slice(&rz_noise::WA_CONN_HEADER);
    }
    let len = data.len();
    frame.push((len >> 16) as u8);
    frame.push((len >> 8) as u8);
    frame.push(len as u8);
    frame.extend_from_slice(data);
    frame
}

/// Extrator de frames de um fluxo contínuo de bytes WS.
#[derive(Default)]
pub struct FrameReader {
    buffer: Vec<u8>,
}

impl FrameReader {
    /// Alimenta bytes novos e devolve os frames completos disponíveis.
    pub fn feed(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        self.buffer.extend_from_slice(data);
        let mut frames = Vec::new();
        loop {
            if self.buffer.len() < 3 {
                break;
            }
            let length = (usize::from(self.buffer[0]) << 16)
                | (usize::from(self.buffer[1]) << 8)
                | usize::from(self.buffer[2]);
            if length > FRAME_MAX_SIZE {
                // dessincronizado — descarta tudo e deixa a conexão morrer
                self.buffer.clear();
                break;
            }
            if self.buffer.len() < 3 + length {
                break;
            }
            let frame: Vec<u8> = self.buffer[3..3 + length].to_vec();
            self.buffer.drain(..3 + length);
            frames.push(frame);
        }
        frames
    }

    #[allow(dead_code)]
    pub fn has_partial(&self) -> bool {
        !self.buffer.is_empty()
    }
}

/// Envia um binário e lê o próximo frame completo — usado no handshake,
/// antes das tasks de leitura/escrita assumirem o socket.
pub async fn exchange_handshake(
    stream: &mut WsStream,
    outgoing: Vec<u8>,
    reader: &mut FrameReader,
) -> Result<Vec<u8>> {
    stream.send(Message::Binary(Bytes::from(outgoing))).await?;
    loop {
        let message = tokio::time::timeout(std::time::Duration::from_secs(20), stream.next())
            .await
            .map_err(|_| ClientError::Timeout)?
            .ok_or(ClientError::SocketClosed)??;
        if let Message::Binary(data) = message {
            let mut frames = reader.feed(&data);
            if !frames.is_empty() {
                return Ok(frames.remove(0));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip() {
        let data = b"payload de teste";
        let frame = encode_frame(data, true);
        assert_eq!(&frame[..4], b"WA\x06\x03");
        assert_eq!(frame[4], 0);
        assert_eq!(frame[7..].len(), data.len());

        let mut reader = FrameReader::default();
        // alimenta em pedaços para testar frames parciais
        let mut frames = Vec::new();
        for chunk in frame[4..].chunks(5) {
            frames.extend(reader.feed(chunk));
        }
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0], data);
    }

    #[test]
    fn varios_frames_num_buffer() {
        let f1 = encode_frame(b"um", false);
        let f2 = encode_frame(b"dois!", false);
        let mut joined = f1.clone();
        joined.extend_from_slice(&f2);
        let mut reader = FrameReader::default();
        let frames = reader.feed(&joined);
        assert_eq!(frames, vec![b"um".to_vec(), b"dois!".to_vec()]);
    }
}
