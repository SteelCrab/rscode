//! The message format of src/vs/base/parts/ipc/common/ipc.ts: `serialize` and `deserialize` (`DataType`, the
//! variable-length ints of `writeInt32VQL` and `readIntVQL`) and the headers `ChannelClient` and `ChannelServer`
//! send (`RequestType`, `ResponseType`).

use serde_json::Value;

/// A value as `serialize` writes it. `DataType.Buffer` and `DataType.VSBuffer` both read as `Buffer`; a `Buffer` is
/// written as a `VSBuffer`, which is what the server's channels take (`writeFile`'s content).
#[derive(Debug, Clone, PartialEq)]
pub enum IpcValue {
    Undefined,
    String(String),
    Buffer(Vec<u8>),
    Array(Vec<IpcValue>),
    /// `DataType.Object`: any other value, as JSON.
    Json(Value),
    Int(i32),
}

const UNDEFINED: u8 = 0;
const STRING: u8 = 1;
const BUFFER: u8 = 2;
const VS_BUFFER: u8 = 3;
const ARRAY: u8 = 4;
const OBJECT: u8 = 5;
const INT: u8 = 6;

impl IpcValue {
    /// The value of a JSON argument as `serialize` sees it: strings, arrays and 32-bit ints keep their own types.
    pub fn from_json(value: Value) -> IpcValue {
        match value {
            Value::String(text) => IpcValue::String(text),
            Value::Array(items) => IpcValue::Array(items.into_iter().map(IpcValue::from_json).collect()),
            Value::Number(number) if number.as_i64().is_some_and(|int| i32::try_from(int).is_ok()) => IpcValue::Int(number.as_i64().unwrap_or_default() as i32),
            other => IpcValue::Json(other),
        }
    }

    /// The value as JSON: `undefined` is `null`, a buffer an array of bytes.
    pub fn into_json(self) -> Value {
        match self {
            IpcValue::Undefined => Value::Null,
            IpcValue::String(text) => Value::String(text),
            IpcValue::Buffer(bytes) => Value::Array(bytes.into_iter().map(Value::from).collect()),
            IpcValue::Array(items) => Value::Array(items.into_iter().map(IpcValue::into_json).collect()),
            IpcValue::Json(value) => value,
            IpcValue::Int(int) => Value::from(int),
        }
    }

    pub fn into_bytes(self) -> Option<Vec<u8>> {
        match self {
            IpcValue::Buffer(bytes) => Some(bytes),
            _ => None,
        }
    }
}

pub fn serialize(out: &mut Vec<u8>, value: &IpcValue) {
    match value {
        IpcValue::Undefined => out.push(UNDEFINED),
        IpcValue::String(text) => {
            out.push(STRING);
            write_vql(out, text.len() as i32);
            out.extend_from_slice(text.as_bytes());
        }
        IpcValue::Buffer(bytes) => {
            out.push(VS_BUFFER);
            write_vql(out, bytes.len() as i32);
            out.extend_from_slice(bytes);
        }
        IpcValue::Array(items) => {
            out.push(ARRAY);
            write_vql(out, items.len() as i32);
            for item in items {
                serialize(out, item);
            }
        }
        IpcValue::Json(json) => {
            let text = json.to_string();
            out.push(OBJECT);
            write_vql(out, text.len() as i32);
            out.extend_from_slice(text.as_bytes());
        }
        IpcValue::Int(int) => {
            out.push(INT);
            write_vql(out, *int);
        }
    }
}

/// Reads one value at `*at`, moving `at` past it.
pub fn deserialize(data: &[u8], at: &mut usize) -> anyhow::Result<IpcValue> {
    let kind = *data.get(*at).ok_or_else(|| anyhow::anyhow!("ipc: truncated value"))?;
    *at += 1;
    let bytes = |at: &mut usize| -> anyhow::Result<&[u8]> {
        let len = read_vql(data, at)? as u32 as usize;
        let slice = data.get(*at..*at + len).ok_or_else(|| anyhow::anyhow!("ipc: truncated data"))?;
        *at += len;
        Ok(slice)
    };
    Ok(match kind {
        UNDEFINED => IpcValue::Undefined,
        STRING => IpcValue::String(String::from_utf8_lossy(bytes(at)?).into_owned()),
        BUFFER | VS_BUFFER => IpcValue::Buffer(bytes(at)?.to_vec()),
        ARRAY => {
            let len = read_vql(data, at)? as u32 as usize;
            let mut items = Vec::with_capacity(len.min(1024));
            for _ in 0..len {
                items.push(deserialize(data, at)?);
            }
            IpcValue::Array(items)
        }
        OBJECT => IpcValue::Json(serde_json::from_slice(bytes(at)?)?),
        INT => IpcValue::Int(read_vql(data, at)?),
        other => anyhow::bail!("ipc: unknown data type {other}"),
    })
}

/// `writeInt32VQL`: seven bits per byte, low first, of the value as an unsigned 32-bit number (`>>>`).
fn write_vql(out: &mut Vec<u8>, value: i32) {
    let mut value = value as u32;
    if value == 0 {
        out.push(0);
        return;
    }
    while value != 0 {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
    }
}

