//! Pure-Rust D-Bus 1.0 wire protocol client over non-blocking Unix domain sockets.
//!
//! Zero external D-Bus crates, zero background threads: designed for single-threaded
//! `epoll` event loops with bounded blocking calls that buffer interleaved signals
//! and incoming method calls so no messages are ever lost.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::path::Path;
use std::time::{Duration, Instant};

/// D-Bus message header flag: caller does not expect a reply.
pub const FLAG_NO_REPLY_EXPECTED: u8 = 0x01;
/// D-Bus message header flag: do not auto-start a service if it is not running.
pub const FLAG_NO_AUTO_START: u8 = 0x02;

/// Well-known bus daemon destination/interface/path constants.
pub const DBUS_DEST: &str = "org.freedesktop.DBus";
pub const DBUS_PATH: &str = "/org/freedesktop/DBus";
pub const DBUS_IFACE: &str = "org.freedesktop.DBus";

/// Well-known power-profiles-daemon D-Bus constants.
pub const PPD_DEST: &str = "org.freedesktop.UPower.PowerProfiles";
pub const PPD_PATH: &str = "/org/freedesktop/UPower/PowerProfiles";
pub const DBUS_PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";

/// Default timeout for synchronous D-Bus setup and query calls.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(2);

const MAX_MESSAGE_BYTES: usize = 128 * 1024 * 1024;
const MAX_HEADER_FIELDS_BYTES: usize = 64 * 1024 * 1024;
const MAX_NESTING_DEPTH: usize = 64;

const FIELD_PATH: u8 = 1;
const FIELD_INTERFACE: u8 = 2;
const FIELD_MEMBER: u8 = 3;
const FIELD_ERROR_NAME: u8 = 4;
const FIELD_REPLY_SERIAL: u8 = 5;
const FIELD_DESTINATION: u8 = 6;
const FIELD_SENDER: u8 = 7;
const FIELD_SIGNATURE: u8 = 8;

/// Wire byte order for a D-Bus message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Endian {
    Little,
    Big,
}

impl Endian {
    fn from_byte(b: u8) -> Result<Self, DbusError> {
        match b {
            b'l' => Ok(Self::Little),
            b'B' => Ok(Self::Big),
            _ => Err(DbusError::Protocol(format!("invalid D-Bus endianness byte 0x{b:02x}"))),
        }
    }

    fn as_byte(self) -> u8 {
        match self {
            Self::Little => b'l',
            Self::Big => b'B',
        }
    }
}

/// D-Bus message type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageType {
    MethodCall = 1,
    MethodReturn = 2,
    Error = 3,
    Signal = 4,
}

impl MessageType {
    fn from_byte(b: u8) -> Result<Self, DbusError> {
        match b {
            1 => Ok(Self::MethodCall),
            2 => Ok(Self::MethodReturn),
            3 => Ok(Self::Error),
            4 => Ok(Self::Signal),
            _ => Err(DbusError::Protocol(format!("invalid D-Bus message type {b}"))),
        }
    }
}

/// Errors produced by the D-Bus wire client and codec.
#[derive(Debug)]
pub enum DbusError {
    Io(io::Error),
    Address(String),
    Auth(String),
    Protocol(String),
    Remote { name: String, message: String },
    Timeout,
    Disconnected,
}

impl fmt::Display for DbusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Address(s) => write!(f, "invalid bus address: {s}"),
            Self::Auth(s) => write!(f, "D-Bus authentication failed: {s}"),
            Self::Protocol(s) => write!(f, "D-Bus protocol error: {s}"),
            Self::Remote { name, message } => {
                if message.is_empty() {
                    write!(f, "{name}")
                } else {
                    write!(f, "{name}: {message}")
                }
            }
            Self::Timeout => write!(f, "D-Bus call timed out"),
            Self::Disconnected => write!(f, "D-Bus connection closed"),
        }
    }
}

impl std::error::Error for DbusError {}

impl From<io::Error> for DbusError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// A decoded D-Bus value covering all D-Bus 1.0 basic and container types.
#[derive(Debug, Clone, PartialEq)]
pub enum DbusValue {
    Byte(u8),
    Bool(bool),
    Int16(i16),
    Uint16(u16),
    Int32(i32),
    Uint32(u32),
    Int64(i64),
    Uint64(u64),
    Double(f64),
    UnixFd(u32),
    String(String),
    ObjectPath(String),
    Signature(String),
    Array(Vec<DbusValue>),
    Struct(Vec<DbusValue>),
    DictEntry(Box<DbusValue>, Box<DbusValue>),
    Variant(String, Box<DbusValue>),
}

