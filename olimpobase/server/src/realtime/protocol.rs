//! The Phoenix channel wire format spoken by `@supabase/realtime-js`:
//! serializer 1.0.0 (JSON objects), 2.0.0 (JSON arrays) and the two binary
//! user broadcast frames.

use axum::extract::ws::Message;
use bytes::Bytes;
use serde::Deserialize;
use serde_json::{Value, json};

/// Kind byte of a binary broadcast sent by a client.
const CLIENT_BROADCAST: u8 = 3;
/// Kind byte of a binary broadcast sent by the server.
const SERVER_BROADCAST: u8 = 4;
const ENCODING_BINARY: u8 = 0;
const ENCODING_JSON: u8 = 1;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Vsn {
    V1,
    V2,
}

impl Vsn {
    pub fn parse(value: Option<&str>) -> Option<Self> {
        match value {
            None | Some("1.0.0") => Some(Self::V1),
            Some("2.0.0") => Some(Self::V2),
            Some(_) => None,
        }
    }
}

/// A broadcast as it travels between members of a topic.
#[derive(Clone, Debug, PartialEq)]
pub enum Broadcast {
    /// The whole `{type, event, payload}` object.
    Json(Value),
    Binary {
        event: String,
        metadata: String,
        data: Bytes,
    },
}

#[derive(Debug, PartialEq)]
pub enum Body {
    Json(Value),
    Broadcast(Broadcast),
}

#[derive(Debug, PartialEq)]
pub struct Incoming {
    pub join_ref: Option<String>,
    pub reference: Option<String>,
    pub topic: String,
    pub event: String,
    pub body: Body,
}

