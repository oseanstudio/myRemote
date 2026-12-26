//! OPACK binary serialization for Companion Link.
//!
//! Apple decodes sized integers as signed. Leave room for the sign bit
//! when sending positive values such as listen ports and session IDs.
//! Keep the raw bits of received identifiers for unsigned clients too.

use std::fmt;

/// An OPACK value. Dicts preserve insertion order, like Python dicts.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Uuid([u8; 16]),
    /// Absolute time (0x06), decoded as a raw little-endian u64 like the
    /// Python reference does.
    Time(u64),
    Int(u64),
    /// Echo the original representation of ambiguous incoming integers.
    WireInt(WireInt),
    Double(f64),
    Str(String),
    Bytes(Vec<u8>),
    Array(Vec<Value>),
    Dict(Vec<(Value, Value)>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WireInt {
    marker: u8,
    bits: u64,
}

impl Value {
    pub fn as_dict(&self) -> Option<&Vec<(Value, Value)>> {
        match self {
            Value::Dict(entries) => Some(entries),
            _ => None,
        }
    }

    /// Look up `key` in a dict value.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.as_dict()?.iter().find_map(|(k, v)| match k {
            Value::Str(s) if s == key => Some(v),
            _ => None,
        })
    }

    pub fn as_int(&self) -> Option<u64> {
        match self {
            Value::Int(i) => Some(*i),
            Value::WireInt(i) => Some(i.bits),
            _ => None,
        }
    }

    pub fn as_float(&self) -> Option<f64> {
        match self {
            Value::Double(f) => Some(*f),
            Value::Int(i) => Some(*i as f64),
            Value::WireInt(i) => Some(i.bits as f64),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Value::Bytes(b) => Some(b),
            _ => None,
        }
    }

    pub fn str(s: &str) -> Value {
        Value::Str(s.to_string())
    }

    pub fn int(i: u64) -> Value {
        Value::Int(i)
    }

    pub fn dict(entries: Vec<(Value, Value)>) -> Value {
        Value::Dict(entries)
    }

    pub fn kv(key: &str, value: Value) -> (Value, Value) {
        (Value::str(key), value)
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => write!(f, "None"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Uuid(u) => write!(f, "uuid:{}", hexish(u)),
            Value::Time(t) => write!(f, "time:{t}"),
            Value::Int(i) => write!(f, "{i}"),
            Value::WireInt(i) => write!(f, "{}", i.bits),
            Value::Double(d) => write!(f, "{d}"),
            Value::Str(s) => write!(f, "{s:?}"),
            Value::Bytes(b) => write!(f, "<bytes:{}>", b.len()),
            Value::Array(items) => {
                write!(f, "[")?;
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{item}")?;
                }
                write!(f, "]")
            }
            Value::Dict(entries) => {
                write!(f, "{{")?;
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{k}: {v}")?;
                }
                write!(f, "}}")
            }
        }
    }
}

fn hexish(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpackError(pub String);

impl fmt::Display for OpackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "OPACK error: {}", self.0)
    }
}

impl std::error::Error for OpackError {}

/// Pack a value with OPACK.
pub fn pack(data: &Value) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    pack_inner(data, &mut out, &mut Vec::with_capacity(8));
    out
}

