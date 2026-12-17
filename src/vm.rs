use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::budget::BudgetCore;
use crate::bytecode::{Chunk, Constant, FunctionProto, Op, verify_proto};
use crate::compiler::Compiler;
use crate::lexer::Lexer;
use crate::modules;
use crate::parser::Parser;
use crate::value::{
    AskaneSet, BoundMethod, Closure, FastMap, ModuleData, StructDef, StructInstance, UpvalueState,
    Value, new_dict_map, new_dict_with_capacity,
};

struct CallFrame {
    closure: Rc<Closure>,
    ip: usize,
    base: usize,
    arg_mask: u64,
}

#[cold]
#[inline(never)]
fn make_large_positional_bits(count: usize) -> (u64, Option<Box<[u64; 3]>>) {
    let mut extra = Box::new([0u64; 3]);
    for i in 64..count.min(256) {
        let j = i - 64;
        extra[j >> 6] |= 1u64 << (j & 63);
    }
    (u64::MAX, Some(extra))
}

#[cold]
#[inline(never)]
fn err_arith_int(line: usize, op: &str, other: &Value) -> String {
    format!("[line {}] Cannot {} '{}' and 'int'", line, op, other.type_name())
}

#[cold]
#[inline(never)]
fn err_cmp_int(line: usize, other: &Value) -> String {
    format!(
        "[line {}] Cannot compare '{}' and 'int'",
        line,
        other.type_name()
    )
}

#[cold]
#[inline(never)]
fn err_oob(line: usize, kind: &str, idx: i64, len: i64) -> String {
    format!(
        "[line {}] Index {} out of bounds for {} of length {}",
        line, idx, kind, len
    )
}

#[cold]
#[inline(never)]
fn err_index(line: usize, obj: &Value, idx: &Value) -> String {
    format!(
        "[line {}] Cannot index '{}' with '{}'",
        line,
        obj.type_name(),
        idx.type_name()
    )
}

#[cold]
#[inline(never)]
fn err_index_assign(line: usize, obj: &Value, idx: &Value) -> String {
    format!(
        "[line {}] Cannot index-assign '{}' with '{}'",
        line,
        obj.type_name(),
        idx.type_name()
    )
}

#[cold]
#[inline(never)]
fn err_call_overflow(line: usize) -> String {
    format!(
        "[line {}] Stack overflow (maximum call depth {} exceeded)",
        line, MAX_CALL_DEPTH
    )
}

#[cold]
#[inline(never)]
fn err_call_type(line: usize, ty: &Value) -> String {
    format!("[line {}] Cannot call value of type '{}'", line, ty.type_name())
}

#[cold]
#[inline(never)]
fn err_undef_global(line: usize, name: &str, slots: &FastMap<String, usize>) -> String {
    let hint = crate::diag::suggest_similar(name, slots.keys().map(String::as_str))
        .map(|s| format!(" (did you mean '{}'?)", s))
        .unwrap_or_default();
    format!("[line {}] Undefined variable '{}'{}", line, name, hint)
}

#[derive(Clone, Debug, Default)]
pub struct ProfileEntry {
    pub calls: u64,
    pub steps: u64,
    pub total_ns: u64,
}

#[inline(always)]
fn make_positional_arg_bits(count: usize) -> (u64, Option<Box<[u64; 3]>>) {
    if count < 64 {
        ((1u64 << count) - 1, None)
    } else if count == 64 {
        (u64::MAX, None)
    } else {
        make_large_positional_bits(count)
    }
}

#[inline(always)]
fn arg_is_present(mask: u64, extra: Option<&[u64; 3]>, idx: usize) -> bool {
    if idx < 64 {
        ((mask >> idx) & 1) != 0
    } else if idx < 256 {
        let j = idx - 64;
        extra.is_some_and(|e| ((e[j >> 6] >> (j & 63)) & 1) != 0)
    } else {
        false
    }
}

#[inline(always)]
fn set_arg_present(mask: &mut u64, extra: &mut Option<Box<[u64; 3]>>, idx: usize) {
    if idx < 64 {
        *mask |= 1u64 << idx;
    } else if idx < 256 {
        let j = idx - 64;
        let e = extra.get_or_insert_with(|| Box::new([0u64; 3]));
        e[j >> 6] |= 1u64 << (j & 63);
    }
}

#[derive(Clone)]
struct TryHandler {
    frame_depth: usize,
    stack_len: usize,
    cleanup_len: usize,
    catch_ip: usize,
}

#[derive(Clone)]
struct SandboxSnapshot {
    perms: Permissions,
    sandboxed: bool,
    saved_instr_extra: Option<u64>,
}

#[derive(Clone)]
enum CleanupKind {
    Defer(Rc<Closure>),
    Sandbox(SandboxSnapshot),
}

#[derive(Clone)]
struct CleanupEntry {
    frame_depth: usize,
    scope_depth: u16,
    kind: CleanupKind,
}

#[derive(Clone)]
pub(crate) enum YieldRequest {
    Yield,
    Sleep(u64),
    Join(u64),
    ChanSend { ch_id: u64, val: Value },
    ChanRecv { ch_id: u64 },
    SelectRecv { ch_ids: Vec<u64> },
}

#[derive(Clone)]
enum TaskWait {
    Ready,
    Sleeping(u64),
    Join(u64),
    ChanSend(u64),
    ChanRecv(u64),
    SelectRecv(Vec<u64>),
    Done,
}

struct GreenTask {
    stack: Vec<Value>,
    frames: Vec<CallFrame>,
    try_handlers: Vec<TryHandler>,
    cleanup_stack: Vec<CleanupEntry>,
    open_upvalues: Vec<Rc<RefCell<UpvalueState>>>,
    reopen_upvalues: Vec<(usize, Rc<RefCell<UpvalueState>>)>,
    permissions: Permissions,
    sandboxed: bool,
    instructions_left: u64,
    wait: TaskWait,
    wake_value: Option<Result<Value, String>>,
    result: Option<Result<Value, String>>,
}

struct ChannelState {
    capacity: usize,
    queue: VecDeque<Value>,
    closed: bool,
    send_waiters: VecDeque<(u64, Value)>,
    recv_waiters: VecDeque<u64>,
}

struct GreenScheduler {
    next_task_id: u64,
    next_chan_id: u64,
    current_task_id: u64,
    tasks: FastMap<u64, GreenTask>,
    ready_queue: VecDeque<u64>,
    join_waiters: FastMap<u64, Vec<u64>>,
    channels: FastMap<u64, ChannelState>,
    pending_yield: Option<YieldRequest>,
}

impl GreenScheduler {
    fn new() -> Self {
        Self {
            next_task_id: 1,
            next_chan_id: 1,
            current_task_id: 0,
            tasks: FastMap::default(),
            ready_queue: VecDeque::new(),
            join_waiters: FastMap::default(),
            channels: FastMap::default(),
            pending_yield: None,
        }
    }

    fn reset(&mut self) {
        self.next_task_id = 1;
        self.next_chan_id = 1;
        self.current_task_id = 0;
        self.tasks.clear();
        self.ready_queue.clear();
        self.join_waiters.clear();
        self.channels.clear();
        self.pending_yield = None;
    }
}

const MAX_CALL_DEPTH: usize = 1024;
const MAX_GREEN_TASKS: usize = 1024;
const MAX_CHANNELS: usize = 4096;

#[derive(Clone, Debug)]
pub struct Permissions {
    pub allow_all: bool,
    pub allow_net: Option<Vec<String>>,
    pub allow_read: Option<Vec<PathBuf>>,
    pub allow_write: Option<Vec<PathBuf>>,
    pub allow_env: Option<Vec<String>>,
    pub allow_sys_args: bool,
    pub allow_clipboard: bool,
    pub allow_input: bool,
    pub allow_audio: bool,
    pub allow_exec: Option<Vec<String>>,
    pub max_instructions: Option<u64>,
    pub max_duration_ms: Option<u64>,
    pub max_memory_bytes: Option<u64>,
    pub max_io_bytes: Option<u64>,
    pub restrict_read_to_explicit_roots: bool,
    pub restrict_write_to_explicit_roots: bool,
}

#[derive(Clone, Debug)]
pub struct BudgetSnapshot {
    pub memory_used: u64,
    pub memory_peak: u64,
    pub memory_limit: Option<u64>,
    pub io_used: u64,
    pub io_limit: Option<u64>,
    pub work_steps: u64,
    pub instructions_left: Option<u64>,
}

impl Permissions {
    pub fn sandboxed() -> Self {
        Self {
            allow_all: false,
            allow_net: None,
            allow_read: None,
            allow_write: None,
            allow_env: None,
            allow_sys_args: false,
            allow_clipboard: false,
            allow_input: false,
            allow_audio: false,
            allow_exec: None,
            max_instructions: Some(10_000_000),
            max_duration_ms: Some(30_000),
            max_memory_bytes: Some(64 * 1024 * 1024),
            max_io_bytes: Some(128 * 1024 * 1024),
            restrict_read_to_explicit_roots: false,
            restrict_write_to_explicit_roots: false,
        }
    }

    pub fn unrestricted() -> Self {
        Self {
            allow_all: true,
            allow_net: Some(Vec::new()),
            allow_read: Some(Vec::new()),
            allow_write: Some(Vec::new()),
            allow_env: Some(Vec::new()),
            allow_sys_args: true,
            allow_clipboard: true,
            allow_input: true,
            allow_audio: true,
            allow_exec: Some(Vec::new()),
            max_instructions: None,
            max_duration_ms: None,
            max_memory_bytes: None,
            max_io_bytes: None,
            restrict_read_to_explicit_roots: false,
            restrict_write_to_explicit_roots: false,
        }
    }
}

pub struct VM {
    stack: Vec<Value>,
    frames: Vec<CallFrame>,
    global_slots: FastMap<String, usize>,
    global_values: Vec<Value>,
    global_ic: Vec<(usize, u64, usize, usize)>,
    attr_ic: Vec<(usize, u64, usize, u64, usize)>,
    module_ic: Vec<(usize, u64, usize, u64, Value)>,
    ic_epoch: usize,
    open_upvalues: Vec<Rc<RefCell<UpvalueState>>>,
    start_time: Instant,
    current_dir: PathBuf,
    sandbox_root: PathBuf,
    sandboxed: bool,
    permissions: Permissions,
    module_cache: FastMap<String, Value>,
    loading_modules: HashSet<String>,
    instructions_left: u64,
    step_counter: u64,
    budget: Arc<BudgetCore>,
    run_start: Instant,
    try_handlers: Vec<TryHandler>,
    cleanup_stack: Vec<CleanupEntry>,
    spec_results: Vec<(String, Result<(), String>)>,
    fmt_depth: usize,
    profile_enabled: bool,
    profile_stats: FastMap<String, ProfileEntry>,
    profile_frames: Vec<(usize, u64, u64, Instant)>,
    extra_arg_frames: Vec<(usize, u64, Box<[u64; 3]>)>,
    virtual_time_ms: Option<u64>,
    update_snapshots: bool,
    script_args: Option<Vec<String>>,
    script_file: Option<String>,
    deferred_trace_frames: Vec<(String, usize)>,
    deferred_error_file: Option<String>,
    execute_depth: usize,
    scheduler: GreenScheduler,
    use_bytecode_cache: bool,
    pak_mounts: Vec<Rc<crate::bundle::PakArchive>>,
    bundle_mode: crate::bundle::BundleMode,
    bundle_miss_log: RefCell<Vec<String>>,
    fatal_error_active: std::cell::Cell<bool>,
    exit_code: Option<i32>,
    cli_exit_allowed: bool,
}

fn clean_display_path(p: &std::path::Path) -> String {
    let s = p.display().to_string();
    if let Some(rest) = s.strip_prefix("\\\\?\\UNC\\") {
        format!("\\\\{}", rest)
    } else if let Some(rest) = s.strip_prefix("\\\\?\\") {
        rest.to_string()
    } else {
        s
    }
}

impl Drop for VM {
    fn drop(&mut self) {
        modules::reset_runtime_state();
    }
}

impl VM {
    pub fn new() -> Self {
        Self::new_with_sandbox(true)
    }

    pub fn new_with_sandbox(sandboxed: bool) -> Self {
        let raw_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let current_dir = fs::canonicalize(&raw_dir).unwrap_or(raw_dir);
        let sandbox_root = current_dir.clone();
        let permissions = if sandboxed {
            Permissions::sandboxed()
        } else {
            Permissions::unrestricted()
        };
        let instructions_left = permissions.max_instructions.unwrap_or(u64::MAX);
        let budget = Arc::new(BudgetCore::new(
            permissions.max_memory_bytes,
            permissions.max_io_bytes,
        ));
        let mut vm = Self {
            stack: Vec::with_capacity(256),
            frames: Vec::with_capacity(64),
            global_slots: FastMap::default(),
            global_values: Vec::with_capacity(64),
            global_ic: vec![(0, 0, 0, usize::MAX); 1024],
            attr_ic: vec![(0, 0, 0, 0, 0); 1024],
            module_ic: vec![(0, 0, 0, 0, Value::Unit); 512],
            ic_epoch: 1,
            open_upvalues: Vec::new(),
            start_time: Instant::now(),
            current_dir,
            sandbox_root,
            sandboxed,
            permissions,
            module_cache: FastMap::default(),
            loading_modules: HashSet::new(),
            instructions_left,
            step_counter: 0,
            budget,
            run_start: Instant::now(),
            try_handlers: Vec::new(),
            cleanup_stack: Vec::new(),
            spec_results: Vec::new(),
            fmt_depth: 0,
            profile_enabled: false,
            profile_stats: FastMap::default(),
            profile_frames: Vec::new(),
            extra_arg_frames: Vec::new(),
            virtual_time_ms: None,
            update_snapshots: false,
            script_args: None,
            script_file: None,
            deferred_trace_frames: Vec::new(),
            deferred_error_file: None,
            execute_depth: 0,
            scheduler: GreenScheduler::new(),
            use_bytecode_cache: false,
            pak_mounts: Vec::new(),
            bundle_mode: crate::bundle::BundleMode::Hermetic,
            bundle_miss_log: RefCell::new(Vec::new()),
            fatal_error_active: std::cell::Cell::new(false),
            exit_code: None,
            cli_exit_allowed: false,
        };
        vm.register_natives();
        vm
    }

    pub fn set_permissions(&mut self, permissions: Permissions) {
        self.sandboxed = !permissions.allow_all;
        self.instructions_left = permissions.max_instructions.unwrap_or(u64::MAX);
        self.budget
            .configure(permissions.max_memory_bytes, permissions.max_io_bytes);
        self.permissions = permissions;
    }

    pub fn set_current_dir(&mut self, dir: PathBuf) {
        self.current_dir = fs::canonicalize(&dir).unwrap_or(dir);
    }

    pub fn set_sandbox_root(&mut self, dir: PathBuf) {
        self.sandbox_root = fs::canonicalize(&dir).unwrap_or(dir);
    }

    pub fn is_sandboxed(&self) -> bool {
        self.sandboxed
    }

    pub fn mount_pak(&mut self, pak: crate::bundle::PakArchive) {
        self.pak_mounts.push(Rc::new(pak));
    }

    pub fn set_bundle_mode(&mut self, mode: crate::bundle::BundleMode) {
        self.bundle_mode = mode;
    }

    pub fn bundle_mode(&self) -> crate::bundle::BundleMode {
        self.bundle_mode
    }

    pub fn has_mounted_pak(&self) -> bool {
        !self.pak_mounts.is_empty()
    }

    #[allow(dead_code)]
    pub fn bundle_miss_log(&self) -> Vec<String> {
        self.bundle_miss_log.borrow().clone()
    }

    pub fn read_pak_bytes(&self, raw_rel: &str) -> Result<Option<Vec<u8>>, String> {
        let Ok(norm) = crate::bundle::logical_normalize_rel(raw_rel) else {
            return Ok(None);
        };
        for pak in self.pak_mounts.iter().rev() {
            match pak.read_logical(&norm) {
                Ok(Some(bytes)) => return Ok(Some(bytes)),
                Ok(None) => {}
                Err(e) => {
                    if e.contains("E_BUNDLE_CORRUPT") {
                        self.fatal_error_active.set(true);
                    }
                    return Err(e);
                }
            }
        }
        self.bundle_miss_log.borrow_mut().push(norm);
        Ok(None)
    }

    pub fn pak_exists(&self, raw_rel: &str) -> bool {
        let Ok(norm) = crate::bundle::logical_normalize_rel(raw_rel) else {
            return false;
        };
        self.pak_mounts.iter().rev().any(|p| p.has_logical(&norm))
    }

    pub fn pak_is_dir(&self, raw_rel: &str) -> bool {
        let clean = raw_rel.trim();
        let norm_dir = if clean.is_empty() || clean == "." || clean == "./" {
            String::new()
        } else {
            match crate::bundle::logical_normalize_rel(clean) {
                Ok(n) => n,
                Err(_) => return false,
            }
        };
        self.pak_mounts.iter().rev().any(|p| p.is_dir(&norm_dir))
    }

    pub fn pak_list_dir(&self, raw_rel: &str) -> Vec<String> {
        let mut out = Vec::new();
        for p in &self.pak_mounts {
            for item in p.list_dir(raw_rel) {
                if !out.iter().any(|x: &String| x.eq_ignore_ascii_case(&item)) {
                    out.push(item);
                }
            }
        }
        out.sort();
        out
    }

    pub fn pak_all_entry_names(&self) -> Vec<String> {
        let mut out = Vec::new();
        for p in &self.pak_mounts {
            for e in &p.entries {
                if !out.iter().any(|x: &String| x.eq_ignore_ascii_case(&e.name)) {
                    out.push(e.name.clone());
                }
            }
        }
        out.sort();
        out
    }

    pub fn vfs_read_bytes(&mut self, raw: &str) -> Result<crate::bundle::VfsRead, String> {
        if self.pak_mounts.is_empty() {
            return Ok(crate::bundle::VfsRead::DiskPath(self.resolve_read_path(raw)?));
        }
        match self.bundle_mode {
            crate::bundle::BundleMode::Overlay => {
                if let Ok(p) = self.resolve_read_path(raw) {
                    if p.is_file() {
                        return Ok(crate::bundle::VfsRead::DiskPath(p));
                    }
                }
                if let Some(bytes) = self.read_pak_bytes(raw)? {
                    return Ok(crate::bundle::VfsRead::PakBytes(bytes));
                }
                Ok(crate::bundle::VfsRead::DiskPath(self.resolve_read_path(raw)?))
            }
            crate::bundle::BundleMode::Hermetic => {
                if let Some(bytes) = self.read_pak_bytes(raw)? {
                    Ok(crate::bundle::VfsRead::PakBytes(bytes))
                } else {
                    Err(format!(
                        "Bundle hermetic mode: '{}' not found in mounted bundle",
                        raw
                    ))
                }
            }
        }
    }

    pub fn spec_results(&self) -> &[(String, Result<(), String>)] {
        &self.spec_results
    }

    pub fn set_profile(&mut self, enabled: bool) {
        self.profile_enabled = enabled;
    }

    pub fn set_bytecode_cache(&mut self, enabled: bool) {
        self.use_bytecode_cache = enabled;
    }

    #[inline]
    pub fn use_bytecode_cache(&self) -> bool {
        self.use_bytecode_cache
    }

