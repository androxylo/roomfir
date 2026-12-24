// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Pure-Rust reader for the Java Object Serialization Stream Protocol (`0xACED 0x0005`).
//!
//! Used by [`crate::io`] to parse native REW `.mdat` measurement archives without requiring
//! Java or manual REW exports. Uses an explicit monotonic handle table (`JavaValue::Ref(usize)`)
//! with a `handle_base` offset so top-level `TC_RESET` never invalidates earlier references,
//! nested `TC_RESET` is rejected per spec, large arrays are bounded against remaining input bytes,
//! and cyclic object graphs cannot cause infinite recursion.

use std::collections::BTreeMap;
use std::sync::Arc;

const STREAM_MAGIC: u16 = 0xACED;
const STREAM_VERSION: u16 = 0x0005;
const BASE_WIRE_HANDLE: u32 = 0x007E_0000;

const TC_NULL: u8 = 0x70;
const TC_REFERENCE: u8 = 0x71;
const TC_CLASSDESC: u8 = 0x72;
const TC_OBJECT: u8 = 0x73;
const TC_STRING: u8 = 0x74;
const TC_ARRAY: u8 = 0x75;
const TC_CLASS: u8 = 0x76;
const TC_BLOCKDATA: u8 = 0x77;
const TC_ENDBLOCKDATA: u8 = 0x78;
const TC_RESET: u8 = 0x79;
const TC_BLOCKDATALONG: u8 = 0x7A;
const TC_LONGSTRING: u8 = 0x7C;
const TC_PROXYCLASSDESC: u8 = 0x7D;
const TC_ENUM: u8 = 0x7E;

const SC_WRITE_METHOD: u8 = 0x01;
const SC_SERIALIZABLE: u8 = 0x02;
const SC_EXTERNALIZABLE: u8 = 0x04;
const SC_BLOCK_DATA: u8 = 0x08;

/// Safety ceiling on primitive/object array elements (`16,777,216` elements).
pub const MAX_ARRAY_LEN: usize = 1 << 24;
/// Safety ceiling on wire handle table size.
pub const MAX_HANDLES: usize = 500_000;
/// Safety ceiling on object nesting depth.
pub const MAX_DEPTH: usize = 64;

/// Field descriptor inside a serialized Java class definition.
#[derive(Debug, Clone)]
pub struct JavaFieldDesc {
    pub type_code: u8,
    pub name: Arc<str>,
    pub class_name: Option<String>,
}

/// Serialized Java class descriptor (`TC_CLASSDESC`).
#[derive(Debug, Clone)]
pub struct JavaClassDesc {
    pub name: Arc<str>,
    pub serial_version_uid: i64,
    pub flags: u8,
    pub fields: Vec<JavaFieldDesc>,
    pub super_class: Option<usize>,
}

/// Typed Java array payload (`TC_ARRAY`).
#[derive(Debug, Clone, PartialEq)]
pub enum JavaArray {
    Bool(Vec<bool>),
    Byte(Vec<i8>),
    Char(Vec<u16>),
    Short(Vec<i16>),
    Int(Vec<i32>),
    Long(Vec<i64>),
    Float(Vec<f32>),
    Double(Vec<f64>),
    Object {
        class_name: String,
        elements: Vec<JavaValue>,
    },
}

/// Serialized Java object instance (`TC_OBJECT`).
#[derive(Debug, Clone, PartialEq)]
pub struct JavaObject {
    pub class_name: String,
    pub fields: BTreeMap<Arc<str>, JavaValue>,
    pub extra: Vec<JavaValue>,
}

/// A value in a parsed Java Object Serialization stream.
#[derive(Debug, Clone, PartialEq)]
pub enum JavaValue {
    Null,
    Bool(bool),
    Byte(i8),
    Char(u16),
    Short(i16),
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    String(String),
    BlockData(Vec<u8>),
    Enum {
        class_name: String,
        constant: String,
    },
    Class(String),
    Array(JavaArray),
    Object(JavaObject),
    /// Monotonic index into [`JavaStream::handles`].
    Ref(usize),
}