fn pack_inner(data: &Value, out: &mut Vec<u8>, objects: &mut Vec<std::ops::Range<usize>>) {
    let start = out.len();
    match data {
        Value::Null => out.push(0x04),
        Value::Bool(b) => out.push(if *b { 1 } else { 2 }),
        Value::Uuid(u) => {
            out.push(0x05);
            out.extend_from_slice(u);
        }
        Value::Time(t) => {
            out.push(0x06);
            out.extend_from_slice(&t.to_le_bytes());
        }
        Value::WireInt(i) => {
            out.push(i.marker);
            if i.marker != 0x07 {
                let size = 1 << (i.marker - 0x30);
                out.extend_from_slice(&i.bits.to_le_bytes()[..size]);
            }
        }
        Value::Int(i) => {
            if *i < 0x28 {
                out.push((*i as u8) + 8);
            } else if *i <= i8::MAX as u64 {
                out.extend_from_slice(&[0x30, *i as u8]);
            } else if *i <= i16::MAX as u64 {
                out.push(0x31);
                out.extend_from_slice(&(*i as u16).to_le_bytes());
            } else if *i <= i32::MAX as u64 {
                out.push(0x32);
                out.extend_from_slice(&(*i as u32).to_le_bytes());
            } else {
                out.push(0x33);
                out.extend_from_slice(&i.to_le_bytes());
            }
        }
        Value::Double(d) => {
            out.push(0x36);
            out.extend_from_slice(&d.to_le_bytes());
        }
        Value::Str(s) => pack_blob(out, s.as_bytes(), [0x40, 0x61, 0x62, 0x64]),
        Value::Bytes(b) => pack_blob(out, b, [0x70, 0x91, 0x92, 0x93]),
        Value::Array(items) => {
            out.push(0xD0 + items.len().min(0xF) as u8);
            for item in items {
                pack_inner(item, out, objects);
            }
            if items.len() >= 0xF {
                out.push(0x03);
            }
            return;
        }
        Value::Dict(entries) => {
            out.push(0xE0 + entries.len().min(0xF) as u8);
            for (key, value) in entries {
                pack_inner(key, out, objects);
                pack_inner(value, out, objects);
            }
            if entries.len() >= 0xF {
                out.push(0x03);
            }
            return;
        }
    }

    // Only multi-byte scalars have reference slots. Compare the wire bytes,
    // including the integer width, and keep offsets valid across reallocations.
    let packed = &out[start..];
    if packed.len() > 1 {
        if let Some(index) = objects
            .iter()
            .position(|range| &out[range.clone()] == packed)
        {
            out.truncate(start);
            if index < 0x21 {
                out.push(0xA0 + index as u8);
            } else if index <= 0xFF {
                out.extend_from_slice(&[0xC1, index as u8]);
            } else {
                out.push(0xC2);
                out.extend_from_slice(&(index as u16).to_le_bytes());
            }
        } else {
            objects.push(start..out.len());
        }
    }
}

fn pack_blob(out: &mut Vec<u8>, bytes: &[u8], [inline, byte, short, wide]: [u8; 4]) {
    let len = bytes.len();
    if len <= 0x20 {
        out.push(inline + len as u8);
    } else if len <= 0xFF {
        out.extend_from_slice(&[byte, len as u8]);
    } else if len <= 0xFFFF {
        out.push(short);
        out.extend_from_slice(&(len as u16).to_le_bytes());
    } else {
        out.push(wide);
        out.extend_from_slice(&(len as u32).to_le_bytes());
    }
    out.extend_from_slice(bytes);
}

/// Unpack OPACK data, returning the value and the remaining bytes.
pub fn unpack(data: &[u8]) -> Result<(Value, &[u8]), OpackError> {
    let mut objects = Vec::new();
    let mut remaining_budget = 256 * 1024;
    unpack_inner(data, &mut objects, 0, &mut remaining_budget)
}

