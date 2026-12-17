use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::{BuildHasher, Hash, Hasher};
use std::path::PathBuf;
use std::rc::Rc;

use crate::buffer::BufData;
use crate::bytecode::FunctionProto;
use crate::vm::VM;

#[inline]
fn f32_slice_bits_eq(a: &[f32], b: &[f32]) -> bool {
    a.iter()
        .zip(b.iter())
        .all(|(x, y)| (x.is_nan() && y.is_nan()) || x.to_bits() == y.to_bits())
}

/// Fast zero-crate FxHash-style hasher for VM dictionaries, sets, struct fields, and module maps.
#[derive(Default, Clone, Copy)]
pub struct FxBuildHasher;

pub struct FxHasher {
    hash: u64,
}

impl FxHasher {
    const K: u64 = 0x517cc1b727220a95;

    #[inline(always)]
    fn add_word(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(Self::K);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            let w = u64::from_le_bytes(chunk.try_into().unwrap());
            self.add_word(w);
        }
        let mut rem = chunks.remainder();
        if rem.len() >= 4 {
            let w = u32::from_le_bytes(rem[..4].try_into().unwrap()) as u64;
            self.add_word(w);
            rem = &rem[4..];
        }
        if rem.len() >= 2 {
            let w = u16::from_le_bytes(rem[..2].try_into().unwrap()) as u64;
            self.add_word(w);
            rem = &rem[2..];
        }
        if let Some(&last) = rem.first() {
            self.add_word(last as u64);
        }
    }

    #[inline(always)]
    fn write_u8(&mut self, i: u8) {
        self.add_word(i as u64);
    }

    #[inline(always)]
    fn write_u16(&mut self, i: u16) {
        self.add_word(i as u64);
    }

    #[inline(always)]
    fn write_u32(&mut self, i: u32) {
        self.add_word(i as u64);
    }

    #[inline(always)]
    fn write_u64(&mut self, i: u64) {
        self.add_word(i);
    }

    #[inline(always)]
    fn write_usize(&mut self, i: usize) {
        self.add_word(i as u64);
    }
}

impl BuildHasher for FxBuildHasher {
    type Hasher = FxHasher;

    #[inline(always)]
    fn build_hasher(&self) -> FxHasher {
        FxHasher { hash: 0 }
    }
}

pub type FastMap<K, V> = HashMap<K, V, FxBuildHasher>;

#[repr(transparent)]
#[derive(Debug, Clone, Default)]
pub struct ListVec(pub Vec<Value>);

impl FromIterator<Value> for ListVec {
    #[inline(always)]
    fn from_iter<T: IntoIterator<Item = Value>>(iter: T) -> Self {
        ListVec(iter.into_iter().collect())
    }
}

