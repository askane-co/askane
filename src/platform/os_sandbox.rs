use std::ffi::{OsStr, OsString};
use std::path::Path;

pub fn quote_windows_cmdline(program: &OsStr, args: &[OsString]) -> Vec<u16> {
    fn push_quoted(out: &mut Vec<u16>, arg: &OsStr) {
        let s = arg.to_string_lossy();
        let needs_quotes = s.is_empty() || s.chars().any(|c| c == ' ' || c == '\t' || c == '"');
        if !needs_quotes {
            out.extend(s.encode_utf16());
            return;
        }
        out.push(b'"' as u16);
        let mut backslashes = 0usize;
        for ch in s.chars() {
            if ch == '\\' {
                backslashes += 1;
            } else if ch == '"' {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push(b'\\' as u16);
                }
                backslashes = 0;
                out.push(b'"' as u16);
            } else {
                for _ in 0..backslashes {
                    out.push(b'\\' as u16);
                }
                backslashes = 0;
                let mut buf = [0u16; 2];
                out.extend_from_slice(ch.encode_utf16(&mut buf));
            }
        }
        for _ in 0..(backslashes * 2) {
            out.push(b'\\' as u16);
        }
        out.push(b'"' as u16);
    }

    let mut out = Vec::new();
    push_quoted(&mut out, program);
    for a in args {
        out.push(b' ' as u16);
        push_quoted(&mut out, a);
    }
    out.push(0);
    out
}

#[cfg(windows)]
mod win_sandbox {
    use std::ffi::{OsString, c_void};
    use std::io::Read;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::path::Path;
    use std::ptr::{null, null_mut};
    use std::thread;
    use std::time::{Duration, Instant};

    pub type Handle = *mut c_void;

    const TOKEN_ASSIGN_PRIMARY: u32 = 0x0001;
    const TOKEN_DUPLICATE: u32 = 0x0002;
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_ADJUST_DEFAULT: u32 = 0x0080;
    const DISABLE_MAX_PRIVILEGE: u32 = 0x0000_0001;
    const TOKEN_INTEGRITY_LEVEL: i32 = 25;
    const SE_GROUP_INTEGRITY: u32 = 0x0000_0020;
    const SECURITY_MANDATORY_LOW_RID: u32 = 0x0000_1000;

    const CREATE_SUSPENDED: u32 = 0x0000_0004;
    const CREATE_UNICODE_ENVIRONMENT: u32 = 0x0000_0400;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const STARTF_USESTDHANDLES: u32 = 0x0000_0100;
    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;
    const INFINITE: u32 = 0xFFFF_FFFF;
    const INVALID_HANDLE_VALUE: Handle = (-1isize) as Handle;

    const JOB_OBJECT_BASIC_UI_RESTRICTIONS_CLASS: i32 = 4;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
    const JOB_OBJECT_LIMIT_ACTIVE_PROCESS: u32 = 0x0000_0008;
    const JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION: u32 = 0x0000_0400;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    // Clipboard + ExitWindows + SystemParameters + DisplaySettings (keep GlobalAtoms so user32.dll initializes)
    const JOB_OBJECT_SAFE_UI_LIMITS: u32 = 0x0000_009E;

    #[repr(C)]
    struct Sid1 {
        revision: u8,
        sub_authority_count: u8,
        identifier_authority: [u8; 6],
        sub_authority: [u32; 1],
    }

    #[repr(C)]
    struct SidAndAttributes {
        sid: *const Sid1,
        attributes: u32,
    }

    #[repr(C)]
    struct TokenMandatoryLabel {
        label: SidAndAttributes,
    }

    #[repr(C)]
    struct SecurityAttributes {
        n_length: u32,
        lp_security_descriptor: *mut c_void,
        b_inherit_handle: i32,
    }

    #[repr(C)]
    struct StartupInfoW {
        cb: u32,
        lp_reserved: *mut u16,
        lp_desktop: *mut u16,
        lp_title: *mut u16,
        dw_x: u32,
        dw_y: u32,
        dw_x_size: u32,
        dw_y_size: u32,
        dw_x_count_chars: u32,
        dw_y_count_chars: u32,
        dw_fill_attribute: u32,
        dw_flags: u32,
        w_show_window: u16,
        cb_reserved2: u16,
        lp_reserved2: *mut u8,
        h_std_input: Handle,
        h_std_output: Handle,
        h_std_error: Handle,
    }

