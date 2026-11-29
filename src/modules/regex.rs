use std::cell::RefCell;
use std::rc::Rc;

use crate::modules::build_module;
use crate::value::Value;
use crate::vm::VM;

pub fn module() -> Value {
    build_module(
        "regex",
        &[
            ("is_match", rx_is_match),
            ("find", rx_find),
            ("find_all", rx_find_all),
            ("captures", rx_captures),
            ("replace", rx_replace),
        ],
        &[],
    )
}

const MAX_GROUPS: usize = 32;
const MAX_NESTING: usize = 16;
const MAX_STEPS: usize = 100_000;
const MAX_REPEAT_BOUND: usize = 256;

#[derive(Clone, Copy, Default)]
struct Flags {
    ignore_case: bool,
    multiline: bool,
    dot_all: bool,
}

#[derive(Clone)]
enum ClassItem {
    Range(char, char),
    Digit,
    NotDigit,
    Word,
    NotWord,
    Space,
    NotSpace,
}

#[derive(Clone)]
enum Node {
    AnchorStart(bool),
    AnchorEnd(bool),
    WordBoundary(bool),
    Any(bool),
    Literal(char, bool),
    Digit,
    NotDigit,
    Word,
    NotWord,
    Space,
    NotSpace,
    Class {
        negated: bool,
        ignore_case: bool,
        items: Vec<ClassItem>,
    },
    Alt(Vec<Vec<Node>>),
    Group {
        index: Option<usize>,
        branches: Vec<Vec<Node>>,
    },
    Repeat {
        node: Box<Node>,
        min: usize,
        max: Option<usize>,
        lazy: bool,
    },
}

struct Compiled {
    nodes: Vec<Node>,
    group_count: usize,
    leading_start_anchor: bool,
}

