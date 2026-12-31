// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! ned-api accepts an absent `jsonrpc`. A null error counts as absent, a null result as present.

use std::borrow::Cow;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::io::Write as _;
use std::sync::Arc;

use memchr::memchr2;
use serde::de::{DeserializeOwned, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;
use tokio_util::bytes::Bytes;

use crate::error::{PeerError, RpcError};
use crate::framing::Frame;

/// A slice retains its whole frame. Copy out small values kept long-term.
#[derive(Clone)]
pub struct RawJson {
    text: Bytes,
    /// The text holds no raw newline, so the NDJSON writer can skip its scan.
    one_line: bool,
}

impl RawJson {
    pub fn null() -> Self {
        Self {
            text: Bytes::from_static(b"null"),
            one_line: true,
        }
    }

    pub fn encode<T: Serialize + ?Sized>(value: &T) -> Result<Self, PeerError> {
        let bytes = serde_json::to_vec(value).map_err(PeerError::Encode)?;
        Ok(Self::from_valid(bytes.into()))
    }

    pub fn parse(bytes: Bytes) -> Result<Self, PeerError> {
        serde_json::from_str::<IgnoredAny>(utf8(&bytes).map_err(PeerError::Decode)?)
            .map_err(PeerError::Decode)?;
        Ok(Self::from_valid(bytes))
    }

    fn from_valid(text: Bytes) -> Self {
        // Even compact JSON can contain multiline raw values. Only the NDJSON writer needs to check.
        Self {
            text,
            one_line: false,
        }
    }

    fn slice(frame: &Bytes, value: &RawValue) -> Self {
        Self::from_valid(frame.slice_ref(value.get().as_bytes()))
    }

    pub fn decode<T: DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        serde_json::from_str(utf8(&self.text)?)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.text
    }

    pub fn len(&self) -> usize {
        self.text.len()
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Whether the text is exactly `null`, without surrounding whitespace.
    pub fn is_null(&self) -> bool {
        &self.text[..] == b"null"
    }

    pub fn into_bytes(self) -> Bytes {
        self.text
    }

    pub(crate) fn is_one_line(&self) -> bool {
        self.one_line
    }
}

/// Values compare by their text.
impl PartialEq for RawJson {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

impl Eq for RawJson {}

impl Hash for RawJson {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.text.hash(state);
    }
}

impl fmt::Debug for RawJson {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const SHOWN: usize = 200;
        let text = String::from_utf8_lossy(&self.text[..self.text.len().min(SHOWN)]);
        if self.text.len() > SHOWN {
            write!(f, "RawJson({text}… {} bytes)", self.text.len())
        } else {
            write!(f, "RawJson({text})")
        }
    }
}

impl fmt::Display for RawJson {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&String::from_utf8_lossy(&self.text))
    }
}

impl Serialize for RawJson {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let text = utf8(&self.text).map_err(serde::ser::Error::custom)?;
        let raw: &RawValue = serde_json::from_str(text).map_err(serde::ser::Error::custom)?;
        raw.serialize(serializer)
    }
}

/// A request id: an integer or a string (JSON-RPC 2.0 also allows fractions and `null`, which ned refuses).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Id {
    Int(i64),
    Str(Arc<str>),
}

impl Id {
    fn from_raw(raw: &RawValue) -> Option<Id> {
        let text = raw.get();
        match text.as_bytes().first()? {
            b'"' => serde_json::from_str::<String>(text)
                .ok()
                .map(|s| Id::Str(s.into())),
            b'-' | b'0'..=b'9' => text.parse().ok().map(Id::Int),
            _ => None,
        }
    }

    fn write(&self, out: &mut Vec<u8>) -> Result<(), PeerError> {
        match self {
            Id::Int(n) => write!(out, "{n}").map_err(|e| PeerError::Encode(serde_json::Error::io(e))),
            Id::Str(s) => serde_json::to_writer(out, &**s).map_err(PeerError::Encode),
        }
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Id::Int(n) => write!(f, "{n}"),
            Id::Str(s) => write!(f, "{s:?}"),
        }
    }
}

