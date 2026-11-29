use std::cell::RefCell;
use std::rc::Rc;

use crate::modules::build_module;
use crate::value::{Value, new_dict_with_capacity};
use crate::vm::VM;

pub fn module() -> Value {
    build_module(
        "csv",
        &[
            ("parse", csv_parse),
            ("parse_dicts", csv_parse_dicts),
            ("stringify", csv_stringify),
        ],
        &[],
    )
}

fn get_delimiter(arg: Option<&Value>, fn_name: &str) -> Result<char, String> {
    match arg {
        None => Ok(','),
        Some(Value::Str(s)) => {
            let mut chars = s.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) if c != '\n' && c != '\r' && c != '"' => Ok(c),
                _ => Err(format!(
                    "csv.{}() delimiter must be a single character",
                    fn_name
                )),
            }
        }
        Some(other) => Err(format!(
            "csv.{}() delimiter must be a string, got '{}'",
            fn_name,
            other.type_name()
        )),
    }
}

fn parse_csv_rows(vm: &mut VM, text: &str, delim: char) -> Result<Vec<Vec<String>>, String> {
    if text.len() > 32 * 1024 * 1024 {
        return Err("csv: input exceeds 32 MiB limit".to_string());
    }
    vm.charge_work((text.len() as u64) / 32 + 1)?;
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut at_field_start = true;
    let mut chars = text.chars().peekable();
    let mut pending_alloc = 0usize;
    let mut steps = 0usize;

    while let Some(c) = chars.next() {
        steps += 1;
        if (steps & 4095) == 0 {
            vm.check_timeout()?;
        }
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
        } else if at_field_start && c == '"' {
            in_quotes = true;
            at_field_start = false;
        } else if c == delim {
            pending_alloc = pending_alloc.saturating_add(field.len() + 40);
            if pending_alloc >= 4096 {
                vm.charge_alloc(pending_alloc)?;
                pending_alloc = 0;
            }
            row.push(std::mem::take(&mut field));
            at_field_start = true;
        } else if c == '\r' || c == '\n' {
            if c == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            pending_alloc = pending_alloc.saturating_add(field.len() + 64);
            if pending_alloc >= 4096 {
                vm.charge_alloc(pending_alloc)?;
                pending_alloc = 0;
            }
            row.push(std::mem::take(&mut field));
            rows.push(std::mem::take(&mut row));
            at_field_start = true;
        } else {
            field.push(c);
            at_field_start = false;
        }
    }
    if in_quotes {
        return Err("csv: unterminated quoted field".to_string());
    }
    if !at_field_start || !row.is_empty() {
        pending_alloc = pending_alloc.saturating_add(field.len() + 64);
        row.push(field);
        rows.push(row);
    }
    if pending_alloc > 0 {
        vm.charge_alloc(pending_alloc)?;
    }
    Ok(rows)
}

fn csv_parse(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.is_empty() || args.len() > 2 {
        return Err("csv.parse() expects (text, [delimiter])".to_string());
    }
    let text = match &args[0] {
        Value::Str(s) => s.as_str(),
        other => {
            return Err(format!(
                "csv.parse() expects a string, got '{}'",
                other.type_name()
            ));
        }
    };
    let delim = get_delimiter(args.get(1), "parse")?;
    let rows = parse_csv_rows(vm, text, delim)?;
    let out: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let cells = r.into_iter().map(Value::from_str).collect();
            Value::List(Rc::new(RefCell::new(cells)))
        })
        .collect();
    Ok(Value::List(Rc::new(RefCell::new(out))))
}

fn csv_parse_dicts(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.is_empty() || args.len() > 2 {
        return Err("csv.parse_dicts() expects (text, [delimiter])".to_string());
    }
    let text = match &args[0] {
        Value::Str(s) => s.as_str(),
        other => {
            return Err(format!(
                "csv.parse_dicts() expects a string, got '{}'",
                other.type_name()
            ));
        }
    };
    let delim = get_delimiter(args.get(1), "parse_dicts")?;
    let mut rows = parse_csv_rows(vm, text, delim)?;
    if rows.is_empty() {
        return Ok(Value::List(Rc::new(RefCell::new(Vec::new()))));
    }
    let headers = rows.remove(0);
    let mut out = Vec::with_capacity(rows.len());
    for (r_idx, row) in rows.into_iter().enumerate() {
        if r_idx & 255 == 0 {
            vm.check_timeout()?;
        }
        vm.charge_alloc(headers.len().saturating_mul(48).saturating_add(64))?;
        let mut map = new_dict_with_capacity(headers.len());
        for (idx, h) in headers.iter().enumerate() {
            let val = row.get(idx).cloned().unwrap_or_default();
            map.insert(h.clone(), Value::from_str(val));
        }
        out.push(Value::dict(map));
    }
    Ok(Value::List(Rc::new(RefCell::new(out))))
}

fn csv_stringify(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.is_empty() || args.len() > 2 {
        return Err("csv.stringify() expects (rows, [delimiter])".to_string());
    }
    let rows = match &args[0] {
        Value::List(l) => l,
        other => {
            return Err(format!(
                "csv.stringify() expects a list of lists, got '{}'",
                other.type_name()
            ));
        }
    };
    let delim = get_delimiter(args.get(1), "stringify")?;
    const MAX_CSV_OUT: usize = 32 * 1024 * 1024;
    let mut out = String::new();
    let mut charged = 0usize;
    for (r_idx, row_val) in rows.borrow().iter().enumerate() {
        if r_idx & 255 == 0 {
            vm.check_timeout()?;
        }
        let row = match row_val {
            Value::List(r) => r,
            other => {
                return Err(format!(
                    "csv.stringify() each row must be a list, got '{}'",
                    other.type_name()
                ));
            }
        };
        if r_idx > 0 {
            out.push('\n');
        }
        for (c_idx, cell_val) in row.borrow().iter().enumerate() {
            if c_idx > 0 {
                out.push(delim);
            }
            let s = format!("{}", cell_val);
            if s.contains(delim) || s.contains('"') || s.contains('\n') || s.contains('\r') {
                out.push('"');
                for ch in s.chars() {
                    if ch == '"' {
                        out.push_str("\"\"");
                    } else {
                        out.push(ch);
                    }
                }
                out.push('"');
            } else {
                out.push_str(&s);
            }
            if out.len() > MAX_CSV_OUT {
                return Err("csv.stringify(): output exceeds 32 MiB limit".to_string());
            }
            if out.len().saturating_sub(charged) >= 4096 {
                vm.charge_alloc(out.len() - charged)?;
                charged = out.len();
            }
        }
    }
    let rem = out.len().saturating_sub(charged);
    if rem > 0 {
        vm.charge_alloc(rem)?;
    }
    vm.charge_work((out.len() as u64) / 64 + 1)?;
    Ok(Value::from_str(out))
}