struct Parser<'a> {
    chars: &'a [char],
    pos: usize,
    group_count: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn parse_branches(&mut self, flags: &mut Flags, stop_on_rparen: bool) -> Result<Vec<Vec<Node>>, String> {
        let mut branches = Vec::new();
        let mut cur = Vec::new();
        let mut cur_flags = *flags;

        while self.pos < self.chars.len() {
            let c = self.chars[self.pos];
            if c == ')' {
                if stop_on_rparen {
                    break;
                }
                return Err("regex: unmatched ')'".to_string());
            }
            if c == '|' {
                self.pos += 1;
                branches.push(cur);
                cur = Vec::new();
                continue;
            }
            if let Some(node) = self.parse_piece(&mut cur_flags)? {
                cur.push(node);
            }
        }
        branches.push(cur);
        if !stop_on_rparen {
            *flags = cur_flags;
        }
        Ok(branches)
    }

    fn parse_piece(&mut self, flags: &mut Flags) -> Result<Option<Node>, String> {
        let c = self.chars[self.pos];
        let mut can_repeat = true;
        let node = match c {
            '^' => {
                self.pos += 1;
                can_repeat = false;
                Node::AnchorStart(flags.multiline)
            }
            '$' => {
                self.pos += 1;
                can_repeat = false;
                Node::AnchorEnd(flags.multiline)
            }
            '.' => {
                self.pos += 1;
                Node::Any(flags.dot_all)
            }
            '\\' => {
                self.pos += 1;
                let esc = *self
                    .chars
                    .get(self.pos)
                    .ok_or_else(|| "regex: trailing backslash".to_string())?;
                self.pos += 1;
                match esc {
                    'd' => Node::Digit,
                    'D' => Node::NotDigit,
                    'w' => Node::Word,
                    'W' => Node::NotWord,
                    's' => Node::Space,
                    'S' => Node::NotSpace,
                    'b' => {
                        can_repeat = false;
                        Node::WordBoundary(false)
                    }
                    'B' => {
                        can_repeat = false;
                        Node::WordBoundary(true)
                    }
                    'n' => Node::Literal('\n', false),
                    'r' => Node::Literal('\r', false),
                    't' => Node::Literal('\t', false),
                    other => Node::Literal(other, flags.ignore_case),
                }
            }
            '[' => self.parse_class(flags.ignore_case)?,
            '(' => {
                self.pos += 1;
                if self.depth >= MAX_NESTING {
                    return Err("regex: group nesting exceeds limit (16)".to_string());
                }
                if self.chars.get(self.pos) == Some(&'?') {
                    self.pos += 1;
                    if self.chars.get(self.pos) == Some(&':') {
                        self.pos += 1;
                        self.depth += 1;
                        let mut sub_flags = *flags;
                        let branches = self.parse_branches(&mut sub_flags, true)?;
                        self.depth -= 1;
                        if self.chars.get(self.pos) != Some(&')') {
                            return Err("regex: unclosed group".to_string());
                        }
                        self.pos += 1;
                        Node::Group {
                            index: None,
                            branches,
                        }
                    } else {
                        let mut sub_flags = *flags;
                        let mut neg = false;
                        let mut saw_flag = false;
                        while self.pos < self.chars.len() {
                            match self.chars[self.pos] {
                                '-' => {
                                    neg = true;
                                    self.pos += 1;
                                }
                                'i' => {
                                    sub_flags.ignore_case = !neg;
                                    saw_flag = true;
                                    self.pos += 1;
                                }
                                'm' => {
                                    sub_flags.multiline = !neg;
                                    saw_flag = true;
                                    self.pos += 1;
                                }
                                's' => {
                                    sub_flags.dot_all = !neg;
                                    saw_flag = true;
                                    self.pos += 1;
                                }
                                ')' => {
                                    if !saw_flag {
                                        return Err("regex: empty inline flag group".to_string());
                                    }
                                    self.pos += 1;
                                    *flags = sub_flags;
                                    return Ok(None);
                                }
                                ':' => {
                                    if !saw_flag {
                                        return Err("regex: invalid group syntax".to_string());
                                    }
                                    self.pos += 1;
                                    self.depth += 1;
                                    let branches = self.parse_branches(&mut sub_flags, true)?;
                                    self.depth -= 1;
                                    if self.chars.get(self.pos) != Some(&')') {
                                        return Err("regex: unclosed group".to_string());
                                    }
                                    self.pos += 1;
                                    let grp = Node::Group {
                                        index: None,
                                        branches,
                                    };
                                    return self.attach_quantifier(grp, true).map(Some);
                                }
                                other => {
                                    return Err(format!(
                                        "regex: unsupported inline flag or group modifier '(?{}'",
                                        other
                                    ));
                                }
                            }
                        }
                        return Err("regex: unclosed inline flag group".to_string());
                    }
                } else {
                    if self.group_count >= MAX_GROUPS {
                        return Err(format!(
                            "regex: capture group count exceeds limit ({})",
                            MAX_GROUPS
                        ));
                    }
                    let idx = self.group_count;
                    self.group_count += 1;
                    self.depth += 1;
                    let mut sub_flags = *flags;
                    let branches = self.parse_branches(&mut sub_flags, true)?;
                    self.depth -= 1;
                    if self.chars.get(self.pos) != Some(&')') {
                        return Err("regex: unclosed capture group".to_string());
                    }
                    self.pos += 1;
                    Node::Group {
                        index: Some(idx),
                        branches,
                    }
                }
            }
            '*' | '+' | '?' => {
                return Err(format!("regex: nothing to repeat before '{}'", c));
            }
            ch => {
                self.pos += 1;
                Node::Literal(ch, flags.ignore_case)
            }
        };

        self.attach_quantifier(node, can_repeat).map(Some)
    }

    fn attach_quantifier(&mut self, node: Node, can_repeat: bool) -> Result<Node, String> {
        let Some(&q) = self.chars.get(self.pos) else {
            return Ok(node);
        };
        let (min, max) = match q {
            '*' => {
                if !can_repeat {
                    return Err("regex: cannot repeat zero-width assertion".to_string());
                }
                self.pos += 1;
                (0usize, None)
            }
            '+' => {
                if !can_repeat {
                    return Err("regex: cannot repeat zero-width assertion".to_string());
                }
                self.pos += 1;
                (1usize, None)
            }
            '?' => {
                if !can_repeat {
                    return Err("regex: cannot repeat zero-width assertion".to_string());
                }
                self.pos += 1;
                (0usize, Some(1usize))
            }
            '{' => {
                if let Some((lo, hi, next_pos)) = self.try_parse_brace_quant()? {
                    if !can_repeat {
                        return Err("regex: cannot repeat zero-width assertion".to_string());
                    }
                    self.pos = next_pos;
                    (lo, hi)
                } else {
                    return Ok(node);
                }
            }
            _ => return Ok(node),
        };
        let lazy = if self.chars.get(self.pos) == Some(&'?') {
            self.pos += 1;
            true
        } else {
            false
        };
        Ok(Node::Repeat {
            node: Box::new(node),
            min,
            max,
            lazy,
        })
    }

    fn try_parse_brace_quant(&self) -> Result<Option<(usize, Option<usize>, usize)>, String> {
        let mut p = self.pos + 1;
        let start_lo = p;
        while p < self.chars.len() && self.chars[p].is_ascii_digit() {
            p += 1;
        }
        if p == start_lo {
            return Ok(None);
        }
        let lo_str: String = self.chars[start_lo..p].iter().collect();
        let lo = lo_str
            .parse::<usize>()
            .map_err(|_| "regex: invalid repeat count".to_string())?;
        if lo > MAX_REPEAT_BOUND {
            return Err(format!(
                "regex: repeat count {} exceeds limit ({})",
                lo, MAX_REPEAT_BOUND
            ));
        }
        if self.chars.get(p) == Some(&'}') {
            return Ok(Some((lo, Some(lo), p + 1)));
        }
        if self.chars.get(p) != Some(&',') {
            return Ok(None);
        }
        p += 1;
        if self.chars.get(p) == Some(&'}') {
            return Ok(Some((lo, None, p + 1)));
        }
        let start_hi = p;
        while p < self.chars.len() && self.chars[p].is_ascii_digit() {
            p += 1;
        }
        if p == start_hi || self.chars.get(p) != Some(&'}') {
            return Ok(None);
        }
        let hi_str: String = self.chars[start_hi..p].iter().collect();
        let hi = hi_str
            .parse::<usize>()
            .map_err(|_| "regex: invalid repeat upper bound".to_string())?;
        if hi > MAX_REPEAT_BOUND {
            return Err(format!(
                "regex: repeat count {} exceeds limit ({})",
                hi, MAX_REPEAT_BOUND
            ));
        }
        if hi < lo {
            return Err("regex: repeat upper bound smaller than lower bound".to_string());
        }
        Ok(Some((lo, Some(hi), p + 1)))
    }

    fn parse_class(&mut self, ignore_case: bool) -> Result<Node, String> {
        self.pos += 1;
        let negated = self.chars.get(self.pos) == Some(&'^');
        if negated {
            self.pos += 1;
        }
        let mut items = Vec::new();
        while self.pos < self.chars.len() && self.chars[self.pos] != ']' {
            let start_item = if self.chars[self.pos] == '\\' {
                self.pos += 1;
                let esc = *self
                    .chars
                    .get(self.pos)
                    .ok_or_else(|| "regex: trailing backslash in character class".to_string())?;
                self.pos += 1;
                match esc {
                    'd' => ClassItem::Digit,
                    'D' => ClassItem::NotDigit,
                    'w' => ClassItem::Word,
                    'W' => ClassItem::NotWord,
                    's' => ClassItem::Space,
                    'S' => ClassItem::NotSpace,
                    'n' => ClassItem::Range('\n', '\n'),
                    'r' => ClassItem::Range('\r', '\r'),
                    't' => ClassItem::Range('\t', '\t'),
                    other => ClassItem::Range(other, other),
                }
            } else {
                let ch = self.chars[self.pos];
                self.pos += 1;
                ClassItem::Range(ch, ch)
            };
            if let ClassItem::Range(start, _) = start_item {
                if self.pos + 1 < self.chars.len()
                    && self.chars[self.pos] == '-'
                    && self.chars[self.pos + 1] != ']'
                {
                    self.pos += 1;
                    let end = if self.chars[self.pos] == '\\' {
                        self.pos += 1;
                        let esc = *self.chars.get(self.pos).ok_or_else(|| {
                            "regex: trailing backslash in character class".to_string()
                        })?;
                        self.pos += 1;
                        match esc {
                            'n' => '\n',
                            'r' => '\r',
                            't' => '\t',
                            other => other,
                        }
                    } else {
                        let ch = self.chars[self.pos];
                        self.pos += 1;
                        ch
                    };
                    if start > end {
                        return Err("regex: invalid character range in class".to_string());
                    }
                    items.push(ClassItem::Range(start, end));
                    continue;
                }
            }
            items.push(start_item);
        }
        if self.pos >= self.chars.len() || self.chars[self.pos] != ']' {
            return Err("regex: unclosed character class".to_string());
        }
        self.pos += 1;
        Ok(Node::Class {
            negated,
            ignore_case,
            items,
        })
    }
}