    pub fn can_write_cache_for(&self, source_path: &Path) -> bool {
        if !self.use_bytecode_cache {
            return false;
        }
        if self.permissions.allow_all {
            return true;
        }
        let Some(cache_file) = crate::bytecode::cache_path_for(source_path) else {
            return false;
        };
        let Some(cache_name) = cache_file.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        let parent = match source_path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => self.current_dir.as_path(),
        };
        let abs_parent = if parent.is_absolute() {
            parent.to_path_buf()
        } else {
            self.current_dir.join(parent)
        };
        let Ok(canon_parent) = Self::canonicalize_existing_prefix(&abs_parent) else {
            return false;
        };
        let rel_cache = format!("__askcache__/{}", cache_name);
        self.resolve_path_with_roots_from_internal(
            &canon_parent,
            &rel_cache,
            &self.permissions.allow_write,
            self.permissions.restrict_write_to_explicit_roots,
            false,
            true,
        )
        .is_ok()
    }

    pub fn can_write_cache_path(&self, target_path: &Path) -> bool {
        if !self.use_bytecode_cache {
            return false;
        }
        if self.permissions.allow_all {
            return true;
        }
        let Some(s) = target_path.to_str() else {
            return false;
        };
        let clean = s
            .strip_prefix("\\\\?\\")
            .unwrap_or(s);
        self.resolve_path_with_roots_from_internal(
            &self.current_dir,
            clean,
            &self.permissions.allow_write,
            self.permissions.restrict_write_to_explicit_roots,
            false,
            true,
        )
        .is_ok()
    }

    pub fn set_script_args(&mut self, args: Vec<String>) {
        self.script_args = Some(args);
    }

    pub fn set_script_file(&mut self, path: impl Into<String>) {
        self.script_file = Some(path.into());
    }

    pub(crate) fn script_args_slice(&self) -> Option<&[String]> {
        self.script_args.as_deref()
    }

    pub fn set_deterministic(&mut self, enabled: bool) {
        if enabled {
            self.virtual_time_ms = Some(0);
            crate::modules::random::set_deterministic_seed(0x5EED_0170_2026_0001);
        } else {
            self.virtual_time_ms = None;
        }
    }

    pub fn is_deterministic(&self) -> bool {
        self.virtual_time_ms.is_some()
    }

    pub fn set_update_snapshots(&mut self, enabled: bool) {
        self.update_snapshots = enabled;
    }

    pub fn should_update_snapshots(&self) -> bool {
        self.update_snapshots
    }

    pub fn profile_report(&self) -> Vec<(String, ProfileEntry)> {
        let mut out: Vec<(String, ProfileEntry)> = self
            .profile_stats
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        out.sort_by(|a, b| {
            b.1.total_ns
                .cmp(&a.1.total_ns)
                .then(b.1.steps.cmp(&a.1.steps))
        });
        out
    }

    #[cold]
    #[inline(never)]
    fn push_extra_arg_bits_cold(&mut self, depth: usize, bits: Box<[u64; 3]>) {
        self.extra_arg_frames
            .push((depth, self.scheduler.current_task_id, bits));
    }

    #[cold]
    #[inline(never)]
    fn extra_arg_present_cold(&self, depth: usize, idx: usize) -> bool {
        if idx < 64 || idx >= 256 {
            return false;
        }
        let j = idx - 64;
        let tid = self.scheduler.current_task_id;
        self.extra_arg_frames
            .iter()
            .rev()
            .find(|(d, t, _)| *d == depth && *t == tid)
            .is_some_and(|(_, _, e)| ((e[j >> 6] >> (j & 63)) & 1) != 0)
    }

    #[cold]
    #[inline(never)]
    fn pop_extra_arg_bits_cold(&mut self, popped_depth: usize) {
        let tid = self.scheduler.current_task_id;
        let mut i = self.extra_arg_frames.len();
        while i > 0 {
            i -= 1;
            let (d, t, _) = &self.extra_arg_frames[i];
            if *t == tid && *d >= popped_depth {
                self.extra_arg_frames.remove(i);
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn push_profile_frame_cold(&mut self, depth: usize) {
        self.profile_frames.push((
            depth,
            self.scheduler.current_task_id,
            self.step_counter,
            Instant::now(),
        ));
    }

    #[cold]
    #[inline(never)]
    fn pop_profile_frame_cold(&mut self, name: &str, popped_depth: usize) {
        let tid = self.scheduler.current_task_id;
        let mut idx = self.profile_frames.len();
        while idx > 0 {
            idx -= 1;
            let (d, entry_tid, enter_step, enter_time) = self.profile_frames[idx];
            if entry_tid == tid && d >= popped_depth {
                self.profile_frames.remove(idx);
                if d == popped_depth {
                    self.record_profile(name, enter_step, Some(enter_time));
                    return;
                }
            }
        }
    }

    fn record_profile(&mut self, name: &str, enter_step: u64, enter_time: Option<Instant>) {
        if !self.profile_enabled {
            return;
        }
        let elapsed = enter_time
            .map(|t| t.elapsed().as_nanos().min(u64::MAX as u128) as u64)
            .unwrap_or(0);
        let steps = self.step_counter.saturating_sub(enter_step);
        let entry = self.profile_stats.entry(name.to_string()).or_default();
        entry.calls += 1;
        entry.steps = entry.steps.saturating_add(steps);
        entry.total_ns = entry.total_ns.saturating_add(elapsed);
    }

    pub fn elapsed_ms(&self) -> i64 {
        if let Some(vt) = self.virtual_time_ms {
            vt as i64
        } else {
            self.start_time.elapsed().as_millis() as i64
        }
    }

    pub fn now_unix_ms(&self) -> Result<i64, String> {
        if let Some(vt) = self.virtual_time_ms {
            return Ok(1_700_000_000_000i64.saturating_add(vt as i64));
        }
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_millis() as i64;
        Ok(ms)
    }

    fn current_clock_ms(&self) -> u64 {
        if let Some(vt) = self.virtual_time_ms {
            vt
        } else {
            self.run_start.elapsed().as_millis() as u64
        }
    }

    pub fn check_timeout(&self) -> Result<(), String> {
        if let Some(limit_ms) = self.permissions.max_duration_ms {
            if self.current_clock_ms() > limit_ms {
                self.fatal_error_active.set(true);
                return Err(format!("Execution timeout ({} ms exceeded)", limit_ms));
            }
        }
        Ok(())
    }

    pub fn remaining_timeout_ms(&self) -> Option<u64> {
        self.permissions
            .max_duration_ms
            .map(|limit| limit.saturating_sub(self.current_clock_ms()))
    }

    #[inline]
    pub fn budget_core(&self) -> &Arc<BudgetCore> {
        &self.budget
    }

    #[inline]
    pub fn charge_alloc(&mut self, bytes: usize) -> Result<(), String> {
        self.budget.charge_alloc(bytes as u64)
    }

    #[allow(dead_code)]
    pub fn refund_alloc(&mut self, bytes: usize) {
        self.budget.refund_alloc(bytes as u64);
    }

    #[allow(dead_code)]
    pub fn with_temp_charge<F, R>(&self, bytes: usize, f: F) -> Result<R, String>
    where
        F: FnOnce() -> Result<R, String>,
    {
        self.budget.with_temp_charge(bytes as u64, f)
    }

    pub fn charge_io(&mut self, bytes: usize) -> Result<(), String> {
        self.budget.charge_io(bytes as u64)
    }

    #[inline]
    pub(crate) fn flush_steps(&mut self, steps: u64) {
        if steps == 0 {
            return;
        }
        self.step_counter = self.step_counter.wrapping_add(steps);
        if self.permissions.max_instructions.is_some() {
            self.instructions_left = self.instructions_left.saturating_sub(steps);
        }
        self.budget.add_work(steps);
    }

    pub fn charge_work(&mut self, steps: u64) -> Result<(), String> {
        self.budget.add_work(steps);
        if self.permissions.max_instructions.is_some() {
            if self.instructions_left < steps {
                self.instructions_left = 0;
                self.fatal_error_active.set(true);
                return Err("Sandbox instruction limit exceeded".to_string());
            }
            self.instructions_left -= steps;
        }
        self.check_timeout()
    }

    pub fn budget_snapshot(&self) -> (u64, Option<u64>, u64, Option<u64>, Option<u64>) {
        (
            self.budget.used_bytes(),
            self.budget.limit_bytes_opt(),
            self.budget.io_used(),
            self.budget.io_limit_opt(),
            self.permissions
                .max_instructions
                .map(|_| self.instructions_left),
        )
    }

    pub fn budget_snapshot_full(&self) -> BudgetSnapshot {
        BudgetSnapshot {
            memory_used: self.budget.used_bytes(),
            memory_peak: self.budget.peak_bytes(),
            memory_limit: self.budget.limit_bytes_opt(),
            io_used: self.budget.io_used(),
            io_limit: self.budget.io_limit_opt(),
            work_steps: self.budget.work_steps(),
            instructions_left: self
                .permissions
                .max_instructions
                .map(|_| self.instructions_left),
        }
    }

    pub fn set_cli_exit_allowed(&mut self, allowed: bool) {
        self.cli_exit_allowed = allowed;
    }

    pub fn cli_exit_allowed(&self) -> bool {
        self.cli_exit_allowed
    }

    pub fn take_exit_code(&mut self) -> Option<i32> {
        self.exit_code.take()
    }

    pub(crate) fn request_exit(&mut self, code: i32) -> Result<Value, String> {
        self.exit_code = Some(code);
        Err(format!("__ASKANE_EXIT__:{}", code))
    }

    pub fn is_fatal_active(&self) -> bool {
        self.fatal_error_active.get()
            || self.budget.fatal.load(std::sync::atomic::Ordering::Acquire)
            || self.exit_code.is_some()
    }

    pub fn sleep_bounded(&mut self, ms: u64) -> Result<(), String> {
        self.check_timeout()?;
        if self.virtual_time_ms.is_none() && self.is_sandboxed() && ms > 1000 {
            return Err("Sandbox sleep limit is 1000 ms per call".to_string());
        }
        if let Some(vt) = self.virtual_time_ms.as_mut() {
            let next = vt.saturating_add(ms);
            if let Some(limit_ms) = self.permissions.max_duration_ms {
                if next > limit_ms {
                    *vt = limit_ms;
                    self.fatal_error_active.set(true);
                    return Err(format!("Execution timeout ({} ms exceeded)", limit_ms));
                }
            }
            *vt = next;
            return Ok(());
        }
        if let Some(limit_ms) = self.permissions.max_duration_ms {
            let elapsed = self.run_start.elapsed().as_millis() as u64;
            if elapsed.saturating_add(ms) > limit_ms {
                let rem = limit_ms.saturating_sub(elapsed);
                if rem > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(rem));
                }
                self.fatal_error_active.set(true);
                return Err(format!("Execution timeout ({} ms exceeded)", limit_ms));
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(ms));
        Ok(())
    }

    pub fn is_forbidden_ip(ip: std::net::IpAddr) -> bool {
        fn is_forbidden_v4(v4: std::net::Ipv4Addr) -> bool {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || o[0] == 0
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
                || o[0] >= 240
        }
        match ip {
            std::net::IpAddr::V4(v4) => is_forbidden_v4(v4),
            std::net::IpAddr::V6(v6) => {
                if let Some(v4) = v6.to_ipv4_mapped() {
                    return is_forbidden_v4(v4);
                }
                let s = v6.segments();
                v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_multicast()
                    || (s[0] & 0xfe00) == 0xfc00
                    || (s[0] & 0xffc0) == 0xfe80
                    || (s[0] & 0xffc0) == 0xfec0
                    || (s[0] == 0 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0)
            }
        }
    }

    pub fn is_ip_explicitly_allowlisted(&self, ip: std::net::IpAddr) -> bool {
        let Some(allowed) = &self.permissions.allow_net else {
            return false;
        };
        if allowed.is_empty() {
            return false;
        }
        let target_v4 = match ip {
            std::net::IpAddr::V4(v4) => Some(v4),
            std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped(),
        };
        for entry in allowed {
            let raw_host = if let Some(rest) = entry.strip_prefix('[') {
                match rest.find(']') {
                    Some(end) => &rest[..end],
                    None => continue,
                }
            } else if entry.matches(':').count() == 1 {
                entry.split(':').next().unwrap_or("")
            } else {
                entry.as_str()
            };
            if let Ok(parsed) = raw_host.parse::<std::net::IpAddr>() {
                if parsed == ip {
                    return true;
                }
                if let Some(tv4) = target_v4 {
                    let parsed_v4 = match parsed {
                        std::net::IpAddr::V4(v4) => Some(v4),
                        std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped(),
                    };
                    if parsed_v4 == Some(tv4) {
                        return true;
                    }
                }
            }
        }
        false
    }

    pub fn explicit_allowlist_ips(&self) -> Vec<std::net::IpAddr> {
        let Some(allowed) = &self.permissions.allow_net else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in allowed {
            let raw_host = if let Some(rest) = entry.strip_prefix('[') {
                match rest.find(']') {
                    Some(end) => &rest[..end],
                    None => continue,
                }
            } else if entry.matches(':').count() == 1 {
                entry.split(':').next().unwrap_or("")
            } else {
                entry.as_str()
            };
            if let Ok(parsed) = raw_host.parse::<std::net::IpAddr>() {
                out.push(parsed);
            }
        }
        out
    }

    pub fn resolve_and_validate_all_addrs(
        &self,
        host: &str,
        port: u16,
    ) -> Result<Vec<std::net::SocketAddr>, String> {
        use std::net::ToSocketAddrs;
        let host_clean = host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(host);
        if host_clean.is_empty()
            || host_clean.len() > 255
            || host_clean
                .chars()
                .any(|c| c.is_control() || c.is_whitespace() || c == '/' || c == '\\')
        {
            return Err("Invalid or disallowed network address".to_string());
        }
        let authority = if host_clean.contains(':') {
            format!("[{}]:{}", host_clean, port)
        } else {
            format!("{}:{}", host_clean, port)
        };
        self.check_host_port(&authority)?;
        let addrs: Vec<std::net::SocketAddr> = (host_clean, port)
            .to_socket_addrs()
            .map_err(|e| format!("Failed to resolve '{}': {}", authority, e))?
            .collect();
        if addrs.is_empty() {
            return Err(format!("Failed to resolve '{}': no addresses", authority));
        }
        if !self.permissions.allow_all {
            for addr in &addrs {
                if Self::is_forbidden_ip(addr.ip()) && !self.is_ip_explicitly_allowlisted(addr.ip())
                {
                    return Err(format!(
                        "Network access to private/loopback/link-local address '{}' ({}) is blocked in sandbox mode (pass --allow-net={} or --unsafe)",
                        host_clean,
                        addr.ip(),
                        addr.ip()
                    ));
                }
            }
        }
        Ok(addrs)
    }

    pub fn resolve_and_validate_addr(
        &self,
        host: &str,
        port: u16,
    ) -> Result<std::net::SocketAddr, String> {
        self.resolve_and_validate_all_addrs(host, port)
            .map(|addrs| addrs[0])
    }

    pub fn check_host_port(&self, authority: &str) -> Result<(), String> {
        if authority.is_empty()
            || authority.len() > 1024
            || authority.contains('@')
            || authority
                .chars()
                .any(|c| c.is_control() || c.is_whitespace() || c == '\\' || c == '/')
        {
            return Err("Invalid or disallowed network address".to_string());
        }
        let host_only = if authority.starts_with('[') {
            let Some(end) = authority.find(']') else {
                return Err("Invalid or disallowed network address".to_string());
            };
            let tail = &authority[end + 1..];
            if !tail.is_empty() {
                let Some(port_str) = tail.strip_prefix(':') else {
                    return Err("Invalid or disallowed network address".to_string());
                };
                if port_str.parse::<u16>().is_err() {
                    return Err("Invalid or disallowed network address".to_string());
                }
            }
            &authority[..=end]
        } else {
            let mut parts = authority.split(':');
            let host = parts.next().unwrap_or("");
            if host.is_empty() {
                return Err("Invalid or disallowed network address".to_string());
            }
            if let Some(port_str) = parts.next() {
                if parts.next().is_some() || port_str.parse::<u16>().is_err() {
                    return Err("Invalid or disallowed network address".to_string());
                }
            }
            host
        };
        if self.permissions.allow_all {
            return Ok(());
        }
        let Some(allowed) = &self.permissions.allow_net else {
            return Err(
                "Network is disabled in sandbox mode (pass --allow-net or --unsafe)".to_string(),
            );
        };
        if allowed.is_empty() {
            return Ok(());
        }
        let host_unbracketed = host_only
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(host_only);
        if allowed.iter().any(|p| {
            p.eq_ignore_ascii_case(authority)
                || p.eq_ignore_ascii_case(host_only)
                || p.eq_ignore_ascii_case(host_unbracketed)
        }) {
            Ok(())
        } else {
            Err(format!(
                "Network access to '{}' is not allowed (pass --allow-net={})",
                authority, authority
            ))
        }
    }

    pub fn check_net(&self, url: &str) -> Result<(), String> {
        if url.is_empty()
            || url.len() > 8192
            || url
                .chars()
                .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
        {
            return Err("Invalid URL characters or URL size".to_string());
        }
        let rest = url
            .strip_prefix("https://")
            .ok_or_else(|| "Only https:// URLs are allowed".to_string())?;
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        self.check_host_port(authority)
    }

    pub fn check_env(&self, name: &str) -> Result<(), String> {
        if self.permissions.allow_all {
            return Ok(());
        }
        let Some(allowed) = &self.permissions.allow_env else {
            return Err(
                "sys.env() is disabled in sandbox mode (run with --allow-env or --unsafe to allow)"
                    .to_string(),
            );
        };
        if allowed.is_empty() || allowed.iter().any(|k| k == name) {
            Ok(())
        } else {
            Err(format!(
                "sys.env('{}') is disabled in sandbox mode (pass --allow-env={})",
                name, name
            ))
        }
    }

    pub fn check_sys_args(&self) -> Result<(), String> {
        if self.permissions.allow_all || self.permissions.allow_sys_args {
            Ok(())
        } else {
            Err(
                "sys.args() is disabled in sandbox mode (pass --allow-args or --unsafe)"
                    .to_string(),
            )
        }
    }

    pub fn check_clipboard(&self) -> Result<(), String> {
        if self.permissions.allow_all || self.permissions.allow_clipboard {
            Ok(())
        } else {
            Err(
                "clipboard is disabled in sandbox mode (pass --allow-clipboard or --unsafe)"
                    .to_string(),
            )
        }
    }

    pub fn check_input(&self) -> Result<(), String> {
        if self.permissions.allow_all || self.permissions.allow_input {
            Ok(())
        } else {
            Err(
                "global input access is disabled in sandbox mode (pass --allow-input or --unsafe)"
                    .to_string(),
            )
        }
    }

    pub fn check_audio(&self) -> Result<(), String> {
        if self.permissions.allow_all || self.permissions.allow_audio {
            Ok(())
        } else {
            Err(crate::media::audio::err_cap_audio(
                "audio device access is disabled in sandbox mode (pass --allow-audio or --unsafe)",
            ))
        }
    }

    pub fn sleep_checked(&mut self, ms: u64) -> Result<(), String> {
        if let Some(vt) = self.virtual_time_ms.as_mut() {
            let next = vt.saturating_add(ms);
            if let Some(limit_ms) = self.permissions.max_duration_ms {
                if next > limit_ms {
                    *vt = limit_ms;
                    self.fatal_error_active.set(true);
                    return Err(format!("Execution timeout ({} ms exceeded)", limit_ms));
                }
            }
            *vt = next;
            return Ok(());
        }
        let mut rem = ms;
        while rem > 0 {
            self.check_timeout()?;
            let slice = rem.min(50);
            if let Some(limit_ms) = self.permissions.max_duration_ms {
                let elapsed = self.run_start.elapsed().as_millis() as u64;
                if elapsed.saturating_add(slice) > limit_ms {
                    let left = limit_ms.saturating_sub(elapsed);
                    if left > 0 {
                        std::thread::sleep(std::time::Duration::from_millis(left));
                    }
                    self.fatal_error_active.set(true);
                    return Err(format!("Execution timeout ({} ms exceeded)", limit_ms));
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(slice));
            rem -= slice;
        }
        self.check_timeout()
    }

    pub fn check_exec(&self, cmd: &str) -> Result<(), String> {
        if cmd.chars().any(char::is_control) {
            return Err("process.run() command cannot contain control characters".to_string());
        }
        if self.permissions.allow_all {
            return Ok(());
        }
        let Some(allowed) = &self.permissions.allow_exec else {
            return Err(
                "process execution is disabled in sandbox mode (pass --allow-exec or --unsafe)"
                    .to_string(),
            );
        };
        if allowed.is_empty() {
            return Ok(());
        }
        if allowed.iter().any(|c| {
            let has_sep = c.contains('/') || c.contains('\\');
            if !has_sep && (cmd.contains('/') || cmd.contains('\\') || cmd.contains(':')) {
                return false;
            }
            #[cfg(windows)]
            {
                c.eq_ignore_ascii_case(cmd)
            }
            #[cfg(not(windows))]
            {
                c == cmd
            }
        }) {
            Ok(())
        } else {
            Err(format!(
                "process.run('{}') is not allowed (pass --allow-exec={})",
                cmd, cmd
            ))
        }
    }

    pub fn sandbox_root(&self) -> &PathBuf {
        &self.sandbox_root
    }

    pub fn resolve_read_path(&self, input: &str) -> Result<PathBuf, String> {
        if self.has_mounted_pak()
            && self.bundle_mode == crate::bundle::BundleMode::Hermetic
            && !self.permissions.allow_all
            && self.permissions.allow_read.is_none()
        {
            return Err(format!(
                "Bundle hermetic mode: host filesystem read '{}' is disabled",
                input
            ));
        }
        self.resolve_path_with_roots_from_internal(
            &self.current_dir,
            input,
            &self.permissions.allow_read,
            self.permissions.restrict_read_to_explicit_roots,
            false,
            false,
        )
    }

    pub fn resolve_read_path_from(&self, base_dir: &Path, input: &str) -> Result<PathBuf, String> {
        if self.has_mounted_pak()
            && self.bundle_mode == crate::bundle::BundleMode::Hermetic
            && !self.permissions.allow_all
            && self.permissions.allow_read.is_none()
        {
            return Err(format!(
                "Bundle hermetic mode: host filesystem read '{}' is disabled",
                input
            ));
        }
        self.resolve_path_with_roots_from_internal(
            base_dir,
            input,
            &self.permissions.allow_read,
            self.permissions.restrict_read_to_explicit_roots,
            false,
            false,
        )
    }

    pub fn resolve_write_path(&self, input: &str) -> Result<PathBuf, String> {
        self.resolve_path_with_roots_from_internal(
            &self.current_dir,
            input,
            &self.permissions.allow_write,
            self.permissions.restrict_write_to_explicit_roots,
            false,
            false,
        )
    }

    pub fn resolve_write_link_or_path(&self, input: &str) -> Result<PathBuf, String> {
        self.resolve_path_with_roots_from_internal(
            &self.current_dir,
            input,
            &self.permissions.allow_write,
            self.permissions.restrict_write_to_explicit_roots,
            true,
            false,
        )
    }

    fn canonicalize_existing_prefix(path: &Path) -> Result<PathBuf, String> {
        let mut cur = path;
        let mut tail_parts = Vec::new();
        let canonical_base = loop {
            if cur.symlink_metadata().is_ok() {
                break fs::canonicalize(cur).map_err(|e| e.to_string())?;
            }
            let Some(name) = cur.file_name() else {
                return Err("path has no existing ancestor".to_string());
            };
            tail_parts.push(name.to_os_string());
            let Some(parent) = cur.parent() else {
                return Err("path has no existing ancestor".to_string());
            };
            cur = parent;
        };
        let mut existing = canonical_base;
        for part in tail_parts.into_iter().rev() {
            existing.push(part);
        }
        Ok(existing)
    }

    fn normalize_path_lexical(p: &Path, base: &Path) -> Option<Vec<String>> {
        let full = if p.is_absolute() {
            p.to_path_buf()
        } else {
            base.join(p)
        };
        let mut out: Vec<String> = Vec::new();
        for comp in full.components() {
            match comp {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    if out.is_empty() {
                        return None;
                    }
                    if out.last().is_some_and(|s| s == "/" || s.ends_with(':')) {
                        return None;
                    }
                    out.pop();
                }
                std::path::Component::Prefix(prefix) => {
                    let key = match prefix.kind() {
                        std::path::Prefix::Disk(d) | std::path::Prefix::VerbatimDisk(d) => {
                            format!("{}:", (d as char).to_ascii_lowercase())
                        }
                        _ => prefix.as_os_str().to_string_lossy().into_owned(),
                    };
                    out.push(key);
                }
                std::path::Component::RootDir => {
                    out.push("/".to_string());
                }
                std::path::Component::Normal(s) => {
                    let text = s.to_string_lossy();
                    #[cfg(windows)]
                    out.push(text.to_lowercase());
                    #[cfg(not(windows))]
                    out.push(text.into_owned());
                }
            }
        }
        Some(out)
    }

    pub fn verify_final_disk_path_allowed(
        &self,
        final_path: &Path,
        is_write: bool,
        raw_input: &str,
    ) -> Result<(), String> {
        if self.permissions.allow_all {
            return Ok(());
        }
        let (extra_roots, restrict_explicit) = if is_write {
            (
                &self.permissions.allow_write,
                self.permissions.restrict_write_to_explicit_roots,
            )
        } else {
            (
                &self.permissions.allow_read,
                self.permissions.restrict_read_to_explicit_roots,
            )
        };
        if restrict_explicit && extra_roots.is_none() {
            return Err("filesystem access is disabled inside this sandbox block".to_string());
        }
        if let Some(dirs) = extra_roots {
            if dirs.is_empty() {
                return Ok(());
            }
        }
        let stripped = crate::modules::fs::strip_verbatim(final_path);
        let cleaned = Path::new(stripped.as_ref());
        let Some(final_lex) = Self::normalize_path_lexical(cleaned, &self.current_dir) else {
            return Err(format!("path '{}' is outside the sandbox", raw_input));
        };
        if final_lex
            .iter()
            .any(|seg| seg.eq_ignore_ascii_case("__askcache__"))
        {
            return Err(
                "path is outside the sandbox policy (internal cache '__askcache__' is protected)"
                    .to_string(),
            );
        }
        let mut allowed_roots = Vec::new();
        if !restrict_explicit {
            let root =
                fs::canonicalize(&self.sandbox_root).map_err(|e| format!("sandbox root: {}", e))?;
            if let Some(r) = Self::normalize_path_lexical(&root, &self.current_dir) {
                allowed_roots.push(r);
            }
        }
        if let Some(dirs) = extra_roots {
            for dir in dirs {
                let abs = if dir.is_absolute() {
                    dir.to_path_buf()
                } else {
                    self.current_dir.join(dir)
                };
                if let Ok(allowed_root) = Self::canonicalize_existing_prefix(&abs) {
                    if let Some(r) = Self::normalize_path_lexical(&allowed_root, &self.current_dir)
                    {
                        allowed_roots.push(r);
                    }
                }
            }
        }
        if allowed_roots.iter().any(|r| final_lex.starts_with(r)) {
            Ok(())
        } else {
            Err(format!("path '{}' is outside the sandbox", raw_input))
        }
    }

    fn resolve_path_with_roots_from_internal(
        &self,
        base_dir: &Path,
        input: &str,
        extra_roots: &Option<Vec<PathBuf>>,
        restrict_explicit: bool,
        preserve_leaf_symlink: bool,
        allow_internal_cache: bool,
    ) -> Result<PathBuf, String> {
        if input.is_empty() || input.contains('\0') {
            return Err("invalid path".to_string());
        }
        let raw = Path::new(input);
        let candidate = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            base_dir.join(raw)
        };
        if self.permissions.allow_all {
            return Ok(candidate);
        }
        let raw_bytes = input.as_bytes();
        if raw_bytes.len() >= 2
            && matches!(raw_bytes[0], b'/' | b'\\')
            && matches!(raw_bytes[1], b'/' | b'\\')
        {
            return Err("path is outside the sandbox policy (UNC or device namespace)".to_string());
        }
        // Reject Windows device names, alternate data streams, drive-relative paths,
        // and ambiguous names before Win32 can reinterpret them.
        for component in raw.components() {
            match component {
                std::path::Component::Prefix(prefix) => {
                    let is_plain_disk = matches!(prefix.kind(), std::path::Prefix::Disk(_));
                    if !raw.is_absolute() || !is_plain_disk {
                        return Err(
                            "path is outside the sandbox policy (device or UNC prefix)".to_string()
                        );
                    }
                }
                std::path::Component::Normal(name) => {
                    let name = name.to_string_lossy();
                    if !allow_internal_cache && name.eq_ignore_ascii_case("__askcache__") {
                        return Err(
                            "path is outside the sandbox policy (internal cache '__askcache__' is protected)"
                                .to_string(),
                        );
                    }
                    let stem = name
                        .split('.')
                        .next()
                        .unwrap_or("")
                        .trim_end_matches(' ')
                        .to_ascii_uppercase();
                    let is_com_lpt = (stem.starts_with("COM") || stem.starts_with("LPT"))
                        && stem.len() >= 4
                        && stem[3..].chars().all(|c| {
                            c.is_ascii_digit() || matches!(c, '\u{00B9}' | '\u{00B2}' | '\u{00B3}')
                        });
                    if name.contains(':')
                        || name.contains('\0')
                        || name.ends_with(['.', ' '])
                        || matches!(
                            stem.as_str(),
                            "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$" | "CONIN$" | "CONOUT$"
                        )
                        || is_com_lpt
                    {
                        return Err(
                            "path is outside the sandbox policy (device or ambiguous name)"
                                .to_string(),
                        );
                    }
                }
                _ => {}
            }
        }
        if let Some(dirs) = extra_roots {
            if dirs.is_empty() {
                return Ok(candidate);
            }
        }
        let normalize_lexical = |p: &Path, base: &Path| -> Option<Vec<String>> {
            let full = if p.is_absolute() {
                p.to_path_buf()
            } else {
                base.join(p)
            };
            let mut out: Vec<String> = Vec::new();
            for comp in full.components() {
                match comp {
                    std::path::Component::CurDir => {}
                    std::path::Component::ParentDir => {
                        if out.is_empty() {
                            return None;
                        }
                        if out.last().is_some_and(|s| s == "/" || s.ends_with(':')) {
                            return None;
                        }
                        out.pop();
                    }
                    std::path::Component::Prefix(prefix) => {
                        let key = match prefix.kind() {
                            std::path::Prefix::Disk(d) | std::path::Prefix::VerbatimDisk(d) => {
                                format!("{}:", (d as char).to_ascii_lowercase())
                            }
                            _ => prefix.as_os_str().to_string_lossy().into_owned(),
                        };
                        out.push(key);
                    }
                    std::path::Component::RootDir => {
                        out.push("/".to_string());
                    }
                    std::path::Component::Normal(s) => {
                        let text = s.to_string_lossy();
                        #[cfg(windows)]
                        out.push(text.to_lowercase());
                        #[cfg(not(windows))]
                        out.push(text.into_owned());
                    }
                }
            }
            Some(out)
        };

        if restrict_explicit && extra_roots.is_none() {
            return Err("filesystem access is disabled inside this sandbox block".to_string());
        }
        let Some(lexical) = normalize_lexical(raw, base_dir) else {
            return Err(format!("path '{}' is outside the sandbox", input));
        };
        if !allow_internal_cache
            && lexical
                .iter()
                .any(|seg| seg.eq_ignore_ascii_case("__askcache__"))
        {
            return Err(
                "path is outside the sandbox policy (internal cache '__askcache__' is protected)"
                    .to_string(),
            );
        }
        let mut lexical_roots = Vec::new();
        if !restrict_explicit {
            if let Some(r) = normalize_lexical(&self.sandbox_root, base_dir) {
                lexical_roots.push(r);
            }
            if let Ok(canon_root) = fs::canonicalize(&self.sandbox_root) {
                if let Some(r) = normalize_lexical(&canon_root, &self.current_dir) {
                    lexical_roots.push(r);
                }
            }
        }
        if let Some(dirs) = extra_roots {
            for dir in dirs {
                if let Some(r) = normalize_lexical(dir, base_dir) {
                    lexical_roots.push(r);
                }
                let abs = if dir.is_absolute() {
                    dir.to_path_buf()
                } else {
                    self.current_dir.join(dir)
                };
                if let Ok(allowed_root) = Self::canonicalize_existing_prefix(&abs) {
                    if let Some(r) = normalize_lexical(&allowed_root, &self.current_dir) {
                        lexical_roots.push(r);
                    }
                }
            }
        }
        if !lexical_roots.iter().any(|r| lexical.starts_with(r)) {
            return Err(format!("path '{}' is outside the sandbox", input));
        }

        let mut allowed_roots = Vec::new();
        if !restrict_explicit {
            let root =
                fs::canonicalize(&self.sandbox_root).map_err(|e| format!("sandbox root: {}", e))?;
            if let Some(r) = normalize_lexical(&root, &self.current_dir) {
                allowed_roots.push(r);
            }
        }
        if let Some(dirs) = extra_roots {
            for dir in dirs {
                let abs = if dir.is_absolute() {
                    dir.to_path_buf()
                } else {
                    self.current_dir.join(dir)
                };
                if let Ok(allowed_root) = Self::canonicalize_existing_prefix(&abs) {
                    if let Some(r) = normalize_lexical(&allowed_root, &self.current_dir) {
                        allowed_roots.push(r);
                    }
                }
            }
        }

        if preserve_leaf_symlink
            && candidate
                .symlink_metadata()
                .is_ok_and(|m| crate::modules::fs::is_symlink_or_reparse_point(&m))
        {
            let Some(parent) = candidate.parent() else {
                return Err(format!("path '{}' is outside the sandbox", input));
            };
            let Some(name) = candidate.file_name() else {
                return Err(format!("path '{}' is outside the sandbox", input));
            };
            let parent_path = if parent.as_os_str().is_empty() {
                self.current_dir.as_path()
            } else {
                parent
            };
            let canon_parent = Self::canonicalize_existing_prefix(parent_path)
                .map_err(|_| format!("path '{}' is outside the sandbox", input))?;
            let Some(parent_lex) = normalize_lexical(&canon_parent, &self.current_dir) else {
                return Err(format!("path '{}' is outside the sandbox", input));
            };
            if allowed_roots.iter().any(|r| parent_lex.starts_with(r)) {
                return Ok(canon_parent.join(name));
            }
            return Err(format!("path '{}' is outside the sandbox", input));
        }

        // Canonicalize the deepest existing ancestor to catch symlinks/junctions inside the root.
        let existing = Self::canonicalize_existing_prefix(&candidate)
            .map_err(|_| format!("path '{}' is outside the sandbox", input))?;
        let Some(existing_lex) = normalize_lexical(&existing, &self.current_dir) else {
            return Err(format!("path '{}' is outside the sandbox", input));
        };
        if !allow_internal_cache
            && existing_lex
                .iter()
                .any(|seg| seg.eq_ignore_ascii_case("__askcache__"))
        {
            return Err(
                "path is outside the sandbox policy (internal cache '__askcache__' is protected)"
                    .to_string(),
            );
        }
        if allowed_roots.iter().any(|r| existing_lex.starts_with(r)) {
            Ok(existing)
        } else {
            Err(format!("path '{}' is outside the sandbox", input))
        }
    }

    fn register_natives(&mut self) {
        let natives: &[(&str, fn(&mut VM, &[Value]) -> Result<Value, String>)] = &[
            ("print", native_print),
            ("println", native_println),
            ("eprint", native_eprint),
            ("eprintln", native_eprintln),
            ("len", native_len),
            ("push", native_push),
            ("pop", native_pop),
            ("range", native_range),
            ("map", native_map),
            ("filter", native_filter),
            ("reduce", native_reduce),
            ("str", native_str),
            ("int", native_int),
            ("float", native_float),
            ("bytes", native_bytes),
            ("set", native_set),
            ("dict", native_dict),
            ("type_of", native_type_of),
            ("keys", native_keys),
            ("values", native_values),
            ("entries", native_entries),
            ("get", native_get),
            ("remove", native_remove),
            ("sort", native_sort),
            ("reverse", native_reverse),
            ("enumerate", native_enumerate),
            ("zip", native_zip),
            ("take", native_take),
            ("skip", native_skip),
            ("any", native_any),
            ("all", native_all),
            ("find", native_find),
            ("checked_add", native_checked_add),
            ("checked_sub", native_checked_sub),
            ("checked_mul", native_checked_mul),
            ("wrapping_add", native_wrapping_add),
            ("wrapping_sub", native_wrapping_sub),
            ("wrapping_mul", native_wrapping_mul),
            ("is_same", native_is_same),
            ("repr", native_repr),
            ("try_int", native_try_int),
            ("try_float", native_try_float),
            ("is_unit", native_is_unit),
            ("is_int", native_is_int),
            ("is_float", native_is_float),
            ("is_bool", native_is_bool),
            ("is_str", native_is_str),
            ("is_bytes", native_is_bytes),
            ("is_list", native_is_list),
            ("is_dict", native_is_dict),
            ("is_set", native_is_set),
            ("is_fn", native_is_fn),
            ("first", native_first),
            ("last", native_last),
            ("is_empty", native_is_empty),
            ("find_index", native_find_index),
            ("count", native_count),
            ("partition", native_partition),
            ("flat_map", native_flat_map),
            ("take_while", native_take_while),
            ("drop_while", native_drop_while),
            ("zip_longest", native_zip_longest),
            ("min_by", native_min_by),
            ("max_by", native_max_by),
            ("__pairs", native_pairs),
            ("__pipe_map", native_map),
            ("__tag_eval", native_tag_eval),
            ("__run_spec", native_run_spec),
            ("__record_spec", native_record_spec),
            ("unique", native_unique),
            ("flatten", native_flatten),
            ("chunk", native_chunk),
            ("sum", native_sum),
            ("has", native_has),
            ("is_main", native_is_main),
            ("read_line", native_read_line),
            ("read_line_opt", native_read_line_opt),
            ("stdin_read_all", native_stdin_read_all),
            ("stdin_read_bytes", native_stdin_read_bytes),
            ("clock", native_clock),
        ];

        for &(name, func) in natives {
            let val = Value::native_fn(name, func);
            if let Some(&slot) = self.global_slots.get(name) {
                self.global_values[slot] = val;
            } else {
                let slot = self.global_values.len();
                self.global_values.push(val);
                self.global_slots.insert(name.to_string(), slot);
            }
        }
    }

    pub fn run(&mut self, proto: Rc<FunctionProto>) -> Result<Value, String> {
        let base_dir = self.current_dir.clone();
        let source_file = self.script_file.clone();
        self.run_with_source(proto, Some(base_dir), source_file)
    }

    pub fn run_with_base_dir(
        &mut self,
        proto: Rc<FunctionProto>,
        base_dir: Option<PathBuf>,
    ) -> Result<Value, String> {
        let source_file = self.script_file.clone();
        self.run_with_source(proto, base_dir, source_file)
    }

    fn run_with_source(
        &mut self,
        proto: Rc<FunctionProto>,
        base_dir: Option<PathBuf>,
        source_file: Option<String>,
    ) -> Result<Value, String> {
        verify_proto(&proto)?;
        if self.frames.len() >= MAX_CALL_DEPTH || self.loading_modules.len() > 32 {
            return Err("Maximum call/import depth exceeded".to_string());
        }
        if self.frames.is_empty() {
            self.instructions_left = self.permissions.max_instructions.unwrap_or(u64::MAX);
            self.step_counter = 0;
            self.fatal_error_active.set(false);
            self.exit_code = None;
            self.budget
                .reset(self.permissions.max_memory_bytes, self.permissions.max_io_bytes);
            self.run_start = Instant::now();
            if self.virtual_time_ms.is_some() {
                self.virtual_time_ms = Some(0);
            }
            self.try_handlers.clear();
            self.cleanup_stack.clear();
            self.spec_results.clear();
            self.fmt_depth = 0;
            self.deferred_trace_frames.clear();
            self.deferred_error_file = None;
            self.scheduler.reset();
            self.ic_epoch = self.ic_epoch.wrapping_add(1).max(1);
            for slot in &mut self.module_ic {
                slot.4 = Value::Unit;
            }
            if self.profile_enabled {
                self.profile_stats.clear();
                self.profile_frames.clear();
            }
            self.extra_arg_frames.clear();
        }
        let closure = Rc::new(Closure {
            proto,
            upvalues: Vec::new(),
            base_dir,
            source_file,
            captured_policy: None,
        });
        let base_depth = self.frames.len();
        let stack_base = self.stack.len();
        let prev_cleanup_len = self.cleanup_stack.len();
        self.stack.push(Value::Closure(closure.clone()));
        self.frames.push(CallFrame {
            closure,
            ip: 0,
            base: stack_base,
            arg_mask: 0,
        });
        if self.profile_enabled {
            let depth = self.frames.len();
            self.push_profile_frame_cold(depth);
        }

        match self.execute(base_depth) {
            Ok(v) => Ok(v),
            Err(e) => {
                let run_defers = self.exit_code.is_some() || !self.is_fatal_active();
                let _ = self.unwind_cleanups_to_len(prev_cleanup_len, run_defers);
                if base_depth > 0 {
                    self.record_deferred_frames(base_depth);
                }
                let msg = if base_depth == 0 {
                    let mut final_err = e;
                    if !final_err.contains(" (in '") && !final_err.contains(" (imported from '") {
                        let err_file = self.deferred_error_file.take().or_else(|| {
                            self.frames
                                .last()
                                .and_then(|f| f.closure.source_file.clone())
                        });
                        let root_file = self
                            .frames
                            .first()
                            .and_then(|f| f.closure.source_file.as_deref())
                            .or(self.script_file.as_deref());
                        if let Some(ef) = err_file {
                            if root_file != Some(ef.as_str()) {
                                final_err = format!("{} (in '{}')", final_err, ef);
                            }
                        }
                    }
                    let formatted = self.format_stack_trace(&final_err);
                    self.deferred_trace_frames.clear();
                    self.deferred_error_file = None;
                    formatted
                } else {
                    e
                };
                if !self.open_upvalues.is_empty() {
                    self.close_upvalues_from(stack_base);
                }
                self.frames.truncate(base_depth);
                self.stack.truncate(stack_base);
                while self
                    .try_handlers
                    .last()
                    .is_some_and(|h| h.frame_depth > base_depth)
                {
                    self.try_handlers.pop();
                }
                Err(msg)
            }
        }
    }

    fn record_deferred_frames(&mut self, base_depth: usize) {
        if self.deferred_error_file.is_none() {
            self.deferred_error_file = self.frames[base_depth..]
                .last()
                .and_then(|f| f.closure.source_file.clone());
        }
        for frame in self.frames[base_depth..].iter().rev() {
            let line = if frame.ip > 0 {
                frame
                    .closure
                    .proto
                    .chunk
                    .lines
                    .get(frame.ip - 1)
                    .copied()
                    .unwrap_or(0)
            } else {
                0
            };
            self.deferred_trace_frames
                .push((frame.closure.proto.name.clone(), line));
        }
    }

    fn format_stack_trace(&self, err: &str) -> String {
        let mut out = err.to_string();
        for (name, line) in &self.deferred_trace_frames {
            out.push_str(&format!("\n  at {} (line {})", name, line));
        }
        for frame in self.frames.iter().rev() {
            let line = if frame.ip > 0 {
                frame
                    .closure
                    .proto
                    .chunk
                    .lines
                    .get(frame.ip - 1)
                    .copied()
                    .unwrap_or(0)
            } else {
                0
            };
            out.push_str(&format!(
                "\n  at {} (line {})",
                frame.closure.proto.name, line
            ));
        }
        out
    }

    fn build_closure_slots(
        &mut self,
        closure: &Closure,
        pos_args: &[Value],
        kw: Option<(&[String], &[Value])>,
    ) -> Result<(Vec<Value>, (u64, Option<Box<[u64; 3]>>)), String> {
        let total_arity = closure.proto.arity as usize;
        let is_variadic = closure.proto.is_variadic;
        let fixed = if is_variadic {
            total_arity.saturating_sub(1)
        } else {
            total_arity
        };

        if !is_variadic && pos_args.len() > fixed {
            return Err(format!(
                "Expected at most {} arguments to '{}', got {}",
                fixed,
                closure.proto.name,
                pos_args.len()
            ));
        }

        let mut slots = vec![Value::Unit; total_arity];
        let mut arg_mask = 0u64;
        let mut extra_arg_bits = None;
        for (i, v) in pos_args.iter().take(fixed).enumerate() {
            slots[i] = v.clone();
            set_arg_present(&mut arg_mask, &mut extra_arg_bits, i);
        }
        if is_variadic {
            let rest = if pos_args.len() > fixed {
                let extra = &pos_args[fixed..];
                self.charge_alloc(extra.len().saturating_mul(std::mem::size_of::<Value>()))?;
                extra.to_vec()
            } else {
                Vec::new()
            };
            slots[fixed] = Value::list(rest);
            set_arg_present(&mut arg_mask, &mut extra_arg_bits, fixed);
        }

        if let Some((kw_names, kw_vals)) = kw {
            for (kname, kval) in kw_names.iter().zip(kw_vals.iter()) {
                let Some(idx) = closure.proto.param_names[..fixed]
                    .iter()
                    .position(|p| p == kname)
                else {
                    return Err(format!(
                        "Function '{}' got unexpected keyword argument '{}'",
                        closure.proto.name, kname
                    ));
                };
                if arg_is_present(arg_mask, extra_arg_bits.as_deref(), idx) {
                    return Err(format!(
                        "Function '{}' got multiple values for argument '{}'",
                        closure.proto.name, kname
                    ));
                }
                slots[idx] = kval.clone();
                set_arg_present(&mut arg_mask, &mut extra_arg_bits, idx);
            }
        }

        for i in 0..closure.proto.min_arity as usize {
            if !arg_is_present(arg_mask, extra_arg_bits.as_deref(), i) {
                let pname = closure
                    .proto
                    .param_names
                    .get(i)
                    .map(String::as_str)
                    .unwrap_or("?");
                return Err(format!(
                    "Missing required argument '{}' in call to '{}'",
                    pname, closure.proto.name
                ));
            }
        }

        Ok((slots, (arg_mask, extra_arg_bits)))
    }

    fn instantiate_struct(
        &mut self,
        def: &Rc<StructDef>,
        spread: Option<Value>,
        field_names: &[String],
        field_vals: &[Value],
    ) -> Result<Value, String> {
        let base_vals = match &spread {
            Some(Value::StructInstance(inst)) => {
                if !Rc::ptr_eq(&inst.def, def) {
                    return Err(format!(
                        "Struct spread '..' expects '{}', got '{}'",
                        def.name, inst.def.name
                    ));
                }
                Some(inst.fields.borrow().clone())
            }
            Some(other) => {
                return Err(format!(
                    "Struct spread '..' expects '{}', got '{}'",
                    def.name,
                    other.type_name()
                ));
            }
            None => None,
        };

        let mut provided: Vec<Option<Value>> = vec![None; def.field_names.len()];
        for (fname, fval) in field_names.iter().zip(field_vals.iter()) {
            let Some(&idx) = def.field_index.get(fname) else {
                return Err(format!("Struct '{}' has no field '{}'", def.name, fname));
            };
            if provided[idx].is_some() {
                return Err(format!(
                    "Multiple values provided for field '{}' of struct '{}'",
                    fname, def.name
                ));
            }
            provided[idx] = Some(fval.clone());
        }

        let mut out = Vec::with_capacity(def.field_names.len());
        for i in 0..def.field_names.len() {
            let v = if let Some(val) = provided[i].take() {
                val
            } else if let Some(ref b) = base_vals {
                b[i].clone()
            } else if let Some(ref default_fn) = def.field_defaults[i] {
                self.call_value(default_fn.clone(), &[])?
            } else {
                return Err(format!(
                    "Missing required field '{}' for struct '{}'",
                    def.field_names[i], def.name
                ));
            };
            out.push(v);
        }
        self.charge_alloc(
            out.len()
                .saturating_mul(std::mem::size_of::<Value>())
                .max(16),
        )?;
        Ok(Value::StructInstance(Rc::new(StructInstance {
            def: def.clone(),
            fields: RefCell::new(out),
        })))
    }

    fn format_value_protocol(&mut self, val: &Value) -> Result<String, String> {
        if self.fmt_depth < 16 {
            if let Value::StructInstance(inst) = val {
                if let Some(fmt_fn) = inst.def.methods.get("fmt").cloned() {
                    self.fmt_depth += 1;
                    let res = self.call_value(fmt_fn, &[val.clone()]);
                    self.fmt_depth -= 1;
                    let out = res?;
                    return Ok(match &out {
                        Value::Str(s) => s.as_ref().clone(),
                        other => format!("{}", other),
                    });
                }
            }
        }
        Ok(format!("{}", val))
    }

    fn get_attr_value(
        &self,
        obj: Value,
        attr: &str,
        line: usize,
        op_sym: &str,
    ) -> Result<Value, String> {
        match &obj {
            Value::Module(m) => m.exports.borrow().get(attr).cloned().ok_or_else(|| {
                let exports = m.exports.borrow();
                let hint = crate::diag::suggest_similar(attr, exports.keys().map(String::as_str))
                    .map(|s| format!(" (did you mean '{}'?)", s))
                    .unwrap_or_default();
                format!(
                    "[line {}] Module '{}' has no export '{}'{}",
                    line, m.name, attr, hint
                )
            }),
            Value::StructDef(def) => def.methods.get(attr).cloned().ok_or_else(|| {
                format!(
                    "[line {}] Struct '{}' has no static member '{}'",
                    line, def.name, attr
                )
            }),
            Value::StructInstance(inst) => {
                if let Some(&field_idx) = inst.def.field_index.get(attr) {
                    return Ok(inst.fields.borrow()[field_idx].clone());
                }
                if let Some(m) = inst.def.methods.get(attr) {
                    return Ok(Value::BoundMethod(Rc::new(BoundMethod {
                        receiver: obj.clone(),
                        func: m.clone(),
                    })));
                }
                if attr == "to_dict" {
                    return Ok(Value::BoundMethod(Rc::new(BoundMethod {
                        receiver: obj.clone(),
                        func: Value::native_fn("struct.to_dict", method_struct_to_dict),
                    })));
                }
                Err(format!(
                    "[line {}] Struct '{}' has no field or method '{}'",
                    line, inst.def.name, attr
                ))
            }
            Value::Dict(dict) => {
                if let Some(val) = dict.borrow().get(attr).cloned() {
                    return Ok(val);
                }
                if let Some((name, func)) = resolve_builtin_method(&obj, attr) {
                    return Ok(Value::BoundMethod(Rc::new(BoundMethod {
                        receiver: obj,
                        func: Value::native_fn(name, func),
                    })));
                }
                Ok(Value::Unit)
            }
            Value::Vec2(x, y) => match attr {
                "x" => Ok(Value::Float(*x as f64)),
                "y" => Ok(Value::Float(*y as f64)),
                _ => Err(format!(
                    "[line {}] Vec2 has no field '{}'",
                    line, attr
                )),
            },
            Value::Vec3(v) => match attr {
                "x" => Ok(Value::Float(v[0] as f64)),
                "y" => Ok(Value::Float(v[1] as f64)),
                "z" => Ok(Value::Float(v[2] as f64)),
                _ => Err(format!(
                    "[line {}] Vec3 has no field '{}'",
                    line, attr
                )),
            },
            Value::Vec4(v) | Value::Quat(v) => match attr {
                "x" => Ok(Value::Float(v[0] as f64)),
                "y" => Ok(Value::Float(v[1] as f64)),
                "z" => Ok(Value::Float(v[2] as f64)),
                "w" => Ok(Value::Float(v[3] as f64)),
                _ => Err(format!(
                    "[line {}] {} has no field '{}'",
                    line,
                    obj.type_name(),
                    attr
                )),
            },
            Value::Str(_)
            | Value::List(_)
            | Value::Set(_)
            | Value::Bytes(_)
            | Value::Sound(_)
            | Value::Range(_)
            | Value::Buffer(_)
            | Value::Image(_) => {
                if let Some((name, func)) = resolve_builtin_method(&obj, attr) {
                    Ok(Value::BoundMethod(Rc::new(BoundMethod {
                        receiver: obj,
                        func: Value::native_fn(name, func),
                    })))
                } else {
                    Err(format!(
                        "[line {}] Type '{}' has no method '{}'",
                        line,
                        obj.type_name(),
                        attr
                    ))
                }
            }
            other => Err(format!(
                "[line {}] Cannot access '{}{}' on '{}'",
                line,
                op_sym,
                attr,
                other.type_name()
            )),
        }
    }

    pub fn call_value(&mut self, callee: Value, args: &[Value]) -> Result<Value, String> {
        match &callee {
            Value::NativeFn(native) => {
                let enter_step = self.step_counter;
                let enter_time = if self.profile_enabled {
                    Some(Instant::now())
                } else {
                    None
                };
                let res = (native.func)(self, args);
                self.record_profile(native.name, enter_step, enter_time);
                res
            }
            Value::BoundMethod(m) => {
                let mut combined = Vec::with_capacity(1 + args.len());
                combined.push(m.receiver.clone());
                combined.extend_from_slice(args);
                self.call_value(m.func.clone(), &combined)
            }
            Value::StructDef(def) => {
                if args.len() > def.field_names.len() {
                    return Err(format!(
                        "Struct '{}' takes at most {} positional arguments, got {}",
                        def.name,
                        def.field_names.len(),
                        args.len()
                    ));
                }
                let names = &def.field_names[..args.len()];
                self.instantiate_struct(def, None, names, args)
            }
            Value::Closure(closure_ref) => {
                let closure = Rc::clone(closure_ref);
                if self.frames.len() >= MAX_CALL_DEPTH {
                    return Err(format!(
                        "Stack overflow (maximum call depth {} exceeded)",
                        MAX_CALL_DEPTH
                    ));
                }
                let base_depth = self.frames.len();
                let base = self.stack.len();
                let prev_cleanup_len = self.cleanup_stack.len();
                let ((slots, (arg_mask, extra_arg_bits)), closure) =
                    if args.len() == closure.proto.arity as usize && !closure.proto.is_variadic {
                        (
                            (args.to_vec(), make_positional_arg_bits(args.len())),
                            closure,
                        )
                    } else {
                        (self.build_closure_slots(&closure, args, None)?, closure)
                    };
                self.stack.push(Value::Closure(closure.clone()));
                self.stack.extend(slots);
                let new_depth = self.frames.len() + 1;
                self.push_closure_policy_if_needed(&closure, new_depth);
                self.frames.push(CallFrame {
                    closure,
                    ip: 0,
                    base,
                    arg_mask,
                });
                if let Some(extra) = extra_arg_bits {
                    let depth = self.frames.len();
                    self.push_extra_arg_bits_cold(depth, extra);
                }
                if self.profile_enabled {
                    let depth = self.frames.len();
                    self.push_profile_frame_cold(depth);
                }
                match self.execute(base_depth) {
                    Ok(v) => Ok(v),
                    Err(e) => {
                        let run_defers = self.exit_code.is_some() || !self.is_fatal_active();
                        let _ = self.unwind_cleanups_to_len(prev_cleanup_len, run_defers);
                        if base_depth > 0 {
                            self.record_deferred_frames(base_depth);
                        } else {
                            self.deferred_trace_frames.clear();
                            self.deferred_error_file = None;
                        }
                        if !self.open_upvalues.is_empty() {
                            self.close_upvalues_from(base);
                        }
                        if !self.extra_arg_frames.is_empty() {
                            self.pop_extra_arg_bits_cold(base_depth + 1);
                        }
                        self.frames.truncate(base_depth);
                        self.stack.truncate(base);
                        while self
                            .try_handlers
                            .last()
                            .is_some_and(|h| h.frame_depth > base_depth)
                        {
                            self.try_handlers.pop();
                        }
                        Err(e)
                    }
                }
            }
            other => Err(format!("Cannot call value of type '{}'", other.type_name())),
        }
    }

    fn execute(&mut self, target_depth: usize) -> Result<Value, String> {
        self.execute_depth += 1;
        let res = 'exec: loop {
            match self.execute_fast(target_depth) {
                Ok(val) => break 'exec Ok(val),
                Err(mut err) => 'dispatch_err: loop {
                    if self.is_fatal_active() {
                        break 'exec Err(err);
                    }
                    if let Some(handler) = self.try_handlers.last().cloned() {
                        if handler.frame_depth > target_depth {
                            self.try_handlers.pop();
                            if self.cleanup_stack.len() > handler.cleanup_len {
                                if let Err(cleanup_err) =
                                    self.unwind_cleanups_to_len(handler.cleanup_len, true)
                                {
                                    if self.is_fatal_active() {
                                        break 'exec Err(cleanup_err);
                                    }
                                    err = cleanup_err;
                                }
                            }
                            if !self.extra_arg_frames.is_empty() {
                                self.pop_extra_arg_bits_cold(handler.frame_depth + 1);
                            }
                            if !self.profile_frames.is_empty() {
                                let cur_task = self.scheduler.current_task_id;
                                self.profile_frames
                                    .retain(|&(d, tid, _, _)| tid != cur_task || d <= handler.frame_depth);
                            }
                            self.frames.truncate(handler.frame_depth);
                            if !self.open_upvalues.is_empty() {
                                self.close_upvalues_from(handler.stack_len);
                            }
                            self.stack.truncate(handler.stack_len);
                            self.stack.push(Value::from_str(err));
                            self.frames.last_mut().unwrap().ip = handler.catch_ip;
                            self.deferred_trace_frames.clear();
                            self.deferred_error_file = None;
                            break 'dispatch_err;
                        }
                    }
                    if target_depth == 0 && self.scheduler.current_task_id != 0 {
                        let _ = self.unwind_cleanups_to_len(0, true);
                        match self.finish_current_green_task(Err(err)) {
                            Ok(()) => break 'dispatch_err,
                            Err(sched_err) => {
                                err = sched_err;
                                continue 'dispatch_err;
                            }
                        }
                    }
                    break 'exec Err(err);
                },
            }
        };
        self.execute_depth -= 1;
        res
    }

    #[inline(always)]
    fn compute_sync_limit_capped(&self) -> u64 {
        const UNBOUNDED_BATCH: u64 = 1 << 50;
        let instr_cap = if self.permissions.max_instructions.is_some() {
            self.instructions_left
        } else {
            UNBOUNDED_BATCH
        };
        let timeout_cap = if self.permissions.max_duration_ms.is_some() {
            4096 - (self.step_counter & 4095)
        } else {
            UNBOUNDED_BATCH
        };
        instr_cap.min(timeout_cap)
    }

    #[cold]
    #[inline(never)]
    fn sync_budget_cold(
        &mut self,
        batch_origin: &mut u64,
        budget_rem: &mut u64,
        needed: u64,
    ) -> Result<(), String> {
        if self.permissions.max_instructions.is_some() && self.instructions_left < needed {
            self.instructions_left = 0;
            self.fatal_error_active.set(true);
            return Err("Sandbox instruction limit exceeded".to_string());
        }
        if let Some(limit_ms) = self.permissions.max_duration_ms {
            if self.current_clock_ms() > limit_ms {
                self.fatal_error_active.set(true);
                return Err(format!("Execution timeout ({} ms exceeded)", limit_ms));
            }
        }
        let lim = self.compute_sync_limit_capped();
        if self.permissions.max_instructions.is_some() && lim < needed {
            self.instructions_left = 0;
            return Err("Sandbox instruction limit exceeded".to_string());
        }
        *batch_origin = lim;
        *budget_rem = lim;
        Ok(())
    }

    fn execute_fast(&mut self, target_depth: usize) -> Result<Value, String> {
        let cur_closure = self.frames.last().unwrap().closure.clone();
        self.execute_fast_inner(target_depth, cur_closure)
    }

    fn execute_fast_inner(
        &mut self,
        target_depth: usize,
        mut cur_closure: Rc<Closure>,
    ) -> Result<Value, String> {
        let mut cur_base;
        let mut ip;
        let mut proto_id: u64;
        {
            let f = self.frames.last().unwrap();
            cur_base = f.base;
            ip = f.ip;
            proto_id = cur_closure.proto.ic_id;
        }
        let mut batch_origin: u64 = self.compute_sync_limit_capped();
        let mut budget_rem: u64 = batch_origin;

        macro_rules! flush_only {
            () => {
                let done = batch_origin - budget_rem;
                if done > 0 {
                    self.flush_steps(done);
                }
            };
        }
        macro_rules! flush_vm_steps {
            () => {
                let done = batch_origin - budget_rem;
                if done > 0 {
                    self.flush_steps(done);
                    batch_origin = budget_rem;
                }
            };
        }
        macro_rules! refresh_sync_limit {
            () => {
                let lim = self.compute_sync_limit_capped();
                batch_origin = lim;
                budget_rem = lim;
            };
        }

        let res: Result<Value, String> = 'vm_loop: loop {
            macro_rules! try_vm {
                ($e:expr) => {
                    match $e {
                        Ok(v) => v,
                        Err(e) => break 'vm_loop Err(e),
                    }
                };
            }
            macro_rules! bail_vm {
                ($e:expr) => {
                    break 'vm_loop Err($e)
                };
            }
            macro_rules! charge_extra {
                ($extra:expr) => {
                    if budget_rem < $extra {
                        flush_vm_steps!();
                        try_vm!(self.sync_budget_cold(&mut batch_origin, &mut budget_rem, $extra));
                    }
                    budget_rem -= $extra;
                };
            }
            if budget_rem == 0 {
                flush_vm_steps!();
                try_vm!(self.sync_budget_cold(&mut batch_origin, &mut budget_rem, 1));
            }
            budget_rem -= 1;
            let op_ip = ip;
            let op = cur_closure.proto.chunk.code[op_ip];
            ip += 1;
            let chunk = &cur_closure.proto.chunk;

            match op {
                Op::Constant(idx) => {
                    let val = match &chunk.constants[idx as usize] {
                        Constant::Int(v) => Value::Int(*v),
                        Constant::Float(v) => Value::Float(*v),
                        Constant::Str(s) => Value::Str(Rc::clone(s)),
                        Constant::Bytes(b) => Value::Bytes(Rc::new(b.clone())),
                        Constant::Function(_) | Constant::Struct(_) => {
                            unreachable!(
                                "Function/struct constant cannot be loaded via Op::Constant"
                            )
                        }
                    };
                    self.stack.push(val);
                }
                Op::ConstInt(imm) => self.stack.push(Value::Int(imm as i64)),
                Op::Unit => self.stack.push(Value::Unit),
                Op::True => self.stack.push(Value::Bool(true)),
                Op::False => self.stack.push(Value::Bool(false)),
                Op::Pop => {
                    self.stack.pop();
                }
                Op::Dup => {
                    let v = self.stack.last().unwrap().clone();
                    self.stack.push(v);
                }
                Op::Dup2 => {
                    let len = self.stack.len();
                    let a = self.stack[len - 2].clone();
                    let b = self.stack[len - 1].clone();
                    self.stack.push(a);
                    self.stack.push(b);
                }
                Op::GetLocal(slot) => {
                    let val = self.stack[cur_base + slot as usize].clone();
                    self.stack.push(val);
                }
                Op::SetLocal(slot) => {
                    let val = self.stack.last().unwrap().clone();
                    self.stack[cur_base + slot as usize] = val;
                }
                Op::AddLocalInt(slot, imm) => {
                    let imm64 = imm as i64;
                    if let Value::Int(x) = &self.stack[cur_base + slot as usize] {
                        self.stack.push(Value::Int(x.wrapping_add(imm64)));
                    } else {
                        let a = self.stack[cur_base + slot as usize].clone();
                        let line = chunk.lines[op_ip];
                        match a {
                            Value::Float(x) => self.stack.push(Value::Float(x + (imm64 as f64))),
                            other => bail_vm!(err_arith_int(line, "add", &other)),
                        }
                    }
                }
                Op::SubLocalInt(slot, imm) => {
                    let imm64 = imm as i64;
                    if let Value::Int(x) = &self.stack[cur_base + slot as usize] {
                        self.stack.push(Value::Int(x.wrapping_sub(imm64)));
                    } else {
                        let a = self.stack[cur_base + slot as usize].clone();
                        let line = chunk.lines[op_ip];
                        match a {
                            Value::Float(x) => self.stack.push(Value::Float(x - (imm64 as f64))),
                            other => bail_vm!(err_arith_int(line, "subtract", &other)),
                        }
                    }
                }
                Op::LtLocalInt(slot, imm) => {
                    let imm64 = imm as i64;
                    if let Value::Int(x) = &self.stack[cur_base + slot as usize] {
                        self.stack.push(Value::Bool(*x < imm64));
                    } else {
                        let a = &self.stack[cur_base + slot as usize];
                        let line = chunk.lines[op_ip];
                        match a {
                            Value::Float(x) => self.stack.push(Value::Bool(*x < (imm64 as f64))),
                            other => bail_vm!(err_cmp_int(line, other)),
                        }
                    }
                }
                Op::LeLocalInt(slot, imm) => {
                    let imm64 = imm as i64;
                    if let Value::Int(x) = &self.stack[cur_base + slot as usize] {
                        self.stack.push(Value::Bool(*x <= imm64));
                    } else {
                        let a = &self.stack[cur_base + slot as usize];
                        let line = chunk.lines[op_ip];
                        match a {
                            Value::Float(x) => self.stack.push(Value::Bool(*x <= (imm64 as f64))),
                            other => bail_vm!(err_cmp_int(line, other)),
                        }
                    }
                }
                Op::AddLocals(a, b) => {
                    let va = &self.stack[cur_base + a as usize];
                    let vb = &self.stack[cur_base + b as usize];
                    if let (Value::Int(x), Value::Int(y)) = (va, vb) {
                        self.stack.push(Value::Int(x.wrapping_add(*y)));
                    } else {
                        let lhs = va.clone();
                        let rhs = vb.clone();
                        self.stack.push(lhs);
                        self.stack.push(rhs);
                        try_vm!(self.execute_add(chunk.lines[op_ip]));
                    }
                }
                Op::SubLocals(a, b) => {
                    let va = &self.stack[cur_base + a as usize];
                    let vb = &self.stack[cur_base + b as usize];
                    if let (Value::Int(x), Value::Int(y)) = (va, vb) {
                        self.stack.push(Value::Int(x.wrapping_sub(*y)));
                    } else {
                        let lhs = va.clone();
                        let rhs = vb.clone();
                        self.stack.push(lhs);
                        self.stack.push(rhs);
                        let line = chunk.lines[op_ip];
                        try_vm!(self.numeric_op(line, i64::wrapping_sub, |x, y| x - y, "subtract"));
                    }
                }
                Op::LtLocals(a, b) => {
                    let va = &self.stack[cur_base + a as usize];
                    let vb = &self.stack[cur_base + b as usize];
                    if let (Value::Int(x), Value::Int(y)) = (va, vb) {
                        self.stack.push(Value::Bool(*x < *y));
                    } else {
                        let lhs = va.clone();
                        let rhs = vb.clone();
                        self.stack.push(lhs);
                        self.stack.push(rhs);
                        let line = chunk.lines[op_ip];
                        try_vm!(self.cmp_op(
                            line,
                            |x, y| x < y,
                            |x, y| x < y,
                            |o| o == std::cmp::Ordering::Less,
                            |x, y| x < y,
                        ));
                    }
                }
                Op::IncLocalPop(slot, delta) => {
                    let pos = cur_base + slot as usize;
                    let delta64 = delta as i64;
                    match &mut self.stack[pos] {
                        Value::Int(x) => *x = x.wrapping_add(delta64),
                        Value::Float(x) => *x += delta64 as f64,
                        other => {
                            let line = chunk.lines[op_ip];
                            bail_vm!(err_arith_int(line, "add", other));
                        }
                    }
                }
                Op::GetUpvalue(slot) => {
                    let uv = &cur_closure.upvalues[slot as usize];
                    let val = match &*uv.borrow() {
                        UpvalueState::Open(idx) => self.stack[*idx].clone(),
                        UpvalueState::Closed(v) => v.clone(),
                    };
                    self.stack.push(val);
                }
                Op::SetUpvalue(slot) => {
                    let uv = &cur_closure.upvalues[slot as usize];
                    let val = self.stack.last().unwrap().clone();
                    let mut state = uv.borrow_mut();
                    match &mut *state {
                        UpvalueState::Open(idx) => self.stack[*idx] = val,
                        UpvalueState::Closed(v) => *v = val,
                    }
                }
                Op::CloseUpvalue => {
                    let slot = self.stack.len() - 1;
                    if !self.open_upvalues.is_empty() {
                        self.close_upvalues_from(slot);
                    }
                    self.stack.pop();
                }
                Op::GetGlobal(idx) => {
                    let ic_idx = ((proto_id as usize).wrapping_mul(31) ^ op_ip) & 1023;
                    let cached = self.global_ic[ic_idx];
                    if cached.0 == self.ic_epoch
                        && cached.1 == proto_id
                        && cached.2 == op_ip
                        && cached.3 < self.global_values.len()
                    {
                        self.stack.push(self.global_values[cached.3].clone());
                    } else {
                        let v = try_vm!(self.cold_get_global_miss(
                            ic_idx,
                            proto_id,
                            op_ip,
                            chunk,
                            idx,
                        ));
                        self.stack.push(v);
                    }
                }
                Op::DefineGlobal(idx) => {
                    let val = self.stack.pop().unwrap();
                    let name = match &chunk.constants[idx as usize] {
                        Constant::Str(s) => s.as_str(),
                        _ => unreachable!(),
                    };
                    if let Some(&slot) = self.global_slots.get(name) {
                        self.global_values[slot] = val;
                    } else {
                        let slot = self.global_values.len();
                        let name_owned = name.to_string();
                        self.global_values.push(val);
                        self.global_slots.insert(name_owned, slot);
                    }
                }
                Op::SetGlobal(idx) => {
                    let name = match &chunk.constants[idx as usize] {
                        Constant::Str(s) => s.as_str(),
                        _ => unreachable!(),
                    };
                    let val = self.stack.last().unwrap().clone();
                    let Some(&slot) = self.global_slots.get(name) else {
                        let line = chunk.lines[op_ip];
                        bail_vm!(err_undef_global(line, name, &self.global_slots));
                    };
                    self.global_values[slot] = val;
                }
                Op::Add => {
                    let len = self.stack.len();
                    if let (Value::Int(x), Value::Int(y)) =
                        (&self.stack[len - 2], &self.stack[len - 1])
                    {
                        let res = x.wrapping_add(*y);
                        self.stack[len - 2] = Value::Int(res);
                        self.stack.pop();
                    } else {
                        try_vm!(self.execute_add(chunk.lines[op_ip]));
                    }
                }
                Op::Sub => {
                    let len = self.stack.len();
                    if let (Value::Int(x), Value::Int(y)) =
                        (&self.stack[len - 2], &self.stack[len - 1])
                    {
                        let res = x.wrapping_sub(*y);
                        self.stack[len - 2] = Value::Int(res);
                        self.stack.pop();
                    } else {
                        let line = chunk.lines[op_ip];
                        try_vm!(self.numeric_op(line, i64::wrapping_sub, |a, b| a - b, "subtract"));
                    }
                }
                Op::Mul => {
                    let len = self.stack.len();
                    if let (Value::Int(x), Value::Int(y)) =
                        (&self.stack[len - 2], &self.stack[len - 1])
                    {
                        let res = x.wrapping_mul(*y);
                        self.stack[len - 2] = Value::Int(res);
                        self.stack.pop();
                    } else {
                        let line = chunk.lines[op_ip];
                        try_vm!(self.numeric_op(line, i64::wrapping_mul, |a, b| a * b, "multiply"));
                    }
                }
                Op::Div => {
                    let len = self.stack.len();
                    match (&self.stack[len - 2], &self.stack[len - 1]) {
                        (Value::Int(_), Value::Int(0)) => {
                            let line = chunk.lines[op_ip];
                            bail_vm!(format!("[line {}] Division by zero", line));
                        }
                        (Value::Int(x), Value::Int(y)) => {
                            let res = x.checked_div(*y).unwrap_or(i64::MIN);
                            self.stack[len - 2] = Value::Int(res);
                            self.stack.pop();
                        }
                        (Value::Float(_), Value::Float(y)) if *y == 0.0 => {
                            let line = chunk.lines[op_ip];
                            bail_vm!(format!("[line {}] Division by zero", line));
                        }
                        (Value::Float(x), Value::Float(y)) => {
                            self.stack[len - 2] = Value::Float(*x / *y);
                            self.stack.pop();
                        }
                        _ => {
                            let line = chunk.lines[op_ip];
                            let b = self.stack.pop().unwrap();
                            let a = self.stack.pop().unwrap();
                            let res = match (a, b) {
                                (Value::Int(x), Value::Float(y)) => {
                                    if y == 0.0 {
                                        bail_vm!(format!("[line {}] Division by zero", line));
                                    }
                                    Value::Float((x as f64) / y)
                                }
                                (Value::Float(x), Value::Int(y)) => {
                                    if y == 0 {
                                        bail_vm!(format!("[line {}] Division by zero", line));
                                    }
                                    Value::Float(x / (y as f64))
                                }
                                (l, r) => try_vm!(self.math_div_op(line, l, r)),
                            };
                            self.stack.push(res);
                        }
                    }
                }
                Op::Mod => {
                    let len = self.stack.len();
                    if let (Value::Int(x), Value::Int(y)) =
                        (&self.stack[len - 2], &self.stack[len - 1])
                    {
                        if *y == 0 {
                            let line = chunk.lines[op_ip];
                            bail_vm!(format!("[line {}] Modulo by zero", line));
                        }
                        let res = x.checked_rem(*y).unwrap_or(0);
                        self.stack[len - 2] = Value::Int(res);
                        self.stack.pop();
                    } else {
                        let line = chunk.lines[op_ip];
                        let b = self.stack.pop().unwrap();
                        let a = self.stack.pop().unwrap();
                        match (a, b) {
                            (Value::Float(x), Value::Float(y)) => {
                                self.stack.push(Value::Float(x % y))
                            }
                            (l, r) => {
                                bail_vm!(format!(
                                    "[line {}] Cannot modulo '{}' and '{}'",
                                    line,
                                    l.type_name(),
                                    r.type_name()
                                ));
                            }
                        }
                    }
                }
                Op::Neg => {
                    let len = self.stack.len();
                    let neg_slow = match &mut self.stack[len - 1] {
                        Value::Int(x) => {
                            *x = x.wrapping_neg();
                            None
                        }
                        Value::Float(x) => {
                            *x = -*x;
                            None
                        }
                        other => Some(other.clone()),
                    };
                    if let Some(other) = neg_slow {
                        let line = chunk.lines[op_ip];
                        let v = try_vm!(self.math_neg_op(line, other));
                        self.stack[len - 1] = v;
                    }
                }
                Op::Not => {
                    let len = self.stack.len();
                    let b = !self.stack[len - 1].is_truthy();
                    self.stack[len - 1] = Value::Bool(b);
                }
                Op::Eq => {
                    let len = self.stack.len();
                    match (&self.stack[len - 2], &self.stack[len - 1]) {
                        (Value::Int(a), Value::Int(b)) => {
                            let eq = a == b;
                            self.stack[len - 2] = Value::Bool(eq);
                            self.stack.pop();
                        }
                        (Value::Bool(a), Value::Bool(b)) => {
                            let eq = a == b;
                            self.stack[len - 2] = Value::Bool(eq);
                            self.stack.pop();
                        }
                        (Value::Str(a), Value::Str(b)) => {
                            let eq = Rc::ptr_eq(a, b) || a == b;
                            self.stack[len - 2] = Value::Bool(eq);
                            self.stack.pop();
                        }
                        (Value::Unit, Value::Unit) => {
                            self.stack[len - 2] = Value::Bool(true);
                            self.stack.pop();
                        }
                        _ => {
                            let line = chunk.lines[op_ip];
                            flush_vm_steps!();
                            self.frames.last_mut().unwrap().ip = ip;
                            let b = self.stack.pop().unwrap();
                            let a = self.stack.pop().unwrap();
                            let eq = try_vm!(a
                                .equals_vm(&b, self)
                                .map_err(|e| format!("[line {}] {}", line, e)));
                            refresh_sync_limit!();
                            self.stack.push(Value::Bool(eq));
                        }
                    }
                }
                Op::Ne => {
                    let len = self.stack.len();
                    match (&self.stack[len - 2], &self.stack[len - 1]) {
                        (Value::Int(a), Value::Int(b)) => {
                            let ne = a != b;
                            self.stack[len - 2] = Value::Bool(ne);
                            self.stack.pop();
                        }
                        (Value::Bool(a), Value::Bool(b)) => {
                            let ne = a != b;
                            self.stack[len - 2] = Value::Bool(ne);
                            self.stack.pop();
                        }
                        (Value::Str(a), Value::Str(b)) => {
                            let ne = !(Rc::ptr_eq(a, b) || a == b);
                            self.stack[len - 2] = Value::Bool(ne);
                            self.stack.pop();
                        }
                        (Value::Unit, Value::Unit) => {
                            self.stack[len - 2] = Value::Bool(false);
                            self.stack.pop();
                        }
                        _ => {
                            let line = chunk.lines[op_ip];
                            flush_vm_steps!();
                            self.frames.last_mut().unwrap().ip = ip;
                            let b = self.stack.pop().unwrap();
                            let a = self.stack.pop().unwrap();
                            let eq = try_vm!(a
                                .equals_vm(&b, self)
                                .map_err(|e| format!("[line {}] {}", line, e)));
                            refresh_sync_limit!();
                            self.stack.push(Value::Bool(!eq));
                        }
                    }
                }
                Op::Lt => {
                    let len = self.stack.len();
                    if let (Value::Int(x), Value::Int(y)) =
                        (&self.stack[len - 2], &self.stack[len - 1])
                    {
                        let res = *x < *y;
                        self.stack[len - 2] = Value::Bool(res);
                        self.stack.pop();
                    } else {
                        let line = chunk.lines[op_ip];
                        try_vm!(self.cmp_op(
                            line,
                            |a, b| a < b,
                            |a, b| a < b,
                            |o| o == std::cmp::Ordering::Less,
                            |a, b| a < b,
                        ));
                    }
                }
                Op::Le => {
                    let len = self.stack.len();
                    if let (Value::Int(x), Value::Int(y)) =
                        (&self.stack[len - 2], &self.stack[len - 1])
                    {
                        let res = *x <= *y;
                        self.stack[len - 2] = Value::Bool(res);
                        self.stack.pop();
                    } else {
                        let line = chunk.lines[op_ip];
                        try_vm!(self.cmp_op(
                            line,
                            |a, b| a <= b,
                            |a, b| a <= b,
                            |o| o != std::cmp::Ordering::Greater,
                            |a, b| a <= b,
                        ));
                    }
                }
                Op::Gt => {
                    let len = self.stack.len();
                    if let (Value::Int(x), Value::Int(y)) =
                        (&self.stack[len - 2], &self.stack[len - 1])
                    {
                        let res = *x > *y;
                        self.stack[len - 2] = Value::Bool(res);
                        self.stack.pop();
                    } else {
                        let line = chunk.lines[op_ip];
                        try_vm!(self.cmp_op(
                            line,
                            |a, b| a > b,
                            |a, b| a > b,
                            |o| o == std::cmp::Ordering::Greater,
                            |a, b| a > b,
                        ));
                    }
                }
                Op::Ge => {
                    let len = self.stack.len();
                    if let (Value::Int(x), Value::Int(y)) =
                        (&self.stack[len - 2], &self.stack[len - 1])
                    {
                        let res = *x >= *y;
                        self.stack[len - 2] = Value::Bool(res);
                        self.stack.pop();
                    } else {
                        let line = chunk.lines[op_ip];
                        try_vm!(self.cmp_op(
                            line,
                            |a, b| a >= b,
                            |a, b| a >= b,
                            |o| o != std::cmp::Ordering::Less,
                            |a, b| a >= b,
                        ));
                    }
                }
                Op::In => {
                    flush_only!();
                    self.frames.last_mut().unwrap().ip = ip;
                    let found = try_vm!(self.cold_op_in(chunk.lines[op_ip]));
                    refresh_sync_limit!();
                    self.stack.push(Value::Bool(found));
                }
                Op::IsNumeric => {
                    let len = self.stack.len();
                    let b = matches!(self.stack[len - 1], Value::Int(_) | Value::Float(_));
                    self.stack[len - 1] = Value::Bool(b);
                }
                Op::Jump(target) => {
                    ip = target;
                }
                Op::JumpIfFalsePop(target) => {
                    let cond = self.stack.pop().unwrap();
                    if !cond.is_truthy() {
                        ip = target;
                    }
                }
                Op::JumpIfFalsePeek(target) => {
                    if !self.stack.last().unwrap().is_truthy() {
                        ip = target;
                    }
                }
                Op::JumpIfTruePeek(target) => {
                    if self.stack.last().unwrap().is_truthy() {
                        ip = target;
                    }
                }
                Op::JumpIfNotUnitPeek(target) => {
                    if !matches!(self.stack.last().unwrap(), Value::Unit) {
                        ip = target;
                    }
                }
                Op::JumpIfArgPresent(arg_idx, target) => {
                    let idx = arg_idx as usize;
                    let present = if idx < 64 {
                        let f = self.frames.last().unwrap();
                        ((f.arg_mask >> idx) & 1) != 0
                    } else {
                        self.extra_arg_present_cold(self.frames.len(), idx)
                    };
                    if present {
                        ip = target;
                    }
                }
                Op::Call(argc) => {
                    let argc_usize = argc as usize;
                    let callee_idx = self.stack.len() - 1 - argc_usize;
                    match &self.stack[callee_idx] {
                        Value::Closure(closure_ref)
                            if closure_ref.proto.arity as usize == argc_usize
                                && !closure_ref.proto.is_variadic
                                && argc_usize <= 64
                                && closure_ref.captured_policy.is_none()
                                && self.frames.len() < MAX_CALL_DEPTH =>
                        {
                            let Value::Closure(closure) =
                                std::mem::replace(&mut self.stack[callee_idx], Value::Unit)
                            else {
                                unreachable!()
                            };
                            let arg_mask = if argc_usize < 64 {
                                (1u64 << argc_usize) - 1
                            } else {
                                u64::MAX
                            };
                            self.frames.last_mut().unwrap().ip = ip;
                            cur_closure = closure.clone();
                            cur_base = callee_idx;
                            ip = 0;
                            proto_id = cur_closure.proto.ic_id;
                            self.frames.push(CallFrame {
                                closure,
                                ip: 0,
                                base: callee_idx,
                                arg_mask,
                            });
                            if self.profile_enabled {
                                flush_vm_steps!();
                                let d = self.frames.len();
                                self.push_profile_frame_cold(d);
                            }
                        }
                        Value::NativeFn(native_rc) if argc_usize <= 3 => {
                            let func = native_rc.func;
                            let name = native_rc.name;
                            flush_only!();
                            self.frames.last_mut().unwrap().ip = ip;
                            let line = chunk.lines[op_ip];
                            let (enter_step, enter_time) = if self.profile_enabled {
                                (self.step_counter, Some(Instant::now()))
                            } else {
                                (0, None)
                            };
                            let res = match argc_usize {
                                0 => {
                                    self.stack.pop();
                                    func(self, &[])
                                }
                                1 => {
                                    let a0 = self.stack.pop().unwrap();
                                    self.stack.pop();
                                    func(self, &[a0])
                                }
                                2 => {
                                    let a1 = self.stack.pop().unwrap();
                                    let a0 = self.stack.pop().unwrap();
                                    self.stack.pop();
                                    func(self, &[a0, a1])
                                }
                                3 => {
                                    let a2 = self.stack.pop().unwrap();
                                    let a1 = self.stack.pop().unwrap();
                                    let a0 = self.stack.pop().unwrap();
                                    self.stack.pop();
                                    func(self, &[a0, a1, a2])
                                }
                                _ => unreachable!(),
                            }
                            .map_err(|e| format!("[line {}] {}", line, e));
                            refresh_sync_limit!();
                            if self.profile_enabled {
                                self.record_profile(name, enter_step, enter_time);
                            }
                            let val = try_vm!(res);
                            if let Some(req) = self.scheduler.pending_yield.take() {
                                try_vm!(self.resume_after_suspend(req, target_depth));
                                let caller = self.frames.last().unwrap();
                                cur_closure = caller.closure.clone();
                                cur_base = caller.base;
                                ip = caller.ip;
                                proto_id = cur_closure.proto.ic_id;
                                refresh_sync_limit!();
                                continue;
                            }
                            self.stack.push(val);
                        }
                        _ => {
                            flush_only!();
                            self.frames.last_mut().unwrap().ip = ip;
                            let line = chunk.lines[op_ip];
                            let pushed = try_vm!(self.cold_op_call_slow(
                                callee_idx,
                                argc_usize,
                                line,
                                target_depth,
                            ));
                            if pushed {
                                let top = self.frames.last().unwrap();
                                cur_closure = top.closure.clone();
                                cur_base = top.base;
                                ip = top.ip;
                                proto_id = cur_closure.proto.ic_id;
                            }
                            refresh_sync_limit!();
                        }
                    }
                }
                Op::TailCall(argc) => {
                    let argc_usize = argc as usize;
                    let callee_idx = self.stack.len() - 1 - argc_usize;
                    let cur_fdepth = self.frames.len();
                    let has_frame_defer = !self.cleanup_stack.is_empty()
                        && self
                            .cleanup_stack
                            .iter()
                            .rev()
                            .take_while(|e| e.frame_depth >= cur_fdepth)
                            .any(|e| matches!(e.kind, CleanupKind::Defer(_)));
                    if let Value::Closure(closure_ref) = &self.stack[callee_idx] {
                        let fixed_fast = closure_ref.proto.arity as usize == argc_usize
                            && !closure_ref.proto.is_variadic;
                        let same_policy = match (&cur_closure.captured_policy, &closure_ref.captured_policy) {
                            (Some(a), Some(b)) => Rc::ptr_eq(a, b),
                            (_, None) => true,
                            (None, Some(_)) => false,
                        };
                        let Value::Closure(closure) =
                            std::mem::replace(&mut self.stack[callee_idx], Value::Unit)
                        else {
                            unreachable!()
                        };
                        if self.frames.len() < 16 || has_frame_defer {
                            if self.frames.len() >= MAX_CALL_DEPTH {
                                bail_vm!(err_call_overflow(chunk.lines[op_ip]));
                            }
                            let (arg_mask, extra_arg_bits) = if fixed_fast {
                                make_positional_arg_bits(argc_usize)
                            } else {
                                let line = chunk.lines[op_ip];
                                self.frames.last_mut().unwrap().ip = ip;
                                let pos_args = self.stack[callee_idx + 1..].to_vec();
                                let (slots, bits) = try_vm!(self
                                    .build_closure_slots(&closure, &pos_args, None)
                                    .map_err(|e| format!("[line {}] {}", line, e)));
                                self.stack.truncate(callee_idx + 1);
                                self.stack.extend(slots);
                                bits
                            };
                            self.frames.last_mut().unwrap().ip = ip;
                            cur_closure = closure.clone();
                            cur_base = callee_idx;
                            ip = 0;
                            proto_id = cur_closure.proto.ic_id;
                            let pushed_policy = closure.captured_policy.is_some();
                            if pushed_policy {
                                flush_vm_steps!();
                                let new_depth = self.frames.len() + 1;
                                self.push_closure_policy_if_needed(&closure, new_depth);
                            }
                            self.frames.push(CallFrame {
                                closure,
                                ip: 0,
                                base: callee_idx,
                                arg_mask,
                            });
                            if let Some(extra) = extra_arg_bits {
                                let d = self.frames.len();
                                self.push_extra_arg_bits_cold(d, extra);
                            }
                            if self.profile_enabled {
                                flush_only!();
                                let d = self.frames.len();
                                self.push_profile_frame_cold(d);
                            }
                            if pushed_policy {
                                refresh_sync_limit!();
                            }
                        } else {
                            let line = chunk.lines[op_ip];
                            self.frames.last_mut().unwrap().ip = ip;
                            if self.profile_enabled {
                                flush_vm_steps!();
                                let prev_name = self.frames.last().unwrap().closure.proto.name.clone();
                                let cur_depth = self.frames.len();
                                self.pop_profile_frame_cold(&prev_name, cur_depth);
                            }
                            if !self.extra_arg_frames.is_empty() {
                                let cur_depth = self.frames.len();
                                self.pop_extra_arg_bits_cold(cur_depth);
                            }
                            let (slots, (arg_mask, extra_arg_bits)) = if fixed_fast {
                                (
                                    self.stack[callee_idx + 1..].to_vec(),
                                    make_positional_arg_bits(argc_usize),
                                )
                            } else {
                                let pos_args = self.stack[callee_idx + 1..].to_vec();
                                try_vm!(self
                                    .build_closure_slots(&closure, &pos_args, None)
                                    .map_err(|e| format!("[line {}] {}", line, e)))
                            };
                            if !self.open_upvalues.is_empty() {
                                self.close_upvalues_from(cur_base);
                            }
                            self.stack.truncate(cur_base);
                            self.stack.push(Value::Unit);
                            self.stack.extend(slots);
                            cur_closure = closure.clone();
                            ip = 0;
                            proto_id = cur_closure.proto.ic_id;
                            let cur_depth = self.frames.len();
                            if !same_policy {
                                flush_vm_steps!();
                                self.push_closure_policy_if_needed(&closure, cur_depth);
                            }
                            let frame = self.frames.last_mut().unwrap();
                            frame.closure = closure;
                            frame.ip = 0;
                            frame.arg_mask = arg_mask;
                            if let Some(extra) = extra_arg_bits {
                                let d = self.frames.len();
                                self.push_extra_arg_bits_cold(d, extra);
                            }
                            if self.profile_enabled {
                                flush_only!();
                                let d = self.frames.len();
                                self.push_profile_frame_cold(d);
                            }
                            if !same_policy {
                                refresh_sync_limit!();
                            }
                        }
                    } else {
                        let line = chunk.lines[op_ip];
                        let callee = std::mem::replace(&mut self.stack[callee_idx], Value::Unit);
                        let args = self.stack[callee_idx + 1..].to_vec();
                        self.stack.truncate(callee_idx);
                        flush_only!();
                        self.frames.last_mut().unwrap().ip = ip;
                        let res = try_vm!(self
                            .call_value(callee, &args)
                            .map_err(|e| format!("[line {}] {}", line, e)));
                        if !self.cleanup_stack.is_empty()
                            && self
                                .cleanup_stack
                                .last()
                                .is_some_and(|e| e.frame_depth >= cur_fdepth)
                        {
                            try_vm!(self.unwind_cleanups_scope(cur_fdepth, 0, true));
                        }
                        refresh_sync_limit!();
                        let frame = self.frames.pop().unwrap();
                        if self.profile_enabled
                            || !self.try_handlers.is_empty()
                            || !self.open_upvalues.is_empty()
                            || !self.extra_arg_frames.is_empty()
                        {
                            let popped_depth = self.frames.len() + 1;
                            self.cold_return_housekeeping(
                                &frame.closure.proto.name,
                                frame.base,
                                popped_depth,
                            );
                        }
                        self.stack.truncate(frame.base);
                        if let Some(req) = self.scheduler.pending_yield.take() {
                            try_vm!(self.resume_after_suspend(req, target_depth));
                            let caller = self.frames.last().unwrap();
                            cur_closure = caller.closure.clone();
                            cur_base = caller.base;
                            ip = caller.ip;
                            proto_id = cur_closure.proto.ic_id;
                            refresh_sync_limit!();
                            continue;
                        }
                        if self.frames.len() == target_depth {
                            if target_depth == 0 && self.scheduler.current_task_id != 0 {
                                try_vm!(self.finish_current_green_task(Ok(res)));
                                let caller = self.frames.last().unwrap();
                                cur_closure = caller.closure.clone();
                                cur_base = caller.base;
                                ip = caller.ip;
                                proto_id = cur_closure.proto.ic_id;
                                refresh_sync_limit!();
                                continue;
                            }
                            break 'vm_loop Ok(res);
                        }
                        self.stack.push(res);
                        let caller = self.frames.last().unwrap();
                        cur_closure = caller.closure.clone();
                        cur_base = caller.base;
                        ip = caller.ip;
                        proto_id = cur_closure.proto.ic_id;
                    }
                }
                Op::CallNamed(pos_argc, kw_idx) => {
                    let line = chunk.lines[op_ip];
                    flush_only!();
                    self.frames.last_mut().unwrap().ip = ip;
                    let pushed = try_vm!(self.cold_op_call_named(
                        chunk,
                        pos_argc,
                        kw_idx,
                        line,
                    ));
                    if pushed {
                        let top = self.frames.last().unwrap();
                        cur_closure = top.closure.clone();
                        cur_base = top.base;
                        ip = top.ip;
                        proto_id = cur_closure.proto.ic_id;
                    }
                    refresh_sync_limit!();
                }
                Op::Closure(idx, uv_idx) => {
                    let proto = match &chunk.constants[idx as usize] {
                        Constant::Function(p) => p.clone(),
                        _ => unreachable!(),
                    };
                    let descs = &chunk.upvalue_lists[uv_idx as usize];
                    let mut upvalues = Vec::with_capacity(descs.len());
                    for desc in descs {
                        if desc.is_local {
                            let slot = cur_base + desc.index as usize;
                            upvalues.push(self.capture_upvalue(slot));
                        } else {
                            upvalues.push(cur_closure.upvalues[desc.index as usize].clone());
                        }
                    }
                    let base_dir = cur_closure.base_dir.clone();
                    let source_file = cur_closure.source_file.clone();
                    let in_sandbox_scope = cur_closure.captured_policy.is_some()
                        || self
                            .cleanup_stack
                            .iter()
                            .any(|e| matches!(e.kind, CleanupKind::Sandbox(_)));
                    let captured_policy = if in_sandbox_scope {
                        Some(Rc::new(self.permissions.clone()))
                    } else {
                        None
                    };
                    self.stack.push(Value::Closure(Rc::new(Closure {
                        proto,
                        upvalues,
                        base_dir,
                        source_file,
                        captured_policy,
                    })));
                }
                Op::MakeList(count) => {
                    let count = count as usize;
                    try_vm!(self.charge_alloc(count.saturating_mul(std::mem::size_of::<Value>())));
                    let start = self.stack.len() - count;
                    let items = self.stack.drain(start..).collect::<Vec<_>>();
                    self.stack.push(Value::list(items));
                }
                Op::MakeDict(count) => {
                    let line = chunk.lines[op_ip];
                    let count = count as usize;
                    try_vm!(self.charge_alloc(count.saturating_mul(64)));
                    let start = self.stack.len() - count * 2;
                    for pair in self.stack[start..].chunks_exact(2) {
                        if !matches!(&pair[0], Value::Str(_)) {
                            let bad_ty = pair[0].type_name().to_string();
                            self.stack.truncate(start);
                            bail_vm!(format!(
                                "[line {}] Dictionary keys must be strings, got '{}'",
                                line, bad_ty
                            ));
                        }
                    }
                    let mut map = new_dict_with_capacity(count);
                    for i in 0..count {
                        let base_i = start + i * 2;
                        let key = match &self.stack[base_i] {
                            Value::Str(s) => s.as_ref().clone(),
                            _ => unreachable!(),
                        };
                        let val = std::mem::replace(&mut self.stack[base_i + 1], Value::Unit);
                        map.insert(key, val);
                    }
                    self.stack.truncate(start);
                    self.stack.push(Value::dict(map));
                }
                Op::MakeStructDef(idx) => {
                    self.cold_op_make_struct_def(chunk, idx);
                }
                Op::InitStruct(has_spread, kw_idx) => {
                    let line = chunk.lines[op_ip];
                    flush_only!();
                    self.frames.last_mut().unwrap().ip = ip;
                    let inst = try_vm!(self.cold_op_init_struct(chunk, has_spread, kw_idx, line));
                    refresh_sync_limit!();
                    self.stack.push(inst);
                }
                Op::GetIndex => {
                    let len = self.stack.len();
                    match (&self.stack[len - 2], &self.stack[len - 1]) {
                        (Value::List(list), Value::Int(i)) if *i >= 0 => {
                            let borrowed = list.borrow();
                            let u = *i as usize;
                            if u >= borrowed.len() {
                                bail_vm!(err_oob(
                                    chunk.lines[op_ip],
                                    "list",
                                    *i,
                                    borrowed.len() as i64
                                ));
                            }
                            let val = borrowed[u].clone();
                            drop(borrowed);
                            self.stack[len - 2] = val;
                            self.stack.pop();
                        }
                        (Value::Dict(dict), Value::Str(key)) => {
                            let val = dict
                                .borrow()
                                .get(key.as_str())
                                .cloned()
                                .unwrap_or(Value::Unit);
                            self.stack[len - 2] = val;
                            self.stack.pop();
                        }
                        _ => {
                            let val = try_vm!(self.cold_get_index_slow(chunk.lines[op_ip]));
                            self.stack.push(val);
                        }
                    }
                }
                Op::Slice(inclusive) => {
                    let res = try_vm!(self.cold_op_slice(inclusive, chunk.lines[op_ip]));
                    self.stack.push(res);
                }
                Op::SetIndex => {
                    let val = self.stack.pop().unwrap();
                    let idx_val = self.stack.pop().unwrap();
                    let obj_val = self.stack.pop().unwrap();
                    match (&obj_val, &idx_val) {
                        (Value::List(list), Value::Int(i)) if *i >= 0 => {
                            let i = *i;
                            let u = i as usize;
                            let mut borrowed = list.borrow_mut();
                            if u >= borrowed.len() {
                                bail_vm!(err_oob(
                                    chunk.lines[op_ip],
                                    "list",
                                    i,
                                    borrowed.len() as i64
                                ));
                            }
                            borrowed[u] = val.clone();
                            self.stack.push(val);
                        }
                        _ => {
                            let res = try_vm!(self.cold_set_index_slow(
                                obj_val,
                                idx_val,
                                val,
                                chunk.lines[op_ip],
                            ));
                            self.stack.push(res);
                        }
                    }
                }
                Op::GetAttr(idx) => {
                    let len = self.stack.len();
                    match &self.stack[len - 1] {
                        Value::Dict(dict) => {
                            let attr_name = match &chunk.constants[idx as usize] {
                                Constant::Str(s) => s.as_str(),
                                _ => unreachable!(),
                            };
                            let hit = dict.borrow().get(attr_name).cloned();
                            if let Some(val) = hit {
                                self.stack[len - 1] = val;
                                continue;
                            }
                            if !matches!(
                                attr_name,
                                "keys"
                                    | "values"
                                    | "entries"
                                    | "has"
                                    | "get"
                                    | "remove"
                                    | "len"
                                    | "is_empty"
                                    | "clear"
                                    | "merge"
                            ) {
                                self.stack[len - 1] = Value::Unit;
                                continue;
                            }
                        }
                        Value::StructInstance(inst) => {
                            let ic_idx = ((proto_id as usize).wrapping_mul(31) ^ op_ip) & 1023;
                            let cached = self.attr_ic[ic_idx];
                            let def_id = inst.def.ic_id;
                            if cached.0 == self.ic_epoch
                                && cached.1 == proto_id
                                && cached.2 == op_ip
                                && cached.3 == def_id
                            {
                                let val = inst.fields.borrow()[cached.4].clone();
                                self.stack[len - 1] = val;
                                continue;
                            }
                            let attr_name = match &chunk.constants[idx as usize] {
                                Constant::Str(s) => s.as_str(),
                                _ => unreachable!(),
                            };
                            if let Some(&field_idx) = inst.def.field_index.get(attr_name) {
                                self.attr_ic[ic_idx] =
                                    (self.ic_epoch, proto_id, op_ip, def_id, field_idx);
                                let val = inst.fields.borrow()[field_idx].clone();
                                self.stack[len - 1] = val;
                                continue;
                            }
                        }
                        Value::Module(m) => {
                            let mic_idx = ((proto_id as usize).wrapping_mul(31) ^ op_ip) & 511;
                            let mod_id = m.ic_id;
                            let cached = &self.module_ic[mic_idx];
                            if cached.0 == self.ic_epoch
                                && cached.1 == proto_id
                                && cached.2 == op_ip
                                && cached.3 == mod_id
                            {
                                let val = cached.4.clone();
                                self.stack[len - 1] = val;
                                continue;
                            }
                            let m_cloned = Rc::clone(m);
                            let attr_name = match &chunk.constants[idx as usize] {
                                Constant::Str(s) => s.as_str(),
                                _ => unreachable!(),
                            };
                            let val = try_vm!(self.cold_module_get_miss(
                                &m_cloned,
                                attr_name,
                                mic_idx,
                                proto_id,
                                op_ip,
                                chunk.lines[op_ip],
                            ));
                            self.stack[len - 1] = val;
                            continue;
                        }
                        _ => {}
                    }
                    let attr = match &chunk.constants[idx as usize] {
                        Constant::Str(s) => s.as_str(),
                        _ => unreachable!(),
                    };
                    let obj = self.stack.pop().unwrap();
                    let val = try_vm!(self.get_attr_value(obj, attr, chunk.lines[op_ip], "."));
                    self.stack.push(val);
                }
                Op::OptGetAttr(idx) => {
                    let obj = self.stack.pop().unwrap();
                    if matches!(obj, Value::Unit) {
                        self.stack.push(Value::Unit);
                    } else {
                        let attr = match &chunk.constants[idx as usize] {
                            Constant::Str(s) => s.as_str(),
                            _ => unreachable!(),
                        };
                        let line = chunk.lines[op_ip];
                        let val = try_vm!(self.get_attr_value(obj, attr, line, "?."));
                        self.stack.push(val);
                    }
                }
                Op::ForPrep(slot, exit_ip) => {
                    let iter_pos = cur_base + slot as usize;
                    let (start_i, end_i) = match &self.stack[iter_pos] {
                        Value::Range(r) => (r.start, r.end),
                        Value::List(l) => (0, l.borrow().len() as i64),
                        Value::Bytes(b) => (0, b.len() as i64),
                        _ => {
                            flush_only!();
                            self.frames.last_mut().unwrap().ip = ip;
                            let res = try_vm!(self.cold_op_for_prep_slow(iter_pos, chunk.lines[op_ip]));
                            refresh_sync_limit!();
                            res
                        }
                    };
                    if start_i >= end_i {
                        ip = exit_ip;
                    } else {
                        self.stack[iter_pos + 1] = Value::Int(start_i);
                        self.stack[iter_pos + 2] = Value::Int(end_i);
                    }
                }
                Op::ForIter(slot, exit_ip) => {
                    let iter_pos = cur_base + slot as usize;
                    let (Value::Int(idx), Value::Int(end)) =
                        (&self.stack[iter_pos + 1], &self.stack[iter_pos + 2])
                    else {
                        bail_vm!(format!(
                            "[line {}] Invalid loop iterator state",
                            chunk.lines[op_ip]
                        ));
                    };
                    let idx = *idx;
                    let end = *end;
                    if idx >= end {
                        ip = exit_ip;
                    } else {
                        let next_idx = idx.wrapping_add(1);
                        let item = match &self.stack[iter_pos] {
                            Value::Range(_) => Value::Int(idx),
                            Value::List(l) => {
                                let b = l.borrow();
                                if idx < 0 || (idx as usize) >= b.len() {
                                    ip = exit_ip;
                                    continue;
                                }
                                b[idx as usize].clone()
                            }
                            Value::Bytes(b) => {
                                if idx < 0 || (idx as usize) >= b.len() {
                                    ip = exit_ip;
                                    continue;
                                }
                                Value::Int(b[idx as usize] as i64)
                            }
                            _ => {
                                bail_vm!(format!(
                                    "[line {}] Invalid iterable in ForIter",
                                    chunk.lines[op_ip]
                                ));
                            }
                        };
                        self.stack[iter_pos + 1] = Value::Int(next_idx);
                        self.stack.push(item);
                    }
                }
                Op::SetAttr(idx) => {
                    let attr = match &chunk.constants[idx as usize] {
                        Constant::Str(s) => s.as_str(),
                        _ => unreachable!(),
                    };
                    let val = self.stack.pop().unwrap();
                    let obj = self.stack.pop().unwrap();
                    match &obj {
                        Value::Dict(dict) => {
                            let mut map = dict.borrow_mut();
                            if let Some(slot) = map.get_mut(attr) {
                                *slot = val.clone();
                            } else {
                                drop(map);
                                try_vm!(self.cold_dict_insert_attr(dict, attr, &val));
                            }
                            self.stack.push(val);
                        }
                        _ => {
                            try_vm!(self.cold_set_attr_other(obj, attr, &val, chunk.lines[op_ip]));
                            self.stack.push(val);
                        }
                    }
                }
                Op::Import(idx, is_path) => {
                    flush_only!();
                    self.frames.last_mut().unwrap().ip = ip;
                    let module = try_vm!(self.cold_op_import(chunk, idx, is_path, chunk.lines[op_ip]));
                    refresh_sync_limit!();
                    self.stack.push(module);
                }
                Op::MakeModule(name_idx, count) => {
                    self.cold_op_make_module(chunk, name_idx, count);
                }
                Op::SetupTry(catch_ip) => {
                    if self.try_handlers.len() >= 1024 {
                        bail_vm!("Maximum nested try depth exceeded".to_string());
                    }
                    self.try_handlers.push(TryHandler {
                        frame_depth: self.frames.len(),
                        stack_len: self.stack.len(),
                        cleanup_len: self.cleanup_stack.len(),
                        catch_ip,
                    });
                }
                Op::PopTry => {
                    let cur_depth = self.frames.len();
                    if self
                        .try_handlers
                        .last()
                        .is_some_and(|h| h.frame_depth == cur_depth)
                    {
                        self.try_handlers.pop();
                    } else {
                        bail_vm!("Bytecode error: PopTry without matching SetupTry in current frame".to_string());
                    }
                }
                Op::Throw => {
                    self.frames.last_mut().unwrap().ip = ip;
                    let val = self.stack.pop().unwrap();
                    bail_vm!(val.to_string());
                }
                Op::PushDefer(scope_depth) => {
                    if self.cleanup_stack.len() >= 4096 {
                        bail_vm!("Maximum active defer/sandbox cleanup depth exceeded".to_string());
                    }
                    let val = self.stack.pop().unwrap();
                    let Value::Closure(ref closure) = val else {
                        bail_vm!("Bytecode error: PushDefer expects closure".to_string());
                    };
                    self.cleanup_stack.push(CleanupEntry {
                        frame_depth: self.frames.len(),
                        scope_depth,
                        kind: CleanupKind::Defer(Rc::clone(closure)),
                    });
                }
                Op::CheckNeeds => {
                    flush_vm_steps!();
                    self.frames.last_mut().unwrap().ip = ip;
                    try_vm!(self.cold_op_checked_builtin(0, chunk.lines[op_ip]));
                    refresh_sync_limit!();
                }
                Op::CloseResource => {
                    flush_vm_steps!();
                    self.frames.last_mut().unwrap().ip = ip;
                    try_vm!(self.cold_op_checked_builtin(1, chunk.lines[op_ip]));
                    refresh_sync_limit!();
                }
                Op::SleepChecked => {
                    flush_vm_steps!();
                    self.frames.last_mut().unwrap().ip = ip;
                    try_vm!(self.cold_op_checked_builtin(2, chunk.lines[op_ip]));
                    refresh_sync_limit!();
                }
                Op::EnterSandbox(scope_depth) => {
                    flush_only!();
                    try_vm!(self.cold_op_enter_sandbox(scope_depth, chunk.lines[op_ip]));
                    refresh_sync_limit!();
                }
                Op::RunCleanups(min_scope) => {
                    if !self.cleanup_stack.is_empty() {
                        flush_only!();
                        self.frames.last_mut().unwrap().ip = ip;
                        let target_frame_depth = self.frames.len();
                        try_vm!(self.unwind_cleanups_scope(target_frame_depth, min_scope, true));
                        refresh_sync_limit!();
                    }
                }
                Op::Return => {
                    if !self.cleanup_stack.is_empty() {
                        let fdepth = self.frames.len();
                        if self
                            .cleanup_stack
                            .last()
                            .is_some_and(|e| e.frame_depth >= fdepth)
                        {
                            flush_only!();
                            self.frames.last_mut().unwrap().ip = ip;
                            try_vm!(self.unwind_cleanups_scope(fdepth, 0, true));
                            refresh_sync_limit!();
                        }
                    }
                    let result = self.stack.pop().unwrap();
                    let frame = self.frames.pop().unwrap();
                    if self.profile_enabled
                        || !self.try_handlers.is_empty()
                        || !self.open_upvalues.is_empty()
                        || !self.extra_arg_frames.is_empty()
                    {
                        if self.profile_enabled {
                            flush_vm_steps!();
                        }
                        let popped_depth = self.frames.len() + 1;
                        self.cold_return_housekeeping(
                            &frame.closure.proto.name,
                            frame.base,
                            popped_depth,
                        );
                    }
                    if self.frames.len() == target_depth {
                        self.stack.truncate(frame.base);
                        if target_depth == 0 && self.scheduler.current_task_id != 0 {
                            flush_only!();
                            try_vm!(self.finish_current_green_task(Ok(result)));
                            let caller = self.frames.last().unwrap();
                            cur_closure = caller.closure.clone();
                            cur_base = caller.base;
                            ip = caller.ip;
                            proto_id = cur_closure.proto.ic_id;
                            refresh_sync_limit!();
                            continue;
                        }
                        break 'vm_loop Ok(result);
                    }
                    self.stack[frame.base] = result;
                    self.stack.truncate(frame.base + 1);
                    let caller = self.frames.last().unwrap();
                    cur_closure = caller.closure.clone();
                    cur_base = caller.base;
                    ip = caller.ip;
                    proto_id = cur_closure.proto.ic_id;
                }
                Op::JumpIfLtLocalInt(slot, imm, target) => {
                    charge_extra!(1);
                    let imm64 = imm as i64;
                    let cond = match &self.stack[cur_base + slot as usize] {
                        Value::Int(x) => *x < imm64,
                        Value::Float(x) => *x < (imm64 as f64),
                        other => bail_vm!(err_cmp_int(chunk.lines[op_ip], other)),
                    };
                    if !cond {
                        ip = target;
                    }
                }
                Op::JumpIfLeLocalInt(slot, imm, target) => {
                    charge_extra!(1);
                    let imm64 = imm as i64;
                    let cond = match &self.stack[cur_base + slot as usize] {
                        Value::Int(x) => *x <= imm64,
                        Value::Float(x) => *x <= (imm64 as f64),
                        other => bail_vm!(err_cmp_int(chunk.lines[op_ip], other)),
                    };
                    if !cond {
                        ip = target;
                    }
                }
                Op::JumpIfGtLocalInt(slot, imm, target) => {
                    charge_extra!(3);
                    let imm64 = imm as i64;
                    let cond = match &self.stack[cur_base + slot as usize] {
                        Value::Int(x) => *x > imm64,
                        Value::Float(x) => *x > (imm64 as f64),
                        other => bail_vm!(err_cmp_int(chunk.lines[op_ip], other)),
                    };
                    if !cond {
                        ip = target;
                    }
                }
                Op::JumpIfLtLocals(a, b, target) => {
                    charge_extra!(1);
                    let va = &self.stack[cur_base + a as usize];
                    let vb = &self.stack[cur_base + b as usize];
                    if let (Value::Int(x), Value::Int(y)) = (va, vb) {
                        if !(*x < *y) {
                            ip = target;
                        }
                    } else {
                        let lhs = va.clone();
                        let rhs = vb.clone();
                        self.stack.push(lhs);
                        self.stack.push(rhs);
                        let line = chunk.lines[op_ip];
                        try_vm!(self.cmp_op(
                            line,
                            |x, y| x < y,
                            |x, y| x < y,
                            |o| o == std::cmp::Ordering::Less,
                            |x, y| x < y,
                        ));
                        if !self.stack.pop().unwrap().is_truthy() {
                            ip = target;
                        }
                    }
                }
                Op::JumpIfLeLocals(a, b, target) => {
                    charge_extra!(3);
                    let va = &self.stack[cur_base + a as usize];
                    let vb = &self.stack[cur_base + b as usize];
                    if let (Value::Int(x), Value::Int(y)) = (va, vb) {
                        if !(*x <= *y) {
                            ip = target;
                        }
                    } else {
                        let lhs = va.clone();
                        let rhs = vb.clone();
                        self.stack.push(lhs);
                        self.stack.push(rhs);
                        let line = chunk.lines[op_ip];
                        try_vm!(self.cmp_op(
                            line,
                            |x, y| x <= y,
                            |x, y| x <= y,
                            |o| o != std::cmp::Ordering::Greater,
                            |x, y| x <= y,
                        ));
                        if !self.stack.pop().unwrap().is_truthy() {
                            ip = target;
                        }
                    }
                }
                Op::GetIndexLocal(obj_slot, idx_slot) => {
                    charge_extra!(2);
                    let obj = &self.stack[cur_base + obj_slot as usize];
                    let idx_v = &self.stack[cur_base + idx_slot as usize];
                    match (obj, idx_v) {
                        (Value::List(list), Value::Int(i)) if *i >= 0 => {
                            let borrowed = list.borrow();
                            let u = *i as usize;
                            if u >= borrowed.len() {
                                bail_vm!(err_oob(
                                    chunk.lines[op_ip],
                                    "list",
                                    *i,
                                    borrowed.len() as i64
                                ));
                            }
                            let val = borrowed[u].clone();
                            drop(borrowed);
                            self.stack.push(val);
                        }
                        (Value::Dict(dict), Value::Str(key)) => {
                            let val = dict
                                .borrow()
                                .get(key.as_str())
                                .cloned()
                                .unwrap_or(Value::Unit);
                            self.stack.push(val);
                        }
                        _ => {
                            let val = try_vm!(self.cold_get_index_local_slow(
                                cur_base + obj_slot as usize,
                                cur_base + idx_slot as usize,
                                chunk.lines[op_ip],
                            ));
                            self.stack.push(val);
                        }
                    }
                }
                Op::SetIndexLocalPop(obj_slot, idx_slot) => {
                    charge_extra!(3);
                    let val = self.stack.pop().unwrap();
                    let obj = &self.stack[cur_base + obj_slot as usize];
                    let idx_v = &self.stack[cur_base + idx_slot as usize];
                    match (obj, idx_v) {
                        (Value::List(list), Value::Int(i)) if *i >= 0 => {
                            let mut borrowed = list.borrow_mut();
                            let u = *i as usize;
                            if u >= borrowed.len() {
                                bail_vm!(err_oob(
                                    chunk.lines[op_ip],
                                    "list",
                                    *i,
                                    borrowed.len() as i64
                                ));
                            }
                            borrowed[u] = val;
                        }
                        (Value::Dict(dict), Value::Str(key)) => {
                            let mut map = dict.borrow_mut();
                            if let Some(slot) = map.get_mut(key.as_str()) {
                                *slot = val;
                            } else {
                                drop(map);
                                let key_owned = match &self.stack[cur_base + idx_slot as usize] {
                                    Value::Str(k) => k.as_ref().clone(),
                                    _ => unreachable!(),
                                };
                                let obj_pos = cur_base + obj_slot as usize;
                                try_vm!(self.cold_set_index_dict_insert(obj_pos, key_owned, val));
                            }
                        }
                        _ => {
                            try_vm!(self.cold_set_index_local_slow(
                                cur_base + obj_slot as usize,
                                cur_base + idx_slot as usize,
                                val,
                                chunk.lines[op_ip],
                            ));
                        }
                    }
                }
                Op::AppendLocalStr(slot, cidx) => {
                    charge_extra!(4);
                    let rhs_rc = match &chunk.constants[cidx as usize] {
                        Constant::Str(s) => s,
                        _ => unreachable!(),
                    };
                    let add_len = rhs_rc.len();
                    match &self.stack[cur_base + slot as usize] {
                        Value::Str(cur_s) => {
                            let new_len = cur_s.len().saturating_add(add_len);
                            if new_len > 64 * 1024 * 1024 {
                                let line = chunk.lines[op_ip];
                                bail_vm!(format!(
                                    "[line {}] String size limit (64 MiB) exceeded",
                                    line
                                ));
                            }
                            let alloc_cost = if Rc::strong_count(cur_s) == 1 {
                                add_len
                            } else {
                                new_len
                            };
                            if alloc_cost > 0 {
                                try_vm!(self.budget.charge_alloc(alloc_cost as u64));
                            }
                            let rhs_str = rhs_rc.as_str();
                            if let Value::Str(rc_s) = &mut self.stack[cur_base + slot as usize] {
                                Rc::make_mut(rc_s).push_str(rhs_str);
                            }
                        }
                        other => {
                            let line = chunk.lines[op_ip];
                            bail_vm!(format!(
                                "[line {}] Cannot add '{}' and 'str'",
                                line,
                                other.type_name()
                            ));
                        }
                    }
                }
                Op::AddLocalsPop(dst, src) => {
                    charge_extra!(4);
                    let pos_a = cur_base + dst as usize;
                    let pos_b = cur_base + src as usize;
                    match (&self.stack[pos_a], &self.stack[pos_b]) {
                        (Value::Int(x), Value::Int(y)) => {
                            let sum = x.wrapping_add(*y);
                            self.stack[pos_a] = Value::Int(sum);
                        }
                        (Value::Float(x), Value::Float(y)) => {
                            let sum = *x + *y;
                            self.stack[pos_a] = Value::Float(sum);
                        }
                        (Value::Int(x), Value::Float(y)) => {
                            let sum = (*x as f64) + *y;
                            self.stack[pos_a] = Value::Float(sum);
                        }
                        (Value::Float(x), Value::Int(y)) => {
                            let sum = *x + (*y as f64);
                            self.stack[pos_a] = Value::Float(sum);
                        }
                        (a, b) => {
                            let lhs = a.clone();
                            let rhs = b.clone();
                            self.stack.push(lhs);
                            self.stack.push(rhs);
                            try_vm!(self.execute_add(chunk.lines[op_ip]));
                            let v = self.stack.pop().unwrap();
                            self.stack[pos_a] = v;
                        }
                    }
                }
                Op::SubLocalsPop(dst, src) => {
                    charge_extra!(4);
                    let pos_a = cur_base + dst as usize;
                    let pos_b = cur_base + src as usize;
                    match (&self.stack[pos_a], &self.stack[pos_b]) {
                        (Value::Int(x), Value::Int(y)) => {
                            let diff = x.wrapping_sub(*y);
                            self.stack[pos_a] = Value::Int(diff);
                        }
                        (Value::Float(x), Value::Float(y)) => {
                            let diff = *x - *y;
                            self.stack[pos_a] = Value::Float(diff);
                        }
                        (Value::Int(x), Value::Float(y)) => {
                            let diff = (*x as f64) - *y;
                            self.stack[pos_a] = Value::Float(diff);
                        }
                        (Value::Float(x), Value::Int(y)) => {
                            let diff = *x - (*y as f64);
                            self.stack[pos_a] = Value::Float(diff);
                        }
                        (a, b) => {
                            let lhs = a.clone();
                            let rhs = b.clone();
                            self.stack.push(lhs);
                            self.stack.push(rhs);
                            let line = chunk.lines[op_ip];
                            try_vm!(self.numeric_op(
                                line,
                                i64::wrapping_sub,
                                |x, y| x - y,
                                "subtract",
                            ));
                            let v = self.stack.pop().unwrap();
                            self.stack[pos_a] = v;
                        }
                    }
                }
                Op::MulLocals(a, b) => {
                    charge_extra!(2);
                    let va = &self.stack[cur_base + a as usize];
                    let vb = &self.stack[cur_base + b as usize];
                    match (va, vb) {
                        (Value::Int(x), Value::Int(y)) => {
                            self.stack.push(Value::Int(x.wrapping_mul(*y)));
                        }
                        (Value::Float(x), Value::Float(y)) => {
                            self.stack.push(Value::Float(*x * *y));
                        }
                        (Value::Int(x), Value::Float(y)) => {
                            self.stack.push(Value::Float((*x as f64) * *y));
                        }
                        (Value::Float(x), Value::Int(y)) => {
                            self.stack.push(Value::Float(*x * (*y as f64)));
                        }
                        _ => {
                            let lhs = va.clone();
                            let rhs = vb.clone();
                            self.stack.push(lhs);
                            self.stack.push(rhs);
                            let line = chunk.lines[op_ip];
                            try_vm!(self.numeric_op(
                                line,
                                i64::wrapping_mul,
                                |x, y| x * y,
                                "multiply",
                            ));
                        }
                    }
                }
            }
        };
        let done = batch_origin - budget_rem;
        if done > 0 {
            self.flush_steps(done);
        }
        if res.is_err() {
            let err_ip = ip.min(cur_closure.proto.chunk.lines.len());
            if let Some(frame) = self.frames.last_mut() {
                if Rc::ptr_eq(&frame.closure, &cur_closure) {
                    frame.ip = err_ip;
                }
            }
        }
        res
    }

    #[cold]
    #[inline(never)]
    fn cold_return_housekeeping(&mut self, name: &str, frame_base: usize, popped_depth: usize) {
        if self.profile_enabled {
            self.pop_profile_frame_cold(name, popped_depth);
        }
        if !self.extra_arg_frames.is_empty() {
            self.pop_extra_arg_bits_cold(popped_depth);
        }
        if !self.try_handlers.is_empty() {
            while self
                .try_handlers
                .last()
                .is_some_and(|h| h.frame_depth > self.frames.len())
            {
                self.try_handlers.pop();
            }
        }
        if !self.open_upvalues.is_empty() {
            self.close_upvalues_from(frame_base);
        }
    }

    #[cold]
    #[inline(never)]
    fn cold_get_global_miss(
        &mut self,
        ic_idx: usize,
        proto_id: u64,
        op_ip: usize,
        chunk: &Chunk,
        idx: u16,
    ) -> Result<Value, String> {
        let name = match &chunk.constants[idx as usize] {
            Constant::Str(s) => s.as_str(),
            _ => unreachable!(),
        };
        let line = chunk.lines[op_ip];
        let slot = self
            .global_slots
            .get(name)
            .copied()
            .ok_or_else(|| err_undef_global(line, name, &self.global_slots))?;
        self.global_ic[ic_idx] = (self.ic_epoch, proto_id, op_ip, slot);
        Ok(self.global_values[slot].clone())
    }

    #[cold]
    #[inline(never)]
    fn cold_op_in(&mut self, line: usize) -> Result<bool, String> {
        let container = self.stack.pop().unwrap();
        let needle = self.stack.pop().unwrap();
        match (&needle, &container) {
            (Value::Str(sub), Value::Str(s)) => Ok(s.contains(sub.as_str())),
            (Value::Int(byte), Value::Bytes(b)) => {
                Ok((0..=255).contains(byte) && b.contains(&(*byte as u8)))
            }
            (Value::Bytes(sub), Value::Bytes(b)) => {
                if sub.is_empty() {
                    return Ok(true);
                }
                if sub.len() > b.len() {
                    return Ok(false);
                }
                let mut steps: u64 = 0;
                for w in b.windows(sub.len()) {
                    steps = steps.saturating_add(1);
                    if steps & 4095 == 0 {
                        self.charge_work(4096)
                            .map_err(|e| format!("[line {}] {}", line, e))?;
                        self.check_timeout()
                            .map_err(|e| format!("[line {}] {}", line, e))?;
                    }
                    if w == sub.as_slice() {
                        return Ok(true);
                    }
                }
                let rem = steps & 4095;
                if rem > 0 {
                    self.charge_work(rem)
                        .map_err(|e| format!("[line {}] {}", line, e))?;
                }
                Ok(false)
            }
            (_, Value::List(l)) => {
                let items = l.borrow().clone();
                for item in items.iter() {
                    if item
                        .equals_vm(&needle, self)
                        .map_err(|e| format!("[line {}] {}", line, e))?
                    {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            (_, Value::Set(s)) => Ok(s.borrow().contains(&needle)),
            (Value::Str(k), Value::Dict(d)) => Ok(d.borrow().contains_key(k.as_str())),
            (Value::Int(n), Value::Range(r)) => Ok(*n >= r.start && *n < r.end),
            (_, Value::StructInstance(inst)) => {
                let Some(method) = inst.def.methods.get("contains").cloned() else {
                    return Err(format!(
                        "[line {}] Cannot check '{}' in '{}'",
                        line,
                        needle.type_name(),
                        inst.def.name
                    ));
                };
                let res = self
                    .call_value(method, &[Value::StructInstance(Rc::clone(inst)), needle])
                    .map_err(|e| format!("[line {}] {}", line, e))?;
                Ok(res.is_truthy())
            }
            (n, c) => Err(format!(
                "[line {}] Cannot check '{}' in '{}'",
                line,
                n.type_name(),
                c.type_name()
            )),
        }
    }

    #[cold]
    #[inline(never)]
    fn cold_op_call_slow(
        &mut self,
        callee_idx: usize,
        argc_usize: usize,
        line: usize,
        target_depth: usize,
    ) -> Result<bool, String> {
        let callee = std::mem::replace(&mut self.stack[callee_idx], Value::Unit);
        match &callee {
            Value::Closure(closure_ref) => {
                let closure = Rc::clone(closure_ref);
                if self.frames.len() >= MAX_CALL_DEPTH {
                    return Err(err_call_overflow(line));
                }
                let fixed_fast = closure.proto.arity as usize == argc_usize
                    && !closure.proto.is_variadic;
                let (arg_mask, extra_arg_bits) = if fixed_fast {
                    make_positional_arg_bits(argc_usize)
                } else {
                    let pos_args = self.stack[callee_idx + 1..].to_vec();
                    let (slots, bits) = self
                        .build_closure_slots(&closure, &pos_args, None)
                        .map_err(|e| format!("[line {}] {}", line, e))?;
                    self.stack.truncate(callee_idx + 1);
                    self.stack.extend(slots);
                    bits
                };
                let new_depth = self.frames.len() + 1;
                self.push_closure_policy_if_needed(&closure, new_depth);
                self.frames.push(CallFrame {
                    closure,
                    ip: 0,
                    base: callee_idx,
                    arg_mask,
                });
                if let Some(extra) = extra_arg_bits {
                    let d = self.frames.len();
                    self.push_extra_arg_bits_cold(d, extra);
                }
                if self.profile_enabled {
                    let d = self.frames.len();
                    self.push_profile_frame_cold(d);
                }
                Ok(true)
            }
            Value::NativeFn(native_rc) => {
                let func = native_rc.func;
                let name = native_rc.name;
                let enter_step = self.step_counter;
                let enter_time = if self.profile_enabled {
                    Some(Instant::now())
                } else {
                    None
                };
                let args: Vec<Value> = self.stack.drain(callee_idx + 1..).collect();
                self.stack.truncate(callee_idx);
                let res = func(self, &args).map_err(|e| format!("[line {}] {}", line, e));
                if self.profile_enabled {
                    self.record_profile(name, enter_step, enter_time);
                }
                let val = res?;
                if let Some(req) = self.scheduler.pending_yield.take() {
                    self.resume_after_suspend(req, target_depth)?;
                    return Ok(true);
                }
                self.stack.push(val);
                Ok(false)
            }
            Value::BoundMethod(m) => {
                let mut combined = Vec::with_capacity(1 + argc_usize);
                combined.push(m.receiver.clone());
                combined.extend(self.stack.drain(callee_idx + 1..));
                self.stack.truncate(callee_idx);
                let func = m.func.clone();
                match &func {
                    Value::Closure(closure_ref) => {
                        let closure = Rc::clone(closure_ref);
                        if self.frames.len() >= MAX_CALL_DEPTH {
                            return Err(err_call_overflow(line));
                        }
                        let (slots, (arg_mask, extra_arg_bits)) = self
                            .build_closure_slots(&closure, &combined, None)
                            .map_err(|e| format!("[line {}] {}", line, e))?;
                        self.stack.push(Value::Unit);
                        self.stack.extend(slots);
                        let new_depth = self.frames.len() + 1;
                        self.push_closure_policy_if_needed(&closure, new_depth);
                        self.frames.push(CallFrame {
                            closure,
                            ip: 0,
                            base: callee_idx,
                            arg_mask,
                        });
                        if let Some(extra) = extra_arg_bits {
                            let d = self.frames.len();
                            self.push_extra_arg_bits_cold(d, extra);
                        }
                        if self.profile_enabled {
                            let d = self.frames.len();
                            self.push_profile_frame_cold(d);
                        }
                        Ok(true)
                    }
                    other => {
                        let res = self
                            .call_value(other.clone(), &combined)
                            .map_err(|e| format!("[line {}] {}", line, e))?;
                        if let Some(req) = self.scheduler.pending_yield.take() {
                            self.resume_after_suspend(req, target_depth)?;
                            return Ok(true);
                        }
                        self.stack.push(res);
                        Ok(false)
                    }
                }
            }
            Value::StructDef(def) => {
                let args: Vec<Value> = self.stack.drain(callee_idx + 1..).collect();
                self.stack.truncate(callee_idx);
                if args.len() > def.field_names.len() {
                    return Err(format!(
                        "[line {}] Struct '{}' takes at most {} positional arguments, got {}",
                        line,
                        def.name,
                        def.field_names.len(),
                        args.len()
                    ));
                }
                let names = def.field_names[..args.len()].to_vec();
                let res = self
                    .instantiate_struct(&def, None, &names, &args)
                    .map_err(|e| format!("[line {}] {}", line, e))?;
                self.stack.push(res);
                Ok(false)
            }
            other => Err(err_call_type(line, &other)),
        }
    }

    #[cold]
    #[inline(never)]
    fn cold_op_call_named(
        &mut self,
        chunk: &Chunk,
        pos_argc: u8,
        kw_idx: u16,
        line: usize,
    ) -> Result<bool, String> {
        let pos_argc = pos_argc as usize;
        let kw_names = chunk.kw_lists[kw_idx as usize].clone();
        let kw_len = kw_names.len();
        let total_argc = pos_argc + kw_len;
        let callee_idx = self.stack.len() - 1 - total_argc;
        let callee = std::mem::replace(&mut self.stack[callee_idx], Value::Unit);
        let pos_args = self.stack[callee_idx + 1..callee_idx + 1 + pos_argc].to_vec();
        let kw_vals = self.stack[callee_idx + 1 + pos_argc..].to_vec();
        self.stack.truncate(callee_idx);
        match &callee {
            Value::Closure(closure_ref) => {
                let closure = Rc::clone(closure_ref);
                if self.frames.len() >= MAX_CALL_DEPTH {
                    return Err(err_call_overflow(line));
                }
                let (slots, (arg_mask, extra_arg_bits)) = self
                    .build_closure_slots(&closure, &pos_args, Some((&kw_names, &kw_vals)))
                    .map_err(|e| format!("[line {}] {}", line, e))?;
                self.stack.push(Value::Unit);
                self.stack.extend(slots);
                let new_depth = self.frames.len() + 1;
                self.push_closure_policy_if_needed(&closure, new_depth);
                self.frames.push(CallFrame {
                    closure,
                    ip: 0,
                    base: callee_idx,
                    arg_mask,
                });
                if let Some(extra) = extra_arg_bits {
                    let d = self.frames.len();
                    self.push_extra_arg_bits_cold(d, extra);
                }
                if self.profile_enabled {
                    let d = self.frames.len();
                    self.push_profile_frame_cold(d);
                }
                Ok(true)
            }
            Value::BoundMethod(m) => {
                let mut combined = Vec::with_capacity(1 + pos_args.len());
                combined.push(m.receiver.clone());
                combined.extend(pos_args);
                match &m.func {
                    Value::Closure(closure_ref) => {
                        let closure = Rc::clone(closure_ref);
                        if self.frames.len() >= MAX_CALL_DEPTH {
                            return Err(err_call_overflow(line));
                        }
                        let (slots, (arg_mask, extra_arg_bits)) = self
                            .build_closure_slots(&closure, &combined, Some((&kw_names, &kw_vals)))
                            .map_err(|e| format!("[line {}] {}", line, e))?;
                        self.stack.push(Value::Unit);
                        self.stack.extend(slots);
                        let new_depth = self.frames.len() + 1;
                        self.push_closure_policy_if_needed(&closure, new_depth);
                        self.frames.push(CallFrame {
                            closure,
                            ip: 0,
                            base: callee_idx,
                            arg_mask,
                        });
                        if let Some(extra) = extra_arg_bits {
                            let d = self.frames.len();
                            self.push_extra_arg_bits_cold(d, extra);
                        }
                        if self.profile_enabled {
                            let d = self.frames.len();
                            self.push_profile_frame_cold(d);
                        }
                        Ok(true)
                    }
                    other => Err(format!(
                        "[line {}] Named arguments are not supported for '{}'",
                        line,
                        other.type_name()
                    )),
                }
            }
            Value::StructDef(def) => {
                if pos_args.len() > def.field_names.len() {
                    return Err(format!(
                        "[line {}] Struct '{}' takes at most {} positional arguments",
                        line,
                        def.name,
                        def.field_names.len()
                    ));
                }
                let mut names = def.field_names[..pos_args.len()].to_vec();
                let mut vals = pos_args;
                names.extend(kw_names);
                vals.extend(kw_vals);
                let res = self
                    .instantiate_struct(&def, None, &names, &vals)
                    .map_err(|e| format!("[line {}] {}", line, e))?;
                self.stack.push(res);
                Ok(false)
            }
            other => Err(format!(
                "[line {}] Named arguments are not supported for '{}'",
                line,
                other.type_name()
            )),
        }
    }

    #[cold]
    #[inline(never)]
    fn cold_op_make_struct_def(&mut self, chunk: &Chunk, idx: u16) {
        let st_proto = match &chunk.constants[idx as usize] {
            Constant::Struct(s) => s.clone(),
            _ => unreachable!(),
        };
        let default_count = st_proto.fields.iter().filter(|(_, d)| *d).count();
        let method_count = st_proto.methods.len();
        let start = self.stack.len() - (default_count + method_count);
        let popped: Vec<Value> = self.stack.drain(start..).collect();
        let mut field_names = Vec::with_capacity(st_proto.fields.len());
        let mut field_index = FastMap::default();
        field_index.reserve(st_proto.fields.len());
        let mut field_defaults = Vec::with_capacity(st_proto.fields.len());
        let mut p_idx = 0usize;
        for (i, (fname, has_def)) in st_proto.fields.iter().enumerate() {
            field_names.push(fname.clone());
            field_index.insert(fname.clone(), i);
            if *has_def {
                field_defaults.push(Some(popped[p_idx].clone()));
                p_idx += 1;
            } else {
                field_defaults.push(None);
            }
        }
        let mut methods = new_dict_with_capacity(method_count);
        for mname in &st_proto.methods {
            methods.insert(mname.clone(), popped[p_idx].clone());
            p_idx += 1;
        }
        self.stack.push(Value::StructDef(Rc::new(StructDef {
            ic_id: crate::bytecode::next_ic_id(),
            name: st_proto.name.clone(),
            field_names,
            field_index,
            field_defaults,
            methods: methods.into_inner(),
        })));
    }

    #[cold]
    #[inline(never)]
    fn cold_op_init_struct(
        &mut self,
        chunk: &Chunk,
        has_spread: u16,
        kw_idx: u16,
        line: usize,
    ) -> Result<Value, String> {
        let field_names = chunk.kw_lists[kw_idx as usize].clone();
        let fstart = self.stack.len() - field_names.len();
        let field_vals: Vec<Value> = self.stack.drain(fstart..).collect();
        let spread = if has_spread != 0 {
            Some(self.stack.pop().unwrap())
        } else {
            None
        };
        let target = self.stack.pop().unwrap();
        let Value::StructDef(ref def) = target else {
            return Err(format!(
                "[line {}] Expected struct type before '{{ ... }}', got '{}'",
                line,
                target.type_name()
            ));
        };
        self.instantiate_struct(def, spread, &field_names, &field_vals)
            .map_err(|e| format!("[line {}] {}", line, e))
    }

    #[cold]
    #[inline(never)]
    fn cold_get_index_slow(&mut self, line: usize) -> Result<Value, String> {
        let idx_val = self.stack.pop().unwrap();
        let obj_val = self.stack.pop().unwrap();
        Self::resolve_index_value(&obj_val, &idx_val, line)
    }

    fn resolve_index_value(obj: &Value, idx_v: &Value, line: usize) -> Result<Value, String> {
        match (obj, idx_v) {
            (Value::List(list), Value::Int(i)) => {
                let borrowed = list.borrow();
                let llen = borrowed.len() as i64;
                let actual = if *i < 0 { llen + *i } else { *i };
                if actual < 0 || actual >= llen {
                    return Err(err_oob(line, "list", *i, llen));
                }
                Ok(borrowed[actual as usize].clone())
            }
            (Value::Dict(dict), Value::Str(key)) => {
                Ok(dict.borrow().get(key.as_str()).cloned().unwrap_or(Value::Unit))
            }
            (Value::Bytes(b), Value::Int(i)) => {
                let blen = b.len() as i64;
                let actual = if *i < 0 { blen + *i } else { *i };
                if actual < 0 || actual >= blen {
                    return Err(err_oob(line, "bytes", *i, blen));
                }
                Ok(Value::Int(b[actual as usize] as i64))
            }
            (Value::Str(s), Value::Int(i)) => {
                let i = *i;
                let ch = if i >= 0 {
                    s.chars().nth(i as usize)
                } else {
                    let slen = s.chars().count() as i64;
                    let actual = slen + i;
                    if actual < 0 || actual >= slen {
                        return Err(err_oob(line, "string", i, slen));
                    }
                    s.chars().nth(actual as usize)
                };
                match ch {
                    Some(c) => Ok(Value::from_str(c.to_string())),
                    None => Err(err_oob(line, "string", i, s.chars().count() as i64)),
                }
            }
            (Value::Range(r), Value::Int(i)) => {
                let (start, end, i) = (r.start, r.end, *i);
                let rlen = if end > start {
                    (end as i128) - (start as i128)
                } else {
                    0
                };
                let actual = if i < 0 { rlen + i as i128 } else { i as i128 };
                if actual < 0 || actual >= rlen {
                    return Err(err_oob(line, "range", i, rlen as i64));
                }
                Ok(Value::Int((start as i128 + actual) as i64))
            }
            (o, i) => Err(err_index(line, o, i)),
        }
    }

    #[cold]
    #[inline(never)]
    fn cold_get_index_local_slow(
        &self,
        obj_pos: usize,
        idx_pos: usize,
        line: usize,
    ) -> Result<Value, String> {
        Self::resolve_index_value(&self.stack[obj_pos], &self.stack[idx_pos], line)
    }

    #[cold]
    #[inline(never)]
    fn cold_set_index_slow(
        &mut self,
        obj_val: Value,
        idx_val: Value,
        val: Value,
        line: usize,
    ) -> Result<Value, String> {
        match (&obj_val, &idx_val) {
            (Value::List(list), Value::Int(i)) => {
                let i = *i;
                let mut borrowed = list.borrow_mut();
                let len = borrowed.len() as i64;
                let actual = if i < 0 { len + i } else { i };
                if actual < 0 || actual >= len {
                    return Err(err_oob(line, "list", i, len));
                }
                borrowed[actual as usize] = val.clone();
                Ok(val)
            }
            (Value::Dict(dict), Value::Str(key)) => {
                let mut map = dict.borrow_mut();
                if let Some(slot) = map.get_mut(key.as_str()) {
                    *slot = val.clone();
                } else {
                    let cost = key.len().saturating_add(64);
                    let key_owned = key.as_ref().clone();
                    drop(map);
                    self.charge_alloc(cost)?;
                    dict.borrow_mut().insert(key_owned, val.clone());
                }
                Ok(val)
            }
            (o, i) => Err(err_index_assign(line, o, i)),
        }
    }

    #[cold]
    #[inline(never)]
    fn cold_set_index_dict_insert(
        &mut self,
        obj_pos: usize,
        key_owned: String,
        val: Value,
    ) -> Result<(), String> {
        let cost = key_owned.len().saturating_add(64);
        self.charge_alloc(cost)?;
        if let Value::Dict(dict) = &self.stack[obj_pos] {
            dict.borrow_mut().insert(key_owned, val);
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn cold_set_index_local_slow(
        &mut self,
        obj_pos: usize,
        idx_pos: usize,
        val: Value,
        line: usize,
    ) -> Result<(), String> {
        match (&self.stack[obj_pos], &self.stack[idx_pos]) {
            (Value::List(list), Value::Int(i)) => {
                let i = *i;
                let mut borrowed = list.borrow_mut();
                let len = borrowed.len() as i64;
                let actual = if i < 0 { len + i } else { i };
                if actual < 0 || actual >= len {
                    return Err(err_oob(line, "list", i, len));
                }
                borrowed[actual as usize] = val;
                Ok(())
            }
            (o, i) => Err(err_index_assign(line, o, i)),
        }
    }

    #[cold]
    #[inline(never)]
    fn cold_op_slice(&mut self, inclusive: bool, line: usize) -> Result<Value, String> {
        let end_val = self.stack.pop().unwrap();
        let start_val = self.stack.pop().unwrap();
        let obj_val = self.stack.pop().unwrap();
        let resolve_bounds = |len: i64| -> Result<(usize, usize), String> {
            let s = match &start_val {
                Value::Unit => 0,
                Value::Int(v) => {
                    let r = if *v < 0 { len + *v } else { *v };
                    r.clamp(0, len) as usize
                }
                other => {
                    return Err(format!(
                        "[line {}] Slice start must be int, got '{}'",
                        line,
                        other.type_name()
                    ));
                }
            };
            let e = match &end_val {
                Value::Unit => len as usize,
                Value::Int(v) => {
                    let r = if *v < 0 { len + *v } else { *v };
                    let r = if inclusive { r.saturating_add(1) } else { r };
                    r.clamp(0, len) as usize
                }
                other => {
                    return Err(format!(
                        "[line {}] Slice end must be int, got '{}'",
                        line,
                        other.type_name()
                    ));
                }
            };
            Ok((s, e))
        };
        match &obj_val {
            Value::List(list) => {
                let (s, e) = {
                    let borrowed = list.borrow();
                    resolve_bounds(borrowed.len() as i64)?
                };
                let slice_len = e.saturating_sub(s);
                self.charge_alloc(slice_len.saturating_mul(std::mem::size_of::<Value>()))?;
                let sliced = if slice_len > 0 {
                    list.borrow()[s..e].to_vec()
                } else {
                    Vec::new()
                };
                Ok(Value::list(sliced))
            }
            Value::Str(text) => {
                let char_len = text.chars().count();
                self.charge_work((char_len as u64) / 64 + 1)?;
                let (s, e) = resolve_bounds(char_len as i64)?;
                let sliced: String = if s < e {
                    let start_byte = text
                        .char_indices()
                        .nth(s)
                        .map(|(b, _)| b)
                        .unwrap_or(text.len());
                    let end_byte = text
                        .char_indices()
                        .nth(e)
                        .map(|(b, _)| b)
                        .unwrap_or(text.len());
                    let slice_bytes = end_byte.saturating_sub(start_byte);
                    self.charge_alloc(slice_bytes)?;
                    text[start_byte..end_byte].to_string()
                } else {
                    String::new()
                };
                Ok(Value::from_str(sliced))
            }
            Value::Bytes(bytes) => {
                let (s, e) = resolve_bounds(bytes.len() as i64)?;
                let slice_len = e.saturating_sub(s);
                self.charge_alloc(slice_len)?;
                let sliced = if slice_len > 0 {
                    bytes[s..e].to_vec()
                } else {
                    Vec::new()
                };
                Ok(Value::Bytes(Rc::new(sliced)))
            }
            Value::Range(r) => {
                let (start, end) = (r.start, r.end);
                let len = if end > start {
                    ((end as i128) - (start as i128)).min(i64::MAX as i128) as i64
                } else {
                    0
                };
                let (s, e) = resolve_bounds(len)?;
                let ns = (start as i128 + s as i128).min(end as i128) as i64;
                let ne = (start as i128 + e as i128).min(end as i128) as i64;
                Ok(Value::range(ns, ne.max(ns)))
            }
            other => Err(format!(
                "[line {}] Cannot slice '{}'",
                line,
                other.type_name()
            )),
        }
    }

    #[cold]
    #[inline(never)]
    fn cold_module_get_miss(
        &mut self,
        m: &Rc<ModuleData>,
        attr_name: &str,
        mic_idx: usize,
        proto_id: u64,
        op_ip: usize,
        line: usize,
    ) -> Result<Value, String> {
        let val = m.exports.borrow().get(attr_name).cloned().ok_or_else(|| {
            let exports = m.exports.borrow();
            let hint = crate::diag::suggest_similar(
                attr_name,
                exports.keys().map(String::as_str),
            )
            .map(|s| format!(" (did you mean '{}'?)", s))
            .unwrap_or_default();
            format!(
                "[line {}] Module '{}' has no export '{}'{}",
                line, m.name, attr_name, hint
            )
        })?;
        self.module_ic[mic_idx] = (self.ic_epoch, proto_id, op_ip, m.ic_id, val.clone());
        Ok(val)
    }

    #[cold]
    #[inline(never)]
    fn cold_dict_insert_attr(
        &mut self,
        dict: &Rc<RefCell<crate::value::DictMap>>,
        attr: &str,
        val: &Value,
    ) -> Result<(), String> {
        self.charge_alloc(attr.len().saturating_add(64))?;
        dict.borrow_mut().insert(attr.to_string(), val.clone());
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn cold_set_attr_other(
        &self,
        other: Value,
        attr: &str,
        val: &Value,
        line: usize,
    ) -> Result<(), String> {
        match &other {
            Value::StructInstance(inst) => {
                if attr.starts_with("__") {
                    return Err(format!(
                        "[line {}] Cannot modify internal field '{}' on '{}'",
                        line, attr, inst.def.name
                    ));
                }
                let Some(&field_idx) = inst.def.field_index.get(attr) else {
                    return Err(format!(
                        "[line {}] Struct '{}' has no field '{}'",
                        line, inst.def.name, attr
                    ));
                };
                inst.fields.borrow_mut()[field_idx] = val.clone();
                Ok(())
            }
            other => Err(format!(
                "[line {}] Cannot assign '.{}' on '{}'",
                line,
                attr,
                other.type_name()
            )),
        }
    }

    #[cold]
    #[inline(never)]
    fn cold_op_for_prep_slow(
        &mut self,
        iter_pos: usize,
        line: usize,
    ) -> Result<(i64, i64), String> {
        let iter_val = self.stack[iter_pos].clone();
        let (normalized, start_i, end_i) = match &iter_val {
            Value::Str(s) => self.materialize_str_iter(s)?,
            Value::Set(s) => self.materialize_set_iter(s)?,
            Value::StructInstance(inst) => {
                let Some(iter_fn) = inst.def.methods.get("iter").cloned() else {
                    return Err(format!(
                        "[line {}] Struct '{}' does not implement iter()",
                        line, inst.def.name
                    ));
                };
                let ret = self
                    .call_value(iter_fn, &[Value::StructInstance(Rc::clone(inst))])
                    .map_err(|e| format!("[line {}] {}", line, e))?;
                match &ret {
                    Value::Range(r) => (Some(ret.clone()), r.start, r.end),
                    Value::List(l) => (Some(ret.clone()), 0, l.borrow().len() as i64),
                    Value::Bytes(b) => (Some(ret.clone()), 0, b.len() as i64),
                    Value::Str(st) => self.materialize_str_iter(st)?,
                    Value::Set(st) => self.materialize_set_iter(st)?,
                    other => {
                        return Err(format!(
                            "[line {}] iter() returned non-iterable '{}'",
                            line,
                            other.type_name()
                        ));
                    }
                }
            }
            other => {
                return Err(format!(
                    "[line {}] Cannot iterate over '{}'",
                    line,
                    other.type_name()
                ));
            }
        };
        if let Some(norm) = normalized {
            self.stack[iter_pos] = norm;
        }
        Ok((start_i, end_i))
    }

    #[cold]
    #[inline(never)]
    fn cold_op_import(
        &mut self,
        chunk: &Chunk,
        idx: u16,
        is_path: bool,
        line: usize,
    ) -> Result<Value, String> {
        let source = match &chunk.constants[idx as usize] {
            Constant::Str(s) => s.as_ref().clone(),
            _ => unreachable!(),
        };
        self.load_module(&source, is_path).map_err(|e| {
            if e.contains(" (in '") {
                e
            } else {
                format!("[line {}] {}", line, e)
            }
        })
    }

    #[cold]
    #[inline(never)]
    fn cold_op_make_module(&mut self, chunk: &Chunk, name_idx: u16, count: u16) {
        let mod_name = match &chunk.constants[name_idx as usize] {
            Constant::Str(s) => s.as_ref().clone(),
            _ => unreachable!(),
        };
        let count = count as usize;
        let start = self.stack.len() - count * 2;
        let mut exports = new_dict_with_capacity(count);
        let drained: Vec<Value> = self.stack.drain(start..).collect();
        for pair in drained.chunks_exact(2) {
            if let Value::Str(k) = &pair[0] {
                exports.insert(k.as_ref().clone(), pair[1].clone());
            }
        }
        self.stack.push(Value::Module(Rc::new(ModuleData {
            ic_id: crate::bytecode::next_ic_id(),
            name: mod_name,
            exports: Rc::new(RefCell::new(exports.into_inner())),
        })));
    }

    #[cold]
    #[inline(never)]
    fn cold_op_checked_builtin(&mut self, kind: u8, line: usize) -> Result<(), String> {
        let arg = self.stack.pop().unwrap();
        let res = match kind {
            0 => native_check_needs(self, &[arg]),
            1 => native_close_resource(self, &[arg]),
            _ => native_sleep_checked(self, &[arg]),
        };
        res.map(|_| ()).map_err(|e| format!("[line {}] {}", line, e))
    }

    #[cold]
    #[inline(never)]
    fn cold_op_enter_sandbox(&mut self, scope_depth: u16, line: usize) -> Result<(), String> {
        let policy = self.stack.pop().unwrap();
        let snapshot = self
            .attenuate_permissions(&policy)
            .map_err(|e| format!("[line {}] {}", line, e))?;
        self.cleanup_stack.push(CleanupEntry {
            frame_depth: self.frames.len(),
            scope_depth,
            kind: CleanupKind::Sandbox(snapshot),
        });
        Ok(())
    }

    fn execute_add(&mut self, line: usize) -> Result<(), String> {
        let b = self.stack.pop().unwrap();
        let a = self.stack.pop().unwrap();
        let res = match (&a, &b) {
            (Value::Int(x), Value::Int(y)) => Value::Int(x.wrapping_add(*y)),
            (Value::Float(x), Value::Float(y)) => Value::Float(x + y),
            (Value::Int(x), Value::Float(y)) => Value::Float((*x as f64) + y),
            (Value::Float(x), Value::Int(y)) => Value::Float(x + (*y as f64)),
            (Value::Str(x), Value::Str(y)) => {
                let new_len = x.len().saturating_add(y.len());
                if new_len > 64 * 1024 * 1024 {
                    return Err(format!(
                        "[line {}] String size limit (64 MiB) exceeded",
                        line
                    ));
                }
                let mut x_rc = Rc::clone(x);
                let y_rc = Rc::clone(y);
                drop(a);
                drop(b);
                let alloc_cost = if Rc::strong_count(&x_rc) == 1 {
                    y_rc.len()
                } else {
                    new_len
                };
                self.charge_alloc(alloc_cost)?;
                Rc::make_mut(&mut x_rc).push_str(&y_rc);
                Value::Str(x_rc)
            }
            (Value::Bytes(x), Value::Bytes(y)) => {
                let new_len = x.len().saturating_add(y.len());
                if new_len > 64 * 1024 * 1024 {
                    return Err(format!(
                        "[line {}] Bytes size limit (64 MiB) exceeded",
                        line
                    ));
                }
                self.charge_alloc(new_len)?;
                let mut out = Vec::with_capacity(new_len);
                out.extend_from_slice(x.as_slice());
                out.extend_from_slice(y.as_slice());
                Value::Bytes(Rc::new(out))
            }
            (Value::List(x), Value::List(y)) => {
                let (x_ref, y_ref) = (x.borrow(), y.borrow());
                let new_len = x_ref.len().saturating_add(y_ref.len());
                if new_len > 10_000_000 {
                    return Err(format!(
                        "[line {}] List size limit (10,000,000) exceeded",
                        line
                    ));
                }
                self.charge_alloc(new_len.saturating_mul(std::mem::size_of::<Value>()))?;
                let mut combined = Vec::with_capacity(new_len);
                combined.extend(x_ref.iter().cloned());
                combined.extend(y_ref.iter().cloned());
                drop((x_ref, y_ref));
                Value::list(combined)
            }
            (Value::Vec2(x1, y1), Value::Vec2(x2, y2)) => Value::Vec2(x1 + x2, y1 + y2),
            (Value::Vec3(a), Value::Vec3(b)) => {
                self.charge_alloc(16)?;
                Value::Vec3(Rc::new([a[0] + b[0], a[1] + b[1], a[2] + b[2]]))
            }
            (Value::Vec4(a), Value::Vec4(b)) => {
                self.charge_alloc(24)?;
                Value::Vec4(Rc::new([
                    a[0] + b[0],
                    a[1] + b[1],
                    a[2] + b[2],
                    a[3] + b[3],
                ]))
            }
            (l, r) => {
                return Err(format!(
                    "[line {}] Cannot add '{}' and '{}'",
                    line,
                    l.type_name(),
                    r.type_name()
                ));
            }
        };
        self.stack.push(res);
        Ok(())
    }

    fn materialize_str_iter(&mut self, s: &str) -> Result<(Option<Value>, i64, i64), String> {
        let count = s.chars().count();
        self.charge_alloc(count.saturating_mul(std::mem::size_of::<Value>().saturating_add(24)))?;
        self.charge_work((count / 16).max(1) as u64)?;
        let chars: Vec<Value> = s.chars().map(|c| Value::from_str(c.to_string())).collect();
        let len = chars.len() as i64;
        Ok((Some(Value::list(chars)), 0, len))
    }

    fn materialize_set_iter(
        &mut self,
        s: &Rc<RefCell<crate::value::AskaneSet>>,
    ) -> Result<(Option<Value>, i64, i64), String> {
        let len = s.borrow().items.len();
        self.charge_alloc(len.saturating_mul(std::mem::size_of::<Value>()))?;
        let items = s.borrow().items.clone();
        Ok((
            Some(Value::list(items)),
            0,
            len as i64,
        ))
    }

    fn intersect_opt_vec<T: Clone + PartialEq>(
        a: &Option<Vec<T>>,
        b: &Option<Vec<T>>,
    ) -> Option<Vec<T>> {
        match (a, b) {
            (None, _) | (_, None) => None,
            (Some(va), Some(vb)) if va.is_empty() => Some(vb.clone()),
            (Some(va), Some(vb)) if vb.is_empty() => Some(va.clone()),
            (Some(va), Some(vb)) => {
                let inter: Vec<T> = va
                    .iter()
                    .filter(|x| vb.contains(x))
                    .cloned()
                    .collect();
                if inter.is_empty() {
                    None
                } else {
                    Some(inter)
                }
            }
        }
    }

    fn intersect_permissions(cur: &Permissions, cap: &Permissions) -> Permissions {
        let min_opt = |a: Option<u64>, b: Option<u64>| match (a, b) {
            (Some(x), Some(y)) => Some(x.min(y)),
            (Some(x), None) | (None, Some(x)) => Some(x),
            (None, None) => None,
        };
        Permissions {
            allow_all: cur.allow_all && cap.allow_all,
            allow_net: Self::intersect_opt_vec(&cur.allow_net, &cap.allow_net),
            allow_read: Self::intersect_opt_vec(&cur.allow_read, &cap.allow_read),
            allow_write: Self::intersect_opt_vec(&cur.allow_write, &cap.allow_write),
            allow_env: Self::intersect_opt_vec(&cur.allow_env, &cap.allow_env),
            allow_sys_args: cur.allow_sys_args && cap.allow_sys_args,
            allow_clipboard: cur.allow_clipboard && cap.allow_clipboard,
            allow_input: cur.allow_input && cap.allow_input,
            allow_audio: cur.allow_audio && cap.allow_audio,
            allow_exec: Self::intersect_opt_vec(&cur.allow_exec, &cap.allow_exec),
            max_instructions: min_opt(cur.max_instructions, cap.max_instructions),
            max_duration_ms: min_opt(cur.max_duration_ms, cap.max_duration_ms),
            max_memory_bytes: min_opt(cur.max_memory_bytes, cap.max_memory_bytes),
            max_io_bytes: min_opt(cur.max_io_bytes, cap.max_io_bytes),
            restrict_read_to_explicit_roots: cur.restrict_read_to_explicit_roots
                || cap.restrict_read_to_explicit_roots,
            restrict_write_to_explicit_roots: cur.restrict_write_to_explicit_roots
                || cap.restrict_write_to_explicit_roots,
        }
    }

    fn push_closure_policy_if_needed(&mut self, closure: &Closure, frame_depth: usize) {
        let Some(ref cap) = closure.captured_policy else {
            return;
        };
        let prev_perms = self.permissions.clone();
        let prev_sandboxed = self.sandboxed;
        let next = Self::intersect_permissions(&prev_perms, cap);
        let mut saved_instr_extra: Option<u64> = None;
        if let Some(req) = next.max_instructions {
            if self.instructions_left > req {
                saved_instr_extra = Some(self.instructions_left - req);
                self.instructions_left = req;
            }
        }
        self.budget
            .configure(next.max_memory_bytes, next.max_io_bytes);
        self.permissions = next;
        self.sandboxed = !self.permissions.allow_all;
        self.cleanup_stack.push(CleanupEntry {
            frame_depth,
            scope_depth: 0,
            kind: CleanupKind::Sandbox(SandboxSnapshot {
                perms: prev_perms,
                sandboxed: prev_sandboxed,
                saved_instr_extra,
            }),
        });
    }

    fn restore_sandbox_snapshot(&mut self, snap: SandboxSnapshot) {
        self.permissions = snap.perms;
        self.sandboxed = snap.sandboxed;
        self.budget.configure(
            self.permissions.max_memory_bytes,
            self.permissions.max_io_bytes,
        );
        if let Some(extra) = snap.saved_instr_extra {
            self.instructions_left = self.instructions_left.saturating_add(extra);
        }
    }

    fn unwind_cleanups_scope(
        &mut self,
        target_frame_depth: usize,
        min_scope: u16,
        run_defers: bool,
    ) -> Result<(), String> {
        let mut first_err: Option<String> = None;
        while let Some(top) = self.cleanup_stack.last() {
            if top.frame_depth < target_frame_depth
                || (top.frame_depth == target_frame_depth && top.scope_depth < min_scope)
            {
                break;
            }
            let next_idx = self.cleanup_stack.len() - 1;
            if let Some(active_try_len) = self
                .try_handlers
                .iter()
                .rev()
                .find(|h| h.frame_depth == target_frame_depth)
                .map(|h| h.cleanup_len)
            {
                if first_err.is_some() && next_idx < active_try_len {
                    break;
                }
                if next_idx < active_try_len {
                    while self.try_handlers.last().is_some_and(|h| {
                        h.frame_depth == target_frame_depth && h.cleanup_len > next_idx
                    }) {
                        self.try_handlers.pop();
                    }
                }
            }
            let entry = self.cleanup_stack.pop().unwrap();
            match entry.kind {
                CleanupKind::Sandbox(snap) => self.restore_sandbox_snapshot(snap),
                CleanupKind::Defer(closure) => {
                    if run_defers && first_err.is_none() {
                        if let Err(e) = self.call_value(Value::Closure(closure), &[]) {
                            first_err = Some(e);
                        }
                    }
                }
            }
        }
        if let Some(err) = first_err {
            Err(err)
        } else {
            Ok(())
        }
    }

    fn unwind_cleanups_to_len(
        &mut self,
        target_len: usize,
        run_defers: bool,
    ) -> Result<(), String> {
        let mut first_err: Option<String> = None;
        while self.cleanup_stack.len() > target_len {
            let entry = self.cleanup_stack.pop().unwrap();
            match entry.kind {
                CleanupKind::Sandbox(snap) => self.restore_sandbox_snapshot(snap),
                CleanupKind::Defer(closure) => {
                    if run_defers && first_err.is_none() {
                        if let Err(e) = self.call_value(Value::Closure(closure), &[]) {
                            first_err = Some(e);
                        }
                    }
                }
            }
        }
        if let Some(err) = first_err {
            Err(err)
        } else {
            Ok(())
        }
    }

    fn attenuate_permissions(&mut self, policy: &Value) -> Result<SandboxSnapshot, String> {
        let prev_perms = self.permissions.clone();
        let prev_sandboxed = self.sandboxed;
        let mut next = Permissions::sandboxed();
        next.restrict_read_to_explicit_roots = true;
        next.restrict_write_to_explicit_roots = true;
        next.max_instructions = prev_perms.max_instructions;
        next.max_duration_ms = prev_perms.max_duration_ms;
        next.max_memory_bytes = prev_perms.max_memory_bytes;
        next.max_io_bytes = prev_perms.max_io_bytes;

        let mut next_instr_left: Option<u64> = None;
        let mut saved_instr_extra: Option<u64> = None;

        if let Value::Dict(dict_rc) = policy {
            let dict = dict_rc.borrow();
            for (k, v) in dict.iter() {
                match k.as_str() {
                    "read" => match v {
                        Value::Bool(false) | Value::Unit => {
                            next.allow_read = None;
                            next.restrict_read_to_explicit_roots = true;
                        }
                        Value::Bool(true) => {
                            if !prev_perms.allow_all
                                && prev_perms.restrict_read_to_explicit_roots
                                && prev_perms.allow_read.is_none()
                            {
                                return Err("sandbox cannot escalate read access".to_string());
                            }
                            next.allow_read = prev_perms.allow_read.clone();
                            next.restrict_read_to_explicit_roots =
                                prev_perms.restrict_read_to_explicit_roots;
                        }
                        Value::List(list_rc) => {
                            let items = list_rc.borrow();
                            if items.is_empty() {
                                next.allow_read = None;
                                next.restrict_read_to_explicit_roots = true;
                            } else {
                                let mut roots = Vec::with_capacity(items.len());
                                for item in items.iter() {
                                    let Value::Str(p) = item else {
                                        return Err(
                                            "sandbox read policy paths must be strings".to_string()
                                        );
                                    };
                                    let resolved = self.resolve_read_path(p).map_err(|_| {
                                        format!("sandbox cannot escalate read access to '{}'", p)
                                    })?;
                                    roots.push(resolved);
                                }
                                next.allow_read = Some(roots);
                                next.restrict_read_to_explicit_roots = true;
                            }
                        }
                        Value::Str(p) => {
                            let resolved = self.resolve_read_path(p).map_err(|_| {
                                format!("sandbox cannot escalate read access to '{}'", p)
                            })?;
                            next.allow_read = Some(vec![resolved]);
                            next.restrict_read_to_explicit_roots = true;
                        }
                        _ => {
                            return Err(
                                "sandbox 'read' policy must be list, string, or bool".to_string()
                            );
                        }
                    },
                    "write" => match v {
                        Value::Bool(false) | Value::Unit => {
                            next.allow_write = None;
                            next.restrict_write_to_explicit_roots = true;
                        }
                        Value::Bool(true) => {
                            if !prev_perms.allow_all
                                && prev_perms.restrict_write_to_explicit_roots
                                && prev_perms.allow_write.is_none()
                            {
                                return Err("sandbox cannot escalate write access".to_string());
                            }
                            next.allow_write = prev_perms.allow_write.clone();
                            next.restrict_write_to_explicit_roots =
                                prev_perms.restrict_write_to_explicit_roots;
                        }
                        Value::List(list_rc) => {
                            let items = list_rc.borrow();
                            if items.is_empty() {
                                next.allow_write = None;
                                next.restrict_write_to_explicit_roots = true;
                            } else {
                                let mut roots = Vec::with_capacity(items.len());
                                for item in items.iter() {
                                    let Value::Str(p) = item else {
                                        return Err("sandbox write policy paths must be strings"
                                            .to_string());
                                    };
                                    let resolved = self.resolve_write_path(p).map_err(|_| {
                                        format!("sandbox cannot escalate write access to '{}'", p)
                                    })?;
                                    roots.push(resolved);
                                }
                                next.allow_write = Some(roots);
                                next.restrict_write_to_explicit_roots = true;
                            }
                        }
                        Value::Str(p) => {
                            let resolved = self.resolve_write_path(p).map_err(|_| {
                                format!("sandbox cannot escalate write access to '{}'", p)
                            })?;
                            next.allow_write = Some(vec![resolved]);
                            next.restrict_write_to_explicit_roots = true;
                        }
                        _ => {
                            return Err(
                                "sandbox 'write' policy must be list, string, or bool".to_string()
                            );
                        }
                    },
                    "net" => match v {
                        Value::Bool(false) | Value::Unit => next.allow_net = None,
                        Value::Bool(true) => {
                            if !prev_perms.allow_all && prev_perms.allow_net.is_none() {
                                return Err("sandbox cannot escalate network access".to_string());
                            }
                            next.allow_net = prev_perms.allow_net.clone();
                        }
                        Value::List(list_rc) => {
                            let items = list_rc.borrow();
                            if items.is_empty() {
                                next.allow_net = None;
                            } else {
                                let mut hosts = Vec::with_capacity(items.len());
                                for item in items.iter() {
                                    let Value::Str(h) = item else {
                                        return Err(
                                            "sandbox net policy hosts must be strings".to_string()
                                        );
                                    };
                                    let url = if h.starts_with("https://") {
                                        h.as_ref().clone()
                                    } else {
                                        format!("https://{}", h)
                                    };
                                    self.check_net(&url).map_err(|_| {
                                        format!("sandbox cannot escalate net access to '{}'", h)
                                    })?;
                                    hosts.push(h.as_ref().clone());
                                }
                                next.allow_net = Some(hosts);
                            }
                        }
                        _ => return Err("sandbox 'net' policy must be bool or list".to_string()),
                    },
                    "env" => match v {
                        Value::Bool(false) | Value::Unit => next.allow_env = None,
                        Value::Bool(true) => {
                            if !prev_perms.allow_all && prev_perms.allow_env.is_none() {
                                return Err("sandbox cannot escalate env access".to_string());
                            }
                            next.allow_env = prev_perms.allow_env.clone();
                        }
                        Value::List(list_rc) => {
                            let items = list_rc.borrow();
                            if items.is_empty() {
                                next.allow_env = None;
                            } else {
                                let mut keys = Vec::with_capacity(items.len());
                                for item in items.iter() {
                                    let Value::Str(key) = item else {
                                        return Err(
                                            "sandbox env policy keys must be strings".to_string()
                                        );
                                    };
                                    self.check_env(key).map_err(|_| {
                                        format!("sandbox cannot escalate env access to '{}'", key)
                                    })?;
                                    keys.push(key.as_ref().clone());
                                }
                                next.allow_env = Some(keys);
                            }
                        }
                        _ => return Err("sandbox 'env' policy must be bool or list".to_string()),
                    },
                    "exec" => match v {
                        Value::Bool(false) | Value::Unit => next.allow_exec = None,
                        Value::Bool(true) => {
                            if !prev_perms.allow_all && prev_perms.allow_exec.is_none() {
                                return Err("sandbox cannot escalate process exec".to_string());
                            }
                            next.allow_exec = prev_perms.allow_exec.clone();
                        }
                        Value::List(list_rc) => {
                            let items = list_rc.borrow();
                            if items.is_empty() {
                                next.allow_exec = None;
                            } else {
                                let mut cmds = Vec::with_capacity(items.len());
                                for item in items.iter() {
                                    let Value::Str(c) = item else {
                                        return Err("sandbox exec policy commands must be strings"
                                            .to_string());
                                    };
                                    self.check_exec(c).map_err(|_| {
                                        format!("sandbox cannot escalate exec access to '{}'", c)
                                    })?;
                                    cmds.push(c.as_ref().clone());
                                }
                                next.allow_exec = Some(cmds);
                            }
                        }
                        _ => return Err("sandbox 'exec' policy must be bool or list".to_string()),
                    },
                    "clipboard" => match v {
                        Value::Bool(false) | Value::Unit => next.allow_clipboard = false,
                        Value::Bool(true) => {
                            self.check_clipboard().map_err(|_| {
                                "sandbox cannot escalate clipboard access".to_string()
                            })?;
                            next.allow_clipboard = true;
                        }
                        _ => return Err("sandbox 'clipboard' policy must be bool".to_string()),
                    },
                    "input" => match v {
                        Value::Bool(false) | Value::Unit => next.allow_input = false,
                        Value::Bool(true) => {
                            self.check_input()
                                .map_err(|_| "sandbox cannot escalate input access".to_string())?;
                            next.allow_input = true;
                        }
                        _ => return Err("sandbox 'input' policy must be bool".to_string()),
                    },
                    "args" => match v {
                        Value::Bool(false) | Value::Unit => next.allow_sys_args = false,
                        Value::Bool(true) => {
                            self.check_sys_args().map_err(|_| {
                                "sandbox cannot escalate sys.args access".to_string()
                            })?;
                            next.allow_sys_args = true;
                        }
                        _ => return Err("sandbox 'args' policy must be bool".to_string()),
                    },
                    "audio" => match v {
                        Value::Bool(false) | Value::Unit => next.allow_audio = false,
                        Value::Bool(true) => {
                            self.check_audio().map_err(|_| {
                                "sandbox cannot escalate audio access".to_string()
                            })?;
                            next.allow_audio = true;
                        }
                        _ => return Err("sandbox 'audio' policy must be bool".to_string()),
                    },
                    "timeout" => match v {
                        Value::Int(ms) if *ms > 0 => {
                            let elapsed = self.current_clock_ms();
                            let desired = elapsed.saturating_add(*ms as u64);
                            next.max_duration_ms = Some(match prev_perms.max_duration_ms {
                                Some(prev) => prev.min(desired),
                                None => desired,
                            });
                        }
                        _ => return Err("sandbox 'timeout' must be positive int (ms)".to_string()),
                    },
                    "max_mem" => match v {
                        Value::Int(mb) if *mb > 0 => {
                            let cap = self
                                .budget
                                .used_bytes()
                                .saturating_add((*mb as u64).saturating_mul(1024 * 1024));
                            next.max_memory_bytes = Some(match prev_perms.max_memory_bytes {
                                Some(prev) => prev.min(cap),
                                None => cap,
                            });
                        }
                        _ => return Err("sandbox 'max_mem' must be positive int (MiB)".to_string()),
                    },
                    "max_steps" => match v {
                        Value::Int(steps) if *steps > 0 => {
                            let req = *steps as u64;
                            next.max_instructions = Some(match prev_perms.max_instructions {
                                Some(prev) => prev.min(req),
                                None => req,
                            });
                            let base_left = next_instr_left.unwrap_or(self.instructions_left);
                            if base_left > req {
                                saved_instr_extra = Some(
                                    saved_instr_extra
                                        .unwrap_or(0)
                                        .saturating_add(base_left - req),
                                );
                                next_instr_left = Some(req);
                            }
                        }
                        _ => return Err("sandbox 'max_steps' must be positive int".to_string()),
                    },
                    other => {
                        return Err(format!("Unknown sandbox policy option '{}'", other));
                    }
                }
            }
        } else if !matches!(policy, Value::Unit) {
            return Err("sandbox policy must be a dictionary".to_string());
        }

        if let Some(left) = next_instr_left {
            self.instructions_left = left;
        }
        self.budget
            .configure(next.max_memory_bytes, next.max_io_bytes);
        self.permissions = next;
        self.sandboxed = true;
        Ok(SandboxSnapshot {
            perms: prev_perms,
            sandboxed: prev_sandboxed,
            saved_instr_extra,
        })
    }

    fn capture_upvalue(&mut self, slot: usize) -> Rc<RefCell<UpvalueState>> {
        for uv in &self.open_upvalues {
            if let UpvalueState::Open(idx) = *uv.borrow() {
                if idx == slot {
                    return uv.clone();
                }
            }
        }
        let uv = Rc::new(RefCell::new(UpvalueState::Open(slot)));
        self.open_upvalues.push(uv.clone());
        uv
    }

    fn close_upvalues_from(&mut self, last_slot: usize) {
        let mut remaining = Vec::with_capacity(self.open_upvalues.len());
        for uv in self.open_upvalues.drain(..) {
            let close_slot = match *uv.borrow() {
                UpvalueState::Open(slot) if slot >= last_slot => Some(slot),
                _ => None,
            };
            if let Some(slot) = close_slot {
                let val = self.stack[slot].clone();
                *uv.borrow_mut() = UpvalueState::Closed(val);
            } else {
                remaining.push(uv);
            }
        }
        self.open_upvalues = remaining;
    }

    fn resolve_ask_module_fallback(
        &self,
        import_base: &std::path::Path,
        mut raw_path: PathBuf,
        source: &str,
        is_path: bool,
        parent_name: &str,
    ) -> Result<PathBuf, String> {
        raw_path.set_extension("ask");
        match self.resolve_read_path_from(import_base, &raw_path.to_string_lossy()) {
            Ok(p) => Ok(p),
            Err(e) => {
                if !is_path {
                    if let Some(sim) = crate::diag::suggest_similar(
                        source,
                        crate::modules::BUILTIN_MODULE_NAMES.iter().copied(),
                    ) {
                        return Err(format!(
                            "Could not import '{}' (did you mean '{}'?) (imported from '{}')",
                            source, sim, parent_name
                        ));
                    }
                }
                Err(format!("{} (imported from '{}')", e, parent_name))
            }
        }
    }

    fn load_module(&mut self, source: &str, is_path: bool) -> Result<Value, String> {
        if !is_path {
            if source == "mem" && self.sandboxed {
                return Err("mem is disabled in sandbox mode (requires --unsafe and ASKANE_ENABLE_UNSAFE_MEM=1)".to_string());
            }
            if let Some(cached) = self.module_cache.get(source) {
                return Ok(cached.clone());
            }
            if let Some(builtin) = modules::get_builtin_module(source) {
                self.module_cache
                    .insert(source.to_string(), builtin.clone());
                return Ok(builtin);
            }
        }

        let import_base = self
            .frames
            .last()
            .and_then(|f| f.closure.base_dir.clone())
            .unwrap_or_else(|| self.current_dir.clone());

        let raw_path = PathBuf::from(source);
        let parent_name = self
            .frames
            .last()
            .map(|f| {
                f.closure
                    .source_file
                    .clone()
                    .unwrap_or_else(|| f.closure.proto.name.clone())
            })
            .unwrap_or_else(|| "<script>".to_string());

        if !self.pak_mounts.is_empty() {
            let rel_base = import_base
                .strip_prefix(&self.sandbox_root)
                .ok()
                .and_then(|p| p.to_str())
                .unwrap_or("")
                .replace('\\', "/");
            let joined_raw = if rel_base.is_empty() {
                source.to_string()
            } else {
                format!("{}/{}", rel_base.trim_matches('/'), source)
            };
            let mut candidates: Vec<(String, bool)> = Vec::new();
            if let Ok(norm) = crate::bundle::logical_normalize_rel(&joined_raw) {
                if Path::new(source).extension().is_none() {
                    candidates.push((format!("{}/mod.askc", norm), true));
                    candidates.push((format!("{}/mod.ask", norm), false));
                    candidates.push((format!("{}.askc", norm), true));
                    candidates.push((format!("{}.ask", norm), false));
                } else if source.ends_with(".ask") {
                    candidates.push((format!("{}c", norm), true));
                    candidates.push((norm, false));
                } else if source.ends_with(".askc") {
                    candidates.push((norm, true));
                } else {
                    candidates.push((norm, false));
                }
            }
            let try_disk_first = self.bundle_mode == crate::bundle::BundleMode::Overlay;
            let disk_has_mod = try_disk_first && {
                let rp = PathBuf::from(source);
                if rp.extension().is_none() {
                    let mod_c = rp.join("mod.ask");
                    self.resolve_read_path_from(&import_base, &mod_c.to_string_lossy())
                        .is_ok_and(|p| p.is_file())
                        || self
                            .resolve_read_path_from(&import_base, &format!("{}.ask", source))
                            .is_ok_and(|p| p.is_file())
                } else {
                    self.resolve_read_path_from(&import_base, source)
                        .is_ok_and(|p| p.is_file())
                }
            };

            if !disk_has_mod {
                for (cand_rel, is_bc) in candidates {
                    if let Some(bytes) = self.read_pak_bytes(&cand_rel)? {
                        let cache_key = format!("pak://{}", cand_rel.to_lowercase());
                        if let Some(cached) = self.module_cache.get(&cache_key) {
                            return Ok(cached.clone());
                        }
                        if !self.loading_modules.insert(cache_key.clone()) {
                            return Err(format!(
                                "Circular import detected for '{}' in bundle",
                                cand_rel
                            ));
                        }
                        let mname = Path::new(&cand_rel)
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or(source)
                            .to_string();
                        let proto = if is_bc {
                            Rc::new(
                                crate::bytecode::decode_cached_proto(
                                    &bytes,
                                    &crate::bundle::PACKED_ASKC_HASH,
                                    true,
                                    false,
                                )
                                .map_err(|e| {
                                    self.loading_modules.remove(&cache_key);
                                    format!(
                                        "E_BUNDLE_CORRUPT: invalid bytecode '{}': {}",
                                        cand_rel, e
                                    )
                                })?,
                            )
                        } else {
                            let src = String::from_utf8(bytes).map_err(|_| {
                                self.loading_modules.remove(&cache_key);
                                format!("E_BUNDLE_CORRUPT: module '{}' is not valid UTF-8", cand_rel)
                            })?;
                            let compiled = (|| {
                                let mut lexer = Lexer::new(&src);
                                let tokens = lexer.tokenize()?;
                                let mut parser = Parser::new(tokens);
                                let program = parser.parse_program()?;
                                Compiler::compile_module(&program, &mname)
                            })();
                            match compiled {
                                Ok(p) => p,
                                Err(e) => {
                                    self.loading_modules.remove(&cache_key);
                                    return Err(format!(
                                        "{} (in '{}') (imported from '{}')",
                                        e, cand_rel, parent_name
                                    ));
                                }
                            }
                        };
                        let pak_dir = Path::new(&cand_rel)
                            .parent()
                            .map(|p| self.sandbox_root.join(p));
                        let prev_dir = self.current_dir.clone();
                        if let Some(ref d) = pak_dir {
                            self.current_dir = d.clone();
                        }
                        let res = self.run_with_source(proto, pak_dir, Some(cand_rel.clone()));
                        self.current_dir = prev_dir;
                        self.loading_modules.remove(&cache_key);
                        let module_val = res?;
                        self.module_cache.insert(cache_key, module_val.clone());
                        return Ok(module_val);
                    }
                }
                if self.bundle_mode == crate::bundle::BundleMode::Hermetic {
                    return Err(format!(
                        "Bundle hermetic mode: could not find module '{}' in bundle (imported from '{}')",
                        source, parent_name
                    ));
                }
            }
        }

        let file_path = if raw_path.extension().is_none() {
            let mod_candidate = raw_path.join("mod.ask");
            if let Ok(resolved_mod) =
                self.resolve_read_path_from(&import_base, &mod_candidate.to_string_lossy())
            {
                if resolved_mod.is_file() {
                    resolved_mod
                } else {
                    self.resolve_ask_module_fallback(
                        &import_base,
                        raw_path,
                        source,
                        is_path,
                        &parent_name,
                    )?
                }
            } else {
                self.resolve_ask_module_fallback(
                    &import_base,
                    raw_path,
                    source,
                    is_path,
                    &parent_name,
                )?
            }
        } else {
            self.resolve_read_path_from(&import_base, &raw_path.to_string_lossy())
                .map_err(|e| format!("{} (imported from '{}')", e, parent_name))?
        };

        let cache_key = fs::canonicalize(&file_path)
            .unwrap_or_else(|_| file_path.clone())
            .to_string_lossy()
            .to_string();

        let mod_disp = clean_display_path(&file_path);

        if let Some(cached) = self.module_cache.get(&cache_key) {
            return Ok(cached.clone());
        }
        if !self.loading_modules.insert(cache_key.clone()) {
            return Err(format!(
                "Circular import detected for '{}' (imported from '{}')",
                mod_disp, parent_name
            ));
        }

        let code = match crate::read_text_limited(&file_path, crate::MAX_SOURCE_BYTES) {
            Ok(c) => c,
            Err(e) => {
                self.loading_modules.remove(&cache_key);
                let hint = if !is_path {
                    crate::diag::suggest_similar(
                        source,
                        crate::modules::BUILTIN_MODULE_NAMES.iter().copied(),
                    )
                    .map(|s| format!(" (did you mean '{}'?)", s))
                    .unwrap_or_default()
                } else {
                    String::new()
                };
                return Err(format!(
                    "Could not import '{}': {}{} (imported from '{}')",
                    mod_disp, e, hint, parent_name
                ));
            }
        };

        let mod_name = file_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(source)
            .to_string();

        let proto = if self.use_bytecode_cache {
            crate::bytecode::try_load_cached_proto(&file_path, &code, true, false)
        } else {
            None
        };
        let proto = match proto {
            Some(cached_proto) => cached_proto,
            None => {
                let compiled = (|| {
                    let mut lexer = Lexer::new(&code);
                    let tokens = lexer.tokenize()?;
                    let mut parser = Parser::new(tokens);
                    let program = parser.parse_program()?;
                    Compiler::compile_module(&program, &mod_name)
                })();
                match compiled {
                    Ok(p) => {
                        if self.can_write_cache_for(&file_path) {
                            crate::bytecode::try_save_cached_proto(
                                &file_path, &code, true, false, &p,
                            );
                        }
                        p
                    }
                    Err(e) => {
                        self.loading_modules.remove(&cache_key);
                        return Err(format!(
                            "{} (in '{}') (imported from '{}')",
                            e, mod_disp, parent_name
                        ));
                    }
                }
            }
        };

        let mod_dir = file_path.parent().map(|p| p.to_path_buf());
        let prev_dir = self.current_dir.clone();
        if let Some(parent) = &mod_dir {
            self.current_dir = parent.clone();
        }
        let result = self.run_with_source(proto, mod_dir, Some(mod_disp.clone()));
        self.current_dir = prev_dir;
        self.loading_modules.remove(&cache_key);

        let module_val = result.map_err(|e| {
            if e.contains(" (in '") {
                format!("{} (imported from '{}')", e, parent_name)
            } else {
                format!(
                    "{} (in '{}') (imported from '{}')",
                    e, mod_disp, parent_name
                )
            }
        })?;
        self.module_cache.insert(cache_key, module_val.clone());
        Ok(module_val)
    }

    fn numeric_op(
        &mut self,
        line: usize,
        int_op: fn(i64, i64) -> i64,
        float_op: fn(f64, f64) -> f64,
        name: &str,
    ) -> Result<(), String> {
        let b = self.stack.pop().unwrap();
        let a = self.stack.pop().unwrap();
        let res = match (a, b) {
            (Value::Int(x), Value::Int(y)) => Value::Int(int_op(x, y)),
            (Value::Float(x), Value::Float(y)) => Value::Float(float_op(x, y)),
            (Value::Int(x), Value::Float(y)) => Value::Float(float_op(x as f64, y)),
            (Value::Float(x), Value::Int(y)) => Value::Float(float_op(x, y as f64)),
            (l, r) => self.math_sub_or_mul(line, l, r, name)?,
        };
        self.stack.push(res);
        Ok(())
    }

    #[cold]
    fn math_sub_or_mul(
        &mut self,
        line: usize,
        a: Value,
        b: Value,
        name: &str,
    ) -> Result<Value, String> {
        use crate::scene::geom::{Mat4, Quat, Vec2, Vec3, Vec4};
        let as_scalar = |v: &Value| -> Option<f32> {
            match v {
                Value::Int(i) => Some(*i as f32),
                Value::Float(f) => Some(*f as f32),
                _ => None,
            }
        };
        match name {
            "subtract" => match (&a, &b) {
                (Value::Vec2(x1, y1), Value::Vec2(x2, y2)) => Ok(Value::Vec2(x1 - x2, y1 - y2)),
                (Value::Vec3(u), Value::Vec3(v)) => {
                    self.charge_alloc(16)?;
                    Ok(Value::Vec3(Rc::new([u[0] - v[0], u[1] - v[1], u[2] - v[2]])))
                }
                (Value::Vec4(u), Value::Vec4(v)) => {
                    self.charge_alloc(24)?;
                    Ok(Value::Vec4(Rc::new([
                        u[0] - v[0],
                        u[1] - v[1],
                        u[2] - v[2],
                        u[3] - v[3],
                    ])))
                }
                (l, r) => Err(format!(
                    "[line {}] Cannot subtract '{}' and '{}'",
                    line,
                    l.type_name(),
                    r.type_name()
                )),
            },
            "multiply" => match (&a, &b) {
                (Value::Vec2(x1, y1), Value::Vec2(x2, y2)) => Ok(Value::Vec2(x1 * x2, y1 * y2)),
                (Value::Vec2(x, y), s) | (s, Value::Vec2(x, y)) if as_scalar(s).is_some() => {
                    let s = as_scalar(s).unwrap();
                    Ok(Value::Vec2(x * s, y * s))
                }
                (Value::Vec3(u), Value::Vec3(v)) => {
                    self.charge_alloc(16)?;
                    Ok(Value::Vec3(Rc::new([u[0] * v[0], u[1] * v[1], u[2] * v[2]])))
                }
                (Value::Vec3(u), s) | (s, Value::Vec3(u)) if as_scalar(s).is_some() => {
                    let s = as_scalar(s).unwrap();
                    self.charge_alloc(16)?;
                    Ok(Value::Vec3(Rc::new([u[0] * s, u[1] * s, u[2] * s])))
                }
                (Value::Vec4(u), Value::Vec4(v)) => {
                    self.charge_alloc(24)?;
                    Ok(Value::Vec4(Rc::new([
                        u[0] * v[0],
                        u[1] * v[1],
                        u[2] * v[2],
                        u[3] * v[3],
                    ])))
                }
                (Value::Vec4(u), s) | (s, Value::Vec4(u)) if as_scalar(s).is_some() => {
                    let s = as_scalar(s).unwrap();
                    self.charge_alloc(24)?;
                    Ok(Value::Vec4(Rc::new([
                        u[0] * s,
                        u[1] * s,
                        u[2] * s,
                        u[3] * s,
                    ])))
                }
                (Value::Quat(q1), Value::Quat(q2)) => {
                    self.charge_alloc(24)?;
                    let r = Quat::from_array(**q1).mul(Quat::from_array(**q2));
                    Ok(Value::Quat(Rc::new(r.to_array())))
                }
                (Value::Quat(q), Value::Vec3(v)) => {
                    self.charge_alloc(16)?;
                    let r = Quat::from_array(**q).rotate_vec3(Vec3::from_array(**v));
                    Ok(Value::Vec3(Rc::new(r.to_array())))
                }
                (Value::Mat4(m1), Value::Mat4(m2)) => {
                    self.charge_alloc(64)?;
                    let r = Mat4::from_array(**m1).mul_mat4(&Mat4::from_array(**m2));
                    Ok(Value::Mat4(Rc::new(r.to_array())))
                }
                (Value::Mat4(m), Value::Vec4(v)) => {
                    self.charge_alloc(24)?;
                    let r = Mat4::from_array(**m).mul_vec4(Vec4::from_array(**v));
                    Ok(Value::Vec4(Rc::new(r.to_array())))
                }
                (Value::Mat4(m), Value::Vec3(v)) => {
                    self.charge_alloc(16)?;
                    let r = Mat4::from_array(**m).transform_point3(Vec3::from_array(**v));
                    Ok(Value::Vec3(Rc::new(r.to_array())))
                }
                _ => {
                    let _ = Vec2::zero();
                    Err(format!(
                        "[line {}] Cannot multiply '{}' and '{}'",
                        line,
                        a.type_name(),
                        b.type_name()
                    ))
                }
            },
            _ => Err(format!(
                "[line {}] Cannot {} '{}' and '{}'",
                line,
                name,
                a.type_name(),
                b.type_name()
            )),
        }
    }

    #[cold]
    fn math_div_op(&mut self, line: usize, a: Value, b: Value) -> Result<Value, String> {
        let s = match &b {
            Value::Int(i) => {
                if *i == 0 {
                    return Err(format!("[line {}] Division by zero", line));
                }
                Some(*i as f32)
            }
            Value::Float(f) => {
                if *f == 0.0 {
                    return Err(format!("[line {}] Division by zero", line));
                }
                Some(*f as f32)
            }
            _ => None,
        };
        if let Some(s) = s {
            match &a {
                Value::Vec2(x, y) => return Ok(Value::Vec2(x / s, y / s)),
                Value::Vec3(v) => {
                    self.charge_alloc(16)?;
                    return Ok(Value::Vec3(Rc::new([v[0] / s, v[1] / s, v[2] / s])));
                }
                Value::Vec4(v) => {
                    self.charge_alloc(24)?;
                    return Ok(Value::Vec4(Rc::new([
                        v[0] / s,
                        v[1] / s,
                        v[2] / s,
                        v[3] / s,
                    ])));
                }
                other => {
                    return Err(format!(
                        "[line {}] Cannot divide '{}' and '{}'",
                        line,
                        other.type_name(),
                        b.type_name()
                    ));
                }
            }
        }
        Err(format!(
            "[line {}] Cannot divide '{}' and '{}'",
            line,
            a.type_name(),
            b.type_name()
        ))
    }

    #[cold]
    fn math_neg_op(&mut self, line: usize, a: Value) -> Result<Value, String> {
        match &a {
            Value::Vec2(x, y) => Ok(Value::Vec2(-x, -y)),
            Value::Vec3(v) => {
                self.charge_alloc(16)?;
                Ok(Value::Vec3(Rc::new([-v[0], -v[1], -v[2]])))
            }
            Value::Vec4(v) => {
                self.charge_alloc(24)?;
                Ok(Value::Vec4(Rc::new([-v[0], -v[1], -v[2], -v[3]])))
            }
            Value::Quat(q) => {
                self.charge_alloc(24)?;
                Ok(Value::Quat(Rc::new([-q[0], -q[1], -q[2], -q[3]])))
            }
            other => Err(format!(
                "[line {}] Cannot negate '{}'",
                line,
                other.type_name()
            )),
        }
    }

    fn cmp_op(
        &mut self,
        line: usize,
        int_op: fn(i64, i64) -> bool,
        float_op: fn(f64, f64) -> bool,
        ord_ok: fn(std::cmp::Ordering) -> bool,
        str_op: fn(&str, &str) -> bool,
    ) -> Result<(), String> {
        let b = self.stack.pop().unwrap();
        let a = self.stack.pop().unwrap();
        let res = match (&a, &b) {
            (Value::Int(x), Value::Int(y)) => Value::Bool(int_op(*x, *y)),
            (Value::Float(x), Value::Float(y)) => Value::Bool(float_op(*x, *y)),
            (Value::Int(x), Value::Float(y)) => {
                Value::Bool(crate::value::cmp_int_float(*x, *y).is_some_and(ord_ok))
            }
            (Value::Float(x), Value::Int(y)) => Value::Bool(
                crate::value::cmp_int_float(*y, *x)
                    .map(|o| o.reverse())
                    .is_some_and(ord_ok),
            ),
            (Value::Str(x), Value::Str(y)) => Value::Bool(str_op(x, y)),
            (l, r) => {
                return Err(format!(
                    "[line {}] Cannot compare '{}' and '{}'",
                    line,
                    l.type_name(),
                    r.type_name()
                ));
            }
        };
        self.stack.push(res);
        Ok(())
    }

    fn ensure_main_task_slot(&mut self) {
        if !self.scheduler.tasks.contains_key(&0) {
            self.scheduler.tasks.insert(
                0,
                GreenTask {
                    stack: Vec::new(),
                    frames: Vec::new(),
                    try_handlers: Vec::new(),
                    cleanup_stack: Vec::new(),
                    open_upvalues: Vec::new(),
                    reopen_upvalues: Vec::new(),
                    permissions: self.permissions.clone(),
                    sandboxed: self.sandboxed,
                    instructions_left: self.instructions_left,
                    wait: TaskWait::Ready,
                    wake_value: None,
                    result: None,
                },
            );
        }
    }

    fn save_current_task_state(&mut self, wait: TaskWait) {
        self.ensure_main_task_slot();
        let reopen: Vec<(usize, Rc<RefCell<UpvalueState>>)> = if matches!(wait, TaskWait::Done) {
            Vec::new()
        } else {
            self.open_upvalues
                .iter()
                .filter_map(|uv| match &*uv.borrow() {
                    UpvalueState::Open(idx) => Some((*idx, Rc::clone(uv))),
                    UpvalueState::Closed(_) => None,
                })
                .collect()
        };
        if !self.open_upvalues.is_empty() {
            self.close_upvalues_from(0);
        }
        let cur_id = self.scheduler.current_task_id;
        let stack = std::mem::take(&mut self.stack);
        let frames = std::mem::take(&mut self.frames);
        let try_handlers = std::mem::take(&mut self.try_handlers);
        let cleanup_stack = std::mem::take(&mut self.cleanup_stack);
        let open_upvalues = std::mem::take(&mut self.open_upvalues);
        let perms = self.permissions.clone();
        let sandboxed = self.sandboxed;
        let instructions_left = self.instructions_left;
        if let Some(t) = self.scheduler.tasks.get_mut(&cur_id) {
            t.stack = stack;
            t.frames = frames;
            t.try_handlers = try_handlers;
            t.cleanup_stack = cleanup_stack;
            t.open_upvalues = open_upvalues;
            t.reopen_upvalues = reopen;
            t.permissions = perms;
            t.sandboxed = sandboxed;
            t.instructions_left = instructions_left;
            t.wait = wait;
        }
    }

    fn load_task_state(&mut self, next_id: u64) -> Result<Option<Value>, String> {
        let t = self
            .scheduler
            .tasks
            .get_mut(&next_id)
            .ok_or_else(|| "Scheduler error: missing target task".to_string())?;
        self.stack = std::mem::take(&mut t.stack);
        self.frames = std::mem::take(&mut t.frames);
        self.try_handlers = std::mem::take(&mut t.try_handlers);
        self.cleanup_stack = std::mem::take(&mut t.cleanup_stack);
        self.open_upvalues = std::mem::take(&mut t.open_upvalues);
        let reopen = std::mem::take(&mut t.reopen_upvalues);
        for (slot_idx, uv) in reopen {
            if slot_idx < self.stack.len() {
                let mut st = uv.borrow_mut();
                if let UpvalueState::Closed(v) = &*st {
                    self.stack[slot_idx] = v.clone();
                }
                *st = UpvalueState::Open(slot_idx);
                drop(st);
                self.open_upvalues.push(uv);
            }
        }
        self.permissions = t.permissions.clone();
        self.sandboxed = t.sandboxed;
        self.instructions_left = t.instructions_left;
        self.budget.configure(
            self.permissions.max_memory_bytes,
            self.permissions.max_io_bytes,
        );
        t.wait = TaskWait::Ready;
        self.scheduler.current_task_id = next_id;
        match t.wake_value.take() {
            Some(Ok(v)) => Ok(Some(v)),
            Some(Err(e)) => Err(e),
            None => Ok(None),
        }
    }

    fn pick_next_ready_or_advance(&mut self) -> Result<u64, String> {
        loop {
            self.check_timeout()?;
            while let Some(id) = self.scheduler.ready_queue.pop_front() {
                if let Some(t) = self.scheduler.tasks.get(&id) {
                    if matches!(t.wait, TaskWait::Ready)
                        && (!t.frames.is_empty() || t.result.is_none())
                    {
                        return Ok(id);
                    }
                }
            }

            let mut earliest: Option<u64> = None;
            for t in self.scheduler.tasks.values() {
                if let TaskWait::Sleeping(deadline) = t.wait {
                    earliest = Some(earliest.map_or(deadline, |e| e.min(deadline)));
                }
            }
            let Some(deadline) = earliest else {
                self.fatal_error_active.set(true);
                return Err("Deadlock: all tasks are blocked".to_string());
            };
            let now = self.current_clock_ms();
            if now < deadline {
                let delta = deadline - now;
                if let Some(vt) = self.virtual_time_ms.as_mut() {
                    let next = deadline;
                    if let Some(limit_ms) = self.permissions.max_duration_ms {
                        if next > limit_ms {
                            *vt = limit_ms;
                            self.fatal_error_active.set(true);
                            return Err(format!("Execution timeout ({} ms exceeded)", limit_ms));
                        }
                    }
                    *vt = next;
                } else {
                    self.sleep_checked(delta.min(25))?;
                }
            }
            let now_after = self.current_clock_ms();
            let mut woken = Vec::new();
            for (&id, t) in self.scheduler.tasks.iter_mut() {
                if let TaskWait::Sleeping(d) = t.wait {
                    if d <= now_after {
                        t.wait = TaskWait::Ready;
                        t.wake_value = Some(Ok(Value::Unit));
                        woken.push(id);
                    }
                }
            }
            woken.sort_unstable();
            for id in woken {
                self.scheduler.ready_queue.push_back(id);
            }
        }
    }

    fn suspend_and_switch(&mut self, req: YieldRequest) -> Result<Option<Value>, String> {
        let cur_id = self.scheduler.current_task_id;
        let wait_kind = match req {
            YieldRequest::Yield => {
                self.scheduler.ready_queue.push_back(cur_id);
                TaskWait::Ready
            }
            YieldRequest::Sleep(ms) => {
                if self.virtual_time_ms.is_none() && self.is_sandboxed() && ms > 1000 {
                    return Err("Sandbox sleep limit is 1000 ms per call".to_string());
                }
                let deadline = self.current_clock_ms().saturating_add(ms);
                TaskWait::Sleeping(deadline)
            }
            YieldRequest::Join(target_id) => {
                self.scheduler
                    .join_waiters
                    .entry(target_id)
                    .or_default()
                    .push(cur_id);
                TaskWait::Join(target_id)
            }
            YieldRequest::ChanSend { ch_id, val } => {
                let ch = self
                    .scheduler
                    .channels
                    .get_mut(&ch_id)
                    .ok_or_else(|| "channel.send(): invalid channel".to_string())?;
                ch.send_waiters.push_back((cur_id, val));
                TaskWait::ChanSend(ch_id)
            }
            YieldRequest::ChanRecv { ch_id } => {
                let ch = self
                    .scheduler
                    .channels
                    .get_mut(&ch_id)
                    .ok_or_else(|| "channel.recv(): invalid channel".to_string())?;
                ch.recv_waiters.push_back(cur_id);
                TaskWait::ChanRecv(ch_id)
            }
            YieldRequest::SelectRecv { ch_ids } => {
                for &cid in &ch_ids {
                    if let Some(ch) = self.scheduler.channels.get_mut(&cid) {
                        ch.recv_waiters.push_back(cur_id);
                    }
                }
                TaskWait::SelectRecv(ch_ids)
            }
        };
        let mut wake_on_yield = matches!(wait_kind, TaskWait::Ready);
        self.save_current_task_state(wait_kind);
        if wake_on_yield {
            if let Some(t) = self.scheduler.tasks.get_mut(&cur_id) {
                t.wake_value = Some(Ok(Value::Unit));
            }
            wake_on_yield = false;
            let _ = wake_on_yield;
        }
        let next_id = self.pick_next_ready_or_advance()?;
        self.load_task_state(next_id)
    }

    fn resume_after_suspend(
        &mut self,
        req: YieldRequest,
        target_depth: usize,
    ) -> Result<(), String> {
        match self.suspend_and_switch(req) {
            Ok(wake_val) => {
                if self.frames.len() == target_depth
                    && target_depth == 0
                    && self.scheduler.current_task_id != 0
                {
                    return self.finish_current_green_task(Ok(wake_val.unwrap_or(Value::Unit)));
                }
                if let Some(v) = wake_val {
                    self.stack.push(v);
                }
                Ok(())
            }
            Err(err) => {
                if self.frames.len() == target_depth
                    && target_depth == 0
                    && self.scheduler.current_task_id != 0
                {
                    return self.finish_current_green_task(Err(err));
                }
                Err(err)
            }
        }
    }

    fn finish_current_green_task(
        &mut self,
        mut outcome: Result<Value, String>,
    ) -> Result<(), String> {
        loop {
            let cur_id = self.scheduler.current_task_id;
            let waiters = self
                .scheduler
                .join_waiters
                .remove(&cur_id)
                .unwrap_or_default();
            self.save_current_task_state(TaskWait::Done);
            if let Some(t) = self.scheduler.tasks.get_mut(&cur_id) {
                t.result = Some(outcome.clone());
                t.stack.clear();
                t.frames.clear();
                t.try_handlers.clear();
                t.cleanup_stack.clear();
            }
            for wid in waiters {
                if let Some(wt) = self.scheduler.tasks.get_mut(&wid) {
                    if matches!(wt.wait, TaskWait::Join(tid) if tid == cur_id) {
                        wt.wait = TaskWait::Ready;
                        wt.wake_value = Some(outcome.clone());
                        self.scheduler.ready_queue.push_back(wid);
                    }
                }
            }
            let next_id = self.pick_next_ready_or_advance()?;
            match self.load_task_state(next_id) {
                Ok(wake) => {
                    if self.frames.is_empty() && self.scheduler.current_task_id != 0 {
                        outcome = Ok(wake.unwrap_or(Value::Unit));
                        continue;
                    }
                    if let Some(val) = wake {
                        self.stack.push(val);
                    }
                    return Ok(());
                }
                Err(err) => {
                    if self.frames.is_empty() && self.scheduler.current_task_id != 0 {
                        outcome = Err(err);
                        continue;
                    }
                    return Err(err);
                }
            }
        }
    }

    fn select_result_dict(idx: usize, val: Value, closed: bool) -> Value {
        let mut map = new_dict_with_capacity(3);
        map.insert("index".to_string(), Value::Int(idx as i64));
        map.insert("value".to_string(), val);
        map.insert("closed".to_string(), Value::Bool(closed));
        Value::dict(map)
    }

    pub(crate) fn spawn_green_task(
        &mut self,
        callee: Value,
        args: &[Value],
    ) -> Result<u64, String> {
        if self.scheduler.tasks.len() >= MAX_GREEN_TASKS {
            return Err(format!(
                "task.spawn(): maximum active/completed tasks ({}) exceeded",
                MAX_GREEN_TASKS
            ));
        }
        let Value::Closure(ref closure_ref) = callee else {
            return Err(format!(
                "task.spawn() expects a function/closure, got '{}'",
                callee.type_name()
            ));
        };
        let closure = Rc::clone(closure_ref);
        let (slots, (arg_mask, extra_arg_bits)) = self.build_closure_slots(&closure, args, None)?;
        self.ensure_main_task_slot();
        let mut id = crate::modules::fs::next_secure_handle_id(&mut self.scheduler.next_task_id);
        while id == 0 || self.scheduler.tasks.contains_key(&id) {
            id = crate::modules::fs::next_secure_handle_id(&mut self.scheduler.next_task_id);
        }

        let mut task_perms = self.permissions.clone();
        if let Some(ref cap) = closure.captured_policy {
            task_perms = Self::intersect_permissions(&task_perms, cap);
        }
        let task_sandboxed = !task_perms.allow_all;
        let task_instr_left = match task_perms.max_instructions {
            Some(cap) => self.instructions_left.min(cap),
            None => self.instructions_left,
        };
        let mut stack = Vec::with_capacity(slots.len() + 1);
        stack.push(Value::Closure(closure.clone()));
        stack.extend(slots);
        let frames = vec![CallFrame {
            closure,
            ip: 0,
            base: 0,
            arg_mask,
        }];
        if let Some(extra) = extra_arg_bits {
            self.extra_arg_frames.push((1, id, extra));
        }
        self.scheduler.tasks.insert(
            id,
            GreenTask {
                stack,
                frames,
                try_handlers: Vec::new(),
                cleanup_stack: Vec::new(),
                open_upvalues: Vec::new(),
                reopen_upvalues: Vec::new(),
                permissions: task_perms,
                sandboxed: task_sandboxed,
                instructions_left: task_instr_left,
                wait: TaskWait::Ready,
                wake_value: None,
                result: None,
            },
        );
        self.scheduler.ready_queue.push_back(id);
        Ok(id)
    }

    pub(crate) fn yield_current_task(&mut self) -> Result<(), String> {
        if self.execute_depth != 1 {
            return Err("Cannot yield task from inside nested native callback".to_string());
        }
        if !self.scheduler.tasks.is_empty() {
            self.scheduler.pending_yield = Some(YieldRequest::Yield);
        }
        Ok(())
    }

    pub(crate) fn sleep_green_task(&mut self, ms: u64) -> Result<(), String> {
        if self.execute_depth == 1 && !self.scheduler.tasks.is_empty() {
            self.scheduler.pending_yield = Some(YieldRequest::Sleep(ms));
            return Ok(());
        }
        self.sleep_bounded(ms)
    }

    pub(crate) fn join_green_task(&mut self, target_id: u64) -> Result<Value, String> {
        if target_id == self.scheduler.current_task_id {
            return Err("task.join(): cannot join current task".to_string());
        }
        let task = self
            .scheduler
            .tasks
            .get(&target_id)
            .ok_or_else(|| "task.join(): unknown task handle".to_string())?;
        if let Some(res) = &task.result {
            return res.clone();
        }
        if self.execute_depth != 1 {
            return Err(
                "Cannot join unfinished task from inside nested native callback".to_string(),
            );
        }
        self.scheduler.pending_yield = Some(YieldRequest::Join(target_id));
        Ok(Value::Unit)
    }

    pub(crate) fn is_task_done(&self, target_id: u64) -> bool {
        self.scheduler
            .tasks
            .get(&target_id)
            .is_some_and(|t| t.result.is_some())
    }

    pub(crate) fn run_with_timeout(&mut self, ms: u64, callee: Value) -> Result<Value, String> {
        let prev_limit = self.permissions.max_duration_ms;
        let now = self.current_clock_ms();
        let target_limit = now.saturating_add(ms);
        self.permissions.max_duration_ms =
            Some(prev_limit.map_or(target_limit, |p| p.min(target_limit)));
        let res = self.call_value(callee, &[]);
        self.permissions.max_duration_ms = prev_limit;
        if let Err(ref e) = res {
            if e.contains("Execution timeout (") && self.check_timeout().is_ok() {
                self.fatal_error_active.set(false);
            }
        }
        self.check_timeout()?;

        let mut map = new_dict_with_capacity(2);
        match res {
            Ok(v) => {
                map.insert("ok".to_string(), Value::Bool(true));
                map.insert("value".to_string(), v);
            }
            Err(e) => {
                if self.is_fatal_active() {
                    return Err(e);
                }
                map.insert("ok".to_string(), Value::Bool(false));
                map.insert("error".to_string(), Value::from_str(e));
            }
        }
        Ok(Value::dict(map))
    }

    pub(crate) fn create_channel(&mut self, capacity: usize) -> Result<u64, String> {
        if self.scheduler.channels.len() >= MAX_CHANNELS {
            return Err(format!(
                "channel.bounded(): maximum channels ({}) exceeded",
                MAX_CHANNELS
            ));
        }
        let prealloc = capacity.min(64);
        self.charge_alloc(
            prealloc
                .saturating_mul(std::mem::size_of::<Value>())
                .saturating_add(128),
        )?;
        let mut id = crate::modules::fs::next_secure_handle_id(&mut self.scheduler.next_chan_id);
        while id == 0 || self.scheduler.channels.contains_key(&id) {
            id = crate::modules::fs::next_secure_handle_id(&mut self.scheduler.next_chan_id);
        }
        self.scheduler.channels.insert(
            id,
            ChannelState {
                capacity,
                queue: VecDeque::with_capacity(prealloc),
                closed: false,
                send_waiters: VecDeque::new(),
                recv_waiters: VecDeque::new(),
            },
        );
        Ok(id)
    }

    fn wake_one_receiver(&mut self, ch_id: u64, val: Value, closed: bool) -> bool {
        loop {
            let rx_id = {
                let Some(ch) = self.scheduler.channels.get_mut(&ch_id) else {
                    return false;
                };
                ch.recv_waiters.pop_front()
            };
            let Some(tid) = rx_id else {
                return false;
            };
            if let Some(t) = self.scheduler.tasks.get_mut(&tid) {
                match &t.wait {
                    TaskWait::ChanRecv(c) if *c == ch_id => {
                        t.wait = TaskWait::Ready;
                        t.wake_value = Some(Ok(val));
                        self.scheduler.ready_queue.push_back(tid);
                        return true;
                    }
                    TaskWait::SelectRecv(list) => {
                        if let Some(idx) = list.iter().position(|&c| c == ch_id) {
                            t.wait = TaskWait::Ready;
                            t.wake_value = Some(Ok(Self::select_result_dict(idx, val, closed)));
                            self.scheduler.ready_queue.push_back(tid);
                            return true;
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn promote_one_sender(&mut self, ch_id: u64) {
        loop {
            let item = {
                let Some(ch) = self.scheduler.channels.get_mut(&ch_id) else {
                    return;
                };
                if ch.queue.len() >= ch.capacity {
                    return;
                }
                ch.send_waiters.pop_front()
            };
            let Some((tid, val)) = item else {
                return;
            };
            let is_waiting = self
                .scheduler
                .tasks
                .get(&tid)
                .is_some_and(|t| matches!(t.wait, TaskWait::ChanSend(c) if c == ch_id));
            if is_waiting {
                if let Some(ch) = self.scheduler.channels.get_mut(&ch_id) {
                    ch.queue.push_back(val);
                }
                if let Some(t) = self.scheduler.tasks.get_mut(&tid) {
                    t.wait = TaskWait::Ready;
                    t.wake_value = Some(Ok(Value::Unit));
                }
                self.scheduler.ready_queue.push_back(tid);
                return;
            }
        }
    }

    pub(crate) fn channel_send(&mut self, ch_id: u64, val: Value) -> Result<(), String> {
        let closed = self
            .scheduler
            .channels
            .get(&ch_id)
            .ok_or_else(|| "channel.send(): invalid channel".to_string())?
            .closed;
        if closed {
            return Err("channel.send(): channel is closed".to_string());
        }
        if self.wake_one_receiver(ch_id, val.clone(), false) {
            return Ok(());
        }
        let has_room = {
            let ch = self.scheduler.channels.get(&ch_id).unwrap();
            ch.queue.len() < ch.capacity
        };
        if has_room {
            self.charge_alloc(std::mem::size_of::<Value>())?;
            let ch = self.scheduler.channels.get_mut(&ch_id).unwrap();
            ch.queue.push_back(val);
            return Ok(());
        }
        if self.execute_depth != 1 {
            return Err("channel.send(): channel is full inside native callback".to_string());
        }
        self.scheduler.pending_yield = Some(YieldRequest::ChanSend { ch_id, val });
        Ok(())
    }

    pub(crate) fn channel_try_send(&mut self, ch_id: u64, val: Value) -> Result<bool, String> {
        let closed = self
            .scheduler
            .channels
            .get(&ch_id)
            .ok_or_else(|| "channel.try_send(): invalid channel".to_string())?
            .closed;
        if closed {
            return Err("channel.try_send(): channel is closed".to_string());
        }
        if self.wake_one_receiver(ch_id, val.clone(), false) {
            return Ok(true);
        }
        let has_room = {
            let ch = self.scheduler.channels.get(&ch_id).unwrap();
            ch.queue.len() < ch.capacity
        };
        if has_room {
            self.charge_alloc(std::mem::size_of::<Value>())?;
            let ch = self.scheduler.channels.get_mut(&ch_id).unwrap();
            ch.queue.push_back(val);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub(crate) fn channel_recv(&mut self, ch_id: u64) -> Result<Value, String> {
        let (popped, closed) = {
            let ch = self
                .scheduler
                .channels
                .get_mut(&ch_id)
                .ok_or_else(|| "channel.recv(): invalid channel".to_string())?;
            (ch.queue.pop_front(), ch.closed)
        };
        if let Some(v) = popped {
            self.promote_one_sender(ch_id);
            return Ok(v);
        }
        if closed {
            return Ok(Value::Unit);
        }
        if self.execute_depth != 1 {
            return Err("channel.recv(): channel is empty inside native callback".to_string());
        }
        self.scheduler.pending_yield = Some(YieldRequest::ChanRecv { ch_id });
        Ok(Value::Unit)
    }

    pub(crate) fn channel_try_recv(&mut self, ch_id: u64) -> Result<(bool, Value, bool), String> {
        let (popped, closed) = {
            let ch = self
                .scheduler
                .channels
                .get_mut(&ch_id)
                .ok_or_else(|| "channel.try_recv(): invalid channel".to_string())?;
            (ch.queue.pop_front(), ch.closed)
        };
        if let Some(v) = popped {
            self.promote_one_sender(ch_id);
            Ok((true, v, false))
        } else {
            Ok((false, Value::Unit, closed))
        }
    }

    pub(crate) fn channel_close(&mut self, ch_id: u64) -> Result<(), String> {
        let ch = self
            .scheduler
            .channels
            .get_mut(&ch_id)
            .ok_or_else(|| "channel.close(): invalid channel".to_string())?;
        if ch.closed {
            return Ok(());
        }
        ch.closed = true;
        let senders: Vec<(u64, Value)> = ch.send_waiters.drain(..).collect();
        for (sid, _) in senders {
            if let Some(t) = self.scheduler.tasks.get_mut(&sid) {
                if matches!(t.wait, TaskWait::ChanSend(c) if c == ch_id) {
                    t.wait = TaskWait::Ready;
                    t.wake_value = Some(Err("channel.send(): channel closed".to_string()));
                    self.scheduler.ready_queue.push_back(sid);
                }
            }
        }
        while self.wake_one_receiver(ch_id, Value::Unit, true) {}
        Ok(())
    }

    pub(crate) fn channel_len(&self, ch_id: u64) -> Result<usize, String> {
        let ch = self
            .scheduler
            .channels
            .get(&ch_id)
            .ok_or_else(|| "channel.len(): invalid channel".to_string())?;
        Ok(ch.queue.len())
    }

    pub(crate) fn channel_is_closed(&self, ch_id: u64) -> Result<bool, String> {
        let ch = self
            .scheduler
            .channels
            .get(&ch_id)
            .ok_or_else(|| "channel.is_closed(): invalid channel".to_string())?;
        Ok(ch.closed)
    }

    pub(crate) fn select_channels(&mut self, ch_ids: &[u64]) -> Result<Value, String> {
        for (idx, &ch_id) in ch_ids.iter().enumerate() {
            let (popped, closed) = {
                let ch = self
                    .scheduler
                    .channels
                    .get_mut(&ch_id)
                    .ok_or_else(|| "task.select(): invalid channel".to_string())?;
                (ch.queue.pop_front(), ch.closed)
            };
            if let Some(v) = popped {
                self.promote_one_sender(ch_id);
                return Ok(Self::select_result_dict(idx, v, false));
            }
            if closed {
                return Ok(Self::select_result_dict(idx, Value::Unit, true));
            }
        }
        if self.execute_depth != 1 {
            return Err("task.select(): cannot block inside nested native callback".to_string());
        }
        self.scheduler.pending_yield = Some(YieldRequest::SelectRecv {
            ch_ids: ch_ids.to_vec(),
        });
        Ok(Value::Unit)
    }
}

fn native_print(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            print!(" ");
        }
        print!("{}", vm.format_value_protocol(arg)?);
    }
    let _ = io::stdout().flush();
    Ok(Value::Unit)
}

fn native_println(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            print!(" ");
        }
        print!("{}", vm.format_value_protocol(arg)?);
    }
    println!();
    Ok(Value::Unit)
}

fn native_eprint(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            eprint!(" ");
        }
        eprint!("{}", vm.format_value_protocol(arg)?);
    }
    let _ = io::stderr().flush();
    Ok(Value::Unit)
}

fn native_eprintln(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            eprint!(" ");
        }
        eprint!("{}", vm.format_value_protocol(arg)?);
    }
    eprintln!();
    Ok(Value::Unit)
}

fn native_len(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("len() expects 1 argument, got {}", args.len()));
    }
    match &args[0] {
        Value::Str(s) => Ok(Value::Int(s.chars().count() as i64)),
        Value::Bytes(b) => Ok(Value::Int(b.len() as i64)),
        Value::List(l) => Ok(Value::Int(l.borrow().len() as i64)),
        Value::Dict(d) => Ok(Value::Int(d.borrow().len() as i64)),
        Value::Set(s) => Ok(Value::Int(s.borrow().items.len() as i64)),
        Value::Buffer(b) => Ok(Value::Int(b.borrow().len as i64)),
        Value::Range(r) => {
            let len = if r.end > r.start {
                (r.end as i128) - (r.start as i128)
            } else {
                0
            };
            Ok(Value::Int(len.min(i64::MAX as i128) as i64))
        }
        other => Err(format!("len() not supported for '{}'", other.type_name())),
    }
}

fn native_push(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("push() expects 2 arguments, got {}", args.len()));
    }
    match &args[0] {
        Value::List(l) => {
            let mut borrowed = l.borrow_mut();
            if borrowed.len() >= 10_000_000 {
                return Err("push() list size exceeds maximum limit of 10,000,000".to_string());
            }
            vm.charge_alloc(std::mem::size_of::<Value>())?;
            borrowed.push(args[1].clone());
            Ok(args[0].clone())
        }
        other => Err(format!(
            "push() expects a list, got '{}'",
            other.type_name()
        )),
    }
}

fn native_pop(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("pop() expects 1 argument, got {}", args.len()));
    }
    match &args[0] {
        Value::List(l) => l
            .borrow_mut()
            .pop()
            .ok_or_else(|| "pop() called on empty list".to_string()),
        other => Err(format!("pop() expects a list, got '{}'", other.type_name())),
    }
}

