//! Read-only probes used by the Remote picker. No control messages are executed here.
use std::io;

use plist::{Dictionary, Value};
use prost::Message;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::session::{DEVICE_MODEL, SOURCE_VERSION};
use crate::PairingState;

// Only decode the MediaRemote envelope. The peer's device info and all other
// extensions are unnecessary, and must not affect the receiver's identity.
#[derive(Message)]
struct Envelope {
    #[prost(uint32, tag = "1")]
    kind: u32,
    #[prost(string, optional, tag = "2")]
    identifier: Option<String>,
    #[prost(uint32, tag = "4")]
    error: u32,
    #[prost(bytes, optional, tag = "20")]
    device: Option<Vec<u8>>,
}

#[derive(Message)]
struct DeviceInfo {
    #[prost(string, tag = "1")]
    id: String,
    #[prost(string, tag = "2")]
    name: String,
    #[prost(string, tag = "3")]
    model_name: String,
    #[prost(string, tag = "4")]
    build: String,
    #[prost(int32, tag = "7")]
    protocol: i32,
    #[prost(uint32, tag = "21")]
    device_class: u32,
    #[prost(string, tag = "39")]
    model: String,
}

pub async fn media_remote(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    pairing: &PairingState,
    name: &str,
) -> io::Result<()> {
    const DEVICE_INFO: u32 = 15;
    const UNSUPPORTED: u32 = 6;
    // MediaRemote frames carry a varint length. Bound both prefix and body
    // before allocating and reply to the original request identifier.
    let mut size = 0;
    for shift in [0, 7, 14] {
        let byte = stream.read_u8().await?;
        size |= usize::from(byte & 127) << shift;
        if byte < 128 {
            break;
        }
        if shift == 14 {
            return Ok(());
        }
    }
    if !(1..=64 * 1024).contains(&size) {
        return Ok(());
    }
    let mut data = vec![0; size];
    stream.read_exact(&mut data).await?;
    let mut reply = Envelope::decode(&data[..])?;
    reply.device = None;
    reply.error = UNSUPPORTED;
    if reply.kind == DEVICE_INFO {
        reply.error = 0;
        reply.device = Some(
            DeviceInfo {
                id: pairing.identifier.clone(),
                name: name.to_owned(),
                model_name: "Apple TV".into(),
                build: "22K160".into(),
                protocol: 1,
                device_class: 4,
                model: DEVICE_MODEL.into(),
            }
            .encode_to_vec(),
        );
    }
    stream
        .write_all(&reply.encode_length_delimited_to_vec())
        .await
}

pub async fn airplay(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    pairing: &PairingState,
    name: &str,
) -> io::Result<()> {
    // Read through the end of the headers even if TCP splits the request.
    let mut header = [0u8; 8192];
    let mut end: usize = 0;
    loop {
        let count = stream.read(&mut header[end..]).await?;
        if count == 0 {
            return Ok(());
        }
        let start = end.saturating_sub(3);
        end += count;
        if let Some(offset) = header[start..end].windows(4).position(|w| w == b"\r\n\r\n") {
            end = start + offset;
            break;
        }
    }
    let Ok(request) = std::str::from_utf8(&header[..end]) else {
        return Ok(());
    };
    let mut lines = request.lines();
    let mut parts = lines.next().unwrap_or_default().split_whitespace();
    let method = parts.next();
    let path = parts.next().and_then(|path| path.split('?').next());
    let info = method == Some("GET") && path == Some("/info");
    let protocol = if parts.next() == Some("RTSP/1.0") {
        "RTSP/1.0"
    } else {
        "HTTP/1.1"
    };
    let sequence = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(key, _)| key.eq_ignore_ascii_case("CSeq"))
        .and_then(|(_, value)| value.trim().parse::<u32>().ok())
        .map_or_else(String::new, |value| format!("CSeq: {value}\r\n"));

    let mut body = Vec::new();
    let status = if info {
        let mut fields = Dictionary::new();
        fields.insert("name".into(), name.into());
        fields.insert(
            "deviceID".into(),
            pairing
                .mac
                .map(|byte| format!("{byte:02X}"))
                .join(":")
                .into(),
        );
        fields.insert("pi".into(), pairing.identifier.clone().into());
        fields.insert(
            "pk".into(),
            Value::Data(pairing.signing_key.verifying_key().to_bytes().to_vec()),
        );
        fields.insert("model".into(), DEVICE_MODEL.into());
        fields.insert("sourceVersion".into(), SOURCE_VERSION.into());
        fields.insert("features".into(), 0x1E_5A7F_FFF7_u64.into());
        Value::Dictionary(fields)
            .to_writer_binary(&mut body)
            .map_err(io::Error::other)?;
        "200 OK"
    } else {
        "501 Not Implemented"
    };
    let mut response = format!("{protocol} {status}\r\n{sequence}Content-Type: application/x-apple-binary-plist\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).into_bytes();
    response.extend(body);
    stream.write_all(&response).await
}