fn compile_pattern(pattern: &str) -> Result<Compiled, String> {
    if pattern.len() > 512 {
        return Err("regex pattern exceeds 512 byte limit".to_string());
    }
    let chars: Vec<char> = pattern.chars().collect();
    let mut parser = Parser {
        chars: &chars,
        pos: 0,
        group_count: 0,
        depth: 0,
    };
    let mut flags = Flags::default();
    let branches = parser.parse_branches(&mut flags, false)?;
    let nodes = if branches.len() == 1 {
        branches.into_iter().next().unwrap_or_default()
    } else {
        vec![Node::Alt(branches)]
    };
    let leading_start_anchor = matches!(nodes.first(), Some(Node::AnchorStart(false)));
    Ok(Compiled {
        nodes,
        group_count: parser.group_count,
        leading_start_anchor,
    })
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn chars_equal(a: char, b: char, ignore_case: bool) -> bool {
    if a == b {
        return true;
    }
    if !ignore_case {
        return false;
    }
    if a.is_ascii() && b.is_ascii() {
        return a.eq_ignore_ascii_case(&b);
    }
    a.to_lowercase().eq(b.to_lowercase())
}

fn class_matches(negated: bool, ignore_case: bool, items: &[ClassItem], ch: char) -> bool {
    let hit = items.iter().any(|item| match item {
        ClassItem::Range(a, b) => {
            if ignore_case {
                if ch >= *a && ch <= *b {
                    return true;
                }
                let lo = ch.to_ascii_lowercase();
                let hi = ch.to_ascii_uppercase();
                (lo >= *a && lo <= *b) || (hi >= *a && hi <= *b)
            } else {
                ch >= *a && ch <= *b
            }
        }
        ClassItem::Digit => ch.is_ascii_digit(),
        ClassItem::NotDigit => !ch.is_ascii_digit(),
        ClassItem::Word => is_word_char(ch),
        ClassItem::NotWord => !is_word_char(ch),
        ClassItem::Space => ch.is_whitespace(),
        ClassItem::NotSpace => !ch.is_whitespace(),
    });
    if negated { !hit } else { hit }
}

fn step_check(steps: &mut usize) -> Result<(), String> {
    *steps += 1;
    if *steps > MAX_STEPS {
        Err("regex step limit exceeded (possible ReDoS pattern)".to_string())
    } else {
        Ok(())
    }
}

type Captures = Vec<Option<(usize, usize)>>;

struct MatchResult {
    end: usize,
    captures: Captures,
}

fn match_seq(
    seq: &[Node],
    idx: usize,
    text: &[char],
    pos: usize,
    caps: &mut Captures,
    steps: &mut usize,
    cont: &mut dyn FnMut(usize, &mut Captures, &mut usize) -> Result<Option<MatchResult>, String>,
) -> Result<Option<MatchResult>, String> {
    step_check(steps)?;
    if idx >= seq.len() {
        return cont(pos, caps, steps);
    }
    match &seq[idx] {
        Node::AnchorStart(multiline) => {
            let ok = pos == 0 || (*multiline && pos > 0 && text[pos - 1] == '\n');
            if ok {
                match_seq(seq, idx + 1, text, pos, caps, steps, cont)
            } else {
                Ok(None)
            }
        }
        Node::AnchorEnd(multiline) => {
            let ok = pos == text.len() || (*multiline && pos < text.len() && text[pos] == '\n');
            if ok {
                match_seq(seq, idx + 1, text, pos, caps, steps, cont)
            } else {
                Ok(None)
            }
        }
        Node::WordBoundary(negated) => {
            let left = pos > 0 && is_word_char(text[pos - 1]);
            let right = pos < text.len() && is_word_char(text[pos]);
            let is_boundary = left != right;
            if is_boundary != *negated {
                match_seq(seq, idx + 1, text, pos, caps, steps, cont)
            } else {
                Ok(None)
            }
        }
        Node::Any(dot_all) => {
            if pos < text.len() && (*dot_all || text[pos] != '\n') {
                match_seq(seq, idx + 1, text, pos + 1, caps, steps, cont)
            } else {
                Ok(None)
            }
        }
        Node::Literal(c, ic) => {
            if pos < text.len() && chars_equal(*c, text[pos], *ic) {
                match_seq(seq, idx + 1, text, pos + 1, caps, steps, cont)
            } else {
                Ok(None)
            }
        }
        Node::Digit => {
            if pos < text.len() && text[pos].is_ascii_digit() {
                match_seq(seq, idx + 1, text, pos + 1, caps, steps, cont)
            } else {
                Ok(None)
            }
        }
        Node::NotDigit => {
            if pos < text.len() && !text[pos].is_ascii_digit() {
                match_seq(seq, idx + 1, text, pos + 1, caps, steps, cont)
            } else {
                Ok(None)
            }
        }
        Node::Word => {
            if pos < text.len() && is_word_char(text[pos]) {
                match_seq(seq, idx + 1, text, pos + 1, caps, steps, cont)
            } else {
                Ok(None)
            }
        }
        Node::NotWord => {
            if pos < text.len() && !is_word_char(text[pos]) {
                match_seq(seq, idx + 1, text, pos + 1, caps, steps, cont)
            } else {
                Ok(None)
            }
        }
        Node::Space => {
            if pos < text.len() && text[pos].is_whitespace() {
                match_seq(seq, idx + 1, text, pos + 1, caps, steps, cont)
            } else {
                Ok(None)
            }
        }
        Node::NotSpace => {
            if pos < text.len() && !text[pos].is_whitespace() {
                match_seq(seq, idx + 1, text, pos + 1, caps, steps, cont)
            } else {
                Ok(None)
            }
        }
        Node::Class {
            negated,
            ignore_case,
            items,
        } => {
            if pos < text.len() && class_matches(*negated, *ignore_case, items, text[pos]) {
                match_seq(seq, idx + 1, text, pos + 1, caps, steps, cont)
            } else {
                Ok(None)
            }
        }
        Node::Alt(branches) => {
            let saved = caps.clone();
            for branch in branches {
                let mut rest_cont = |npos: usize, ncaps: &mut Captures, nsteps: &mut usize| {
                    match_seq(seq, idx + 1, text, npos, ncaps, nsteps, cont)
                };
                if let Some(hit) = match_seq(branch, 0, text, pos, caps, steps, &mut rest_cont)? {
                    return Ok(Some(hit));
                }
                *caps = saved.clone();
            }
            Ok(None)
        }
        Node::Group { index, branches } => {
            let saved = caps.clone();
            let grp_idx = *index;
            let start_pos = pos;
            for branch in branches {
                let mut rest_cont = |npos: usize, ncaps: &mut Captures, nsteps: &mut usize| {
                    if let Some(gi) = grp_idx {
                        ncaps[gi] = Some((start_pos, npos));
                    }
                    match_seq(seq, idx + 1, text, npos, ncaps, nsteps, cont)
                };
                if let Some(hit) = match_seq(branch, 0, text, pos, caps, steps, &mut rest_cont)? {
                    return Ok(Some(hit));
                }
                *caps = saved.clone();
            }
            Ok(None)
        }
        Node::Repeat {
            node,
            min,
            max,
            lazy,
        } => match_repeat(
            node,
            *min,
            *max,
            *lazy,
            0,
            text,
            pos,
            caps,
            steps,
            &mut |npos, ncaps, nsteps| match_seq(seq, idx + 1, text, npos, ncaps, nsteps, cont),
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn match_repeat(
    node: &Node,
    min: usize,
    max: Option<usize>,
    lazy: bool,
    count: usize,
    text: &[char],
    pos: usize,
    caps: &mut Captures,
    steps: &mut usize,
    cont: &mut dyn FnMut(usize, &mut Captures, &mut usize) -> Result<Option<MatchResult>, String>,
) -> Result<Option<MatchResult>, String> {
    step_check(steps)?;
    if count < min {
        let single = std::slice::from_ref(node);
        let mut next_cont = |npos: usize, ncaps: &mut Captures, nsteps: &mut usize| {
            match_repeat(node, min, max, lazy, count + 1, text, npos, ncaps, nsteps, cont)
        };
        return match_seq(single, 0, text, pos, caps, steps, &mut next_cont);
    }

    if let Some(mx) = max {
        if count >= mx {
            return cont(pos, caps, steps);
        }
    }

    let saved = caps.clone();
    if lazy {
        if let Some(hit) = cont(pos, caps, steps)? {
            return Ok(Some(hit));
        }
        *caps = saved.clone();
        let single = std::slice::from_ref(node);
        let mut next_cont = |npos: usize, ncaps: &mut Captures, nsteps: &mut usize| {
            if npos == pos {
                return cont(npos, ncaps, nsteps);
            }
            match_repeat(node, min, max, lazy, count + 1, text, npos, ncaps, nsteps, cont)
        };
        let res = match_seq(single, 0, text, pos, caps, steps, &mut next_cont)?;
        if res.is_none() {
            *caps = saved;
        }
        Ok(res)
    } else {
        let single = std::slice::from_ref(node);
        let mut next_cont = |npos: usize, ncaps: &mut Captures, nsteps: &mut usize| {
            if npos == pos {
                return cont(npos, ncaps, nsteps);
            }
            match_repeat(node, min, max, lazy, count + 1, text, npos, ncaps, nsteps, cont)
        };
        if let Some(hit) = match_seq(single, 0, text, pos, caps, steps, &mut next_cont)? {
            return Ok(Some(hit));
        }
        *caps = saved;
        cont(pos, caps, steps)
    }
}

fn find_first_match(
    vm: &VM,
    comp: &Compiled,
    chars: &[char],
    start_from: usize,
) -> Result<Option<(usize, usize, Captures)>, String> {
    if chars.len() > 1_048_576 {
        return Err("regex input exceeds 1M characters limit".to_string());
    }
    let limit = if comp.leading_start_anchor {
        if start_from == 0 { 1 } else { 0 }
    } else {
        chars.len() + 1
    };
    for s in start_from..limit {
        if (s & 63) == 0 {
            vm.check_timeout()?;
        }
        let mut steps = 0usize;
        let mut caps = vec![None; comp.group_count];
        let mut done = |end: usize, c: &mut Captures, _st: &mut usize| {
            Ok(Some(MatchResult {
                end,
                captures: c.clone(),
            }))
        };
        if let Some(hit) = match_seq(&comp.nodes, 0, chars, s, &mut caps, &mut steps, &mut done)? {
            return Ok(Some((s, hit.end, hit.captures)));
        }
    }
    Ok(None)
}

fn expect_str<'a>(v: &'a Value, fn_name: &str) -> Result<&'a str, String> {
    match v {
        Value::Str(s) => Ok(s.as_str()),
        other => Err(format!(
            "regex.{}() expects a string, got '{}'",
            fn_name,
            other.type_name()
        )),
    }
}

fn rx_is_match(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err("regex.is_match() expects 2 strings (pattern, text)".to_string());
    }
    let comp = compile_pattern(expect_str(&args[0], "is_match")?)?;
    let text = expect_str(&args[1], "is_match")?;
    let char_count = text.chars().count();
    vm.charge_alloc(char_count.saturating_mul(std::mem::size_of::<char>()))?;
    vm.charge_work((char_count as u64) / 16 + 1)?;
    let chars: Vec<char> = text.chars().collect();
    Ok(Value::Bool(
        find_first_match(vm, &comp, &chars, 0)?.is_some(),
    ))
}

fn rx_find(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err("regex.find() expects 2 strings (pattern, text)".to_string());
    }
    let comp = compile_pattern(expect_str(&args[0], "find")?)?;
    let text = expect_str(&args[1], "find")?;
    let char_count = text.chars().count();
    vm.charge_alloc(char_count.saturating_mul(std::mem::size_of::<char>()))?;
    vm.charge_work((char_count as u64) / 16 + 1)?;
    let chars: Vec<char> = text.chars().collect();
    match find_first_match(vm, &comp, &chars, 0)? {
        Some((s, e, _)) => {
            let matched: String = chars[s..e].iter().collect();
            vm.charge_alloc(matched.len())?;
            Ok(Value::from_str(matched))
        }
        None => Ok(Value::Unit),
    }
}

