use crate::modules::build_module;
use crate::value::Value;
use crate::vm::VM;

pub fn module() -> Value {
    build_module(
        "http",
        &[
            ("get", http_get),
            ("post", http_post),
            ("request", http_request),
        ],
        &[],
    )
}

pub(crate) fn ip_matches_allowlist(ip: std::net::IpAddr, allowlist: &[std::net::IpAddr]) -> bool {
    let target_v4 = match ip {
        std::net::IpAddr::V4(v4) => Some(v4),
        std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped(),
    };
    for &allowed in allowlist {
        if allowed == ip {
            return true;
        }
        if let Some(tv4) = target_v4 {
            let allowed_v4 = match allowed {
                std::net::IpAddr::V4(v4) => Some(v4),
                std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped(),
            };
            if allowed_v4 == Some(tv4) {
                return true;
            }
        }
    }
    false
}

pub(crate) fn validate_winhttp_resolved_ip_str(
    raw: &str,
    allow_all: bool,
    explicit_allow_ips: &[std::net::IpAddr],
    pinned_ips: &[std::net::IpAddr],
    host_is_ip_literal: bool,
) -> Result<std::net::IpAddr, String> {
    let trimmed = raw.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    let ip_part = unbracketed.split('%').next().unwrap_or(unbracketed);
    let ip = ip_part
        .parse::<std::net::IpAddr>()
        .map_err(|_| format!("WinHTTP returned unparseable resolved IP '{}'", raw))?;
    if !allow_all {
        if crate::vm::VM::is_forbidden_ip(ip) && !ip_matches_allowlist(ip, explicit_allow_ips) {
            return Err(format!(
                "Network access to private/loopback/link-local address '{}' is blocked by WinHTTP DNS pinning (pass --allow-net={} or --unsafe)",
                ip, ip
            ));
        }
        if host_is_ip_literal && !pinned_ips.is_empty() && !ip_matches_allowlist(ip, pinned_ips) {
            return Err(format!(
                "WinHTTP resolved address '{}' does not match pinned host IP",
                ip
            ));
        }
    }
    Ok(ip)
}

#[cfg(windows)]
mod winhttp {
    use std::ffi::c_void;
    use std::net::IpAddr;

    use crate::value::{Value, new_dict_with_capacity};

    pub type HInternet = *mut c_void;

    type WinHttpStatusCallback = unsafe extern "system" fn(
        h_internet: HInternet,
        dw_context: usize,
        dw_internet_status: u32,
        lpv_status_information: *const c_void,
        dw_status_information_length: u32,
    );

    const WINHTTP_ACCESS_TYPE_DEFAULT_PROXY: u32 = 0;
    const WINHTTP_ACCESS_TYPE_NO_PROXY: u32 = 1;
    const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
    const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
    const WINHTTP_QUERY_RAW_HEADERS_CRLF: u32 = 22;
    const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
    const WINHTTP_OPTION_SECURE_PROTOCOLS: u32 = 84;
    const WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2: u32 = 0x0000_0800;
    const WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3: u32 = 0x0000_2000;
    const WINHTTP_CALLBACK_STATUS_NAME_RESOLVED: u32 = 0x0000_0002;
    const WINHTTP_CALLBACK_STATUS_CONNECTING_TO_SERVER: u32 = 0x0000_0004;
    const WINHTTP_CALLBACK_STATUS_REDIRECT: u32 = 0x0000_4000;
    const WINHTTP_CALLBACK_FLAG_DNS_PINNING: u32 =
        WINHTTP_CALLBACK_STATUS_NAME_RESOLVED
            | WINHTTP_CALLBACK_STATUS_CONNECTING_TO_SERVER
            | WINHTTP_CALLBACK_STATUS_REDIRECT;

    struct WinHttpPinContext {
        allow_all: bool,
        explicit_allow_ips: Vec<IpAddr>,
        pinned_ips: Vec<IpAddr>,
        host_is_ip_literal: bool,
        reject_reason: Option<String>,
    }

