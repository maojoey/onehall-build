//! What halls say to each other. A [`Wire`] is one frame addressed to a hall;
//! the headquarters relays it and stamps `from` from the authenticated link.
use super::model::{Envelope, FileMeta};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Wire {
    /// Hall id of the sender. Overwritten by the relay.
    #[serde(default)]
    pub from: String,
    /// Hall id of the sender. Overwritten by the relay.
    #[serde(default)]
    pub from_id: String,
    /// A hall name or id.
    pub to: String,
    pub frame: Frame,
    /// Raw bytes that travel with the frame (a file chunk, a body piece). Not
    /// part of the JSON: on a socket it is the binary tail of the message.
    #[serde(skip)]
    pub payload: Vec<u8>,
}

impl Wire {
    /// A frame for `to`; the relay fills in `from`.
    pub fn new(to: impl Into<String>, frame: Frame) -> Self {
        Self { from: String::new(), from_id: String::new(), to: to.into(), frame, payload: Vec::new() }
    }
    pub fn with_payload(mut self, payload: Vec<u8>) -> Self {
        self.payload = payload;
        self
    }

    /// `[u32 big-endian length of the JSON][JSON][payload]`: how a frame with
    /// bytes crosses a socket, with no base64 in between.
    pub fn encode_binary(&self) -> Option<Vec<u8>> {
        let head = serde_json::to_vec(self).ok()?;
        let mut out = Vec::with_capacity(4 + head.len() + self.payload.len());
        out.extend_from_slice(&(head.len() as u32).to_be_bytes());
        out.extend_from_slice(&head);
        out.extend_from_slice(&self.payload);
        Some(out)
    }
    pub fn decode_binary(bytes: &[u8]) -> Option<Self> {
        let len = u32::from_be_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
        let head = bytes.get(4..4usize.checked_add(len)?)?;
        let mut w: Wire = serde_json::from_slice(head).ok()?;
        w.payload = bytes[4 + len..].to_vec();
        Some(w)
    }
    /// Text for a frame without bytes, binary for one with.
    pub fn encode_text(&self) -> Option<String> {
        serde_json::to_string(self).ok()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Ack {
    Accepted { status: String },
    Duplicate { status: String },
    Denied { code: String, reason: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Frame {
    Dispatch { env: Envelope },
    DispatchAck { request_id: String, ack: Ack },
    Cancel { request_id: String },
    CancelAck { request_id: String, status: String },
    Update {
        request_id: String,
        status: String,
        result: String,
        #[serde(default)]
        files: Vec<FileMeta>,
    },
    /// `status` is the one being acknowledged; an ack of an older update must
    /// not hide a newer one that is still to be delivered.
    UpdateAck {
        request_id: String,
        #[serde(default)]
        status: String,
    },
    /// Ask a hall something (`members`) and wait for the matching reply.
    Query { qid: String, what: String },
    QueryReply { qid: String, data: Value },
    // File transfer. The receiver pulls: it says how far it has the file and
    // how much more it will take, the sender answers with chunks (bytes in
    // `Wire.payload`). Every state is on disk at both ends, so any of this can
    // be asked again after a drop or a restart.
    /// Receiver to sender: I hold `offset` bytes; send from there, up to
    /// `window` bytes. `resync`: forget what was in flight and restart at
    /// `offset`.
    XferWant { xfer_id: String, offset: u64, window: u64, #[serde(default)] resync: bool },
    XferChunk { xfer_id: String, offset: u64 },
    /// Receiver to sender: `complete`, `failed` (with `reason`) or `unknown`.
    XferDone { xfer_id: String, status: String, #[serde(default)] reason: String },
    /// Either end: stop, and forget the partial file.
    XferCancel { xfer_id: String, #[serde(default)] reason: String },
    /// Sender to receiver: how is this one? Answered with Want, Done or Cancel.
    XferQuery { xfer_id: String },

    /// Sent by the headquarters when a branch connects.
    Hello {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<String>,
    },
    /// A relay-side refusal, e.g. no such hall.
    Refused { request_id: String, code: String, reason: String },

    // Gateway (P5). Only the headquarters sends `Http` and `Ws*` to a branch,
    // and only a branch answers it; the relay refuses them between branches.
    /// An HTTP request for the branch: `target` is `hall` (its own API) or
    /// `codeg` (the Codeg web server beside it).
    Http {
        rid: String,
        target: String,
        method: String,
        path: String,
        #[serde(default)]
        headers: Vec<(String, String)>,
        #[serde(default)]
        body_b64: String,
    },
    HttpRes {
        rid: String,
        status: u16,
        #[serde(default)]
        headers: Vec<(String, String)>,
        #[serde(default)]
        body_b64: String,
    },
    /// Open a WebSocket to the branch's Codeg. `protocols` are what the
    /// browser offered.
    WsOpen {
        rid: String,
        path: String,
        #[serde(default)]
        protocols: Vec<String>,
    },
    WsOpened {
        rid: String,
        ok: bool,
        #[serde(default)]
        protocol: String,
        #[serde(default)]
        reason: String,
    },
    WsData {
        rid: String,
        binary: bool,
        #[serde(default)]
        data_b64: String,
    },
    WsClose { rid: String },

    // Streamed HTTP (files): the request and the answer are a head and then
    // pieces (`Wire.payload`), each piece acknowledged so a slow side slows
    // the other instead of filling memory.
    StreamReq {
        rid: String,
        method: String,
        path: String,
        #[serde(default)]
        headers: Vec<(String, String)>,
    },
    StreamRes {
        rid: String,
        status: u16,
        #[serde(default)]
        headers: Vec<(String, String)>,
    },
    StreamData { rid: String, seq: u64 },
    StreamAck { rid: String, seq: u64 },
    StreamEnd { rid: String },
    StreamAbort { rid: String },
}

impl Frame {
    /// Gateway frames carry proxied web traffic, not cross-hall work.
    pub fn is_gateway(&self) -> bool {
        matches!(
            self,
            Self::Http { .. }
                | Self::HttpRes { .. }
                | Self::WsOpen { .. }
                | Self::WsOpened { .. }
                | Self::WsData { .. }
                | Self::WsClose { .. }
                | Self::StreamReq { .. }
                | Self::StreamRes { .. }
                | Self::StreamData { .. }
                | Self::StreamAck { .. }
                | Self::StreamEnd { .. }
                | Self::StreamAbort { .. }
        )
    }
    /// File transfer frames: they must be handled in the order they arrived.
    pub fn is_xfer(&self) -> bool {
        matches!(
            self,
            Self::XferWant { .. }
                | Self::XferChunk { .. }
                | Self::XferDone { .. }
                | Self::XferCancel { .. }
                | Self::XferQuery { .. }
        )
    }
    /// Frames that carry a lot of bytes: they wait behind control frames.
    /// A stream's end travels with its data, or it could overtake the last pieces.
    pub fn is_bulk(&self) -> bool {
        matches!(self, Self::XferChunk { .. } | Self::StreamData { .. } | Self::StreamEnd { .. })
    }
}
