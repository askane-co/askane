use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::modules::build_module;
use crate::value::{FastMap, FxBuildHasher, new_dict_with_capacity, Value};
use crate::vm::VM;

pub fn module() -> Value {
    build_module(
        "json",
        &[("parse", json_parse), ("stringify", json_stringify)],
        &[],
    )
}

fn json_parse(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("json.parse() expects 1 argument (json_str)".to_string());
    }
    let raw = match &args[0] {
        Value::Str(s) => s.as_str(),
        other => {
            return Err(format!(
                "json.parse() expects a string, got '{}'",
                other.type_name()
            ));
        }
    };
    if raw.len() > 32 * 1024 * 1024 {
        return Err("json.parse(): input exceeds 32 MiB limit".to_string());
    }
    vm.charge_work((raw.len() as u64) / 32 + 1)?;
    let budget = vm.budget_core().as_ref();
    let deadline = || vm.check_timeout();
    let mut parser = JsonParser::with_limits_and_budget(
        raw,
        4_000_000,
        MAX_JSON_DEPTH,
        32 * 1024 * 1024,
        Some(&deadline),
        Some(budget),
    );
    let val = parser.parse_value()?;
    parser.flush_pending_alloc()?;
    parser.skip_ws();
    if !parser.is_eof() {
        return Err("json.parse(): trailing characters after JSON value".to_string());
    }
    Ok(val)
}

fn json_stringify(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.is_empty() || args.len() > 2 {
        return Err("json.stringify() expects 1 or 2 arguments (value, [pretty])".to_string());
    }
    let indent_step: usize = match args.get(1) {
        None | Some(Value::Unit) | Some(Value::Bool(false)) => 0,
        Some(Value::Bool(true)) => 2,
        Some(Value::Int(n)) if *n >= 0 && *n <= 8 => *n as usize,
        Some(other) => {
            return Err(format!(
                "json.stringify() pretty argument must be bool or int 0..=8, got '{}'",
                other.type_name()
            ));
        }
    };
    let mut out = String::with_capacity(64);
    let mut seen = HashSet::new();
    let mut charged = 0usize;
    let mut steps = 0usize;
    stringify_value(
        vm,
        &args[0],
        &mut out,
        &mut seen,
        &mut charged,
        &mut steps,
        indent_step,
        0,
    )?;
    let rem = out.len().saturating_sub(charged);
    if rem > 0 {
        vm.charge_alloc(rem)?;
    }
    Ok(Value::from_str(out))
}

