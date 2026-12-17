use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use crate::modules::build_module;
use crate::value::{Value, new_dict_with_capacity};
use crate::vm::VM;

#[cfg(windows)]
mod proc_job {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;
    use std::ptr::null;

    type Handle = *mut c_void;

    const JOB_OBJECT_BASIC_UI_RESTRICTIONS_CLASS: i32 = 4;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
    const JOB_OBJECT_LIMIT_ACTIVE_PROCESS: u32 = 0x0000_0008;
    const JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION: u32 = 0x0000_0400;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const JOB_OBJECT_SAFE_UI_LIMITS: u32 = 0x0000_00BE;
    pub const CREATE_SUSPENDED: u32 = 0x0000_0004;
    const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;
    const THREAD_SUSPEND_RESUME: u32 = 0x0002;
    const INVALID_HANDLE_VALUE: Handle = (-1isize) as Handle;

    #[repr(C)]
    struct ThreadEntry32 {
        dw_size: u32,
        cnt_usage: u32,
        th32_thread_id: u32,
        th32_owner_process_id: u32,
        tp_base_pri: i32,
        tp_delta_pri: i32,
        dw_flags: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimitInformation {
        basic_limit_information: BasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[repr(C)]
    struct BasicUiRestrictions {
        ui_restrictions_class: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(lpJobAttributes: *const c_void, lpName: *const u16) -> Handle;
        fn SetInformationJobObject(
            hJob: Handle,
            jobObjectInformationClass: i32,
            lpJobObjectInformation: *const c_void,
            cbJobObjectInformationLength: u32,
        ) -> i32;
        fn AssignProcessToJobObject(hJob: Handle, hProcess: Handle) -> i32;
        fn TerminateJobObject(hJob: Handle, uExitCode: u32) -> i32;
        fn CloseHandle(hObject: Handle) -> i32;
        fn CreateToolhelp32Snapshot(dwFlags: u32, th32ProcessID: u32) -> Handle;
        fn Thread32First(hSnapshot: Handle, lpte: *mut ThreadEntry32) -> i32;
        fn Thread32Next(hSnapshot: Handle, lpte: *mut ThreadEntry32) -> i32;
        fn OpenThread(dwDesiredAccess: u32, bInheritHandle: i32, dwThreadId: u32) -> Handle;
        fn ResumeThread(hThread: Handle) -> u32;
    }

    pub fn resume_process(pid: u32) -> Result<(), String> {
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snap.is_null() || snap == INVALID_HANDLE_VALUE {
            return Err("CreateToolhelp32Snapshot failed".to_string());
        }
        let mut entry = ThreadEntry32 {
            dw_size: std::mem::size_of::<ThreadEntry32>() as u32,
            cnt_usage: 0,
            th32_thread_id: 0,
            th32_owner_process_id: 0,
            tp_base_pri: 0,
            tp_delta_pri: 0,
            dw_flags: 0,
        };
        let mut resumed = 0usize;
        let mut ok = unsafe { Thread32First(snap, &mut entry) };
        while ok != 0 {
            if entry.th32_owner_process_id == pid {
                let h_thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32_thread_id) };
                if !h_thread.is_null() {
                    let prev = unsafe { ResumeThread(h_thread) };
                    unsafe {
                        CloseHandle(h_thread);
                    }
                    if prev != u32::MAX {
                        resumed += 1;
                    }
                }
            }
            entry.dw_size = std::mem::size_of::<ThreadEntry32>() as u32;
            ok = unsafe { Thread32Next(snap, &mut entry) };
        }
        unsafe {
            CloseHandle(snap);
        }
        if resumed == 0 {
            Err("Failed to resume suspended child process".to_string())
        } else {
            Ok(())
        }
    }

    pub struct ProcessJob {
        handle: Handle,
    }