fn native_range(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    let (start, end) = match args {
        [Value::Int(end)] => (0, *end),
        [Value::Int(start), Value::Int(end)] => (*start, *end),
        _ => return Err("range() expects (end) or (start, end) integers".to_string()),
    };
    Ok(Value::range(start, end))
}

fn collect_iterable(vm: &mut VM, val: &Value, fn_name: &str) -> Result<Vec<Value>, String> {
    collect_iterable_inner(vm, val, fn_name, true)
}

fn collect_iterable_inner(
    vm: &mut VM,
    val: &Value,
    fn_name: &str,
    allow_struct_iter: bool,
) -> Result<Vec<Value>, String> {
    match val {
        Value::List(l) => {
            let len = l.borrow().len();
            vm.charge_alloc(len.saturating_mul(std::mem::size_of::<Value>()))?;
            Ok(l.borrow().0.clone())
        }
        Value::Set(s) => {
            let len = s.borrow().items.len();
            vm.charge_alloc(len.saturating_mul(std::mem::size_of::<Value>()))?;
            Ok(s.borrow().items.clone())
        }
        Value::Str(s) => {
            let len = s.chars().count();
            vm.charge_alloc(len.saturating_mul(std::mem::size_of::<Value>()))?;
            Ok(s.chars().map(|c| Value::from_str(c.to_string())).collect())
        }
        Value::Bytes(b) => {
            if b.len() > 10_000_000 {
                return Err(format!(
                    "{}() bytes size exceeds maximum limit of 10,000,000",
                    fn_name
                ));
            }
            vm.charge_alloc(b.len().saturating_mul(std::mem::size_of::<Value>()))?;
            Ok(b.iter().map(|&x| Value::Int(x as i64)).collect())
        }
        Value::Range(r) => {
            let count = if r.end > r.start {
                (r.end as i128 - r.start as i128) as u128
            } else {
                0
            };
            if count > 10_000_000 {
                return Err(format!(
                    "{}() range size exceeds maximum limit of 10,000,000",
                    fn_name
                ));
            }
            vm.charge_alloc((count as usize).saturating_mul(std::mem::size_of::<Value>()))?;
            Ok((r.start..r.end).map(Value::Int).collect())
        }
        Value::StructInstance(inst) if allow_struct_iter => {
            let Some(iter_fn) = inst.def.methods.get("iter").cloned() else {
                return Err(format!(
                    "{}() expects an iterable collection, got '{}'",
                    fn_name, inst.def.name
                ));
            };
            let next_val = vm.call_value(iter_fn, &[val.clone()])?;
            collect_iterable_inner(vm, &next_val, fn_name, false)
        }
        other => Err(format!(
            "{}() expects a list, str, set, bytes, or range, got '{}'",
            fn_name,
            other.type_name()
        )),
    }
}

