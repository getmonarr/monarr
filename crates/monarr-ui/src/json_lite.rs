#![allow(dead_code)]

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::ops::{Index, IndexMut};

const MAX_JSON_DEPTH: usize = 128;

static NULL_VALUE: Value = Value::Null;

#[inline(never)]
pub fn push_u64(out: &mut String, mut n: u64) {
    if n == 0 {
        out.push('0');
        return;
    }
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    while n > 0 {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    if let Ok(s) = std::str::from_utf8(&buf[i..]) {
        out.push_str(s);
    }
}

#[inline(never)]
pub fn push_i64(out: &mut String, n: i64) {
    if n < 0 {
        out.push('-');
        push_u64(out, n.unsigned_abs());
    } else {
        push_u64(out, n as u64);
    }
}

#[inline(never)]
fn push_f64_json(out: &mut String, f: f64) {
    if !f.is_finite() {
        out.push_str("null");
        return;
    }
    #[cfg(target_arch = "wasm32")]
    {
        let normalized = if f == 0.0 { 0.0 } else { f };
        if let Ok(js_s) = js_sys::JSON::stringify(&wasm_bindgen::JsValue::from_f64(normalized)) {
            if let Some(s) = js_s.as_string() {
                out.push_str(&s);
                return;
            }
        }
        out.push('0');
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        use std::fmt::Write as _;
        let normalized = if f == 0.0 { 0.0 } else { f };
        let _ = write!(out, "{normalized}");
    }
}

#[derive(Clone, Copy)]
pub enum Number {
    I64(i64),
    U64(u64),
    F64(f64),
}

impl PartialEq for Number {
    #[inline(never)]
    fn eq(&self, other: &Self) -> bool {
        match (*self, *other) {
            (Self::I64(a), Self::I64(b)) => a == b,
            (Self::U64(a), Self::U64(b)) => a == b,
            (Self::I64(a), Self::U64(b)) => a >= 0 && a as u64 == b,
            (Self::U64(a), Self::I64(b)) => b >= 0 && a == b as u64,
            (Self::F64(a), Self::F64(b)) => a == b,
            _ => false,
        }
    }
}

impl Number {
    #[inline(never)]
    pub fn from_f64(f: f64) -> Option<Self> {
        if f.is_finite() {
            Some(Self::F64(f))
        } else {
            None
        }
    }

    #[inline(never)]
    pub fn as_i64(&self) -> Option<i64> {
        match *self {
            Self::I64(n) => Some(n),
            Self::U64(n) => i64::try_from(n).ok(),
            Self::F64(_) => None,
        }
    }

    #[inline(never)]
    pub fn as_u64(&self) -> Option<u64> {
        match *self {
            Self::U64(n) => Some(n),
            Self::I64(n) => u64::try_from(n).ok(),
            Self::F64(_) => None,
        }
    }

    #[inline(never)]
    pub fn as_f64(&self) -> Option<f64> {
        match *self {
            Self::I64(n) => Some(n as f64),
            Self::U64(n) => Some(n as f64),
            Self::F64(f) => Some(f),
        }
    }

    #[inline(never)]
    pub fn push_to_string(&self, out: &mut String) {
        match *self {
            Self::I64(n) => push_i64(out, n),
            Self::U64(n) => push_u64(out, n),
            Self::F64(f) => push_f64_json(out, f),
        }
    }
}

impl fmt::Display for Number {
    #[inline(never)]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = String::new();
        self.push_to_string(&mut s);
        f.write_str(&s)
    }
}

impl fmt::Debug for Number {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

#[derive(Clone, Default)]
pub struct Map {
    entries: Vec<(String, Value)>,
}

impl PartialEq for Map {
    #[inline(never)]
    fn eq(&self, other: &Self) -> bool {
        self.entries.len() == other.entries.len()
            && self
                .entries
                .iter()
                .all(|(k, v)| other.get(k.as_str()) == Some(v))
    }
}

impl fmt::Debug for Map {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = String::new();
        write_obj(&mut s, self, false, 0);
        f.write_str(&s)
    }
}

pub enum Entry<'a> {
    Occupied(&'a mut Value),
    Vacant { map: &'a mut Map, key: String },
}

impl<'a> Entry<'a> {
    pub fn or_insert(self, default: Value) -> &'a mut Value {
        match self {
            Self::Occupied(v) => v,
            Self::Vacant { map, key } => {
                map.entries.push((key, default));
                &mut map.entries.last_mut().expect("pushed").1
            }
        }
    }

    pub fn or_insert_with<F: FnOnce() -> Value>(self, default: F) -> &'a mut Value {
        match self {
            Self::Occupied(v) => v,
            Self::Vacant { map, key } => {
                map.entries.push((key, default()));
                &mut map.entries.last_mut().expect("pushed").1
            }
        }
    }
}

impl Map {
    #[inline(never)]
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    #[inline(never)]
    pub fn with_capacity(n: usize) -> Self {
        Self {
            entries: Vec::with_capacity(n),
        }
    }