/// `readIntVQL`, whose `|=` and `<<` make a signed 32-bit number.
fn read_vql(data: &[u8], at: &mut usize) -> anyhow::Result<i32> {
    let mut value: u32 = 0;
    let mut shift = 0;
    loop {
        let byte = *data.get(*at).ok_or_else(|| anyhow::anyhow!("ipc: truncated int"))?;
        *at += 1;
        if shift < 32 {
            value |= ((byte & 0x7f) as u32) << shift;
        }
        if byte & 0x80 == 0 {
            return Ok(value as i32);
        }
        shift += 7;
    }
}

/// `RequestType`.
pub const REQUEST_PROMISE: i32 = 100;
pub const REQUEST_PROMISE_CANCEL: i32 = 101;
pub const REQUEST_EVENT_LISTEN: i32 = 102;
pub const REQUEST_EVENT_DISPOSE: i32 = 103;
/// `ResponseType`.
pub const RESPONSE_INITIALIZE: i32 = 200;
pub const RESPONSE_PROMISE_SUCCESS: i32 = 201;
pub const RESPONSE_PROMISE_ERROR: i32 = 202;
pub const RESPONSE_PROMISE_ERROR_OBJ: i32 = 203;
pub const RESPONSE_EVENT_FIRE: i32 = 204;

/// `ChannelClient.send` / `ChannelServer.send`: the header, then the body.
pub fn message(header: Vec<IpcValue>, body: &IpcValue) -> Vec<u8> {
    let mut out = Vec::new();
    serialize(&mut out, &IpcValue::Array(header));
    serialize(&mut out, body);
    out
}

/// A message's header ints and strings, and its body.
pub struct Incoming {
    pub header: Vec<IpcValue>,
    pub body: IpcValue,
}

impl Incoming {
    pub fn parse(data: &[u8]) -> anyhow::Result<Incoming> {
        let mut at = 0;
        let header = match deserialize(data, &mut at)? {
            IpcValue::Array(items) => items,
            other => anyhow::bail!("ipc: header is not an array: {other:?}"),
        };
        let body = if at < data.len() { deserialize(data, &mut at)? } else { IpcValue::Undefined };
        Ok(Incoming { header, body })
    }

    pub fn int(&self, index: usize) -> Option<i32> {
        match self.header.get(index)? {
            IpcValue::Int(int) => Some(*int),
            _ => None,
        }
    }

    pub fn string(&self, index: usize) -> Option<&str> {
        match self.header.get(index)? {
            IpcValue::String(text) => Some(text),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// ipc.test.ts `serialize/deserialize` round trips, with the byte layout of a string and a negative int.
    #[test]
    fn values_round_trip_as_upstream_writes_them() {
        let values = [
            IpcValue::Undefined,
            IpcValue::String("héllo".into()),
            IpcValue::Buffer(vec![1, 2, 255]),
            IpcValue::Array(vec![IpcValue::Int(1), IpcValue::String("a".into())]),
            IpcValue::Json(json!({ "a": [1, true, null] })),
            IpcValue::Int(0),
            IpcValue::Int(300),
            IpcValue::Int(-1),
            IpcValue::Int(i32::MAX),
        ];
        for value in values {
            let mut bytes = Vec::new();
            serialize(&mut bytes, &value);
            let mut at = 0;
            assert_eq!(deserialize(&bytes, &mut at).unwrap(), value);
            assert_eq!(at, bytes.len());
        }
        let mut bytes = Vec::new();
        serialize(&mut bytes, &IpcValue::String("ab".into()));
        assert_eq!(bytes, [STRING, 2, b'a', b'b']);
        let mut bytes = Vec::new();
        serialize(&mut bytes, &IpcValue::Int(-1));
        assert_eq!(bytes, [INT, 0xff, 0xff, 0xff, 0xff, 0x0f], "`>>>` makes -1 five bytes");
        let mut bytes = Vec::new();
        serialize(&mut bytes, &IpcValue::Int(300));
        assert_eq!(bytes, [INT, 0xac, 0x02]);
    }

    #[test]
    fn json_arguments_keep_strings_arrays_and_ints() {
        assert_eq!(IpcValue::from_json(json!(["a", 1, 2.5, { "b": 1 }])), IpcValue::Array(vec![IpcValue::String("a".into()), IpcValue::Int(1), IpcValue::Json(json!(2.5)), IpcValue::Json(json!({ "b": 1 }))]));
    }

    #[test]
    fn a_request_message_parses_back() {
        let data = message(vec![IpcValue::Int(REQUEST_PROMISE), IpcValue::Int(7), IpcValue::String("remoteFilesystem".into()), IpcValue::String("stat".into())], &IpcValue::Array(vec![]));
        let incoming = Incoming::parse(&data).unwrap();
        assert_eq!((incoming.int(0), incoming.int(1), incoming.string(2), incoming.string(3)), (Some(100), Some(7), Some("remoteFilesystem"), Some("stat")));
        assert_eq!(incoming.body, IpcValue::Array(vec![]));
    }
}