impl From<i64> for Id {
    fn from(n: i64) -> Self {
        Id::Int(n)
    }
}

impl From<&str> for Id {
    fn from(s: &str) -> Self {
        Id::Str(s.into())
    }
}

impl Serialize for Id {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Id::Int(n) => serializer.serialize_i64(*n),
            Id::Str(s) => serializer.serialize_str(s),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Request {
    pub id: Id,
    pub method: String,
    pub params: Option<RawJson>,
}

impl Request {
    /// Absent parameters decode as `null`. Offload large values with `Offload::params`.
    pub fn params<T: DeserializeOwned>(&self) -> Result<T, RpcError> {
        decode_params(self.params.as_ref())
    }
}

#[derive(Clone, Debug)]
pub struct Notification {
    pub method: String,
    pub params: Option<RawJson>,
}

impl Notification {
    pub fn params<T: DeserializeOwned>(&self) -> Result<T, RpcError> {
        decode_params(self.params.as_ref())
    }
}

fn decode_params<T: DeserializeOwned>(params: Option<&RawJson>) -> Result<T, RpcError> {
    let decoded = match params {
        Some(raw) => raw.decode(),
        None => serde_json::from_slice(b"null"),
    };
    decoded.map_err(RpcError::invalid_params)
}

#[derive(Clone, Debug)]
pub enum Message {
    Request(Request),
    Notification(Notification),
    /// An `id` of `null` means the remote could not identify the request.
    Response {
        id: Option<Id>,
        result: Result<RawJson, RpcError>,
    },
}

#[derive(Clone, Debug)]
pub struct Malformed {
    pub id: Option<Id>,
    /// Boxing keeps the error small even when serde_json preserves object order.
    pub error: Box<RpcError>,
}

impl Malformed {
    fn new(id: Option<Id>, error: RpcError) -> Self {
        Self {
            id,
            error: Box::new(error),
        }
    }
}

/// Checking the frame once lets serde skip UTF-8 checks on individual strings.
fn utf8(bytes: &[u8]) -> Result<&str, serde_json::Error> {
    std::str::from_utf8(bytes).map_err(<serde_json::Error as serde::de::Error>::custom)
}

#[derive(Deserialize)]
#[serde(bound = "T: Deserialize<'de>")]
struct Envelope<'a, T> {
    #[serde(default, borrow, deserialize_with = "present")]
    jsonrpc: Option<&'a RawValue>,
    #[serde(default, borrow, deserialize_with = "present")]
    id: Option<&'a RawValue>,
    #[serde(default, borrow, deserialize_with = "present")]
    method: Option<&'a RawValue>,
    #[serde(default, borrow, deserialize_with = "present")]
    params: Option<&'a RawValue>,
    #[serde(default, deserialize_with = "present")]
    result: Option<T>,
    #[serde(default, borrow, deserialize_with = "present")]
    error: Option<&'a RawValue>,
}

impl<T> Envelope<'_, T> {
    fn check_version(&self) -> Result<(), RpcError> {
        if let Some(version) = self.jsonrpc
            && version.get() != r#""2.0""#
            && serde_json::from_str::<Cow<'_, str>>(version.get())
                .ok()
                .as_deref()
                != Some("2.0")
        {
            return Err(RpcError::invalid_request("the jsonrpc version is not \"2.0\""));
        }
        Ok(())
    }

    fn outcome(self) -> Result<T, RpcError> {
        self.check_version()?;
        // Neither reply path may run a method sent alongside a result or error.
        if self.method.is_some() {
            return Err(RpcError::invalid_request("a response cannot have a method"));
        }
        let error = self.error.filter(|error| error.get() != "null");
        match (self.result, error) {
            (Some(result), None) => Ok(result),
            (None, Some(error)) => Err(serde_json::from_str::<RpcError>(error.get())
                .unwrap_or_else(|why| RpcError::invalid_request(format!("malformed error object: {why}")))),
            _ => Err(RpcError::invalid_request(
                "a response needs exactly one of result and error",
            )),
        }
    }
}