    impl Default for StartupInfoW {
        fn default() -> Self {
            Self {
                cb: std::mem::size_of::<Self>() as u32,
                lp_reserved: null_mut(),
                lp_desktop: null_mut(),
                lp_title: null_mut(),
                dw_x: 0,
                dw_y: 0,
                dw_x_size: 0,
                dw_y_size: 0,
                dw_x_count_chars: 0,
                dw_y_count_chars: 0,
                dw_fill_attribute: 0,
                dw_flags: 0,
                w_show_window: 0,
                cb_reserved2: 0,
                lp_reserved2: null_mut(),
                h_std_input: null_mut(),
                h_std_output: null_mut(),
                h_std_error: null_mut(),
            }
        }
    }

    #[repr(C)]
    #[derive(Default)]
    struct ProcessInformation {
        h_process: Handle,
        h_thread: Handle,
        dw_process_id: u32,
        dw_thread_id: u32,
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

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(
            process_handle: Handle,
            desired_access: u32,
            token_handle: *mut Handle,
        ) -> i32;
        fn CreateRestrictedToken(
            existing_token_handle: Handle,
            flags: u32,
            disable_sid_count: u32,
            sids_to_disable: *const c_void,
            delete_privilege_count: u32,
            privileges_to_delete: *const c_void,
            restricted_sid_count: u32,
            sids_to_restrict: *const c_void,
            new_token_handle: *mut Handle,
        ) -> i32;
        fn SetTokenInformation(
            token_handle: Handle,
            token_information_class: i32,
            token_information: *const c_void,
            token_information_length: u32,
        ) -> i32;
        fn GetTokenInformation(
            token_handle: Handle,
            token_information_class: i32,
            token_information: *mut c_void,
            token_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
        fn GetSidSubAuthorityCount(p_sid: *const c_void) -> *const u8;
        fn GetSidSubAuthority(p_sid: *const c_void, n_sub_authority: u32) -> *const u32;
        fn CreateProcessAsUserW(
            h_token: Handle,
            lp_application_name: *const u16,
            lp_command_line: *mut u16,
            lp_process_attributes: *const c_void,
            lp_thread_attributes: *const c_void,
            b_inherit_handles: i32,
            dw_creation_flags: u32,
            lp_environment: *const u16,
            lp_current_directory: *const u16,
            lp_startup_info: *const StartupInfoW,
            lp_process_information: *mut ProcessInformation,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> Handle;
        fn CreatePipe(
            h_read_pipe: *mut Handle,
            h_write_pipe: *mut Handle,
            lp_pipe_attributes: *const SecurityAttributes,
            n_size: u32,
        ) -> i32;
        fn SetHandleInformation(h_object: Handle, dw_mask: u32, dw_flags: u32) -> i32;
        fn WaitForSingleObject(h_handle: Handle, dw_milliseconds: u32) -> u32;
        fn GetExitCodeProcess(h_process: Handle, lp_exit_code: *mut u32) -> i32;
        fn ResumeThread(h_thread: Handle) -> u32;
        fn CloseHandle(h_object: Handle) -> i32;
        fn CreateJobObjectW(lp_job_attributes: *const c_void, lp_name: *const u16) -> Handle;
        fn SetInformationJobObject(
            h_job: Handle,
            job_object_information_class: i32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(h_job: Handle, h_process: Handle) -> i32;
        fn TerminateJobObject(h_job: Handle, u_exit_code: u32) -> i32;
        fn TerminateProcess(h_process: Handle, u_exit_code: u32) -> i32;
    }

    struct OwnedHandle(Handle);
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    fn create_low_integrity_token() -> Result<OwnedHandle, String> {
        let mut cur_tok: Handle = null_mut();
        if unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ASSIGN_PRIMARY | TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ADJUST_DEFAULT,
                &mut cur_tok,
            )
        } == 0
        {
            return Err("OpenProcessToken failed".to_string());
        }
        let cur_guard = OwnedHandle(cur_tok);
        let mut restricted_tok: Handle = null_mut();
        if unsafe {
            CreateRestrictedToken(
                cur_guard.0,
                DISABLE_MAX_PRIVILEGE,
                0,
                null(),
                0,
                null(),
                0,
                null(),
                &mut restricted_tok,
            )
        } == 0
        {
            return Err("CreateRestrictedToken failed".to_string());
        }
        let restricted_guard = OwnedHandle(restricted_tok);

        let low_sid = Sid1 {
            revision: 1,
            sub_authority_count: 1,
            identifier_authority: [0, 0, 0, 0, 0, 16],
            sub_authority: [SECURITY_MANDATORY_LOW_RID],
        };
        let label = TokenMandatoryLabel {
            label: SidAndAttributes {
                sid: &low_sid as *const Sid1,
                attributes: SE_GROUP_INTEGRITY,
            },
        };
        if unsafe {
            SetTokenInformation(
                restricted_guard.0,
                TOKEN_INTEGRITY_LEVEL,
                (&label as *const TokenMandatoryLabel).cast::<c_void>(),
                std::mem::size_of::<TokenMandatoryLabel>() as u32,
            )
        } == 0
        {
            return Err("SetTokenInformation(TokenIntegrityLevel=Low) failed".to_string());
        }
        Ok(restricted_guard)
    }