    unsafe extern "system" fn winhttp_pin_callback(
        _h_internet: HInternet,
        dw_context: usize,
        dw_internet_status: u32,
        lpv_status_information: *const c_void,
        dw_status_information_length: u32,
    ) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if dw_context == 0 {
                return;
            }
            let ctx = unsafe { &mut *(dw_context as *mut WinHttpPinContext) };
            if ctx.reject_reason.is_some() {
                return;
            }
            if dw_internet_status == WINHTTP_CALLBACK_STATUS_REDIRECT {
                if !ctx.allow_all {
                    ctx.reject_reason = Some("WinHTTP unexpected redirect blocked in sandbox".to_string());
                }
                return;
            }
            if dw_internet_status != WINHTTP_CALLBACK_STATUS_NAME_RESOLVED
                && dw_internet_status != WINHTTP_CALLBACK_STATUS_CONNECTING_TO_SERVER
            {
                return;
            }
            if lpv_status_information.is_null() {
                ctx.reject_reason = Some("WinHTTP missing resolved IP string".to_string());
                return;
            }
            let max_u16 = (dw_status_information_length as usize).clamp(1, 128);
            let slice = unsafe { std::slice::from_raw_parts(lpv_status_information as *const u16, max_u16) };
            let nul_pos = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            let ip_str = String::from_utf16_lossy(&slice[..nul_pos]);
            if let Err(err) = super::validate_winhttp_resolved_ip_str(
                &ip_str,
                ctx.allow_all,
                &ctx.explicit_allow_ips,
                &ctx.pinned_ips,
                ctx.host_is_ip_literal,
            ) {
                ctx.reject_reason = Some(err);
            }
        }));
    }

    #[link(name = "winhttp")]
    unsafe extern "system" {
        fn WinHttpOpen(
            pszAgentW: *const u16,
            dwAccessType: u32,
            pszProxyW: *const u16,
            pszProxyBypassW: *const u16,
            dwFlags: u32,
        ) -> HInternet;
        fn WinHttpConnect(
            hSession: HInternet,
            pswzServerName: *const u16,
            nServerPort: u16,
            dwReserved: u32,
        ) -> HInternet;
        fn WinHttpOpenRequest(
            hConnect: HInternet,
            pwszVerb: *const u16,
            pwszObjectName: *const u16,
            pwszVersion: *const u16,
            pwszReferrer: *const u16,
            ppwszAcceptTypes: *const *const u16,
            dwFlags: u32,
        ) -> HInternet;
        fn WinHttpSendRequest(
            hRequest: HInternet,
            lpszHeaders: *const u16,
            dwHeadersLength: u32,
            lpOptional: *const c_void,
            dwOptionalLength: u32,
            dwTotalLength: u32,
            dwContext: usize,
        ) -> i32;
        fn WinHttpReceiveResponse(hRequest: HInternet, lpReserved: *mut c_void) -> i32;
        fn WinHttpQueryHeaders(
            hRequest: HInternet,
            dwInfoLevel: u32,
            pwszName: *const u16,
            lpBuffer: *mut c_void,
            lpdwBufferLength: *mut u32,
            lpdwIndex: *mut u32,
        ) -> i32;
        fn WinHttpQueryDataAvailable(
            hRequest: HInternet,
            lpdwNumberOfBytesAvailable: *mut u32,
        ) -> i32;
        fn WinHttpReadData(
            hRequest: HInternet,
            lpBuffer: *mut c_void,
            dwNumberOfBytesToRead: u32,
            lpdwNumberOfBytesRead: *mut u32,
        ) -> i32;
        fn WinHttpCloseHandle(hInternet: HInternet) -> i32;
        fn WinHttpSetTimeouts(
            hInternet: HInternet,
            resolve: i32,
            connect: i32,
            send: i32,
            receive: i32,
        ) -> i32;
        fn WinHttpSetOption(
            hInternet: HInternet,
            option: u32,
            buffer: *const c_void,
            length: u32,
        ) -> i32;
        fn WinHttpSetStatusCallback(
            hInternet: HInternet,
            lpfnInternetCallback: Option<WinHttpStatusCallback>,
            dwNotificationFlags: u32,
            dwReserved: usize,
        ) -> *const c_void;
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn request(
        vm: &mut crate::vm::VM,
        method: &str,
        url: &str,
        headers: Option<&str>,
        body: Option<&[u8]>,
        timeout_override_ms: Option<u64>,
    ) -> Result<Value, String> {
        let parsed = crate::platform::linux_tls::parse_https_url(url)?;
        if body.is_some_and(|b| b.len() > 32 * 1024 * 1024)
            || headers.is_some_and(|h| h.len() > 64 * 1024)
        {
            return Err("HTTP request size limit exceeded".to_string());
        }
        let addrs = vm.resolve_and_validate_all_addrs(&parsed.host, parsed.port)?;
        let pinned_ips: Vec<IpAddr> = addrs.into_iter().map(|a| a.ip()).collect();
        let host_clean = parsed
            .host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(&parsed.host);
        let host_is_ip_literal = host_clean.parse::<IpAddr>().is_ok();
        let mut pin_ctx = WinHttpPinContext {
            allow_all: !vm.is_sandboxed(),
            explicit_allow_ips: vm.explicit_allowlist_ips(),
            pinned_ips,
            host_is_ip_literal,
            reject_reason: None,
        };
        if let Some(b) = body {
            vm.charge_io(b.len())?;
        }
        let agent = to_wide("Askane/0.21");
        let host_w = to_wide(&parsed.host);
        let method_w = to_wide(method);
        let path_w = to_wide(&parsed.path);
        let headers_w = headers.map(to_wide);

        let rem_ms = vm.remaining_timeout_ms();
        let req_cap = timeout_override_ms.unwrap_or(10_000).clamp(1, 60_000);
        let resolve_ms = rem_ms.map(|r| r.min(5000).min(req_cap).max(1)).unwrap_or(5000.min(req_cap)) as i32;
        let connect_ms = rem_ms.map(|r| r.min(5000).min(req_cap).max(1)).unwrap_or(5000.min(req_cap)) as i32;
        let send_ms = rem_ms.map(|r| r.min(req_cap).max(1)).unwrap_or(req_cap) as i32;
        let recv_ms = rem_ms.map(|r| r.min(req_cap).max(1)).unwrap_or(req_cap) as i32;
        let access_type = if vm.is_sandboxed() {
            WINHTTP_ACCESS_TYPE_NO_PROXY
        } else {
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY
        };

        unsafe {
            let session = WinHttpOpen(
                agent.as_ptr(),
                access_type,
                std::ptr::null(),
                std::ptr::null(),
                0,
            );
            if session.is_null() {
                return Err("WinHttpOpen failed".to_string());
            }
            if WinHttpSetTimeouts(session, resolve_ms, connect_ms, send_ms, recv_ms) == 0 {
                WinHttpCloseHandle(session);
                return Err("Could not configure HTTP timeouts".to_string());
            }
            let tls12_13: u32 =
                WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2 | WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3;
            let tls12_only: u32 = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2;
            if WinHttpSetOption(
                session,
                WINHTTP_OPTION_SECURE_PROTOCOLS,
                (&tls12_13 as *const u32).cast(),
                4,
            ) == 0
                && WinHttpSetOption(
                    session,
                    WINHTTP_OPTION_SECURE_PROTOCOLS,
                    (&tls12_only as *const u32).cast(),
                    4,
                ) == 0
            {
                WinHttpCloseHandle(session);
                return Err("Could not enforce TLS 1.2+ protocol policy".to_string());
            }

            let connect = WinHttpConnect(session, host_w.as_ptr(), parsed.port, 0);
            if connect.is_null() {
                WinHttpCloseHandle(session);
                return Err(format!("WinHttpConnect failed for '{}'", parsed.host));
            }

            let req = WinHttpOpenRequest(
                connect,
                method_w.as_ptr(),
                path_w.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            );
            if req.is_null() {
                WinHttpCloseHandle(connect);
                WinHttpCloseHandle(session);
                return Err("WinHttpOpenRequest failed".to_string());
            }
            // Never forward credentials to a redirect target or use ambient Windows credentials.
            let redirect_policy: u32 = 0; // WINHTTP_OPTION_REDIRECT_POLICY_NEVER
            let autologon_policy: u32 = 2; // WINHTTP_AUTOLOGON_SECURITY_LEVEL_HIGH
            if WinHttpSetOption(req, 88, (&redirect_policy as *const u32).cast(), 4) == 0
                || WinHttpSetOption(req, 77, (&autologon_policy as *const u32).cast(), 4) == 0
            {
                WinHttpCloseHandle(req);
                WinHttpCloseHandle(connect);
                WinHttpCloseHandle(session);
                return Err("Could not configure HTTP security policy".to_string());
            }
            let _ = WinHttpSetStatusCallback(
                req,
                Some(winhttp_pin_callback),
                WINHTTP_CALLBACK_FLAG_DNS_PINNING,
                0,
            );

            let (hdr_ptr, hdr_len) = match &headers_w {
                Some(h) => (h.as_ptr(), (h.len() - 1) as u32),
                None => (std::ptr::null(), 0),
            };
            let (body_ptr, body_len) = match body {
                Some(b) if !b.is_empty() => (b.as_ptr() as *const c_void, b.len() as u32),
                _ => (std::ptr::null(), 0),
            };

            let ctx_ptr = (&mut pin_ctx as *mut WinHttpPinContext) as usize;
            let sent = WinHttpSendRequest(
                req,
                hdr_ptr,
                hdr_len,
                body_ptr,
                body_len,
                body_len,
                ctx_ptr,
            );
            let recv_ok = if sent != 0 && pin_ctx.reject_reason.is_none() {
                WinHttpReceiveResponse(req, std::ptr::null_mut()) != 0
            } else {
                false
            };
            let _ = WinHttpSetStatusCallback(req, None, 0, 0);
            if let Some(reason) = pin_ctx.reject_reason.take() {
                WinHttpCloseHandle(req);
                WinHttpCloseHandle(connect);
                WinHttpCloseHandle(session);
                return Err(reason);
            }
            if sent == 0 || !recv_ok {
                WinHttpCloseHandle(req);
                WinHttpCloseHandle(connect);
                WinHttpCloseHandle(session);
                return Err("HTTP request failed".to_string());
            }

            let mut status_code: u32 = 0;
            let mut status_size: u32 = std::mem::size_of::<u32>() as u32;
            WinHttpQueryHeaders(
                req,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                std::ptr::null(),
                (&mut status_code as *mut u32) as *mut c_void,
                &mut status_size,
                std::ptr::null_mut(),
            );

            let mut resp_hdr_map = new_dict_with_capacity(8);
            let mut raw_hdr_bytes: u32 = 0;
            let _ = WinHttpQueryHeaders(
                req,
                WINHTTP_QUERY_RAW_HEADERS_CRLF,
                std::ptr::null(),
                std::ptr::null_mut(),
                &mut raw_hdr_bytes,
                std::ptr::null_mut(),
            );
            if raw_hdr_bytes > 0 && raw_hdr_bytes <= 128 * 1024 {
                let u16_len = (raw_hdr_bytes as usize).div_ceil(2);
                let mut hdr_buf = vec![0u16; u16_len];
                if WinHttpQueryHeaders(
                    req,
                    WINHTTP_QUERY_RAW_HEADERS_CRLF,
                    std::ptr::null(),
                    hdr_buf.as_mut_ptr() as *mut c_void,
                    &mut raw_hdr_bytes,
                    std::ptr::null_mut(),
                ) != 0
                {
                    let used = ((raw_hdr_bytes as usize) / 2).min(hdr_buf.len());
                    let raw_text = String::from_utf16_lossy(&hdr_buf[..used]);
                    for line in raw_text.split("\r\n").skip(1) {
                        if let Some((k, v)) = line.split_once(':') {
                            let key = k.trim().to_ascii_lowercase();
                            let val = v.trim();
                            if !key.is_empty() && resp_hdr_map.len() < 256 {
                                if let Some(Value::Str(existing)) = resp_hdr_map.get(&key) {
                                    let combined = format!("{}, {}", existing, val);
                                    resp_hdr_map.insert(key, Value::from_str(combined));
                                } else {
                                    resp_hdr_map.insert(key, Value::from_str(val));
                                }
                            }
                        }
                    }
                }
            }

            const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
            let mut resp_bytes = Vec::new();
            loop {
                if let Err(e) = vm.check_timeout() {
                    WinHttpCloseHandle(req);
                    WinHttpCloseHandle(connect);
                    WinHttpCloseHandle(session);
                    return Err(e);
                }
                let mut avail: u32 = 0;
                if WinHttpQueryDataAvailable(req, &mut avail) == 0 {
                    WinHttpCloseHandle(req);
                    WinHttpCloseHandle(connect);
                    WinHttpCloseHandle(session);
                    return Err("HTTP response read error (WinHttpQueryDataAvailable)".to_string());
                }
                if avail == 0 {
                    break;
                }
                let to_read = (avail as usize).min(256 * 1024);
                if resp_bytes.len().saturating_add(to_read) > MAX_BODY_BYTES {
                    WinHttpCloseHandle(req);
                    WinHttpCloseHandle(connect);
                    WinHttpCloseHandle(session);
                    return Err("HTTP response exceeded 32 MB limit".to_string());
                }
                if let Err(e) = vm.charge_alloc(to_read) {
                    WinHttpCloseHandle(req);
                    WinHttpCloseHandle(connect);
                    WinHttpCloseHandle(session);
                    return Err(e);
                }
                let mut chunk = vec![0u8; to_read];
                let mut read: u32 = 0;
                if WinHttpReadData(
                    req,
                    chunk.as_mut_ptr() as *mut c_void,
                    to_read as u32,
                    &mut read,
                ) == 0
                {
                    WinHttpCloseHandle(req);
                    WinHttpCloseHandle(connect);
                    WinHttpCloseHandle(session);
                    return Err("HTTP response read error (WinHttpReadData)".to_string());
                }
                if read == 0 {
                    break;
                }
                if let Err(e) = vm.charge_io(read as usize) {
                    WinHttpCloseHandle(req);
                    WinHttpCloseHandle(connect);
                    WinHttpCloseHandle(session);
                    return Err(e);
                }
                resp_bytes.extend_from_slice(&chunk[..read as usize]);
            }

            WinHttpCloseHandle(req);
            WinHttpCloseHandle(connect);
            WinHttpCloseHandle(session);

            let body_str = String::from_utf8_lossy(&resp_bytes).to_string();
            let mut map = new_dict_with_capacity(3);
            map.insert("status".to_string(), Value::Int(status_code as i64));
            map.insert("body".to_string(), Value::from_str(body_str));
            map.insert("headers".to_string(), Value::dict(resp_hdr_map));
            Ok(Value::dict(map))
        }
    }
}