/// A plain `Option` would treat the valid `"result": null` as absent.
fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

pub fn parse(frame: Bytes) -> Result<Message, Malformed> {
    let text = utf8(&frame).map_err(|error| Malformed::new(None, RpcError::parse_error(error)))?;
    match text.bytes().find(|b| !b.is_ascii_whitespace()) {
        Some(b'{') => {}
        Some(b'[') => {
            return Err(Malformed::new(
                None,
                RpcError::invalid_request("batches are not supported"),
            ));
        }
        _ => {
            let error = match serde_json::from_str::<IgnoredAny>(text) {
                Ok(_) => RpcError::invalid_request("a message is a JSON object"),
                Err(error) => RpcError::parse_error(error),
            };
            return Err(Malformed::new(None, error));
        }
    }
    let envelope: Envelope<'_, &RawValue> = match serde_json::from_str(text) {
        Ok(envelope) => envelope,
        Err(error) => return unreadable_response(text, error),
    };
    let raw = |value: &RawValue| RawJson::slice(&frame, value);
    let has_outcome = envelope.result.is_some() || envelope.error.is_some_and(|error| error.get() != "null");
    let method = match envelope.method {
        Some(method) if !has_outcome => method,
        _ => return response(envelope, raw),
    };
    let id = match envelope.id {
        None => None,
        Some(value) => Some(Id::from_raw(value).ok_or_else(|| {
            Malformed::new(
                None,
                RpcError::invalid_request("the id is neither an integer nor a string"),
            )
        })?),
    };
    let refuse = |error| Malformed::new(id.clone(), error);
    envelope.check_version().map_err(refuse)?;
    let method: String = serde_json::from_str(method.get())
        .map_err(|_| refuse(RpcError::invalid_request("the method is not a string")))?;
    let params = envelope.params.map(raw);
    Ok(match id {
        Some(id) => Message::Request(Request { id, method, params }),
        None => Message::Notification(Notification { method, params }),
    })
}

/// Even malformed replies must reach their caller or it will wait indefinitely.
fn response(
    envelope: Envelope<'_, &RawValue>,
    raw: impl Fn(&RawValue) -> RawJson,
) -> Result<Message, Malformed> {
    let Some(id) = envelope.id else {
        return Err(Malformed::new(
            None,
            RpcError::invalid_request("a message needs a method or an id"),
        ));
    };
    Ok(Message::Response {
        id: Id::from_raw(id),
        result: envelope.outcome().map(raw),
    })
}

/// Recover an unambiguous request ID even if duplicate members broke envelope parsing.
fn unreadable_response(text: &str, error: serde_json::Error) -> Result<Message, Malformed> {
    let refused = |error| Err(Malformed::new(None, RpcError::parse_error(error)));
    let Ok(members) = serde_json::from_str::<Members<'_>>(text) else {
        return refused(error);
    };
    let mut ids = members.ids.iter().map(|id| Id::from_raw(id));
    let id = match ids.next() {
        Some(Some(id)) if members.outcome => id,
        _ => return refused(error),
    };
    if ids.any(|other| other.as_ref() != Some(&id)) {
        return refused(error);
    }
    Ok(Message::Response {
        id: Some(id),
        result: Err(RpcError::invalid_request(format!("malformed response: {error}"))),
    })
}

#[derive(Default)]
struct Members<'a> {
    ids: Vec<&'a RawValue>,
    method: bool,
    outcome: bool,
}

impl<'de> Deserialize<'de> for Members<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visit;
        impl<'de> Visitor<'de> for Visit {
            type Value = Members<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Members<'de>, A::Error> {
                let mut members = Members::default();
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match &*key {
                        "id" => members.ids.push(map.next_value()?),
                        "method" => {
                            members.method = true;
                            map.next_value::<IgnoredAny>()?;
                        }
                        "result" | "error" => {
                            members.outcome = true;
                            map.next_value::<IgnoredAny>()?;
                        }
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(members)
            }
        }
        deserializer.deserialize_map(Visit)
    }
}