impl std::ops::Deref for ListVec {
    type Target = Vec<Value>;
    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for ListVec {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl From<Vec<Value>> for ListVec {
    #[inline(always)]
    fn from(v: Vec<Value>) -> Self {
        ListVec(v)
    }
}

impl IntoIterator for ListVec {
    type Item = Value;
    type IntoIter = std::vec::IntoIter<Value>;
    #[inline(always)]
    fn into_iter(self) -> Self::IntoIter {
        let mut me = std::mem::ManuallyDrop::new(self);
        std::mem::take(&mut me.0).into_iter()
    }
}

impl<'a> IntoIterator for &'a ListVec {
    type Item = &'a Value;
    type IntoIter = std::slice::Iter<'a, Value>;
    #[inline(always)]
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<'a> IntoIterator for &'a mut ListVec {
    type Item = &'a mut Value;
    type IntoIter = std::slice::IterMut<'a, Value>;
    #[inline(always)]
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter_mut()
    }
}

#[repr(transparent)]
#[derive(Debug, Clone, Default)]
pub struct DictMap(pub FastMap<String, Value>);

impl DictMap {
    #[inline(always)]
    pub fn into_inner(mut self) -> FastMap<String, Value> {
        std::mem::take(&mut self.0)
    }
}

impl std::ops::Deref for DictMap {
    type Target = FastMap<String, Value>;
    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for DictMap {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl IntoIterator for DictMap {
    type Item = (String, Value);
    type IntoIter = std::collections::hash_map::IntoIter<String, Value>;
    #[inline(always)]
    fn into_iter(self) -> Self::IntoIter {
        let mut me = std::mem::ManuallyDrop::new(self);
        std::mem::take(&mut me.0).into_iter()
    }
}

impl<'a> IntoIterator for &'a DictMap {
    type Item = (&'a String, &'a Value);
    type IntoIter = std::collections::hash_map::Iter<'a, String, Value>;
    #[inline(always)]
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<'a> IntoIterator for &'a mut DictMap {
    type Item = (&'a String, &'a mut Value);
    type IntoIter = std::collections::hash_map::IterMut<'a, String, Value>;
    #[inline(always)]
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter_mut()
    }
}

#[inline]
pub fn new_dict_map() -> DictMap {
    DictMap(HashMap::with_hasher(FxBuildHasher))
}

#[inline]
pub fn new_dict_with_capacity(cap: usize) -> DictMap {
    DictMap(HashMap::with_capacity_and_hasher(cap, FxBuildHasher))
}

#[derive(Clone)]
pub struct Closure {
    pub proto: Rc<FunctionProto>,
    pub upvalues: Vec<Rc<RefCell<UpvalueState>>>,
    pub base_dir: Option<PathBuf>,
    pub source_file: Option<String>,
    pub captured_policy: Option<Rc<crate::vm::Permissions>>,
}

#[derive(Debug, Clone)]
pub enum UpvalueState {
    Open(usize),
    Closed(Value),
}

#[derive(Clone, Copy)]
pub struct NativeFunction {
    pub name: &'static str,
    pub func: fn(&mut VM, &[Value]) -> Result<Value, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeData {
    pub start: i64,
    pub end: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SetKey {
    Int(i64),
    FloatBits(u64),
    Bool(bool),
    Str(Rc<String>),
    Bytes(Rc<Vec<u8>>),
    Unit,
}

#[inline]
pub(crate) fn float_as_exact_i64(f: f64) -> Option<i64> {
    if !f.is_finite() || f.fract() != 0.0 || f < (i64::MIN as f64) || f >= 9223372036854775808.0 {
        return None;
    }
    let as_int = f as i64;
    if (as_int as f64) == f {
        Some(as_int)
    } else {
        None
    }
}

#[inline]
fn int_eq_float(i: i64, f: f64) -> bool {
    float_as_exact_i64(f).is_some_and(|fi| fi == i)
}

#[inline]
pub(crate) fn cmp_int_float(i: i64, f: f64) -> Option<std::cmp::Ordering> {
    if f.is_nan() {
        return None;
    }
    if f < -9223372036854775808.0 {
        return Some(std::cmp::Ordering::Greater);
    }
    if f >= 9223372036854775808.0 {
        return Some(std::cmp::Ordering::Less);
    }
    let trunc = f.trunc() as i64;
    match i.cmp(&trunc) {
        std::cmp::Ordering::Equal => 0.0_f64.partial_cmp(&f.fract()),
        ord => Some(ord),
    }
}

impl SetKey {
    pub fn from_value(v: &Value) -> Result<Self, String> {
        match v {
            Value::Int(i) => Ok(SetKey::Int(*i)),
            Value::Float(f) => {
                if f.is_nan() {
                    return Err("Cannot store NaN in a set".to_string());
                }
                let normalized = if *f == 0.0 { 0.0 } else { *f };
                if let Some(as_int) = float_as_exact_i64(normalized) {
                    return Ok(SetKey::Int(as_int));
                }
                Ok(SetKey::FloatBits(normalized.to_bits()))
            }
            Value::Bool(b) => Ok(SetKey::Bool(*b)),
            Value::Str(s) => Ok(SetKey::Str(Rc::clone(s))),
            Value::Bytes(b) => Ok(SetKey::Bytes(Rc::clone(b))),
            Value::Unit => Ok(SetKey::Unit),
            other => Err(format!(
                "Type '{}' is not hashable and cannot be stored in a set",
                other.type_name()
            )),
        }
    }
}

#[derive(Default, Clone)]
pub struct AskaneSet {
    pub items: Vec<Value>,
    pub index: FastMap<SetKey, usize>,
}

impl AskaneSet {
    pub fn contains(&self, v: &Value) -> bool {
        SetKey::from_value(v)
            .ok()
            .is_some_and(|k| self.index.contains_key(&k))
    }

    pub fn insert(&mut self, v: Value) -> Result<bool, String> {
        let key = SetKey::from_value(&v)?;
        if self.index.contains_key(&key) {
            return Ok(false);
        }
        let pos = self.items.len();
        self.items.push(v);
        self.index.insert(key, pos);
        Ok(true)
    }

    pub fn remove(&mut self, v: &Value) -> Result<bool, String> {
        let key = SetKey::from_value(v)?;
        let Some(pos) = self.index.remove(&key) else {
            return Ok(false);
        };
        self.items.swap_remove(pos);
        if pos < self.items.len() {
            let moved_key = SetKey::from_value(&self.items[pos])?;
            self.index.insert(moved_key, pos);
        }
        Ok(true)
    }
}

pub struct StructDef {
    pub ic_id: u64,
    pub name: String,
    pub field_names: Vec<String>,
    pub field_index: FastMap<String, usize>,
    pub field_defaults: Vec<Option<Value>>,
    pub methods: FastMap<String, Value>,
}

pub struct StructInstance {
    pub def: Rc<StructDef>,
    pub fields: RefCell<Vec<Value>>,
}

#[derive(Clone)]
pub struct BoundMethod {
    pub receiver: Value,
    pub func: Value,
}

pub struct ModuleData {
    pub ic_id: u64,
    pub name: String,
    pub exports: Rc<RefCell<FastMap<String, Value>>>,
}

#[derive(Clone)]
pub enum Value {
    Int(i64),
    Float(f64),
    Bool(bool),
    Unit,
    #[allow(dead_code)]
    Vec2(f32, f32),
    Vec3(Rc<[f32; 3]>),
    Vec4(Rc<[f32; 4]>),
    Quat(Rc<[f32; 4]>),
    Mat4(Rc<[f32; 16]>),
    Str(Rc<String>),
    Bytes(Rc<Vec<u8>>),
    Range(Rc<RangeData>),
    Buffer(Rc<RefCell<BufData>>),
    Image(Rc<crate::media::image::MediaImage>),
    Texture(Rc<crate::media::image::TextureData>),
    Sound(Rc<crate::media::audio::sound::SoundData>),
    Closure(Rc<Closure>),
    NativeFn(Rc<NativeFunction>),
    StructDef(Rc<StructDef>),
    Module(Rc<ModuleData>),
    // Keep recursive-container variants contiguous at the tail.
    List(Rc<RefCell<ListVec>>),
    Dict(Rc<RefCell<DictMap>>),
    Set(Rc<RefCell<AskaneSet>>),
    StructInstance(Rc<StructInstance>),
    BoundMethod(Rc<BoundMethod>),
}

// Compile-time guarantee required by Contract E1: Value stays 16 bytes in 100% safe Rust.
const _: () = assert!(std::mem::size_of::<Value>() == 16);

#[inline]
fn is_unique_nested_container(v: &Value) -> bool {
    match v {
        Value::List(rc) => Rc::strong_count(rc) == 1,
        Value::Dict(rc) => Rc::strong_count(rc) == 1,
        Value::Set(rc) => Rc::strong_count(rc) == 1,
        Value::StructInstance(rc) => Rc::strong_count(rc) == 1,
        Value::BoundMethod(rc) => Rc::strong_count(rc) == 1,
        _ => false,
    }
}

#[cold]
#[inline(never)]
fn iterative_drop_drain(seed: &mut Vec<Value>) {
    use std::cell::{Cell, RefCell};
    thread_local! {
        static DROPPING: Cell<bool> = const { Cell::new(false) };
        static WORKLIST: RefCell<Vec<Value>> = const { RefCell::new(Vec::new()) };
    }
    if DROPPING.try_with(|d| d.get()).unwrap_or(false) {
        let _ = WORKLIST.try_with(|w| {
            if let Ok(mut g) = w.try_borrow_mut() {
                for v in seed.drain(..) {
                    if is_unique_nested_container(&v) {
                        g.push(v);
                    }
                }
            }
        });
        return;
    }
    struct DropReset;
    impl Drop for DropReset {
        fn drop(&mut self) {
            let _ = DROPPING.try_with(|d| d.set(false));
        }
    }
    if DROPPING.try_with(|d| d.replace(true)).unwrap_or(true) {
        return;
    }
    let _reset = DropReset;
    let _ = WORKLIST.try_with(|w| {
        if let Ok(mut g) = w.try_borrow_mut() {
            for v in seed.drain(..) {
                if is_unique_nested_container(&v) {
                    g.push(v);
                }
            }
        }
    });

    fn drain_container_into(v: &mut Value, pushed: &mut Vec<Value>) {
        match v {
            Value::List(rc) if Rc::strong_count(rc) == 1 => {
                if let Ok(mut b) = rc.try_borrow_mut() {
                    for item in b.0.drain(..) {
                        if is_unique_nested_container(&item) {
                            pushed.push(item);
                        }
                    }
                }
            }
            Value::Dict(rc) if Rc::strong_count(rc) == 1 => {
                if let Ok(mut b) = rc.try_borrow_mut() {
                    for (_, val) in b.0.drain() {
                        if is_unique_nested_container(&val) {
                            pushed.push(val);
                        }
                    }
                }
            }
            Value::Set(rc) if Rc::strong_count(rc) == 1 => {
                if let Ok(mut b) = rc.try_borrow_mut() {
                    b.index.clear();
                    for item in b.items.drain(..) {
                        if is_unique_nested_container(&item) {
                            pushed.push(item);
                        }
                    }
                }
            }
            Value::StructInstance(rc) if Rc::strong_count(rc) == 1 => {
                if let Ok(mut b) = rc.fields.try_borrow_mut() {
                    for item in b.drain(..) {
                        if is_unique_nested_container(&item) {
                            pushed.push(item);
                        }
                    }
                }
            }
            Value::BoundMethod(rc) if Rc::strong_count(rc) == 1 => {
                if let Some(bm) = Rc::get_mut(rc) {
                    let r = std::mem::replace(&mut bm.receiver, Value::Unit);
                    if is_unique_nested_container(&r) {
                        pushed.push(r);
                    }
                    let f = std::mem::replace(&mut bm.func, Value::Unit);
                    if is_unique_nested_container(&f) {
                        pushed.push(f);
                    }
                }
            }
            _ => {}
        }
    }

    let mut local_batch: Vec<Value> = Vec::new();
    loop {
        let next = WORKLIST
            .try_with(|w| w.try_borrow_mut().ok().and_then(|mut g| g.pop()))
            .ok()
            .flatten();
        let Some(mut item) = next else {
            break;
        };
        drain_container_into(&mut item, &mut local_batch);
        drop(item);
        if !local_batch.is_empty() {
            let _ = WORKLIST.try_with(|w| {
                if let Ok(mut g) = w.try_borrow_mut() {
                    g.append(&mut local_batch);
                }
            });
        }
    }
    let _ = WORKLIST.try_with(|w| {
        if let Ok(mut g) = w.try_borrow_mut() {
            if g.capacity() > 4096 {
                g.shrink_to(256);
            }
        }
    });
}

#[cold]
#[inline(never)]
fn iterative_drop_dict(map: &mut FastMap<String, Value>) {
    let mut seed: Vec<Value> = Vec::new();
    for (_, v) in map.drain() {
        if is_unique_nested_container(&v) {
            seed.push(v);
        }
    }
    if !seed.is_empty() {
        iterative_drop_drain(&mut seed);
    }
}

impl Drop for ListVec {
    #[inline]
    fn drop(&mut self) {
        if !self.0.is_empty() && self.0.iter().any(is_unique_nested_container) {
            iterative_drop_drain(&mut self.0);
        }
    }
}

impl Drop for DictMap {
    #[inline]
    fn drop(&mut self) {
        if !self.0.is_empty() && self.0.values().any(is_unique_nested_container) {
            iterative_drop_dict(&mut self.0);
        }
    }
}

impl Drop for AskaneSet {
    #[inline]
    fn drop(&mut self) {
        if !self.items.is_empty() {
            self.index.clear();
            iterative_drop_drain(&mut self.items);
        }
    }
}

impl Drop for StructInstance {
    #[inline]
    fn drop(&mut self) {
        if let Ok(mut f) = self.fields.try_borrow_mut() {
            if !f.is_empty() {
                iterative_drop_drain(&mut f);
            }
        }
    }
}

impl Drop for BoundMethod {
    #[inline]
    fn drop(&mut self) {
        let mut pair = Vec::with_capacity(2);
        let r = std::mem::replace(&mut self.receiver, Value::Unit);
        if is_unique_nested_container(&r) {
            pair.push(r);
        }
        let f = std::mem::replace(&mut self.func, Value::Unit);
        if is_unique_nested_container(&f) {
            pair.push(f);
        }
        if !pair.is_empty() {
            iterative_drop_drain(&mut pair);
        }
    }
}

impl Value {

    #[inline]
    pub fn from_str(s: impl Into<String>) -> Self {
        Value::Str(Rc::new(s.into()))
    }

    #[inline]
    pub fn range(start: i64, end: i64) -> Self {
        Value::Range(Rc::new(RangeData { start, end }))
    }

    #[inline]
    pub fn native_fn(
        name: &'static str,
        func: fn(&mut VM, &[Value]) -> Result<Value, String>,
    ) -> Self {
        Value::NativeFn(Rc::new(NativeFunction { name, func }))
    }

    #[inline]
    pub fn dict(map: DictMap) -> Self {
        Value::Dict(Rc::new(RefCell::new(map)))
    }

    #[inline]
    pub fn list(items: Vec<Value>) -> Self {
        Value::List(Rc::new(RefCell::new(ListVec(items))))
    }

    #[inline]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    #[inline]
    #[allow(dead_code)]
    pub fn as_range(&self) -> Option<(i64, i64)> {
        match self {
            Value::Range(r) => Some((r.start, r.end)),
            _ => None,
        }
    }

    pub fn is_truthy(&self) -> bool {
        match self {
            Value::Bool(b) => *b,
            Value::Unit => false,
            Value::Int(0) => false,
            Value::Float(f) => *f != 0.0 && !f.is_nan(),
            Value::Vec2(x, y) => *x != 0.0 || *y != 0.0,
            Value::Vec3(v) => v.iter().any(|&c| c != 0.0 && !c.is_nan()),
            Value::Vec4(v) => v.iter().any(|&c| c != 0.0 && !c.is_nan()),
            Value::Quat(_) | Value::Mat4(_) => true,
            Value::Str(s) => !s.is_empty(),
            Value::Bytes(b) => !b.is_empty(),
            Value::List(l) => !l.borrow().is_empty(),
            Value::Dict(d) => !d.borrow().is_empty(),
            Value::Set(s) => !s.borrow().items.is_empty(),
            Value::Range(r) => r.end > r.start,
            Value::Buffer(b) => b.borrow().len > 0,
            _ => true,
        }
    }

    pub fn type_name(&self) -> &str {
        match self {
            Value::Int(_) => "int",
            Value::Float(_) => "float",
            Value::Bool(_) => "bool",
            Value::Vec2(_, _) => "vec2",
            Value::Vec3(_) => "vec3",
            Value::Vec4(_) => "vec4",
            Value::Quat(_) => "quat",
            Value::Mat4(_) => "mat4",
            Value::Str(_) => "str",
            Value::Bytes(_) => "bytes",
            Value::List(_) => "list",
            Value::Dict(_) => "dict",
            Value::Set(_) => "set",
            Value::Range(_) => "range",
            Value::Buffer(_) => "buffer",
            Value::Image(_) => "image",
            Value::Texture(_) => "texture",
            Value::Sound(_) => "sound",
            Value::Unit => "unit",
            Value::Closure(_) | Value::NativeFn(_) | Value::BoundMethod(_) => "fn",
            Value::StructDef(_) => "struct",
            Value::StructInstance(inst) => &inst.def.name,
            Value::Module(_) => "module",
        }
    }

    pub fn as_bytes_cow(&self, ctx: &str) -> Result<Cow<'_, [u8]>, String> {
        match self {
            Value::Bytes(b) => Ok(Cow::Borrowed(b.as_slice())),
            Value::Str(s) => Ok(Cow::Borrowed(s.as_bytes())),
            Value::Buffer(b) => Ok(Cow::Owned(b.borrow().raw.clone())),
            Value::List(l) => {
                let items = l.borrow();
                let mut out = Vec::with_capacity(items.len());
                for item in items.iter() {
                    match item {
                        Value::Int(b) if (0..=255).contains(b) => out.push(*b as u8),
                        _ => {
                            return Err(format!("{} list items must be integers 0..=255", ctx));
                        }
                    }
                }
                Ok(Cow::Owned(out))
            }
            other => Err(format!(
                "{} expects bytes, str, buffer, or byte list, got '{}'",
                ctx,
                other.type_name()
            )),
        }
    }

    pub fn is_same(&self, other: &Value) -> bool {
        match (self, other) {
            (Value::Int(a), Value::Int(b)) => a == b,
            (Value::Float(a), Value::Float(b)) => {
                (a.is_nan() && b.is_nan()) || a.to_bits() == b.to_bits()
            }
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Vec2(x1, y1), Value::Vec2(x2, y2)) => {
                ((x1.is_nan() && x2.is_nan()) || x1.to_bits() == x2.to_bits())
                    && ((y1.is_nan() && y2.is_nan()) || y1.to_bits() == y2.to_bits())
            }
            (Value::Vec3(a), Value::Vec3(b)) => {
                Rc::ptr_eq(a, b) || f32_slice_bits_eq(a.as_slice(), b.as_slice())
            }
            (Value::Vec4(a), Value::Vec4(b)) | (Value::Quat(a), Value::Quat(b)) => {
                Rc::ptr_eq(a, b) || f32_slice_bits_eq(a.as_slice(), b.as_slice())
            }
            (Value::Mat4(a), Value::Mat4(b)) => {
                Rc::ptr_eq(a, b) || f32_slice_bits_eq(a.as_slice(), b.as_slice())
            }
            (Value::Str(a), Value::Str(b)) => Rc::ptr_eq(a, b) || **a == **b,
            (Value::Unit, Value::Unit) => true,
            (Value::Range(a), Value::Range(b)) => a.start == b.start && a.end == b.end,
            (Value::Bytes(a), Value::Bytes(b)) => Rc::ptr_eq(a, b),
            (Value::Buffer(a), Value::Buffer(b)) => Rc::ptr_eq(a, b),
            (Value::Image(a), Value::Image(b)) => Rc::ptr_eq(a, b),
            (Value::Texture(a), Value::Texture(b)) => Rc::ptr_eq(a, b),
            (Value::Sound(a), Value::Sound(b)) => Rc::ptr_eq(a, b),
            (Value::List(a), Value::List(b)) => Rc::ptr_eq(a, b),
            (Value::Dict(a), Value::Dict(b)) => Rc::ptr_eq(a, b),
            (Value::Set(a), Value::Set(b)) => Rc::ptr_eq(a, b),
            (Value::Closure(a), Value::Closure(b)) => Rc::ptr_eq(a, b),
            (Value::NativeFn(a), Value::NativeFn(b)) => {
                a.name == b.name && std::ptr::fn_addr_eq(a.func, b.func)
            }
            (Value::BoundMethod(a), Value::BoundMethod(b)) => {
                a.receiver.is_same(&b.receiver) && a.func.is_same(&b.func)
            }
            (Value::StructDef(a), Value::StructDef(b)) => Rc::ptr_eq(a, b),
            (Value::StructInstance(a), Value::StructInstance(b)) => Rc::ptr_eq(a, b),
            (Value::Module(a), Value::Module(b)) => Rc::ptr_eq(a, b),
            _ => false,
        }
    }

    pub fn repr_string(&self) -> String {
        match self {
            Value::Str(s) => format!("{:?}", s.as_str()),
            Value::Float(v) if v.is_nan() => "NaN".to_string(),
            Value::Float(v) if v.is_infinite() => {
                if v.is_sign_positive() {
                    "inf".to_string()
                } else {
                    "-inf".to_string()
                }
            }
            other => format!("{}", other),
        }
    }

    pub fn equals(&self, other: &Value) -> bool {
        self.equals_inner(other, None).unwrap_or(false)
    }

    pub fn equals_vm(&self, other: &Value, vm: &mut VM) -> Result<bool, String> {
        self.equals_inner(other, Some(vm))
    }

    fn equals_inner(&self, other: &Value, vm: Option<&mut VM>) -> Result<bool, String> {
        let mut budget = 1_000_005usize;
        let mut work_since_check = 0usize;
        let mut visiting: FastMap<(usize, usize), usize> = HashMap::with_hasher(FxBuildHasher);
        let mut memo: FastMap<(usize, usize), bool> = HashMap::with_hasher(FxBuildHasher);
        let mut vm = vm;
        let (eq, _) = self.equals_depth(
            other,
            0,
            &mut budget,
            &mut work_since_check,
            &mut visiting,
            &mut memo,
            &mut vm,
        )?;
        Ok(eq)
    }

    #[allow(clippy::too_many_arguments)]
    fn equals_depth(
        &self,
        other: &Value,
        depth: usize,
        budget: &mut usize,
        work_since_check: &mut usize,
        visiting: &mut FastMap<(usize, usize), usize>,
        memo: &mut FastMap<(usize, usize), bool>,
        vm: &mut Option<&mut VM>,
    ) -> Result<(bool, usize), String> {
        if depth > 256 || *budget == 0 {
            return Ok((false, usize::MAX));
        }
        *budget -= 1;
        *work_since_check += 1;
        if (*work_since_check & 1023) == 0 {
            if let Some(v) = vm.as_deref_mut() {
                v.charge_work(64)?;
            }
        }
        let eq = match (self, other) {
            (Value::Int(a), Value::Int(b)) => a == b,
            (Value::Float(a), Value::Float(b)) => a == b,
            (Value::Int(a), Value::Float(b)) => int_eq_float(*a, *b),
            (Value::Float(a), Value::Int(b)) => int_eq_float(*b, *a),
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Vec2(x1, y1), Value::Vec2(x2, y2)) => x1 == x2 && y1 == y2,
            (Value::Vec3(a), Value::Vec3(b)) => Rc::ptr_eq(a, b) || a.as_slice() == b.as_slice(),
            (Value::Vec4(a), Value::Vec4(b)) | (Value::Quat(a), Value::Quat(b)) => {
                Rc::ptr_eq(a, b) || a.as_slice() == b.as_slice()
            }
            (Value::Mat4(a), Value::Mat4(b)) => Rc::ptr_eq(a, b) || a.as_slice() == b.as_slice(),
            (Value::Str(a), Value::Str(b)) => Rc::ptr_eq(a, b) || **a == **b,
            (Value::Bytes(a), Value::Bytes(b)) => Rc::ptr_eq(a, b) || **a == **b,
            (Value::Buffer(a), Value::Buffer(b)) => Rc::ptr_eq(a, b) || *a.borrow() == *b.borrow(),
            (Value::Image(a), Value::Image(b)) => {
                Rc::ptr_eq(a, b)
                    || (a.width == b.width
                        && a.height == b.height
                        && a.format == b.format
                        && a.color_space == b.color_space
                        && a.digest == b.digest)
            }
            (Value::Texture(a), Value::Texture(b)) => Rc::ptr_eq(a, b) || a.digest == b.digest,
            (Value::Sound(a), Value::Sound(b)) => Rc::ptr_eq(a, b) || a.digest == b.digest,
            (Value::Unit, Value::Unit) => true,
            (Value::List(a), Value::List(b)) => {
                if Rc::ptr_eq(a, b) {
                    return Ok((true, usize::MAX));
                }
                let pa = Rc::as_ptr(a) as usize;
                let pb = Rc::as_ptr(b) as usize;
                let key = if pa <= pb { (pa, pb) } else { (pb, pa) };
                if let Some(&d) = visiting.get(&key) {
                    return Ok((true, d));
                }
                if let Some(&cached) = memo.get(&key) {
                    return Ok((cached, usize::MAX));
                }
                let a_ref = a.borrow();
                let b_ref = b.borrow();
                if a_ref.len() != b_ref.len() {
                    if memo.len() < 100_000 {
                        memo.insert(key, false);
                    }
                    return Ok((false, usize::MAX));
                }
                visiting.insert(key, depth);
                let mut eq = true;
                let mut min_assump = usize::MAX;
                for (x, y) in a_ref.iter().zip(b_ref.iter()) {
                    let (item_eq, item_assump) =
                        x.equals_depth(y, depth + 1, budget, work_since_check, visiting, memo, vm)?;
                    min_assump = min_assump.min(item_assump);
                    if !item_eq {
                        eq = false;
                        break;
                    }
                }
                visiting.remove(&key);
                if (!eq && *budget > 0) || (eq && min_assump >= depth) {
                    if memo.len() < 100_000 {
                        memo.insert(key, eq);
                    }
                }
                return Ok((eq, min_assump));
            }
            (Value::Dict(a), Value::Dict(b)) => {
                if Rc::ptr_eq(a, b) {
                    return Ok((true, usize::MAX));
                }
                let pa = Rc::as_ptr(a) as usize;
                let pb = Rc::as_ptr(b) as usize;
                let key = if pa <= pb { (pa, pb) } else { (pb, pa) };
                if let Some(&d) = visiting.get(&key) {
                    return Ok((true, d));
                }
                if let Some(&cached) = memo.get(&key) {
                    return Ok((cached, usize::MAX));
                }
                let a_ref = a.borrow();
                let b_ref = b.borrow();
                if a_ref.len() != b_ref.len() {
                    if memo.len() < 100_000 {
                        memo.insert(key, false);
                    }
                    return Ok((false, usize::MAX));
                }
                visiting.insert(key, depth);
                let mut eq = true;
                let mut min_assump = usize::MAX;
                for (k, v) in a_ref.iter() {
                    let Some(bv) = b_ref.get(k) else {
                        eq = false;
                        break;
                    };
                    let (item_eq, item_assump) = v.equals_depth(
                        bv,
                        depth + 1,
                        budget,
                        work_since_check,
                        visiting,
                        memo,
                        vm,
                    )?;
                    min_assump = min_assump.min(item_assump);
                    if !item_eq {
                        eq = false;
                        break;
                    }
                }
                visiting.remove(&key);
                if (!eq && *budget > 0) || (eq && min_assump >= depth) {
                    if memo.len() < 100_000 {
                        memo.insert(key, eq);
                    }
                }
                return Ok((eq, min_assump));
            }
            (Value::Closure(a), Value::Closure(b)) => Rc::ptr_eq(a, b),
            (Value::NativeFn(a), Value::NativeFn(b)) => std::ptr::fn_addr_eq(a.func, b.func),
            (Value::BoundMethod(a), Value::BoundMethod(b)) => {
                if Rc::ptr_eq(a, b) {
                    return Ok((true, usize::MAX));
                }
                let (req, rd) = a.receiver.equals_depth(
                    &b.receiver,
                    depth + 1,
                    budget,
                    work_since_check,
                    visiting,
                    memo,
                    vm,
                )?;
                if !req {
                    return Ok((false, usize::MAX));
                }
                let (feq, fd) = a.func.equals_depth(
                    &b.func,
                    depth + 1,
                    budget,
                    work_since_check,
                    visiting,
                    memo,
                    vm,
                )?;
                return Ok((feq, rd.min(fd)));
            }
            (Value::StructDef(a), Value::StructDef(b)) => Rc::ptr_eq(a, b),
            (Value::StructInstance(a), Value::StructInstance(b)) => {
                if Rc::ptr_eq(a, b) {
                    return Ok((true, usize::MAX));
                }
                if !Rc::ptr_eq(&a.def, &b.def) {
                    return Ok((false, usize::MAX));
                }
                let pa = Rc::as_ptr(a) as usize;
                let pb = Rc::as_ptr(b) as usize;
                let key = if pa <= pb { (pa, pb) } else { (pb, pa) };
                if let Some(&d) = visiting.get(&key) {
                    return Ok((true, d));
                }
                if let Some(&cached) = memo.get(&key) {
                    return Ok((cached, usize::MAX));
                }
                let a_fields = a.fields.borrow();
                let b_fields = b.fields.borrow();
                if a_fields.len() != b_fields.len() {
                    if memo.len() < 100_000 {
                        memo.insert(key, false);
                    }
                    return Ok((false, usize::MAX));
                }
                visiting.insert(key, depth);
                let mut eq = true;
                let mut min_assump = usize::MAX;
                for (x, y) in a_fields.iter().zip(b_fields.iter()) {
                    let (item_eq, item_assump) =
                        x.equals_depth(y, depth + 1, budget, work_since_check, visiting, memo, vm)?;
                    min_assump = min_assump.min(item_assump);
                    if !item_eq {
                        eq = false;
                        break;
                    }
                }
                visiting.remove(&key);
                if (!eq && *budget > 0) || (eq && min_assump >= depth) {
                    if memo.len() < 100_000 {
                        memo.insert(key, eq);
                    }
                }
                return Ok((eq, min_assump));
            }
            (Value::Set(a), Value::Set(b)) => {
                if Rc::ptr_eq(a, b) {
                    return Ok((true, usize::MAX));
                }
                let a_ref = a.borrow();
                let b_ref = b.borrow();
                a_ref.items.len() == b_ref.items.len()
                    && a_ref.index.keys().all(|k| b_ref.index.contains_key(k))
            }
            (Value::Range(a), Value::Range(b)) => a.start == b.start && a.end == b.end,
            (Value::Module(a), Value::Module(b)) => Rc::ptr_eq(&a.exports, &b.exports),
            _ => false,
        };
        Ok((eq, usize::MAX))
    }
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self)
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut seen = HashSet::new();
        let mut budget = FmtBudget {
            steps: 0,
            approx_bytes: 0,
        };
        self.fmt_with_seen(f, &mut seen, &mut budget)
    }
}

struct FmtBudget {
    steps: usize,
    approx_bytes: usize,
}

impl FmtBudget {
    const MAX_STEPS: usize = 500_000;
    const MAX_BYTES: usize = 16 * 1024 * 1024;