#[allow(clippy::too_many_arguments)]
fn stringify_value(
    vm: &mut VM,
    val: &Value,
    out: &mut String,
    seen: &mut HashSet<usize>,
    charged: &mut usize,
    steps: &mut usize,
    indent_step: usize,
    depth: usize,
) -> Result<(), String> {
    if seen.len() >= 64 {
        return Err("json.stringify(): maximum nesting depth exceeded".to_string());
    }
    if out.len() > 32 * 1024 * 1024 {
        return Err("json.stringify(): output size limit exceeded".to_string());
    }
    *steps += 1;
    if (*steps & 1023) == 0 {
        vm.check_timeout()?;
        vm.charge_work(128)?;
    }
    let delta = out.len().saturating_sub(*charged);
    if delta >= 4096 {
        vm.charge_alloc(delta)?;
        *charged = out.len();
    }
    let push_indent = |buf: &mut String, spaces: usize| {
        for _ in 0..spaces {
            buf.push(' ');
        }
    };
    match val {
        Value::Unit => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Int(i) => out.push_str(&i.to_string()),
        Value::Float(f) => {
            if f.is_finite() {
                out.push_str(&f.to_string());
            } else {
                out.push_str("null");
            }
        }
        Value::Vec2(x, y) => {
            stringify_f32_slice(&[*x, *y], out);
        }
        Value::Vec3(v) => stringify_f32_slice(v.as_slice(), out),
        Value::Vec4(v) | Value::Quat(v) => stringify_f32_slice(v.as_slice(), out),
        Value::Mat4(m) => stringify_f32_slice(m.as_slice(), out),
        Value::Str(s) => write_json_string(s, out),
        Value::List(list) => {
            let ptr = Rc::as_ptr(list) as usize;
            if !seen.insert(ptr) {
                return Err("json.stringify(): circular reference in list".to_string());
            }
            let items = list.borrow();
            if items.is_empty() {
                out.push_str("[]");
            } else {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    if indent_step > 0 {
                        out.push('\n');
                        push_indent(out, (depth + 1) * indent_step);
                    }
                    if let Err(e) = stringify_value(
                        vm,
                        item,
                        out,
                        seen,
                        charged,
                        steps,
                        indent_step,
                        depth + 1,
                    ) {
                        seen.remove(&ptr);
                        return Err(e);
                    }
                }
                if indent_step > 0 {
                    out.push('\n');
                    push_indent(out, depth * indent_step);
                }
                out.push(']');
            }
            seen.remove(&ptr);
        }
        Value::Dict(dict) => {
            let ptr = Rc::as_ptr(dict) as usize;
            if !seen.insert(ptr) {
                return Err("json.stringify(): circular reference in dict".to_string());
            }
            let map = dict.borrow();
            if map.is_empty() {
                out.push_str("{}");
            } else {
                out.push('{');
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                for (i, k) in keys.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    if indent_step > 0 {
                        out.push('\n');
                        push_indent(out, (depth + 1) * indent_step);
                    }
                    write_json_string(k, out);
                    if indent_step > 0 {
                        out.push_str(": ");
                    } else {
                        out.push(':');
                    }
                    if let Err(e) = stringify_value(
                        vm,
                        &map[*k],
                        out,
                        seen,
                        charged,
                        steps,
                        indent_step,
                        depth + 1,
                    ) {
                        seen.remove(&ptr);
                        return Err(e);
                    }
                }
                if indent_step > 0 {
                    out.push('\n');
                    push_indent(out, depth * indent_step);
                }
                out.push('}');
            }
            seen.remove(&ptr);
        }
        Value::StructInstance(inst) => {
            let ptr = Rc::as_ptr(inst) as usize;
            if !seen.insert(ptr) {
                return Err("json.stringify(): circular reference in struct".to_string());
            }
            let vals = inst.fields.borrow();
            if inst.def.field_names.is_empty() {
                out.push_str("{}");
            } else {
                out.push('{');
                for (i, (k, v)) in inst.def.field_names.iter().zip(vals.iter()).enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    if indent_step > 0 {
                        out.push('\n');
                        push_indent(out, (depth + 1) * indent_step);
                    }
                    write_json_string(k, out);
                    if indent_step > 0 {
                        out.push_str(": ");
                    } else {
                        out.push(':');
                    }
                    if let Err(e) = stringify_value(
                        vm,
                        v,
                        out,
                        seen,
                        charged,
                        steps,
                        indent_step,
                        depth + 1,
                    ) {
                        seen.remove(&ptr);
                        return Err(e);
                    }
                }
                if indent_step > 0 {
                    out.push('\n');
                    push_indent(out, depth * indent_step);
                }
                out.push('}');
            }
            seen.remove(&ptr);
        }
        other => {
            return Err(format!(
                "E_TYPE: json.stringify() cannot serialize type '{}'",
                other.type_name()
            ));
        }
    }
    Ok(())
}

fn stringify_f32_slice(vals: &[f32], out: &mut String) {
    out.push('[');
    for (i, &f) in vals.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        if f.is_finite() {
            out.push_str(&f.to_string());
        } else {
            out.push_str("null");
        }
    }
    out.push(']');
}

fn write_json_string(s: &str, out: &mut String) {
    out.push('"');
    let bytes = s.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' || b == b'\\' || b < 0x20 {
            if i > start {
                out.push_str(&s[start..i]);
            }
            match b {
                b'"' => out.push_str("\\\""),
                b'\\' => out.push_str("\\\\"),
                b'\n' => out.push_str("\\n"),
                b'\r' => out.push_str("\\r"),
                b'\t' => out.push_str("\\t"),
                c => {
                    out.push_str(&format!("\\u{:04x}", c as u32));
                }
            }
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        out.push_str(&s[start..]);
    }
    out.push('"');
}