    impl ProcessJob {
        pub fn assign(child: &Child, sandboxed: bool) -> Result<Self, String> {
            let handle = unsafe { CreateJobObjectW(null(), null()) };
            if handle.is_null() {
                return Err("CreateJobObjectW failed".to_string());
            }
            let job = Self { handle };
            let mut info = ExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
            if sandboxed {
                info.basic_limit_information.limit_flags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
                info.basic_limit_information.active_process_limit = 32;
            }
            let set_ok = unsafe {
                SetInformationJobObject(
                    job.handle,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&info as *const ExtendedLimitInformation).cast::<c_void>(),
                    std::mem::size_of::<ExtendedLimitInformation>() as u32,
                )
            };
            if set_ok == 0 {
                return Err("SetInformationJobObject failed".to_string());
            }
            let proc_handle = child.as_raw_handle() as Handle;
            if unsafe { AssignProcessToJobObject(job.handle, proc_handle) } == 0 {
                return Err("AssignProcessToJobObject failed".to_string());
            }
            if sandboxed {
                let ui = BasicUiRestrictions {
                    ui_restrictions_class: JOB_OBJECT_SAFE_UI_LIMITS,
                };
                let _ = unsafe {
                    SetInformationJobObject(
                        job.handle,
                        JOB_OBJECT_BASIC_UI_RESTRICTIONS_CLASS,
                        (&ui as *const BasicUiRestrictions).cast::<c_void>(),
                        std::mem::size_of::<BasicUiRestrictions>() as u32,
                    )
                };
            }
            Ok(job)
        }

        pub fn terminate(&mut self) {
            unsafe {
                TerminateJobObject(self.handle, 1);
            }
        }
    }

    impl Drop for ProcessJob {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

#[cfg(unix)]
mod proc_job {
    use std::process::Child;

    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }

    const SIGKILL: i32 = 9;

    pub struct ProcessJob {
        pgid: i32,
        active: bool,
    }

    impl ProcessJob {
        pub fn assign(child: &Child, _sandboxed: bool) -> Result<Self, String> {
            let pgid = i32::try_from(child.id())
                .map_err(|_| "process.run(): child pid overflow".to_string())?;
            Ok(Self { pgid, active: true })
        }

        pub fn terminate(&mut self) {
            if self.active && self.pgid > 0 {
                unsafe {
                    kill(-self.pgid, SIGKILL);
                }
                self.active = false;
            }
        }
    }

    impl Drop for ProcessJob {
        fn drop(&mut self) {
            self.terminate();
        }
    }
}

#[cfg(not(any(windows, unix)))]
mod proc_job {
    use std::process::Child;

    pub struct ProcessJob;

    impl ProcessJob {
        pub fn assign(_child: &Child, _sandboxed: bool) -> Result<Self, String> {
            Ok(Self)
        }

        pub fn terminate(&mut self) {}
    }
}

pub fn module() -> Value {
    build_module("process", &[("run", proc_run)], &[])
}