/// Stored entry inside [`JavaStream`]'s monotonic handle table.
#[derive(Debug, Clone)]
pub enum JavaHandle {
    Placeholder,
    ClassDesc(Arc<JavaClassDesc>),
    Value(JavaValue),
}

/// Decoded Java Object Serialization stream with top-level items and monotonic handle table.
#[derive(Debug, Clone)]
pub struct JavaStream {
    pub items: Vec<JavaValue>,
    handles: Vec<JavaHandle>,
}

impl JavaStream {
    /// Parse a complete Java Object Serialization byte stream (`0xACED 0x0005`).
    pub fn parse(data: &[u8]) -> Result<Self, String> {
        let mut reader = StreamReader::new(data);
        reader.read_stream()
    }

    /// Resolve a [`JavaValue`], following [`JavaValue::Ref`] indirections safely.
    pub fn resolve<'a>(&'a self, mut val: &'a JavaValue) -> Option<&'a JavaValue> {
        let mut hops = 0usize;
        while let JavaValue::Ref(idx) = *val {
            if hops >= MAX_DEPTH {
                return None;
            }
            hops += 1;
            match self.handles.get(idx)? {
                JavaHandle::Value(inner) => val = inner,
                _ => return None,
            }
        }
        Some(val)
    }

    /// Total number of handles allocated across the stream.
    pub fn handle_count(&self) -> usize {
        self.handles.len()
    }