const MAX_JSON_DEPTH: usize = 128;

pub(crate) fn parse_limited(
    raw: &str,
    max_nodes: usize,
    max_depth: usize,
    max_scalar_bytes: usize,
    deadline: Option<&dyn Fn() -> Result<(), String>>,
) -> Result<Value, String> {
    let mut parser = JsonParser::with_limits(raw, max_nodes, max_depth, max_scalar_bytes, deadline);
    let val = parser.parse_value()?;
    parser.skip_ws();
    if !parser.is_eof() {
        return Err("E_ASSET_JSON: trailing characters after JSON value".to_string());
    }
    Ok(val)
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
    max_depth: usize,
    nodes: usize,
    max_nodes: usize,
    max_scalar_bytes: usize,
    deadline: Option<&'a dyn Fn() -> Result<(), String>>,
    budget: Option<&'a crate::budget::BudgetCore>,
    pending_alloc: usize,
    intern_cache: FastMap<&'a str, Rc<String>>,
}

impl<'a> JsonParser<'a> {
    fn with_limits(
        input: &'a str,
        max_nodes: usize,
        max_depth: usize,
        max_scalar_bytes: usize,
        deadline: Option<&'a dyn Fn() -> Result<(), String>>,
    ) -> Self {
        Self::with_limits_and_budget(input, max_nodes, max_depth, max_scalar_bytes, deadline, None)
    }