    fn assign_strict_sandbox_job(h_process: Handle) -> Result<OwnedHandle, String> {
        let h_job = unsafe { CreateJobObjectW(null(), null()) };
        if h_job.is_null() {
            return Err("CreateJobObjectW failed".to_string());
        }
        let job_guard = OwnedHandle(h_job);
        let mut ext = ExtendedLimitInformation::default();
        ext.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION
            | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
        ext.basic_limit_information.active_process_limit = 32;
        if unsafe {
            SetInformationJobObject(
                job_guard.0,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                (&ext as *const ExtendedLimitInformation).cast::<c_void>(),
                std::mem::size_of::<ExtendedLimitInformation>() as u32,
            )
        } == 0
        {
            return Err("SetInformationJobObject(ExtendedLimit) failed".to_string());
        }
        if unsafe { AssignProcessToJobObject(job_guard.0, h_process) } == 0 {
            return Err("AssignProcessToJobObject failed".to_string());
        }
        let ui = BasicUiRestrictions {
            ui_restrictions_class: JOB_OBJECT_SAFE_UI_LIMITS,
        };
        let _ = unsafe {
            SetInformationJobObject(
                job_guard.0,
                JOB_OBJECT_BASIC_UI_RESTRICTIONS_CLASS,
                (&ui as *const BasicUiRestrictions).cast::<c_void>(),
                std::mem::size_of::<BasicUiRestrictions>() as u32,
            )
        };
        Ok(job_guard)
    }

    fn build_unicode_env_block(env_pairs: &[(String, String)]) -> Vec<u16> {
        let mut sorted: Vec<(&str, &str)> = env_pairs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        sorted.sort_by(|a, b| a.0.to_ascii_lowercase().cmp(&b.0.to_ascii_lowercase()));
        let mut block = Vec::new();
        for (k, v) in sorted {
            block.extend(k.encode_utf16());
            block.push(b'=' as u16);
            block.extend(v.encode_utf16());
            block.push(0);
        }
        if block.is_empty() {
            block.push(0);
        }
        block.push(0);
        block
    }

    pub fn run_sandboxed_cli_child(program: &Path, args: &[OsString]) -> Result<i32, String> {
        let token = create_low_integrity_token()?;
        let program_w: Vec<u16> = program
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut cmdline_w = super::quote_windows_cmdline(program.as_os_str(), args);
        let mut empty_desktop: [u16; 1] = [0];
        let mut si = StartupInfoW::default();
        si.lp_desktop = empty_desktop.as_mut_ptr();
        let mut pi = ProcessInformation::default();
        let ok = unsafe {
            CreateProcessAsUserW(
                token.0,
                program_w.as_ptr(),
                cmdline_w.as_mut_ptr(),
                null(),
                null(),
                1,
                CREATE_SUSPENDED,
                null(),
                null(),
                &si,
                &mut pi,
            )
        };
        if ok == 0 {
            return Err("CreateProcessAsUserW failed for --os-sandbox worker".to_string());
        }
        let proc_guard = OwnedHandle(pi.h_process);
        let thread_guard = OwnedHandle(pi.h_thread);
        let _job = assign_strict_sandbox_job(proc_guard.0)?;
        if unsafe { ResumeThread(thread_guard.0) } == u32::MAX {
            unsafe {
                TerminateProcess(proc_guard.0, 1);
            }
            return Err("ResumeThread failed for --os-sandbox worker".to_string());
        }
        unsafe {
            WaitForSingleObject(proc_guard.0, INFINITE);
        }
        let mut code: u32 = 1;
        unsafe {
            GetExitCodeProcess(proc_guard.0, &mut code);
        }
        Ok(code as i32)
    }

