#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedHttpsUrl {
    pub host: String,
    pub port: u16,
    pub path: String,
}

pub fn parse_https_url(url: &str) -> Result<ParsedHttpsUrl, String> {
    if url.len() > 8192 || url.chars().any(|c| c.is_control() || c.is_whitespace() || c == '\\') {
        return Err("Invalid URL characters or URL size".to_string());
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return Err("Only https:// URLs are allowed".to_string());
    };
    let rest = rest.split('#').next().unwrap_or(rest);
    let (host_port, path) = match rest.find(['/', '?']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = if let Some(bracketed) = host_port.strip_prefix('[') {
        let Some((h, tail)) = bracketed.split_once(']') else {
            return Err("Invalid IPv6 host in URL".to_string());
        };
        let p = if tail.is_empty() {
            443
        } else if let Some(ps) = tail.strip_prefix(':') {
            ps.parse::<u16>()
                .map_err(|_| format!("Invalid port in URL: '{}'", ps))?
        } else {
            return Err("Invalid characters after IPv6 host in URL".to_string());
        };
        (h.to_string(), p)
    } else if let Some((h, ps)) = host_port.rsplit_once(':') {
        if h.contains(':') {
            return Err("Invalid unbracketed IPv6 host in URL".to_string());
        }
        let p = ps
            .parse::<u16>()
            .map_err(|_| format!("Invalid port in URL: '{}'", ps))?;
        (h.to_string(), p)
    } else {
        (host_port.to_string(), 443)
    };
    if host.is_empty() || host.contains('@') || port == 0 {
        return Err("Empty host or port in URL".to_string());
    }
    let clean_path = if path.starts_with('?') {
        format!("/{}", path)
    } else {
        path.to_string()
    };
    Ok(ParsedHttpsUrl {
        host,
        port,
        path: clean_path,
    })
}

pub fn build_http1_request(
    method: &str,
    host: &str,
    port: u16,
    path: &str,
    extra_headers: Option<&str>,
    body: Option<&[u8]>,
) -> Vec<u8> {
    let host_fmt = if host.contains(':') && !host.starts_with('[') {
        format!("[{}]", host)
    } else {
        host.to_string()
    };
    let host_hdr = if port == 443 {
        host_fmt
    } else {
        format!("{}:{}", host_fmt, port)
    };
    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: Askane/0.20\r\nAccept: */*\r\nConnection: close\r\n",
        method, path, host_hdr
    );
    if let Some(h) = extra_headers {
        head.push_str(h);
    }
    if let Some(b) = body {
        head.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    head.push_str("\r\n");
    let mut out = head.into_bytes();
    if let Some(b) = body {
        out.extend_from_slice(b);
    }
    out
}

pub fn decode_chunked_body(raw: &[u8], max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut pos = 0usize;
    let mut out = Vec::new();
    while pos < raw.len() {
        let Some(nl_rel) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            return Err("Incomplete HTTP chunked header".to_string());
        };
        let line = std::str::from_utf8(&raw[pos..pos + nl_rel])
            .map_err(|_| "Invalid HTTP chunk size encoding".to_string())?;
        let hex_part = line.split(';').next().unwrap_or("").trim();
        let sz = usize::from_str_radix(hex_part, 16)
            .map_err(|_| format!("Invalid HTTP chunk size '{}'", hex_part))?;
        pos += nl_rel + 2;
        if sz == 0 {
            if raw[pos..].starts_with(b"\r\n") || raw[pos..].windows(4).any(|w| w == b"\r\n\r\n") {
                return Ok(out);
            }
            return Err("Truncated HTTP chunked trailer".to_string());
        }
        if out.len().saturating_add(sz) > max_bytes {
            return Err("HTTP response exceeded 32 MB limit".to_string());
        }
        if pos.saturating_add(sz).saturating_add(2) > raw.len() {
            return Err("Truncated HTTP chunked body".to_string());
        }
        if &raw[pos + sz..pos + sz + 2] != b"\r\n" {
            return Err("Malformed HTTP chunk terminator".to_string());
        }
        out.extend_from_slice(&raw[pos..pos + sz]);
        pos += sz + 2;
    }
    Err("Truncated HTTP chunked stream (missing terminating 0 chunk)".to_string())
}

#[cfg(target_os = "linux")]
pub mod linux_https {
    use std::ffi::{c_char, c_int, c_long, c_ulong, c_void};
    use std::net::{IpAddr, SocketAddr, TcpStream};
    use std::os::fd::AsRawFd;
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::platform::dl::DynLib;
    use crate::vm::VM;

    const SSL_CTRL_SET_TLSEXT_HOSTNAME: c_int = 55;
    const SSL_CTRL_SET_MIN_PROTO_VERSION: c_int = 123;
    const TLS1_2_VERSION: c_long = 0x0303;
    const TLSEXT_NAMETYPE_HOST_NAME: c_long = 0;
    const SSL_VERIFY_PEER: c_int = 1;
    const SSL_OP_NO_COMPRESSION: c_ulong = 0x0002_0000;
    const SSL_ERROR_WANT_READ: c_int = 2;
    const SSL_ERROR_WANT_WRITE: c_int = 3;
    const SSL_ERROR_ZERO_RETURN: c_int = 6;

    type FnSslCtxNew = unsafe extern "C" fn(*const c_void) -> *mut c_void;
    type FnSslCtxFree = unsafe extern "C" fn(*mut c_void);
    type FnTlsClientMethod = unsafe extern "C" fn() -> *const c_void;
    type FnSslCtxCtrl = unsafe extern "C" fn(*mut c_void, c_int, c_long, *mut c_void) -> c_long;
    type FnSslCtxSetOptions = unsafe extern "C" fn(*mut c_void, c_ulong) -> c_ulong;
    type FnSslCtxSetVerifyPaths = unsafe extern "C" fn(*mut c_void) -> c_int;
    type FnSslCtxSetVerify = unsafe extern "C" fn(*mut c_void, c_int, *const c_void);
    type FnSslNew = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
    type FnSslFree = unsafe extern "C" fn(*mut c_void);
    type FnSslSetFd = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
    type FnSslCtrl = unsafe extern "C" fn(*mut c_void, c_int, c_long, *mut c_void) -> c_long;
    type FnSslGet0Param = unsafe extern "C" fn(*const c_void) -> *mut c_void;
    type FnParamSetHost = unsafe extern "C" fn(*mut c_void, *const c_char, usize) -> c_int;
    type FnParamSetIpAsc = unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int;
    type FnSslConnect = unsafe extern "C" fn(*mut c_void) -> c_int;
    type FnSslGetVerifyResult = unsafe extern "C" fn(*const c_void) -> c_long;
    type FnSslGetPeerCert = unsafe extern "C" fn(*const c_void) -> *mut c_void;
    type FnX509Free = unsafe extern "C" fn(*mut c_void);
    type FnSslWrite = unsafe extern "C" fn(*mut c_void, *const c_void, c_int) -> c_int;
    type FnSslRead = unsafe extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int;
    type FnSslGetError = unsafe extern "C" fn(*const c_void, c_int) -> c_int;
    type FnSslShutdown = unsafe extern "C" fn(*mut c_void) -> c_int;

    struct OpenSslApi {
        _ssl_lib: DynLib,
        _crypto_lib: DynLib,
        tls_method: FnTlsClientMethod,
        ctx_new: FnSslCtxNew,
        ctx_free: FnSslCtxFree,
        ctx_ctrl: FnSslCtxCtrl,
        ctx_set_options: FnSslCtxSetOptions,
        ctx_verify_paths: FnSslCtxSetVerifyPaths,
        ctx_set_verify: FnSslCtxSetVerify,
        ssl_new: FnSslNew,
        ssl_free: FnSslFree,
        ssl_set_fd: FnSslSetFd,
        ssl_ctrl: FnSslCtrl,
        ssl_get0_param: FnSslGet0Param,
        param_set_host: FnParamSetHost,
        param_set_ip_asc: FnParamSetIpAsc,
        ssl_connect: FnSslConnect,
        ssl_verify_res: FnSslGetVerifyResult,
        ssl_get_peer_cert: FnSslGetPeerCert,
        x509_free: FnX509Free,
        ssl_write: FnSslWrite,
        ssl_read: FnSslRead,
        ssl_get_error: FnSslGetError,
        ssl_shutdown: FnSslShutdown,
    }

    // OpenSSL dynamic handles and resolved function pointers are immutable once initialized.
    unsafe impl Send for OpenSslApi {}
    unsafe impl Sync for OpenSslApi {}

    static OPENSSL_API: OnceLock<Result<OpenSslApi, String>> = OnceLock::new();

    fn load_openssl_pair(ssl_soname: &str, crypto_soname: &str) -> Result<OpenSslApi, String> {
        let ssl_lib = DynLib::open(&[ssl_soname])?;
        let crypto_lib = DynLib::open(&[crypto_soname])?;
        let peer_cert_sym = ssl_lib
            .sym("SSL_get1_peer_certificate")
            .or_else(|_| ssl_lib.sym("SSL_get_peer_certificate"))?;
        unsafe {
            Ok(OpenSslApi {
                tls_method: std::mem::transmute(ssl_lib.sym("TLS_client_method")?),
                ctx_new: std::mem::transmute(ssl_lib.sym("SSL_CTX_new")?),
                ctx_free: std::mem::transmute(ssl_lib.sym("SSL_CTX_free")?),
                ctx_ctrl: std::mem::transmute(ssl_lib.sym("SSL_CTX_ctrl")?),
                ctx_set_options: std::mem::transmute(ssl_lib.sym("SSL_CTX_set_options")?),
                ctx_verify_paths: std::mem::transmute(
                    ssl_lib.sym("SSL_CTX_set_default_verify_paths")?,
                ),
                ctx_set_verify: std::mem::transmute(ssl_lib.sym("SSL_CTX_set_verify")?),
                ssl_new: std::mem::transmute(ssl_lib.sym("SSL_new")?),
                ssl_free: std::mem::transmute(ssl_lib.sym("SSL_free")?),
                ssl_set_fd: std::mem::transmute(ssl_lib.sym("SSL_set_fd")?),
                ssl_ctrl: std::mem::transmute(ssl_lib.sym("SSL_ctrl")?),
                ssl_get0_param: std::mem::transmute(ssl_lib.sym("SSL_get0_param")?),
                param_set_host: std::mem::transmute(crypto_lib.sym("X509_VERIFY_PARAM_set1_host")?),
                param_set_ip_asc: std::mem::transmute(
                    crypto_lib.sym("X509_VERIFY_PARAM_set1_ip_asc")?,
                ),
                ssl_connect: std::mem::transmute(ssl_lib.sym("SSL_connect")?),
                ssl_verify_res: std::mem::transmute(ssl_lib.sym("SSL_get_verify_result")?),
                ssl_get_peer_cert: std::mem::transmute(peer_cert_sym),
                x509_free: std::mem::transmute(crypto_lib.sym("X509_free")?),
                ssl_write: std::mem::transmute(ssl_lib.sym("SSL_write")?),
                ssl_read: std::mem::transmute(ssl_lib.sym("SSL_read")?),
                ssl_get_error: std::mem::transmute(ssl_lib.sym("SSL_get_error")?),
                ssl_shutdown: std::mem::transmute(ssl_lib.sym("SSL_shutdown")?),
                _ssl_lib: ssl_lib,
                _crypto_lib: crypto_lib,
            })
        }
    }

    fn get_openssl() -> Result<&'static OpenSslApi, String> {
        let res = OPENSSL_API.get_or_init(|| {
            load_openssl_pair("libssl.so.3", "libcrypto.so.3")
                .or_else(|_| load_openssl_pair("libssl.so.1.1", "libcrypto.so.1.1"))
        });
        match res {
            Ok(api) => Ok(api),
            Err(e) => Err(e.clone()),
        }
    }

    pub fn probe_openssl() -> Result<(), String> {
        get_openssl().map(|_| ())
    }

    pub fn request(
        vm: &mut VM,
        method: &str,
        initial_url: &str,
        extra_headers: Option<&str>,
        body: Option<&[u8]>,
        timeout_override_ms: Option<u64>,
    ) -> Result<(u16, String, Vec<(String, String)>), String> {
        if body.is_some_and(|b| b.len() > 32 * 1024 * 1024)
            || extra_headers.is_some_and(|h| h.len() > 64 * 1024)
        {
            return Err("HTTP request size limit exceeded".to_string());
        }
        let mut cur_url = initial_url.to_string();
        for hop in 0..=5usize {
            vm.check_timeout()?;
            vm.check_net(&cur_url)?;
            let parsed = parse_https_url(&cur_url)?;
            let addr = vm.resolve_and_validate_addr(&parsed.host, parsed.port)?;

            let req_bytes = if hop == 0 {
                build_http1_request(
                    method,
                    &parsed.host,
                    parsed.port,
                    &parsed.path,
                    extra_headers,
                    body,
                )
            } else {
                build_http1_request("GET", &parsed.host, parsed.port, &parsed.path, None, None)
            };
            vm.charge_io(req_bytes.len())?;

            let req_cap = timeout_override_ms.unwrap_or(10_000).clamp(1, 60_000);
            let timeout_ms = vm
                .remaining_timeout_ms()
                .map(|r| r.min(req_cap).max(1))
                .unwrap_or(req_cap);
            let (status, location, resp_body, resp_headers) =
                https_one_shot(vm, &parsed.host, addr, &req_bytes, Duration::from_millis(timeout_ms))?;

            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                let Some(loc) = location else {
                    return Ok((status, resp_body, resp_headers));
                };
                if loc.starts_with("https://") {
                    cur_url = loc;
                    continue;
                }
                return Err("HTTPS redirect target rejected (non-https scheme)".to_string());
            }
            return Ok((status, resp_body, resp_headers));
        }
        Err("Too many HTTP redirects (> 5)".to_string())
    }

    fn https_one_shot(
        vm: &mut VM,
        host: &str,
        addr: SocketAddr,
        req_bytes: &[u8],
        timeout: Duration,
    ) -> Result<(u16, Option<String>, String, Vec<(String, String)>), String> {
        let api = get_openssl()?;

        let tcp = TcpStream::connect_timeout(&addr, timeout)
            .map_err(|e| format!("HTTPS TCP connect failed: {}", e))?;
        let slice_timeout = Duration::from_millis(250).min(timeout);
        let _ = tcp.set_read_timeout(Some(slice_timeout));
        let _ = tcp.set_write_timeout(Some(slice_timeout));

        let deadline = Instant::now() + timeout;
        unsafe {
            let ctx = (api.ctx_new)((api.tls_method)());
            if ctx.is_null() {
                return Err("SSL_CTX_new failed".to_string());
            }
            if (api.ctx_ctrl)(
                ctx,
                SSL_CTRL_SET_MIN_PROTO_VERSION,
                TLS1_2_VERSION,
                std::ptr::null_mut(),
            ) != 1
            {
                (api.ctx_free)(ctx);
                return Err("Failed to enforce TLS 1.2+ minimum version".to_string());
            }
            let _ = (api.ctx_set_options)(ctx, SSL_OP_NO_COMPRESSION);
            if (api.ctx_verify_paths)(ctx) != 1 {
                (api.ctx_free)(ctx);
                return Err("SSL_CTX_set_default_verify_paths failed".to_string());
            }
            (api.ctx_set_verify)(ctx, SSL_VERIFY_PEER, std::ptr::null());

            let ssl = (api.ssl_new)(ctx);
            if ssl.is_null() {
                (api.ctx_free)(ctx);
                return Err("SSL_new failed".to_string());
            }

            let c_host: Vec<u8> = host.bytes().chain(std::iter::once(0)).collect();
            let is_ip = host.parse::<IpAddr>().is_ok();
            if !is_ip {
                if (api.ssl_ctrl)(
                    ssl,
                    SSL_CTRL_SET_TLSEXT_HOSTNAME,
                    TLSEXT_NAMETYPE_HOST_NAME,
                    c_host.as_ptr() as *mut c_void,
                ) != 1
                {
                    (api.ssl_free)(ssl);
                    (api.ctx_free)(ctx);
                    return Err("SSL_set_tlsext_host_name failed".to_string());
                }
            }
            let param = (api.ssl_get0_param)(ssl);
            let param_ok = if param.is_null() {
                false
            } else if is_ip {
                (api.param_set_ip_asc)(param, c_host.as_ptr() as *const c_char) == 1
            } else {
                (api.param_set_host)(param, c_host.as_ptr() as *const c_char, host.len()) == 1
            };
            if !param_ok {
                (api.ssl_free)(ssl);
                (api.ctx_free)(ctx);
                return Err("X509_VERIFY_PARAM host/ip verification setup failed".to_string());
            }
            if (api.ssl_set_fd)(ssl, tcp.as_raw_fd()) != 1 {
                (api.ssl_free)(ssl);
                (api.ctx_free)(ctx);
                return Err("SSL_set_fd failed".to_string());
            }

            loop {
                if let Err(e) = vm.check_timeout() {
                    (api.ssl_free)(ssl);
                    (api.ctx_free)(ctx);
                    return Err(e);
                }
                if Instant::now() > deadline {
                    (api.ssl_free)(ssl);
                    (api.ctx_free)(ctx);
                    return Err("HTTPS TLS handshake timeout".to_string());
                }
                let rc = (api.ssl_connect)(ssl);
                if rc == 1 {
                    break;
                }
                let err = (api.ssl_get_error)(ssl, rc);
                if err == SSL_ERROR_WANT_READ || err == SSL_ERROR_WANT_WRITE {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                (api.ssl_free)(ssl);
                (api.ctx_free)(ctx);
                return Err("TLS handshake failed".to_string());
            }

            let peer_cert = (api.ssl_get_peer_cert)(ssl);
            if peer_cert.is_null() {
                (api.ssl_shutdown)(ssl);
                (api.ssl_free)(ssl);
                (api.ctx_free)(ctx);
                return Err("TLS server presented no certificate".to_string());
            }
            (api.x509_free)(peer_cert);

            if (api.ssl_verify_res)(ssl) != 0 {
                (api.ssl_shutdown)(ssl);
                (api.ssl_free)(ssl);
                (api.ctx_free)(ctx);
                return Err("TLS certificate verification failed".to_string());
            }

            let mut written = 0usize;
            while written < req_bytes.len() {
                if let Err(e) = vm.check_timeout() {
                    (api.ssl_shutdown)(ssl);
                    (api.ssl_free)(ssl);
                    (api.ctx_free)(ctx);
                    return Err(e);
                }
                if Instant::now() > deadline {
                    (api.ssl_shutdown)(ssl);
                    (api.ssl_free)(ssl);
                    (api.ctx_free)(ctx);
                    return Err("HTTPS write timeout".to_string());
                }
                let n = (api.ssl_write)(
                    ssl,
                    req_bytes[written..].as_ptr() as *const c_void,
                    (req_bytes.len() - written).min(65536) as c_int,
                );
                if n > 0 {
                    written += n as usize;
                } else {
                    let err = (api.ssl_get_error)(ssl, n);
                    if err == SSL_ERROR_WANT_WRITE || err == SSL_ERROR_WANT_READ {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    (api.ssl_shutdown)(ssl);
                    (api.ssl_free)(ssl);
                    (api.ctx_free)(ctx);
                    return Err("HTTPS TLS write failed".to_string());
                }
            }

            const MAX_RESP: usize = 32 * 1024 * 1024 + 65536;
            let mut raw_resp = Vec::new();
            let mut chunk = [0u8; 16384];
            let mut clean_eof = false;
            loop {
                if let Err(e) = vm.check_timeout() {
                    (api.ssl_shutdown)(ssl);
                    (api.ssl_free)(ssl);
                    (api.ctx_free)(ctx);
                    return Err(e);
                }
                if Instant::now() > deadline {
                    (api.ssl_shutdown)(ssl);
                    (api.ssl_free)(ssl);
                    (api.ctx_free)(ctx);
                    return Err("HTTPS read timeout".to_string());
                }
                let n = (api.ssl_read)(ssl, chunk.as_mut_ptr() as *mut c_void, chunk.len() as c_int);
                if n > 0 {
                    let n_usize = n as usize;
                    if raw_resp.len().saturating_add(n_usize) > MAX_RESP {
                        (api.ssl_shutdown)(ssl);
                        (api.ssl_free)(ssl);
                        (api.ctx_free)(ctx);
                        return Err("HTTP response exceeded 32 MB limit".to_string());
                    }
                    if let Err(e) = vm.charge_alloc(n_usize).and_then(|_| vm.charge_io(n_usize)) {
                        (api.ssl_shutdown)(ssl);
                        (api.ssl_free)(ssl);
                        (api.ctx_free)(ctx);
                        return Err(e);
                    }
                    raw_resp.extend_from_slice(&chunk[..n_usize]);
                } else {
                    let err = (api.ssl_get_error)(ssl, n);
                    if err == SSL_ERROR_WANT_READ || err == SSL_ERROR_WANT_WRITE {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    if err == SSL_ERROR_ZERO_RETURN {
                        clean_eof = true;
                    }
                    break;
                }
            }

            (api.ssl_shutdown)(ssl);
            (api.ssl_free)(ssl);
            (api.ctx_free)(ctx);

            let Some(hdr_end) = raw_resp.windows(4).position(|w| w == b"\r\n\r\n") else {
                return Err("Malformed HTTP response headers".to_string());
            };
            let hdr_str = String::from_utf8_lossy(&raw_resp[..hdr_end]);
            let mut lines = hdr_str.split("\r\n");
            let status_line = lines.next().unwrap_or("");
            let status: u16 = status_line
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| "Malformed HTTP status line".to_string())?;
            let mut is_chunked = false;
            let mut content_length: Option<usize> = None;
            let mut location: Option<String> = None;
            let mut resp_headers: Vec<(String, String)> = Vec::new();
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    let key_t = k.trim();
                    let val_t = v.trim();
                    if !key_t.is_empty() && resp_headers.len() < 256 {
                        resp_headers.push((key_t.to_ascii_lowercase(), val_t.to_string()));
                    }
                    if key_t.eq_ignore_ascii_case("transfer-encoding")
                        && val_t.to_ascii_lowercase().contains("chunked")
                    {
                        is_chunked = true;
                    } else if key_t.eq_ignore_ascii_case("content-length") {
                        if let Ok(len) = val_t.parse::<usize>() {
                            content_length = Some(len);
                        }
                    } else if key_t.eq_ignore_ascii_case("location") {
                        location = Some(val_t.to_string());
                    }
                }
            }
            let body_slice = &raw_resp[hdr_end + 4..];
            let body_bytes = if is_chunked {
                decode_chunked_body(body_slice, 32 * 1024 * 1024)?
            } else if let Some(cl) = content_length {
                if cl > 32 * 1024 * 1024 {
                    return Err("HTTP response exceeded 32 MB limit".to_string());
                }
                if body_slice.len() < cl {
                    return Err("Truncated HTTP response body".to_string());
                }
                body_slice[..cl].to_vec()
            } else {
                if !clean_eof {
                    return Err("HTTPS response truncated before TLS close_notify".to_string());
                }
                if body_slice.len() > 32 * 1024 * 1024 {
                    return Err("HTTP response exceeded 32 MB limit".to_string());
                }
                body_slice.to_vec()
            };
            let body_str = String::from_utf8_lossy(&body_bytes).to_string();
            Ok((status, location, body_str, resp_headers))
        }
    }
}