fn native_map(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("map() expects 2 arguments, got {}", args.len()));
    }
    let items = collect_iterable(vm, &args[0], "map")?;
    let func = args[1].clone();
    let mut out = Vec::with_capacity(items.len());
    for (i, item) in items.into_iter().enumerate() {
        if (i & 1023) == 0 {
            vm.check_timeout()?;
        }
        out.push(vm.call_value(func.clone(), &[item])?);
    }
    Ok(Value::list(out))
}

fn native_filter(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("filter() expects 2 arguments, got {}", args.len()));
    }
    let items = collect_iterable(vm, &args[0], "filter")?;
    let func = args[1].clone();
    let mut out = Vec::new();
    for (i, item) in items.into_iter().enumerate() {
        if (i & 1023) == 0 {
            vm.check_timeout()?;
        }
        let keep = vm.call_value(func.clone(), std::slice::from_ref(&item))?;
        if keep.is_truthy() {
            out.push(item);
        }
    }
    Ok(Value::list(out))
}

fn native_reduce(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 3 {
        return Err(format!("reduce() expects 3 arguments, got {}", args.len()));
    }
    let items = collect_iterable(vm, &args[0], "reduce")?;
    let mut acc = args[1].clone();
    let func = args[2].clone();
    for (i, item) in items.into_iter().enumerate() {
        if (i & 1023) == 0 {
            vm.check_timeout()?;
        }
        acc = vm.call_value(func.clone(), &[acc, item])?;
    }
    Ok(acc)
}