    #[inline(never)]
    fn find_idx(&self, key: &str) -> Option<usize> {
        self.entries.iter().position(|(k, _)| k == key)
    }

    #[inline(never)]
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.find_idx(key).map(|i| &self.entries[i].1)
    }

    #[inline(never)]
    pub fn get_mut(&mut self, key: &str) -> Option<&mut Value> {
        self.find_idx(key).map(|i| &mut self.entries[i].1)
    }

    #[inline(never)]
    pub fn contains_key(&self, key: &str) -> bool {
        self.find_idx(key).is_some()
    }

    #[inline(never)]
    pub fn insert(&mut self, key: String, val: Value) -> Option<Value> {
        if let Some(i) = self.find_idx(&key) {
            Some(std::mem::replace(&mut self.entries[i].1, val))
        } else {
            self.entries.push((key, val));
            None
        }
    }

    #[inline(never)]
    pub fn remove(&mut self, key: &str) -> Option<Value> {
        self.find_idx(key).map(|i| self.entries.remove(i).1)
    }

    #[inline(never)]
    pub fn entry(&mut self, key: String) -> Entry<'_> {
        if let Some(i) = self.find_idx(&key) {
            Entry::Occupied(&mut self.entries[i].1)
        } else {
            Entry::Vacant { map: self, key }
        }
    }

    #[inline(never)]
    fn entry_mut_or_null(&mut self, key: &str) -> &mut Value {
        if let Some(i) = self.find_idx(key) {
            &mut self.entries[i].1
        } else {
            self.entries.push((key.to_string(), Value::Null));
            &mut self.entries.last_mut().expect("pushed").1
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &Value)> {
        self.entries.iter().map(|(k, v)| (k, v))
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&String, &mut Value)> {
        self.entries.iter_mut().map(|(k, v)| (&*k, v))
    }

    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.entries.iter().map(|(k, _)| k)
    }

    pub fn values(&self) -> impl Iterator<Item = &Value> {
        self.entries.iter().map(|(_, v)| v)
    }

    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut Value> {
        self.entries.iter_mut().map(|(_, v)| v)
    }

    pub fn retain<F: FnMut(&String, &mut Value) -> bool>(&mut self, mut f: F) {
        self.entries.retain_mut(|(k, v)| f(k, v));
    }

    // Compact non-generic setters used by `json!{}`
    #[inline(never)]
    pub fn set_val(&mut self, key: &str, val: Value) {
        if let Some(i) = self.find_idx(key) {
            self.entries[i].1 = val;
        } else {
            self.entries.push((key.to_string(), val));
        }
    }

    #[inline(never)]
    pub fn set_null(&mut self, key: &str) {
        self.set_val(key, Value::Null);
    }

    #[inline(never)]
    pub fn set_bool(&mut self, key: &str, v: bool) {
        self.set_val(key, Value::Bool(v));
    }

    #[inline(never)]
    pub fn set_i64(&mut self, key: &str, v: i64) {
        self.set_val(key, Value::Number(Number::I64(v)));
    }

    #[inline(never)]
    pub fn set_u64(&mut self, key: &str, v: u64) {
        self.set_val(key, Value::Number(Number::U64(v)));
    }

    #[inline(never)]
    pub fn set_f64(&mut self, key: &str, v: f64) {
        self.set_val(key, Value::from(v));
    }

    #[inline(never)]
    pub fn set_str(&mut self, key: &str, v: &str) {
        self.set_val(key, Value::String(v.to_string()));
    }
}

impl IntoIterator for Map {
    type Item = (String, Value);
    type IntoIter = std::vec::IntoIter<(String, Value)>;
    fn into_iter(self) -> Self::IntoIter {
        self.entries.into_iter()
    }
}

impl<'a> IntoIterator for &'a Map {
    type Item = (&'a String, &'a Value);
    type IntoIter = MapRefIter<'a>;
    fn into_iter(self) -> Self::IntoIter {
        MapRefIter(self.entries.iter())
    }
}

pub struct MapRefIter<'a>(std::slice::Iter<'a, (String, Value)>);

impl<'a> Iterator for MapRefIter<'a> {
    type Item = (&'a String, &'a Value);
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(k, v)| (k, v))
    }
}

impl<'a> IntoIterator for &'a mut Map {
    type Item = (&'a String, &'a mut Value);
    type IntoIter = MapMutIter<'a>;
    fn into_iter(self) -> Self::IntoIter {
        MapMutIter(self.entries.iter_mut())
    }
}

pub struct MapMutIter<'a>(std::slice::IterMut<'a, (String, Value)>);

impl<'a> Iterator for MapMutIter<'a> {
    type Item = (&'a String, &'a mut Value);
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(k, v)| (&*k, v))
    }
}

impl FromIterator<(String, Value)> for Map {
    #[inline(never)]
    fn from_iter<T: IntoIterator<Item = (String, Value)>>(iter: T) -> Self {
        let mut m = Self::new();
        for (k, v) in iter {
            m.insert(k, v);
        }
        m
    }
}