fn unpack_inner<'a>(
    data: &'a [u8],
    objects: &mut Vec<Literal<'a>>,
    depth: usize,
    budget: &mut usize,
) -> Result<(Value, &'a [u8]), OpackError> {
    let err = |msg: &str| OpackError(msg.to_string());
    if depth >= 32 {
        return Err(err("OPACK nesting limit exceeded"));
    }
    spend(budget, std::mem::size_of::<Value>())?;
    if data.is_empty() {
        return Err(err("empty input"));
    }
    let marker = data[0];
    let decoded = match marker {
        m if (m & 0xF0) == 0xD0 => {
            let count = (m & 0xF) as usize;
            let mut output = Vec::with_capacity(if count == 0xF { 0 } else { count });
            let mut ptr: &[u8] = &data[1..];
            if count == 0xF {
                loop {
                    if ptr.is_empty() {
                        return Err(err("unterminated endless list"));
                    }
                    if ptr[0] == 0x03 {
                        break;
                    }
                    let (item, rest) = unpack_inner(ptr, objects, depth + 1, budget)?;
                    output.push(item);
                    ptr = rest;
                }
                ptr = &ptr[1..];
            } else {
                for _ in 0..count {
                    let (item, rest) = unpack_inner(ptr, objects, depth + 1, budget)?;
                    output.push(item);
                    ptr = rest;
                }
            }
            (Value::Array(output), ptr)
        }
        m if (m & 0xE0) == 0xE0 => {
            let count = (m & 0xF) as usize;
            let mut output = Vec::with_capacity(if count == 0xF { 0 } else { count });
            let mut ptr: &[u8] = &data[1..];
            if count == 0xF {
                loop {
                    if ptr.is_empty() {
                        return Err(err("unterminated endless dict"));
                    }
                    if ptr[0] == 0x03 {
                        break;
                    }
                    let (key, rest) = unpack_inner(ptr, objects, depth + 1, budget)?;
                    let (val, rest) = unpack_inner(rest, objects, depth + 1, budget)?;
                    output.push((key, val));
                    ptr = rest;
                }
                ptr = &ptr[1..];
            } else {
                for _ in 0..count {
                    let (key, rest) = unpack_inner(ptr, objects, depth + 1, budget)?;
                    let (val, rest) = unpack_inner(rest, objects, depth + 1, budget)?;
                    output.push((key, val));
                    ptr = rest;
                }
            }
            (Value::Dict(output), ptr)
        }
        0xa0..=0xc4 => {
            let (index, end) = if marker <= 0xc0 {
                (usize::from(marker - 0xa0), 1)
            } else {
                let length = usize::from(marker - 0xc0);
                let bytes = data
                    .get(1..=length)
                    .ok_or_else(|| err("truncated object reference"))?;
                let mut index = [0; 4];
                index[..length].copy_from_slice(bytes);
                (u32::from_le_bytes(index) as usize, 1 + length)
            };
            let literal = objects
                .get(index)
                .ok_or_else(|| err("object reference out of range"))?;
            (literal.expand(budget)?, &data[end..])
        }
        _ => {
            let (literal, rest) = read_literal(data)?;
            let value = literal.expand(budget)?;
            // Only multi-byte literal encodings occupy slots, including
            // explicit zero lengths and repeated literals at new indices.
            if data.len() - rest.len() > 1 {
                spend(budget, std::mem::size_of::<Value>())?;
                objects.push(literal);
            }
            (value, rest)
        }
    };
    Ok(decoded)
}

// Slots borrow strings and byte strings from the input. All other scalars
// are fixed-size. Containers and references never enter the table.
enum Literal<'a> {
    Text(&'a str),
    Data(&'a [u8]),
    Scalar(Value),
}

impl Literal<'_> {
    fn expand(&self, budget: &mut usize) -> Result<Value, OpackError> {
        Ok(match self {
            Self::Text(text) => {
                spend(budget, text.len())?;
                Value::str(text)
            }
            Self::Data(bytes) => {
                spend(budget, bytes.len())?;
                Value::Bytes(bytes.to_vec())
            }
            Self::Scalar(value) => value.clone(),
        })
    }
}