fn native_str(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("str() expects 1 argument, got {}", args.len()));
    }
    let s = vm.format_value_protocol(&args[0])?;
    vm.charge_alloc(s.len())?;
    Ok(Value::from_str(s))
}

fn native_int(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("int() expects 1 argument, got {}", args.len()));
    }
    match &args[0] {
        Value::Int(v) => Ok(Value::Int(*v)),
        Value::Float(v) => Ok(Value::Int(*v as i64)),
        Value::Bool(b) => Ok(Value::Int(if *b { 1 } else { 0 })),
        Value::Str(s) => s
            .trim()
            .parse::<i64>()
            .map(Value::Int)
            .map_err(|_| format!("Cannot convert {:?} to int", s)),
        other => Err(format!("Cannot convert '{}' to int", other.type_name())),
    }
}

fn native_float(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("float() expects 1 argument, got {}", args.len()));
    }
    match &args[0] {
        Value::Int(v) => Ok(Value::Float(*v as f64)),
        Value::Float(v) => Ok(Value::Float(*v)),
        Value::Str(s) => s
            .trim()
            .parse::<f64>()
            .map(Value::Float)
            .map_err(|_| format!("Cannot convert {:?} to float", s)),
        other => Err(format!("Cannot convert '{}' to float", other.type_name())),
    }
}