impl Extend<(String, Value)> for Map {
    fn extend<T: IntoIterator<Item = (String, Value)>>(&mut self, iter: T) {
        for (k, v) in iter {
            self.insert(k, v);
        }
    }
}

#[derive(Clone, Default, PartialEq)]
pub enum Value {
    #[default]
    Null,
    Bool(bool),
    Number(Number),
    String(String),
    Array(Vec<Value>),
    Object(Map),
}

pub trait JsonIndex {
    fn index_into<'a>(&self, v: &'a Value) -> Option<&'a Value>;
}

impl JsonIndex for usize {
    #[inline]
    fn index_into<'a>(&self, v: &'a Value) -> Option<&'a Value> {
        v.get_idx(*self)
    }
}

impl JsonIndex for str {
    #[inline]
    fn index_into<'a>(&self, v: &'a Value) -> Option<&'a Value> {
        v.get_str(self)
    }
}

impl JsonIndex for String {
    #[inline]
    fn index_into<'a>(&self, v: &'a Value) -> Option<&'a Value> {
        v.get_str(self.as_str())
    }
}

impl<T: JsonIndex + ?Sized> JsonIndex for &T {
    #[inline]
    fn index_into<'a>(&self, v: &'a Value) -> Option<&'a Value> {
        (**self).index_into(v)
    }
}

impl Value {
    #[inline(never)]
    fn get_str(&self, key: &str) -> Option<&Value> {
        match self {
            Self::Object(m) => m.get(key),
            _ => None,
        }
    }

    #[inline(never)]
    fn get_idx(&self, idx: usize) -> Option<&Value> {
        match self {
            Self::Array(a) => a.get(idx),
            _ => None,
        }
    }

    #[inline]
    pub fn get<I: JsonIndex>(&self, index: I) -> Option<&Value> {
        index.index_into(self)
    }

    #[inline(never)]
    pub fn get_mut(&mut self, key: &str) -> Option<&mut Value> {
        match self {
            Self::Object(m) => m.get_mut(key),
            _ => None,
        }
    }

    #[inline(never)]
    pub fn pointer(&self, pointer: &str) -> Option<&Value> {
        if pointer.is_empty() {
            return Some(self);
        }
        let rest = pointer.strip_prefix('/')?;
        let mut cur = self;
        for raw_tok in rest.split('/') {
            let tok: Cow<'_, str> = if raw_tok.contains('~') {
                Cow::Owned(raw_tok.replace("~1", "/").replace("~0", "~"))
            } else {
                Cow::Borrowed(raw_tok)
            };
            cur = match cur {
                Self::Object(m) => m.get(tok.as_ref())?,
                Self::Array(a) => {
                    let idx = tok.parse::<usize>().ok()?;
                    a.get(idx)?
                }
                _ => return None,
            };
        }
        Some(cur)
    }

    #[inline(never)]
    pub fn take(&mut self) -> Value {
        std::mem::replace(self, Value::Null)
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    pub fn is_boolean(&self) -> bool {
        matches!(self, Self::Bool(_))
    }

    pub fn is_number(&self) -> bool {
        matches!(self, Self::Number(_))
    }

    pub fn is_string(&self) -> bool {
        matches!(self, Self::String(_))
    }

    pub fn is_array(&self) -> bool {
        matches!(self, Self::Array(_))
    }

    pub fn is_object(&self) -> bool {
        matches!(self, Self::Object(_))
    }

    #[inline(never)]
    pub fn as_bool(&self) -> Option<bool> {
        match *self {
            Self::Bool(b) => Some(b),
            _ => None,
        }
    }

    #[inline(never)]
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Number(n) => n.as_i64(),
            _ => None,
        }
    }

    #[inline(never)]
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(n) => n.as_u64(),
            _ => None,
        }
    }

    #[inline(never)]
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(n) => n.as_f64(),
            _ => None,
        }
    }

    #[inline(never)]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    #[inline(never)]
    pub fn as_array(&self) -> Option<&Vec<Value>> {
        match self {
            Self::Array(a) => Some(a),
            _ => None,
        }
    }

    #[inline(never)]
    pub fn as_array_mut(&mut self) -> Option<&mut Vec<Value>> {
        match self {
            Self::Array(a) => Some(a),
            _ => None,
        }
    }

    #[inline(never)]
    pub fn as_object(&self) -> Option<&Map> {
        match self {
            Self::Object(m) => Some(m),
            _ => None,
        }
    }

    #[inline(never)]
    pub fn as_object_mut(&mut self) -> Option<&mut Map> {
        match self {
            Self::Object(m) => Some(m),
            _ => None,
        }
    }
}

impl Index<&str> for Value {
    type Output = Value;
    #[inline(never)]
    fn index(&self, key: &str) -> &Self::Output {
        self.get(key).unwrap_or(&NULL_VALUE)
    }
}