fn is_forbidden_request_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "keep-alive"
            | "te"
            | "trailer"
            | "upgrade"
    ) || lower.starts_with("proxy-")
}

fn format_headers_dict(val: &Value, fn_name: &str) -> Result<String, String> {
    match val {
        Value::Dict(d) => {
            let mut out = String::new();
            for (k, v) in d.borrow().iter() {
                if k.is_empty()
                    || !k
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
                {
                    return Err(format!("http.{}(): invalid header name {:?}", fn_name, k));
                }
                if is_forbidden_request_header(k) {
                    return Err(format!(
                        "http.{}(): framing/routing header {:?} cannot be overridden",
                        fn_name, k
                    ));
                }
                let vs = format!("{}", v);
                if vs.chars().any(|c| c.is_control() && c != '\t') {
                    return Err(format!(
                        "http.{}(): invalid header value for {:?}",
                        fn_name, k
                    ));
                }
                out.push_str(&format!("{}: {}\r\n", k, vs));
                if out.len() > 64 * 1024 {
                    return Err(format!(
                        "http.{}(): headers exceed 64 KiB limit",
                        fn_name
                    ));
                }
            }
            Ok(out)
        }
        other => Err(format!(
            "http.{}() expects a headers dict, got '{}'",
            fn_name,
            other.type_name()
        )),
    }
}

