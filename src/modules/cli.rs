use std::cell::RefCell;
use std::rc::Rc;

use crate::modules::build_module;
use crate::value::{DictMap, Value, new_dict_map, new_dict_with_capacity};
use crate::vm::VM;

pub fn module() -> Value {
    build_module(
        "cli",
        &[("parse", cli_parse), ("has_flag", cli_has_flag)],
        &[],
    )
}

fn cli_parse(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() > 2 {
        return Err("cli.parse() expects 0 to 2 arguments ([argv], [schema])".to_string());
    }
    let raw_args: Vec<String> = if args.is_empty() || matches!(args[0], Value::Unit) {
        vm.check_sys_args()?;
        match vm.script_args_slice() {
            Some(sargs) => sargs.to_vec(),
            None => std::env::args().skip(1).collect(),
        }
    } else {
        let Value::List(list_rc) = &args[0] else {
            return Err("cli.parse() expects a list of strings".to_string());
        };
        let list = list_rc.borrow();
        vm.charge_alloc(list.len().saturating_mul(std::mem::size_of::<String>()))?;
        vm.charge_work((list.len() as u64) / 8 + 1)?;
        list.iter().map(|v| v.to_string()).collect()
    };

    let mut known_flags: Option<std::collections::HashSet<String>> = None;
    let mut known_options: Option<std::collections::HashSet<String>> = None;
    if let Some(schema_val) = args.get(1) {
        if !matches!(schema_val, Value::Unit) {
            let Value::Dict(d) = schema_val else {
                return Err("cli.parse() 2nd argument must be a schema dict".to_string());
            };
            let map = d.borrow();
            if let Some(fv) = map.get("flags") {
                let Value::List(l) = fv else {
                    return Err("cli.parse() schema 'flags' must be a list of strings".to_string());
                };
                let mut set = std::collections::HashSet::new();
                for item in l.borrow().iter() {
                    let Value::Str(s) = item else {
                        return Err("cli.parse() schema 'flags' items must be strings".to_string());
                    };
                    set.insert(s.trim_start_matches('-').to_string());
                }
                known_flags = Some(set);
            }
            if let Some(ov) = map.get("options") {
                let Value::List(l) = ov else {
                    return Err("cli.parse() schema 'options' must be a list of strings".to_string());
                };
                let mut set = std::collections::HashSet::new();
                for item in l.borrow().iter() {
                    let Value::Str(s) = item else {
                        return Err("cli.parse() schema 'options' items must be strings".to_string());
                    };
                    set.insert(s.trim_start_matches('-').to_string());
                }
                known_options = Some(set);
            }
        }
    }

    let mut flags: DictMap = new_dict_map();
    let mut options: DictMap = new_dict_map();
    let mut positional: Vec<Value> = Vec::new();
    let mut rest_positional = false;
    let mut i = 0usize;

    while i < raw_args.len() {
        if (i & 1023) == 0 {
            vm.check_timeout()?;
        }
        let arg = &raw_args[i];
        if rest_positional {
            positional.push(Value::from_str(arg.clone()));
            i += 1;
            continue;
        }
        if arg == "--" {
            rest_positional = true;
            i += 1;
            continue;
        }
        if let Some(long) = arg.strip_prefix("--") {
            if let Some((k, v)) = long.split_once('=') {
                options.insert(k.to_string(), Value::from_str(v.to_string()));
                flags.insert(k.to_string(), Value::Bool(true));
            } else {
                let is_bool_flag = known_flags.as_ref().is_some_and(|s| s.contains(long));
                let is_val_opt = known_options.as_ref().is_some_and(|s| s.contains(long));
                if is_bool_flag && !is_val_opt {
                    flags.insert(long.to_string(), Value::Bool(true));
                } else if is_val_opt {
                    if i + 1 < raw_args.len() {
                        options.insert(long.to_string(), Value::from_str(raw_args[i + 1].clone()));
                        flags.insert(long.to_string(), Value::Bool(true));
                        i += 2;
                        continue;
                    } else {
                        return Err(format!("cli.parse(): missing value for option '--{}'", long));
                    }
                } else if i + 1 < raw_args.len() && !raw_args[i + 1].starts_with('-') {
                    options.insert(long.to_string(), Value::from_str(raw_args[i + 1].clone()));
                    flags.insert(long.to_string(), Value::Bool(true));
                    i += 2;
                    continue;
                } else {
                    flags.insert(long.to_string(), Value::Bool(true));
                }
            }
            i += 1;
            continue;
        }
        if let Some(short) = arg.strip_prefix('-') {
            let is_neg_num = short
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_digit() || b == b'.')
                && short.parse::<f64>().is_ok();
            if !short.is_empty() && !is_neg_num {
                if short.chars().count() == 1
                    && known_options.as_ref().is_some_and(|s| s.contains(short))
                {
                    if i + 1 < raw_args.len() {
                        options.insert(short.to_string(), Value::from_str(raw_args[i + 1].clone()));
                        flags.insert(short.to_string(), Value::Bool(true));
                        i += 2;
                        continue;
                    } else {
                        return Err(format!("cli.parse(): missing value for option '-{}'", short));
                    }
                }
                for ch in short.chars() {
                    flags.insert(ch.to_string(), Value::Bool(true));
                }
                i += 1;
                continue;
            }
        }
        positional.push(Value::from_str(arg.clone()));
        i += 1;
    }

    let approx_alloc = flags
        .len()
        .saturating_add(options.len())
        .saturating_add(positional.len())
        .saturating_mul(64)
        .saturating_add(raw_args.iter().map(|s| s.len()).sum());
    let command = positional.first().cloned().unwrap_or(Value::Unit);
    let mut out = new_dict_with_capacity(4);
    out.insert("command".to_string(), command);
    out.insert("flags".to_string(), Value::dict(flags));
    out.insert("options".to_string(), Value::dict(options));
    out.insert(
        "positional".to_string(),
        Value::List(Rc::new(RefCell::new(positional))),
    );
    vm.charge_alloc(approx_alloc.max(256))?;
    Ok(Value::dict(out))
}

fn cli_has_flag(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err("cli.has_flag() expects (parsed_dict, name)".to_string());
    }
    let Value::Dict(d) = &args[0] else {
        return Err("cli.has_flag() first argument must be parsed dict".to_string());
    };
    let Value::Str(name) = &args[1] else {
        return Err("cli.has_flag() flag name must be string".to_string());
    };
    let found = match d.borrow().get("flags") {
        Some(Value::Dict(flags)) => flags
            .borrow()
            .get(name.as_str())
            .is_some_and(|v| v.is_truthy()),
        _ => false,
    };
    Ok(Value::Bool(found))
}