impl IndexMut<&str> for Value {
    #[inline(never)]
    fn index_mut(&mut self, key: &str) -> &mut Self::Output {
        // Coerce any non-object value (including Null or unexpected server JSON)
        // into an empty Object rather than panicking and aborting the WASM runtime.
        if !matches!(self, Self::Object(_)) {
            *self = Self::Object(Map::new());
        }
        match self {
            Self::Object(m) => m.entry_mut_or_null(key),
            _ => unreachable!(),
        }
    }
}

impl Index<usize> for Value {
    type Output = Value;
    #[inline(never)]
    fn index(&self, idx: usize) -> &Self::Output {
        match self {
            Self::Array(a) => a.get(idx).unwrap_or(&NULL_VALUE),
            _ => &NULL_VALUE,
        }
    }
}

impl From<bool> for Value {
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}

macro_rules! impl_from_int {
    ($($t:ty => $var:ident as $cast:ty),* $(,)?) => {
        $(
            impl From<$t> for Value {
                fn from(v: $t) -> Self {
                    Self::Number(Number::$var(v as $cast))
                }
            }
        )*
    };
}

impl_from_int!(
    i8 => I64 as i64,
    i16 => I64 as i64,
    i32 => I64 as i64,
    i64 => I64 as i64,
    isize => I64 as i64,
    u8 => U64 as u64,
    u16 => U64 as u64,
    u32 => U64 as u64,
    u64 => U64 as u64,
    usize => U64 as u64,
);

impl From<f32> for Value {
    fn from(v: f32) -> Self {
        Self::from(v as f64)
    }
}

impl From<f64> for Value {
    #[inline(never)]
    fn from(v: f64) -> Self {
        if v.is_finite() {
            Self::Number(Number::F64(v))
        } else {
            Self::Null
        }
    }
}

impl From<String> for Value {
    fn from(v: String) -> Self {
        Self::String(v)
    }
}

impl From<&str> for Value {
    #[inline(never)]
    fn from(v: &str) -> Self {
        Self::String(v.to_string())
    }
}

impl From<&String> for Value {
    #[inline(never)]
    fn from(v: &String) -> Self {
        Self::String(v.clone())
    }
}

impl From<Cow<'_, str>> for Value {
    fn from(v: Cow<'_, str>) -> Self {
        Self::String(v.into_owned())
    }
}

impl From<Map> for Value {
    fn from(v: Map) -> Self {
        Self::Object(v)
    }
}

impl<T: Into<Value>> From<Vec<T>> for Value {
    fn from(v: Vec<T>) -> Self {
        Self::Array(v.into_iter().map(Into::into).collect())
    }
}

impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(v: Option<T>) -> Self {
        match v {
            Some(x) => x.into(),
            None => Self::Null,
        }
    }
}

impl From<Number> for Value {
    fn from(v: Number) -> Self {
        Self::Number(v)
    }
}

impl fmt::Display for Value {
    #[inline(never)]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = String::new();
        write_json(&mut s, self, false, 0);
        f.write_str(&s)
    }
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

// ---- Compact borrow-friendly JsonField trait for `json!()` ----

pub trait JsonField {
    fn push_to(&self, m: &mut Map, key: &str);
    fn to_json_val(&self) -> Value;
}

impl<T: JsonField + ?Sized> JsonField for &T {
    #[inline]
    fn push_to(&self, m: &mut Map, key: &str) {
        (**self).push_to(m, key);
    }
    #[inline]
    fn to_json_val(&self) -> Value {
        (**self).to_json_val()
    }
}

impl<T: JsonField + ?Sized> JsonField for &mut T {
    #[inline]
    fn push_to(&self, m: &mut Map, key: &str) {
        (**self).push_to(m, key);
    }
    #[inline]
    fn to_json_val(&self) -> Value {
        (**self).to_json_val()
    }
}

impl JsonField for Value {
    #[inline(never)]
    fn push_to(&self, m: &mut Map, key: &str) {
        m.set_val(key, self.clone());
    }
    #[inline(never)]
    fn to_json_val(&self) -> Value {
        self.clone()
    }
}

impl JsonField for Map {
    #[inline(never)]
    fn push_to(&self, m: &mut Map, key: &str) {
        m.set_val(key, Value::Object(self.clone()));
    }
    #[inline(never)]
    fn to_json_val(&self) -> Value {
        Value::Object(self.clone())
    }
}

impl JsonField for bool {
    #[inline(never)]
    fn push_to(&self, m: &mut Map, key: &str) {
        m.set_bool(key, *self);
    }
    #[inline(never)]
    fn to_json_val(&self) -> Value {
        Value::Bool(*self)
    }
}

impl JsonField for str {
    #[inline(never)]
    fn push_to(&self, m: &mut Map, key: &str) {
        m.set_str(key, self);
    }
    #[inline(never)]
    fn to_json_val(&self) -> Value {
        Value::String(self.to_string())
    }
}

impl JsonField for String {
    #[inline(never)]
    fn push_to(&self, m: &mut Map, key: &str) {
        m.set_str(key, self.as_str());
    }
    #[inline(never)]
    fn to_json_val(&self) -> Value {
        Value::String(self.clone())
    }
}