fn dispatch_http_request(
    vm: &mut VM,
    method: &str,
    url: &str,
    extra_headers: Option<&str>,
    body: Option<&[u8]>,
    timeout_override_ms: Option<u64>,
) -> Result<Value, String> {
    #[cfg(windows)]
    {
        winhttp::request(vm, method, url, extra_headers, body, timeout_override_ms)
    }
    #[cfg(target_os = "linux")]
    {
        use crate::value::new_dict_with_capacity;
        let (status, resp_body, resp_headers) = crate::platform::linux_tls::linux_https::request(
            vm,
            method,
            url,
            extra_headers,
            body,
            timeout_override_ms,
        )?;
        let mut hdr_map = new_dict_with_capacity(resp_headers.len());
        for (k, v) in resp_headers {
            if let Some(Value::Str(existing)) = hdr_map.get(&k) {
                let combined = format!("{}, {}", existing, v);
                hdr_map.insert(k, Value::from_str(combined));
            } else {
                hdr_map.insert(k, Value::from_str(v));
            }
        }
        let mut map = new_dict_with_capacity(3);
        map.insert("status".to_string(), Value::Int(status as i64));
        map.insert("body".to_string(), Value::from_str(resp_body));
        map.insert("headers".to_string(), Value::dict(hdr_map));
        Ok(Value::dict(map))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (vm, method, url, extra_headers, body, timeout_override_ms);
        Err("E_BACKEND_UNAVAILABLE: http module is not supported on this platform".to_string())
    }
}