/// Probe for an integer ID before `result` so the caller can decode the frame in one pass.
/// Fall back to full parsing on `None`. A match does not validate the rest of the frame.
pub fn reply_id(frame: &[u8]) -> Option<i64> {
    // The probe runs on the reader before large frames can go to the CPU pool.
    const MAX_HEAD: usize = 256;
    let mut head = Head {
        text: &frame[..frame.len().min(MAX_HEAD)],
        at: 0,
    };
    head.take(b'{')?;
    let (mut id, mut version) = (None, false);
    loop {
        match head.key()? {
            b"result" => return id,
            b"id" if id.is_none() => id = Some(head.integer()?),
            b"jsonrpc" if !version => {
                head.literal(br#""2.0""#)?;
                version = true;
            }
            _ => return None,
        }
        head.take(b',')?;
    }
}

struct Head<'a> {
    text: &'a [u8],
    at: usize,
}

impl<'a> Head<'a> {
    fn take(&mut self, byte: u8) -> Option<()> {
        self.skip_whitespace();
        (self.text.get(self.at) == Some(&byte)).then(|| self.at += 1)
    }

    fn literal(&mut self, literal: &[u8]) -> Option<()> {
        self.skip_whitespace();
        self.text[self.at..]
            .starts_with(literal)
            .then(|| self.at += literal.len())
    }

    fn key(&mut self) -> Option<&'a [u8]> {
        self.take(b'"')?;
        let start = self.at;
        let len = memchr2(b'"', b'\\', &self.text[start..])?;
        let end = start + len;
        if self.text[end] != b'"' {
            return None;
        }
        self.at = end + 1;
        self.take(b':')?;
        Some(&self.text[start..end])
    }

    fn integer(&mut self) -> Option<i64> {
        self.skip_whitespace();
        let start = self.at;
        let sign = usize::from(self.text.get(start) == Some(&b'-'));
        let digits = self.text[start + sign..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        self.at = start + sign + digits;
        std::str::from_utf8(&self.text[start..self.at]).ok()?.parse().ok()
    }

    fn skip_whitespace(&mut self) {
        while let Some(b' ' | b'\t' | b'\n' | b'\r') = self.text.get(self.at) {
            self.at += 1;
        }
    }
}

/// An invalid version or conflicting outcomes count as remote errors.
pub fn decode_reply<T: DeserializeOwned>(frame: &[u8]) -> Result<T, PeerError> {
    reply(utf8(frame).map_err(PeerError::Decode)?)
}

pub(crate) fn raw_reply(frame: Bytes) -> Result<RawJson, PeerError> {
    let result: &RawValue = reply(utf8(&frame).map_err(PeerError::Decode)?)?;
    Ok(RawJson::slice(&frame, result))
}

