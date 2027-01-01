//! NSKeyedArchiver archives: decoding into [`Obj`], with the classes remoteAXService uses kept as objects, and
//! encoding the few values the host sends.
//!
//! `ns-keyed-archive` (which idevice uses) returns instances of custom classes unresolved and turns integer
//! dictionary keys into strings, so this is a small reader and writer of its own.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Cursor;
use std::ops::Range;

use plist::{Dictionary, Uid, Value};

use crate::{AxError, Result};

/// A decoded archive value
#[derive(Debug, Clone, PartialEq)]
pub enum Obj {
    Null,
    Bool(bool),
    /// Wide enough for both signed values and object IDs above `i64::MAX`
    Int(i128),
    Real(f64),
    Str(String),
    Data(Vec<u8>),
    Array(Vec<Obj>),
    /// Keys keep their decoded type (remoteAXService keys attributes by integer)
    Dict(Vec<(Obj, Obj)>),
    /// `NSValue` holding a CGRect: x, y, width, height
    Rect(f64, f64, f64, f64),
    /// `NSValue` holding a CGPoint
    Point(f64, f64),
    /// An instance of any other class, its fields resolved
    Object {
        class: String,
        fields: Vec<(String, Obj)>,
    },
}

impl Obj {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i128> {
        match self {
            Self::Int(i) => Some(*i),
            Self::Bool(b) => Some(i128::from(*b)),
            Self::Real(f) if f.fract() == 0.0 => Some(*f as i128),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            Self::Int(i) => Some(*i != 0),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Obj]> {
        match self {
            Self::Array(a) => Some(a),
            _ => None,
        }
    }

    /// A field of an object, or the value under a string key of a dictionary
    pub fn field(&self, name: &str) -> Option<&Obj> {
        match self {
            Self::Object { fields, .. } => fields.iter().find(|(k, _)| k == name).map(|(_, v)| v),
            Self::Dict(entries) => entries.iter().find(|(k, _)| k.as_str() == Some(name)).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn class(&self) -> Option<&str> {
        match self {
            Self::Object { class, .. } => Some(class),
            _ => None,
        }
    }
}

/// Deeper than this is garbage: such a value reads as [`Obj::Null`]
const MAX_DEPTH: usize = 200;

/// Values an archive may decode to, per byte of it (plus a floor). Each reference in an archive takes at least a
/// byte, so a real one stays well below this; one whose objects share children over and over (a DAG built to blow
/// up, `2^depth` values from a few hundred bytes) is refused instead of decoded for ever
const BUDGET_PER_BYTE: usize = 8;
const BUDGET_FLOOR: usize = 10_000;

/// Bytes an archive may decode to (strings, data, keys, class names and container slots), per byte of it (plus a
/// floor). Every reference to one shared object copies it, so an archive whose leaves are shared over and over is
/// refused instead of expanded into more memory than it takes
const BUDGET_BYTES_PER_BYTE: usize = 64;
const BUDGET_BYTES_FLOOR: usize = 1 << 20;

/// Zero-copy fast path for [`decode_root_string`]: borrows an ASCII root string (direct or `NS.string` dictionary)
/// directly from a `bplist00` `NSKeyedArchiver` payload without constructing `plist::Value`. Returns `None` for
/// non-`bplist00`, UTF-16, `"$null"`, or unexpected layouts so callers fall back to [`decode_root_string_fallback`].
pub(crate) fn probe_root_string(bytes: &[u8]) -> Option<&str> {
    let bp = Bplist::parse(bytes)?;
    let objects_idx = bp.dict_lookup(bp.top_object, "$objects")??;
    if !bp.is_array(objects_idx) {
        return None;
    }
    let top_dict = bp.dict_lookup(bp.top_object, "$top")??;
    let raw_root = match bp.dict_lookup(top_dict, "root")? {
        Some(v) => v,
        None => bp.dict_single_value(top_dict)?,
    };
    let root_idx = bp.resolve_one_uid(objects_idx, raw_root)?;
    if let Some(s) = bp.as_ascii_str(root_idx) {
        return (s != "$null").then_some(s);
    }
    let raw_str = bp.dict_lookup(root_idx, "NS.string")??;
    let resolved = bp.resolve_one_uid(objects_idx, raw_str)?;
    bp.as_ascii_str(resolved)
}

/// Decodes an archive whose root is a scalar string (such as a DTX invocation selector) without constructing a
/// full `Reader`, cycle-tracking `HashSet`, or intermediate [`Obj`]. Borrows directly from `bplist00` bytes on
/// the common ASCII path and falls back to `plist::Value::from_reader` otherwise.
pub(crate) fn decode_root_string(bytes: &[u8]) -> Option<Cow<'_, str>> {
    if let Some(s) = probe_root_string(bytes) {
        return Some(Cow::Borrowed(s));
    }
    decode_root_string_fallback(bytes).map(Cow::Owned)
}

fn decode_root_string_fallback(bytes: &[u8]) -> Option<String> {
    let top = Value::from_reader(Cursor::new(bytes)).ok()?;
    let dict = top.as_dictionary()?;
    let objects = dict.get("$objects")?.as_array()?;
    let root = dict.get("$top")?.as_dictionary().and_then(|t| t.get("root").or_else(|| t.values().next()))?;
    let val = match root {
        Value::Uid(u) => objects.get(usize::try_from(u.get()).ok()?)?,
        other => other,
    };
    match val {
        Value::String(s) if s != "$null" => Some(s.clone()),
        Value::Dictionary(d) => {
            let s = d.get("NS.string")?;
            let resolved = match s {
                Value::Uid(u) => objects.get(usize::try_from(u.get()).ok()?)?,
                other => other,
            };
            resolved.as_string().map(str::to_owned)
        }
        _ => None,
    }
}

/// Zero-copy top-level random-access view of an Apple `bplist00` binary plist.
///
/// Reads only the trailer, offset table entries, and specifically queried top-level objects so callers can inspect a
/// few header fields of a multi-megabyte `NSKeyedArchiver` payload without parsing its `$objects` table or cloning
/// embedded `NSData`. Every malformed, oversized, non-ASCII, or unsupported structure returns `None` so callers can
/// safely fall back to full [`decode`].
struct Bplist<'a> {
    bytes: &'a [u8],
    offset_size: u8,
    ref_size: u8,
    num_objects: u64,
    top_object: u64,
    offset_table_offset: usize,
}

impl<'a> Bplist<'a> {
    fn parse(bytes: &'a [u8]) -> Option<Self> {
        if bytes.len() < 40 || &bytes[..8] != b"bplist00" {
            return None;
        }
        let trailer_start = bytes.len() - 32;
        let trailer = &bytes[trailer_start..];
        let offset_size = trailer[6];
        let ref_size = trailer[7];
        if !matches!(offset_size, 1 | 2 | 3 | 4 | 8) || !matches!(ref_size, 1 | 2 | 3 | 4 | 8) {
            return None;
        }
        let num_objects = u64::from_be_bytes(trailer[8..16].try_into().ok()?);
        let top_object = u64::from_be_bytes(trailer[16..24].try_into().ok()?);
        let offset_table_offset = usize::try_from(u64::from_be_bytes(trailer[24..32].try_into().ok()?)).ok()?;
        if offset_table_offset < 8 || offset_table_offset > trailer_start || top_object >= num_objects {
            return None;
        }
        let offset_table_bytes = usize::try_from(num_objects.checked_mul(u64::from(offset_size))?).ok()?;
        if offset_table_offset.checked_add(offset_table_bytes)? > trailer_start {
            return None;
        }
        Some(Self { bytes, offset_size, ref_size, num_objects, top_object, offset_table_offset })
    }

    fn data_area(&self) -> &'a [u8] {
        &self.bytes[..self.offset_table_offset]
    }

    fn read_uint(&self, buf: &[u8], pos: usize, size: u8) -> Option<u64> {
        let n = usize::from(size);
        let end = pos.checked_add(n)?;
        let slice = buf.get(pos..end)?;
        let mut raw = [0u8; 8];
        raw[8 - n..].copy_from_slice(slice);
        Some(u64::from_be_bytes(raw))
    }

    fn object_offset(&self, index: u64) -> Option<usize> {
        if index >= self.num_objects {
            return None;
        }
        let entry_off = usize::try_from(index.checked_mul(u64::from(self.offset_size))?).ok()?;
        let pos = self.offset_table_offset.checked_add(entry_off)?;
        let off = usize::try_from(self.read_uint(self.bytes, pos, self.offset_size)?).ok()?;
        (8..self.offset_table_offset).contains(&off).then_some(off)
    }

    fn read_len(&self, marker_pos: usize, size_nibble: u8) -> Option<(usize, usize)> {
        if size_nibble < 0x0f {
            return Some((usize::from(size_nibble), marker_pos.checked_add(1)?));
        }
        let data = self.data_area();
        let int_marker = *data.get(marker_pos.checked_add(1)?)?;
        if int_marker & 0xf0 != 0x10 {
            return None;
        }
        let exp = int_marker & 0x0f;
        if exp > 3 {
            return None;
        }
        let byte_len = 1u8 << exp;
        let len_pos = marker_pos.checked_add(2)?;
        let len = usize::try_from(self.read_uint(data, len_pos, byte_len)?).ok()?;
        Some((len, len_pos.checked_add(usize::from(byte_len))?))
    }