    /// Extract a `&str` from a string value (or handle ref to one).
    pub fn as_str<'a>(&'a self, val: &'a JavaValue) -> Option<&'a str> {
        match self.resolve(val)? {
            JavaValue::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// Extract a `&JavaObject` from an object value (or handle ref to one).
    pub fn as_object<'a>(&'a self, val: &'a JavaValue) -> Option<&'a JavaObject> {
        match self.resolve(val)? {
            JavaValue::Object(obj) => Some(obj),
            _ => None,
        }
    }

    /// Extract a `&JavaArray` from an array value (or handle ref to one).
    pub fn as_array<'a>(&'a self, val: &'a JavaValue) -> Option<&'a JavaArray> {
        match self.resolve(val)? {
            JavaValue::Array(arr) => Some(arr),
            _ => None,
        }
    }

    /// Extract a `f32` slice from a `float[]` value (or handle ref to one).
    pub fn as_f32_slice<'a>(&'a self, val: &'a JavaValue) -> Option<&'a [f32]> {
        match self.as_array(val)? {
            JavaArray::Float(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    /// Extract a `f64` slice from a `double[]` value (or handle ref to one).
    pub fn as_f64_slice<'a>(&'a self, val: &'a JavaValue) -> Option<&'a [f64]> {
        match self.as_array(val)? {
            JavaArray::Double(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    /// Extract a numeric `f64` from primitive numbers or boxed `java.lang.{Double,Float,Integer,Long}`.
    /// Bounded to `MAX_DEPTH` unboxing hops so cyclic crafted object graphs return `None` cleanly (H1).
    pub fn as_f64(&self, val: &JavaValue) -> Option<f64> {
        self.as_f64_depth(val, 0)
    }

    fn as_f64_depth(&self, val: &JavaValue, depth: usize) -> Option<f64> {
        if depth >= MAX_DEPTH {
            return None;
        }
        match self.resolve(val)? {
            JavaValue::Double(v) => Some(*v),
            JavaValue::Float(v) => Some(f64::from(*v)),
            JavaValue::Int(v) => Some(f64::from(*v)),
            JavaValue::Long(v) => Some(*v as f64),
            JavaValue::Short(v) => Some(f64::from(*v)),
            JavaValue::Byte(v) => Some(f64::from(*v)),
            JavaValue::Object(obj)
                if matches!(
                    obj.class_name.as_str(),
                    "java.lang.Double"
                        | "java.lang.Float"
                        | "java.lang.Integer"
                        | "java.lang.Long"
                        | "java.lang.Short"
                        | "java.lang.Byte"
                ) =>
            {
                obj.fields
                    .get("value")
                    .and_then(|v| self.as_f64_depth(v, depth + 1))
            }
            _ => None,
        }
    }

    /// Extract an `i64` from integer primitives or boxed `java.lang.{Integer,Long,Short,Byte}`.
    /// Bounded to `MAX_DEPTH` unboxing hops so cyclic crafted object graphs return `None` cleanly (H1).
    pub fn as_i64(&self, val: &JavaValue) -> Option<i64> {
        self.as_i64_depth(val, 0)
    }

    fn as_i64_depth(&self, val: &JavaValue, depth: usize) -> Option<i64> {
        if depth >= MAX_DEPTH {
            return None;
        }
        match self.resolve(val)? {
            JavaValue::Long(v) => Some(*v),
            JavaValue::Int(v) => Some(i64::from(*v)),
            JavaValue::Short(v) => Some(i64::from(*v)),
            JavaValue::Byte(v) => Some(i64::from(*v)),
            JavaValue::Object(obj)
                if matches!(
                    obj.class_name.as_str(),
                    "java.lang.Integer" | "java.lang.Long" | "java.lang.Short" | "java.lang.Byte"
                ) =>
            {
                obj.fields
                    .get("value")
                    .and_then(|v| self.as_i64_depth(v, depth + 1))
            }
            _ => None,
        }
    }

    /// Extract a `bool` from a primitive boolean or boxed `java.lang.Boolean`.
    /// Bounded to `MAX_DEPTH` unboxing hops so cyclic crafted object graphs return `None` cleanly (H1).
    pub fn as_bool(&self, val: &JavaValue) -> Option<bool> {
        self.as_bool_depth(val, 0)
    }

    fn as_bool_depth(&self, val: &JavaValue, depth: usize) -> Option<bool> {
        if depth >= MAX_DEPTH {
            return None;
        }
        match self.resolve(val)? {
            JavaValue::Bool(b) => Some(*b),
            JavaValue::Object(obj) if obj.class_name == "java.lang.Boolean" => obj
                .fields
                .get("value")
                .and_then(|v| self.as_bool_depth(v, depth + 1)),
            _ => None,
        }
    }

    /// Look up a named field on a [`JavaObject`] and resolve any handle indirection.
    pub fn field<'a>(&'a self, obj: &'a JavaObject, name: &str) -> Option<&'a JavaValue> {
        obj.fields.get(name).and_then(|v| self.resolve(v))
    }

    /// Collect all top-level [`JavaObject`]s matching a given Java class name.
    pub fn top_level_objects<'a>(&'a self, class_name: &'a str) -> Vec<&'a JavaObject> {
        self.items
            .iter()
            .filter_map(|v| self.as_object(v))
            .filter(|obj| obj.class_name == class_name)
            .collect()
    }
}

struct StreamReader<'a> {
    data: &'a [u8],
    pos: usize,
    handles: Vec<JavaHandle>,
    /// Start index in `handles` for the current `TC_RESET` epoch (fixes J2 without ever clearing).
    handle_base: usize,
    depth: usize,
    /// Cumulative memory amplification budget in bytes (IO3).
    mem_used_bytes: usize,
    mem_budget_bytes: usize,
}

impl<'a> StreamReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        let budget = data
            .len()
            .saturating_mul(16)
            .clamp(8 * 1024 * 1024, 512 * 1024 * 1024);
        Self {
            data,
            pos: 0,
            handles: Vec::new(),
            handle_base: 0,
            depth: 0,
            mem_used_bytes: 0,
            mem_budget_bytes: budget,
        }
    }

    fn charge_mem(&mut self, bytes: usize) -> Result<(), String> {
        self.mem_used_bytes = self.mem_used_bytes.saturating_add(bytes);
        if self.mem_used_bytes > self.mem_budget_bytes {
            return Err(format!(
                "Java stream memory amplification budget exceeded ({} > {} bytes)",
                self.mem_used_bytes, self.mem_budget_bytes
            ));
        }
        Ok(())
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], String> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| format!("stream offset overflow at byte {}", self.pos))?;
        if end > self.data.len() {
            return Err(format!(
                "unexpected EOF at byte {} (needed {len} bytes, {} remaining)",
                self.pos,
                self.remaining()
            ));
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, String> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_u16(&mut self) -> Result<u16, String> {
        let b = self.read_bytes(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn read_i16(&mut self) -> Result<i16, String> {
        let b = self.read_bytes(2)?;
        Ok(i16::from_be_bytes([b[0], b[1]]))
    }

    fn read_i32(&mut self) -> Result<i32, String> {
        let b = self.read_bytes(4)?;
        Ok(i32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u32(&mut self) -> Result<u32, String> {
        let b = self.read_bytes(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_i64(&mut self) -> Result<i64, String> {
        let b = self.read_bytes(8)?;
        Ok(i64::from_be_bytes(b.try_into().unwrap()))
    }

    fn read_f32(&mut self) -> Result<f32, String> {
        let b = self.read_bytes(4)?;
        Ok(f32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_f64(&mut self) -> Result<f64, String> {
        let b = self.read_bytes(8)?;
        Ok(f64::from_be_bytes(b.try_into().unwrap()))
    }

    fn read_utf(&mut self) -> Result<String, String> {
        let len = usize::from(self.read_u16()?);
        let bytes = self.read_bytes(len)?;
        Ok(decode_modified_utf8(bytes))
    }

    fn read_long_utf(&mut self) -> Result<String, String> {
        let len_i64 = self.read_i64()?;
        if len_i64 < 0 {
            return Err(format!("negative TC_LONGSTRING length {len_i64}"));
        }
        let len = usize::try_from(len_i64)
            .map_err(|_| format!("TC_LONGSTRING length {len_i64} overflows usize"))?;
        if len > MAX_ARRAY_LEN {
            return Err(format!("TC_LONGSTRING length {len} exceeds cap"));
        }
        let bytes = self.read_bytes(len)?;
        Ok(decode_modified_utf8(bytes))
    }

    fn reserve_handle(&mut self) -> Result<usize, String> {
        if self.handles.len() >= MAX_HANDLES {
            return Err(format!(
                "Java stream wire handle count exceeds safety cap ({MAX_HANDLES})"
            ));
        }
        self.charge_mem(64)?;
        let idx = self.handles.len();
        self.handles.push(JavaHandle::Placeholder);
        Ok(idx)
    }

    fn set_handle(&mut self, idx: usize, entry: JavaHandle) -> Result<(), String> {
        let slot = self
            .handles
            .get_mut(idx)
            .ok_or_else(|| format!("internal handle slot {idx} out of bounds"))?;
        *slot = entry;
        Ok(())
    }

    fn push_value_handle(&mut self, val: JavaValue) -> Result<JavaValue, String> {
        let idx = self.reserve_handle()?;
        self.set_handle(idx, JavaHandle::Value(val))?;
        Ok(JavaValue::Ref(idx))
    }

    fn decode_handle_index(&self, raw: u32) -> Result<usize, String> {
        let rel = raw
            .checked_sub(BASE_WIRE_HANDLE)
            .ok_or_else(|| format!("invalid Java wire handle 0x{raw:08x}"))?
            as usize;
        let abs = self
            .handle_base
            .checked_add(rel)
            .ok_or_else(|| format!("Java wire handle overflow for 0x{raw:08x}"))?;
        if abs >= self.handles.len() {
            return Err(format!(
                "out-of-bounds Java wire handle rel={rel} (epoch has {} handles)",
                self.handles.len().saturating_sub(self.handle_base)
            ));
        }
        Ok(abs)
    }

    fn enter_depth(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(format!(
                "Java stream nesting exceeds max depth ({MAX_DEPTH})"
            ));
        }
        Ok(())
    }

    fn leave_depth(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn read_stream(&mut self) -> Result<JavaStream, String> {
        let magic = self.read_u16()?;
        let version = self.read_u16()?;
        if magic != STREAM_MAGIC || version != STREAM_VERSION {
            return Err(format!(
                "invalid Java serialization header: magic=0x{magic:04x}, version=0x{version:04x} (expected 0xACED 0x0005)"
            ));
        }

        let mut items = Vec::new();
        while self.pos < self.data.len() {
            if self.data[self.pos] == TC_RESET {
                self.pos += 1;
                // Advance handle epoch without clearing prior handles so earlier Ref(idx) survive (J2).
                self.handle_base = self.handles.len();
                continue;
            }
            items.push(self.read_content()?);
        }

        Ok(JavaStream {
            items,
            handles: std::mem::take(&mut self.handles),
        })
    }

    fn read_content(&mut self) -> Result<JavaValue, String> {
        let tc = self.read_u8()?;
        match tc {
            TC_BLOCKDATA => {
                let len = usize::from(self.read_u8()?);
                let bytes = self.read_bytes(len)?.to_vec();
                Ok(JavaValue::BlockData(bytes))
            }
            TC_BLOCKDATALONG => {
                let len_i32 = self.read_i32()?;
                if len_i32 < 0 {
                    return Err(format!("negative TC_BLOCKDATALONG length {len_i32}"));
                }
                let len = len_i32 as usize;
                if len > MAX_ARRAY_LEN {
                    return Err(format!("TC_BLOCKDATALONG length {len} exceeds cap"));
                }
                let bytes = self.read_bytes(len)?.to_vec();
                Ok(JavaValue::BlockData(bytes))
            }
            _ => {
                self.pos -= 1;
                self.read_object()
            }
        }
    }

    fn read_object(&mut self) -> Result<JavaValue, String> {
        self.enter_depth()?;
        let res = self.read_object_inner();
        self.leave_depth();
        res
    }

    fn read_object_inner(&mut self) -> Result<JavaValue, String> {
        let tc = self.read_u8()?;
        match tc {
            TC_NULL => Ok(JavaValue::Null),
            TC_REFERENCE => {
                let raw = self.read_u32()?;
                let idx = self.decode_handle_index(raw)?;
                Ok(JavaValue::Ref(idx))
            }
            TC_STRING => {
                let s = self.read_utf()?;
                self.push_value_handle(JavaValue::String(s))
            }
            TC_LONGSTRING => {
                let s = self.read_long_utf()?;
                self.push_value_handle(JavaValue::String(s))
            }
            TC_CLASSDESC => {
                let idx = self.read_classdesc_body()?;
                Ok(JavaValue::Ref(idx))
            }
            TC_PROXYCLASSDESC => {
                let idx = self.read_proxy_classdesc_body()?;
                Ok(JavaValue::Ref(idx))
            }
            TC_CLASS => {
                let cd_idx = self
                    .read_classdesc()?
                    .ok_or_else(|| format!("TC_CLASS with null classdesc at byte {}", self.pos))?;
                let name = self.classdesc_name(cd_idx)?.to_string();
                self.push_value_handle(JavaValue::Class(name))
            }
            TC_ENUM => {
                let cd_idx = self
                    .read_classdesc()?
                    .ok_or_else(|| format!("TC_ENUM with null classdesc at byte {}", self.pos))?;
                let class_name = self.classdesc_name(cd_idx)?.to_string();
                let handle_idx = self.reserve_handle()?;
                let name_val = self.read_object()?;
                let constant = match self.resolve_string_inline(&name_val) {
                    Some(s) => s.to_string(),
                    None => {
                        return Err(format!(
                            "TC_ENUM constant name is not a string for {class_name}"
                        ));
                    }
                };
                self.set_handle(
                    handle_idx,
                    JavaHandle::Value(JavaValue::Enum {
                        class_name,
                        constant,
                    }),
                )?;
                Ok(JavaValue::Ref(handle_idx))
            }
            TC_ARRAY => self.read_array(),
            TC_OBJECT => self.read_new_object(),
            TC_RESET => Err(format!(
                "invalid nested TC_RESET inside object/value at byte {} (depth={})",
                self.pos - 1,
                self.depth
            )),
            other => Err(format!(
                "unsupported Java serialization tag 0x{other:02x} at byte {}",
                self.pos - 1
            )),
        }
    }

    fn resolve_string_inline<'b>(&'b self, val: &'b JavaValue) -> Option<&'b str> {
        match val {
            JavaValue::String(s) => Some(s.as_str()),
            JavaValue::Ref(idx) => match self.handles.get(*idx)? {
                JavaHandle::Value(JavaValue::String(s)) => Some(s.as_str()),
                _ => None,
            },
            _ => None,
        }
    }

    fn classdesc_name(&self, idx: usize) -> Result<&str, String> {
        match self.handles.get(idx) {
            Some(JavaHandle::ClassDesc(cd)) => Ok(cd.name.as_ref()),
            _ => Err(format!("handle {idx} is not a JavaClassDesc")),
        }
    }

    fn read_classdesc(&mut self) -> Result<Option<usize>, String> {
        let tc = self.read_u8()?;
        match tc {
            TC_NULL => Ok(None),
            TC_REFERENCE => {
                let raw = self.read_u32()?;
                let idx = self.decode_handle_index(raw)?;
                if !matches!(self.handles.get(idx), Some(JavaHandle::ClassDesc(_))) {
                    return Err(format!(
                        "handle {idx} referenced as classdesc is not a ClassDesc"
                    ));
                }
                Ok(Some(idx))
            }
            TC_CLASSDESC => Ok(Some(self.read_classdesc_body()?)),
            TC_PROXYCLASSDESC => Ok(Some(self.read_proxy_classdesc_body()?)),
            other => Err(format!(
                "unexpected tag 0x{other:02x} where classdesc expected at byte {}",
                self.pos - 1
            )),
        }
    }

    fn read_classdesc_body(&mut self) -> Result<usize, String> {
        self.enter_depth()?;
        let res = self.read_classdesc_body_inner();
        self.leave_depth();
        res
    }

    fn read_classdesc_body_inner(&mut self) -> Result<usize, String> {
        let name = self.read_utf()?;
        let serial_version_uid = self.read_i64()?;
        let flags = self.read_u8()?;
        let field_count = usize::from(self.read_u16()?);

        // Wire handle is allocated BEFORE reading field type strings, classAnnotation, and superClass.
        let handle_idx = self.reserve_handle()?;

        let mut fields = Vec::with_capacity(field_count.min(self.remaining()));
        for _ in 0..field_count {
            let type_code = self.read_u8()?;
            let field_name = self.read_utf()?;
            self.charge_mem(field_name.len().saturating_add(48))?;
            let class_name = if type_code == b'L' || type_code == b'[' {
                let type_obj = self.read_object()?;
                self.resolve_string_inline(&type_obj).map(str::to_string)
            } else {
                None
            };
            fields.push(JavaFieldDesc {
                type_code,
                name: Arc::from(field_name),
                class_name,
            });
        }

        // Skip classAnnotation until TC_ENDBLOCKDATA.
        self.skip_blockdata_until_end()?;

        let super_class = self.read_classdesc()?;
        self.set_handle(
            handle_idx,
            JavaHandle::ClassDesc(Arc::new(JavaClassDesc {
                name: Arc::from(name),
                serial_version_uid,
                flags,
                fields,
                super_class,
            })),
        )?;
        Ok(handle_idx)
    }

    fn read_proxy_classdesc_body(&mut self) -> Result<usize, String> {
        // Bound TC_PROXYCLASSDESC superClassDesc recursion against stack overflow (IO2).
        self.enter_depth()?;
        let res = self.read_proxy_classdesc_body_inner();
        self.leave_depth();
        res
    }

    fn read_proxy_classdesc_body_inner(&mut self) -> Result<usize, String> {
        let handle_idx = self.reserve_handle()?;
        let iface_count = self.read_i32()?;
        if iface_count < 0 || (iface_count as usize) > 1024 {
            return Err(format!("invalid proxy interface count {iface_count}"));
        }
        for _ in 0..iface_count {
            let _ = self.read_utf()?;
        }
        self.skip_blockdata_until_end()?;
        let super_class = self.read_classdesc()?;
        self.set_handle(
            handle_idx,
            JavaHandle::ClassDesc(Arc::new(JavaClassDesc {
                name: Arc::from("<proxy>"),
                serial_version_uid: 0,
                flags: 0,
                fields: Vec::new(),
                super_class,
            })),
        )?;
        Ok(handle_idx)
    }

    fn skip_blockdata_until_end(&mut self) -> Result<(), String> {
        loop {
            let b = self.read_u8()?;
            if b == TC_ENDBLOCKDATA {
                return Ok(());
            }
            self.pos -= 1;
            let _ = self.read_content()?;
        }
    }

    fn read_array(&mut self) -> Result<JavaValue, String> {
        let cd_idx = self
            .read_classdesc()?
            .ok_or_else(|| format!("TC_ARRAY with null classdesc at byte {}", self.pos))?;
        let class_name = self.classdesc_name(cd_idx)?.to_string();
        let len_i32 = self.read_i32()?;
        if len_i32 < 0 {
            return Err(format!(
                "negative Java array length {len_i32} for {class_name}"
            ));
        }
        let len = len_i32 as usize;
        if len > MAX_ARRAY_LEN {
            return Err(format!(
                "Java array length {len} exceeds safety cap ({MAX_ARRAY_LEN}) for {class_name}"
            ));
        }

        let handle_idx = self.reserve_handle()?;
        let arr = match class_name.as_str() {
            "[Z" => {
                let bytes = self.read_bytes(len)?;
                JavaArray::Bool(bytes.iter().map(|&b| b != 0).collect())
            }
            "[B" => {
                let bytes = self.read_bytes(len)?;
                JavaArray::Byte(bytes.iter().map(|&b| b as i8).collect())
            }
            "[C" => {
                let bytes = self.read_bytes(len.checked_mul(2).ok_or("array byte overflow")?)?;
                let out = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&c| u16::from_be_bytes(c))
                    .collect();
                JavaArray::Char(out)
            }
            "[S" => {
                let bytes = self.read_bytes(len.checked_mul(2).ok_or("array byte overflow")?)?;
                let out = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&c| i16::from_be_bytes(c))
                    .collect();
                JavaArray::Short(out)
            }
            "[I" => {
                let bytes = self.read_bytes(len.checked_mul(4).ok_or("array byte overflow")?)?;
                let out = bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&c| i32::from_be_bytes(c))
                    .collect();
                JavaArray::Int(out)
            }
            "[J" => {
                let bytes = self.read_bytes(len.checked_mul(8).ok_or("array byte overflow")?)?;
                let out = bytes
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|&c| i64::from_be_bytes(c))
                    .collect();
                JavaArray::Long(out)
            }
            "[F" => {
                let bytes = self.read_bytes(len.checked_mul(4).ok_or("array byte overflow")?)?;
                let out = bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&c| f32::from_be_bytes(c))
                    .collect();
                JavaArray::Float(out)
            }
            "[D" => {
                let bytes = self.read_bytes(len.checked_mul(8).ok_or("array byte overflow")?)?;
                let out = bytes
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|&c| f64::from_be_bytes(c))
                    .collect();
                JavaArray::Double(out)
            }
            _ => {
                // Every serialized object array element consumes at least 1 byte (TC_NULL = 0x70).
                // Reject oversized declarations before allocating (M1) and charge per-element memory (IO3).
                if len > self.remaining() {
                    return Err(format!(
                        "Java object array '{class_name}' declares {len} elements, but only {} bytes remain",
                        self.remaining()
                    ));
                }
                self.charge_mem(len.saturating_mul(std::mem::size_of::<JavaValue>()))?;
                let mut elements = Vec::with_capacity(len.min(self.remaining()));
                for _ in 0..len {
                    elements.push(self.read_object()?);
                }
                JavaArray::Object {
                    class_name,
                    elements,
                }
            }
        };

        self.set_handle(handle_idx, JavaHandle::Value(JavaValue::Array(arr)))?;
        Ok(JavaValue::Ref(handle_idx))
    }

    fn read_new_object(&mut self) -> Result<JavaValue, String> {
        let cd_idx = self
            .read_classdesc()?
            .ok_or_else(|| format!("TC_OBJECT with null classdesc at byte {}", self.pos))?;

        // Build inheritance chain super -> sub using Arc handles (zero field-table cloning, IO3).
        let mut chain: Vec<Arc<JavaClassDesc>> = Vec::new();
        let mut cur = Some(cd_idx);
        let mut hops = 0usize;
        while let Some(idx) = cur {
            if hops >= MAX_DEPTH {
                return Err("cyclic Java superclass hierarchy detected".to_string());
            }
            hops += 1;
            let cd = match self.handles.get(idx) {
                Some(JavaHandle::ClassDesc(cd)) => Arc::clone(cd),
                _ => return Err(format!("handle {idx} is not a JavaClassDesc")),
            };
            cur = cd.super_class;
            chain.push(cd);
        }
        chain.reverse();

        let class_name = chain
            .last()
            .map(|c| c.name.as_ref().to_string())
            .unwrap_or_default();

        // Reserve handle BEFORE reading field values so cyclic self-references resolve cleanly.
        let handle_idx = self.reserve_handle()?;

        let mut fields: BTreeMap<Arc<str>, JavaValue> = BTreeMap::new();
        let mut extra = Vec::new();

        for cls in &chain {
            if (cls.flags & SC_SERIALIZABLE) != 0 {
                for f in &cls.fields {
                    self.charge_mem(64)?;
                    let val = match f.type_code {
                        b'B' => JavaValue::Byte(self.read_u8()? as i8),
                        b'C' => JavaValue::Char(self.read_u16()?),
                        b'D' => JavaValue::Double(self.read_f64()?),
                        b'F' => JavaValue::Float(self.read_f32()?),
                        b'I' => JavaValue::Int(self.read_i32()?),
                        b'J' => JavaValue::Long(self.read_i64()?),
                        b'S' => JavaValue::Short(self.read_i16()?),
                        b'Z' => JavaValue::Bool(self.read_u8()? != 0),
                        b'L' | b'[' => self.read_object()?,
                        other => {
                            return Err(format!(
                                "unknown Java field type code 0x{other:02x} for {}.{}",
                                cls.name, f.name
                            ));
                        }
                    };
                    fields.insert(Arc::clone(&f.name), val);
                }
                if (cls.flags & SC_WRITE_METHOD) != 0 {
                    loop {
                        let b = self.read_u8()?;
                        if b == TC_ENDBLOCKDATA {
                            break;
                        }
                        self.pos -= 1;
                        extra.push(self.read_content()?);
                    }
                }
            } else if (cls.flags & SC_EXTERNALIZABLE) != 0 {
                // Protocol-2 externalizable sets SC_BLOCK_DATA (0x08); Protocol-1 raw bytes cannot be skipped generically (L4).
                if (cls.flags & SC_BLOCK_DATA) == 0 {
                    return Err(format!(
                        "unsupported Protocol-1 SC_EXTERNALIZABLE without SC_BLOCK_DATA for '{}'",
                        cls.name
                    ));
                }
                loop {
                    let b = self.read_u8()?;
                    if b == TC_ENDBLOCKDATA {
                        break;
                    }
                    self.pos -= 1;
                    extra.push(self.read_content()?);
                }
            }
        }

        self.set_handle(
            handle_idx,
            JavaHandle::Value(JavaValue::Object(JavaObject {
                class_name,
                fields,
                extra,
            })),
        )?;
        Ok(JavaValue::Ref(handle_idx))
    }
}

/// Decode Java Modified UTF-8 (`0xC0 0x80` = NUL and CESU-8 6-byte surrogate pairs -> UTF-8 scalar values).
pub fn decode_modified_utf8(bytes: &[u8]) -> String {
    let mut utf16: Vec<u16> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b0 = bytes[i];
        if b0 < 0x80 {
            utf16.push(u16::from(b0));
            i += 1;
        } else if (b0 & 0xE0) == 0xC0 && i + 1 < bytes.len() {
            let b1 = bytes[i + 1];
            if (b1 & 0xC0) == 0x80 {
                let cp = ((u16::from(b0 & 0x1F)) << 6) | u16::from(b1 & 0x3F);
                utf16.push(cp);
                i += 2;
            } else {
                utf16.push(0xFFFD);
                i += 1;
            }
        } else if (b0 & 0xF0) == 0xE0 && i + 2 < bytes.len() {
            let b1 = bytes[i + 1];
            let b2 = bytes[i + 2];
            if (b1 & 0xC0) == 0x80 && (b2 & 0xC0) == 0x80 {
                let cp = ((u16::from(b0 & 0x0F)) << 12)
                    | ((u16::from(b1 & 0x3F)) << 6)
                    | u16::from(b2 & 0x3F);
                utf16.push(cp);
                i += 3;
            } else {
                utf16.push(0xFFFD);
                i += 1;
            }
        } else {
            utf16.push(0xFFFD);
            i += 1;
        }
    }
    String::from_utf16_lossy(&utf16)
}