    pub fn spawn_low_integrity_captured(
        vm: &mut crate::vm::VM,
        program: &Path,
        args: &[OsString],
        cwd: Option<&Path>,
        env_pairs: &[(String, String)],
        stdin_bytes: Option<Vec<u8>>,
        opt_timeout_ms: Option<u64>,
        max_out: usize,
    ) -> Result<(i32, Vec<u8>, Vec<u8>), String> {
        let token = create_low_integrity_token()?;
        let sa = SecurityAttributes {
            n_length: std::mem::size_of::<SecurityAttributes>() as u32,
            lp_security_descriptor: null_mut(),
            b_inherit_handle: 1,
        };

        let mut stdin_r: Handle = null_mut();
        let mut stdin_w: Handle = null_mut();
        if unsafe { CreatePipe(&mut stdin_r, &mut stdin_w, &sa, 0) } == 0 {
            return Err("process.run(): CreatePipe(stdin) failed".to_string());
        }
        let stdin_r_guard = OwnedHandle(stdin_r);
        let mut stdin_w_opt = Some(OwnedHandle(stdin_w));
        unsafe {
            SetHandleInformation(stdin_w, HANDLE_FLAG_INHERIT, 0);
        }

        let mut stdout_r: Handle = null_mut();
        let mut stdout_w: Handle = null_mut();
        if unsafe { CreatePipe(&mut stdout_r, &mut stdout_w, &sa, 0) } == 0 {
            return Err("process.run(): CreatePipe(stdout) failed".to_string());
        }
        let stdout_r_guard = OwnedHandle(stdout_r);
        let stdout_w_guard = OwnedHandle(stdout_w);
        unsafe {
            SetHandleInformation(stdout_r, HANDLE_FLAG_INHERIT, 0);
        }

        let mut stderr_r: Handle = null_mut();
        let mut stderr_w: Handle = null_mut();
        if unsafe { CreatePipe(&mut stderr_r, &mut stderr_w, &sa, 0) } == 0 {
            return Err("process.run(): CreatePipe(stderr) failed".to_string());
        }
        let stderr_r_guard = OwnedHandle(stderr_r);
        let stderr_w_guard = OwnedHandle(stderr_w);
        unsafe {
            SetHandleInformation(stderr_r, HANDLE_FLAG_INHERIT, 0);
        }

        let mut empty_desktop: [u16; 1] = [0];
        let mut si = StartupInfoW::default();
        si.lp_desktop = empty_desktop.as_mut_ptr();
        si.dw_flags = STARTF_USESTDHANDLES;
        si.h_std_input = stdin_r_guard.0;
        si.h_std_output = stdout_w_guard.0;
        si.h_std_error = stderr_w_guard.0;

        let program_w: Vec<u16> = program
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut cmdline_w = super::quote_windows_cmdline(program.as_os_str(), args);
        let env_w = build_unicode_env_block(env_pairs);
        let cwd_w: Option<Vec<u16>> =
            cwd.map(|d| d.as_os_str().encode_wide().chain(std::iter::once(0)).collect());
        let cwd_ptr = cwd_w.as_ref().map_or(null(), |v| v.as_ptr());

        let mut pi = ProcessInformation::default();
        let ok = unsafe {
            CreateProcessAsUserW(
                token.0,
                program_w.as_ptr(),
                cmdline_w.as_mut_ptr(),
                null(),
                null(),
                1,
                CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
                env_w.as_ptr(),
                cwd_ptr,
                &si,
                &mut pi,
            )
        };
        drop(stdin_r_guard);
        drop(stdout_w_guard);
        drop(stderr_w_guard);
        if ok == 0 {
            return Err(format!(
                "process.run('{}'): CreateProcessAsUserW failed under isolated token",
                program.display()
            ));
        }
        // Clear after closing child ends above is guaranteed before wait/read.
        let _ = (&mut stdin_r, &mut stdout_w, &mut stderr_w);

        let proc_guard = OwnedHandle(pi.h_process);
        let thread_guard = OwnedHandle(pi.h_thread);
        let job = match assign_strict_sandbox_job(proc_guard.0) {
            Ok(j) => j,
            Err(e) => {
                unsafe {
                    TerminateProcess(proc_guard.0, 1);
                }
                return Err(format!("process.run(): {}", e));
            }
        };
        if unsafe { ResumeThread(thread_guard.0) } == u32::MAX {
            unsafe {
                TerminateJobObject(job.0, 1);
                TerminateProcess(proc_guard.0, 1);
            }
            return Err("process.run(): ResumeThread failed".to_string());
        }

        let stdin_file = {
            let g = stdin_w_opt.take().unwrap();
            let h = g.0;
            std::mem::forget(g);
            unsafe { std::fs::File::from_raw_handle(h as _) }
        };
        let stdout_file = {
            let h = stdout_r_guard.0;
            std::mem::forget(stdout_r_guard);
            unsafe { std::fs::File::from_raw_handle(h as _) }
        };
        let stderr_file = {
            let h = stderr_r_guard.0;
            std::mem::forget(stderr_r_guard);
            unsafe { std::fs::File::from_raw_handle(h as _) }
        };
        let stdin_thread = if let Some(data) = stdin_bytes {
            Some(thread::spawn(move || {
                use std::io::Write;
                let mut f = stdin_file;
                let _ = f.write_all(&data);
            }))
        } else {
            drop(stdin_file);
            None
        };

        let (out_tx, out_rx) = std::sync::mpsc::channel();
        let (err_tx, err_rx) = std::sync::mpsc::channel();
        let out_thread = thread::spawn(move || {
            let mut b = Vec::new();
            let res = stdout_file
                .take((max_out + 1) as u64)
                .read_to_end(&mut b)
                .map(|_| b);
            let _ = out_tx.send(res);
        });
        let err_thread = thread::spawn(move || {
            let mut b = Vec::new();
            let res = stderr_file
                .take((max_out + 1) as u64)
                .read_to_end(&mut b)
                .map(|_| b);
            let _ = err_tx.send(res);
        });

        let opt_deadline = opt_timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
        let mut timeout_err: Option<String> = None;
        loop {
            let wait_res = unsafe { WaitForSingleObject(proc_guard.0, 5) };
            if wait_res == 0 {
                break;
            }
            if let Some(dl) = opt_deadline {
                if Instant::now() >= dl {
                    unsafe {
                        TerminateJobObject(job.0, 1);
                    }
                    timeout_err = Some(format!(
                        "process timeout ({} ms exceeded)",
                        opt_timeout_ms.unwrap_or(0)
                    ));
                    break;
                }
            }
            if let Err(err) = vm.check_timeout() {
                unsafe {
                    TerminateJobObject(job.0, 1);
                }
                timeout_err = Some(err);
                break;
            }
        }
        let mut exit_code: u32 = u32::MAX;
        unsafe {
            WaitForSingleObject(proc_guard.0, 250);
            GetExitCodeProcess(proc_guard.0, &mut exit_code);
            TerminateJobObject(job.0, 1);
        }
        if let Some(st) = stdin_thread {
            let _ = st.join();
        }
        if let Some(err) = timeout_err {
            return Err(format!("process.run(): {}", err));
        }
        let out_bytes = out_rx
            .recv_timeout(Duration::from_millis(500))
            .map_err(|_| "process.run(): stdout reader timed out".to_string())?
            .map_err(|e| format!("process.run(): {}", e))?;
        let err_bytes = err_rx
            .recv_timeout(Duration::from_millis(500))
            .map_err(|_| "process.run(): stderr reader timed out".to_string())?
            .map_err(|e| format!("process.run(): {}", e))?;
        let _ = out_thread.join();
        let _ = err_thread.join();
        Ok((exit_code as i32, out_bytes, err_bytes))
    }