    fn as_ascii_str(&self, index: u64) -> Option<&'a str> {
        let data = self.data_area();
        let pos = self.object_offset(index)?;
        let marker = *data.get(pos)?;
        if marker & 0xf0 != 0x50 {
            return None;
        }
        let (len, body) = self.read_len(pos, marker & 0x0f)?;
        let end = body.checked_add(len)?;
        let slice = data.get(body..end)?;
        slice.is_ascii().then(|| std::str::from_utf8(slice).ok()).flatten()
    }

    fn is_array(&self, index: u64) -> bool {
        let Some(pos) = self.object_offset(index) else {
            return false;
        };
        self.data_area().get(pos).is_some_and(|m| m & 0xf0 == 0xa0)
    }

    fn as_data_range(&self, index: u64) -> Option<Range<usize>> {
        let data = self.data_area();
        let pos = self.object_offset(index)?;
        let marker = *data.get(pos)?;
        if marker & 0xf0 != 0x40 {
            return None;
        }
        let (len, body) = self.read_len(pos, marker & 0x0f)?;
        let end = body.checked_add(len)?;
        (end <= data.len()).then_some(body..end)
    }

    fn as_data(&self, index: u64) -> Option<&'a [u8]> {
        self.data_area().get(self.as_data_range(index)?)
    }

    fn as_uid(&self, index: u64) -> Option<u64> {
        let data = self.data_area();
        let pos = self.object_offset(index)?;
        let marker = *data.get(pos)?;
        if marker & 0xf0 != 0x80 {
            return None;
        }
        let n = marker & 0x0f;
        if n >= 8 {
            return None;
        }
        let byte_len = usize::from(n) + 1;
        let start = pos.checked_add(1)?;
        let end = start.checked_add(byte_len)?;
        let mut raw = [0u8; 8];
        raw[8 - byte_len..].copy_from_slice(data.get(start..end)?);
        Some(u64::from_be_bytes(raw))
    }

    fn as_int(&self, index: u64) -> Option<i128> {
        let data = self.data_area();
        let pos = self.object_offset(index)?;
        let marker = *data.get(pos)?;
        let body = pos.checked_add(1)?;
        match marker {
            0x10 => Some(i128::from(*data.get(body)?)),
            0x11 => {
                let s = data.get(body..body.checked_add(2)?)?;
                Some(i128::from(u16::from_be_bytes([s[0], s[1]])))
            }
            0x12 => {
                let s = data.get(body..body.checked_add(4)?)?;
                Some(i128::from(u32::from_be_bytes([s[0], s[1], s[2], s[3]])))
            }
            0x13 => {
                let s = data.get(body..body.checked_add(8)?)?;
                Some(i128::from(i64::from_be_bytes(s.try_into().ok()?)))
            }
            0x14 => {
                let s = data.get(body..body.checked_add(16)?)?;
                let val = i128::from_be_bytes(s.try_into().ok()?);
                u64::try_from(val).ok().map(i128::from)
            }
            _ => None,
        }
    }

    fn array_get(&self, arr_idx: u64, elem_idx: u64) -> Option<u64> {
        let data = self.data_area();
        let pos = self.object_offset(arr_idx)?;
        let marker = *data.get(pos)?;
        if marker & 0xf0 != 0xa0 {
            return None;
        }
        let (len, body) = self.read_len(pos, marker & 0x0f)?;
        let elem = usize::try_from(elem_idx).ok()?;
        if elem >= len {
            return None;
        }
        let ref_size = usize::from(self.ref_size);
        let total_bytes = len.checked_mul(ref_size)?;
        if body.checked_add(total_bytes)? > data.len() {
            return None;
        }
        let ref_pos = body.checked_add(elem.checked_mul(ref_size)?)?;
        let target = self.read_uint(data, ref_pos, self.ref_size)?;
        (target < self.num_objects).then_some(target)
    }

    /// Looks up `key` in a small ASCII-keyed dictionary.
    ///
    /// Returns `None` if `dict_idx` is not a valid small ASCII-keyed dictionary (signaling fallback to full decode),
    /// `Some(None)` if the dictionary is valid and omits `key`, or `Some(Some(val_idx))` if found.
    fn dict_lookup(&self, dict_idx: u64, key: &str) -> Option<Option<u64>> {
        const MAX_PROBE_DICT_ENTRIES: usize = 256;
        let data = self.data_area();
        let pos = self.object_offset(dict_idx)?;
        let marker = *data.get(pos)?;
        if marker & 0xf0 != 0xd0 {
            return None;
        }
        let (len, body) = self.read_len(pos, marker & 0x0f)?;
        if len > MAX_PROBE_DICT_ENTRIES {
            return None;
        }
        let ref_size = usize::from(self.ref_size);
        let keys_bytes = len.checked_mul(ref_size)?;
        let vals_start = body.checked_add(keys_bytes)?;
        let vals_end = vals_start.checked_add(keys_bytes)?;
        if vals_end > data.len() {
            return None;
        }
        let mut found = None;
        for i in 0..len {
            let k_ref = self.read_uint(data, body + i * ref_size, self.ref_size)?;
            let v_ref = self.read_uint(data, vals_start + i * ref_size, self.ref_size)?;
            if k_ref >= self.num_objects || v_ref >= self.num_objects {
                return None;
            }
            let k = self.as_ascii_str(k_ref)?;
            if k == key {
                found = Some(v_ref);
            }
        }
        Some(found)
    }

    fn dict_single_value(&self, dict_idx: u64) -> Option<u64> {
        let data = self.data_area();
        let pos = self.object_offset(dict_idx)?;
        let marker = *data.get(pos)?;
        if marker & 0xf0 != 0xd0 {
            return None;
        }
        let (len, body) = self.read_len(pos, marker & 0x0f)?;
        if len != 1 {
            return None;
        }
        let ref_size = usize::from(self.ref_size);
        let val_pos = body.checked_add(ref_size)?;
        let val_ref = self.read_uint(data, val_pos, self.ref_size)?;
        (val_ref < self.num_objects).then_some(val_ref)
    }

    fn resolve_one_uid(&self, objects_idx: u64, idx: u64) -> Option<u64> {
        match self.as_uid(idx) {
            Some(u) => self.array_get(objects_idx, u),
            None => Some(idx),
        }
    }

    fn resolve_uid(&self, objects_idx: u64, mut idx: u64) -> Option<u64> {
        const MAX_UID_HOPS: usize = 4;
        for _ in 0..MAX_UID_HOPS {
            let Some(u) = self.as_uid(idx) else {
                return Some(idx);
            };
            idx = self.array_get(objects_idx, u)?;
        }
        self.as_uid(idx).is_none().then_some(idx)
    }

    fn archive_root(&self) -> Option<(u64, u64)> {
        let objects_idx = self.dict_lookup(self.top_object, "$objects")??;
        if !self.is_array(objects_idx) {
            return None;
        }
        let top_dict = self.dict_lookup(self.top_object, "$top")??;
        let raw_root = match self.dict_lookup(top_dict, "root")? {
            Some(v) => v,
            None => self.dict_single_value(top_dict)?,
        };
        let root_idx = self.resolve_uid(objects_idx, raw_root)?;
        Some((objects_idx, root_idx))
    }

    fn class_name(&self, objects_idx: u64, dict_idx: u64) -> Option<&'a str> {
        let class_val = self.dict_lookup(dict_idx, "$class")??;
        let class_uid = self.as_uid(class_val)?;
        let class_dict = self.array_get(objects_idx, class_uid)?;
        let name_val = self.dict_lookup(class_dict, "$classname")??;
        self.as_ascii_str(name_val)
    }

    fn opt_int_field(&self, objects_idx: u64, dict_idx: u64, key: &str) -> Option<i64> {
        match self.dict_lookup(dict_idx, key)? {
            None => Some(0),
            Some(raw_val) => {
                let resolved = self.resolve_uid(objects_idx, raw_val)?;
                if self.as_ascii_str(resolved) == Some("$null") {
                    return Some(0);
                }
                self.as_int(resolved).map(|v| v as i64)
            }
        }
    }
}

/// Borrows the raw inner byte slice from a `bplist00` `NSKeyedArchiver` wrapper whose root is `NSData` / `NSMutableData`
/// without parsing the whole plist or cloning the embedded data. Returns `None` on non-`bplist00` or unexpected inputs
/// so the caller falls back to full [`decode`].
pub(crate) fn probe_root_data(bytes: &[u8]) -> Option<&[u8]> {
    let bp = Bplist::parse(bytes)?;
    let (objects_idx, root_idx) = bp.archive_root()?;
    if let Some(data) = bp.as_data(root_idx) {
        return Some(data);
    }
    let class = bp.class_name(objects_idx, root_idx)?;
    if !matches!(class, "NSData" | "NSMutableData") {
        return None;
    }
    let raw_data = bp.dict_lookup(root_idx, "NS.data")??;
    let resolved = bp.resolve_uid(objects_idx, raw_data)?;
    bp.as_data(resolved)
}

/// Probes only the top-level `(associatedRequestType, notification)` integers of a `bplist00`-archived
/// `AXPTranslatorResponse` without walking `resultData` or parsing `$objects`.
///
/// Returns `None` if the input is not a `bplist00` `AXPTranslatorResponse` or any queried field has an unexpected
/// representation, signaling the caller to fall back to full [`decode`].
pub(crate) fn probe_response_header(inner_bytes: &[u8]) -> Option<(i64, i64)> {
    let bp = Bplist::parse(inner_bytes)?;
    let (objects_idx, root_idx) = bp.archive_root()?;
    if bp.class_name(objects_idx, root_idx)? != "AXPTranslatorResponse" {
        return None;
    }
    let request_type = bp.opt_int_field(objects_idx, root_idx, "associatedRequestType")?;
    let notification = bp.opt_int_field(objects_idx, root_idx, "notification")?;
    Some((request_type, notification))
}

/// Decodes one archive
pub fn decode(bytes: &[u8]) -> Result<Obj> {
    decode_within(bytes, bytes.len().saturating_mul(BUDGET_PER_BYTE).saturating_add(BUDGET_FLOOR)).map(|(o, _)| o)
}

/// [`decode`] with at most `budget` values; also how many it took
fn decode_within(bytes: &[u8], budget: usize) -> Result<(Obj, usize)> {
    decode_within_budgets(bytes, budget, byte_budget(bytes))
}

/// Bytes of decoded copies an archive of `bytes` may take: roomy for a real one, far too little for a shared leaf
/// copied once per reference
fn byte_budget(bytes: &[u8]) -> usize {
    bytes.len().saturating_mul(BUDGET_BYTES_PER_BYTE).saturating_add(BUDGET_BYTES_FLOOR)
}

/// [`decode_within`] with at most `budget` values and `bytes_budget` bytes of copied strings, data and slots
fn decode_within_budgets(bytes: &[u8], budget: usize, bytes_budget: usize) -> Result<(Obj, usize)> {
    let top = Value::from_reader(Cursor::new(bytes)).map_err(|e| AxError::Archive(e.to_string()))?;
    let dict = top.as_dictionary().ok_or_else(|| AxError::Archive("not a dictionary".into()))?;
    let objects =
        dict.get("$objects").and_then(Value::as_array).ok_or_else(|| AxError::Archive("no $objects".into()))?;
    let root = dict
        .get("$top")
        .and_then(Value::as_dictionary)
        .and_then(|t| t.get("root").or_else(|| t.values().next()))
        .ok_or_else(|| AxError::Archive("no $top root".into()))?;
    let reader = Reader {
        objects,
        visiting: Default::default(),
        exhausted: std::cell::Cell::new(false),
        budget: std::cell::Cell::new(budget),
        bytes_left: std::cell::Cell::new(bytes_budget),
    };
    let obj = reader.resolve(root, 0);
    if reader.exhausted.get() {
        return Err(AxError::Archive("too many values for its size".into()));
    }
    Ok((obj, budget - reader.budget.get()))
}