fn native_bytes(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("bytes() expects 1 argument, got {}", args.len()));
    }
    match &args[0] {
        Value::Bytes(b) => Ok(Value::Bytes(b.clone())),
        Value::Int(n) => {
            if *n < 0 || *n > 64 * 1024 * 1024 {
                return Err("bytes() length must be between 0 and 64 MiB".to_string());
            }
            let len = *n as usize;
            vm.charge_alloc(len)?;
            Ok(Value::Bytes(Rc::new(vec![0u8; len])))
        }
        other => {
            let raw = other.as_bytes_cow("bytes()")?;
            if raw.len() > 64 * 1024 * 1024 {
                return Err("bytes() size exceeds 64 MiB limit".to_string());
            }
            vm.charge_alloc(raw.len())?;
            Ok(Value::Bytes(Rc::new(raw.into_owned())))
        }
    }
}

fn native_type_of(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("type_of() expects 1 argument, got {}", args.len()));
    }
    Ok(Value::from_str(args[0].type_name()))
}

fn native_keys(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("keys() expects 1 argument, got {}", args.len()));
    }
    match &args[0] {
        Value::Dict(d) => {
            let key_bytes: usize = {
                let map = d.borrow();
                map.keys()
                    .map(|k| std::mem::size_of::<Value>().saturating_add(k.len()))
                    .sum()
            };
            vm.charge_alloc(key_bytes)?;
            let mut keys: Vec<String> = d.borrow().keys().cloned().collect();
            keys.sort();
            let list: Vec<Value> = keys.into_iter().map(Value::from_str).collect();
            Ok(Value::list(list))
        }
        other => Err(format!(
            "keys() expects a dict, got '{}'",
            other.type_name()
        )),
    }
}