fn http_get(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.is_empty() || args.len() > 2 {
        return Err("http.get() expects (url) or (url, headers_dict)".to_string());
    }
    let url = match &args[0] {
        Value::Str(s) => s.as_str(),
        other => {
            return Err(format!(
                "http.get() expects a string url, got '{}'",
                other.type_name()
            ));
        }
    };
    if !url.starts_with("https://") {
        return Err("Only https:// URLs are allowed".to_string());
    }
    vm.check_net(url)?;
    vm.check_timeout()?;
    let headers = if args.len() == 2 {
        Some(format_headers_dict(&args[1], "get")?)
    } else {
        None
    };
    dispatch_http_request(vm, "GET", url, headers.as_deref(), None, None)
}

fn http_post(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() < 2 || args.len() > 3 {
        return Err(
            "http.post() expects (url, body) or (url, body, headers_dict | content_type)"
                .to_string(),
        );
    }
    let url = match &args[0] {
        Value::Str(s) => s.as_str(),
        other => {
            return Err(format!(
                "http.post() expects a string url, got '{}'",
                other.type_name()
            ));
        }
    };
    if !url.starts_with("https://") {
        return Err("Only https:// URLs are allowed".to_string());
    }
    vm.check_net(url)?;
    vm.check_timeout()?;
    let body = match &args[1] {
        Value::Str(s) => s.as_bytes(),
        other => {
            return Err(format!(
                "http.post() expects a string body, got '{}'",
                other.type_name()
            ));
        }
    };
    let header = if args.len() == 3 {
        match &args[2] {
            Value::Str(s) => {
                if s.chars().any(|c| c.is_control() && c != '\t') {
                    return Err("Invalid Content-Type".to_string());
                }
                format!("Content-Type: {}\r\n", s)
            }
            Value::Dict(_) => format_headers_dict(&args[2], "post")?,
            other => {
                return Err(format!(
                    "http.post() expects string content_type or headers dict, got '{}'",
                    other.type_name()
                ));
            }
        }
    } else {
        "Content-Type: application/json\r\n".to_string()
    };
    dispatch_http_request(vm, "POST", url, Some(&header), Some(body), None)
}