struct Reader<'a> {
    objects: &'a [Value],
    /// The objects being decoded on the way down: one that refers back to one of them is a cycle, read as
    /// [`Obj::Null`]
    visiting: std::cell::RefCell<std::collections::HashSet<u64>>,
    /// Values still to be decoded ([`BUDGET_PER_BYTE`]); at 0 everything reads as [`Obj::Null`] and the archive is
    /// refused
    budget: std::cell::Cell<usize>,
    /// Bytes the copies decoded so far may still take ([`BUDGET_BYTES_PER_BYTE`])
    bytes_left: std::cell::Cell<usize>,
    /// A value was left out for want of a budget (one that used the last of it exactly is fine)
    exhausted: std::cell::Cell<bool>,
}

impl Reader<'_> {
    fn resolve(&self, v: &Value, depth: usize) -> Obj {
        // every value read is a slot, a depth-truncated placeholder included
        if self.budget.get() == 0 {
            self.exhausted.set(true);
            return Obj::Null;
        }
        self.budget.set(self.budget.get() - 1);
        if depth > MAX_DEPTH {
            return Obj::Null;
        }
        match v {
            // (on a 32-bit target a UID past usize isn't truncated to another object)
            Value::Uid(u) => match usize::try_from(u.get()).ok().and_then(|i| self.objects.get(i)) {
                Some(Value::String(s)) if s == "$null" => Obj::Null,
                Some(o) => {
                    if !self.visiting.borrow_mut().insert(u.get()) {
                        return Obj::Null;
                    }
                    let r = self.resolve(o, depth + 1);
                    self.visiting.borrow_mut().remove(&u.get());
                    r
                }
                None => Obj::Null,
            },
            Value::Boolean(b) => Obj::Bool(*b),
            Value::Integer(i) => {
                Obj::Int(i.as_signed().map(i128::from).or_else(|| i.as_unsigned().map(i128::from)).unwrap_or(0))
            }
            Value::Real(f) => Obj::Real(*f),
            Value::String(s) => {
                if !self.take_bytes(s.len()) {
                    return Obj::Null;
                }
                Obj::Str(s.clone())
            }
            Value::Data(d) => {
                if !self.take_bytes(d.len()) {
                    return Obj::Null;
                }
                Obj::Data(d.clone())
            }
            Value::Array(a) => Obj::Array(self.entries(a.iter(), depth + 1)),
            Value::Dictionary(d) => self.instance(d, depth),
            _ => Obj::Null,
        }
    }

    /// Takes `n` bytes of the byte budget; `false` and the archive is refused when they do not fit
    fn take_bytes(&self, n: usize) -> bool {
        if self.bytes_left.get() < n {
            self.exhausted.set(true);
            return false;
        }
        self.bytes_left.set(self.bytes_left.get() - n);
        true
    }

    /// Resolves the entries of a container, stopping as soon as a budget runs out instead of allocating the rest
    fn entries<'b>(&self, items: impl Iterator<Item = &'b Value>, depth: usize) -> Vec<Obj> {
        let mut out = Vec::new();
        for x in items {
            // the slot each entry sits in takes memory as well as the entry itself
            if self.budget.get() == 0 || !self.take_bytes(std::mem::size_of::<Obj>()) {
                self.exhausted.set(true);
                break;
            }
            out.push(self.resolve(x, depth));
            if self.exhausted.get() {
                break;
            }
        }
        out
    }

    fn class_name(&self, d: &Dictionary) -> &str {
        d.get("$class")
            .and_then(|c| match c {
                Value::Uid(u) => usize::try_from(u.get()).ok().and_then(|i| self.objects.get(i)),
                _ => None,
            })
            .and_then(Value::as_dictionary)
            .and_then(|c| c.get("$classname"))
            .and_then(Value::as_string)
            .unwrap_or("")
    }

    fn list(&self, d: &Dictionary, key: &str, depth: usize) -> Vec<Obj> {
        d.get(key).and_then(Value::as_array).map(|a| self.entries(a.iter(), depth + 1)).unwrap_or_default()
    }

    fn instance(&self, d: &Dictionary, depth: usize) -> Obj {
        let class = self.class_name(d);
        match class {
            "NSDictionary" | "NSMutableDictionary" => {
                let keys = self.list(d, "NS.keys", depth);
                let values = self.list(d, "NS.objects", depth);
                Obj::Dict(self.pairs(keys, values))
            }
            "NSArray" | "NSMutableArray" | "NSSet" | "NSMutableSet" | "NSOrderedSet" | "NSMutableOrderedSet" => {
                Obj::Array(self.list(d, "NS.objects", depth))
            }
            "NSString" | "NSMutableString" => {
                d.get("NS.string").map(|s| self.resolve(s, depth + 1)).unwrap_or(Obj::Str(String::new()))
            }
            "NSAttributedString" | "NSMutableAttributedString" => {
                d.get("NSString").map(|s| self.resolve(s, depth + 1)).unwrap_or(Obj::Str(String::new()))
            }
            "NSData" | "NSMutableData" => d.get("NS.data").map(|s| self.resolve(s, depth + 1)).unwrap_or(Obj::Null),
            "NSValue" => {
                let text =
                    |key| d.get(key).map(|v| self.resolve(v, depth + 1)).and_then(|o| o.as_str().map(str::to_owned));
                if let Some(n) = text("NS.rectval").map(|s| numbers(&s)).filter(|n| n.len() == 4) {
                    Obj::Rect(n[0], n[1], n[2], n[3])
                } else if let Some(n) = text("NS.pointval").map(|s| numbers(&s)).filter(|n| n.len() == 2) {
                    Obj::Point(n[0], n[1])
                } else {
                    self.object(class.to_owned(), d, depth)
                }
            }
            _ => self.object(class.to_owned(), d, depth),
        }
    }

    fn object(&self, class: String, d: &Dictionary, depth: usize) -> Obj {
        let class = if self.take_bytes(class.len()) { class } else { String::new() };
        let mut fields = Vec::new();
        for (k, v) in d.iter().filter(|(k, _)| *k != "$class") {
            // the key's bytes and the pair's slot are as much memory as the value
            if !self.take_bytes(k.len() + std::mem::size_of::<(String, Obj)>()) {
                break;
            }
            fields.push((k.clone(), self.resolve(v, depth + 1)));
            if self.exhausted.get() {
                break;
            }
        }
        Obj::Object { class, fields }
    }

    /// Zips dictionary keys with their values, stopping when the byte budget cannot hold another pair
    fn pairs(&self, keys: Vec<Obj>, values: Vec<Obj>) -> Vec<(Obj, Obj)> {
        let mut out = Vec::new();
        for (k, v) in keys.into_iter().zip(values) {
            if !self.take_bytes(std::mem::size_of::<(Obj, Obj)>()) {
                break;
            }
            out.push((k, v));
        }
        out
    }
}

/// The numbers in NSStringFromRect's `{{x, y}, {w, h}}` or NSStringFromPoint's `{x, y}`
fn numbers(s: &str) -> Vec<f64> {
    s.split(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | '-' | '+' | 'e' | 'E')))
        .filter_map(|t| t.parse::<f64>().ok())
        .filter(|n| n.is_finite())
        .collect()
}

/// Builds one archive the way NSKeyedArchiver lays it out
struct Writer {
    objects: Vec<Value>,
    classes: HashMap<String, Uid>,
}

impl Writer {
    fn new() -> Self {
        Self { objects: vec![Value::String("$null".into())], classes: HashMap::new() }
    }

    fn add(&mut self, v: Value) -> Uid {
        self.objects.push(v);
        Uid::new(self.objects.len() as u64 - 1)
    }

    fn class(&mut self, name: &str) -> Uid {
        if let Some(u) = self.classes.get(name) {
            return *u;
        }
        let mut d = Dictionary::new();
        d.insert("$classname".into(), Value::String(name.into()));
        d.insert("$classes".into(), Value::Array(vec![Value::String(name.into()), Value::String("NSObject".into())]));
        let u = self.add(Value::Dictionary(d));
        self.classes.insert(name.into(), u);
        u
    }

    fn finish(self, root: Uid) -> Vec<u8> {
        let mut top = Dictionary::new();
        top.insert("root".into(), Value::Uid(root));
        let mut d = Dictionary::new();
        d.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
        d.insert("$version".into(), Value::Integer(100_000u64.into()));
        d.insert("$top".into(), Value::Dictionary(top));
        d.insert("$objects".into(), Value::Array(self.objects));
        let mut out = Vec::new();
        // writing a plist into a Vec cannot fail
        plist::to_writer_binary(&mut out, &Value::Dictionary(d)).expect("plist into memory");
        out
    }
}

/// An archived scalar (a bool, an integer, a string) as the root
pub fn encode_scalar(v: Value) -> Vec<u8> {
    let mut w = Writer::new();
    let root = w.add(v);
    w.finish(root)
}

/// Archived bytes: an NSData
pub fn encode_data(bytes: &[u8]) -> Vec<u8> {
    encode_scalar(Value::Data(bytes.to_vec()))
}

/// An archived NSDictionary of string keys and integer values
pub fn encode_int_dict(entries: &[(&str, i64)]) -> Vec<u8> {
    let mut w = Writer::new();
    let keys: Vec<Value> = entries.iter().map(|(k, _)| Value::Uid(w.add(Value::String((*k).into())))).collect();
    let values: Vec<Value> = entries.iter().map(|(_, v)| Value::Uid(w.add(Value::Integer((*v).into())))).collect();
    let class = w.class("NSDictionary");
    let mut d = Dictionary::new();
    d.insert("NS.keys".into(), Value::Array(keys));
    d.insert("NS.objects".into(), Value::Array(values));
    d.insert("$class".into(), Value::Uid(class));
    let root = w.add(Value::Dictionary(d));
    w.finish(root)
}

/// A request parameter
#[derive(Debug, Clone, PartialEq)]
pub enum Param {
    Int(i64),
    Ints(Vec<i64>),
    /// An `NSValue` holding a CGPoint: x, y
    Point(f64, f64),
}