    fn with_limits_and_budget(
        input: &'a str,
        max_nodes: usize,
        max_depth: usize,
        max_scalar_bytes: usize,
        deadline: Option<&'a dyn Fn() -> Result<(), String>>,
        budget: Option<&'a crate::budget::BudgetCore>,
    ) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
            depth: 0,
            max_depth,
            nodes: 0,
            max_nodes,
            max_scalar_bytes,
            deadline,
            budget,
            pending_alloc: 0,
            intern_cache: HashMap::with_hasher(FxBuildHasher),
        }
    }

    #[inline(always)]
    fn charge_alloc(&mut self, bytes: usize) -> Result<(), String> {
        if self.budget.is_some() {
            self.pending_alloc = self.pending_alloc.saturating_add(bytes);
            if self.pending_alloc >= 4096 {
                return self.flush_pending_alloc();
            }
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn flush_pending_alloc(&mut self) -> Result<(), String> {
        if let Some(b) = self.budget {
            if self.pending_alloc > 0 {
                let amt = self.pending_alloc as u64;
                self.pending_alloc = 0;
                b.charge_alloc(amt)?;
            }
        }
        Ok(())
    }

    #[inline(always)]
    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    #[inline(always)]
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    #[inline]
    fn skip_ws(&mut self) {
        let b = self.bytes;
        while self.pos < b.len() && matches!(b[self.pos], b' ' | b'\t' | b'\n' | b'\r') {
            self.pos += 1;
        }
    }

    #[inline]
    fn intern_str(&mut self, s: Cow<'a, str>) -> Rc<String> {
        match s {
            Cow::Borrowed(slice) => {
                if slice.len() <= 48 {
                    if let Some(cached) = self.intern_cache.get(slice) {
                        return Rc::clone(cached);
                    }
                    let rc = Rc::new(slice.to_string());
                    if self.intern_cache.len() < 512 {
                        self.intern_cache.insert(slice, Rc::clone(&rc));
                    }
                    rc
                } else {
                    Rc::new(slice.to_string())
                }
            }
            Cow::Owned(owned) => Rc::new(owned),
        }
    }

    fn parse_value(&mut self) -> Result<Value, String> {
        self.nodes += 1;
        if self.nodes > self.max_nodes {
            return Err(format!(
                "E_ASSET_JSON: maximum JSON node count ({}) exceeded",
                self.max_nodes
            ));
        }
        self.charge_alloc(std::mem::size_of::<Value>())?;
        if (self.nodes & 4095) == 0 {
            if let Some(check) = self.deadline {
                check()?;
            }
        }
        self.depth += 1;
        if self.depth > self.max_depth {
            return Err(format!(
                "E_ASSET_JSON: maximum nesting depth ({}) exceeded",
                self.max_depth
            ));
        }
        self.skip_ws();
        let b = self
            .peek()
            .ok_or_else(|| "json.parse(): unexpected end of input".to_string())?;
        let res = match b {
            b'n' => self.parse_null(),
            b't' | b'f' => self.parse_bool(),
            b'"' => {
                let s = self.parse_string_cow()?;
                if s.len() > self.max_scalar_bytes {
                    return Err(format!(
                        "E_ASSET_JSON: string value ({} bytes) exceeds {} byte limit",
                        s.len(),
                        self.max_scalar_bytes
                    ));
                }
                self.charge_alloc(s.len())?;
                Ok(Value::Str(self.intern_str(s)))
            }
            b'[' => self.parse_array(),
            b'{' => self.parse_object(),
            b'-' | b'0'..=b'9' => self.parse_number(),
            other => Err(format!(
                "json.parse(): unexpected byte '{}' at pos {}",
                other as char, self.pos
            )),
        };
        self.depth -= 1;
        res
    }

    fn parse_null(&mut self) -> Result<Value, String> {
        if self.bytes[self.pos..].starts_with(b"null") {
            self.pos += 4;
            Ok(Value::Unit)
        } else {
            Err("json.parse(): invalid literal".to_string())
        }
    }

    fn parse_bool(&mut self) -> Result<Value, String> {
        if self.bytes[self.pos..].starts_with(b"true") {
            self.pos += 4;
            Ok(Value::Bool(true))
        } else if self.bytes[self.pos..].starts_with(b"false") {
            self.pos += 5;
            Ok(Value::Bool(false))
        } else {
            Err("json.parse(): invalid boolean literal".to_string())
        }
    }

    fn parse_number(&mut self) -> Result<Value, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
            }
            Some(b'1'..=b'9') => {
                while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                    self.pos += 1;
                }
            }
            _ => return Err("json.parse(): invalid number".to_string()),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            let digits = self.pos;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
            if self.pos == digits {
                return Err("json.parse(): missing fraction digits".to_string());
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let digits = self.pos;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
            if self.pos == digits {
                return Err("json.parse(): missing exponent digits".to_string());
            }
        }
        let raw_num = &self.bytes[start..self.pos];
        if !is_float && raw_num.len() <= 18 {
            // Fast path for exact signed small/medium integers without std float/decimal parse overhead.
            let (neg, digits) = if raw_num[0] == b'-' {
                (true, &raw_num[1..])
            } else {
                (false, raw_num)
            };
            let mut acc: i64 = 0;
            for &d in digits {
                acc = acc * 10 + ((d - b'0') as i64);
            }
            return Ok(Value::Int(if neg { -acc } else { acc }));
        }
        let slice = std::str::from_utf8(raw_num)
            .map_err(|_| "json.parse(): invalid utf8 in number".to_string())?;
        if is_float {
            let f: f64 = slice
                .parse()
                .map_err(|_| format!("json.parse(): invalid float '{}'", slice))?;
            if !f.is_finite() {
                return Err("json.parse(): number out of range".to_string());
            }
            Ok(Value::Float(f))
        } else {
            let i: i64 = slice
                .parse()
                .map_err(|_| format!("json.parse(): invalid int '{}'", slice))?;
            Ok(Value::Int(i))
        }
    }

    fn parse_string_cow(&mut self) -> Result<Cow<'a, str>, String> {
        self.pos += 1; // skip '"'
        let start = self.pos;
        let bytes = self.bytes;
        let mut i = start;
        let mut has_non_ascii = false;
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'"' {
                self.pos = i + 1;
                let s = if has_non_ascii {
                    std::str::from_utf8(&bytes[start..i])
                        .map_err(|_| "json.parse(): invalid UTF-8".to_string())?
                } else {
                    std::str::from_utf8(&bytes[start..i]).unwrap()
                };
                return Ok(Cow::Borrowed(s));
            }
            if b == b'\\' {
                break;
            }
            if b < 0x20 {
                return Err("json.parse(): unescaped control character".to_string());
            }
            if b >= 0x80 {
                has_non_ascii = true;
            }
            i += 1;
        }
        if i >= bytes.len() {
            return Err("json.parse(): unterminated string".to_string());
        }

        // Slow escape path: start with validated prefix up to backslash.
        let prefix = std::str::from_utf8(&bytes[start..i])
            .map_err(|_| "json.parse(): invalid UTF-8".to_string())?;
        let mut out = String::with_capacity(prefix.len() + 16);
        out.push_str(prefix);
        self.pos = i;

        while !self.is_eof() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            if b == b'"' {
                return Ok(Cow::Owned(out));
            }
            if b == b'\\' {
                if self.is_eof() {
                    return Err("json.parse(): unterminated escape".to_string());
                }
                let esc = self.bytes[self.pos];
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\x08'),
                    b'f' => out.push('\x0c'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        if self.pos + 4 > self.bytes.len() {
                            return Err("json.parse(): invalid \\u escape".to_string());
                        }
                        let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
                            .map_err(|_| "json.parse(): invalid \\u escape".to_string())?;
                        let code = u32::from_str_radix(hex, 16)
                            .map_err(|_| "json.parse(): invalid \\u hex".to_string())?;
                        self.pos += 4;
                        if (0xD800..=0xDBFF).contains(&code)
                            && self.pos + 6 <= self.bytes.len()
                            && self.bytes[self.pos] == b'\\'
                            && self.bytes[self.pos + 1] == b'u'
                        {
                            let low_hex =
                                std::str::from_utf8(&self.bytes[self.pos + 2..self.pos + 6])
                                    .map_err(|_| "json.parse(): invalid \\u escape".to_string())?;
                            let low = u32::from_str_radix(low_hex, 16)
                                .map_err(|_| "json.parse(): invalid \\u hex".to_string())?;
                            if (0xDC00..=0xDFFF).contains(&low) {
                                let combined = 0x10000 + (((code - 0xD800) << 10) | (low - 0xDC00));
                                out.push(char::from_u32(combined).unwrap_or('\u{FFFD}'));
                                self.pos += 6;
                            } else {
                                out.push('\u{FFFD}');
                            }
                        } else {
                            out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                        }
                    }
                    other => {
                        return Err(format!(
                            "json.parse(): unknown escape '\\{}'",
                            other as char
                        ));
                    }
                }
            } else if b < 0x20 {
                return Err("json.parse(): unescaped control character".to_string());
            } else if b < 0x80 {
                out.push(b as char);
            } else {
                let char_start = self.pos - 1;
                let max_end = (char_start + 4).min(self.bytes.len());
                let ch_len = if (b & 0xE0) == 0xC0 {
                    2
                } else if (b & 0xF0) == 0xE0 {
                    3
                } else if (b & 0xF8) == 0xF0 {
                    4
                } else {
                    return Err("json.parse(): invalid UTF-8".to_string());
                };
                if char_start + ch_len > max_end {
                    return Err("json.parse(): invalid UTF-8".to_string());
                }
                let seg = std::str::from_utf8(&self.bytes[char_start..char_start + ch_len])
                    .map_err(|_| "json.parse(): invalid UTF-8".to_string())?;
                out.push_str(seg);
                self.pos = char_start + ch_len;
            }
        }
        Err("json.parse(): unterminated string".to_string())
    }

    fn parse_array(&mut self) -> Result<Value, String> {
        self.pos += 1; // skip '['
        let mut items = Vec::with_capacity(8);
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Value::list(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err("json.parse(): expected ',' or ']' in array".to_string()),
            }
        }
        Ok(Value::list(items))
    }

    fn parse_object(&mut self) -> Result<Value, String> {
        self.pos += 1; // skip '{'
        let mut map = new_dict_with_capacity(4);
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Value::dict(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err("json.parse(): expected string key in object".to_string());
            }
            let key = self.parse_string_cow()?.into_owned();
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err("json.parse(): expected ':' after object key".to_string());
            }
            self.pos += 1;
            let val = self.parse_value()?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err("json.parse(): expected ',' or '}' in object".to_string()),
            }
        }
        Ok(Value::dict(map))
    }
}