fn reply<'a, T: Deserialize<'a>>(text: &'a str) -> Result<T, PeerError> {
    let envelope: Envelope<'_, T> = serde_json::from_str(text).map_err(PeerError::Decode)?;
    envelope.outcome().map_err(PeerError::Remote)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dialect {
    pub cancel_method: &'static str,
    pub cancel_field: CancelField,
    /// A ready reply wins over cancellation. Otherwise LSP requires a cancellation reply and MCP forbids it.
    pub answers_cancelled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelField {
    Id,
    RequestId,
}

impl Dialect {
    pub const LSP: Dialect = Dialect {
        cancel_method: "$/cancelRequest",
        cancel_field: CancelField::Id,
        answers_cancelled: true,
    };

    pub const NED_API: Dialect = Dialect {
        cancel_method: "$/cancel_request",
        cancel_field: CancelField::Id,
        answers_cancelled: true,
    };

    pub const ACP: Dialect = Dialect {
        cancel_method: "$/cancel_request",
        cancel_field: CancelField::RequestId,
        answers_cancelled: true,
    };

    pub const MCP: Dialect = Dialect {
        cancel_method: "notifications/cancelled",
        cancel_field: CancelField::RequestId,
        answers_cancelled: false,
    };

    pub(crate) fn cancelled_id(&self, params: &RawJson) -> Option<Id> {
        #[derive(Deserialize)]
        struct CancelParams<'a> {
            #[serde(default, borrow)]
            id: Option<&'a RawValue>,
            #[serde(default, borrow, rename = "requestId")]
            request_id: Option<&'a RawValue>,
        }
        let params: CancelParams<'_> = serde_json::from_slice(params.as_bytes()).ok()?;
        let named = match self.cancel_field {
            CancelField::Id => params.id,
            CancelField::RequestId => params.request_id,
        };
        Id::from_raw(named?)
    }

    pub(crate) fn cancel(&self, id: i64) -> Result<Frame, PeerError> {
        let field = match self.cancel_field {
            CancelField::Id => "id",
            CancelField::RequestId => "requestId",
        };
        let mut params = Vec::with_capacity(32);
        write!(params, r#"{{"{field}":{id}}}"#).map_err(|e| PeerError::Encode(serde_json::Error::io(e)))?;
        let params = RawJson {
            text: Bytes::from(params),
            one_line: true,
        };
        call_raw(None, self.cancel_method, Some(params))
    }
}

fn head(id: Option<i64>, method: &str) -> Result<Vec<u8>, PeerError> {
    let mut out = Vec::with_capacity(48 + method.len());
    out.extend_from_slice(br#"{"jsonrpc":"2.0""#);
    if let Some(id) = id {
        write!(out, r#","id":{id}"#).map_err(|e| PeerError::Encode(serde_json::Error::io(e)))?;
    }
    out.extend_from_slice(br#","method":"#);
    serde_json::to_writer(&mut out, method).map_err(PeerError::Encode)?;
    Ok(out)
}

pub(crate) fn call<P: Serialize + ?Sized>(
    id: Option<i64>,
    method: &str,
    params: &P,
) -> Result<Frame, PeerError> {
    let mut out = head(id, method)?;
    let without_params = out.len();
    out.extend_from_slice(br#","params":"#);
    let start = out.len();
    serde_json::to_writer(&mut out, params).map_err(PeerError::Encode)?;
    // A method without parameters sends none: `null` is no structured value (JSON-RPC 2.0 §4.2).
    if &out[start..] == b"null" {
        out.truncate(without_params);
    }
    out.push(b'}');
    Ok(Frame::new(out))
}

pub(crate) fn call_raw(id: Option<i64>, method: &str, params: Option<RawJson>) -> Result<Frame, PeerError> {
    let mut out = head(id, method)?;
    match params {
        Some(params) if params.as_bytes().trim_ascii() != b"null" => {
            out.extend_from_slice(br#","params":"#);
            let one_line = params.is_one_line();
            let frame = Frame::from_parts(Bytes::from(out), params.into_bytes(), Bytes::from_static(b"}"));
            Ok(frame.known_one_line(one_line))
        }
        _ => {
            out.push(b'}');
            Ok(Frame::new(out).known_one_line(true))
        }
    }
}

pub(crate) fn answer(id: &Id, reply: &Result<RawJson, RpcError>) -> Result<Frame, PeerError> {
    let result = match reply {
        Ok(result) => result,
        Err(error) => return error_answer(Some(id), error),
    };
    let mut out = Vec::with_capacity(40);
    out.extend_from_slice(br#"{"jsonrpc":"2.0","id":"#);
    id.write(&mut out)?;
    out.extend_from_slice(br#","result":"#);
    let frame = Frame::from_parts(
        Bytes::from(out),
        result.clone().into_bytes(),
        Bytes::from_static(b"}"),
    );
    Ok(frame.known_one_line(result.is_one_line()))
}

pub(crate) fn error_answer(id: Option<&Id>, error: &RpcError) -> Result<Frame, PeerError> {
    #[derive(Serialize)]
    struct ErrorAnswer<'a> {
        jsonrpc: &'static str,
        id: Option<&'a Id>,
        error: &'a RpcError,
    }
    let answer = ErrorAnswer {
        jsonrpc: "2.0",
        id,
        error,
    };
    serde_json::to_vec(&answer)
        .map(|bytes| Frame::new(bytes).known_one_line(true))
        .map_err(PeerError::Encode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::code;

    fn read(text: &str) -> Result<Message, Malformed> {
        parse(Bytes::copy_from_slice(text.as_bytes()))
    }

    #[test]
    fn malformed_messages_say_what_to_answer() {
        let fails = |text: &str| read(text).unwrap_err();
        assert_eq!(fails("{nope").error.code, code::PARSE_ERROR);
        let not_utf8 = parse(Bytes::from_static(b"{\"method\":\"\xff\"}")).unwrap_err();
        assert_eq!(not_utf8.error.code, code::PARSE_ERROR);
        assert_eq!(fails("[]").error.code, code::INVALID_REQUEST);
        assert_eq!(fails("42").error.code, code::INVALID_REQUEST);
        assert_eq!(fails(r#"{"jsonrpc":"2.0"}"#).error.code, code::INVALID_REQUEST);
        let bad_id = fails(r#"{"id":1.5,"method":"m"}"#);
        assert_eq!((bad_id.id, bad_id.error.code), (None, code::INVALID_REQUEST));
        let old = fails(r#"{"jsonrpc":"1.0","id":3,"method":"m"}"#);
        assert_eq!(
            (old.id, old.error.code),
            (Some(Id::Int(3)), code::INVALID_REQUEST)
        );
        assert_eq!(fails(r#"{"id":3,"method":4}"#).id, Some(Id::Int(3)));
    }

    #[test]
    fn outgoing_messages_are_compact_and_drop_null_params() {
        let frame = call(Some(1), "shutdown", &()).unwrap();
        assert_eq!(
            &frame.to_bytes()[..],
            br#"{"jsonrpc":"2.0","id":1,"method":"shutdown"}"#
        );
        let frame = call(None, "a\"b", &serde_json::json!({"x": "line\n"})).unwrap();
        assert_eq!(
            &frame.to_bytes()[..],
            br#"{"jsonrpc":"2.0","method":"a\"b","params":{"x":"line\n"}}"#
        );
        let raw = RawJson::encode(&[1, 2]).unwrap();
        let frame = call_raw(Some(9), "m", Some(raw.clone())).unwrap();
        assert_eq!(
            frame.parts().nth(1).unwrap().as_ptr(),
            raw.as_bytes().as_ptr(),
            "not copied"
        );
        assert_eq!(
            &frame.to_bytes()[..],
            br#"{"jsonrpc":"2.0","id":9,"method":"m","params":[1,2]}"#
        );
        let frame = answer(&Id::from("s"), &Ok(RawJson::null())).unwrap();
        assert_eq!(
            &frame.to_bytes()[..],
            br#"{"jsonrpc":"2.0","id":"s","result":null}"#
        );
        let frame = error_answer(None, &RpcError::cancelled()).unwrap();
        assert_eq!(
            &frame.to_bytes()[..],
            br#"{"jsonrpc":"2.0","id":null,"error":{"code":-32800,"message":"request cancelled","data":{"kind":"cancelled"}}}"#
        );
    }

    #[test]
    fn duplicate_reply_ids_are_rejected_on_both_paths() {
        for text in [r#"{"id":1,"id":2,"result":42}"#, r#"{"id":1,"result":42,"id":2}"#] {
            assert!(read(text).is_err());
            assert!(matches!(
                decode_reply::<u8>(text.as_bytes()),
                Err(PeerError::Decode(_))
            ));
            assert!(matches!(
                raw_reply(Bytes::from_static(text.as_bytes())),
                Err(PeerError::Decode(_))
            ));
        }
    }
}