impl DbusValue {
    /// Unwrap a single `Variant` layer if present, otherwise return `self`.
    pub fn unwrap_variant(&self) -> &DbusValue {
        match self {
            Self::Variant(_, inner) => inner,
            other => other,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self.unwrap_variant() {
            Self::String(s) | Self::ObjectPath(s) | Self::Signature(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn into_string(self) -> Option<String> {
        match self {
            Self::Variant(_, inner) => inner.into_string(),
            Self::String(s) | Self::ObjectPath(s) | Self::Signature(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_i32(&self) -> Option<i32> {
        match self.unwrap_variant() {
            Self::Int32(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_u32(&self) -> Option<u32> {
        match self.unwrap_variant() {
            Self::Uint32(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self.unwrap_variant() {
            Self::Bool(v) => Some(*v),
            _ => None,
        }
    }
}

/// Decoded payload of `org.freedesktop.DBus.Properties.PropertiesChanged(s, a{sv}, as)`.
pub type PropertiesChanged = (String, HashMap<String, DbusValue>, Vec<String>);

/// A decoded D-Bus message frame (header fields parsed, body kept as wire bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbusMessage {
    pub msg_type: MessageType,
    pub flags: u8,
    pub serial: u32,
    pub endian: Endian,
    pub path: Option<String>,
    pub interface: Option<String>,
    pub member: Option<String>,
    pub error_name: Option<String>,
    pub reply_serial: Option<u32>,
    pub destination: Option<String>,
    pub sender: Option<String>,
    pub signature: String,
    pub body: Vec<u8>,
}

impl DbusMessage {
    /// Decode all top-level arguments in the body according to `self.signature`.
    pub fn decode_body(&self) -> Result<Vec<DbusValue>, DbusError> {
        let mut dec = DbusDecoder::new(&self.body, self.endian);
        dec.read_all(&self.signature)
    }

    /// Decode a single string `(s)` body.
    pub fn decode_string(&self) -> Result<String, DbusError> {
        if self.signature != "s" {
            return Err(DbusError::Protocol(format!(
                "expected signature 's', got '{}'",
                self.signature
            )));
        }
        let mut dec = DbusDecoder::new(&self.body, self.endian);
        dec.read_string()
    }

    /// Decode a single int32 `(i)` body.
    pub fn decode_i32(&self) -> Result<i32, DbusError> {
        if self.signature != "i" {
            return Err(DbusError::Protocol(format!(
                "expected signature 'i', got '{}'",
                self.signature
            )));
        }
        let mut dec = DbusDecoder::new(&self.body, self.endian);
        dec.read_i32()
    }

    /// Decode a single uint32 `(u)` body.
    pub fn decode_u32(&self) -> Result<u32, DbusError> {
        if self.signature != "u" {
            return Err(DbusError::Protocol(format!(
                "expected signature 'u', got '{}'",
                self.signature
            )));
        }
        let mut dec = DbusDecoder::new(&self.body, self.endian);
        dec.read_u32()
    }

    /// Decode a single variant `(v)` whose value is a string (e.g. `Properties.Get` for `ActiveProfile`).
    pub fn decode_variant_string(&self) -> Result<String, DbusError> {
        if self.signature != "v" {
            return Err(DbusError::Protocol(format!(
                "expected signature 'v', got '{}'",
                self.signature
            )));
        }
        let mut dec = DbusDecoder::new(&self.body, self.endian);
        let val = dec.read_variant(0)?;
        val.into_string()
            .ok_or_else(|| DbusError::Protocol("variant did not contain a string".to_string()))
    }

    /// Decode `org.freedesktop.DBus.NameOwnerChanged(s, s, s)` into `(name, old_owner, new_owner)`.
    pub fn decode_name_owner_changed(&self) -> Result<(String, String, String), DbusError> {
        if self.signature != "sss" {
            return Err(DbusError::Protocol(format!(
                "expected signature 'sss', got '{}'",
                self.signature
            )));
        }
        let mut dec = DbusDecoder::new(&self.body, self.endian);
        let name = dec.read_string()?;
        let old_owner = dec.read_string()?;
        let new_owner = dec.read_string()?;
        Ok((name, old_owner, new_owner))
    }

    /// Decode `org.freedesktop.DBus.Properties.PropertiesChanged(s, a{sv}, as)`.
    pub fn decode_properties_changed(&self) -> Result<PropertiesChanged, DbusError> {
        if self.signature != "sa{sv}as" {
            return Err(DbusError::Protocol(format!(
                "expected signature 'sa{{sv}}as', got '{}'",
                self.signature
            )));
        }
        let vals = self.decode_body()?;
        let mut it = vals.into_iter();
        let iface = it
            .next()
            .and_then(DbusValue::into_string)
            .ok_or_else(|| DbusError::Protocol("PropertiesChanged missing interface".to_string()))?;
        let changed_raw = match it.next() {
            Some(DbusValue::Array(entries)) => entries,
            _ => {
                return Err(DbusError::Protocol(
                    "PropertiesChanged missing changed properties dict".to_string(),
                ))
            }
        };
        let mut changed = HashMap::with_capacity(changed_raw.len());
        for entry in changed_raw {
            if let DbusValue::DictEntry(k, v) = entry
                && let Some(key) = k.into_string()
            {
                changed.insert(key, *v);
            }
        }
        let invalidated_raw = match it.next() {
            Some(DbusValue::Array(items)) => items,
            _ => {
                return Err(DbusError::Protocol(
                    "PropertiesChanged missing invalidated array".to_string(),
                ))
            }
        };
        let mut invalidated = Vec::with_capacity(invalidated_raw.len());
        for item in invalidated_raw {
            if let Some(s) = item.into_string() {
                invalidated.push(s);
            }
        }
        Ok((iface, changed, invalidated))
    }

    /// Extract the `ActiveProfile` string from a `PropertiesChanged` signal if present.
    pub fn decode_active_profile_changed(&self) -> Result<Option<String>, DbusError> {
        let (_, changed, _) = self.decode_properties_changed()?;
        Ok(changed
            .get("ActiveProfile")
            .and_then(DbusValue::as_str)
            .map(ToOwned::to_owned))
    }

    /// Extract human-readable error details from an `Error` message.
    pub fn decode_error_message(&self) -> String {
        if self.signature.starts_with('s') {
            let mut dec = DbusDecoder::new(&self.body, self.endian);
            if let Ok(s) = dec.read_string() {
                return s;
            }
        }
        String::new()
    }
}

// ---------------------------------------------------------------------------
// Alignment & signature helpers
// ---------------------------------------------------------------------------

#[inline]
fn align_up(pos: usize, align: usize) -> usize {
    debug_assert!(align.is_power_of_two());
    (pos + align - 1) & !(align - 1)
}

/// Return the alignment requirement (1, 2, 4, or 8) for the first complete type in `sig`.
pub fn type_alignment(sig: &str) -> Result<usize, DbusError> {
    let first = sig
        .as_bytes()
        .first()
        .copied()
        .ok_or_else(|| DbusError::Protocol("empty type signature".to_string()))?;
    match first {
        b'y' | b'g' | b'v' => Ok(1),
        b'n' | b'q' => Ok(2),
        b'b' | b'i' | b'u' | b'h' | b's' | b'o' | b'a' => Ok(4),
        b'x' | b't' | b'd' | b'(' | b'{' => Ok(8),
        other => Err(DbusError::Protocol(format!(
            "unknown D-Bus type code '{}'",
            other as char
        ))),
    }
}

/// Split off the first single complete type from `sig`, returning `(head, rest)`.
fn split_complete_type(sig: &str, depth: usize) -> Result<(&str, &str), DbusError> {
    if depth > MAX_NESTING_DEPTH {
        return Err(DbusError::Protocol("D-Bus signature nesting too deep".to_string()));
    }
    let bytes = sig.as_bytes();
    let first = *bytes
        .first()
        .ok_or_else(|| DbusError::Protocol("unexpected end of D-Bus signature".to_string()))?;
    match first {
        b'y' | b'b' | b'n' | b'q' | b'i' | b'u' | b'x' | b't' | b'd' | b'h' | b's' | b'o'
        | b'g' | b'v' => Ok((&sig[..1], &sig[1..])),
        b'a' => {
            let (elem, rest) = split_complete_type(&sig[1..], depth + 1)?;
            let total = 1 + elem.len();
            Ok((&sig[..total], rest))
        }
        b'(' => {
            let mut rest = &sig[1..];
            if rest.starts_with(')') {
                return Err(DbusError::Protocol("empty struct in signature".to_string()));
            }
            while !rest.starts_with(')') {
                if rest.is_empty() {
                    return Err(DbusError::Protocol("unterminated struct in signature".to_string()));
                }
                let (_, next) = split_complete_type(rest, depth + 1)?;
                rest = next;
            }
            let after = &rest[1..];
            let total = sig.len() - after.len();
            Ok((&sig[..total], after))
        }
        b'{' => {
            let rest = &sig[1..];
            let (_, after_key) = split_complete_type(rest, depth + 1)?;
            let (_, after_val) = split_complete_type(after_key, depth + 1)?;
            if !after_val.starts_with('}') {
                return Err(DbusError::Protocol(
                    "unterminated dict entry in signature".to_string(),
                ));
            }
            let after = &after_val[1..];
            let total = sig.len() - after.len();
            Ok((&sig[..total], after))
        }
        other => Err(DbusError::Protocol(format!(
            "unexpected type byte '{}' in signature '{sig}'",
            other as char
        ))),
    }
}

// ---------------------------------------------------------------------------
// Wire Encoder (little-endian)
// ---------------------------------------------------------------------------

/// Little-endian D-Bus wire encoder with strict D-Bus 1.0 alignment.
#[derive(Debug, Default, Clone)]
pub struct DbusEncoder {
    buf: Vec<u8>,
}

impl DbusEncoder {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.buf
    }

    pub fn pad_to(&mut self, align: usize) {
        let target = align_up(self.buf.len(), align);
        if target > self.buf.len() {
            self.buf.resize(target, 0);
        }
    }

    pub fn write_byte(&mut self, v: u8) {
        self.buf.push(v);
    }

    pub fn write_bool(&mut self, v: bool) {
        self.write_u32(u32::from(v));
    }

    pub fn write_i16(&mut self, v: i16) {
        self.pad_to(2);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn write_u16(&mut self, v: u16) {
        self.pad_to(2);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn write_i32(&mut self, v: i32) {
        self.pad_to(4);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn write_u32(&mut self, v: u32) {
        self.pad_to(4);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn write_i64(&mut self, v: i64) {
        self.pad_to(8);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn write_u64(&mut self, v: u64) {
        self.pad_to(8);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn write_f64(&mut self, v: f64) {
        self.pad_to(8);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn write_string(&mut self, s: &str) {
        self.pad_to(4);
        let len = u32::try_from(s.len()).expect("D-Bus string exceeds u32::MAX");
        self.buf.extend_from_slice(&len.to_le_bytes());
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(0);
    }

    pub fn write_object_path(&mut self, path: &str) {
        self.write_string(path);
    }

    pub fn write_signature(&mut self, sig: &str) {
        let len = u8::try_from(sig.len()).expect("D-Bus signature exceeds 255 bytes");
        self.buf.push(len);
        self.buf.extend_from_slice(sig.as_bytes());
        self.buf.push(0);
    }

    /// Encode a D-Bus array with element alignment `elem_align`.
    /// Properly inserts alignment padding after the length prefix even for empty arrays.
    pub fn write_array<F>(&mut self, elem_align: usize, f: F)
    where
        F: FnOnce(&mut Self),
    {
        self.pad_to(4);
        let len_pos = self.buf.len();
        self.buf.extend_from_slice(&0u32.to_le_bytes());
        self.pad_to(elem_align);
        let start = self.buf.len();
        f(self);
        let byte_len = u32::try_from(self.buf.len() - start).expect("D-Bus array exceeds u32::MAX");
        self.buf[len_pos..len_pos + 4].copy_from_slice(&byte_len.to_le_bytes());
    }

    /// Encode a D-Bus struct or dict entry (8-byte aligned).
    pub fn write_struct<F>(&mut self, f: F)
    where
        F: FnOnce(&mut Self),
    {
        self.pad_to(8);
        f(self);
    }

    /// Encode a D-Bus variant `v`.
    pub fn write_variant<F>(&mut self, sig: &str, f: F)
    where
        F: FnOnce(&mut Self),
    {
        self.write_signature(sig);
        f(self);
    }

    /// Convenience helper to encode `as` (array of strings).
    pub fn write_string_array(&mut self, items: &[&str]) {
        self.write_array(4, |enc| {
            for s in items {
                enc.write_string(s);
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Wire Decoder (little-endian AND big-endian)
// ---------------------------------------------------------------------------

/// D-Bus 1.0 wire decoder supporting both little-endian (`'l'`) and big-endian (`'B'`).
pub struct DbusDecoder<'a> {
    buf: &'a [u8],
    pos: usize,
    endian: Endian,
}

impl<'a> DbusDecoder<'a> {
    pub fn new(buf: &'a [u8], endian: Endian) -> Self {
        Self {
            buf,
            pos: 0,
            endian,
        }
    }

    pub fn position(&self) -> usize {
        self.pos
    }

    fn align(&mut self, align: usize) -> Result<(), DbusError> {
        let next = align_up(self.pos, align);
        if next > self.buf.len() {
            return Err(DbusError::Protocol("truncated D-Bus padding".to_string()));
        }
        self.pos = next;
        Ok(())
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], DbusError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| DbusError::Protocol("integer overflow in decoder".to_string()))?;
        if end > self.buf.len() {
            return Err(DbusError::Protocol("unexpected end of D-Bus buffer".to_string()));
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    pub fn read_byte(&mut self) -> Result<u8, DbusError> {
        Ok(self.take(1)?[0])
    }

    pub fn read_bool(&mut self) -> Result<bool, DbusError> {
        match self.read_u32()? {
            0 => Ok(false),
            1 => Ok(true),
            v => Err(DbusError::Protocol(format!("invalid D-Bus boolean value {v}"))),
        }
    }

    pub fn read_i16(&mut self) -> Result<i16, DbusError> {
        self.align(2)?;
        let b: [u8; 2] = self.take(2)?.try_into().unwrap();
        Ok(match self.endian {
            Endian::Little => i16::from_le_bytes(b),
            Endian::Big => i16::from_be_bytes(b),
        })
    }

    pub fn read_u16(&mut self) -> Result<u16, DbusError> {
        self.align(2)?;
        let b: [u8; 2] = self.take(2)?.try_into().unwrap();
        Ok(match self.endian {
            Endian::Little => u16::from_le_bytes(b),
            Endian::Big => u16::from_be_bytes(b),
        })
    }

    pub fn read_i32(&mut self) -> Result<i32, DbusError> {
        self.align(4)?;
        let b: [u8; 4] = self.take(4)?.try_into().unwrap();
        Ok(match self.endian {
            Endian::Little => i32::from_le_bytes(b),
            Endian::Big => i32::from_be_bytes(b),
        })
    }

    pub fn read_u32(&mut self) -> Result<u32, DbusError> {
        self.align(4)?;
        let b: [u8; 4] = self.take(4)?.try_into().unwrap();
        Ok(match self.endian {
            Endian::Little => u32::from_le_bytes(b),
            Endian::Big => u32::from_be_bytes(b),
        })
    }

    pub fn read_i64(&mut self) -> Result<i64, DbusError> {
        self.align(8)?;
        let b: [u8; 8] = self.take(8)?.try_into().unwrap();
        Ok(match self.endian {
            Endian::Little => i64::from_le_bytes(b),
            Endian::Big => i64::from_be_bytes(b),
        })
    }

    pub fn read_u64(&mut self) -> Result<u64, DbusError> {
        self.align(8)?;
        let b: [u8; 8] = self.take(8)?.try_into().unwrap();
        Ok(match self.endian {
            Endian::Little => u64::from_le_bytes(b),
            Endian::Big => u64::from_be_bytes(b),
        })
    }

    pub fn read_f64(&mut self) -> Result<f64, DbusError> {
        self.align(8)?;
        let b: [u8; 8] = self.take(8)?.try_into().unwrap();
        Ok(match self.endian {
            Endian::Little => f64::from_le_bytes(b),
            Endian::Big => f64::from_be_bytes(b),
        })
    }

    pub fn read_string(&mut self) -> Result<String, DbusError> {
        let len = self.read_u32()? as usize;
        let bytes = self.take(len)?;
        let nul = self.read_byte()?;
        if nul != 0 {
            return Err(DbusError::Protocol("missing NUL terminator on D-Bus string".to_string()));
        }
        let s = std::str::from_utf8(bytes)
            .map_err(|e| DbusError::Protocol(format!("invalid UTF-8 in D-Bus string: {e}")))?;
        Ok(s.to_owned())
    }

    pub fn read_signature(&mut self) -> Result<String, DbusError> {
        let len = self.read_byte()? as usize;
        let bytes = self.take(len)?;
        let nul = self.read_byte()?;
        if nul != 0 {
            return Err(DbusError::Protocol(
                "missing NUL terminator on D-Bus signature".to_string(),
            ));
        }
        let s = std::str::from_utf8(bytes)
            .map_err(|e| DbusError::Protocol(format!("invalid UTF-8 in D-Bus signature: {e}")))?;
        Ok(s.to_owned())
    }

    pub fn read_variant(&mut self, depth: usize) -> Result<DbusValue, DbusError> {
        if depth > MAX_NESTING_DEPTH {
            return Err(DbusError::Protocol("variant nesting too deep".to_string()));
        }
        let sig = self.read_signature()?;
        let (head, rest) = split_complete_type(&sig, depth)?;
        if !rest.is_empty() {
            return Err(DbusError::Protocol(format!(
                "variant signature '{sig}' contains more than one complete type"
            )));
        }
        let inner = self.read_single(head, depth + 1)?;
        Ok(DbusValue::Variant(sig, Box::new(inner)))
    }

    /// Decode all complete types listed in `sig`.
    pub fn read_all(&mut self, sig: &str) -> Result<Vec<DbusValue>, DbusError> {
        let mut out = Vec::new();
        let mut rest = sig;
        while !rest.is_empty() {
            let (head, next) = split_complete_type(rest, 0)?;
            out.push(self.read_single(head, 0)?);
            rest = next;
        }
        Ok(out)
    }

    fn read_single(&mut self, ty: &str, depth: usize) -> Result<DbusValue, DbusError> {
        if depth > MAX_NESTING_DEPTH {
            return Err(DbusError::Protocol("D-Bus container nesting too deep".to_string()));
        }
        let first = *ty
            .as_bytes()
            .first()
            .ok_or_else(|| DbusError::Protocol("empty type".to_string()))?;
        match first {
            b'y' => Ok(DbusValue::Byte(self.read_byte()?)),
            b'b' => Ok(DbusValue::Bool(self.read_bool()?)),
            b'n' => Ok(DbusValue::Int16(self.read_i16()?)),
            b'q' => Ok(DbusValue::Uint16(self.read_u16()?)),
            b'i' => Ok(DbusValue::Int32(self.read_i32()?)),
            b'u' => Ok(DbusValue::Uint32(self.read_u32()?)),
            b'x' => Ok(DbusValue::Int64(self.read_i64()?)),
            b't' => Ok(DbusValue::Uint64(self.read_u64()?)),
            b'd' => Ok(DbusValue::Double(self.read_f64()?)),
            b'h' => Ok(DbusValue::UnixFd(self.read_u32()?)),
            b's' => Ok(DbusValue::String(self.read_string()?)),
            b'o' => Ok(DbusValue::ObjectPath(self.read_string()?)),
            b'g' => Ok(DbusValue::Signature(self.read_signature()?)),
            b'v' => self.read_variant(depth + 1),
            b'a' => {
                let elem_sig = &ty[1..];
                let elem_align = type_alignment(elem_sig)?;
                let byte_len = self.read_u32()? as usize;
                self.align(elem_align)?;
                let end = self
                    .pos
                    .checked_add(byte_len)
                    .ok_or_else(|| DbusError::Protocol("array length overflow".to_string()))?;
                if end > self.buf.len() {
                    return Err(DbusError::Protocol("truncated D-Bus array".to_string()));
                }
                let mut items = Vec::new();
                while self.pos < end {
                    items.push(self.read_single(elem_sig, depth + 1)?);
                }
                if self.pos != end {
                    return Err(DbusError::Protocol(
                        "D-Bus array element overran declared byte length".to_string(),
                    ));
                }
                Ok(DbusValue::Array(items))
            }
            b'(' => {
                self.align(8)?;
                let mut rest = &ty[1..ty.len() - 1];
                let mut fields = Vec::new();
                while !rest.is_empty() {
                    let (head, next) = split_complete_type(rest, depth + 1)?;
                    fields.push(self.read_single(head, depth + 1)?);
                    rest = next;
                }
                Ok(DbusValue::Struct(fields))
            }
            b'{' => {
                self.align(8)?;
                let inner = &ty[1..ty.len() - 1];
                let (k_sig, v_sig) = split_complete_type(inner, depth + 1)?;
                let k = self.read_single(k_sig, depth + 1)?;
                let v = self.read_single(v_sig, depth + 1)?;
                Ok(DbusValue::DictEntry(Box::new(k), Box::new(v)))
            }
            other => Err(DbusError::Protocol(format!(
                "unsupported D-Bus type '{}'",
                other as char
            ))),
        }
    }
}

// ---------------------------------------------------------------------------
// Message framing: encode & decode full wire messages
// ---------------------------------------------------------------------------

struct HeaderFields<'a> {
    path: Option<&'a str>,
    interface: Option<&'a str>,
    member: Option<&'a str>,
    error_name: Option<&'a str>,
    reply_serial: Option<u32>,
    destination: Option<&'a str>,
    signature: &'a str,
}

fn encode_message(
    msg_type: MessageType,
    flags: u8,
    serial: u32,
    fields: &HeaderFields<'_>,
    body: &[u8],
) -> Vec<u8> {
    let mut enc = DbusEncoder::new();
    enc.write_byte(Endian::Little.as_byte());
    enc.write_byte(msg_type as u8);
    enc.write_byte(flags);
    enc.write_byte(1); // protocol version 1
    enc.write_u32(u32::try_from(body.len()).expect("D-Bus body exceeds u32::MAX"));
    enc.write_u32(serial);

    enc.write_array(8, |e| {
        if let Some(path) = fields.path {
            e.write_struct(|s| {
                s.write_byte(FIELD_PATH);
                s.write_variant("o", |v| v.write_object_path(path));
            });
        }
        if let Some(iface) = fields.interface {
            e.write_struct(|s| {
                s.write_byte(FIELD_INTERFACE);
                s.write_variant("s", |v| v.write_string(iface));
            });
        }
        if let Some(member) = fields.member {
            e.write_struct(|s| {
                s.write_byte(FIELD_MEMBER);
                s.write_variant("s", |v| v.write_string(member));
            });
        }
        if let Some(err) = fields.error_name {
            e.write_struct(|s| {
                s.write_byte(FIELD_ERROR_NAME);
                s.write_variant("s", |v| v.write_string(err));
            });
        }
        if let Some(rs) = fields.reply_serial {
            e.write_struct(|s| {
                s.write_byte(FIELD_REPLY_SERIAL);
                s.write_variant("u", |v| v.write_u32(rs));
            });
        }
        if let Some(dest) = fields.destination {
            e.write_struct(|s| {
                s.write_byte(FIELD_DESTINATION);
                s.write_variant("s", |v| v.write_string(dest));
            });
        }
        if !fields.signature.is_empty() {
            e.write_struct(|s| {
                s.write_byte(FIELD_SIGNATURE);
                s.write_variant("g", |v| v.write_signature(fields.signature));
            });
        }
    });

    enc.pad_to(8);
    let mut bytes = enc.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

/// Try to parse one complete D-Bus message from the front of `buf`.
/// Returns `Ok(Some((msg, consumed_bytes)))`, `Ok(None)` if more bytes are needed,
/// or `Err(DbusError::Protocol(_))` if the header is malformed.
pub fn try_decode_message(buf: &[u8]) -> Result<Option<(DbusMessage, usize)>, DbusError> {
    if buf.len() < 16 {
        return Ok(None);
    }
    let endian = Endian::from_byte(buf[0])?;
    let msg_type = MessageType::from_byte(buf[1])?;
    let flags = buf[2];
    let version = buf[3];
    if version != 1 {
        return Err(DbusError::Protocol(format!(
            "unsupported D-Bus protocol version {version}"
        )));
    }

    let read_u32_at = |offset: usize| -> u32 {
        let b: [u8; 4] = buf[offset..offset + 4].try_into().unwrap();
        match endian {
            Endian::Little => u32::from_le_bytes(b),
            Endian::Big => u32::from_be_bytes(b),
        }
    };

    let body_len = read_u32_at(4) as usize;
    let serial = read_u32_at(8);
    if serial == 0 {
        return Err(DbusError::Protocol("D-Bus message serial must be non-zero".to_string()));
    }
    let fields_len = read_u32_at(12) as usize;
    if fields_len > MAX_HEADER_FIELDS_BYTES {
        return Err(DbusError::Protocol("D-Bus header fields exceed limit".to_string()));
    }
    let header_end = align_up(16 + fields_len, 8);
    let total_len = header_end
        .checked_add(body_len)
        .ok_or_else(|| DbusError::Protocol("D-Bus message size overflow".to_string()))?;
    if total_len > MAX_MESSAGE_BYTES {
        return Err(DbusError::Protocol("D-Bus message exceeds 128 MiB limit".to_string()));
    }
    if buf.len() < total_len {
        return Ok(None);
    }

    let mut path = None;
    let mut interface = None;
    let mut member = None;
    let mut error_name = None;
    let mut reply_serial = None;
    let mut destination = None;
    let mut sender = None;
    let mut signature = String::new();

    // Decode header fields array starting at byte 12 so 8-byte alignment is relative to byte 0.
    let mut dec = DbusDecoder::new(&buf[..header_end], endian);
    dec.pos = 16;
    let fields_end = 16 + fields_len;
    while dec.pos < fields_end {
        dec.align(8)?;
        let code = dec.read_byte()?;
        let val = dec.read_variant(0)?;
        match code {
            FIELD_PATH => path = val.into_string(),
            FIELD_INTERFACE => interface = val.into_string(),
            FIELD_MEMBER => member = val.into_string(),
            FIELD_ERROR_NAME => error_name = val.into_string(),
            FIELD_REPLY_SERIAL => reply_serial = val.as_u32(),
            FIELD_DESTINATION => destination = val.into_string(),
            FIELD_SENDER => sender = val.into_string(),
            FIELD_SIGNATURE => {
                if let Some(s) = val.into_string() {
                    signature = s;
                }
            }
            _ => {} // Ignore unknown/optional header fields (e.g. UNIX_FDS).
        }
    }
    if dec.pos != fields_end {
        return Err(DbusError::Protocol(
            "D-Bus header fields overran declared length".to_string(),
        ));
    }

    let body = buf[header_end..total_len].to_vec();
    let msg = DbusMessage {
        msg_type,
        flags,
        serial,
        endian,
        path,
        interface,
        member,
        error_name,
        reply_serial,
        destination,
        sender,
        signature,
        body,
    };
    Ok(Some((msg, total_len)))
}

// ---------------------------------------------------------------------------
// D-Bus address parsing & socket connection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum UnixTarget {
    Path(Vec<u8>),
    Abstract(Vec<u8>),
}

fn percent_unescape(input: &str) -> Result<Vec<u8>, DbusError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(DbusError::Address(format!(
                    "truncated percent-escape in '{input}'"
                )));
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3])
                .map_err(|_| DbusError::Address(format!("invalid percent-escape in '{input}'")))?;
            let val = u8::from_str_radix(hex, 16)
                .map_err(|_| DbusError::Address(format!("invalid hex escape '%{hex}'")))?;
            out.push(val);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(out)
}

fn parse_address_list(addr: &str) -> Result<Vec<UnixTarget>, DbusError> {
    let mut targets = Vec::new();
    for entry in addr.split(';') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let Some((transport, params)) = entry.split_once(':') else {
            continue;
        };
        if transport != "unix" {
            continue;
        }
        let mut path = None;
        let mut abstr = None;
        for pair in params.split(',') {
            let pair = pair.trim();
            if pair.is_empty() {
                continue;
            }
            let Some((k, v)) = pair.split_once('=') else {
                return Err(DbusError::Address(format!("malformed parameter '{pair}'")));
            };
            match k {
                "path" => path = Some(percent_unescape(v)?),
                "abstract" => abstr = Some(percent_unescape(v)?),
                _ => {} // Ignore guid, tmpdir, etc.
            }
        }
        if let Some(p) = path {
            targets.push(UnixTarget::Path(p));
        } else if let Some(a) = abstr {
            targets.push(UnixTarget::Abstract(a));
        }
    }
    if targets.is_empty() {
        return Err(DbusError::Address(format!(
            "no supported unix: transport found in '{addr}'"
        )));
    }
    Ok(targets)
}

fn connect_unix_target(target: &UnixTarget) -> io::Result<UnixStream> {
    match target {
        UnixTarget::Path(bytes) => {
            let os = std::ffi::OsStr::from_bytes(bytes);
            UnixStream::connect(Path::new(os))
        }
        UnixTarget::Abstract(bytes) => {
            let addr = SocketAddr::from_abstract_name(bytes)?;
            UnixStream::connect_addr(&addr)
        }
    }
}

fn hex_encode_uid() -> String {
    let uid = unsafe { libc::geteuid() }.to_string();
    let mut out = String::with_capacity(uid.len() * 2);
    for b in uid.as_bytes() {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn poll_fd(fd: RawFd, events: i16, deadline: Instant) -> Result<(), DbusError> {
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(DbusError::Timeout);
        }
        let remaining = deadline.saturating_duration_since(now);
        let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(DbusError::Io(err));
        }
        if rc == 0 {
            return Err(DbusError::Timeout);
        }
        return Ok(());
    }
}

// ---------------------------------------------------------------------------
// Match-rule helpers
// ---------------------------------------------------------------------------

/// Build a D-Bus `NameOwnerChanged` match rule for `bus_name`.
pub fn match_rule_name_owner_changed(bus_name: &str) -> String {
    format!(
        "type='signal',sender='{DBUS_DEST}',interface='{DBUS_IFACE}',path='{DBUS_PATH}',member='NameOwnerChanged',arg0='{bus_name}'"
    )
}

/// Build a D-Bus `PropertiesChanged` match rule for `power-profiles-daemon`.
pub fn match_rule_ppd_properties_changed() -> String {
    format!(
        "type='signal',sender='{PPD_DEST}',interface='{DBUS_PROPS_IFACE}',member='PropertiesChanged',path='{PPD_PATH}',arg0='{PPD_DEST}'"
    )
}

// ---------------------------------------------------------------------------
// DbusConn
// ---------------------------------------------------------------------------

/// Non-blocking D-Bus 1.0 client connection with pending-message buffering.
pub struct DbusConn {
    stream: UnixStream,
    unique_name: String,
    next_serial: u32,
    read_buf: Vec<u8>,
    pending: VecDeque<DbusMessage>,
    eof: bool,
}

impl DbusConn {
    /// Connect to the system bus (`DBUS_SYSTEM_BUS_ADDRESS` or `/run/dbus/system_bus_socket`).
    pub fn connect_system() -> Result<Self, DbusError> {
        let addr = std::env::var("DBUS_SYSTEM_BUS_ADDRESS")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unix:path=/run/dbus/system_bus_socket".to_string());
        Self::connect_address(&addr)
    }

    /// Connect to the session bus (`DBUS_SESSION_BUS_ADDRESS` or `$XDG_RUNTIME_DIR/bus`).
    pub fn connect_session() -> Result<Self, DbusError> {
        let addr = match std::env::var("DBUS_SESSION_BUS_ADDRESS") {
            Ok(v) if !v.is_empty() => v,
            _ => {
                let runtime = std::env::var("XDG_RUNTIME_DIR")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        DbusError::Address(
                            "neither DBUS_SESSION_BUS_ADDRESS nor XDG_RUNTIME_DIR is set"
                                .to_string(),
                        )
                    })?;
                format!("unix:path={runtime}/bus")
            }
        };
        Self::connect_address(&addr)
    }

    /// Connect to a D-Bus address string (supports semicolon-separated `unix:path=` / `unix:abstract=`).
    pub fn connect_address(addr: &str) -> Result<Self, DbusError> {
        let targets = parse_address_list(addr)?;
        let mut last_err = None;
        let mut stream = None;
        for target in &targets {
            match connect_unix_target(target) {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let stream = match stream {
            Some(s) => s,
            None => {
                return Err(DbusError::Io(last_err.unwrap_or_else(|| {
                    io::Error::new(io::ErrorKind::NotConnected, "could not connect to D-Bus")
                })));
            }
        };
        stream.set_nonblocking(true)?;

        let mut conn = Self {
            stream,
            unique_name: String::new(),
            next_serial: 1,
            read_buf: Vec::with_capacity(4096),
            pending: VecDeque::new(),
            eof: false,
        };
        let deadline = Instant::now() + DEFAULT_TIMEOUT;
        conn.sasl_external_handshake(deadline)?;

        // Send org.freedesktop.DBus.Hello() to obtain our unique bus name.
        let reply = conn.call_blocking_with_flags(
            DBUS_DEST,
            DBUS_PATH,
            DBUS_IFACE,
            "Hello",
            "",
            &[],
            0,
            DEFAULT_TIMEOUT,
        )?;
        conn.unique_name = reply.decode_string()?;
        Ok(conn)
    }

    /// Raw file descriptor for registering in an `epoll` loop (`EPOLLIN | EPOLLHUP | EPOLLERR`).
    pub fn raw_fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }

    /// Unique bus name assigned by `Hello()` (e.g. `":1.42"`).
    pub fn unique_name(&self) -> &str {
        &self.unique_name
    }

    /// True if interleaved messages were buffered during a prior synchronous call.
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// True if the peer has already closed the connection (EOF observed).
    pub fn is_eof(&self) -> bool {
        self.eof
    }

    fn alloc_serial(&mut self) -> u32 {
        let s = self.next_serial;
        self.next_serial = self.next_serial.wrapping_add(1);
        if self.next_serial == 0 {
            self.next_serial = 1;
        }
        s
    }

    fn write_all_deadline(&mut self, mut data: &[u8], deadline: Instant) -> Result<(), DbusError> {
        while !data.is_empty() {
            match self.stream.write(data) {
                Ok(0) => {
                    self.eof = true;
                    return Err(DbusError::Disconnected);
                }
                Ok(n) => data = &data[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    poll_fd(self.raw_fd(), libc::POLLOUT, deadline)?;
                }
                Err(e) => return Err(DbusError::Io(e)),
            }
        }
        Ok(())
    }

    /// Read one `\r\n`-terminated SASL line byte-by-byte so we never over-read
    /// into the binary D-Bus stream that immediately follows `BEGIN\r\n`.
    fn read_sasl_line(&mut self, deadline: Instant) -> Result<String, DbusError> {
        let mut line = Vec::with_capacity(64);
        let mut byte = [0u8; 1];
        loop {
            match self.stream.read(&mut byte) {
                Ok(0) => {
                    self.eof = true;
                    return Err(DbusError::Disconnected);
                }
                Ok(_) => {
                    line.push(byte[0]);
                    if line.ends_with(b"\r\n") {
                        line.truncate(line.len() - 2);
                        return String::from_utf8(line)
                            .map_err(|_| DbusError::Auth("non-UTF8 SASL reply".to_string()));
                    }
                    if line.len() > 4096 {
                        return Err(DbusError::Auth("SASL line too long".to_string()));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    poll_fd(self.raw_fd(), libc::POLLIN, deadline)?;
                }
                Err(e) => return Err(DbusError::Io(e)),
            }
        }
    }

    fn sasl_external_handshake(&mut self, deadline: Instant) -> Result<(), DbusError> {
        let auth_cmd = format!("\0AUTH EXTERNAL {}\r\n", hex_encode_uid());
        self.write_all_deadline(auth_cmd.as_bytes(), deadline)?;
        loop {
            let line = self.read_sasl_line(deadline)?;
            if line.starts_with("OK ") || line == "OK" {
                self.write_all_deadline(b"BEGIN\r\n", deadline)?;
                return Ok(());
            } else if line.starts_with("DATA") {
                self.write_all_deadline(b"DATA\r\n", deadline)?;
            } else {
                return Err(DbusError::Auth(line));
            }
        }
    }

    /// Send a method call asynchronously (`NO_AUTO_START`) and return its serial.
    pub fn send_call_async(
        &mut self,
        dest: &str,
        path: &str,
        iface: &str,
        method: &str,
        body_sig: &str,
        body_bytes: &[u8],
    ) -> Result<u32, DbusError> {
        let serial = self.alloc_serial();
        let bytes = encode_message(
            MessageType::MethodCall,
            FLAG_NO_AUTO_START,
            serial,
            &HeaderFields {
                path: Some(path),
                interface: if iface.is_empty() { None } else { Some(iface) },
                member: Some(method),
                error_name: None,
                reply_serial: None,
                destination: if dest.is_empty() { None } else { Some(dest) },
                signature: body_sig,
            },
            body_bytes,
        );
        self.write_all_deadline(&bytes, Instant::now() + DEFAULT_TIMEOUT)?;
        Ok(serial)
    }

    /// Perform a bounded blocking method call (`NO_AUTO_START`).
    ///
    /// Any signals or incoming method calls that arrive before our reply are
    /// buffered in an internal pending queue and returned by the next
    /// [`drain_incoming`](Self::drain_incoming) call.
    #[allow(clippy::too_many_arguments)]
    pub fn call_blocking(
        &mut self,
        dest: &str,
        path: &str,
        iface: &str,
        method: &str,
        body_sig: &str,
        body_bytes: &[u8],
        timeout: Duration,
    ) -> Result<DbusMessage, DbusError> {
        self.call_blocking_with_flags(
            dest,
            path,
            iface,
            method,
            body_sig,
            body_bytes,
            FLAG_NO_AUTO_START,
            timeout,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn call_blocking_with_flags(
        &mut self,
        dest: &str,
        path: &str,
        iface: &str,
        method: &str,
        body_sig: &str,
        body_bytes: &[u8],
        flags: u8,
        timeout: Duration,
    ) -> Result<DbusMessage, DbusError> {
        let deadline = Instant::now() + timeout;
        let serial = self.alloc_serial();
        let bytes = encode_message(
            MessageType::MethodCall,
            flags,
            serial,
            &HeaderFields {
                path: Some(path),
                interface: if iface.is_empty() { None } else { Some(iface) },
                member: Some(method),
                error_name: None,
                reply_serial: None,
                destination: if dest.is_empty() { None } else { Some(dest) },
                signature: body_sig,
            },
            body_bytes,
        );
        self.write_all_deadline(&bytes, deadline)?;

        let mut tmp = [0u8; 8192];
        loop {
            // Parse all complete messages currently in read_buf.
            let mut found = None;
            while let Some((msg, consumed)) = try_decode_message(&self.read_buf)? {
                self.read_buf.drain(..consumed);
                if found.is_none()
                    && msg.reply_serial == Some(serial)
                    && matches!(msg.msg_type, MessageType::MethodReturn | MessageType::Error)
                {
                    found = Some(msg);
                } else {
                    self.pending.push_back(msg);
                }
            }
            if let Some(reply) = found {
                if reply.msg_type == MessageType::Error {
                    let name = reply
                        .error_name
                        .clone()
                        .unwrap_or_else(|| "org.freedesktop.DBus.Error.Failed".to_string());
                    let message = reply.decode_error_message();
                    return Err(DbusError::Remote { name, message });
                }
                return Ok(reply);
            }

            if self.eof {
                return Err(DbusError::Disconnected);
            }

            match self.stream.read(&mut tmp) {
                Ok(0) => {
                    self.eof = true;
                    return Err(DbusError::Disconnected);
                }
                Ok(n) => {
                    self.read_buf.extend_from_slice(&tmp[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    poll_fd(self.raw_fd(), libc::POLLIN, deadline)?;
                }
                Err(e) => return Err(DbusError::Io(e)),
            }
        }
    }

    /// Send a `MethodReturn` reply to an incoming `MethodCall`.
    pub fn send_reply(
        &mut self,
        reply_serial: u32,
        dest: Option<&str>,
        body_sig: &str,
        body_bytes: &[u8],
    ) -> Result<(), DbusError> {
        let serial = self.alloc_serial();
        let bytes = encode_message(
            MessageType::MethodReturn,
            0,
            serial,
            &HeaderFields {
                path: None,
                interface: None,
                member: None,
                error_name: None,
                reply_serial: Some(reply_serial),
                destination: dest,
                signature: body_sig,
            },
            body_bytes,
        );
        self.write_all_deadline(&bytes, Instant::now() + DEFAULT_TIMEOUT)
    }

    /// Send an `Error` reply to an incoming `MethodCall`.
    pub fn send_error(
        &mut self,
        reply_serial: u32,
        dest: Option<&str>,
        error_name: &str,
        message: &str,
    ) -> Result<(), DbusError> {
        let serial = self.alloc_serial();
        let mut body_enc = DbusEncoder::new();
        let sig = if message.is_empty() {
            ""
        } else {
            body_enc.write_string(message);
            "s"
        };
        let bytes = encode_message(
            MessageType::Error,
            0,
            serial,
            &HeaderFields {
                path: None,
                interface: None,
                member: None,
                error_name: Some(error_name),
                reply_serial: Some(reply_serial),
                destination: dest,
                signature: sig,
            },
            body_enc.as_bytes(),
        );
        self.write_all_deadline(&bytes, Instant::now() + DEFAULT_TIMEOUT)
    }

    /// Emit a D-Bus `Signal`.
    pub fn send_signal(
        &mut self,
        path: &str,
        iface: &str,
        member: &str,
        body_sig: &str,
        body_bytes: &[u8],
    ) -> Result<(), DbusError> {
        let serial = self.alloc_serial();
        let bytes = encode_message(
            MessageType::Signal,
            0,
            serial,
            &HeaderFields {
                path: Some(path),
                interface: Some(iface),
                member: Some(member),
                error_name: None,
                reply_serial: None,
                destination: None,
                signature: body_sig,
            },
            body_bytes,
        );
        self.write_all_deadline(&bytes, Instant::now() + DEFAULT_TIMEOUT)
    }

    /// Subscribe to a D-Bus match rule via `org.freedesktop.DBus.AddMatch`.
    pub fn add_match(&mut self, rule: &str) -> Result<(), DbusError> {
        let mut enc = DbusEncoder::new();
        enc.write_string(rule);
        self.call_blocking(
            DBUS_DEST,
            DBUS_PATH,
            DBUS_IFACE,
            "AddMatch",
            "s",
            enc.as_bytes(),
            DEFAULT_TIMEOUT,
        )?;
        Ok(())
    }

    /// Unsubscribe from a D-Bus match rule via `org.freedesktop.DBus.RemoveMatch`.
    pub fn remove_match(&mut self, rule: &str) -> Result<(), DbusError> {
        let mut enc = DbusEncoder::new();
        enc.write_string(rule);
        self.call_blocking(
            DBUS_DEST,
            DBUS_PATH,
            DBUS_IFACE,
            "RemoveMatch",
            "s",
            enc.as_bytes(),
            DEFAULT_TIMEOUT,
        )?;
        Ok(())
    }

    /// Query the unique bus name owning `name`, or `Ok(None)` if unowned.
    pub fn get_name_owner(&mut self, name: &str) -> Result<Option<String>, DbusError> {
        let mut enc = DbusEncoder::new();
        enc.write_string(name);
        match self.call_blocking(
            DBUS_DEST,
            DBUS_PATH,
            DBUS_IFACE,
            "GetNameOwner",
            "s",
            enc.as_bytes(),
            DEFAULT_TIMEOUT,
        ) {
            Ok(reply) => Ok(Some(reply.decode_string()?)),
            Err(DbusError::Remote { name: err_name, .. })
                if err_name == "org.freedesktop.DBus.Error.NameHasNoOwner" =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Request ownership of a well-known bus name (`org.freedesktop.DBus.RequestName`).
    pub fn request_name(&mut self, name: &str, flags: u32) -> Result<u32, DbusError> {
        let mut enc = DbusEncoder::new();
        enc.write_string(name);
        enc.write_u32(flags);
        let reply = self.call_blocking(
            DBUS_DEST,
            DBUS_PATH,
            DBUS_IFACE,
            "RequestName",
            "su",
            enc.as_bytes(),
            DEFAULT_TIMEOUT,
        )?;
        reply.decode_u32()
    }

    /// Release ownership of a well-known bus name (`org.freedesktop.DBus.ReleaseName`).
    pub fn release_name(&mut self, name: &str) -> Result<u32, DbusError> {
        let mut enc = DbusEncoder::new();
        enc.write_string(name);
        let reply = self.call_blocking(
            DBUS_DEST,
            DBUS_PATH,
            DBUS_IFACE,
            "ReleaseName",
            "s",
            enc.as_bytes(),
            DEFAULT_TIMEOUT,
        )?;
        reply.decode_u32()
    }

    /// Query `ActiveProfile` from `org.freedesktop.UPower.PowerProfiles` (blocking, bounded).
    pub fn get_ppd_active_profile(&mut self, timeout: Duration) -> Result<String, DbusError> {
        let mut enc = DbusEncoder::new();
        enc.write_string(PPD_DEST);
        enc.write_string("ActiveProfile");
        let reply = self.call_blocking(
            PPD_DEST,
            PPD_PATH,
            DBUS_PROPS_IFACE,
            "Get",
            "ss",
            enc.as_bytes(),
            timeout,
        )?;
        reply.decode_variant_string()
    }

    /// Send an async `org.freedesktop.DBus.Properties.Get` for PPD `ActiveProfile`.
    /// Returns the call serial to match against an incoming `MethodReturn`/`Error`.
    pub fn send_get_ppd_active_profile_async(&mut self) -> Result<u32, DbusError> {
        let mut enc = DbusEncoder::new();
        enc.write_string(PPD_DEST);
        enc.write_string("ActiveProfile");
        self.send_call_async(
            PPD_DEST,
            PPD_PATH,
            DBUS_PROPS_IFACE,
            "Get",
            "ss",
            enc.as_bytes(),
        )
    }

    /// Non-blocking drain for an `epoll` loop.
    ///
    /// Returns all previously buffered messages plus any complete messages
    /// currently readable on the socket. Returns `Err(UnexpectedEof)` when
    /// the peer has disconnected and no messages remain.
    pub fn drain_incoming(&mut self) -> Result<Vec<DbusMessage>, io::Error> {
        let mut out = Vec::with_capacity(self.pending.len());
        while let Some(msg) = self.pending.pop_front() {
            out.push(msg);
        }

        if !self.eof {
            let mut tmp = [0u8; 16384];
            loop {
                match self.stream.read(&mut tmp) {
                    Ok(0) => {
                        self.eof = true;
                        break;
                    }
                    Ok(n) => {
                        self.read_buf.extend_from_slice(&tmp[..n]);
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e),
                }
            }
        }

        loop {
            match try_decode_message(&self.read_buf) {
                Ok(Some((msg, consumed))) => {
                    self.read_buf.drain(..consumed);
                    out.push(msg);
                }
                Ok(None) => break,
                Err(e) => {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, e.to_string()));
                }
            }
        }

        if out.is_empty() && self.eof {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "D-Bus connection closed",
            ));
        }
        Ok(out)
    }
}

#[cfg(test)]
pub(crate) mod test_util {
    use std::fs;
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    pub struct PrivateBus {
        pub dir: PathBuf,
        pub address: String,
        child: Child,
    }

    impl PrivateBus {
        pub fn start() -> Self {
            Self::start_with_mode(false)
        }

        pub fn start_abstract() -> Self {
            Self::start_with_mode(true)
        }

        fn start_with_mode(use_abstract: bool) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "aurora-focus-dbus-test-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp dir for dbus-daemon");
            let sock_path = dir.join("bus");
            let address = if use_abstract {
                format!(
                    "unix:abstract=/tmp/aurora-focus-test-{}-{id}",
                    std::process::id()
                )
            } else {
                format!("unix:path={}", sock_path.display())
            };
            let conf_path = dir.join("bus.conf");
            let conf = format!(
                r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>{address}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#
            );
            fs::write(&conf_path, conf).expect("write bus.conf");

            let child = Command::new("dbus-daemon")
                .arg(format!("--config-file={}", conf_path.display()))
                .arg("--nofork")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn dbus-daemon");

            let deadline = Instant::now() + Duration::from_secs(5);
            if use_abstract {
                while super::DbusConn::connect_address(&address).is_err() {
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for abstract dbus-daemon socket"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
            } else {
                while !sock_path.exists() {
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for dbus-daemon socket"
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            Self {
                dir,
                address,
                child,
            }
        }
    }

    impl Drop for PrivateBus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbus::test_util::PrivateBus;

    #[test]
    fn address_parsing_percent_unescape_and_semicolons() {
        let targets = parse_address_list(
            "tcp:host=127.0.0.1,port=99;unix:path=/run/user/1000/my%20bus,guid=abcd;unix:abstract=/tmp/dbus-1234",
        )
        .unwrap();
        assert_eq!(
            targets,
            vec![
                UnixTarget::Path(b"/run/user/1000/my bus".to_vec()),
                UnixTarget::Abstract(b"/tmp/dbus-1234".to_vec()),
            ]
        );
        assert!(parse_address_list("tcp:host=127.0.0.1").is_err());
    }

    #[test]
    fn encode_decode_alignment_and_empty_dict_array() {
        // Test sa{sv}as with an EMPTY a{sv} (must still align to 8 bytes after u32 length!).
        let mut enc = DbusEncoder::new();
        enc.write_string("org.freedesktop.UPower.PowerProfiles");
        enc.write_array(8, |_| {}); // empty a{sv}
        enc.write_string_array(&["InvalidProp"]);

        let wire = encode_message(
            MessageType::Signal,
            0,
            7,
            &HeaderFields {
                path: Some(PPD_PATH),
                interface: Some(DBUS_PROPS_IFACE),
                member: Some("PropertiesChanged"),
                error_name: None,
                reply_serial: None,
                destination: None,
                signature: "sa{sv}as",
            },
            enc.as_bytes(),
        );
        let (msg, consumed) = try_decode_message(&wire).unwrap().unwrap();
        assert_eq!(consumed, wire.len());
        assert_eq!(msg.serial, 7);
        assert_eq!(msg.msg_type, MessageType::Signal);
        let (iface, changed, invalidated) = msg.decode_properties_changed().unwrap();
        assert_eq!(iface, PPD_DEST);
        assert!(changed.is_empty());
        assert_eq!(invalidated, vec!["InvalidProp"]);
    }

    #[test]
    fn decode_big_endian_message_and_complex_variants() {
        // Manually construct a big-endian ('B') PropertiesChanged signal containing:
        //   ActiveProfile: variant(s) = "power-saver"
        //   Profiles: variant(aa{sv}) = [ { "Profile": variant(s) = "balanced" } ]
        //   Count: variant(i) = -42
        //   Flag: variant(b) = true
        fn be_pad(buf: &mut Vec<u8>, align: usize) {
            let t = align_up(buf.len(), align);
            buf.resize(t, 0);
        }
        fn be_u32(buf: &mut Vec<u8>, v: u32) {
            be_pad(buf, 4);
            buf.extend_from_slice(&v.to_be_bytes());
        }
        fn be_i32(buf: &mut Vec<u8>, v: i32) {
            be_pad(buf, 4);
            buf.extend_from_slice(&v.to_be_bytes());
        }
        fn be_str(buf: &mut Vec<u8>, s: &str) {
            be_u32(buf, s.len() as u32);
            buf.extend_from_slice(s.as_bytes());
            buf.push(0);
        }
        fn be_sig(buf: &mut Vec<u8>, s: &str) {
            buf.push(s.len() as u8);
            buf.extend_from_slice(s.as_bytes());
            buf.push(0);
        }
        fn be_arr<F: FnOnce(&mut Vec<u8>)>(buf: &mut Vec<u8>, elem_align: usize, f: F) {
            be_pad(buf, 4);
            let lp = buf.len();
            buf.extend_from_slice(&0u32.to_be_bytes());
            be_pad(buf, elem_align);
            let start = buf.len();
            f(buf);
            let n = (buf.len() - start) as u32;
            buf[lp..lp + 4].copy_from_slice(&n.to_be_bytes());
        }

        let mut body = Vec::new();
        be_str(&mut body, PPD_DEST);
        be_arr(&mut body, 8, |b| {
            // Entry 1: "Profiles" -> variant(aa{sv})
            be_pad(b, 8);
            be_str(b, "Profiles");
            be_sig(b, "aa{sv}");
            be_arr(b, 4, |arr| {
                be_arr(arr, 8, |dict| {
                    be_pad(dict, 8);
                    be_str(dict, "Profile");
                    be_sig(dict, "s");
                    be_str(dict, "balanced");
                });
            });
            // Entry 2: "Count" -> variant(i)
            be_pad(b, 8);
            be_str(b, "Count");
            be_sig(b, "i");
            be_i32(b, -42);
            // Entry 3: "Flag" -> variant(b)
            be_pad(b, 8);
            be_str(b, "Flag");
            be_sig(b, "b");
            be_u32(b, 1);
            // Entry 4: "ActiveProfile" -> variant(s)
            be_pad(b, 8);
            be_str(b, "ActiveProfile");
            be_sig(b, "s");
            be_str(b, "power-saver");
        });
        be_arr(&mut body, 4, |_| {}); // empty invalidated

        let mut wire = Vec::new();
        wire.extend_from_slice(&[b'B', MessageType::Signal as u8, 0, 1]);
        be_u32(&mut wire, body.len() as u32);
        be_u32(&mut wire, 99);
        be_arr(&mut wire, 8, |h| {
            be_pad(h, 8);
            h.push(FIELD_PATH);
            be_sig(h, "o");
            be_str(h, PPD_PATH);

            be_pad(h, 8);
            h.push(FIELD_INTERFACE);
            be_sig(h, "s");
            be_str(h, DBUS_PROPS_IFACE);

            be_pad(h, 8);
            h.push(FIELD_MEMBER);
            be_sig(h, "s");
            be_str(h, "PropertiesChanged");

            be_pad(h, 8);
            h.push(FIELD_SIGNATURE);
            be_sig(h, "g");
            be_sig(h, "sa{sv}as");
        });
        be_pad(&mut wire, 8);
        wire.extend_from_slice(&body);

        // Partial chunking should return Ok(None) until complete.
        assert!(try_decode_message(&wire[..10]).unwrap().is_none());
        assert!(try_decode_message(&wire[..wire.len() - 1]).unwrap().is_none());

        let (msg, consumed) = try_decode_message(&wire).unwrap().unwrap();
        assert_eq!(consumed, wire.len());
        assert_eq!(msg.endian, Endian::Big);
        assert_eq!(msg.serial, 99);
        let (iface, map, inv) = msg.decode_properties_changed().unwrap();
        assert_eq!(iface, PPD_DEST);
        assert!(inv.is_empty());
        assert_eq!(map["ActiveProfile"].as_str(), Some("power-saver"));
        assert_eq!(map["Count"].as_i32(), Some(-42));
        assert_eq!(map["Flag"].as_bool(), Some(true));
        assert_eq!(
            msg.decode_active_profile_changed().unwrap().as_deref(),
            Some("power-saver")
        );
    }

    #[test]
    fn real_dbus_daemon_ppd_properties_and_name_owner_changed() {
        let bus = PrivateBus::start();

        let mut client = DbusConn::connect_address(&bus.address).unwrap();
        assert!(client.unique_name().starts_with(':'));

        client.add_match(&match_rule_ppd_properties_changed()).unwrap();
        client.add_match(&match_rule_name_owner_changed(PPD_DEST)).unwrap();
        assert_eq!(client.get_name_owner(PPD_DEST).unwrap(), None);

        // Second connection simulates power-profiles-daemon.
        let mut ppd = DbusConn::connect_address(&bus.address).unwrap();
        let rc = ppd.request_name(PPD_DEST, 0).unwrap();
        assert_eq!(rc, 1); // DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER

        assert_eq!(
            client.get_name_owner(PPD_DEST).unwrap().as_deref(),
            Some(ppd.unique_name())
        );

        // NameOwnerChanged arrived and must be preserved in client's pending queue!
        let msgs = client.drain_incoming().unwrap();
        assert!(
            msgs.iter().any(|m| {
                m.member.as_deref() == Some("NameOwnerChanged")
                    && m.decode_name_owner_changed().ok()
                        == Some((
                            PPD_DEST.to_string(),
                            String::new(),
                            ppd.unique_name().to_string(),
                        ))
            }),
            "expected NameOwnerChanged in {msgs:?}"
        );

        // Async Properties.Get for ActiveProfile: client sends, ppd replies with variant("balanced").
        let serial = client.send_get_ppd_active_profile_async().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut got_call = None;
        while Instant::now() < deadline {
            for m in ppd.drain_incoming().unwrap() {
                if m.msg_type == MessageType::MethodCall && m.member.as_deref() == Some("Get") {
                    got_call = Some(m);
                    break;
                }
            }
            if got_call.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let call = got_call.expect("ppd should receive Get");
        let mut reply_enc = DbusEncoder::new();
        reply_enc.write_variant("s", |v| v.write_string("balanced"));
        ppd.send_reply(call.serial, call.sender.as_deref(), "v", reply_enc.as_bytes())
            .unwrap();

        // Client receives the MethodReturn matching `serial`.
        let mut got_profile = None;
        while Instant::now() < deadline {
            for m in client.drain_incoming().unwrap() {
                if m.msg_type == MessageType::MethodReturn && m.reply_serial == Some(serial) {
                    got_profile = Some(m.decode_variant_string().unwrap());
                }
            }
            if got_profile.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(got_profile.as_deref(), Some("balanced"));

        // PPD emits PropertiesChanged("power-saver") along with an extra Profiles entry.
        let mut sig_enc = DbusEncoder::new();
        sig_enc.write_string(PPD_DEST);
        sig_enc.write_array(8, |d| {
            d.write_struct(|e| {
                e.write_string("PerformanceDegraded");
                e.write_variant("s", |v| v.write_string(""));
            });
            d.write_struct(|e| {
                e.write_string("ActiveProfile");
                e.write_variant("s", |v| v.write_string("power-saver"));
            });
        });
        sig_enc.write_string_array(&[]);
        ppd.send_signal(
            PPD_PATH,
            DBUS_PROPS_IFACE,
            "PropertiesChanged",
            "sa{sv}as",
            sig_enc.as_bytes(),
        )
        .unwrap();

        let mut got_changed = None;
        while Instant::now() < deadline {
            for m in client.drain_incoming().unwrap() {
                if m.msg_type == MessageType::Signal
                    && m.member.as_deref() == Some("PropertiesChanged")
                {
                    got_changed = m.decode_active_profile_changed().unwrap();
                }
            }
            if got_changed.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(got_changed.as_deref(), Some("power-saver"));

        // PPD disconnects -> client sees NameOwnerChanged with empty new_owner.
        let ppd_unique = ppd.unique_name().to_string();
        drop(ppd);
        let mut vanished = false;
        while Instant::now() < deadline {
            for m in client.drain_incoming().unwrap() {
                if m.member.as_deref() == Some("NameOwnerChanged")
                    && m.decode_name_owner_changed().ok()
                        == Some((PPD_DEST.to_string(), ppd_unique.clone(), String::new()))
                {
                    vanished = true;
                }
            }
            if vanished {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(vanished);
    }

    #[test]
    fn abstract_unix_socket_interleaved_signals_and_disconnect() {
        let bus = PrivateBus::start_abstract();
        let mut client = DbusConn::connect_address(&bus.address).unwrap();
        let mut peer = DbusConn::connect_address(&bus.address).unwrap();

        let rule = "type='signal',interface='io.test.Ping',member='Beat'";
        client.add_match(rule).unwrap();

        // Emit two signals BEFORE client issues a blocking GetNameOwner call.
        for label in ["one", "two"] {
            let mut enc = DbusEncoder::new();
            enc.write_string(label);
            peer.send_signal("/io/test", "io.test.Ping", "Beat", "s", enc.as_bytes())
                .unwrap();
        }
        std::thread::sleep(Duration::from_millis(20));

        // Blocking call must succeed AND preserve both earlier signals in pending queue!
        assert_eq!(
            client.get_name_owner(DBUS_DEST).unwrap().as_deref(),
            Some(DBUS_DEST)
        );
        assert!(client.has_pending());
        let msgs = client.drain_incoming().unwrap();
        let beats: Vec<String> = msgs
            .iter()
            .filter(|m| m.member.as_deref() == Some("Beat"))
            .map(|m| m.decode_string().unwrap())
            .collect();
        assert_eq!(beats, vec!["one", "two"]);

        // Kill dbus-daemon -> drain_incoming reports UnexpectedEof.
        drop(peer);
        drop(bus);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut got_eof = false;
        while Instant::now() < deadline {
            match client.drain_incoming() {
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    got_eof = true;
                    break;
                }
                Ok(_) => std::thread::sleep(Duration::from_millis(10)),
                Err(e) => panic!("unexpected error: {e}"),
            }
        }
        assert!(got_eof, "expected UnexpectedEof after dbus-daemon exit");
    }
}