impl JsonField for Cow<'_, str> {
    fn push_to(&self, m: &mut Map, key: &str) {
        m.set_str(key, self.as_ref());
    }
    fn to_json_val(&self) -> Value {
        Value::String(self.as_ref().to_string())
    }
}

macro_rules! impl_json_field_signed {
    ($($t:ty),*) => {
        $(
            impl JsonField for $t {
                #[inline]
                fn push_to(&self, m: &mut Map, key: &str) {
                    m.set_i64(key, *self as i64);
                }
                #[inline]
                fn to_json_val(&self) -> Value {
                    Value::Number(Number::I64(*self as i64))
                }
            }
        )*
    };
}

macro_rules! impl_json_field_unsigned {
    ($($t:ty),*) => {
        $(
            impl JsonField for $t {
                #[inline]
                fn push_to(&self, m: &mut Map, key: &str) {
                    m.set_u64(key, *self as u64);
                }
                #[inline]
                fn to_json_val(&self) -> Value {
                    Value::Number(Number::U64(*self as u64))
                }
            }
        )*
    };
}

impl_json_field_signed!(i8, i16, i32, i64, isize);
impl_json_field_unsigned!(u8, u16, u32, u64, usize);

impl JsonField for f32 {
    #[inline]
    fn push_to(&self, m: &mut Map, key: &str) {
        m.set_f64(key, *self as f64);
    }
    #[inline]
    fn to_json_val(&self) -> Value {
        Value::from(*self as f64)
    }
}

impl JsonField for f64 {
    #[inline]
    fn push_to(&self, m: &mut Map, key: &str) {
        m.set_f64(key, *self);
    }
    #[inline]
    fn to_json_val(&self) -> Value {
        Value::from(*self)
    }
}

impl<T: JsonField> JsonField for Option<T> {
    fn push_to(&self, m: &mut Map, key: &str) {
        match self {
            Some(v) => v.push_to(m, key),
            None => m.set_null(key),
        }
    }
    fn to_json_val(&self) -> Value {
        match self {
            Some(v) => v.to_json_val(),
            None => Value::Null,
        }
    }
}

impl<T: JsonField> JsonField for Vec<T> {
    fn push_to(&self, m: &mut Map, key: &str) {
        m.set_val(key, self.to_json_val());
    }
    fn to_json_val(&self) -> Value {
        Value::Array(self.iter().map(JsonField::to_json_val).collect())
    }
}

impl<T: JsonField> JsonField for [T] {
    fn push_to(&self, m: &mut Map, key: &str) {
        m.set_val(key, self.to_json_val());
    }
    fn to_json_val(&self) -> Value {
        Value::Array(self.iter().map(JsonField::to_json_val).collect())
    }
}

impl<T: JsonField, const N: usize> JsonField for [T; N] {
    fn push_to(&self, m: &mut Map, key: &str) {
        m.set_val(key, self.to_json_val());
    }
    fn to_json_val(&self) -> Value {
        Value::Array(self.iter().map(JsonField::to_json_val).collect())
    }
}

impl<T: JsonField> JsonField for BTreeMap<String, T> {
    fn push_to(&self, m: &mut Map, key: &str) {
        m.set_val(key, self.to_json_val());
    }
    fn to_json_val(&self) -> Value {
        let mut out = Map::with_capacity(self.len());
        for (k, v) in self {
            v.push_to(&mut out, k);
        }
        Value::Object(out)
    }
}

impl JsonField for Number {
    fn push_to(&self, m: &mut Map, key: &str) {
        m.set_val(key, Value::Number(*self));
    }
    fn to_json_val(&self) -> Value {
        Value::Number(*self)
    }
}

// ---- Serializer ----

#[inline(never)]
fn push_escaped_str(out: &mut String, s: &str) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push('"');
    let mut start = 0;
    let bytes = s.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        let esc: Option<&str> = match b {
            b'"' => Some("\\\""),
            b'\\' => Some("\\\\"),
            0x08 => Some("\\b"),
            0x0c => Some("\\f"),
            b'\n' => Some("\\n"),
            b'\r' => Some("\\r"),
            b'\t' => Some("\\t"),
            0x00..=0x1f => None,
            _ => continue,
        };
        if i > start {
            out.push_str(&s[start..i]);
        }
        if let Some(e) = esc {
            out.push_str(e);
        } else {
            out.push_str("\\u00");
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
        start = i + 1;
    }
    if start < s.len() {
        out.push_str(&s[start..]);
    }
    out.push('"');
}

#[inline(never)]
fn push_indent(out: &mut String, depth: usize) {
    for _ in 0..depth {
        out.push_str("  ");
    }
}

#[inline(never)]
fn write_obj(out: &mut String, m: &Map, pretty: bool, depth: usize) {
    if m.entries.is_empty() {
        out.push_str("{}");
        return;
    }
    out.push('{');
    for (i, (k, v)) in m.entries.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        if pretty {
            out.push('\n');
            push_indent(out, depth + 1);
        }
        push_escaped_str(out, k);
        out.push_str(if pretty { ": " } else { ":" });
        write_json(out, v, pretty, depth + 1);
    }
    if pretty {
        out.push('\n');
        push_indent(out, depth);
    }
    out.push('}');
}