#[derive(Debug, thiserror::Error, PartialEq)]
#[error("malformed frame: {0}")]
pub struct FrameError(&'static str);

#[derive(Deserialize)]
struct ObjectFrame {
    #[serde(default)]
    join_ref: Option<String>,
    #[serde(default, rename = "ref")]
    reference: Option<String>,
    topic: String,
    event: String,
    #[serde(default)]
    payload: Value,
}

pub fn decode_text(vsn: Vsn, text: &str) -> Result<Incoming, FrameError> {
    let invalid = |_| FrameError("invalid JSON message");
    let frame: ObjectFrame = match vsn {
        Vsn::V1 => serde_json::from_str(text).map_err(invalid)?,
        Vsn::V2 => {
            let (join_ref, reference, topic, event, payload) = serde_json::from_str(text).map_err(invalid)?;
            ObjectFrame { join_ref, reference, topic, event, payload }
        }
    };
    Ok(Incoming {
        join_ref: frame.join_ref,
        reference: frame.reference,
        topic: frame.topic,
        event: frame.event,
        body: Body::Json(frame.payload),
    })
}

struct Cursor(Bytes);

impl Cursor {
    fn take(&mut self, len: usize) -> Result<Bytes, FrameError> {
        if self.0.len() < len {
            return Err(FrameError("truncated binary frame"));
        }
        Ok(self.0.split_to(len))
    }

    fn string(&mut self, len: u8) -> Result<String, FrameError> {
        String::from_utf8(self.take(len.into())?.to_vec()).map_err(|_| FrameError("header is not UTF-8"))
    }
}

/// Decode a client's binary broadcast (kind 3).
pub fn decode_binary(frame: Bytes) -> Result<Incoming, FrameError> {
    let mut cursor = Cursor(frame);
    let header = cursor.take(7)?;
    let [kind, join_len, ref_len, topic_len, event_len, meta_len, encoding] = header[..] else {
        return Err(FrameError("truncated binary frame"));
    };
    if kind != CLIENT_BROADCAST {
        return Err(FrameError("unknown binary frame kind"));
    }
    let join_ref = cursor.string(join_len)?;
    let reference = cursor.string(ref_len)?;
    let topic = cursor.string(topic_len)?;
    let event = cursor.string(event_len)?;
    let metadata = cursor.string(meta_len)?;
    let data = cursor.0;
    let meta: Option<Value> = match metadata.as_str() {
        "" => None,
        text => Some(serde_json::from_str(text).map_err(|_| FrameError("metadata is not JSON"))?),
    };
    let broadcast = match encoding {
        ENCODING_BINARY => Broadcast::Binary { event, metadata, data },
        ENCODING_JSON => {
            let payload: Value = serde_json::from_slice(&data).map_err(|_| FrameError("payload is not JSON"))?;
            let mut body = json!({ "type": "broadcast", "event": event, "payload": payload });
            if let Some(meta) = meta {
                body["meta"] = meta;
            }
            Broadcast::Json(body)
        }
        _ => return Err(FrameError("unknown payload encoding")),
    };
    let some = |s: String| (!s.is_empty()).then_some(s);
    Ok(Incoming {
        join_ref: some(join_ref),
        reference: some(reference),
        topic,
        event: "broadcast".into(),
        body: Body::Broadcast(broadcast),
    })
}

/// Encode a JSON message for a connection.
pub fn encode(
    vsn: Vsn,
    join_ref: Option<&str>,
    reference: Option<&str>,
    topic: &str,
    event: &str,
    payload: &Value,
) -> Message {
    let frame = match vsn {
        Vsn::V1 => json!({
            "join_ref": join_ref, "ref": reference, "topic": topic, "event": event, "payload": payload
        }),
        Vsn::V2 => json!([join_ref, reference, topic, event, payload]),
    };
    Message::Text(frame.to_string().into())
}

/// Encode a binary broadcast (kind 4). `None` if a header field is too long.
pub fn encode_binary(topic: &str, event: &str, metadata: &str, data: &[u8]) -> Option<Message> {
    let mut frame = vec![
        SERVER_BROADCAST,
        u8::try_from(topic.len()).ok()?,
        u8::try_from(event.len()).ok()?,
        u8::try_from(metadata.len()).ok()?,
        ENCODING_BINARY,
    ];
    for part in [topic.as_bytes(), event.as_bytes(), metadata.as_bytes(), data] {
        frame.extend_from_slice(part);
    }
    Some(Message::Binary(frame.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client_frame(encoding: u8, metadata: &str, data: &[u8]) -> Bytes {
        let mut frame = vec![3, 1, 2, 10, 2, u8::try_from(metadata.len()).unwrap(), encoding];
        for part in [b"1".as_slice(), b"22", b"realtime:a", b"ev", metadata.as_bytes(), data] {
            frame.extend_from_slice(part);
        }
        frame.into()
    }

    #[test]
    fn decodes_both_text_serializers() {
        let v1 = decode_text(Vsn::V1, r#"{"topic":"t","event":"e","payload":{},"ref":"1"}"#).unwrap();
        let v2 = decode_text(Vsn::V2, r#"[null,"1","t","e",{}]"#).unwrap();
        assert_eq!(v1, v2);
        assert!(decode_text(Vsn::V2, "{}").is_err());
        assert!(decode_text(Vsn::V1, "[").is_err());
    }

    #[test]
    fn decodes_binary_broadcasts() {
        let frame = decode_binary(client_frame(1, r#"{"a":1}"#, br#"{"x":2}"#)).unwrap();
        assert_eq!((frame.topic.as_str(), frame.reference.as_deref()), ("realtime:a", Some("22")));
        let Body::Broadcast(Broadcast::Json(body)) = frame.body else { panic!("json") };
        assert_eq!(body, json!({ "type": "broadcast", "event": "ev", "payload": { "x": 2 }, "meta": { "a": 1 } }));
        let frame = decode_binary(client_frame(0, "", &[0, 255])).unwrap();
        assert!(matches!(frame.body, Body::Broadcast(Broadcast::Binary { data, .. }) if data.as_ref() == [0, 255]));
    }

    #[test]
    fn rejects_malformed_binary_frames_without_panicking() {
        let good = client_frame(1, "", b"{}");
        for len in 0..good.len() {
            assert!(decode_binary(good.slice(..len)).is_err(), "prefix of {len} bytes");
        }
        assert!(decode_binary(Bytes::from_static(&[9, 0, 0, 0, 0, 0, 0])).is_err());
        assert!(decode_binary(client_frame(7, "", b"")).is_err());
        assert!(decode_binary(client_frame(1, "{", b"{}")).is_err());
    }

    #[test]
    fn encodes_server_broadcasts() {
        let Some(Message::Binary(frame)) = encode_binary("t", "ev", "", &[7]) else { panic!("binary") };
        assert_eq!(frame.as_ref(), [4, 1, 2, 0, 0, b't', b'e', b'v', 7]);
        assert!(encode_binary(&"t".repeat(256), "e", "", &[]).is_none());
    }
}