fn rx_captures(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err("regex.captures() expects 2 strings (pattern, text)".to_string());
    }
    let comp = compile_pattern(expect_str(&args[0], "captures")?)?;
    let text = expect_str(&args[1], "captures")?;
    let char_count = text.chars().count();
    vm.charge_alloc(char_count.saturating_mul(std::mem::size_of::<char>()))?;
    vm.charge_work((char_count as u64) / 16 + 1)?;
    let chars: Vec<char> = text.chars().collect();
    match find_first_match(vm, &comp, &chars, 0)? {
        Some((s, e, caps)) => {
            let mut out = Vec::with_capacity(1 + caps.len());
            let full: String = chars[s..e].iter().collect();
            vm.charge_alloc(full.len().saturating_add(std::mem::size_of::<Value>()))?;
            out.push(Value::from_str(full));
            for slot in caps {
                match slot {
                    Some((gs, ge)) => {
                        let part: String = chars[gs..ge].iter().collect();
                        vm.charge_alloc(part.len().saturating_add(std::mem::size_of::<Value>()))?;
                        out.push(Value::from_str(part));
                    }
                    None => out.push(Value::Unit),
                }
            }
            Ok(Value::List(Rc::new(RefCell::new(out))))
        }
        None => Ok(Value::Unit),
    }
}