#[inline(never)]
fn write_json(out: &mut String, v: &Value, pretty: bool, depth: usize) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => n.push_to_string(out),
        Value::String(s) => push_escaped_str(out, s),
        Value::Array(arr) => {
            if arr.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if pretty {
                    out.push('\n');
                    push_indent(out, depth + 1);
                }
                write_json(out, item, pretty, depth + 1);
            }
            if pretty {
                out.push('\n');
                push_indent(out, depth);
            }
            out.push(']');
        }
        Value::Object(m) => write_obj(out, m, pretty, depth),
    }
}

#[inline(never)]
pub fn to_string(v: &Value) -> Result<String, String> {
    let mut out = String::new();
    write_json(&mut out, v, false, 0);
    Ok(out)
}

#[inline(never)]
pub fn to_string_pretty(v: &Value) -> Result<String, String> {
    let mut out = String::new();
    write_json(&mut out, v, true, 0);
    Ok(out)
}

// ---- RFC 8259 Parser ----

struct Parser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn err(&self, msg: &str) -> String {
        let mut s = String::from("JSON: ");
        s.push_str(msg);
        s
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        if self.pos + 4 > self.bytes.len() {
            return Err(self.err("eof in unicode escape"));
        }
        let mut val = 0u16;
        for _ in 0..4 {
            let b = self.bytes[self.pos];
            self.pos += 1;
            let d = match b {
                b'0'..=b'9' => (b - b'0') as u16,
                b'a'..=b'f' => (b - b'a' + 10) as u16,
                b'A'..=b'F' => (b - b'A' + 10) as u16,
                _ => return Err(self.err("bad hex escape")),
            };
            val = (val << 4) | d;
        }
        Ok(val)
    }

    #[inline(never)]
    fn parse_string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err(self.err("expected '\"'"));
        }
        self.pos += 1;
        let mut start = self.pos;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                let tail = &self.src[start..self.pos];
                self.pos += 1;
                if out.is_empty() {
                    return Ok(tail.to_string());
                }
                out.push_str(tail);
                return Ok(out);
            }
            if b < 0x20 {
                return Err(self.err("control char in string"));
            }
            if b == b'\\' {
                out.push_str(&self.src[start..self.pos]);
                self.pos += 1;
                let esc = self.peek().ok_or_else(|| self.err("eof in escape"))?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000c}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let u1 = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&u1) {
                            if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                return Err(self.err("missing low surrogate"));
                            }
                            self.pos += 2;
                            let u2 = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&u2) {
                                return Err(self.err("bad low surrogate"));
                            }
                            let cp =
                                0x10000 + (((u1 as u32 - 0xD800) << 10) | (u2 as u32 - 0xDC00));
                            let ch =
                                char::from_u32(cp).ok_or_else(|| self.err("bad unicode scalar"))?;
                            out.push(ch);
                        } else if (0xDC00..=0xDFFF).contains(&u1) {
                            return Err(self.err("lone low surrogate"));
                        } else {
                            let ch = char::from_u32(u1 as u32)
                                .ok_or_else(|| self.err("bad unicode scalar"))?;
                            out.push(ch);
                        }
                    }
                    _ => return Err(self.err("bad escape")),
                }
                start = self.pos;
            } else {
                self.pos += 1;
            }
        }
        Err(self.err("unterminated string"))
    }

    #[inline(never)]
    fn parse_number(&mut self) -> Result<Number, String> {
        let start = self.pos;
        let neg = self.peek() == Some(b'-');
        if neg {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(self.err("bad number")),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("bad fraction"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("bad exponent"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let slice = &self.src[start..self.pos];
        if !is_float {
            let digits = if neg {
                &self.bytes[start + 1..self.pos]
            } else {
                &self.bytes[start..self.pos]
            };
            let mut acc = 0u64;
            let mut overflow = false;
            for &b in digits {
                match acc
                    .checked_mul(10)
                    .and_then(|v| v.checked_add((b - b'0') as u64))
                {
                    Some(v) => acc = v,
                    None => {
                        overflow = true;
                        break;
                    }
                }
            }
            if !overflow {
                if neg {
                    if acc == (i64::MIN).unsigned_abs() {
                        return Ok(Number::I64(i64::MIN));
                    }
                    if acc <= i64::MAX as u64 {
                        return Ok(Number::I64(-(acc as i64)));
                    }
                } else {
                    return Ok(Number::U64(acc));
                }
            }
        }
        let f = parse_f64_slice(slice);
        if f.is_finite() {
            Ok(Number::F64(f))
        } else {
            Err(self.err("number out of range"))
        }
    }

    #[inline(never)]
    fn parse_value(&mut self, depth: usize) -> Result<Value, String> {
        if depth > MAX_JSON_DEPTH {
            return Err(self.err("nesting limit exceeded"));
        }
        self.skip_ws();
        let b = self.peek().ok_or_else(|| self.err("unexpected eof"))?;
        match b {
            b'n' => {
                if self.bytes.get(self.pos..self.pos + 4) == Some(b"null") {
                    self.pos += 4;
                    Ok(Value::Null)
                } else {
                    Err(self.err("expected null"))
                }
            }
            b't' => {
                if self.bytes.get(self.pos..self.pos + 4) == Some(b"true") {
                    self.pos += 4;
                    Ok(Value::Bool(true))
                } else {
                    Err(self.err("expected true"))
                }
            }
            b'f' => {
                if self.bytes.get(self.pos..self.pos + 5) == Some(b"false") {
                    self.pos += 5;
                    Ok(Value::Bool(false))
                } else {
                    Err(self.err("expected false"))
                }
            }
            b'"' => Ok(Value::String(self.parse_string()?)),
            b'-' | b'0'..=b'9' => Ok(Value::Number(self.parse_number()?)),
            b'[' => {
                self.pos += 1;
                self.skip_ws();
                let mut arr = Vec::new();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(Value::Array(arr));
                }
                loop {
                    arr.push(self.parse_value(depth + 1)?);
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(Value::Array(arr));
                        }
                        _ => return Err(self.err("expected ',' or ']'")),
                    }
                }
            }
            b'{' => {
                self.pos += 1;
                self.skip_ws();
                let mut map = Map::new();
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(Value::Object(map));
                }
                loop {
                    self.skip_ws();
                    let k = self.parse_string()?;
                    self.skip_ws();
                    if self.peek() != Some(b':') {
                        return Err(self.err("expected ':'"));
                    }
                    self.pos += 1;
                    let v = self.parse_value(depth + 1)?;
                    map.insert(k, v);
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(Value::Object(map));
                        }
                        _ => return Err(self.err("expected ',' or '}'")),
                    }
                }
            }
            _ => Err(self.err("unexpected token")),
        }
    }
}