fn http_request(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() < 2 || args.len() > 3 {
        return Err("http.request() expects (method, url, [opts])".to_string());
    }
    let raw_method = match &args[0] {
        Value::Str(s) => s.trim().to_ascii_uppercase(),
        other => {
            return Err(format!(
                "http.request() expects string method, got '{}'",
                other.type_name()
            ));
        }
    };
    if !matches!(
        raw_method.as_str(),
        "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS"
    ) {
        return Err(format!(
            "http.request(): unsupported HTTP method {:?} (allowed: GET, POST, PUT, PATCH, DELETE, HEAD, OPTIONS)",
            raw_method
        ));
    }
    let url = match &args[1] {
        Value::Str(s) => s.as_str(),
        other => {
            return Err(format!(
                "http.request() expects a string url, got '{}'",
                other.type_name()
            ));
        }
    };
    if !url.starts_with("https://") {
        return Err("Only https:// URLs are allowed".to_string());
    }
    vm.check_net(url)?;
    vm.check_timeout()?;

    let mut headers: Option<String> = None;
    let mut body_owned: Option<Vec<u8>> = None;
    let mut timeout_ms: Option<u64> = None;

    if let Some(opts) = args.get(2) {
        match opts {
            Value::Unit => {}
            Value::Dict(d) => {
                let map = d.borrow();
                for (k, v) in map.iter() {
                    match k.as_str() {
                        "headers" => {
                            if !matches!(v, Value::Unit) {
                                headers = Some(format_headers_dict(v, "request")?);
                            }
                        }
                        "body" => match v {
                            Value::Unit => {}
                            Value::Str(s) => body_owned = Some(s.as_bytes().to_vec()),
                            Value::Bytes(b) => body_owned = Some(b.as_ref().clone()),
                            other => {
                                return Err(format!(
                                    "http.request() opts.body must be str or bytes, got '{}'",
                                    other.type_name()
                                ));
                            }
                        },
                        "timeout_ms" => match v {
                            Value::Unit => {}
                            Value::Int(n) if *n >= 1 && *n <= 60_000 => {
                                timeout_ms = Some(*n as u64);
                            }
                            _ => {
                                return Err(
                                    "http.request() opts.timeout_ms must be int in 1..=60000"
                                        .to_string(),
                                );
                            }
                        },
                        other => {
                            return Err(format!("http.request(): unknown option '{}'", other));
                        }
                    }
                }
            }
            other => {
                return Err(format!(
                    "http.request() opts must be a dict, got '{}'",
                    other.type_name()
                ));
            }
        }
    }

    dispatch_http_request(
        vm,
        &raw_method,
        url,
        headers.as_deref(),
        body_owned.as_deref(),
        timeout_ms,
    )
}