fn read_literal(data: &[u8]) -> Result<(Literal<'_>, &[u8]), OpackError> {
    let err = |msg: &str| OpackError(msg.to_string());
    let marker = data[0];
    let scalar = match marker {
        0x01 => (Literal::Scalar(Value::Bool(true)), &data[1..]),
        0x02 => (Literal::Scalar(Value::Bool(false)), &data[1..]),
        0x04 => (Literal::Scalar(Value::Null), &data[1..]),
        0x05 => {
            if data.len() < 17 {
                return Err(err("truncated uuid"));
            }
            let mut u = [0u8; 16];
            u.copy_from_slice(&data[1..17]);
            (Literal::Scalar(Value::Uuid(u)), &data[17..])
        }
        0x06 => {
            if data.len() < 9 {
                return Err(err("truncated time"));
            }
            let t = u64::from_le_bytes(data[1..9].try_into().unwrap());
            (Literal::Scalar(Value::Time(t)), &data[9..])
        }
        0x07 => (
            Literal::Scalar(Value::WireInt(WireInt {
                marker,
                bits: u64::MAX,
            })),
            &data[1..],
        ),
        0x08..=0x2F => (Literal::Scalar(Value::Int((marker - 8) as u64)), &data[1..]),
        0x35 => {
            if data.len() < 5 {
                return Err(err("truncated f32"));
            }
            let v = f32::from_le_bytes(data[1..5].try_into().unwrap());
            (Literal::Scalar(Value::Double(v as f64)), &data[5..])
        }
        0x36 => {
            if data.len() < 9 {
                return Err(err("truncated f64"));
            }
            let v = f64::from_le_bytes(data[1..9].try_into().unwrap());
            (Literal::Scalar(Value::Double(v)), &data[9..])
        }
        m if (m & 0xF0) == 0x30 => {
            let size = 1usize << (m & 0xF);
            if size > 8 {
                // 0x34+ would be a 16-byte integer; Python's bigint handles
                // it, but Companion never sends these and Value::Int is u64.
                return Err(err("sized int wider than 8 bytes"));
            }
            if data.len() < 1 + size {
                return Err(err("truncated sized int"));
            }
            let mut v: u64 = 0;
            for (i, b) in data[1..1 + size].iter().enumerate() {
                v |= (*b as u64) << (8 * i);
            }
            // A high bit in a short field may mean a negative Apple
            // transaction ID or an unsigned ID from another implementation.
            let value = if size < 8 && data[size] & 0x80 != 0 {
                Value::WireInt(WireInt { marker, bits: v })
            } else {
                Value::Int(v)
            };
            (Literal::Scalar(value), &data[1 + size..])
        }
        0x40..=0x60 => {
            let size = (marker - 0x40) as usize;
            if data.len() < 1 + size {
                return Err(err("truncated string"));
            }
            let s =
                std::str::from_utf8(&data[1..1 + size]).map_err(|_| err("invalid utf-8 string"))?;
            (Literal::Text(s), &data[1 + size..])
        }
        0x61..=0x64 => {
            let size_len = (marker & 0xF) as usize;
            if data.len() < 1 + size_len {
                return Err(err("truncated string length"));
            }
            let mut size: usize = 0;
            for (i, b) in data[1..1 + size_len].iter().enumerate() {
                size |= (*b as usize)
                    .checked_shl((8 * i) as u32)
                    .ok_or_else(|| err("string length overflow"))?;
            }
            let start = 1 + size_len;
            if size > data.len() - start {
                return Err(err("truncated string body"));
            }
            let s = std::str::from_utf8(&data[start..start + size])
                .map_err(|_| err("invalid utf-8 string"))?;
            (Literal::Text(s), &data[start + size..])
        }
        0x70..=0x90 => {
            let size = (marker - 0x70) as usize;
            if data.len() < 1 + size {
                return Err(err("truncated bytes"));
            }
            (Literal::Data(&data[1..1 + size]), &data[1 + size..])
        }
        0x91..=0x94 => {
            let size_len = 1usize << ((marker & 0xF) - 1);
            if data.len() < 1 + size_len {
                return Err(err("truncated bytes length"));
            }
            let mut size: usize = 0;
            for (i, b) in data[1..1 + size_len].iter().enumerate() {
                if *b != 0 {
                    size |= (*b as usize)
                        .checked_shl((8 * i) as u32)
                        .ok_or_else(|| err("byte length overflow"))?;
                }
            }
            let start = 1 + size_len;
            if size > data.len() - start {
                return Err(err("truncated bytes body"));
            }
            (
                Literal::Data(&data[start..start + size]),
                &data[start + size..],
            )
        }
        m => return Err(err(&format!("unknown OPACK marker {m:#x}"))),
    };
    Ok(scalar)
}

fn spend(budget: &mut usize, amount: usize) -> Result<(), OpackError> {
    *budget = budget
        .checked_sub(amount)
        .ok_or_else(|| OpackError("OPACK allocation limit exceeded".into()))?;
    Ok(())
}