/// An element as the phone names it: its process and an ID unique within it
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ObjectRef {
    pub pid: i64,
    pub id: u64,
    pub is_app: bool,
}

/// Sentinel values chosen so `plist::BinaryWriter` emits dedicated fixed-width integer objects (`0x13` for 8-byte
/// signed `i64`, `0x14` for 16-byte signed `i128` covering `u64 > i64::MAX`) without deduplicating against any other
/// integer in an attribute request.
const PID_SENTINEL: i64 = -0x517C_C1B7_2722_0A95;
const ID64_SENTINEL: u64 = 0x5A3E_1C7B_9D2F_4E61;
const ID128_SENTINEL: u64 = 0xA53E_1C7B_9D2F_4E61;
const MAX_TEMPLATE_CACHE: usize = 16;

fn collides_with_sentinel(v: i64) -> bool {
    v == PID_SENTINEL || v == ID64_SENTINEL as i64
}

struct RequestTemplateBytes {
    /// Pre-encoded outer `NSKeyedArchiver` (`encode_data(&inner)`) containing the fixed-width inner
    /// `AXPTranslatorRequest` verbatim at `inner_range`.
    outer: Vec<u8>,
    inner_range: Range<usize>,
    /// Offsets relative to `inner_range.start` (structurally anchored via `Bplist::parse`).
    pid_offset: usize,
    id_offset: usize,
    is_app_offset: usize,
}

impl RequestTemplateBytes {
    fn build(
        request_type: i64,
        attribute: i64,
        attrs: &[i64],
        client_type: i64,
        id_sentinel: u64,
        wide_id: bool,
    ) -> Option<Self> {
        let sentinel = ObjectRef { pid: PID_SENTINEL, id: id_sentinel, is_app: true };
        let params = [("attributes", Param::Ints(attrs.to_vec()))];
        let inner = encode_request_dynamic(request_type, attribute, 0, Some(sentinel), &params, client_type);
        let bp = Bplist::parse(&inner)?;
        let (objects_idx, root_idx) = bp.archive_root()?;
        let trans_ref = bp.dict_lookup(root_idx, "translation")??;
        let trans_idx = bp.resolve_uid(objects_idx, trans_ref)?;

        let pid_idx = bp.dict_lookup(trans_idx, "pid")??;
        let pid_pos = bp.object_offset(pid_idx)?;
        if inner.get(pid_pos) != Some(&0x13) || inner.get(pid_pos + 1..pid_pos + 9) != Some(&PID_SENTINEL.to_be_bytes())
        {
            return None;
        }
        let pid_offset = pid_pos + 1;

        let id_ref = bp.dict_lookup(trans_idx, "objectID")??;
        let id_idx = bp.resolve_uid(objects_idx, id_ref)?;
        let id_pos = bp.object_offset(id_idx)?;
        let id_offset = if wide_id {
            if inner.get(id_pos) != Some(&0x14)
                || inner.get(id_pos + 1..id_pos + 9) != Some(&[0u8; 8])
                || inner.get(id_pos + 9..id_pos + 17) != Some(&id_sentinel.to_be_bytes())
            {
                return None;
            }
            id_pos + 9
        } else {
            if inner.get(id_pos) != Some(&0x13) || inner.get(id_pos + 1..id_pos + 9) != Some(&id_sentinel.to_be_bytes())
            {
                return None;
            }
            id_pos + 1
        };

        let is_app_idx = bp.dict_lookup(trans_idx, "isApplicationElement")??;
        let did_pop_idx = bp.dict_lookup(trans_idx, "didPopuldateAppInfo")??;
        if is_app_idx == did_pop_idx || pid_idx == id_idx || pid_idx == is_app_idx || id_idx == is_app_idx {
            return None;
        }
        let is_app_offset = bp.object_offset(is_app_idx)?;
        if inner.get(is_app_offset) != Some(&0x09) {
            return None;
        }

        // Pre-encode the outer `NSData` archive wrapper once and anchor the verbatim inner slice inside it.
        let outer = encode_data(&inner);
        let outer_bp = Bplist::parse(&outer)?;
        let (_, outer_root) = outer_bp.archive_root()?;
        let inner_range = outer_bp.as_data_range(outer_root)?;
        if outer.get(inner_range.clone()) != Some(inner.as_slice()) {
            return None;
        }
        let outer_pid = inner_range.start.checked_add(pid_offset)?;
        let outer_id = inner_range.start.checked_add(id_offset)?;
        let outer_is_app = inner_range.start.checked_add(is_app_offset)?;
        if outer.get(outer_pid..outer_pid.checked_add(8)?) != Some(&PID_SENTINEL.to_be_bytes())
            || outer.get(outer_id..outer_id.checked_add(8)?) != Some(&id_sentinel.to_be_bytes())
            || outer.get(outer_is_app) != Some(&0x09)
        {
            return None;
        }

        Some(Self { outer, inner_range, pid_offset, id_offset, is_app_offset })
    }

    fn instantiate_inner(&self, o: ObjectRef) -> Vec<u8> {
        let mut out = self.outer[self.inner_range.clone()].to_vec();
        out[self.pid_offset..self.pid_offset + 8].copy_from_slice(&o.pid.to_be_bytes());
        out[self.id_offset..self.id_offset + 8].copy_from_slice(&o.id.to_be_bytes());
        out[self.is_app_offset] = if o.is_app { 0x09 } else { 0x08 };
        out
    }

    fn outer_len(&self) -> usize {
        self.outer.len()
    }

    fn write_outer_into(&self, o: ObjectRef, out: &mut Vec<u8>) {
        let base = out.len();
        out.extend_from_slice(&self.outer);
        let inner_base = base + self.inner_range.start;
        out[inner_base + self.pid_offset..inner_base + self.pid_offset + 8].copy_from_slice(&o.pid.to_be_bytes());
        out[inner_base + self.id_offset..inner_base + self.id_offset + 8].copy_from_slice(&o.id.to_be_bytes());
        out[inner_base + self.is_app_offset] = if o.is_app { 0x09 } else { 0x08 };
    }
}

struct AttrRequestTemplate {
    request_type: i64,
    attribute: i64,
    client_type: i64,
    attrs: Vec<i64>,
    /// Fixed-width `bplist00` template using an 8-byte `0x13` integer slot for `objectID <= i64::MAX as u64`.
    i64_id: RequestTemplateBytes,
    /// Fixed-width `bplist00` template using a 16-byte `0x14` integer slot for `objectID > i64::MAX as u64`.
    u64_id: RequestTemplateBytes,
}

impl AttrRequestTemplate {
    fn matches(&self, request_type: i64, attribute: i64, client_type: i64, attrs: &[i64]) -> bool {
        self.request_type == request_type
            && self.attribute == attribute
            && self.client_type == client_type
            && self.attrs.as_slice() == attrs
    }

    fn build(request_type: i64, attribute: i64, client_type: i64, attrs: &[i64]) -> Option<Self> {
        if collides_with_sentinel(request_type)
            || collides_with_sentinel(attribute)
            || collides_with_sentinel(client_type)
            || attrs.iter().copied().any(collides_with_sentinel)
        {
            return None;
        }
        let i64_id = RequestTemplateBytes::build(request_type, attribute, attrs, client_type, ID64_SENTINEL, false)?;
        let u64_id = RequestTemplateBytes::build(request_type, attribute, attrs, client_type, ID128_SENTINEL, true)?;
        Some(Self { request_type, attribute, client_type, attrs: attrs.to_vec(), i64_id, u64_id })
    }

    fn select(&self, o: ObjectRef) -> &RequestTemplateBytes {
        if o.id <= i64::MAX as u64 { &self.i64_id } else { &self.u64_id }
    }
}