    pub fn current_integrity_level() -> &'static str {
        let mut tok: Handle = null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) } == 0 {
            return "unknown";
        }
        let _guard = OwnedHandle(tok);
        let mut needed: u32 = 0;
        unsafe {
            GetTokenInformation(tok, TOKEN_INTEGRITY_LEVEL, null_mut(), 0, &mut needed);
        }
        if needed == 0 || needed > 4096 {
            return "unknown";
        }
        let mut buf = vec![0u8; needed as usize];
        if unsafe {
            GetTokenInformation(
                tok,
                TOKEN_INTEGRITY_LEVEL,
                buf.as_mut_ptr().cast::<c_void>(),
                needed,
                &mut needed,
            )
        } == 0
        {
            return "unknown";
        }
        let label = unsafe { &*(buf.as_ptr() as *const TokenMandatoryLabel) };
        if label.label.sid.is_null() {
            return "unknown";
        }
        let count_ptr = unsafe { GetSidSubAuthorityCount(label.label.sid.cast()) };
        if count_ptr.is_null() {
            return "unknown";
        }
        let count = unsafe { *count_ptr };
        if count == 0 {
            return "unknown";
        }
        let rid_ptr = unsafe { GetSidSubAuthority(label.label.sid.cast(), (count - 1) as u32) };
        if rid_ptr.is_null() {
            return "unknown";
        }
        let rid = unsafe { *rid_ptr };
        match rid {
            0..=0x0FFF => "untrusted",
            0x1000..=0x1FFF => "low",
            0x2000..=0x20FF => "medium",
            0x2100..=0x2FFF => "medium-plus",
            0x3000..=0x3FFF => "high",
            _ => "system",
        }
    }
}

