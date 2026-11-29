use crate::modules::build_module;
use crate::value::Value;
use crate::vm::VM;

pub fn module() -> Value {
    if std::env::var_os("ASKANE_ENABLE_UNSAFE_MEM").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return build_module(
            "mem",
            &[
                ("current_pid", mem_disabled),
                ("find_pid", mem_disabled),
                ("open", mem_disabled),
                ("close", mem_disabled),
                ("module_base", mem_disabled),
                ("read_i32", mem_disabled),
                ("read_i64", mem_disabled),
                ("read_f32", mem_disabled),
                ("read_f64", mem_disabled),
                ("read_bytes", mem_disabled),
                ("write_i32", mem_disabled),
                ("write_i64", mem_disabled),
                ("write_f32", mem_disabled),
                ("write_f64", mem_disabled),
            ],
            &[],
        );
    }
    build_module(
        "mem",
        &[
            ("current_pid", mem_current_pid),
            ("find_pid", mem_find_pid),
            ("open", mem_open),
            ("close", mem_close),
            ("module_base", mem_module_base),
            ("read_i32", mem_read_i32),
            ("read_i64", mem_read_i64),
            ("read_f32", mem_read_f32),
            ("read_f64", mem_read_f64),
            ("read_bytes", mem_read_bytes),
            ("write_i32", mem_write_i32),
            ("write_i64", mem_write_i64),
            ("write_f32", mem_write_f32),
            ("write_f64", mem_write_f64),
        ],
        &[],
    )
}

fn mem_disabled(_vm: &mut VM, _args: &[Value]) -> Result<Value, String> {
    Err("mem module is disabled by default; set ASKANE_ENABLE_UNSAFE_MEM=1 only for trusted scripts".to_string())
}

#[cfg(windows)]
mod win32 {
    use std::ffi::c_void;

    pub type Handle = *mut c_void;
    pub const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
    pub const PROCESS_ACCESS: u32 = 0x0008 | 0x0010 | 0x0020 | 0x0400; // VM_OPERATION | VM_READ | VM_WRITE | QUERY_INFORMATION
    pub const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    pub const TH32CS_SNAPMODULE: u32 = 0x0000_0008;
    pub const TH32CS_SNAPMODULE32: u32 = 0x0000_0010;

    #[repr(C)]
    pub struct ProcessEntry32W {
        pub dw_size: u32,
        pub cnt_usage: u32,
        pub th32_process_id: u32,
        pub th32_default_heap_id: usize,
        pub th32_module_id: u32,
        pub cnt_threads: u32,
        pub th32_parent_process_id: u32,
        pub pc_pri_class_base: i32,
        pub dw_flags: u32,
        pub sz_exe_file: [u16; 260],
    }

    #[repr(C)]
    pub struct ModuleEntry32W {
        pub dw_size: u32,
        pub th32_module_id: u32,
        pub th32_process_id: u32,
        pub glbl_cnt_usage: u32,
        pub proc_cnt_usage: u32,
        pub mod_base_addr: *mut u8,
        pub mod_base_size: u32,
        pub h_module: Handle,
        pub sz_module: [u16; 256],
        pub sz_exe_path: [u16; 260],
    }

    unsafe extern "system" {
        pub fn GetCurrentProcessId() -> u32;
        pub fn OpenProcess(dwDesiredAccess: u32, bInheritHandle: i32, dwProcessId: u32) -> Handle;
        pub fn CloseHandle(hObject: Handle) -> i32;
        pub fn CreateToolhelp32Snapshot(dwFlags: u32, th32ProcessID: u32) -> Handle;
        pub fn Process32FirstW(hSnapshot: Handle, lppe: *mut ProcessEntry32W) -> i32;
        pub fn Process32NextW(hSnapshot: Handle, lppe: *mut ProcessEntry32W) -> i32;
        pub fn Module32FirstW(hSnapshot: Handle, lpme: *mut ModuleEntry32W) -> i32;
        pub fn Module32NextW(hSnapshot: Handle, lpme: *mut ModuleEntry32W) -> i32;
        pub fn ReadProcessMemory(
            hProcess: Handle,
            lpBaseAddress: *const c_void,
            lpBuffer: *mut c_void,
            nSize: usize,
            lpNumberOfBytesRead: *mut usize,
        ) -> i32;
        pub fn WriteProcessMemory(
            hProcess: Handle,
            lpBaseAddress: *mut c_void,
            lpBuffer: *const c_void,
            nSize: usize,
            lpNumberOfBytesWritten: *mut usize,
        ) -> i32;
    }