fn parse_f64_slice(s: &str) -> f64 {
    #[cfg(target_arch = "wasm32")]
    {
        js_sys::parse_float(s)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        s.parse::<f64>().unwrap_or(f64::NAN)
    }
}

#[inline(never)]
pub fn from_str(s: &str) -> Result<Value, String> {
    let mut p = Parser {
        src: s,
        bytes: s.as_bytes(),
        pos: 0,
    };
    let v = p.parse_value(0)?;
    p.skip_ws();
    if p.pos != p.bytes.len() {
        return Err(p.err("trailing characters"));
    }
    Ok(v)
}

#[inline(never)]
pub fn arr_push(a: &mut Vec<Value>, v: Value) {
    a.push(v);
}

// ---- Compact `json!()` macro ----

macro_rules! json {
    (null) => {
        $crate::json_lite::Value::Null
    };
    (true) => {
        $crate::json_lite::Value::Bool(true)
    };
    (false) => {
        $crate::json_lite::Value::Bool(false)
    };
    ([]) => {
        $crate::json_lite::Value::Array(::std::vec::Vec::new())
    };
    ([ $($tt:tt)+ ]) => {{
        #[allow(clippy::vec_init_then_push)]
        let mut __arr = ::std::vec::Vec::new();
        $crate::json_lite::json!(@arr __arr, $($tt)+);
        $crate::json_lite::Value::Array(__arr)
    }};
    ({}) => {
        $crate::json_lite::Value::Object($crate::json_lite::Map::new())
    };
    ({ $($tt:tt)+ }) => {{
        let mut __map = $crate::json_lite::Map::new();
        $crate::json_lite::json!(@obj __map, $($tt)+);
        $crate::json_lite::Value::Object(__map)
    }};
    (@arr $a:ident $(,)?) => {};
    (@arr $a:ident, null $(, $($rest:tt)*)?) => {
        $crate::json_lite::arr_push(&mut $a, $crate::json_lite::Value::Null);
        $($crate::json_lite::json!(@arr $a, $($rest)*);)?
    };
    (@arr $a:ident, true $(, $($rest:tt)*)?) => {
        $crate::json_lite::arr_push(&mut $a, $crate::json_lite::Value::Bool(true));
        $($crate::json_lite::json!(@arr $a, $($rest)*);)?
    };
    (@arr $a:ident, false $(, $($rest:tt)*)?) => {
        $crate::json_lite::arr_push(&mut $a, $crate::json_lite::Value::Bool(false));
        $($crate::json_lite::json!(@arr $a, $($rest)*);)?
    };
    (@arr $a:ident, { $($inner:tt)* } $(, $($rest:tt)*)?) => {
        $crate::json_lite::arr_push(&mut $a, $crate::json_lite::json!({ $($inner)* }));
        $($crate::json_lite::json!(@arr $a, $($rest)*);)?
    };
    (@arr $a:ident, [ $($inner:tt)* ] $(, $($rest:tt)*)?) => {
        $crate::json_lite::arr_push(&mut $a, $crate::json_lite::json!([ $($inner)* ]));
        $($crate::json_lite::json!(@arr $a, $($rest)*);)?
    };
    (@arr $a:ident, $e:expr $(, $($rest:tt)*)?) => {
        $crate::json_lite::arr_push(&mut $a, $crate::json_lite::JsonField::to_json_val(&($e)));
        $($crate::json_lite::json!(@arr $a, $($rest)*);)?
    };
    (@obj $m:ident $(,)?) => {};
    (@obj $m:ident, $k:tt : null $(, $($rest:tt)*)?) => {
        $m.set_null($k);
        $($crate::json_lite::json!(@obj $m, $($rest)*);)?
    };
    (@obj $m:ident, $k:tt : true $(, $($rest:tt)*)?) => {
        $m.set_bool($k, true);
        $($crate::json_lite::json!(@obj $m, $($rest)*);)?
    };
    (@obj $m:ident, $k:tt : false $(, $($rest:tt)*)?) => {
        $m.set_bool($k, false);
        $($crate::json_lite::json!(@obj $m, $($rest)*);)?
    };
    (@obj $m:ident, $k:tt : { $($inner:tt)* } $(, $($rest:tt)*)?) => {
        $m.set_val($k, $crate::json_lite::json!({ $($inner)* }));
        $($crate::json_lite::json!(@obj $m, $($rest)*);)?
    };
    (@obj $m:ident, $k:tt : [ $($inner:tt)* ] $(, $($rest:tt)*)?) => {
        $m.set_val($k, $crate::json_lite::json!([ $($inner)* ]));
        $($crate::json_lite::json!(@obj $m, $($rest)*);)?
    };
    (@obj $m:ident, $k:tt : $e:expr $(, $($rest:tt)*)?) => {
        $crate::json_lite::JsonField::push_to(&($e), &mut $m, $k);
        $($crate::json_lite::json!(@obj $m, $($rest)*);)?
    };
    ($other:expr) => {
        $crate::json_lite::JsonField::to_json_val(&($other))
    };
}