fn rx_find_all(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err("regex.find_all() expects 2 strings (pattern, text)".to_string());
    }
    let comp = compile_pattern(expect_str(&args[0], "find_all")?)?;
    let text = expect_str(&args[1], "find_all")?;
    let char_count = text.chars().count();
    vm.charge_alloc(char_count.saturating_mul(std::mem::size_of::<char>()))?;
    vm.charge_work((char_count as u64) / 16 + 1)?;
    let chars: Vec<char> = text.chars().collect();
    const MAX_OUT: usize = 64 * 1024 * 1024;
    let mut out = Vec::new();
    let mut total_bytes = 0usize;
    let mut pos = 0;
    while pos <= chars.len() && out.len() < 10_000 {
        vm.check_timeout()?;
        match find_first_match(vm, &comp, &chars, pos)? {
            Some((s, e, _)) => {
                let matched: String = chars[s..e].iter().collect();
                let cost = matched.len().saturating_add(std::mem::size_of::<Value>());
                total_bytes = total_bytes.saturating_add(cost);
                if total_bytes > MAX_OUT {
                    return Err("regex.find_all() output exceeds 64 MiB limit".to_string());
                }
                vm.charge_alloc(cost)?;
                out.push(Value::from_str(matched));
                pos = if e > s { e } else { s + 1 };
            }
            None => break,
        }
    }
    Ok(Value::List(Rc::new(RefCell::new(out))))
}