    pub fn utf16_to_string(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }
}

#[cfg(windows)]
mod mem_handles {
    use super::win32;
    use std::cell::RefCell;
    use std::collections::HashMap;

    pub struct OwnedProcessHandle(win32::Handle);

    impl OwnedProcessHandle {
        pub fn raw(&self) -> win32::Handle {
            self.0
        }
    }

    impl Drop for OwnedProcessHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != win32::INVALID_HANDLE_VALUE {
                unsafe {
                    win32::CloseHandle(self.0);
                }
                self.0 = std::ptr::null_mut();
            }
        }
    }

    struct MemRegistry {
        next_id: u64,
        handles: HashMap<u64, OwnedProcessHandle>,
    }

    thread_local! {
        static REGISTRY: RefCell<MemRegistry> = RefCell::new(MemRegistry {
            next_id: 1,
            handles: HashMap::new(),
        });
    }

    pub fn insert(raw: win32::Handle) -> Result<i64, String> {
        REGISTRY.with(|reg| {
            let mut reg = reg.borrow_mut();
            if reg.handles.len() >= 128 {
                unsafe {
                    win32::CloseHandle(raw);
                }
                return Err("mem.open(): too many open process handles (limit 128)".to_string());
            }
            let mut id = crate::modules::fs::next_secure_handle_id(&mut reg.next_id);
            while reg.handles.contains_key(&id) {
                id = crate::modules::fs::next_secure_handle_id(&mut reg.next_id);
            }
            reg.handles.insert(id, OwnedProcessHandle(raw));
            Ok(id as i64)
        })
    }

    pub fn with_handle<R>(
        id: i64,
        f: impl FnOnce(win32::Handle) -> Result<R, String>,
    ) -> Result<R, String> {
        if id <= 0 {
            return Err("Invalid process handle".to_string());
        }
        REGISTRY.with(|reg| {
            let reg = reg.borrow();
            let Some(owned) = reg.handles.get(&(id as u64)) else {
                return Err("Invalid or closed process handle".to_string());
            };
            f(owned.raw())
        })
    }

    pub fn close(id: i64) -> Result<(), String> {
        if id <= 0 {
            return Err("mem.close() received invalid handle".to_string());
        }
        REGISTRY.with(|reg| {
            if reg.borrow_mut().handles.remove(&(id as u64)).is_some() {
                Ok(())
            } else {
                Err("mem.close(): handle is invalid or already closed".to_string())
            }
        })
    }

    pub fn reset() {
        REGISTRY.with(|reg| {
            reg.borrow_mut().handles.clear();
        });
    }
}

pub fn reset_state() {
    #[cfg(windows)]
    mem_handles::reset();
}