pub(crate) use json;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_escapes() {
        let raw = r#"{"a":1,"b":-9223372036854775808,"c":18446744073709551615,"d":1.25,"e":true,"f":false,"g":null,"s":"hi\n\"\\\u0007\uD83D\uDE80","arr":[1,{"k":"v"}]}"#;
        let v = from_str(raw).expect("parse");
        assert_eq!(v.get("a").and_then(Value::as_u64), Some(1));
        assert_eq!(v.get("b").and_then(Value::as_i64), Some(i64::MIN));
        assert_eq!(v.get("c").and_then(Value::as_u64), Some(u64::MAX));
        assert_eq!(v.get("d").and_then(Value::as_f64), Some(1.25));
        assert_eq!(v.get("e").and_then(Value::as_bool), Some(true));
        assert_eq!(v.get("f").and_then(Value::as_bool), Some(false));
        assert!(v.get("g").is_some_and(Value::is_null));
        assert_eq!(v.get("s").and_then(Value::as_str), Some("hi\n\"\\\x07🚀"));
        assert_eq!(v.pointer("/arr/1/k").and_then(Value::as_str), Some("v"));
        let reparsed = from_str(&to_string(&v).unwrap()).unwrap();
        assert_eq!(v, reparsed);
        let pretty = to_string_pretty(&v).unwrap();
        assert_eq!(v, from_str(&pretty).unwrap());
    }

    #[test]
    fn pointer_unescapes_and_macro_borrows() {
        let name = String::from("monarr");
        let opt: Option<&str> = None;
        let v = json!({
            "a/b": name,
            "c~d": [true, false, null, { "n": 42 }],
            "empty": opt,
            "flag": !name.is_empty(),
        });
        assert_eq!(name, "monarr");
        assert_eq!(v.pointer("/a~1b").and_then(Value::as_str), Some("monarr"));
        assert_eq!(v.pointer("/c~0d/3/n").and_then(Value::as_i64), Some(42));
        assert!(v["empty"].is_null());
        assert_eq!(v["flag"].as_bool(), Some(true));
    }

    #[test]
    fn rejects_invalid_json() {
        for bad in [
            "",
            "{",
            "[1,]",
            "01",
            "1.",
            ".5",
            "\"a\nb\"",
            "\"\\uD800\"",
            "\"\\uDC00\"",
            "true false",
        ] {
            assert!(from_str(bad).is_err(), "should fail: {bad}");
        }
    }

    #[test]
    fn index_mut_coerces_non_object_without_panicking() {
        for mut v in [
            Value::Null,
            json!(true),
            json!(42),
            json!("unexpected"),
            json!([1, 2]),
        ] {
            v["kind"] = json!("tv");
            assert_eq!(v["kind"].as_str(), Some("tv"));
        }
        let mut obj = json!({ "a": 1 });
        obj["b"] = json!(2);
        assert_eq!(obj["a"].as_i64(), Some(1));
        assert_eq!(obj["b"].as_i64(), Some(2));
    }
}