fn rx_replace(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 3 {
        return Err("regex.replace() expects 3 strings (pattern, text, replacement)".to_string());
    }
    let comp = compile_pattern(expect_str(&args[0], "replace")?)?;
    let text = expect_str(&args[1], "replace")?;
    let repl = expect_str(&args[2], "replace")?;
    let char_count = text.chars().count();
    vm.charge_alloc(char_count.saturating_mul(std::mem::size_of::<char>()))?;
    vm.charge_work((char_count as u64) / 16 + 1)?;
    let chars: Vec<char> = text.chars().collect();
    const MAX_OUT: usize = 64 * 1024 * 1024;
    let mut out = String::new();
    let mut pos = 0;
    let mut count = 0;
    while pos <= chars.len() {
        vm.check_timeout()?;
        match find_first_match(vm, &comp, &chars, pos)? {
            Some((s, e, _)) => {
                if count >= 10_000 {
                    return Err("regex.replace(): match limit (10000) exceeded".to_string());
                }
                let seg_bytes: usize = chars[pos..s].iter().map(|c| c.len_utf8()).sum();
                let add_bytes = seg_bytes.saturating_add(repl.len());
                if out.len().saturating_add(add_bytes) > MAX_OUT {
                    return Err("regex.replace() output exceeds 64 MiB limit".to_string());
                }
                vm.charge_alloc(add_bytes)?;
                for &c in &chars[pos..s] {
                    out.push(c);
                }
                out.push_str(repl);
                if e == s {
                    if s < chars.len() {
                        let c = chars[s];
                        if out.len().saturating_add(c.len_utf8()) > MAX_OUT {
                            return Err("regex.replace() output exceeds 64 MiB limit".to_string());
                        }
                        vm.charge_alloc(c.len_utf8())?;
                        out.push(c);
                    }
                    pos = s + 1;
                } else {
                    pos = e;
                }
                count += 1;
            }
            None => break,
        }
    }
    if pos < chars.len() {
        let tail_bytes: usize = chars[pos..].iter().map(|c| c.len_utf8()).sum();
        if out.len().saturating_add(tail_bytes) > MAX_OUT {
            return Err("regex.replace() output exceeds 64 MiB limit".to_string());
        }
        vm.charge_alloc(tail_bytes)?;
        for &c in &chars[pos..] {
            out.push(c);
        }
    }
    Ok(Value::from_str(out))
}