#[cfg(windows)]
fn require_unsandboxed_mem(vm: &VM, fn_name: &str) -> Result<(), String> {
    if vm.is_sandboxed() {
        return Err(format!(
            "mem.{}() is disabled in sandbox mode (requires --unsafe and ASKANE_ENABLE_UNSAFE_MEM=1)",
            fn_name
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn mem_current_pid(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    require_unsandboxed_mem(vm, "current_pid")?;
    if !args.is_empty() {
        return Err("mem.current_pid() expects 0 arguments".to_string());
    }
    let pid = unsafe { win32::GetCurrentProcessId() };
    Ok(Value::Int(pid as i64))
}

#[cfg(windows)]
fn mem_find_pid(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    require_unsandboxed_mem(vm, "find_pid")?;
    if args.len() != 1 {
        return Err("mem.find_pid() expects 1 argument (process_name)".to_string());
    }
    let target = match &args[0] {
        Value::Str(s) => s.to_lowercase(),
        other => {
            return Err(format!(
                "mem.find_pid() expects a string, got '{}'",
                other.type_name()
            ));
        }
    };

    unsafe {
        let snap = win32::CreateToolhelp32Snapshot(win32::TH32CS_SNAPPROCESS, 0);
        if snap == win32::INVALID_HANDLE_VALUE || snap.is_null() {
            return Err("Failed to create process snapshot".to_string());
        }

        let mut entry: win32::ProcessEntry32W = std::mem::zeroed();
        entry.dw_size = std::mem::size_of::<win32::ProcessEntry32W>() as u32;

        let mut found = None;
        if win32::Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let exe = win32::utf16_to_string(&entry.sz_exe_file).to_lowercase();
                if exe == target {
                    found = Some(entry.th32_process_id as i64);
                    break;
                }
                if win32::Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        win32::CloseHandle(snap);
        Ok(found.map(Value::Int).unwrap_or(Value::Unit))
    }
}

#[cfg(windows)]
fn mem_open(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    require_unsandboxed_mem(vm, "open")?;
    if args.len() != 1 {
        return Err("mem.open() expects 1 argument (pid)".to_string());
    }
    let pid = match &args[0] {
        Value::Int(p) => u32::try_from(*p)
            .map_err(|_| "mem.open() expects a valid 32-bit non-negative PID".to_string())?,
        _ => return Err("mem.open() expects a non-negative integer PID".to_string()),
    };
    let self_pid = unsafe { win32::GetCurrentProcessId() };
    if pid == 0 || pid == self_pid {
        return Err("mem.open() cannot open PID 0 or the current Askane process".to_string());
    }

    let handle = unsafe { win32::OpenProcess(win32::PROCESS_ACCESS, 0, pid) };
    if handle.is_null() {
        return Err(format!("Failed to open process {}", pid));
    }
    Ok(Value::Int(mem_handles::insert(handle)?))
}

#[cfg(windows)]
fn mem_close(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    require_unsandboxed_mem(vm, "close")?;
    if args.len() != 1 {
        return Err("mem.close() expects 1 argument (handle)".to_string());
    }
    let h = match &args[0] {
        Value::Int(h) => *h,
        _ => return Err("mem.close() expects an integer handle".to_string()),
    };
    mem_handles::close(h)?;
    Ok(Value::Unit)
}

#[cfg(windows)]
fn mem_module_base(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    require_unsandboxed_mem(vm, "module_base")?;
    if args.len() != 2 {
        return Err("mem.module_base() expects 2 arguments (pid, module_name)".to_string());
    }
    let pid = match &args[0] {
        Value::Int(p) => u32::try_from(*p)
            .map_err(|_| "mem.module_base() expects a valid 32-bit non-negative PID".to_string())?,
        _ => return Err("mem.module_base() expects a non-negative integer PID".to_string()),
    };
    let target = match &args[1] {
        Value::Str(s) => s.to_lowercase(),
        other => {
            return Err(format!(
                "mem.module_base() expects a string module name, got '{}'",
                other.type_name()
            ));
        }
    };

    unsafe {
        let snap = win32::CreateToolhelp32Snapshot(
            win32::TH32CS_SNAPMODULE | win32::TH32CS_SNAPMODULE32,
            pid,
        );
        if snap == win32::INVALID_HANDLE_VALUE || snap.is_null() {
            return Err(format!("Failed to snapshot modules for PID {}", pid));
        }

        let mut entry: win32::ModuleEntry32W = std::mem::zeroed();
        entry.dw_size = std::mem::size_of::<win32::ModuleEntry32W>() as u32;

        let mut found = None;
        if win32::Module32FirstW(snap, &mut entry) != 0 {
            loop {
                let name = win32::utf16_to_string(&entry.sz_module).to_lowercase();
                if name == target {
                    found = Some(entry.mod_base_addr as usize as i64);
                    break;
                }
                if win32::Module32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        win32::CloseHandle(snap);
        Ok(found.map(Value::Int).unwrap_or(Value::Unit))
    }
}

#[cfg(windows)]
fn read_raw<T: Copy>(handle_id: i64, addr: i64) -> Result<T, String> {
    if addr == 0 {
        return Err("Cannot read from null address (0x0)".to_string());
    }
    mem_handles::with_handle(handle_id, |raw_handle| {
        let mut buf = std::mem::MaybeUninit::<T>::uninit();
        let mut read = 0usize;
        let ok = unsafe {
            win32::ReadProcessMemory(
                raw_handle,
                addr as usize as *const std::ffi::c_void,
                buf.as_mut_ptr() as *mut std::ffi::c_void,
                std::mem::size_of::<T>(),
                &mut read,
            )
        };
        if ok == 0 || read != std::mem::size_of::<T>() {
            return Err(format!("ReadProcessMemory failed at 0x{:X}", addr));
        }
        Ok(unsafe { buf.assume_init() })
    })
}

#[cfg(windows)]
fn write_raw<T: Copy>(handle_id: i64, addr: i64, val: T) -> Result<(), String> {
    if addr == 0 {
        return Err("Cannot write to null address (0x0)".to_string());
    }
    mem_handles::with_handle(handle_id, |raw_handle| {
        let mut written = 0usize;
        let ok = unsafe {
            win32::WriteProcessMemory(
                raw_handle,
                addr as usize as *mut std::ffi::c_void,
                (&val as *const T) as *const std::ffi::c_void,
                std::mem::size_of::<T>(),
                &mut written,
            )
        };
        if ok == 0 || written != std::mem::size_of::<T>() {
            return Err(format!("WriteProcessMemory failed at 0x{:X}", addr));
        }
        Ok(())
    })
}

#[cfg(windows)]
fn parse_handle_addr(args: &[Value], fn_name: &str) -> Result<(i64, i64), String> {
    if args.len() != 2 {
        return Err(format!(
            "mem.{}() expects 2 arguments (handle, addr)",
            fn_name
        ));
    }
    match (&args[0], &args[1]) {
        (Value::Int(h), Value::Int(a)) => Ok((*h, *a)),
        _ => Err(format!("mem.{}() expects integer (handle, addr)", fn_name)),
    }
}

#[cfg(windows)]
fn mem_read_i32(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    require_unsandboxed_mem(vm, "read_i32")?;
    let (h, a) = parse_handle_addr(args, "read_i32")?;
    Ok(Value::Int(read_raw::<i32>(h, a)? as i64))
}

#[cfg(windows)]
fn mem_read_i64(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    require_unsandboxed_mem(vm, "read_i64")?;
    let (h, a) = parse_handle_addr(args, "read_i64")?;
    Ok(Value::Int(read_raw::<i64>(h, a)?))
}

#[cfg(windows)]
fn mem_read_f32(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    require_unsandboxed_mem(vm, "read_f32")?;
    let (h, a) = parse_handle_addr(args, "read_f32")?;
    Ok(Value::Float(read_raw::<f32>(h, a)? as f64))
}

#[cfg(windows)]
fn mem_read_f64(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    require_unsandboxed_mem(vm, "read_f64")?;
    let (h, a) = parse_handle_addr(args, "read_f64")?;
    Ok(Value::Float(read_raw::<f64>(h, a)?))
}

#[cfg(windows)]
fn mem_read_bytes(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    require_unsandboxed_mem(vm, "read_bytes")?;
    if args.len() != 3 {
        return Err("mem.read_bytes() expects 3 arguments (handle, addr, size)".to_string());
    }
    let (h, a, size) = match (&args[0], &args[1], &args[2]) {
        (Value::Int(h), Value::Int(a), Value::Int(s)) if *s >= 0 && *s <= 64 * 1024 * 1024 => {
            (*h, *a, *s as usize)
        }
        _ => {
            return Err(
                "mem.read_bytes() expects (int handle, int addr, 0 <= int size <= 64MB)"
                    .to_string(),
            );
        }
    };
    if a == 0 {
        return Err("Cannot read from null address (0x0)".to_string());
    }
    vm.charge_alloc(
        size.saturating_mul(std::mem::size_of::<Value>().saturating_add(1)),
    )?;
    let buf = mem_handles::with_handle(h, |raw_handle| {
        let mut buf = vec![0u8; size];
        let mut read = 0usize;
        let ok = unsafe {
            win32::ReadProcessMemory(
                raw_handle,
                a as usize as *const std::ffi::c_void,
                buf.as_mut_ptr() as *mut std::ffi::c_void,
                size,
                &mut read,
            )
        };
        if ok == 0 {
            return Err(format!("ReadProcessMemory failed at 0x{:X}", a));
        }
        buf.truncate(read);
        Ok(buf)
    })?;
    let list = buf.into_iter().map(|b| Value::Int(b as i64)).collect();
    Ok(Value::List(std::rc::Rc::new(std::cell::RefCell::new(list))))
}

#[cfg(windows)]
fn mem_write_i32(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    require_unsandboxed_mem(vm, "write_i32")?;
    if args.len() != 3 {
        return Err("mem.write_i32() expects 3 arguments (handle, addr, val)".to_string());
    }
    match (&args[0], &args[1], &args[2]) {
        (Value::Int(h), Value::Int(a), Value::Int(v)) => {
            write_raw::<i32>(*h, *a, *v as i32)?;
            Ok(Value::Unit)
        }
        _ => Err("mem.write_i32() expects (int handle, int addr, int val)".to_string()),
    }
}

#[cfg(windows)]
fn mem_write_i64(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    require_unsandboxed_mem(vm, "write_i64")?;
    if args.len() != 3 {
        return Err("mem.write_i64() expects 3 arguments (handle, addr, val)".to_string());
    }
    match (&args[0], &args[1], &args[2]) {
        (Value::Int(h), Value::Int(a), Value::Int(v)) => {
            write_raw::<i64>(*h, *a, *v)?;
            Ok(Value::Unit)
        }
        _ => Err("mem.write_i64() expects (int handle, int addr, int val)".to_string()),
    }
}

#[cfg(windows)]
fn mem_write_f32(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    require_unsandboxed_mem(vm, "write_f32")?;
    if args.len() != 3 {
        return Err("mem.write_f32() expects 3 arguments (handle, addr, val)".to_string());
    }
    let val = match &args[2] {
        Value::Float(f) => *f as f32,
        Value::Int(i) => *i as f32,
        _ => return Err("mem.write_f32() expects numeric val".to_string()),
    };
    match (&args[0], &args[1]) {
        (Value::Int(h), Value::Int(a)) => {
            write_raw::<f32>(*h, *a, val)?;
            Ok(Value::Unit)
        }
        _ => Err("mem.write_f32() expects (int handle, int addr, number val)".to_string()),
    }
}

#[cfg(windows)]
fn mem_write_f64(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    require_unsandboxed_mem(vm, "write_f64")?;
    if args.len() != 3 {
        return Err("mem.write_f64() expects 3 arguments (handle, addr, val)".to_string());
    }
    let val = match &args[2] {
        Value::Float(f) => *f,
        Value::Int(i) => *i as f64,
        _ => return Err("mem.write_f64() expects numeric val".to_string()),
    };
    match (&args[0], &args[1]) {
        (Value::Int(h), Value::Int(a)) => {
            write_raw::<f64>(*h, *a, val)?;
            Ok(Value::Unit)
        }
        _ => Err("mem.write_f64() expects (int handle, int addr, number val)".to_string()),
    }
}

#[cfg(not(windows))]
fn unsupported(_vm: &mut VM, _args: &[Value]) -> Result<Value, String> {
    Err("E_BACKEND_UNAVAILABLE: mem module is only supported on Windows".to_string())
}

#[cfg(not(windows))]
use unsupported as mem_current_pid;
#[cfg(not(windows))]
use unsupported as mem_find_pid;
#[cfg(not(windows))]
use unsupported as mem_open;
#[cfg(not(windows))]
use unsupported as mem_close;
#[cfg(not(windows))]
use unsupported as mem_module_base;
#[cfg(not(windows))]
use unsupported as mem_read_i32;
#[cfg(not(windows))]
use unsupported as mem_read_i64;
#[cfg(not(windows))]
use unsupported as mem_read_f32;
#[cfg(not(windows))]
use unsupported as mem_read_f64;
#[cfg(not(windows))]
use unsupported as mem_read_bytes;
#[cfg(not(windows))]
use unsupported as mem_write_i32;
#[cfg(not(windows))]
use unsupported as mem_write_i64;
#[cfg(not(windows))]
use unsupported as mem_write_f32;
#[cfg(not(windows))]
use unsupported as mem_write_f64;