fn native_values(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("values() expects 1 argument, got {}", args.len()));
    }
    match &args[0] {
        Value::Dict(d) => {
            let count = d.borrow().len();
            vm.charge_alloc(count.saturating_mul(std::mem::size_of::<Value>()))?;
            let map = d.borrow();
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let list: Vec<Value> = keys.into_iter().map(|k| map[k].clone()).collect();
            Ok(Value::list(list))
        }
        other => Err(format!(
            "values() expects a dict, got '{}'",
            other.type_name()
        )),
    }
}

fn native_entries(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("entries() expects 1 argument, got {}", args.len()));
    }
    match &args[0] {
        Value::Dict(d) => {
            let bytes: usize = {
                let map = d.borrow();
                map.keys()
                    .map(|k| {
                        std::mem::size_of::<Value>()
                            .saturating_mul(3)
                            .saturating_add(k.len())
                            .saturating_add(24)
                    })
                    .sum()
            };
            vm.charge_alloc(bytes)?;
            let map = d.borrow();
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let list: Vec<Value> = keys
                .into_iter()
                .map(|k| {
                    Value::list(vec![
                        Value::from_str(k.clone()),
                        map[k].clone(),
                    ])
                })
                .collect();
            Ok(Value::list(list))
        }
        other => Err(format!(
            "entries() expects a dict, got '{}'",
            other.type_name()
        )),
    }
}

fn native_get(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() < 2 || args.len() > 3 {
        return Err("get() expects (dict, key, [default])".to_string());
    }
    let default = args.get(2).cloned().unwrap_or(Value::Unit);
    match (&args[0], &args[1]) {
        (Value::Dict(d), Value::Str(k)) => {
            Ok(d.borrow().get(k.as_str()).cloned().unwrap_or(default))
        }
        _ => Err("get() expects (dict, string_key, [default])".to_string()),
    }
}

fn native_remove(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("remove() expects 2 arguments, got {}", args.len()));
    }
    match (&args[0], &args[1]) {
        (Value::Dict(d), Value::Str(k)) => {
            Ok(d.borrow_mut().remove(k.as_str()).unwrap_or(Value::Unit))
        }
        (Value::List(l), Value::Int(i)) => {
            let mut list = l.borrow_mut();
            let len = list.len() as i64;
            let idx = if *i < 0 { len + *i } else { *i };
            if idx < 0 || idx >= len {
                return Err(format!("remove() index {} out of bounds", i));
            }
            Ok(list.remove(idx as usize))
        }
        _ => Err("remove() expects (dict, key) or (list, index)".to_string()),
    }
}

fn native_sort(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("sort() expects 1 argument, got {}", args.len()));
    }
    vm.check_timeout()?;
    let list = match &args[0] {
        Value::List(l) => l,
        other => {
            return Err(format!(
                "sort() expects a list, got '{}'",
                other.type_name()
            ));
        }
    };
    let item_count = list.borrow().len();
    vm.charge_alloc(item_count.saturating_mul(std::mem::size_of::<Value>()))?;
    let log2 = (usize::BITS - item_count.max(1).leading_zeros()) as u64;
    vm.charge_work(((item_count as u64).saturating_mul(log2) / 32).max(1))?;
    let mut items = list.borrow().0.clone();
    if items.len() > 1 {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum SortKind {
            Num,
            Str,
            Bool,
        }
        let kind_of = |v: &Value| -> Result<SortKind, String> {
            match v {
                Value::Int(_) => Ok(SortKind::Num),
                Value::Float(f) if !f.is_nan() => Ok(SortKind::Num),
                Value::Float(_) => Err("sort() cannot compare NaN floats".to_string()),
                Value::Str(_) => Ok(SortKind::Str),
                Value::Bool(_) => Ok(SortKind::Bool),
                other => Err(format!("sort() cannot compare '{}'", other.type_name())),
            }
        };
        let first_kind = kind_of(&items[0])?;
        for (i, item) in items.iter().enumerate().skip(1) {
            if (i & 4095) == 0 {
                vm.check_timeout()?;
            }
            let k = kind_of(item)?;
            if k != first_kind {
                return Err(format!(
                    "sort() cannot compare '{}' and '{}'",
                    items[0].type_name(),
                    item.type_name()
                ));
            }
        }
        items.sort_by(|a, b| {
            compare_order_values(a, b, "sort").unwrap_or(std::cmp::Ordering::Equal)
        });
    }
    Ok(Value::list(items))
}

fn compare_order_values(a: &Value, b: &Value, ctx: &str) -> Result<std::cmp::Ordering, String> {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Ok(x.cmp(y)),
        (Value::Float(x), Value::Float(y)) => x
            .partial_cmp(y)
            .ok_or_else(|| format!("{}() cannot compare NaN floats", ctx)),
        (Value::Int(x), Value::Float(y)) => crate::value::cmp_int_float(*x, *y)
            .ok_or_else(|| format!("{}() cannot compare NaN floats", ctx)),
        (Value::Float(x), Value::Int(y)) => crate::value::cmp_int_float(*y, *x)
            .map(|o| o.reverse())
            .ok_or_else(|| format!("{}() cannot compare NaN floats", ctx)),
        (Value::Str(x), Value::Str(y)) => Ok(x.cmp(y)),
        (Value::Bool(x), Value::Bool(y)) => Ok(x.cmp(y)),
        _ => Err(format!(
            "{}() cannot compare '{}' and '{}'",
            ctx,
            a.type_name(),
            b.type_name()
        )),
    }
}

fn native_reverse(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("reverse() expects 1 argument, got {}", args.len()));
    }
    match &args[0] {
        Value::List(l) => {
            let count = l.borrow().len();
            vm.charge_alloc(count.saturating_mul(std::mem::size_of::<Value>()))?;
            let mut items = l.borrow().0.clone();
            items.reverse();
            Ok(Value::list(items))
        }
        Value::Str(s) => {
            vm.charge_alloc(s.len())?;
            Ok(Value::from_str(s.chars().rev().collect::<String>()))
        }
        other => Err(format!(
            "reverse() expects a list or string, got '{}'",
            other.type_name()
        )),
    }
}

fn native_has(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("has() expects 2 arguments, got {}", args.len()));
    }
    match (&args[0], &args[1]) {
        (Value::Dict(d), Value::Str(k)) => Ok(Value::Bool(d.borrow().contains_key(k.as_str()))),
        (Value::Set(s), item) => Ok(Value::Bool(s.borrow().contains(item))),
        _ => Err("has() expects (dict, string_key) or (set, item)".to_string()),
    }
}

fn read_line_impl(vm: &mut VM, args: &[Value], fn_name: &str) -> Result<Value, String> {
    use std::io::{BufRead, Read};
    if !args.is_empty() {
        return Err(format!(
            "{}() expects 0 arguments, got {}",
            fn_name,
            args.len()
        ));
    }
    const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
    let stdin = io::stdin();
    let mut handle = stdin.lock().take((MAX_LINE_BYTES + 1) as u64);
    let mut buf = Vec::new();
    let n = handle
        .read_until(b'\n', &mut buf)
        .map_err(|e| format!("Failed to read line: {}", e))?;
    if n == 0 {
        return Ok(Value::Unit);
    }
    if buf.len() > MAX_LINE_BYTES {
        return Err(format!("{}(): line exceeds 16 MiB limit", fn_name));
    }
    vm.charge_io(buf.len())?;
    vm.charge_alloc(buf.len())?;
    let input = String::from_utf8_lossy(&buf);
    Ok(Value::from_str(input.trim_end_matches(&['\r', '\n'][..])))
}

fn native_read_line(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    read_line_impl(vm, args, "read_line")
}

fn native_read_line_opt(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    read_line_impl(vm, args, "read_line_opt")
}

fn native_stdin_read_all(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    use std::io::Read;
    if !args.is_empty() {
        return Err(format!(
            "stdin_read_all() expects 0 arguments, got {}",
            args.len()
        ));
    }
    const MAX_STDIN_BYTES: usize = 16 * 1024 * 1024;
    let stdin = io::stdin();
    let mut handle = stdin.lock().take((MAX_STDIN_BYTES + 1) as u64);
    let mut buf = Vec::new();
    handle
        .read_to_end(&mut buf)
        .map_err(|e| format!("Failed to read stdin: {}", e))?;
    if buf.len() > MAX_STDIN_BYTES {
        return Err("stdin_read_all(): input exceeds 16 MiB limit".to_string());
    }
    vm.charge_io(buf.len())?;
    vm.charge_alloc(buf.len())?;
    Ok(Value::from_str(String::from_utf8_lossy(&buf)))
}

fn native_stdin_read_bytes(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    use std::io::Read;
    if !args.is_empty() {
        return Err(format!(
            "stdin_read_bytes() expects 0 arguments, got {}",
            args.len()
        ));
    }
    const MAX_STDIN_BYTES: usize = 16 * 1024 * 1024;
    let stdin = io::stdin();
    let mut handle = stdin.lock().take((MAX_STDIN_BYTES + 1) as u64);
    let mut buf = Vec::new();
    handle
        .read_to_end(&mut buf)
        .map_err(|e| format!("Failed to read stdin: {}", e))?;
    if buf.len() > MAX_STDIN_BYTES {
        return Err("stdin_read_bytes(): input exceeds 16 MiB limit".to_string());
    }
    vm.charge_io(buf.len())?;
    vm.charge_alloc(buf.len())?;
    Ok(Value::Bytes(Rc::new(buf)))
}

fn native_clock(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if !args.is_empty() {
        return Err(format!("clock() expects 0 arguments, got {}", args.len()));
    }
    Ok(Value::Float(vm.start_time.elapsed().as_secs_f64()))
}

fn native_enumerate(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!(
            "enumerate() expects 1 argument, got {}",
            args.len()
        ));
    }
    let items = collect_iterable(vm, &args[0], "enumerate")?;
    vm.charge_alloc(items.len().saturating_mul(std::mem::size_of::<Value>() * 2))?;
    let out: Vec<Value> = items
        .into_iter()
        .enumerate()
        .map(|(i, v)| Value::list(vec![Value::Int(i as i64), v]))
        .collect();
    Ok(Value::list(out))
}

fn native_zip(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("zip() expects 2 arguments, got {}", args.len()));
    }
    let a = collect_iterable(vm, &args[0], "zip")?;
    let b = collect_iterable(vm, &args[1], "zip")?;
    let pairs = a.len().min(b.len());
    vm.charge_alloc(pairs.saturating_mul(std::mem::size_of::<Value>() * 2))?;
    let out: Vec<Value> = a
        .into_iter()
        .zip(b)
        .map(|(x, y)| Value::list(vec![x, y]))
        .collect();
    Ok(Value::list(out))
}

fn native_take(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("take() expects 2 arguments, got {}", args.len()));
    }
    let n = match &args[1] {
        Value::Int(v) if *v >= 0 => *v as usize,
        _ => return Err("take() count must be a non-negative integer".to_string()),
    };
    if n > 10_000_000 {
        return Err("take() count exceeds maximum limit of 10,000,000".to_string());
    }
    match &args[0] {
        Value::Range(r) => {
            if r.end <= r.start || n == 0 {
                return Ok(Value::list(Vec::new()));
            }
            let max_end = (r.start as i128 + n as i128).min(r.end as i128) as i64;
            let count = (max_end as i128 - r.start as i128).max(0) as usize;
            vm.charge_alloc(count.saturating_mul(std::mem::size_of::<Value>()))?;
            let out: Vec<Value> = (r.start..max_end).map(Value::Int).collect();
            Ok(Value::list(out))
        }
        Value::List(l) => {
            let take_n = l.borrow().len().min(n);
            vm.charge_alloc(take_n.saturating_mul(std::mem::size_of::<Value>()))?;
            let out: Vec<Value> = l.borrow().iter().take(n).cloned().collect();
            Ok(Value::list(out))
        }
        Value::Bytes(b) => {
            let take_n = b.len().min(n);
            vm.charge_alloc(take_n)?;
            Ok(Value::Bytes(Rc::new(b[..take_n].to_vec())))
        }
        other => Err(format!(
            "take() expects a list, bytes, or range, got '{}'",
            other.type_name()
        )),
    }
}

fn native_skip(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("skip() expects 2 arguments, got {}", args.len()));
    }
    let n = match &args[1] {
        Value::Int(v) if *v >= 0 => *v as usize,
        _ => return Err("skip() count must be a non-negative integer".to_string()),
    };
    match &args[0] {
        Value::Range(r) => {
            let new_start = (r.start as i128 + n as i128).min(r.end as i128) as i64;
            Ok(Value::range(new_start, r.end))
        }
        Value::List(l) => {
            let rem = l.borrow().len().saturating_sub(n);
            vm.charge_alloc(rem.saturating_mul(std::mem::size_of::<Value>()))?;
            let out: Vec<Value> = l.borrow().iter().skip(n).cloned().collect();
            Ok(Value::list(out))
        }
        Value::Bytes(b) => {
            let start = n.min(b.len());
            let rem = b.len() - start;
            vm.charge_alloc(rem)?;
            Ok(Value::Bytes(Rc::new(b[start..].to_vec())))
        }
        other => Err(format!(
            "skip() expects a list, bytes, or range, got '{}'",
            other.type_name()
        )),
    }
}

fn native_any(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("any() expects 2 arguments, got {}", args.len()));
    }
    let items = collect_iterable(vm, &args[0], "any")?;
    let func = args[1].clone();
    for (i, item) in items.into_iter().enumerate() {
        if (i & 1023) == 0 {
            vm.check_timeout()?;
        }
        if vm.call_value(func.clone(), &[item])?.is_truthy() {
            return Ok(Value::Bool(true));
        }
    }
    Ok(Value::Bool(false))
}

fn native_all(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("all() expects 2 arguments, got {}", args.len()));
    }
    let items = collect_iterable(vm, &args[0], "all")?;
    let func = args[1].clone();
    for (i, item) in items.into_iter().enumerate() {
        if (i & 1023) == 0 {
            vm.check_timeout()?;
        }
        if !vm.call_value(func.clone(), &[item])?.is_truthy() {
            return Ok(Value::Bool(false));
        }
    }
    Ok(Value::Bool(true))
}

fn native_find(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("find() expects 2 arguments, got {}", args.len()));
    }
    let items = collect_iterable(vm, &args[0], "find")?;
    let func = args[1].clone();
    for (i, item) in items.into_iter().enumerate() {
        if (i & 1023) == 0 {
            vm.check_timeout()?;
        }
        if vm
            .call_value(func.clone(), std::slice::from_ref(&item))?
            .is_truthy()
        {
            return Ok(item);
        }
    }
    Ok(Value::Unit)
}

fn int_arith_op(
    args: &[Value],
    name: &str,
    checked: bool,
    op: fn(i64, i64) -> Option<i64>,
    wrap_op: fn(i64, i64) -> i64,
) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("{}() expects 2 integer arguments", name));
    }
    match (&args[0], &args[1]) {
        (Value::Int(a), Value::Int(b)) => {
            if checked {
                op(*a, *b)
                    .map(Value::Int)
                    .ok_or_else(|| format!("{}(): integer overflow ({}, {})", name, a, b))
            } else {
                Ok(Value::Int(wrap_op(*a, *b)))
            }
        }
        (a, b) => Err(format!(
            "{}() expects (int, int), got ({}, {})",
            name,
            a.type_name(),
            b.type_name()
        )),
    }
}

fn native_checked_add(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    int_arith_op(
        args,
        "checked_add",
        true,
        i64::checked_add,
        i64::wrapping_add,
    )
}

fn native_checked_sub(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    int_arith_op(
        args,
        "checked_sub",
        true,
        i64::checked_sub,
        i64::wrapping_sub,
    )
}

fn native_checked_mul(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    int_arith_op(
        args,
        "checked_mul",
        true,
        i64::checked_mul,
        i64::wrapping_mul,
    )
}

fn native_wrapping_add(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    int_arith_op(
        args,
        "wrapping_add",
        false,
        i64::checked_add,
        i64::wrapping_add,
    )
}

fn native_wrapping_sub(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    int_arith_op(
        args,
        "wrapping_sub",
        false,
        i64::checked_sub,
        i64::wrapping_sub,
    )
}

fn native_wrapping_mul(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    int_arith_op(
        args,
        "wrapping_mul",
        false,
        i64::checked_mul,
        i64::wrapping_mul,
    )
}

fn native_is_same(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("is_same() expects 2 arguments, got {}", args.len()));
    }
    Ok(Value::Bool(args[0].is_same(&args[1])))
}

fn native_repr(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("repr() expects 1 argument, got {}", args.len()));
    }
    let out = args[0].repr_string();
    vm.charge_alloc(out.len())?;
    Ok(Value::from_str(out))
}

fn native_try_int(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("try_int() expects 1 argument, got {}", args.len()));
    }
    match &args[0] {
        Value::Int(v) => Ok(Value::Int(*v)),
        Value::Float(v) => {
            if !v.is_finite() || *v < (i64::MIN as f64) || *v >= 9223372036854775808.0 {
                Ok(Value::Unit)
            } else {
                Ok(Value::Int(*v as i64))
            }
        }
        Value::Bool(b) => Ok(Value::Int(if *b { 1 } else { 0 })),
        Value::Str(s) => Ok(s
            .trim()
            .parse::<i64>()
            .map(Value::Int)
            .unwrap_or(Value::Unit)),
        _ => Ok(Value::Unit),
    }
}

fn native_try_float(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!(
            "try_float() expects 1 argument, got {}",
            args.len()
        ));
    }
    match &args[0] {
        Value::Float(v) => {
            if v.is_finite() {
                Ok(Value::Float(*v))
            } else {
                Ok(Value::Unit)
            }
        }
        Value::Int(v) => Ok(Value::Float(*v as f64)),
        Value::Bool(b) => Ok(Value::Float(if *b { 1.0 } else { 0.0 })),
        Value::Str(s) => match s.trim().parse::<f64>() {
            Ok(v) if v.is_finite() => Ok(Value::Float(v)),
            _ => Ok(Value::Unit),
        },
        _ => Ok(Value::Unit),
    }
}

fn type_check(args: &[Value], name: &str, pred: fn(&Value) -> bool) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("{}() expects 1 argument, got {}", name, args.len()));
    }
    Ok(Value::Bool(pred(&args[0])))
}

fn native_is_unit(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    type_check(args, "is_unit", |v| matches!(v, Value::Unit))
}
fn native_is_int(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    type_check(args, "is_int", |v| matches!(v, Value::Int(_)))
}
fn native_is_float(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    type_check(args, "is_float", |v| matches!(v, Value::Float(_)))
}
fn native_is_bool(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    type_check(args, "is_bool", |v| matches!(v, Value::Bool(_)))
}
fn native_is_str(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    type_check(args, "is_str", |v| matches!(v, Value::Str(_)))
}
fn native_is_bytes(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    type_check(args, "is_bytes", |v| matches!(v, Value::Bytes(_)))
}
fn native_is_list(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    type_check(args, "is_list", |v| matches!(v, Value::List(_)))
}
fn native_is_dict(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    type_check(args, "is_dict", |v| matches!(v, Value::Dict(_)))
}
fn native_is_set(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    type_check(args, "is_set", |v| matches!(v, Value::Set(_)))
}
fn native_is_fn(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    type_check(args, "is_fn", |v| {
        matches!(
            v,
            Value::Closure(_) | Value::NativeFn(_) | Value::BoundMethod(_)
        )
    })
}

pub(crate) fn native_is_empty(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("is_empty() expects 1 argument, got {}", args.len()));
    }
    let empty = match &args[0] {
        Value::Str(s) => s.is_empty(),
        Value::Bytes(b) => b.is_empty(),
        Value::List(l) => l.borrow().is_empty(),
        Value::Dict(d) => d.borrow().is_empty(),
        Value::Set(s) => s.borrow().items.is_empty(),
        Value::Range(r) => r.end <= r.start,
        Value::Buffer(b) => b.borrow().len == 0,
        other => {
            return Err(format!(
                "is_empty() expects a collection, string, bytes, or range, got '{}'",
                other.type_name()
            ));
        }
    };
    Ok(Value::Bool(empty))
}

pub(crate) fn native_first(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("first() expects 1 argument, got {}", args.len()));
    }
    match &args[0] {
        Value::List(l) => Ok(l.borrow().first().cloned().unwrap_or(Value::Unit)),
        Value::Bytes(b) => Ok(b
            .first()
            .map(|&v| Value::Int(v as i64))
            .unwrap_or(Value::Unit)),
        Value::Str(s) => Ok(s
            .chars()
            .next()
            .map(|c| Value::from_str(c.to_string()))
            .unwrap_or(Value::Unit)),
        Value::Range(r) => {
            if r.start < r.end {
                Ok(Value::Int(r.start))
            } else {
                Ok(Value::Unit)
            }
        }
        other => Err(format!(
            "first() expects a list, str, bytes, or range, got '{}'",
            other.type_name()
        )),
    }
}

pub(crate) fn native_last(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("last() expects 1 argument, got {}", args.len()));
    }
    match &args[0] {
        Value::List(l) => Ok(l.borrow().last().cloned().unwrap_or(Value::Unit)),
        Value::Bytes(b) => Ok(b
            .last()
            .map(|&v| Value::Int(v as i64))
            .unwrap_or(Value::Unit)),
        Value::Str(s) => Ok(s
            .chars()
            .next_back()
            .map(|c| Value::from_str(c.to_string()))
            .unwrap_or(Value::Unit)),
        Value::Range(r) => {
            if r.start < r.end {
                Ok(Value::Int(r.end - 1))
            } else {
                Ok(Value::Unit)
            }
        }
        other => Err(format!(
            "last() expects a list, str, bytes, or range, got '{}'",
            other.type_name()
        )),
    }
}

pub(crate) fn native_find_index(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!(
            "find_index() expects 2 arguments (seq, pred), got {}",
            args.len()
        ));
    }
    let items = collect_iterable(vm, &args[0], "find_index")?;
    let func = args[1].clone();
    for (i, item) in items.into_iter().enumerate() {
        if (i & 1023) == 0 {
            vm.check_timeout()?;
        }
        if vm.call_value(func.clone(), &[item])?.is_truthy() {
            return Ok(Value::Int(i as i64));
        }
    }
    Ok(Value::Int(-1))
}

pub(crate) fn native_count(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.is_empty() || args.len() > 2 {
        return Err(format!(
            "count() expects 1 or 2 arguments (seq, [pred]), got {}",
            args.len()
        ));
    }
    if args.len() == 1 {
        return native_len(vm, args);
    }
    let items = collect_iterable(vm, &args[0], "count")?;
    let func = args[1].clone();
    let mut matched: i64 = 0;
    for (i, item) in items.into_iter().enumerate() {
        if (i & 1023) == 0 {
            vm.check_timeout()?;
        }
        if vm.call_value(func.clone(), &[item])?.is_truthy() {
            matched += 1;
        }
    }
    Ok(Value::Int(matched))
}

pub(crate) fn native_partition(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!(
            "partition() expects 2 arguments (seq, pred), got {}",
            args.len()
        ));
    }
    let items = collect_iterable(vm, &args[0], "partition")?;
    let func = args[1].clone();
    let mut yes = Vec::new();
    let mut no = Vec::new();
    for (i, item) in items.into_iter().enumerate() {
        if (i & 1023) == 0 {
            vm.check_timeout()?;
        }
        if vm
            .call_value(func.clone(), std::slice::from_ref(&item))?
            .is_truthy()
        {
            yes.push(item);
        } else {
            no.push(item);
        }
    }
    Ok(Value::list(vec![
        Value::list(yes),
        Value::list(no),
    ]))
}