    fn exhausted(&self) -> bool {
        self.steps >= Self::MAX_STEPS || self.approx_bytes >= Self::MAX_BYTES
    }

    fn consume(&mut self, bytes: usize) {
        self.steps = self.steps.saturating_add(1);
        self.approx_bytes = self.approx_bytes.saturating_add(bytes);
    }
}

impl Value {
    fn fmt_with_seen(
        &self,
        f: &mut fmt::Formatter<'_>,
        seen: &mut HashSet<usize>,
        budget: &mut FmtBudget,
    ) -> fmt::Result {
        if budget.exhausted() {
            return write!(f, "...");
        }
        if seen.len() >= 64 {
            return write!(f, "<depth limit>");
        }
        match self {
            Value::Int(v) => {
                budget.consume(8);
                write!(f, "{}", v)
            }
            Value::Float(v) => {
                budget.consume(8);
                if v.fract() == 0.0 {
                    write!(f, "{:.1}", v)
                } else {
                    write!(f, "{}", v)
                }
            }
            Value::Vec2(x, y) => {
                budget.consume(16);
                write!(f, "vec2({}, {})", x, y)
            }
            Value::Vec3(v) => {
                budget.consume(24);
                write!(f, "vec3({}, {}, {})", v[0], v[1], v[2])
            }
            Value::Vec4(v) => {
                budget.consume(32);
                write!(f, "vec4({}, {}, {}, {})", v[0], v[1], v[2], v[3])
            }
            Value::Quat(q) => {
                budget.consume(32);
                write!(f, "quat({}, {}, {}, {})", q[0], q[1], q[2], q[3])
            }
            Value::Mat4(m) => {
                budget.consume(64);
                write!(f, "mat4({:?})", m.as_slice())
            }
            Value::Bool(b) => {
                budget.consume(5);
                write!(f, "{}", b)
            }
            Value::Str(s) => {
                budget.consume(s.len());
                write!(f, "{}", s)
            }
            Value::Bytes(b) => {
                budget.consume(b.len().saturating_add(3));
                write!(f, "b\"")?;
                for &byte in b.iter() {
                    if budget.exhausted() {
                        write!(f, "...")?;
                        break;
                    }
                    match byte {
                        b'\n' => write!(f, "\\n")?,
                        b'\r' => write!(f, "\\r")?,
                        b'\t' => write!(f, "\\t")?,
                        b'\\' => write!(f, "\\\\")?,
                        b'"' => write!(f, "\\\"")?,
                        0 => write!(f, "\\0")?,
                        0x20..=0x7E => write!(f, "{}", byte as char)?,
                        other => write!(f, "\\x{:02x}", other)?,
                    }
                    budget.consume(1);
                }
                write!(f, "\"")
            }
            Value::Buffer(b) => {
                let buf = b.borrow();
                budget.consume(24);
                write!(f, "<buffer {}[{}]>", buf.elem.name(), buf.len)
            }
            Value::Image(im) => {
                budget.consume(40);
                write!(
                    f,
                    "<image {}x{} {} {}>",
                    im.width,
                    im.height,
                    im.format.name(),
                    im.color_space.name()
                )
            }
            Value::Texture(tex) => {
                budget.consume(48);
                write!(
                    f,
                    "<texture {}x{} {} {}/{}>",
                    tex.image.width,
                    tex.image.height,
                    tex.image.format.name(),
                    tex.wrap_u.name(),
                    tex.filter.name()
                )
            }
            Value::Sound(snd) => {
                budget.consume(40);
                write!(
                    f,
                    "<sound {}f {}ms {}>",
                    snd.frames,
                    snd.duration_ms(),
                    snd.digest.short_hex()
                )
            }
            Value::Unit => {
                budget.consume(4);
                write!(f, "unit")
            }
            Value::List(items) => {
                let ptr = Rc::as_ptr(items) as usize;
                if !seen.insert(ptr) {
                    return write!(f, "[...]");
                }
                budget.consume(2);
                let list = items.borrow();
                write!(f, "[")?;
                for (i, item) in list.iter().enumerate() {
                    if budget.exhausted() {
                        if i > 0 {
                            write!(f, ", ")?;
                        }
                        write!(f, "...")?;
                        break;
                    }
                    if i > 0 {
                        budget.approx_bytes = budget.approx_bytes.saturating_add(2);
                        write!(f, ", ")?;
                    }
                    match item {
                        Value::Str(s) => {
                            budget.consume(s.len() + 2);
                            write!(f, "{:?}", s.as_str())?;
                        }
                        other => other.fmt_with_seen(f, seen, budget)?,
                    }
                }
                seen.remove(&ptr);
                write!(f, "]")
            }
            Value::Closure(c) => {
                budget.consume(c.proto.name.len() + 6);
                write!(f, "<fn {}>", c.proto.name)
            }
            Value::NativeFn(n) => {
                budget.consume(n.name.len() + 13);
                write!(f, "<native fn {}>", n.name)
            }
            Value::BoundMethod(m) => {
                budget.consume(14);
                write!(f, "<bound method ")?;
                m.func.fmt_with_seen(f, seen, budget)?;
                write!(f, ">")
            }
            Value::StructDef(def) => {
                budget.consume(def.name.len() + 10);
                write!(f, "<struct {}>", def.name)
            }
            Value::StructInstance(inst) => {
                let ptr = Rc::as_ptr(inst) as usize;
                if !seen.insert(ptr) {
                    return write!(f, "{} {{...}}", inst.def.name);
                }
                budget.consume(inst.def.name.len() + 4);
                let vals = inst.fields.borrow();
                write!(f, "{} {{", inst.def.name)?;
                for (i, (name, val)) in inst.def.field_names.iter().zip(vals.iter()).enumerate() {
                    if budget.exhausted() {
                        if i > 0 {
                            write!(f, ", ")?;
                        }
                        write!(f, "...")?;
                        break;
                    }
                    if i > 0 {
                        budget.approx_bytes = budget.approx_bytes.saturating_add(2);
                        write!(f, ", ")?;
                    } else {
                        write!(f, " ")?;
                    }
                    budget.consume(name.len() + 2);
                    write!(f, "{}: ", name)?;
                    match val {
                        Value::Str(s) => {
                            budget.consume(s.len() + 2);
                            write!(f, "{:?}", s.as_str())?;
                        }
                        other => other.fmt_with_seen(f, seen, budget)?,
                    }
                }
                if !inst.def.field_names.is_empty() {
                    write!(f, " ")?;
                }
                seen.remove(&ptr);
                write!(f, "}}")
            }
            Value::Set(s) => {
                budget.consume(6);
                let set = s.borrow();
                write!(f, "set([")?;
                for (i, item) in set.items.iter().enumerate() {
                    if budget.exhausted() {
                        if i > 0 {
                            write!(f, ", ")?;
                        }
                        write!(f, "...")?;
                        break;
                    }
                    if i > 0 {
                        budget.approx_bytes = budget.approx_bytes.saturating_add(2);
                        write!(f, ", ")?;
                    }
                    match item {
                        Value::Str(st) => {
                            budget.consume(st.len() + 2);
                            write!(f, "{:?}", st.as_str())?;
                        }
                        other => other.fmt_with_seen(f, seen, budget)?,
                    }
                }
                write!(f, "])")
            }
            Value::Dict(d) => {
                let ptr = Rc::as_ptr(d) as usize;
                if !seen.insert(ptr) {
                    return write!(f, "#{{...}}");
                }
                budget.consume(3);
                let map = d.borrow();
                let mut entries: Vec<(&String, &Value)> = map.iter().collect();
                entries.sort_by(|a, b| a.0.cmp(b.0));
                write!(f, "#{{")?;
                for (i, (k, v)) in entries.into_iter().enumerate() {
                    if budget.exhausted() {
                        if i > 0 {
                            write!(f, ", ")?;
                        }
                        write!(f, "...")?;
                        break;
                    }
                    if i > 0 {
                        budget.approx_bytes = budget.approx_bytes.saturating_add(2);
                        write!(f, ", ")?;
                    }
                    match v {
                        Value::Str(s) => {
                            budget.consume(k.len() + s.len() + 6);
                            write!(f, "{:?}: {:?}", k, s.as_str())?;
                        }
                        other => {
                            budget.approx_bytes = budget.approx_bytes.saturating_add(k.len() + 4);
                            write!(f, "{:?}: ", k)?;
                            other.fmt_with_seen(f, seen, budget)?;
                        }
                    }
                }
                seen.remove(&ptr);
                write!(f, "}}")
            }
            Value::Module(m) => {
                budget.consume(m.name.len() + 10);
                write!(f, "<module {}>", m.name)
            }
            Value::Range(r) => {
                budget.consume(20);
                write!(f, "range({}, {})", r.start, r.end)
            }
        }
    }
}