#[cfg(windows)]
fn resolve_windows_command(vm: &VM, cmd: &str) -> Result<std::path::PathBuf, String> {
    use std::path::PathBuf;
    if cmd.contains('/') || cmd.contains('\\') || cmd.contains(':') {
        return Ok(PathBuf::from(cmd));
    }
    let has_exe_ext = cmd
        .rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("exe"));
    let target_name = if has_exe_ext {
        cmd.to_string()
    } else {
        format!("{}.exe", cmd)
    };
    let sandbox_canon = std::fs::canonicalize(vm.sandbox_root()).ok();
    let Some(path_os) = std::env::var_os("PATH") else {
        return Err(format!("process.run('{}'): PATH is not set", cmd));
    };
    for dir in std::env::split_paths(&path_os) {
        if dir.as_os_str().is_empty() || !dir.is_absolute() {
            continue;
        }
        if vm.is_sandboxed() {
            if let (Some(sbx), Ok(dir_canon)) = (&sandbox_canon, std::fs::canonicalize(&dir)) {
                if dir_canon.starts_with(sbx) {
                    continue;
                }
            }
        }
        let candidate = dir.join(&target_name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(format!(
        "process.run('{}'): executable '{}' not found in PATH",
        cmd, target_name
    ))
}

fn proc_run(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.is_empty() || args.len() > 3 {
        return Err("process.run() expects (cmd, [args_list], [opts_dict])".to_string());
    }
    let cmd = match &args[0] {
        Value::Str(s) => s.as_str(),
        other => {
            return Err(format!(
                "process.run() command must be a string, got '{}'",
                other.type_name()
            ));
        }
    };
    if cmd.is_empty() || cmd.len() > 4096 || cmd.contains('\0') {
        return Err("process.run() command must be 1..4096 bytes and contain no nulls".to_string());
    }
    vm.check_exec(cmd)?;
    vm.check_timeout()
        .map_err(|e| format!("process.run(): {}", e))?;

    let mut cmd_args = Vec::new();
    let mut args_bytes: usize = 0;
    if let Some(arg_list) = args.get(1) {
        if !matches!(arg_list, Value::Unit) {
            match arg_list {
                Value::List(l) => {
                    for item in l.borrow().iter() {
                        if cmd_args.len() >= 1024 {
                            return Err("process.run() accepts at most 1024 arguments".to_string());
                        }
                        let s = format!("{}", item);
                        args_bytes = args_bytes.saturating_add(s.len());
                        if args_bytes > 1024 * 1024 {
                            return Err("process.run() arguments exceed 1 MiB limit".to_string());
                        }
                        cmd_args.push(s);
                    }
                }
                other => {
                    return Err(format!(
                        "process.run() args must be a list, got '{}'",
                        other.type_name()
                    ));
                }
            }
        }
    }

    const MAX_OUT: usize = 4 * 1024 * 1024;
    let mut stdin_bytes: Option<Vec<u8>> = None;
    let mut extra_env: Vec<(String, String)> = Vec::new();
    let mut cwd_path: Option<std::path::PathBuf> = None;
    let mut opt_timeout_ms: Option<u64> = None;
    let mut isolate = false;

    if let Some(opts_val) = args.get(2) {
        if !matches!(opts_val, Value::Unit) {
            let Value::Dict(d) = opts_val else {
                return Err("process.run() 3rd argument (opts) must be a dict".to_string());
            };
            let map = d.borrow();
            if let Some(sv) = map.get("stdin") {
                if !matches!(sv, Value::Unit) {
                    let data = match sv {
                        Value::Str(s) => s.as_bytes().to_vec(),
                        Value::Bytes(b) => b.as_ref().clone(),
                        other => {
                            return Err(format!(
                                "process.run() opts.stdin expects str or bytes, got '{}'",
                                other.type_name()
                            ));
                        }
                    };
                    if data.len() > MAX_OUT {
                        return Err("process.run() opts.stdin exceeds 4 MiB limit".to_string());
                    }
                    vm.charge_io(data.len())?;
                    stdin_bytes = Some(data);
                }
            }
            if let Some(cv) = map.get("cwd") {
                if !matches!(cv, Value::Unit) {
                    let Value::Str(cs) = cv else {
                        return Err("process.run() opts.cwd must be a string".to_string());
                    };
                    let resolved = vm.resolve_read_path(cs)?;
                    if !resolved.is_dir() {
                        return Err(format!(
                            "process.run() opts.cwd '{}' is not a directory",
                            cs
                        ));
                    }
                    cwd_path = Some(resolved);
                }
            }
            if let Some(tv) = map.get("timeout_ms") {
                if !matches!(tv, Value::Unit) {
                    let Value::Int(ms) = tv else {
                        return Err("process.run() opts.timeout_ms must be an integer".to_string());
                    };
                    if *ms <= 0 {
                        return Err("process.run() opts.timeout_ms must be positive".to_string());
                    }
                    opt_timeout_ms = Some(*ms as u64);
                }
            }
            if let Some(iv) = map.get("isolate") {
                if !matches!(iv, Value::Unit) {
                    let Value::Bool(b) = iv else {
                        return Err("process.run() opts.isolate must be a bool".to_string());
                    };
                    isolate = *b;
                }
            }
            if let Some(ev) = map.get("env") {
                if !matches!(ev, Value::Unit) {
                    let Value::Dict(ed) = ev else {
                        return Err("process.run() opts.env must be a dict".to_string());
                    };
                    let emap = ed.borrow();
                    if emap.len() > 256 {
                        return Err("process.run() opts.env exceeds 256 entries limit".to_string());
                    }
                    for (k, v) in emap.iter() {
                        if k.is_empty() || k.contains('=') || k.contains('\0') {
                            return Err(format!("process.run() invalid env key {:?}", k));
                        }
                        if vm.is_sandboxed() {
                            let up = k.to_ascii_uppercase();
                            if matches!(
                                up.as_str(),
                                "PATH"
                                    | "PATHEXT"
                                    | "COMSPEC"
                                    | "LD_PRELOAD"
                                    | "LD_LIBRARY_PATH"
                                    | "LD_AUDIT"
                            ) || up.starts_with("DYLD_")
                            {
                                return Err(format!(
                                    "process.run() opts.env cannot override '{}' in sandbox mode",
                                    k
                                ));
                            }
                        }
                        let vs = format!("{}", v);
                        if vs.contains('\0') {
                            return Err(format!("process.run() invalid env value for {:?}", k));
                        }
                        extra_env.push((k.clone(), vs));
                    }
                }
            }
        }
    }

    vm.charge_alloc(args_bytes)?;
    vm.charge_work((args_bytes as u64) / 64 + 20)?;

    #[cfg(windows)]
    let program = resolve_windows_command(vm, cmd)?;
    #[cfg(not(windows))]
    let program = cmd;

    #[cfg(windows)]
    if isolate {
        use std::ffi::OsString;
        let mut env_pairs: Vec<(String, String)> = Vec::new();
        for key in ["SystemRoot", "SYSTEMDRIVE", "windir", "PATH", "PATHEXT"] {
            if let Some(val) = std::env::var_os(key) {
                env_pairs.push((key.to_string(), val.to_string_lossy().into_owned()));
            }
        }
        for (k, v) in &extra_env {
            env_pairs.push((k.clone(), v.clone()));
        }
        let os_args: Vec<OsString> = cmd_args.iter().map(OsString::from).collect();
        let (code, stdout, stderr) = crate::platform::os_sandbox::spawn_low_integrity_captured(
            vm,
            &program,
            &os_args,
            cwd_path.as_deref(),
            &env_pairs,
            stdin_bytes,
            opt_timeout_ms,
            MAX_OUT,
        )?;
        let stdout_bytes = &stdout[..stdout.len().min(MAX_OUT)];
        let stderr_bytes = &stderr[..stderr.len().min(MAX_OUT)];
        let total_out = stdout_bytes.len().saturating_add(stderr_bytes.len());
        vm.charge_io(total_out)?;
        vm.charge_alloc(total_out)?;
        let mut res = new_dict_with_capacity(3);
        res.insert("code".to_string(), Value::Int(code as i64));
        res.insert(
            "stdout".to_string(),
            Value::from_str(String::from_utf8_lossy(stdout_bytes).into_owned()),
        );
        res.insert(
            "stderr".to_string(),
            Value::from_str(String::from_utf8_lossy(stderr_bytes).into_owned()),
        );
        return Ok(Value::dict(res));
    }

    let sandboxed = vm.is_sandboxed();
    let mut command = Command::new(&program);
    command
        .args(&cmd_args)
        .env_clear()
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(ref dir) = cwd_path {
        command.current_dir(dir);
    }
    #[cfg(windows)]
    let env_keys = ["SystemRoot", "SYSTEMDRIVE", "windir", "PATH", "PATHEXT"];
    #[cfg(not(windows))]
    let env_keys = ["PATH", "HOME", "USER", "TMPDIR", "LANG", "LC_ALL"];
    for key in env_keys {
        if let Some(val) = std::env::var_os(key) {
            command.env(key, val);
        }
    }
    for (k, v) in &extra_env {
        command.env(k, v);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(proc_job::CREATE_SUSPENDED);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
        if sandboxed || isolate {
            unsafe {
                command.pre_exec(|| {
                    #[cfg(target_os = "linux")]
                    {
                        unsafe extern "C" {
                            fn prctl(
                                option: i32,
                                arg2: usize,
                                arg3: usize,
                                arg4: usize,
                                arg5: usize,
                            ) -> i32;
                        }
                        if prctl(38, 1, 0, 0, 0) != 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                    }
                    #[repr(C)]
                    struct Rlimit {
                        rlim_cur: u64,
                        rlim_max: u64,
                    }
                    unsafe extern "C" {
                        fn setrlimit(resource: i32, rlim: *const Rlimit) -> i32;
                    }
                    let zero = Rlimit {
                        rlim_cur: 0,
                        rlim_max: 0,
                    };
                    let _ = setrlimit(4, &zero);
                    Ok(())
                });
            }
        }
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("process.run('{}'): {}", cmd, e))?;
    let mut job = match proc_job::ProcessJob::assign(&child, sandboxed) {
        Ok(job) => job,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("process.run('{}'): {}", cmd, e));
        }
    };
    #[cfg(windows)]
    if let Err(e) = proc_job::resume_process(child.id()) {
        job.terminate();
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("process.run('{}'): {}", cmd, e));
    }
    let stdin_thread = if let (Some(data), Some(mut stdin_pipe)) = (stdin_bytes, child.stdin.take()) {
        Some(thread::spawn(move || {
            use std::io::Write;
            let _ = stdin_pipe.write_all(&data);
            drop(stdin_pipe);
        }))
    } else {
        None
    };
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "process.run(): stdout pipe unavailable".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "process.run(): stderr pipe unavailable".to_string())?;
    let (out_tx, out_rx) = std::sync::mpsc::channel();
    let (err_tx, err_rx) = std::sync::mpsc::channel();
    let out_thread = thread::spawn(move || {
        let mut b = Vec::new();
        let res = stdout
            .take((MAX_OUT + 1) as u64)
            .read_to_end(&mut b)
            .map(|_| b);
        let _ = out_tx.send(res);
    });
    let err_thread = thread::spawn(move || {
        let mut b = Vec::new();
        let res = stderr
            .take((MAX_OUT + 1) as u64)
            .read_to_end(&mut b)
            .map(|_| b);
        let _ = err_tx.send(res);
    });
    let opt_deadline = opt_timeout_ms.map(|ms| std::time::Instant::now() + Duration::from_millis(ms));
    let mut timeout_err: Option<String> = None;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {}
            Err(e) => {
                job.terminate();
                let _ = child.kill();
                let _ = child.wait();
                if let Some(st) = stdin_thread {
                    let _ = st.join();
                }
                return Err(format!("process.run(): {}", e));
            }
        }
        if let Some(dl) = opt_deadline {
            if std::time::Instant::now() >= dl {
                job.terminate();
                let _ = child.kill();
                timeout_err = Some(format!(
                    "process timeout ({} ms exceeded)",
                    opt_timeout_ms.unwrap_or(0)
                ));
                break;
            }
        }
        if let Err(err) = vm.check_timeout() {
            job.terminate();
            let _ = child.kill();
            timeout_err = Some(err);
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let status = child.wait().map_err(|e| format!("process.run(): {}", e))?;

    let mut out_res: Option<Result<Vec<u8>, std::io::Error>> = None;
    let mut err_res: Option<Result<Vec<u8>, std::io::Error>> = None;
    let mut kill_deadline: Option<std::time::Instant> = timeout_err
        .as_ref()
        .map(|_| std::time::Instant::now() + Duration::from_millis(250));
    while out_res.is_none() || err_res.is_none() {
        if out_res.is_none() {
            match out_rx.try_recv() {
                Ok(r) => out_res = Some(r),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    return Err("process.run(): stdout reader failed".to_string());
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if err_res.is_none() {
            match err_rx.try_recv() {
                Ok(r) => err_res = Some(r),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    return Err("process.run(): stderr reader failed".to_string());
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if out_res.is_some() && err_res.is_some() {
            break;
        }
        if let Some(deadline) = kill_deadline {
            if std::time::Instant::now() >= deadline {
                break;
            }
        } else if let Err(err) = vm.check_timeout() {
            job.terminate();
            let _ = child.kill();
            timeout_err = Some(err);
            kill_deadline = Some(std::time::Instant::now() + Duration::from_millis(250));
        }
        thread::sleep(Duration::from_millis(5));
    }
    if let Some(err) = timeout_err {
        if let Some(st) = stdin_thread {
            let _ = st.join();
        }
        return Err(format!("process.run(): {}", err));
    }
    job.terminate();
    if let Some(st) = stdin_thread {
        let _ = st.join();
    }
    let _ = out_thread.join();
    let _ = err_thread.join();
    let stdout = out_res
        .ok_or_else(|| "process.run(): stdout reader failed".to_string())?
        .map_err(|e| format!("process.run(): {}", e))?;
    let stderr = err_res
        .ok_or_else(|| "process.run(): stderr reader failed".to_string())?
        .map_err(|e| format!("process.run(): {}", e))?;
    let stdout_bytes = &stdout[..stdout.len().min(MAX_OUT)];
    let stderr_bytes = &stderr[..stderr.len().min(MAX_OUT)];
    let total_out = stdout_bytes.len().saturating_add(stderr_bytes.len());
    vm.charge_io(total_out)?;
    vm.charge_alloc(total_out)?;

    let mut res = new_dict_with_capacity(3);
    res.insert(
        "code".to_string(),
        Value::Int(status.code().unwrap_or(-1) as i64),
    );
    res.insert(
        "stdout".to_string(),
        Value::from_str(String::from_utf8_lossy(stdout_bytes).into_owned()),
    );
    res.insert(
        "stderr".to_string(),
        Value::from_str(String::from_utf8_lossy(stderr_bytes).into_owned()),
    );
    Ok(Value::dict(res))
}