thread_local! {
    static ATTR_TEMPLATES: std::cell::RefCell<Vec<AttrRequestTemplate>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn with_attr_request_template<R>(
    request_type: i64,
    attribute: i64,
    attrs: &[i64],
    client_type: i64,
    f: impl FnOnce(&AttrRequestTemplate) -> R,
) -> Option<R> {
    ATTR_TEMPLATES.with(|cell| {
        let mut cache = cell.borrow_mut();
        if let Some(pos) = cache.iter().position(|t| t.matches(request_type, attribute, client_type, attrs)) {
            if pos > 0 {
                let tmpl = cache.remove(pos);
                cache.insert(0, tmpl);
            }
            return Some(f(&cache[0]));
        }
        let tmpl = AttrRequestTemplate::build(request_type, attribute, client_type, attrs)?;
        let out = f(&tmpl);
        if cache.len() >= MAX_TEMPLATE_CACHE {
            cache.pop();
        }
        cache.insert(0, tmpl);
        Some(out)
    })
}

fn try_encode_attr_request_template(
    request_type: i64,
    attribute: i64,
    o: ObjectRef,
    attrs: &[i64],
    client_type: i64,
) -> Option<Vec<u8>> {
    with_attr_request_template(request_type, attribute, attrs, client_type, |tmpl| tmpl.select(o).instantiate_inner(o))
}

/// Emits the outer `NSKeyedArchiver` (`encode_data(&encode_request(...))`) bytes for an attribute request directly
/// from the cached combined `bplist00` template, passing `(outer_len, write_into_buf)` to `emit` with zero
/// intermediate heap allocations. Returns `false` if template caching declines (e.g. sentinel collision), in which
/// case `emit` is not called.
pub(crate) fn emit_attr_request_data(
    request_type: i64,
    attribute: i64,
    o: ObjectRef,
    attrs: &[i64],
    client_type: i64,
    emit: impl FnOnce(usize, &dyn Fn(&mut Vec<u8>)),
) -> bool {
    with_attr_request_template(request_type, attribute, attrs, client_type, |tmpl| {
        let bytes = tmpl.select(o);
        let write = |dst: &mut Vec<u8>| bytes.write_outer_into(o, dst);
        emit(bytes.outer_len(), &write);
    })
    .is_some()
}

/// An archived `AXPTranslatorRequest`, with the keys its `encodeWithCoder:` writes (`actionType = 0`).
pub fn encode_request(
    request_type: i64,
    attribute: i64,
    object: Option<ObjectRef>,
    params: &[(&str, Param)],
    client_type: i64,
) -> Vec<u8> {
    encode_request_with_action(request_type, attribute, 0, object, params, client_type)
}

/// An archived `AXPTranslatorRequest` with an explicit `actionType` (used by `request::ACTION = 7`, e.g.
/// `action::PRESS = 5`). The cached attribute-request template fast path is only used when `action_type == 0`.
pub fn encode_request_with_action(
    request_type: i64,
    attribute: i64,
    action_type: i64,
    object: Option<ObjectRef>,
    params: &[(&str, Param)],
    client_type: i64,
) -> Vec<u8> {
    if action_type == 0
        && let (Some(o), [("attributes", Param::Ints(attrs))]) = (object, params)
        && let Some(bytes) = try_encode_attr_request_template(request_type, attribute, o, attrs, client_type)
    {
        return bytes;
    }
    encode_request_dynamic(request_type, attribute, action_type, object, params, client_type)
}

fn encode_request_dynamic(
    request_type: i64,
    attribute: i64,
    action_type: i64,
    object: Option<ObjectRef>,
    params: &[(&str, Param)],
    client_type: i64,
) -> Vec<u8> {
    let mut w = Writer::new();
    let root = w.add(Value::Boolean(false)); // placeholder, replaced below
    let mut d = Dictionary::new();
    d.insert("requestType".into(), Value::Integer(request_type.into()));
    d.insert("attributeType".into(), Value::Integer(attribute.into()));
    d.insert("actionType".into(), Value::Integer(action_type.into()));
    d.insert("clientType".into(), Value::Integer(client_type.into()));
    let translation = match object {
        Some(o) => {
            let id = w.add(Value::Integer(o.id.into()));
            let class = w.class("AXPTranslationObject");
            let mut t = Dictionary::new();
            t.insert("$class".into(), Value::Uid(class));
            t.insert("bridgeDelegateToken".into(), Value::Uid(Uid::new(0)));
            t.insert("didPopuldateAppInfo".into(), Value::Boolean(false));
            t.insert("isApplicationElement".into(), Value::Boolean(o.is_app));
            t.insert("objectID".into(), Value::Uid(id));
            t.insert("pid".into(), Value::Integer(o.pid.into()));
            t.insert("rawElementData".into(), Value::Uid(Uid::new(0)));
            w.add(Value::Dictionary(t))
        }
        None => Uid::new(0),
    };
    d.insert("translation".into(), Value::Uid(translation));
    let parameters = if params.is_empty() {
        Uid::new(0)
    } else {
        let keys: Vec<Value> = params.iter().map(|(k, _)| Value::Uid(w.add(Value::String((*k).into())))).collect();
        let values: Vec<Value> = params
            .iter()
            .map(|(_, p)| {
                Value::Uid(match p {
                    Param::Int(i) => w.add(Value::Integer((*i).into())),
                    Param::Ints(list) => {
                        let items: Vec<Value> =
                            list.iter().map(|i| Value::Uid(w.add(Value::Integer((*i).into())))).collect();
                        let class = w.class("NSArray");
                        let mut a = Dictionary::new();
                        a.insert("NS.objects".into(), Value::Array(items));
                        a.insert("$class".into(), Value::Uid(class));
                        w.add(Value::Dictionary(a))
                    }
                    Param::Point(x, y) => {
                        // as NSKeyedArchiver writes `+[NSValue valueWithCGPoint:]`
                        let text = w.add(Value::String(format!("{{{x}, {y}}}")));
                        let class = w.class("NSValue");
                        let mut v = Dictionary::new();
                        v.insert("NS.pointval".into(), Value::Uid(text));
                        v.insert("NS.special".into(), Value::Integer(1.into()));
                        v.insert("$class".into(), Value::Uid(class));
                        w.add(Value::Dictionary(v))
                    }
                })
            })
            .collect();
        let class = w.class("NSDictionary");
        let mut p = Dictionary::new();
        p.insert("NS.keys".into(), Value::Array(keys));
        p.insert("NS.objects".into(), Value::Array(values));
        p.insert("$class".into(), Value::Uid(class));
        w.add(Value::Dictionary(p))
    };
    d.insert("parameters".into(), Value::Uid(parameters));
    let class = w.class("AXPTranslatorRequest");
    d.insert("$class".into(), Value::Uid(class));
    w.objects[root.get() as usize] = Value::Dictionary(d);
    w.finish(root)
}

#[cfg(test)]
pub(crate) fn encode_attr_response(
    object: ObjectRef,
    error: i64,
    label: Option<&str>,
    children: &[ObjectRef],
) -> Vec<u8> {
    let mut w = Writer::new();
    let root = w.add(Value::Boolean(false));

    let encode_obj = |w: &mut Writer, o: ObjectRef| {
        let id = w.add(Value::Integer(o.id.into()));
        let class = w.class("AXPTranslationObject");
        let mut t = Dictionary::new();
        t.insert("$class".into(), Value::Uid(class));
        t.insert("isApplicationElement".into(), Value::Boolean(o.is_app));
        t.insert("objectID".into(), Value::Uid(id));
        t.insert("pid".into(), Value::Integer(o.pid.into()));
        w.add(Value::Dictionary(t))
    };

    let assoc = encode_obj(&mut w, object);
    let result_uid = if error != 0 {
        Uid::new(0)
    } else {
        let mut keys = Vec::new();
        let mut vals = Vec::new();
        if let Some(l) = label {
            keys.push(Value::Uid(w.add(Value::Integer((crate::tree::attr::LABEL as i64).into()))));
            vals.push(Value::Uid(w.add(Value::String(l.into()))));
        }
        if !children.is_empty() {
            let kids: Vec<Value> = children.iter().map(|c| Value::Uid(encode_obj(&mut w, *c))).collect();
            let arr_class = w.class("NSArray");
            let mut arr = Dictionary::new();
            arr.insert("NS.objects".into(), Value::Array(kids));
            arr.insert("$class".into(), Value::Uid(arr_class));
            let arr_uid = w.add(Value::Dictionary(arr));
            keys.push(Value::Uid(w.add(Value::Integer((crate::tree::attr::CHILDREN as i64).into()))));
            vals.push(Value::Uid(arr_uid));
        }
        let dict_class = w.class("NSDictionary");
        let mut dict = Dictionary::new();
        dict.insert("NS.keys".into(), Value::Array(keys));
        dict.insert("NS.objects".into(), Value::Array(vals));
        dict.insert("$class".into(), Value::Uid(dict_class));
        w.add(Value::Dictionary(dict))
    };

    let mut resp = Dictionary::new();
    resp.insert("associatedRequestType".into(), Value::Integer(crate::session::request::ATTRIBUTES.into()));
    resp.insert("notification".into(), Value::Integer(0i64.into()));
    resp.insert("error".into(), Value::Integer(error.into()));
    resp.insert("associatedTranslationObject".into(), Value::Uid(assoc));
    resp.insert("resultData".into(), Value::Uid(result_uid));
    let resp_class = w.class("AXPTranslatorResponse");
    resp.insert("$class".into(), Value::Uid(resp_class));
    w.objects[root.get() as usize] = Value::Dictionary(resp);
    w.finish(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An archive of `objects` (object 0 is `$null`, the root is object 1), as the phone would send one
    fn archive(objects: Vec<Value>) -> Vec<u8> {
        let mut all = vec![Value::String("$null".into())];
        all.extend(objects);
        let mut top = Dictionary::new();
        top.insert("root".into(), Value::Uid(plist::Uid::new(1)));
        let mut d = Dictionary::new();
        d.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
        d.insert("$objects".into(), Value::Array(all));
        d.insert("$top".into(), Value::Dictionary(top));
        let mut out = Vec::new();
        Value::Dictionary(d).to_writer_binary(&mut out).unwrap();
        out
    }

    /// An `NSArray` instance of the given objects, its class at `class`
    fn ns_array(items: &[u64], class: u64) -> Value {
        let mut d = Dictionary::new();
        d.insert("$class".into(), Value::Uid(plist::Uid::new(class)));
        d.insert("NS.objects".into(), Value::Array(items.iter().map(|&u| Value::Uid(plist::Uid::new(u))).collect()));
        Value::Dictionary(d)
    }

    fn class(name: &str) -> Value {
        let mut d = Dictionary::new();
        d.insert("$classname".into(), Value::String(name.into()));
        Value::Dictionary(d)
    }

    /// An object that holds itself is a cycle: it reads as null there, not as a recursion 200 deep
    #[test]
    fn a_cycle_reads_as_null() {
        // 1: an array holding itself and a string; 2: its class; 3: the string
        let bytes = archive(vec![ns_array(&[1, 3], 2), class("NSArray"), Value::String("x".into())]);
        let Obj::Array(items) = decode(&bytes).unwrap() else { panic!("not an array") };
        assert!(matches!(items[0], Obj::Null), "{items:?}");
        assert_eq!(items[1].as_str(), Some("x"));
    }

    /// Objects that each hold the next one twice: 2^60 values from a few hundred bytes. Refused at once
    #[test]
    fn an_archive_built_to_blow_up_is_refused() {
        const LEVELS: u64 = 60;
        let class_at = LEVELS + 2;
        let mut objects: Vec<Value> = (1..=LEVELS).map(|i| ns_array(&[i + 1, i + 1], class_at)).collect();
        objects.push(Value::String("leaf".into()));
        objects.push(class("NSArray"));
        let bytes = archive(objects);
        let t0 = std::time::Instant::now();
        assert!(matches!(decode(&bytes), Err(AxError::Archive(_))));
        assert!(t0.elapsed() < std::time::Duration::from_secs(2), "{:?}", t0.elapsed());
        // shared, but small: decoded
        let mut objects: Vec<Value> = (1..=4).map(|i| ns_array(&[i + 1, i + 1], 6)).collect();
        objects.push(Value::String("leaf".into()));
        objects.push(class("NSArray"));
        let bytes = archive(objects);
        let Obj::Array(top) = decode(&bytes).unwrap() else { panic!("not an array") };
        assert_eq!(top.len(), 2);
        // a budget used up exactly is enough; one value short isn't
        let (_, took) = decode_within(&bytes, usize::MAX).unwrap();
        assert!(decode_within(&bytes, took).is_ok());
        assert!(decode_within(&bytes, took - 1).is_err());
    }

    /// A big leaf referenced from many places is copied once per reference: the bytes copied, not the archive's own
    /// size, are what limits the memory a decoded archive may take.
    #[test]
    fn a_shared_leaf_is_only_copied_as_far_as_the_byte_budget_allows() {
        let with_refs = |refs: usize| {
            let mut ndata = Dictionary::new();
            ndata.insert("$class".into(), Value::Uid(plist::Uid::new(4)));
            ndata.insert("NS.data".into(), Value::Data(vec![7u8; 1024]));
            archive(vec![ns_array(&vec![2; refs], 3), Value::Dictionary(ndata), class("NSArray"), class("NSData")])
        };

        // four references: decoded within the budget of the copies they make, refused below it
        let few = with_refs(4);
        assert!(decode(&few).is_ok());
        let (_, took) = decode_within_budgets(&few, usize::MAX, usize::MAX).unwrap();
        assert!(took < 100, "{took}");
        assert!(decode_within_budgets(&few, usize::MAX, 3 * 1024).is_err(), "four KiB of copies do not fit three");
        assert!(decode_within_budgets(&few, usize::MAX, 8 * 1024).is_ok(), "four KiB of copies fit eight");
        // 4096 references to the same kilobyte: copying it per reference would take 4 MiB
        let many = with_refs(4096);
        assert!(
            matches!(decode(&many), Err(AxError::Archive(_))),
            "4 MiB of copies from {} bytes must be refused",
            many.len()
        );
    }

    /// A fan-out under a depth-truncated array: every placeholder the depth limit produces costs a value too, so a
    /// small value budget stops the shared array instead of being bypassed by it.
    #[test]
    fn depth_truncated_array_elements_are_charged_to_the_value_budget() {
        const REFS: usize = 64;
        const WIDE: usize = 64;
        // two raw arrays deep, then uid-to-array hops: the fan-out array lands at depth MAX_DEPTH - 2, so each of its
        // references resolves the shared array at MAX_DEPTH and each child of that at MAX_DEPTH + 1
        let mut objects: Vec<Value> = vec![Value::Array(vec![Value::Array(vec![Value::Uid(plist::Uid::new(2))])])];
        for uid in 2..99u64 {
            objects.push(Value::Array(vec![Value::Uid(plist::Uid::new(uid + 1))]));
        }
        objects.push(Value::Array(vec![Value::Uid(plist::Uid::new(100)); REFS]));
        objects.push(Value::Array(vec![Value::Uid(plist::Uid::new(101)); WIDE]));
        objects.push(Value::Integer(1u64.into()));
        let bytes = archive(objects);

        // with room for every value, the shared array is decoded REFS times and its children are placeholders
        let (obj, took) = decode_within(&bytes, usize::MAX).unwrap();
        // the root is the outer of the two raw arrays: 99 links of one element down to the fan-out array (uid 99)
        let mut node = &obj;
        for step in 0..99 {
            let Obj::Array(chain) = node else { panic!("not a link of the chain at step {step}") };
            assert_eq!(chain.len(), 1, "step {step}");
            node = &chain[0];
        }
        let Obj::Array(fanout) = node else { panic!("not the fan-out array") };
        assert_eq!(fanout.len(), REFS);
        let Obj::Array(shared) = &fanout[0] else { panic!("not the shared array") };
        assert_eq!(shared.len(), WIDE);
        assert!(shared.iter().all(|o| matches!(o, Obj::Null)), "children past MAX_DEPTH read as null");
        assert!(took > REFS * WIDE, "{} values", took);

        // the chain alone is ~200 values; the placeholders of the 64 references overflow a budget of 1000
        assert!(decode_within(&bytes, 1000).is_err());
    }

    #[test]
    fn a_point_parameter_is_an_nsvalue() {
        let b = encode_request(6, 0, None, &[("point", Param::Point(44.0, 48.5)), ("displayId", Param::Int(2))], 2);
        let r = decode(&b).unwrap();
        assert_eq!(r.field("requestType"), Some(&Obj::Int(6)));
        assert_eq!(r.field("actionType"), Some(&Obj::Int(0)));
        assert_eq!(r.field("translation"), Some(&Obj::Null));
        let p = r.field("parameters").unwrap();
        assert_eq!(p.field("point"), Some(&Obj::Point(44.0, 48.5)));
        assert_eq!(p.field("displayId"), Some(&Obj::Int(2)));
    }

    #[test]
    fn action_request_encodes_action_type_and_translation_object() {
        let o = ObjectRef { pid: 512, id: 987654321, is_app: false };
        let b = encode_request_with_action(7, 0, 5, Some(o), &[], 2);
        let r = decode(&b).unwrap();
        assert_eq!(r.field("requestType"), Some(&Obj::Int(7)));
        assert_eq!(r.field("attributeType"), Some(&Obj::Int(0)));
        assert_eq!(r.field("actionType"), Some(&Obj::Int(5)));
        assert_eq!(r.field("clientType"), Some(&Obj::Int(2)));
        let tr = r.field("translation").unwrap();
        assert_eq!(tr.field("pid"), Some(&Obj::Int(512)));
        assert_eq!(tr.field("objectID"), Some(&Obj::Int(987654321)));
        assert_eq!(tr.field("isApplicationElement"), Some(&Obj::Bool(false)));
        assert_eq!(tr.field("didPopuldateAppInfo"), Some(&Obj::Bool(false)));
    }

    #[test]
    fn scalars_round_trip() {
        assert_eq!(decode(&encode_scalar(Value::Boolean(true))).unwrap(), Obj::Bool(true));
        assert_eq!(decode(&encode_scalar(Value::Integer(7u64.into()))).unwrap(), Obj::Int(7));
        assert_eq!(decode(&encode_data(b"abc")).unwrap(), Obj::Data(b"abc".to_vec()));
    }

    #[test]
    fn dictionaries_keep_their_keys() {
        let d = decode(&encode_int_dict(&[("com.apple.private.DTXConnection", 1)])).unwrap();
        assert_eq!(d.field("com.apple.private.DTXConnection"), Some(&Obj::Int(1)));
    }

    #[test]
    fn a_request_decodes_as_the_object_it_describes() {
        let o = ObjectRef { pid: 39, id: u64::MAX - 5, is_app: true };
        let b = encode_request(5, 0, Some(o), &[("attributes", Param::Ints(vec![8, 21])), ("pid", Param::Int(39))], 2);
        let r = decode(&b).unwrap();
        assert_eq!(r.class(), Some("AXPTranslatorRequest"));
        assert_eq!(r.field("requestType"), Some(&Obj::Int(5)));
        let t = r.field("translation").unwrap();
        assert_eq!(t.class(), Some("AXPTranslationObject"));
        assert_eq!(t.field("objectID"), Some(&Obj::Int(i128::from(u64::MAX - 5))));
        assert_eq!(t.field("bridgeDelegateToken"), Some(&Obj::Null));
        let p = r.field("parameters").unwrap();
        assert_eq!(p.field("attributes"), Some(&Obj::Array(vec![Obj::Int(8), Obj::Int(21)])));
        assert_eq!(p.field("pid"), Some(&Obj::Int(39)));
        // no object, no parameters
        let r = decode(&encode_request(4, 0, None, &[], 2)).unwrap();
        assert_eq!(r.field("translation"), Some(&Obj::Null));
        assert_eq!(r.field("parameters"), Some(&Obj::Null));
    }

    #[test]
    fn ns_values_become_rects_and_points() {
        assert_eq!(numbers("{{20, 116.66666666666667}, {64.5, 40}}"), vec![20.0, 116.666_666_666_666_67, 64.5, 40.0]);
        assert_eq!(numbers("{215, -3e2}"), vec![215.0, -300.0]);
    }

    #[test]
    fn bplist_top_level_probe_reads_response_header_and_falls_back_on_unexpected_inputs() {
        // 1. Direct NSData + NSMutableData dict wrappers both borrow the exact inner slice.
        let inner_attr = encode_attr_response(ObjectRef { pid: 10, id: 1, is_app: true }, 0, Some("hi"), &[]);
        let wrapped_direct = encode_data(&inner_attr);
        assert_eq!(probe_root_data(&wrapped_direct), Some(inner_attr.as_slice()));
        assert_eq!(probe_response_header(&inner_attr), Some((crate::session::request::ATTRIBUTES, 0)));

        let mut nsdata_dict = Dictionary::new();
        nsdata_dict.insert("$class".into(), Value::Uid(Uid::new(2)));
        nsdata_dict.insert("NS.data".into(), Value::Uid(Uid::new(3)));
        let wrapped_mutable =
            archive(vec![Value::Dictionary(nsdata_dict), class("NSMutableData"), Value::Data(inner_attr.clone())]);
        assert_eq!(probe_root_data(&wrapped_mutable), Some(inner_attr.as_slice()));

        // 2. TREE_DUMP (11) with a 2^60 DAG-explosion bomb in `resultData`: full `decode` rejects it,
        //    while `probe_response_header` reads only top-level fields and identifies `(11, 0)` immediately.
        const LEVELS: u64 = 60;
        let resp_class_uid = 2 + LEVELS + 2;
        let arr_class_uid = 2 + LEVELS + 1;
        let mut resp = Dictionary::new();
        resp.insert("$class".into(), Value::Uid(Uid::new(resp_class_uid)));
        resp.insert("associatedRequestType".into(), Value::Integer(crate::session::request::TREE_DUMP.into()));
        // Omit `notification` to verify absent field defaults to 0 (matching Response::from_obj).
        resp.insert("resultData".into(), Value::Uid(Uid::new(2)));
        let mut objects = vec![Value::Dictionary(resp)];
        for i in 0..LEVELS {
            let next = 2 + i + 1;
            objects.push(ns_array(&[next, next], arr_class_uid));
        }
        objects.push(Value::String("leaf".into()));
        objects.push(class("NSArray"));
        objects.push(class("AXPTranslatorResponse"));
        let bomb_tree_dump = archive(objects);
        assert!(matches!(decode(&bomb_tree_dump), Err(AxError::Archive(_))));
        assert_eq!(probe_response_header(&bomb_tree_dump), Some((crate::session::request::TREE_DUMP, 0)));

        // 3. Notification with UID-indirect integer and `$null` `associatedRequestType`, plus negative 8-byte int.
        let mut notif_resp = Dictionary::new();
        notif_resp.insert("$class".into(), Value::Uid(Uid::new(2)));
        notif_resp.insert("associatedRequestType".into(), Value::Uid(Uid::new(0))); // $null -> 0
        notif_resp.insert("notification".into(), Value::Uid(Uid::new(3)));
        let notif_bytes =
            archive(vec![Value::Dictionary(notif_resp), class("AXPTranslatorResponse"), Value::Integer(42i64.into())]);
        assert_eq!(probe_response_header(&notif_bytes), Some((0, 42)));

        // Large payload (> 64 KiB, > 256 objects) exercises 4-byte offset_size, 2-byte ref_size, 4-byte data length,
        // and 8-byte signed negative integer encoding as seen on real multi-MB iOS treeDumps.
        let mut big_objects: Vec<Value> = Vec::with_capacity(310);
        let big_resp_class_uid = 305u64;
        let mut big_resp = Dictionary::new();
        big_resp.insert("$class".into(), Value::Uid(Uid::new(big_resp_class_uid)));
        big_resp.insert("associatedRequestType".into(), Value::Integer(crate::session::request::TREE_DUMP.into()));
        big_resp.insert("notification".into(), Value::Integer((-1i64).into()));
        big_resp.insert("resultData".into(), Value::Uid(Uid::new(2)));
        big_objects.push(Value::Dictionary(big_resp));
        big_objects.push(Value::Data(vec![0x5Au8; 70_000]));
        for i in 0..302u32 {
            big_objects.push(Value::String(format!("filler-element-{i}")));
        }
        big_objects.push(class("AXPTranslatorResponse"));
        let big_inner = archive(big_objects);
        let big_bp = Bplist::parse(&big_inner).unwrap();
        assert!(big_bp.offset_size >= 4, "expected 4-byte offsets for >64KiB bplist, got {}", big_bp.offset_size);
        assert!(big_bp.ref_size >= 2, "expected 2-byte refs for >256 objects, got {}", big_bp.ref_size);
        let big_outer = encode_data(&big_inner);
        assert_eq!(probe_root_data(&big_outer), Some(big_inner.as_slice()));
        assert_eq!(probe_response_header(&big_inner), Some((crate::session::request::TREE_DUMP, -1)));

        // 4. Fallback cases: XML plist, UTF-16 dict key, Real-encoded field, wrong class, cyclic UID, and
        //    malformed/truncated bytes must all return `None` without panicking so callers fall back to full `decode`.
        let xml_outer = {
            let mut top = Dictionary::new();
            top.insert("root".into(), Value::Data(inner_attr.clone()));
            let mut d = Dictionary::new();
            d.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
            d.insert("$objects".into(), Value::Array(vec![Value::String("$null".into())]));
            d.insert("$top".into(), Value::Dictionary(top));
            let mut out = Vec::new();
            Value::Dictionary(d).to_writer_xml(&mut out).unwrap();
            out
        };
        assert_eq!(probe_root_data(&xml_outer), None, "XML plist must trigger fallback");
        assert_eq!(decode(&xml_outer).unwrap(), Obj::Data(inner_attr));

        let mut utf16_key_resp = Dictionary::new();
        utf16_key_resp.insert("$class".into(), Value::Uid(Uid::new(2)));
        utf16_key_resp.insert("associatedRequestType".into(), Value::Integer(5i64.into()));
        utf16_key_resp.insert("notification".into(), Value::Integer(0i64.into()));
        utf16_key_resp.insert("备注".into(), Value::String("ok".into()));
        let utf16_bytes = archive(vec![Value::Dictionary(utf16_key_resp), class("AXPTranslatorResponse")]);
        assert_eq!(probe_response_header(&utf16_bytes), None, "UTF-16 dict key must fall back to full decode");
        assert_eq!(decode(&utf16_bytes).unwrap().field("associatedRequestType").and_then(Obj::as_int), Some(5));

        let mut real_resp = Dictionary::new();
        real_resp.insert("$class".into(), Value::Uid(Uid::new(2)));
        real_resp.insert("associatedRequestType".into(), Value::Real(4.0));
        real_resp.insert("notification".into(), Value::Integer(0i64.into()));
        let real_bytes = archive(vec![Value::Dictionary(real_resp), class("AXPTranslatorResponse")]);
        assert_eq!(probe_response_header(&real_bytes), None, "Real field must fall back to full decode");
        assert_eq!(decode(&real_bytes).unwrap().field("associatedRequestType").and_then(Obj::as_int), Some(4));

        for flag in [true, false] {
            let mut bool_notif = Dictionary::new();
            bool_notif.insert("$class".into(), Value::Uid(Uid::new(2)));
            bool_notif.insert("associatedRequestType".into(), Value::Integer(0i64.into()));
            bool_notif.insert("notification".into(), Value::Boolean(flag));
            let bool_bytes = archive(vec![Value::Dictionary(bool_notif), class("AXPTranslatorResponse")]);
            assert_eq!(
                probe_response_header(&bool_bytes),
                None,
                "Boolean notification ({flag}) must fall back to full decode"
            );
        }

        let mut wrong_cls = Dictionary::new();
        wrong_cls.insert("$class".into(), Value::Uid(Uid::new(2)));
        wrong_cls.insert("associatedRequestType".into(), Value::Integer(11i64.into()));
        let wrong_cls_bytes = archive(vec![Value::Dictionary(wrong_cls), class("SomeOtherClass")]);
        assert_eq!(probe_response_header(&wrong_cls_bytes), None);

        let cyclic_uid = archive(vec![Value::Uid(Uid::new(1))]);
        assert_eq!(probe_root_data(&cyclic_uid), None);
        assert_eq!(probe_response_header(&cyclic_uid), None);

        for bad in
            [&b""[..], &b"bplist00"[..], &[0u8; 64][..], &b"bplist00xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"[..]]
        {
            assert_eq!(probe_root_data(bad), None);
            assert_eq!(probe_response_header(bad), None);
        }
    }

    /// P-4a: fixed-width pre-encoded `bplist00` attribute request templates match `encode_request_dynamic`
    /// (both decoded `Obj` and raw `plist::Value`, plus byte-for-byte equality when `plist` does not compact/dedup)
    /// across all signed/unsigned `pid`/`id` boundaries and `is_app = true/false`.
    #[test]
    fn encode_request_template_matches_dynamic_encoder_across_boundary_refs() {
        let pids: &[i64] = &[0, 1, -1, 39, i32::MAX as i64, i32::MIN as i64, i64::MAX, i64::MIN, PID_SENTINEL];
        let ids: &[u64] = &[
            0,
            1,
            2,
            5,
            u32::MAX as u64,
            (i64::MAX as u64) - 1,
            i64::MAX as u64,
            (i64::MAX as u64) + 1,
            u64::MAX - 5,
            u64::MAX,
            ID64_SENTINEL,
            ID128_SENTINEL,
        ];
        let walk_attrs: &[i64] = &[1, 8, 21, 25, 26, 27, 28, 30, 32, 33, 42, 47, 53, 55];

        for attrs in [&[][..], &[8, 21][..], walk_attrs] {
            let params = [("attributes", Param::Ints(attrs.to_vec()))];
            for &pid in pids {
                for &id in ids {
                    for is_app in [false, true] {
                        let o = ObjectRef { pid, id, is_app };
                        let templated = try_encode_attr_request_template(5, 0, o, attrs, 2)
                            .expect("non-sentinel attrs must use template fast path");
                        let via_pub = encode_request(5, 0, Some(o), &params, 2);
                        assert_eq!(via_pub, templated);

                        let dynamic = encode_request_dynamic(5, 0, 0, Some(o), &params, 2);
                        let got_obj = decode(&templated).expect("templated bplist must decode");
                        let want_obj = decode(&dynamic).expect("dynamic bplist must decode");
                        assert_eq!(got_obj, want_obj, "Obj mismatch for {o:?} attrs={attrs:?}");

                        // Verify exact decoded `plist::Value` tree too (including `didPopuldateAppInfo = false`).
                        let got_plist: Value = plist::from_bytes(&templated).expect("valid bplist00");
                        let want_plist: Value = plist::from_bytes(&dynamic).expect("valid bplist00");
                        assert_eq!(got_plist, want_plist, "plist mismatch for {o:?} attrs={attrs:?}");

                        let t = got_obj.field("translation").unwrap();
                        assert_eq!(t.field("pid"), Some(&Obj::Int(i128::from(pid))));
                        assert_eq!(t.field("objectID"), Some(&Obj::Int(i128::from(id))));
                        assert_eq!(t.field("isApplicationElement"), Some(&Obj::Bool(is_app)));
                        assert_eq!(t.field("didPopuldateAppInfo"), Some(&Obj::Bool(false)));

                        // When both integers serialize at full 64/128-bit width without deduplication and `is_app`
                        // is `true`, the template bytes must be 100% byte-for-byte identical to `encode_request_dynamic`.
                        let full_width_pid = pid < 0 || pid > i64::from(u32::MAX);
                        let full_width_id = id > u64::from(u32::MAX);
                        let distinct = i128::from(pid) != i128::from(id);
                        if full_width_pid && full_width_id && distinct && is_app {
                            assert_eq!(templated, dynamic, "byte-for-byte mismatch for {o:?} attrs={attrs:?}");
                        }
                    }
                }
            }
        }

        // Sentinel collision in `attrs` must gracefully decline template caching and fall back to dynamic encoder.
        let colliding = [PID_SENTINEL, ID64_SENTINEL as i64];
        let o = ObjectRef { pid: 42, id: 99, is_app: false };
        assert!(try_encode_attr_request_template(5, 0, o, &colliding, 2).is_none());
        let params = [("attributes", Param::Ints(colliding.to_vec()))];
        assert_eq!(encode_request(5, 0, Some(o), &params, 2), encode_request_dynamic(5, 0, 0, Some(o), &params, 2));

        // Exceeding `MAX_TEMPLATE_CACHE` distinct attr lists evicts cleanly without growing unboundedly.
        for extra in 0..(MAX_TEMPLATE_CACHE + 6) {
            let list = [extra as i64 + 100];
            let got = encode_request(5, 0, Some(o), &[("attributes", Param::Ints(list.to_vec()))], 2);
            let want = encode_request_dynamic(5, 0, 0, Some(o), &[("attributes", Param::Ints(list.to_vec()))], 2);
            assert_eq!(decode(&got).unwrap(), decode(&want).unwrap());
        }
        ATTR_TEMPLATES.with(|c| assert!(c.borrow().len() <= MAX_TEMPLATE_CACHE));
    }

    #[test]
    fn combined_outer_attr_request_template_matches_legacy_encoder_byte_for_byte() {
        let pids: &[i64] = &[0, 1, -1, 39, i32::MAX as i64, i32::MIN as i64, i64::MAX, i64::MIN, PID_SENTINEL];
        let ids: &[u64] = &[
            0,
            1,
            2,
            5,
            u32::MAX as u64,
            (i64::MAX as u64) - 1,
            i64::MAX as u64,
            (i64::MAX as u64) + 1,
            u64::MAX - 5,
            u64::MAX,
            ID64_SENTINEL,
            ID128_SENTINEL,
        ];
        let attr_sets: &[&[i64]] = &[
            &crate::tree::attr::WALK,
            &crate::tree::attr::OVERLAY,
            &crate::tree::attr::TYPING_FIELD,
            &crate::tree::attr::KEYBOARD_KEY,
            &[],
            &[8, 21],
        ];

        for &attrs in attr_sets {
            let params = [("attributes", Param::Ints(attrs.to_vec()))];
            for &pid in pids {
                for &id in ids {
                    for is_app in [false, true] {
                        let o = ObjectRef { pid, id, is_app };
                        // Emit into a non-empty buffer to exercise `base = out.len()` patching offset math.
                        let prefix = b"PREFIX:";
                        let mut buf = prefix.to_vec();
                        let mut reported_len = None;
                        let used = emit_attr_request_data(5, 0, o, attrs, 2, |len, write| {
                            reported_len = Some(len);
                            write(&mut buf);
                        });
                        assert!(used, "non-sentinel attrs={attrs:?} must use combined outer template");
                        let emitted = &buf[prefix.len()..];
                        assert_eq!(reported_len, Some(emitted.len()));

                        let expected_legacy = encode_data(&encode_request(5, 0, Some(o), &params, 2));
                        assert_eq!(
                            emitted,
                            expected_legacy.as_slice(),
                            "combined outer template must match encode_data(&encode_request(...)) byte-for-byte for {o:?} attrs={attrs:?}"
                        );

                        let expected_dynamic = encode_data(&encode_request_dynamic(5, 0, 0, Some(o), &params, 2));
                        let Obj::Data(got_inner) = decode(emitted).expect("outer template must decode") else {
                            panic!("outer template must decode to Obj::Data");
                        };
                        let Obj::Data(want_inner) = decode(&expected_dynamic).expect("dynamic outer must decode")
                        else {
                            panic!("dynamic outer must decode to Obj::Data");
                        };
                        assert_eq!(decode(&got_inner).unwrap(), decode(&want_inner).unwrap());
                        let got_plist: Value = plist::from_bytes(&got_inner).unwrap();
                        let want_plist: Value = plist::from_bytes(&want_inner).unwrap();
                        assert_eq!(got_plist, want_plist);

                        // When both integers serialize at full width without dedup and `is_app` is `true`, the
                        // combined outer template matches `encode_data(&encode_request_dynamic(...))` byte-for-byte.
                        let full_width_pid = pid < 0 || pid > i64::from(u32::MAX);
                        let full_width_id = id > u64::from(u32::MAX);
                        let distinct = i128::from(pid) != i128::from(id);
                        if full_width_pid && full_width_id && distinct && is_app {
                            assert_eq!(
                                emitted,
                                expected_dynamic.as_slice(),
                                "outer byte-for-byte mismatch vs dynamic encoder for {o:?} attrs={attrs:?}"
                            );
                        }
                    }
                }
            }
        }

        // Sentinel collisions in attrs or scalar parameters decline caching without invoking `emit`.
        let o = ObjectRef { pid: 42, id: 99, is_app: false };
        for (req_type, attribute, attrs, client_type) in [
            (5, 0, &[PID_SENTINEL][..], 2),
            (5, 0, &[ID64_SENTINEL as i64][..], 2),
            (PID_SENTINEL, 0, &[8][..], 2),
            (5, ID64_SENTINEL as i64, &[8][..], 2),
            (5, 0, &[8][..], PID_SENTINEL),
        ] {
            let mut called = false;
            assert!(!emit_attr_request_data(req_type, attribute, o, attrs, client_type, |_, _| called = true));
            assert!(!called, "emit callback must not run when template caching declines");
        }
    }

    #[test]
    fn decode_root_string_borrows_bplist_and_falls_back_equivalently() {
        let is_borrowed_within = |cow: &Cow<'_, str>, buf: &[u8]| match cow {
            Cow::Borrowed(s) => {
                let ptr = s.as_ptr() as usize;
                let start = buf.as_ptr() as usize;
                ptr >= start && ptr + s.len() <= start + buf.len()
            }
            Cow::Owned(_) => false,
        };

        // 1. Direct ASCII root strings borrow directly from the bplist00 input slice.
        for sel in ["processDataFromRemoteDevice:", "hostAPIVersion", "deviceAPIVersion", ""] {
            let raw = encode_scalar(Value::String(sel.into()));
            let got = decode_root_string(&raw).expect("ASCII root string must decode");
            assert_eq!(got.as_ref(), sel);
            assert!(is_borrowed_within(&got, &raw), "expected zero-copy borrow for {sel:?}");
            assert_eq!(decode_root_string_fallback(&raw).as_deref(), Some(sel));
        }

        // 2. NS.string dictionary (both direct ASCII string and UID-indirect ASCII string) borrows directly.
        let mut ns_direct = Dictionary::new();
        ns_direct.insert("$class".into(), Value::Uid(Uid::new(2)));
        ns_direct.insert("NS.string".into(), Value::String("directSelector:".into()));
        let ns_direct_bytes = archive(vec![Value::Dictionary(ns_direct), class("NSMutableString")]);
        let got = decode_root_string(&ns_direct_bytes).unwrap();
        assert_eq!(got.as_ref(), "directSelector:");
        assert!(is_borrowed_within(&got, &ns_direct_bytes));
        assert_eq!(decode_root_string_fallback(&ns_direct_bytes).as_deref(), Some("directSelector:"));

        let mut ns_uid = Dictionary::new();
        ns_uid.insert("$class".into(), Value::Uid(Uid::new(2)));
        ns_uid.insert("NS.string".into(), Value::Uid(Uid::new(3)));
        let ns_uid_bytes =
            archive(vec![Value::Dictionary(ns_uid), class("NSMutableString"), Value::String("uidSelector:".into())]);
        let got = decode_root_string(&ns_uid_bytes).unwrap();
        assert_eq!(got.as_ref(), "uidSelector:");
        assert!(is_borrowed_within(&got, &ns_uid_bytes));
        assert_eq!(decode_root_string_fallback(&ns_uid_bytes).as_deref(), Some("uidSelector:"));

        // 3. `$top` without `"root"` key (single custom key) still takes the borrowed fast path.
        let mut custom_top = Dictionary::new();
        custom_top.insert("sel".into(), Value::Uid(Uid::new(1)));
        let mut custom_arch = Dictionary::new();
        custom_arch.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
        custom_arch.insert("$version".into(), Value::Integer(100_000u64.into()));
        custom_arch.insert("$top".into(), Value::Dictionary(custom_top));
        custom_arch.insert(
            "$objects".into(),
            Value::Array(vec![Value::String("$null".into()), Value::String("onlyKey:".into())]),
        );
        let mut custom_bytes = Vec::new();
        Value::Dictionary(custom_arch).to_writer_binary(&mut custom_bytes).unwrap();
        let got = decode_root_string(&custom_bytes).unwrap();
        assert_eq!(got.as_ref(), "onlyKey:");
        assert!(is_borrowed_within(&got, &custom_bytes));
        assert_eq!(decode_root_string_fallback(&custom_bytes).as_deref(), Some("onlyKey:"));

        // 4. UTF-16 bplist00 and XML plist fall back cleanly and return Cow::Owned matching fallback.
        let utf16 = encode_scalar(Value::String("中文选择器".into()));
        assert_eq!(probe_root_string(&utf16), None);
        let got_utf16 = decode_root_string(&utf16).unwrap();
        assert!(matches!(got_utf16, Cow::Owned(ref s) if s == "中文选择器"));
        assert_eq!(got_utf16.as_ref(), decode_root_string_fallback(&utf16).unwrap());

        let mut xml_top = Dictionary::new();
        xml_top.insert("root".into(), Value::String("xmlSel:".into()));
        let mut xml_arch = Dictionary::new();
        xml_arch.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
        xml_arch.insert("$version".into(), Value::Integer(100_000u64.into()));
        xml_arch.insert("$top".into(), Value::Dictionary(xml_top));
        xml_arch.insert("$objects".into(), Value::Array(vec![Value::String("$null".into())]));
        let mut xml_bytes = Vec::new();
        Value::Dictionary(xml_arch).to_writer_xml(&mut xml_bytes).unwrap();
        assert_eq!(probe_root_string(&xml_bytes), None);
        let got_xml = decode_root_string(&xml_bytes).unwrap();
        assert!(matches!(got_xml, Cow::Owned(ref s) if s == "xmlSel:"));
        assert_eq!(got_xml.as_ref(), decode_root_string_fallback(&xml_bytes).unwrap());

        // 5. `$null`, non-string root, non-array `$objects`, cyclic UID, non-ASCII bytes patched into 0x50 marker,
        //    and malformed inputs all return `None` consistently with `decode_root_string_fallback`.
        let null_root = archive(vec![Value::String("$null".into())]);
        let int_root = encode_scalar(Value::Integer(42u64.into()));
        let cyclic_uid = archive(vec![Value::Uid(Uid::new(1))]);

        let mut bad_objects_top = Dictionary::new();
        bad_objects_top.insert("root".into(), Value::String("inline".into()));
        let mut bad_objects_arch = Dictionary::new();
        bad_objects_arch.insert("$top".into(), Value::Dictionary(bad_objects_top));
        bad_objects_arch.insert("$objects".into(), Value::Integer(1u64.into()));
        let mut bad_objects_bytes = Vec::new();
        Value::Dictionary(bad_objects_arch).to_writer_binary(&mut bad_objects_bytes).unwrap();

        let mut non_ascii_50 = encode_scalar(Value::String("abcd".into()));
        let pos = non_ascii_50.windows(4).position(|w| w == b"abcd").unwrap();
        non_ascii_50[pos..pos + 2].copy_from_slice(&[0xC3, 0xA9]); // valid UTF-8 "é", invalid 7-bit ASCII for 0x50

        for case in [
            null_root.as_slice(),
            int_root.as_slice(),
            cyclic_uid.as_slice(),
            bad_objects_bytes.as_slice(),
            non_ascii_50.as_slice(),
            b"",
            b"bplist00",
            &[0u8; 64],
        ] {
            assert_eq!(probe_root_string(case), None);
            assert_eq!(decode_root_string(case).as_deref(), decode_root_string_fallback(case).as_deref());
        }
    }
}