pub fn run_sandboxed_cli_child(program: &Path, args: &[OsString]) -> Result<i32, String> {
    #[cfg(windows)]
    {
        win_sandbox::run_sandboxed_cli_child(program, args)
    }
    #[cfg(not(windows))]
    {
        let _ = (program, args);
        apply_in_process_hardening()?;
        Ok(-1)
    }
}

#[cfg(windows)]
pub fn spawn_low_integrity_captured(
    vm: &mut crate::vm::VM,
    program: &Path,
    args: &[OsString],
    cwd: Option<&Path>,
    env_pairs: &[(String, String)],
    stdin_bytes: Option<Vec<u8>>,
    opt_timeout_ms: Option<u64>,
    max_out: usize,
) -> Result<(i32, Vec<u8>, Vec<u8>), String> {
    win_sandbox::spawn_low_integrity_captured(
        vm,
        program,
        args,
        cwd,
        env_pairs,
        stdin_bytes,
        opt_timeout_ms,
        max_out,
    )
}

pub fn apply_in_process_hardening() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        #[repr(C)]
        struct Rlimit {
            rlim_cur: u64,
            rlim_max: u64,
        }
        unsafe extern "C" {
            fn prctl(option: i32, arg2: usize, arg3: usize, arg4: usize, arg5: usize) -> i32;
            fn setrlimit(resource: i32, rlim: *const Rlimit) -> i32;
        }
        const PR_SET_NO_NEW_PRIVS: i32 = 38;
        const RLIMIT_CORE: i32 = 4;
        if unsafe { prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
            return Err("prctl(PR_SET_NO_NEW_PRIVS) failed".to_string());
        }
        let zero = Rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        let _ = unsafe { setrlimit(RLIMIT_CORE, &zero) };
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        #[repr(C)]
        struct Rlimit {
            rlim_cur: u64,
            rlim_max: u64,
        }
        unsafe extern "C" {
            fn setrlimit(resource: i32, rlim: *const Rlimit) -> i32;
        }
        const RLIMIT_CORE: i32 = 4;
        let zero = Rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        let _ = unsafe { setrlimit(RLIMIT_CORE, &zero) };
    }
    Ok(())
}

pub fn current_integrity_level() -> &'static str {
    #[cfg(windows)]
    {
        win_sandbox::current_integrity_level()
    }
    #[cfg(not(windows))]
    {
        "unix-process"
    }
}