pub(crate) fn native_flat_map(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!(
            "flat_map() expects 2 arguments (seq, fn), got {}",
            args.len()
        ));
    }
    let items = collect_iterable(vm, &args[0], "flat_map")?;
    let func = args[1].clone();
    let mut out = Vec::with_capacity(items.len());
    for (i, item) in items.into_iter().enumerate() {
        if (i & 1023) == 0 {
            vm.check_timeout()?;
        }
        let res = vm.call_value(func.clone(), &[item])?;
        match &res {
            Value::List(l) => {
                let inner = l.borrow();
                if out.len().saturating_add(inner.len()) > 1_000_000 {
                    return Err("flat_map() output exceeds 1,000,000 elements limit".to_string());
                }
                vm.charge_alloc(inner.len().saturating_mul(std::mem::size_of::<Value>()))?;
                out.extend(inner.iter().cloned());
            }
            Value::Set(s) => {
                let inner = s.borrow();
                if out.len().saturating_add(inner.items.len()) > 1_000_000 {
                    return Err("flat_map() output exceeds 1,000,000 elements limit".to_string());
                }
                vm.charge_alloc(
                    inner
                        .items
                        .len()
                        .saturating_mul(std::mem::size_of::<Value>()),
                )?;
                out.extend(inner.items.iter().cloned());
            }
            Value::Range(_) => {
                let sub = collect_iterable(vm, &res, "flat_map")?;
                if out.len().saturating_add(sub.len()) > 1_000_000 {
                    return Err("flat_map() output exceeds 1,000,000 elements limit".to_string());
                }
                out.extend(sub);
            }
            _ => {
                if out.len() >= 1_000_000 {
                    return Err("flat_map() output exceeds 1,000,000 elements limit".to_string());
                }
                vm.charge_alloc(std::mem::size_of::<Value>())?;
                out.push(res);
            }
        }
    }
    Ok(Value::list(out))
}

pub(crate) fn native_take_while(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!(
            "take_while() expects 2 arguments (seq, pred), got {}",
            args.len()
        ));
    }
    let items = collect_iterable(vm, &args[0], "take_while")?;
    let func = args[1].clone();
    let mut out = Vec::new();
    for (i, item) in items.into_iter().enumerate() {
        if (i & 1023) == 0 {
            vm.check_timeout()?;
        }
        if vm
            .call_value(func.clone(), std::slice::from_ref(&item))?
            .is_truthy()
        {
            out.push(item);
        } else {
            break;
        }
    }
    Ok(Value::list(out))
}

pub(crate) fn native_drop_while(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!(
            "drop_while() expects 2 arguments (seq, pred), got {}",
            args.len()
        ));
    }
    let items = collect_iterable(vm, &args[0], "drop_while")?;
    let func = args[1].clone();
    let mut dropping = true;
    let mut out = Vec::new();
    for (i, item) in items.into_iter().enumerate() {
        if (i & 1023) == 0 {
            vm.check_timeout()?;
        }
        if dropping {
            if vm
                .call_value(func.clone(), std::slice::from_ref(&item))?
                .is_truthy()
            {
                continue;
            }
            dropping = false;
        }
        out.push(item);
    }
    Ok(Value::list(out))
}

pub(crate) fn native_zip_longest(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() < 2 || args.len() > 3 {
        return Err(format!(
            "zip_longest() expects 2 or 3 arguments (a, b, [fill]), got {}",
            args.len()
        ));
    }
    let a = collect_iterable(vm, &args[0], "zip_longest")?;
    let b = collect_iterable(vm, &args[1], "zip_longest")?;
    let fill = args.get(2).cloned().unwrap_or(Value::Unit);
    let len = a.len().max(b.len());
    vm.charge_alloc(len.saturating_mul(std::mem::size_of::<Value>() * 3 + 24))?;
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let va = a.get(i).cloned().unwrap_or_else(|| fill.clone());
        let vb = b.get(i).cloned().unwrap_or_else(|| fill.clone());
        out.push(Value::list(vec![va, vb]));
    }
    Ok(Value::list(out))
}

fn extremum_by_impl(
    vm: &mut VM,
    args: &[Value],
    pick_max: bool,
    name: &str,
) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!(
            "{}() expects 2 arguments (seq, key_fn), got {}",
            name,
            args.len()
        ));
    }
    let items = collect_iterable(vm, &args[0], name)?;
    if items.is_empty() {
        return Ok(Value::Unit);
    }
    let key_fn = args[1].clone();
    let mut iter = items.into_iter();
    let mut best_item = iter.next().unwrap();
    let mut best_key = vm.call_value(key_fn.clone(), std::slice::from_ref(&best_item))?;
    compare_order_values(&best_key, &best_key, name)?;
    for (i, item) in iter.enumerate() {
        if (i & 1023) == 0 {
            vm.check_timeout()?;
        }
        let key = vm.call_value(key_fn.clone(), std::slice::from_ref(&item))?;
        let ord = compare_order_values(&key, &best_key, name)?;
        let take = if pick_max {
            ord == std::cmp::Ordering::Greater
        } else {
            ord == std::cmp::Ordering::Less
        };
        if take {
            best_item = item;
            best_key = key;
        }
    }
    Ok(best_item)
}

pub(crate) fn native_min_by(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    extremum_by_impl(vm, args, false, "min_by")
}

pub(crate) fn native_max_by(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    extremum_by_impl(vm, args, true, "max_by")
}

fn native_pairs(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("for a, b expects 1 iterable".to_string());
    }
    match &args[0] {
        Value::Dict(_) => native_entries(vm, args),
        Value::List(_) => Ok(args[0].clone()),
        other => Err(format!(
            "for a, b requires a list of pairs or dict, got '{}'",
            other.type_name()
        )),
    }
}

fn is_sensitive_template_label(label: &str) -> bool {
    let lower = label.to_ascii_lowercase();
    lower.contains("secret")
        || lower.contains("token")
        || lower.contains("password")
        || lower.contains("passwd")
        || lower.contains("api_key")
        || lower.contains("apikey")
        || lower.contains("private_key")
        || lower.contains("auth")
}

fn native_tag_eval(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 4 && args.len() != 5 {
        return Err("__tag_eval expects 4 or 5 arguments".to_string());
    }
    let Value::Str(tag) = &args[0] else {
        return Err("__tag_eval tag must be string".to_string());
    };
    let Value::List(parts_rc) = &args[1] else {
        return Err("__tag_eval parts must be list".to_string());
    };
    let Value::List(values_rc) = &args[2] else {
        return Err("__tag_eval values must be list".to_string());
    };
    let Value::List(labels_rc) = &args[3] else {
        return Err("__tag_eval labels must be list".to_string());
    };

    if let Some(local_binding) = args.get(4) {
        if matches!(
            local_binding,
            Value::Closure(_) | Value::NativeFn(_) | Value::BoundMethod(_)
        ) {
            return vm.call_value(local_binding.clone(), &[args[1].clone(), args[2].clone()]);
        } else if !matches!(local_binding, Value::Module(_)) {
            return Err(format!(
                "Cannot call value of type '{}'",
                local_binding.type_name()
            ));
        }
    } else if let Some(&slot) = vm.global_slots.get(tag.as_str()) {
        let maybe_fn = vm.global_values[slot].clone();
        if matches!(
            maybe_fn,
            Value::Closure(_) | Value::NativeFn(_) | Value::BoundMethod(_)
        ) {
            return vm.call_value(maybe_fn, &[args[1].clone(), args[2].clone()]);
        }
    }

    let parts = parts_rc.borrow();
    let values = values_rc.borrow();
    let labels = labels_rc.borrow();

    match tag.as_str() {
        "log" => {
            let mut out = String::new();
            for (i, part) in parts.iter().enumerate() {
                if let Value::Str(s) = part {
                    out.push_str(s);
                }
                if i < values.len() {
                    let lbl = match labels.get(i) {
                        Some(Value::Str(s)) => s.as_str(),
                        _ => "",
                    };
                    if is_sensitive_template_label(lbl) {
                        out.push_str("[REDACTED]");
                    } else {
                        out.push_str(&values[i].to_string());
                    }
                }
            }
            let safe = crate::modules::log::redact_secrets(&out);
            vm.charge_alloc(safe.len())?;
            Ok(Value::from_str(safe))
        }
        "sql" => {
            let mut query = String::new();
            for (i, part) in parts.iter().enumerate() {
                if let Value::Str(s) = part {
                    query.push_str(s);
                }
                if i < values.len() {
                    query.push('?');
                }
            }
            let params_vec = values.0.clone();
            drop((parts, values, labels));
            vm.charge_alloc(query.len() + params_vec.len() * std::mem::size_of::<Value>() + 64)?;
            let mut map = new_dict_with_capacity(2);
            map.insert("query".to_string(), Value::from_str(query));
            map.insert(
                "params".to_string(),
                Value::list(params_vec),
            );
            Ok(Value::dict(map))
        }
        other => Err(format!("Unknown template tag '{}'", other)),
    }
}

fn native_check_needs(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("__check_needs expects 1 list argument".to_string());
    }
    let Value::List(caps_rc) = &args[0] else {
        return Err("__check_needs expects a list".to_string());
    };
    let caps = caps_rc.borrow().clone();
    for entry in caps {
        let Value::List(ref pair_rc) = entry else {
            continue;
        };
        let pair = pair_rc.borrow();
        let Some(Value::Str(cap_name)) = pair.first() else {
            continue;
        };
        let cap_args: Vec<String> = match pair.get(1) {
            Some(Value::List(l)) => l
                .borrow()
                .iter()
                .filter_map(|v| match v {
                    Value::Str(s) => Some(s.as_ref().clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        match cap_name.as_str() {
            "read" => {
                if cap_args.is_empty() {
                    if !vm.permissions.allow_all
                        && vm.permissions.restrict_read_to_explicit_roots
                        && vm.permissions.allow_read.is_none()
                    {
                        return Err(
                            "Contract failed ('needs read'): read access is disabled".to_string()
                        );
                    }
                } else {
                    for p in &cap_args {
                        vm.resolve_read_path(p).map_err(|e| {
                            format!("Contract failed ('needs read(\"{}\")'): {}", p, e)
                        })?;
                    }
                }
            }
            "write" => {
                if cap_args.is_empty() {
                    if !vm.permissions.allow_all
                        && vm.permissions.allow_write.is_none()
                        && vm.permissions.restrict_write_to_explicit_roots
                    {
                        return Err(
                            "Contract failed ('needs write'): write access is disabled".to_string()
                        );
                    }
                } else {
                    for p in &cap_args {
                        vm.resolve_write_path(p).map_err(|e| {
                            format!("Contract failed ('needs write(\"{}\")'): {}", p, e)
                        })?;
                    }
                }
            }
            "net" => {
                if !vm.permissions.allow_all {
                    if vm.permissions.allow_net.is_none() {
                        return Err("Contract failed ('needs net'): network access is disabled (pass --allow-net or --unsafe)".to_string());
                    }
                    for h in &cap_args {
                        let url = if h.starts_with("https://") {
                            h.clone()
                        } else {
                            format!("https://{}", h)
                        };
                        vm.check_net(&url).map_err(|e| {
                            format!("Contract failed ('needs net(\"{}\")'): {}", h, e)
                        })?;
                    }
                }
            }
            "env" => {
                if !vm.permissions.allow_all {
                    if cap_args.is_empty() && vm.permissions.allow_env.is_none() {
                        return Err("Contract failed ('needs env'): env access is disabled (pass --allow-env or --unsafe)".to_string());
                    }
                    for k in &cap_args {
                        vm.check_env(k).map_err(|e| {
                            format!("Contract failed ('needs env(\"{}\")'): {}", k, e)
                        })?;
                    }
                }
            }
            "exec" => {
                if !vm.permissions.allow_all {
                    if vm.permissions.allow_exec.is_none() {
                        return Err("Contract failed ('needs exec'): process execution is disabled (pass --allow-exec or --unsafe)".to_string());
                    }
                    for c in &cap_args {
                        vm.check_exec(c).map_err(|e| {
                            format!("Contract failed ('needs exec(\"{}\")'): {}", c, e)
                        })?;
                    }
                }
            }
            "clipboard" => {
                vm.check_clipboard()
                    .map_err(|e| format!("Contract failed ('needs clipboard'): {}", e))?;
            }
            "input" => {
                vm.check_input()
                    .map_err(|e| format!("Contract failed ('needs input'): {}", e))?;
            }
            "args" | "sys_args" => {
                vm.check_sys_args()
                    .map_err(|e| format!("Contract failed ('needs args'): {}", e))?;
            }
            "audio" => {
                vm.check_audio()
                    .map_err(|e| format!("Contract failed ('needs audio'): {}", e))?;
            }
            other => {
                return Err(format!(
                    "Unknown capability '{}' in 'needs' contract",
                    other
                ));
            }
        }
    }
    Ok(Value::Unit)
}

fn native_close_resource(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.is_empty() {
        return Ok(Value::Unit);
    }
    match &args[0] {
        Value::Unit => Ok(Value::Unit),
        Value::StructInstance(inst) => {
            if let Some(close_fn) = inst.def.methods.get("close").cloned() {
                vm.call_value(close_fn, &[Value::StructInstance(inst.clone())])?;
            }
            Ok(Value::Unit)
        }
        Value::Dict(d) => {
            let close_val = d.borrow().get("close").cloned();
            if let Some(c @ (Value::Closure(_) | Value::NativeFn(_) | Value::BoundMethod(_))) =
                close_val
            {
                vm.call_value(c, &[])?;
            }
            Ok(Value::Unit)
        }
        Value::Sound(snd) => {
            snd.close();
            Ok(Value::Unit)
        }
        _ => Ok(Value::Unit),
    }
}

fn native_sleep_checked(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("sleep/after/every expects duration in milliseconds".to_string());
    }
    let ms = match &args[0] {
        Value::Int(v) if *v >= 0 => *v as u64,
        Value::Float(v) if v.is_finite() && *v >= 0.0 => v.round() as u64,
        other => {
            return Err(format!(
                "Expected non-negative duration (ms), got '{}'",
                other.type_name()
            ));
        }
    };
    vm.sleep_checked(ms)?;
    Ok(Value::Unit)
}

fn native_record_spec(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 3 {
        return Err("__record_spec expects 3 arguments (name, ok, err)".to_string());
    }
    let Value::Str(name) = &args[0] else {
        return Err("__record_spec name must be string".to_string());
    };
    let ok = matches!(args[1], Value::Bool(true));
    if ok {
        vm.spec_results.push((name.as_ref().clone(), Ok(())));
    } else {
        vm.spec_results
            .push((name.as_ref().clone(), Err(args[2].to_string())));
    }
    Ok(Value::Bool(ok))
}

fn native_run_spec(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err("__run_spec expects 2 arguments (name, fn)".to_string());
    }
    let Value::Str(name) = &args[0] else {
        return Err("__run_spec name must be string".to_string());
    };
    let name = name.as_ref().clone();
    let closure = args[1].clone();
    match vm.call_value(closure, &[]) {
        Ok(_) => {
            vm.spec_results.push((name, Ok(())));
            Ok(Value::Bool(true))
        }
        Err(e) => {
            if vm.is_fatal_active() {
                return Err(e);
            }
            vm.spec_results.push((name, Err(e)));
            Ok(Value::Bool(false))
        }
    }
}

fn native_unique(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("unique() expects 1 argument, got {}", args.len()));
    }
    vm.check_timeout()?;
    let items = collect_iterable(vm, &args[0], "unique")?;
    let mut out: Vec<Value> = Vec::new();
    for item in items {
        let mut seen = false;
        let cmp_work = out.len().max(1) as u64;
        vm.charge_work(cmp_work)?;
        for existing in &out {
            if existing.equals_vm(&item, vm)? {
                seen = true;
                break;
            }
        }
        if !seen {
            out.push(item);
        }
    }
    Ok(Value::list(out))
}

fn native_flatten(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("flatten() expects 1 argument, got {}", args.len()));
    }
    vm.check_timeout()?;
    let items = collect_iterable(vm, &args[0], "flatten")?;
    let mut out = Vec::new();
    for (i, item) in items.into_iter().enumerate() {
        if (i & 1023) == 0 {
            vm.check_timeout()?;
        }
        match &item {
            Value::List(inner) => {
                let add_len = inner.borrow().len();
                if out.len().saturating_add(add_len) > 10_000_000 {
                    return Err(
                        "flatten() list size exceeds maximum limit of 10,000,000".to_string()
                    );
                }
                vm.charge_alloc(add_len.saturating_mul(std::mem::size_of::<Value>()))?;
                out.extend(inner.borrow().iter().cloned());
            }
            _ => {
                if out.len() >= 10_000_000 {
                    return Err(
                        "flatten() list size exceeds maximum limit of 10,000,000".to_string()
                    );
                }
                vm.charge_alloc(std::mem::size_of::<Value>())?;
                out.push(item);
            }
        }
    }
    Ok(Value::list(out))
}

fn native_chunk(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("chunk() expects 2 arguments, got {}", args.len()));
    }
    let items = collect_iterable(vm, &args[0], "chunk")?;
    let size = match &args[1] {
        Value::Int(n) if *n > 0 => *n as usize,
        _ => return Err("chunk() size must be a positive integer".to_string()),
    };
    vm.charge_alloc(items.len().saturating_mul(std::mem::size_of::<Value>()))?;
    let out: Vec<Value> = items
        .chunks(size)
        .map(|c| Value::list(c.to_vec()))
        .collect();
    Ok(Value::list(out))
}

fn native_sum(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("sum() expects 1 argument, got {}", args.len()));
    }
    let items = collect_iterable(vm, &args[0], "sum")?;
    vm.charge_work((items.len() as u64) / 16 + 1)?;
    let mut int_acc: i64 = 0;
    let mut float_acc: f64 = 0.0;
    let mut is_float = false;
    for item in items {
        match item {
            Value::Int(v) => {
                if is_float {
                    float_acc += v as f64;
                } else {
                    int_acc = int_acc.wrapping_add(v);
                }
            }
            Value::Float(v) => {
                if !is_float {
                    is_float = true;
                    float_acc = int_acc as f64;
                }
                float_acc += v;
            }
            other => {
                return Err(format!(
                    "sum() expects numeric elements, got '{}'",
                    other.type_name()
                ));
            }
        }
    }
    Ok(if is_float {
        Value::Float(float_acc)
    } else {
        Value::Int(int_acc)
    })
}

fn native_is_main(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if !args.is_empty() {
        return Err(format!("is_main() expects 0 arguments, got {}", args.len()));
    }
    Ok(Value::Bool(
        vm.frames.last().is_none_or(|f| f.closure.proto.is_main),
    ))
}

fn set_item_alloc_bytes(v: &Value) -> usize {
    let extra = match v {
        Value::Str(s) => s.len(),
        Value::Bytes(b) => b.len(),
        _ => 0,
    };
    std::mem::size_of::<Value>().saturating_add(extra)
}

fn native_set(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() > 1 {
        return Err(format!(
            "set() expects 0 or 1 arguments, got {}",
            args.len()
        ));
    }
    let mut set = AskaneSet::default();
    if let Some(arg) = args.first() {
        let items = collect_iterable(vm, arg, "set")?;
        for item in items {
            let cost = set_item_alloc_bytes(&item);
            if set.insert(item)? {
                vm.charge_alloc(cost)?;
            }
        }
    }
    Ok(Value::Set(Rc::new(RefCell::new(set))))
}

fn native_dict(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() > 1 {
        return Err(format!(
            "dict() expects 0 or 1 arguments, got {}",
            args.len()
        ));
    }
    let Some(arg) = args.first() else {
        return Ok(Value::dict(new_dict_map()));
    };
    match arg {
        Value::StructInstance(inst) => {
            let vals = inst.fields.borrow();
            let mut map = new_dict_with_capacity(inst.def.field_names.len());
            for (k, v) in inst.def.field_names.iter().zip(vals.iter()) {
                map.insert(k.clone(), v.clone());
            }
            vm.charge_alloc(map.len().saturating_mul(64).max(32))?;
            Ok(Value::dict(map))
        }
        Value::Dict(d) => {
            let cloned = d.borrow().clone();
            vm.charge_alloc(cloned.len().saturating_mul(64).max(32))?;
            Ok(Value::dict(cloned))
        }
        other => Err(format!(
            "dict() expects a struct instance or dict, got '{}'",
            other.type_name()
        )),
    }
}

fn resolve_builtin_method(
    val: &Value,
    attr: &str,
) -> Option<(&'static str, fn(&mut VM, &[Value]) -> Result<Value, String>)> {
    match val {
        Value::Str(_) => match attr {
            "trim" => Some(("str.trim", modules::strings::str_trim)),
            "trim_start" => Some(("str.trim_start", modules::strings::str_trim_start)),
            "trim_end" => Some(("str.trim_end", modules::strings::str_trim_end)),
            "split" => Some(("str.split", modules::strings::str_split)),
            "replace" => Some(("str.replace", modules::strings::str_replace)),
            "contains" | "has" => Some(("str.contains", modules::strings::str_contains)),
            "starts_with" => Some(("str.starts_with", modules::strings::str_starts_with)),
            "ends_with" => Some(("str.ends_with", modules::strings::str_ends_with)),
            "upper" => Some(("str.upper", modules::strings::str_upper)),
            "lower" => Some(("str.lower", modules::strings::str_lower)),
            "find" => Some(("str.find", modules::strings::str_find)),
            "repeat" => Some(("str.repeat", modules::strings::str_repeat)),
            "lines" => Some(("str.lines", modules::strings::str_lines)),
            "pad_start" => Some(("str.pad_start", modules::strings::str_pad_start)),
            "pad_end" => Some(("str.pad_end", modules::strings::str_pad_end)),
            "slice" => Some(("str.slice", modules::strings::str_slice)),
            "len" => Some(("str.len", native_len)),
            "is_empty" => Some(("str.is_empty", native_is_empty)),
            "reverse" => Some(("str.reverse", native_reverse)),
            "byte_len" => Some(("str.byte_len", method_str_byte_len)),
            "to_int" => Some(("str.to_int", native_int)),
            "to_float" => Some(("str.to_float", native_float)),
            "try_int" => Some(("str.try_int", native_try_int)),
            "try_float" => Some(("str.try_float", native_try_float)),
            "to_bytes" | "encode_utf8" => Some(("str.encode_utf8", native_bytes)),
            "chars" => Some(("str.chars", method_str_chars)),
            _ => None,
        },
        Value::List(_) => match attr {
            "push" => Some(("list.push", native_push)),
            "pop" => Some(("list.pop", native_pop)),
            "len" => Some(("list.len", native_len)),
            "is_empty" => Some(("list.is_empty", native_is_empty)),
            "first" => Some(("list.first", native_first)),
            "last" => Some(("list.last", native_last)),
            "remove" => Some(("list.remove", native_remove)),
            "clear" => Some(("list.clear", method_list_clear)),
            "contains" | "has" => Some(("list.contains", method_list_contains)),
            "join" => Some(("list.join", modules::strings::str_join)),
            "sort" => Some(("list.sort", native_sort)),
            "reverse" => Some(("list.reverse", native_reverse)),
            "unique" => Some(("list.unique", native_unique)),
            "flatten" => Some(("list.flatten", native_flatten)),
            "map" => Some(("list.map", native_map)),
            "filter" => Some(("list.filter", native_filter)),
            "reduce" => Some(("list.reduce", native_reduce)),
            "any" => Some(("list.any", native_any)),
            "all" => Some(("list.all", native_all)),
            "find" => Some(("list.find", native_find)),
            "find_index" => Some(("list.find_index", native_find_index)),
            "count" => Some(("list.count", native_count)),
            "enumerate" => Some(("list.enumerate", native_enumerate)),
            "flat_map" => Some(("list.flat_map", native_flat_map)),
            "partition" => Some(("list.partition", native_partition)),
            "take_while" => Some(("list.take_while", native_take_while)),
            "drop_while" => Some(("list.drop_while", native_drop_while)),
            "sum" => Some(("list.sum", native_sum)),
            "chunk" => Some(("list.chunk", native_chunk)),
            "take" => Some(("list.take", native_take)),
            "skip" => Some(("list.skip", native_skip)),
            _ => None,
        },
        Value::Set(_) => match attr {
            "add" => Some(("set.add", method_set_add)),
            "remove" => Some(("set.remove", method_set_remove)),
            "has" | "contains" => Some(("set.has", method_set_has)),
            "len" => Some(("set.len", native_len)),
            "is_empty" => Some(("set.is_empty", native_is_empty)),
            "clear" => Some(("set.clear", method_set_clear)),
            "to_list" => Some(("set.to_list", method_set_to_list)),
            "union" => Some(("set.union", method_set_union)),
            "intersect" => Some(("set.intersect", method_set_intersect)),
            "diff" => Some(("set.diff", method_set_diff)),
            _ => None,
        },
        Value::Bytes(_) => match attr {
            "len" => Some(("bytes.len", native_len)),
            "is_empty" => Some(("bytes.is_empty", native_is_empty)),
            "to_list" => Some(("bytes.to_list", method_bytes_to_list)),
            "to_utf8" | "decode_utf8" => Some(("bytes.decode_utf8", method_bytes_to_utf8)),
            "decode_utf8_lossy" => Some(("bytes.decode_utf8_lossy", method_bytes_decode_utf8_lossy)),
            "to_hex" => Some(("bytes.to_hex", method_bytes_to_hex)),
            _ => None,
        },
        Value::Dict(_) => match attr {
            "keys" => Some(("dict.keys", native_keys)),
            "values" => Some(("dict.values", native_values)),
            "entries" => Some(("dict.entries", native_entries)),
            "has" => Some(("dict.has", native_has)),
            "get" => Some(("dict.get", native_get)),
            "remove" => Some(("dict.remove", native_remove)),
            "len" => Some(("dict.len", native_len)),
            "is_empty" => Some(("dict.is_empty", native_is_empty)),
            "clear" => Some(("dict.clear", method_dict_clear)),
            "merge" => Some(("dict.merge", method_dict_merge)),
            _ => None,
        },
        Value::Range(_) => match attr {
            "len" => Some(("range.len", native_len)),
            "is_empty" => Some(("range.is_empty", native_is_empty)),
            "to_list" => Some(("range.to_list", method_range_to_list)),
            "contains" | "has" => Some(("range.contains", method_range_contains)),
            _ => None,
        },
        Value::Buffer(_) => match attr {
            "len" => Some(("buffer.len", native_len)),
            "is_empty" => Some(("buffer.is_empty", native_is_empty)),
            "byte_len" => Some(("buffer.byte_len", method_buffer_byte_len)),
            "elem_type" => Some(("buffer.elem_type", method_buffer_elem_type)),
            _ => None,
        },
        Value::Image(_) => match attr {
            "width" => Some(("image.width", method_image_width)),
            "height" => Some(("image.height", method_image_height)),
            "format" => Some(("image.format", method_image_format)),
            "has_alpha" => Some(("image.has_alpha", method_image_has_alpha)),
            "is_animated" => Some(("image.is_animated", method_image_is_animated)),
            "frames" => Some(("image.frames", method_image_frames)),
            "digest" => Some(("image.digest", method_image_digest)),
            _ => None,
        },
        Value::Sound(_) => match attr {
            "duration_ms" => Some(("sound.duration_ms", crate::modules::audio::snd_duration_ms)),
            "sample_rate" => Some(("sound.sample_rate", crate::modules::audio::snd_sample_rate)),
            "channels" => Some(("sound.channels", crate::modules::audio::snd_channels)),
            "frames" => Some(("sound.frames", crate::modules::audio::snd_frames)),
            "digest" => Some(("sound.digest", crate::modules::audio::snd_digest)),
            "close" => Some(("sound.close", crate::modules::audio::snd_close)),
            _ => None,
        },
        _ => None,
    }
}

fn method_str_chars(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("str.chars() expects 0 arguments".to_string());
    }
    let Value::Str(s) = &args[0] else {
        return Err("str.chars() expects a string".to_string());
    };
    let count = s.chars().count();
    vm.charge_alloc(count.saturating_mul(std::mem::size_of::<Value>().saturating_add(24)))?;
    vm.charge_work((count / 16).max(1) as u64)?;
    let list: Vec<Value> = s.chars().map(|c| Value::from_str(c.to_string())).collect();
    Ok(Value::list(list))
}

fn method_list_clear(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("list.clear() expects 0 arguments".to_string());
    }
    let Value::List(l) = &args[0] else {
        return Err("list.clear() expects a list".to_string());
    };
    l.borrow_mut().clear();
    Ok(Value::Unit)
}

fn method_list_contains(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err("list.contains() expects 1 argument".to_string());
    }
    let Value::List(l) = &args[0] else {
        return Err("list.contains() expects a list".to_string());
    };
    let items = l.borrow().clone();
    for x in items.iter() {
        if x.equals_vm(&args[1], vm)? {
            return Ok(Value::Bool(true));
        }
    }
    Ok(Value::Bool(false))
}

fn method_bytes_to_list(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("bytes.to_list() expects 0 arguments".to_string());
    }
    let Value::Bytes(b) = &args[0] else {
        return Err("bytes.to_list() expects bytes".to_string());
    };
    if b.len() > 10_000_000 {
        return Err("bytes.to_list() size exceeds 10,000,000 limit".to_string());
    }
    vm.charge_alloc(b.len().saturating_mul(std::mem::size_of::<Value>()))?;
    vm.charge_work((b.len() / 64).max(1) as u64)?;
    let out: Vec<Value> = b.iter().map(|&x| Value::Int(x as i64)).collect();
    Ok(Value::list(out))
}

fn method_bytes_to_utf8(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("bytes.to_utf8() expects 0 arguments".to_string());
    }
    let Value::Bytes(b) = &args[0] else {
        return Err("bytes.to_utf8() expects bytes".to_string());
    };
    vm.charge_work((b.len() / 64).max(1) as u64)?;
    let s = std::str::from_utf8(b).map_err(|e| format!("bytes.to_utf8() invalid UTF-8: {}", e))?;
    vm.charge_alloc(s.len())?;
    Ok(Value::from_str(s))
}

fn method_set_add(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err("set.add() expects 1 argument".to_string());
    }
    let Value::Set(s) = &args[0] else {
        return Err("set.add() expects a set".to_string());
    };
    let cost = set_item_alloc_bytes(&args[1]);
    if s.borrow_mut().insert(args[1].clone())? {
        vm.charge_alloc(cost)?;
    }
    Ok(args[0].clone())
}

fn method_set_remove(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err("set.remove() expects 1 argument".to_string());
    }
    let Value::Set(s) = &args[0] else {
        return Err("set.remove() expects a set".to_string());
    };
    Ok(Value::Bool(s.borrow_mut().remove(&args[1])?))
}

fn method_set_has(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err("set.has() expects 1 argument".to_string());
    }
    let Value::Set(s) = &args[0] else {
        return Err("set.has() expects a set".to_string());
    };
    Ok(Value::Bool(s.borrow().contains(&args[1])))
}

fn method_set_clear(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("set.clear() expects 0 arguments".to_string());
    }
    let Value::Set(s) = &args[0] else {
        return Err("set.clear() expects a set".to_string());
    };
    let mut borrowed = s.borrow_mut();
    borrowed.items.clear();
    borrowed.index.clear();
    Ok(Value::Unit)
}

fn method_set_to_list(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("set.to_list() expects 0 arguments".to_string());
    }
    let Value::Set(s) = &args[0] else {
        return Err("set.to_list() expects a set".to_string());
    };
    let items = s.borrow().items.clone();
    vm.charge_alloc(items.len().saturating_mul(std::mem::size_of::<Value>()))?;
    Ok(Value::list(items))
}

fn expect_other_set<'a>(v: &'a Value, method: &str) -> Result<&'a Rc<RefCell<AskaneSet>>, String> {
    match v {
        Value::Set(s) => Ok(s),
        other => Err(format!(
            "set.{}() expects a set argument, got '{}'",
            method,
            other.type_name()
        )),
    }
}

fn method_set_union(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err("set.union() expects 1 argument".to_string());
    }
    let a = expect_other_set(&args[0], "union")?;
    let b = expect_other_set(&args[1], "union")?;
    let mut out = a.borrow().clone();
    for item in &b.borrow().items {
        let _ = out.insert(item.clone())?;
    }
    vm.charge_alloc(out.items.len().saturating_mul(std::mem::size_of::<Value>()))?;
    Ok(Value::Set(Rc::new(RefCell::new(out))))
}

fn method_set_intersect(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err("set.intersect() expects 1 argument".to_string());
    }
    let a = expect_other_set(&args[0], "intersect")?;
    let b = expect_other_set(&args[1], "intersect")?;
    let mut out = AskaneSet::default();
    let b_ref = b.borrow();
    for item in &a.borrow().items {
        if b_ref.contains(item) {
            let _ = out.insert(item.clone())?;
        }
    }
    vm.charge_alloc(out.items.len().saturating_mul(std::mem::size_of::<Value>()))?;
    Ok(Value::Set(Rc::new(RefCell::new(out))))
}

fn method_set_diff(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err("set.diff() expects 1 argument".to_string());
    }
    let a = expect_other_set(&args[0], "diff")?;
    let b = expect_other_set(&args[1], "diff")?;
    let mut out = AskaneSet::default();
    let b_ref = b.borrow();
    for item in &a.borrow().items {
        if !b_ref.contains(item) {
            let _ = out.insert(item.clone())?;
        }
    }
    vm.charge_alloc(out.items.len().saturating_mul(std::mem::size_of::<Value>()))?;
    Ok(Value::Set(Rc::new(RefCell::new(out))))
}

fn method_struct_to_dict(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("struct.to_dict() expects 0 arguments".to_string());
    }
    native_dict(vm, args)
}

fn method_str_byte_len(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("str.byte_len() expects 0 arguments".to_string());
    }
    let Value::Str(s) = &args[0] else {
        return Err("str.byte_len() expects a string".to_string());
    };
    Ok(Value::Int(s.len() as i64))
}

fn method_bytes_decode_utf8_lossy(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("bytes.decode_utf8_lossy() expects 0 arguments".to_string());
    }
    let Value::Bytes(b) = &args[0] else {
        return Err("bytes.decode_utf8_lossy() expects bytes".to_string());
    };
    vm.charge_work((b.len() / 64).max(1) as u64)?;
    let s = String::from_utf8_lossy(b).into_owned();
    vm.charge_alloc(s.len())?;
    Ok(Value::from_str(s))
}

fn method_bytes_to_hex(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("bytes.to_hex() expects 0 arguments".to_string());
    }
    let Value::Bytes(b) = &args[0] else {
        return Err("bytes.to_hex() expects bytes".to_string());
    };
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let out_len = b.len().saturating_mul(2);
    vm.charge_alloc(out_len)?;
    vm.charge_work((b.len() / 64).max(1) as u64)?;
    let mut out = String::with_capacity(out_len);
    for &byte in b.iter() {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(Value::from_str(out))
}

fn method_dict_clear(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("dict.clear() expects 0 arguments".to_string());
    }
    let Value::Dict(d) = &args[0] else {
        return Err("dict.clear() expects a dict".to_string());
    };
    d.borrow_mut().clear();
    Ok(Value::Unit)
}

fn method_dict_merge(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err("dict.merge() expects 1 dict argument".to_string());
    }
    let Value::Dict(a) = &args[0] else {
        return Err("dict.merge() expects a dict receiver".to_string());
    };
    let Value::Dict(b) = &args[1] else {
        return Err(format!(
            "dict.merge() expects a dict argument, got '{}'",
            args[1].type_name()
        ));
    };
    let est = a.borrow().len().saturating_add(b.borrow().len());
    vm.charge_alloc(est.saturating_mul(64).max(32))?;
    let mut out = a.borrow().clone();
    for (k, v) in b.borrow().iter() {
        out.insert(k.clone(), v.clone());
    }
    Ok(Value::dict(out))
}

fn method_range_to_list(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("range.to_list() expects 0 arguments".to_string());
    }
    let items = collect_iterable(vm, &args[0], "range.to_list")?;
    Ok(Value::list(items))
}

fn method_range_contains(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 2 {
        return Err("range.contains() expects 1 integer argument".to_string());
    }
    let Value::Range(r) = &args[0] else {
        return Err("range.contains() expects a range".to_string());
    };
    match &args[1] {
        Value::Int(n) => Ok(Value::Bool(*n >= r.start && *n < r.end)),
        _ => Ok(Value::Bool(false)),
    }
}

fn method_buffer_byte_len(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("buffer.byte_len() expects 0 arguments".to_string());
    }
    let Value::Buffer(b) = &args[0] else {
        return Err("buffer.byte_len() expects a buffer".to_string());
    };
    Ok(Value::Int(b.borrow().byte_len() as i64))
}

fn method_buffer_elem_type(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("buffer.elem_type() expects 0 arguments".to_string());
    }
    let Value::Buffer(b) = &args[0] else {
        return Err("buffer.elem_type() expects a buffer".to_string());
    };
    Ok(Value::from_str(b.borrow().elem.name()))
}

fn method_image_width(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("image.width() expects 0 arguments".to_string());
    }
    let Value::Image(img) = &args[0] else {
        return Err("image.width() expects an image".to_string());
    };
    Ok(Value::Int(img.width as i64))
}

fn method_image_height(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("image.height() expects 0 arguments".to_string());
    }
    let Value::Image(img) = &args[0] else {
        return Err("image.height() expects an image".to_string());
    };
    Ok(Value::Int(img.height as i64))
}

fn method_image_format(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("image.format() expects 0 arguments".to_string());
    }
    let Value::Image(img) = &args[0] else {
        return Err("image.format() expects an image".to_string());
    };
    Ok(Value::from_str(img.format.name()))
}

fn method_image_has_alpha(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("image.has_alpha() expects 0 arguments".to_string());
    }
    let Value::Image(img) = &args[0] else {
        return Err("image.has_alpha() expects an image".to_string());
    };
    Ok(Value::Bool(img.has_alpha))
}

fn method_image_is_animated(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("image.is_animated() expects 0 arguments".to_string());
    }
    let Value::Image(img) = &args[0] else {
        return Err("image.is_animated() expects an image".to_string());
    };
    let frames = img.frames.as_ref().map(|f| f.len()).unwrap_or(1);
    Ok(Value::Bool(frames > 1))
}

fn method_image_frames(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("image.frames() expects 0 arguments".to_string());
    }
    let Value::Image(img) = &args[0] else {
        return Err("image.frames() expects an image".to_string());
    };
    let frames = img.frames.as_ref().map(|f| f.len()).unwrap_or(1);
    Ok(Value::Int(frames as i64))
}

fn method_image_digest(_vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("image.digest() expects 0 arguments".to_string());
    }
    let Value::Image(img) = &args[0] else {
        return Err("image.digest() expects an image".to_string());
    };
    Ok(Value::from_str(img.digest.to_hex()))
}
