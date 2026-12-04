use crate::model::{AccountQuota, ApiError};
use chrono::Utc;
use futures_util::StreamExt;
use serde_json::Value;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const READY_PROBE_TTL: Duration = Duration::from_secs(300);
const UNAVAILABLE_PROBE_TTL: Duration = Duration::from_secs(600);

#[derive(Clone, Debug, PartialEq, Eq)]
enum ProbeEntry {
    Ready {
        pid: u32,
        ports: Vec<u16>,
        token: String,
        cached_at: Instant,
    },
    Unavailable {
        pid: u32,
        cached_at: Instant,
    },
}

#[derive(Debug, PartialEq, Eq)]
enum CacheLookup {
    HitReady(Vec<u16>, String),
    HitUnavailable,
    Miss,
}

fn lookup_probe_cache(
    entry: Option<&ProbeEntry>,
    now: Instant,
    is_alive: impl Fn(u32) -> bool,
    current_pid: impl FnOnce() -> Option<u32>,
) -> CacheLookup {
    match entry {
        Some(ProbeEntry::Ready {
            pid,
            ports,
            token,
            cached_at,
        }) if now.saturating_duration_since(*cached_at) < READY_PROBE_TTL && is_alive(*pid) => {
            CacheLookup::HitReady(ports.clone(), token.clone())
        }
        Some(ProbeEntry::Unavailable { pid, cached_at })
            if now.saturating_duration_since(*cached_at) < UNAVAILABLE_PROBE_TTL
                && is_alive(*pid)
                && current_pid() == Some(*pid) =>
        {
            CacheLookup::HitUnavailable
        }
        _ => CacheLookup::Miss,
    }
}

fn next_probe_entry_on_failure(pid: u32, saw_mismatch: bool, now: Instant) -> Option<ProbeEntry> {
    if saw_mismatch {
        None
    } else {
        Some(ProbeEntry::Unavailable {
            pid,
            cached_at: now,
        })
    }
}

static PROBE_CACHE: Mutex<Option<ProbeEntry>> = Mutex::new(None);

#[cfg(windows)]
pub async fn fetch_quota(
    hud_account_id: &str,
    credentials: &super::cockpit::Credentials,
    identity_client: &reqwest::Client,
) -> Result<AccountQuota, ApiError> {
    let expected_email = credentials.account_email.as_deref().unwrap_or("");
    let (pid, ports, token) = probe_ports_and_token()
        .ok_or_else(|| ApiError::new("NOT_RUNNING", "本地 Language Server 未运行"))?;

    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(800))
        .build()
        .map_err(|_| ApiError::new("LOCAL_CLIENT_FAILED", "创建本地请求客户端失败"))?;

    // Only resolve a stale/alias email after a live server reports a different identity.
    // Keep the result within this fetch: never reuse it across credentials or login switches.
    let mut canonical_email = None;
    let mut saw_mismatch = false;
    for port in ports {
        match fetch_verified(&client, port, &token, expected_email, hud_account_id).await {
            Ok(quota) => return Ok(quota),
            Err(error) if error.code == "LOCAL_ACCOUNT_MISMATCH" => {
                saw_mismatch = true;
                let resolved = match &canonical_email {
                    Some(result) => result,
                    None => canonical_email.insert(
                        google_account_email(identity_client, &credentials.access_token).await,
                    ),
                };
                if let Ok(email) = resolved {
                    if !email.eq_ignore_ascii_case(expected_email.trim()) {
                        if let Ok(quota) =
                            fetch_verified(&client, port, &token, email, hud_account_id).await
                        {
                            return Ok(quota);
                        }
                    }
                }
            }
            Err(_) => {}
        }
    }

    // Cache non-mismatch failures as unavailable for 10 minutes while the PID stays alive so
    // v2.34+ servers that block local RPC or hide CSRF tokens do not repeatedly probe memory.
    if let Ok(mut guard) = PROBE_CACHE.lock() {
        if let Some(entry) = next_probe_entry_on_failure(pid, saw_mismatch, Instant::now()) {
            *guard = Some(entry);
        }
    }

    Err(ApiError::new(
        "LOCAL_SERVER_ERROR",
        "本地 Language Server 未能返回额度",
    ))
}

#[cfg(not(windows))]
pub async fn fetch_quota(
    _hud_account_id: &str,
    _credentials: &super::cockpit::Credentials,
    _identity_client: &reqwest::Client,
) -> Result<AccountQuota, ApiError> {
    Err(ApiError::new("NOT_SUPPORTED", "非 Windows 平台"))
}

fn identity_error() -> ApiError {
    ApiError::new(
        "LOCAL_IDENTITY_UNVERIFIED",
        "无法确认本地服务属于该账号，改用账号凭据查询",
    )
}
fn account_mismatch() -> ApiError {
    ApiError::new("LOCAL_ACCOUNT_MISMATCH", "本地账号邮箱与保存的账号信息不同")
}

fn verified_google_email(value: &Value) -> Result<String, ApiError> {
    // The subject is Google's stable account identifier. Local GetUserStatus does not
    // expose it, so bridge this authenticated credential to its current verified email.
    let subject = value.get("sub").and_then(Value::as_str);
    if !subject.is_some_and(|s| !s.is_empty() && s.len() <= 255)
        || value.get("email_verified").and_then(Value::as_bool) != Some(true)
    {
        return Err(identity_error());
    }
    value
        .get("email")
        .and_then(Value::as_str)
        .filter(|email| valid_email(email))
        .map(|email| email.trim().to_owned())
        .ok_or_else(identity_error)
}

// The caller's remote client disables redirects. Credentials go only to Google's
// fixed UserInfo endpoint, never to a URL supplied by a local server or account file.
async fn google_account_email(client: &reqwest::Client, access_token: &str) -> Result<String, ApiError> {
    let mut auth = reqwest::header::HeaderValue::from_str(&format!("Bearer {access_token}"))
        .map_err(|_| identity_error())?;
    auth.set_sensitive(true);
    let response = client
        .get("https://openidconnect.googleapis.com/v1/userinfo")
        .header(reqwest::header::AUTHORIZATION, auth)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|_| identity_error())?;
    if !response.status().is_success() {
        return Err(identity_error());
    }
    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| identity_error())?;
        if bytes.len().saturating_add(chunk.len()) > 64 * 1024 {
            return Err(identity_error());
        }
        bytes.extend_from_slice(&chunk);
    }
    verified_google_email(&serde_json::from_slice(&bytes).map_err(|_| identity_error())?)
}
fn valid_email(email: &str) -> bool {
    let email = email.trim();
    email.len() <= 320
        && email
            .split_once('@')
            .is_some_and(|(a, b)| !a.is_empty() && !b.is_empty())
        && !email.chars().any(char::is_whitespace)
}
fn matches_identity(status: &Value, expected: &str) -> bool {
    valid_email(expected)
        && ["/userStatus/email", "/response/userStatus/email"]
            .iter()
            .any(|path| {
                status
                    .pointer(path)
                    .and_then(Value::as_str)
                    .is_some_and(|email| {
                        valid_email(email) && email.trim().eq_ignore_ascii_case(expected.trim())
                    })
            })
}
async fn local_rpc(
    client: &reqwest::Client,
    port: u16,
    token: &str,
    method: &str,
) -> Result<Value, ApiError> {
    let mut csrf = reqwest::header::HeaderValue::from_str(token).map_err(|_| identity_error())?;
    csrf.set_sensitive(true);
    let response = client
        .post(format!(
            "http://127.0.0.1:{port}/exa.language_server_pb.LanguageServerService/{method}"
        ))
        .header("Content-Type", "application/json")
        .header("Connect-Protocol-Version", "1")
        .header("x-codeium-csrf-token", csrf)
        .body("{}")
        .send()
        .await
        .map_err(|_| identity_error())?;
    if !response.status().is_success() {
        return Err(identity_error());
    }
    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| identity_error())?;
        if bytes.len().saturating_add(chunk.len()) > 1024 * 1024 {
            return Err(identity_error());
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| identity_error())
}
async fn fetch_verified(
    client: &reqwest::Client,
    port: u16,
    token: &str,
    expected: &str,
    id: &str,
) -> Result<AccountQuota, ApiError> {
    // Verify on every request, never cache identity with the process/port cache.
    let before = local_rpc(client, port, token, "GetUserStatus").await?;
    if !matches_identity(&before, expected) {
        return Err(account_mismatch());
    }
    let value = local_rpc(client, port, token, "RetrieveUserQuotaSummary").await?;
    let after = local_rpc(client, port, token, "GetUserStatus").await?;
    if !matches_identity(&after, expected) {
        return Err(account_mismatch());
    }
    super::providers::parse(&value, "antigravity", id, Utc::now())
}

#[cfg(windows)]
fn probe_ports_and_token() -> Option<(u32, Vec<u16>, String)> {
    let now = Instant::now();
    // 1. Check in-memory cache first (ready for 5m, unavailable negative cache for 10m).
    if let Ok(guard) = PROBE_CACHE.lock() {
        match lookup_probe_cache(guard.as_ref(), now, is_process_alive, find_language_server_pid) {
            CacheLookup::HitReady(ports, token) => {
                if let Some(ProbeEntry::Ready { pid, .. }) = guard.as_ref() {
                    return Some((*pid, ports, token));
                }
            }
            CacheLookup::HitUnavailable => return None,
            CacheLookup::Miss => {}
        }
    }

    // 2. Discover pid and token via fast, zero-subprocesses Win32 APIs (< 2ms)
    let pid = find_language_server_pid()?;
    let token = read_csrf_token(pid).filter(|t| !t.is_empty());
    let ports = if token.is_some() {
        get_listening_ports(pid)
    } else {
        Vec::new()
    };
    let Some(token) = token.filter(|_| !ports.is_empty()) else {
        if let Ok(mut guard) = PROBE_CACHE.lock() {
            *guard = Some(ProbeEntry::Unavailable {
                pid,
                cached_at: Instant::now(),
            });
        }
        return None;
    };

    if let Ok(mut guard) = PROBE_CACHE.lock() {
        *guard = Some(ProbeEntry::Ready {
            pid,
            ports: ports.clone(),
            token: token.clone(),
            cached_at: Instant::now(),
        });
    }

    Some((pid, ports, token))
}

#[cfg(windows)]
#[repr(C)]
struct ProcessEntry32W {
    dw_size: u32,
    cnt_usage: u32,
    th32_process_id: u32,
    th32_default_heap_id: usize,
    th32_module_id: u32,
    cnt_threads: u32,
    th32_parent_process_id: u32,
    pc_pri_class_base: i32,
    dw_flags: u32,
    sz_exe_file: [u16; 260],
}

#[cfg(windows)]
#[repr(C)]
struct ProcessBasicInformation {
    exit_status: i32,
    reserved1: u32,
    peb_base_address: usize,
    affinity_mask: usize,
    base_priority: i32,
    reserved2: u32,
    unique_process_id: usize,
    inherited_from_unique_process_id: usize,
}

#[cfg(windows)]
#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    padding: u32,
    buffer: usize,
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> *mut std::ffi::c_void;
    fn Process32FirstW(h_snapshot: *mut std::ffi::c_void, lppe: *mut ProcessEntry32W) -> i32;
    fn Process32NextW(h_snapshot: *mut std::ffi::c_void, lppe: *mut ProcessEntry32W) -> i32;
    fn CloseHandle(h_object: *mut std::ffi::c_void) -> i32;
    fn OpenProcess(
        dw_desired_access: u32,
        b_inherit_handle: i32,
        dw_process_id: u32,
    ) -> *mut std::ffi::c_void;
    fn ReadProcessMemory(
        h_process: *mut std::ffi::c_void,
        lp_base_address: *const std::ffi::c_void,
        lp_buffer: *mut std::ffi::c_void,
        n_size: usize,
        lp_number_of_bytes_read: *mut usize,
    ) -> i32;
    fn GetExitCodeProcess(h_process: *mut std::ffi::c_void, lp_exit_code: *mut u32) -> i32;
}

#[cfg(windows)]
#[link(name = "ntdll")]
extern "system" {
    fn NtQueryInformationProcess(
        process_handle: *mut std::ffi::c_void,
        process_information_class: u32,
        process_information: *mut std::ffi::c_void,
        process_information_length: u32,
        return_length: *mut u32,
    ) -> i32;
}

#[cfg(windows)]
#[link(name = "iphlpapi")]
extern "system" {
    fn GetExtendedTcpTable(
        p_tcp_table: *mut std::ffi::c_void,
        pdw_size: *mut u32,
        b_order: i32,
        ul_af: u32,
        table_class: u32,
        reserved: u32,
    ) -> u32;
}

#[cfg(windows)]
fn is_process_alive(pid: u32) -> bool {
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut exit_code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut exit_code);
        CloseHandle(handle);
        ok != 0 && exit_code == 259 /* STILL_ACTIVE */
    }
}

#[cfg(windows)]
fn find_language_server_pid() -> Option<u32> {
    const TH32CS_SNAPPROCESS: u32 = 0x00000002;
    let target_name = "language_server.exe";

    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot.is_null() || snapshot as isize == -1 {
            return None;
        }

        let mut entry = ProcessEntry32W {
            dw_size: std::mem::size_of::<ProcessEntry32W>() as u32,
            cnt_usage: 0,
            th32_process_id: 0,
            th32_default_heap_id: 0,
            th32_module_id: 0,
            cnt_threads: 0,
            th32_parent_process_id: 0,
            pc_pri_class_base: 0,
            dw_flags: 0,
            sz_exe_file: [0; 260],
        };

        let mut found = None;
        if Process32FirstW(snapshot, &mut entry) != 0 {
            loop {
                let name = String::from_utf16_lossy(&entry.sz_exe_file);
                let trimmed = name.trim_matches('\0');
                if trimmed.eq_ignore_ascii_case(target_name) {
                    found = Some(entry.th32_process_id);
                    break;
                }
                if Process32NextW(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }

        CloseHandle(snapshot);
        found
    }
}

#[cfg(windows)]
fn read_csrf_token(pid: u32) -> Option<String> {
    const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
    const PROCESS_VM_READ: u32 = 0x0010;

    unsafe {
        let process = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid);
        if process.is_null() {
            return None;
        }

        let mut pbi = std::mem::zeroed::<ProcessBasicInformation>();
        let mut ret_len: u32 = 0;
        let status = NtQueryInformationProcess(
            process,
            0, // ProcessBasicInformation
            &mut pbi as *mut _ as *mut std::ffi::c_void,
            std::mem::size_of::<ProcessBasicInformation>() as u32,
            &mut ret_len,
        );

        if status != 0 || pbi.peb_base_address == 0 {
            CloseHandle(process);
            return None;
        }

        // On 64-bit Windows, ProcessParameters pointer is at PEB + 0x20
        let mut params_ptr: usize = 0;
        let mut bytes_read: usize = 0;
        if ReadProcessMemory(
            process,
            (pbi.peb_base_address + 0x20) as *const std::ffi::c_void,
            &mut params_ptr as *mut _ as *mut std::ffi::c_void,
            8,
            &mut bytes_read,
        ) == 0
            || params_ptr == 0
        {
            CloseHandle(process);
            return None;
        }

        // CommandLine (UNICODE_STRING) is at ProcessParameters + 0x70
        let mut cmd_str = std::mem::zeroed::<UnicodeString>();
        if ReadProcessMemory(
            process,
            (params_ptr + 0x70) as *const std::ffi::c_void,
            &mut cmd_str as *mut _ as *mut std::ffi::c_void,
            std::mem::size_of::<UnicodeString>(),
            &mut bytes_read,
        ) == 0
            || cmd_str.buffer == 0
            || cmd_str.length == 0
        {
            CloseHandle(process);
            return None;
        }

        let char_count = (cmd_str.length / 2) as usize;
        let mut buf = vec![0u16; char_count];
        if ReadProcessMemory(
            process,
            cmd_str.buffer as *const std::ffi::c_void,
            buf.as_mut_ptr() as *mut std::ffi::c_void,
            cmd_str.length as usize,
            &mut bytes_read,
        ) == 0
        {
            CloseHandle(process);
            return None;
        }

        CloseHandle(process);

        let cmdline = String::from_utf16_lossy(&buf);
        extract_csrf_token_from_cmdline(&cmdline)
    }
}

fn extract_csrf_token_from_cmdline(cmdline: &str) -> Option<String> {
    let key = "--csrf_token";
    let pos = cmdline.find(key)?;
    let after = &cmdline[pos + key.len()..];
    let token = after
        .trim_start_matches(|c: char| c.is_whitespace() || c == '=')
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_matches(|c: char| c == '"' || c == '\'');
    (!token.is_empty()).then(|| token.to_string())
}

#[cfg(windows)]
fn get_listening_ports(pid: u32) -> Vec<u16> {
    const AF_INET: u32 = 2;
    const TCP_TABLE_OWNER_PID_LISTENER: u32 = 3;

    let mut size: u32 = 0;
    unsafe {
        GetExtendedTcpTable(
            std::ptr::null_mut(),
            &mut size,
            1,
            AF_INET,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        );
    }
    if size == 0 {
        return vec![];
    }

    let mut buf = vec![0u8; size as usize];
    let ret = unsafe {
        GetExtendedTcpTable(
            buf.as_mut_ptr() as *mut std::ffi::c_void,
            &mut size,
            1,
            AF_INET,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        )
    };
    if ret != 0 || buf.len() < 4 {
        return vec![];
    }

    let num_entries = u32::from_ne_bytes(buf[0..4].try_into().unwrap_or([0; 4])) as usize;
    let mut ports = Vec::new();
    let mut offset = 4;
    for _ in 0..num_entries {
        if offset + 24 > buf.len() {
            break;
        }
        let row_pid =
            u32::from_ne_bytes(buf[offset + 20..offset + 24].try_into().unwrap_or([0; 4]));
        if row_pid == pid {
            let raw_port =
                u32::from_ne_bytes(buf[offset + 8..offset + 12].try_into().unwrap_or([0; 4]));
            let port = u16::from_be((raw_port & 0xffff) as u16);
            ports.push(port);
        }
        offset += 24;
    }

    ports.sort_by(|a, b| b.cmp(a));
    ports
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_identity_requires_verified_google_email_and_subject() {
        let verified = serde_json::json!({"sub":"stable-google-subject", "email":"current@example.test", "email_verified":true});
        let email = verified_google_email(&verified).unwrap();
        assert!(matches_identity(&serde_json::json!({"userStatus":{"email":"current@example.test"}}), &email));
        assert!(!matches_identity(&serde_json::json!({"userStatus":{"email":"other@example.test"}}), &email));
        for invalid in [
            serde_json::json!({"email":"current@example.test", "email_verified":true}),
            serde_json::json!({"sub":"", "email":"current@example.test", "email_verified":true}),
            serde_json::json!({"sub":"stable", "email":"current@example.test", "email_verified":false}),
            serde_json::json!({"sub":"stable", "email":"current@example.test"}),
            serde_json::json!({"sub":"stable", "email":"display-alias", "email_verified":true}),
        ] {
            assert!(verified_google_email(&invalid).is_err());
        }
    }

    #[test]
    fn identity_requires_exact_account_email_not_display_name() {
        let status = serde_json::json!({"userStatus":{"email":"Alice@example.test"}});
        assert!(matches_identity(&status, " alice@example.test "));
        assert!(!matches_identity(&status, "bob@example.test"));
        assert!(!matches_identity(&status, ""));
        assert!(!matches_identity(
            &serde_json::json!({"userStatus":{"name":"alice@example.test"}}),
            "alice@example.test"
        ));
    }

    #[test]
    fn csrf_token_extraction_supports_space_and_equals_separators() {
        assert_eq!(
            extract_csrf_token_from_cmdline("language_server.exe --csrf_token abc-123 --port 1234"),
            Some("abc-123".into())
        );
        assert_eq!(
            extract_csrf_token_from_cmdline("language_server.exe --csrf_token=\"def-456\" --port 1234"),
            Some("def-456".into())
        );
        assert_eq!(
            extract_csrf_token_from_cmdline("language_server.exe --port 1234"),
            None
        );
    }

    #[tokio::test]
    async fn verified_fetch_rejects_wrong_missing_and_switched_identity() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        for (before, after, expected_ok) in [
            ("a@example.test", "a@example.test", true),
            ("b@example.test", "b@example.test", false),
            ("", "", false),
            ("a@example.test", "b@example.test", false),
        ] {
            let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = server.local_addr().unwrap().port();
            let task = tokio::spawn(async move {
                let mut replies = vec![(
                    "GetUserStatus",
                    serde_json::json!({"userStatus":{"email":before}}),
                )];
                if before == "a@example.test" {
                    replies.push(("RetrieveUserQuotaSummary", serde_json::json!({"response":{"groups":[{"buckets":[{"bucketId":"gemini-weekly","remainingFraction":0.6}]}]}})));
                    replies.push((
                        "GetUserStatus",
                        serde_json::json!({"userStatus":{"email":after}}),
                    ));
                }
                for (method, body) in replies {
                    let (mut socket, _) = server.accept().await.unwrap();
                    let mut request = vec![0; 4096];
                    let len = socket.read(&mut request).await.unwrap();
                    assert!(String::from_utf8_lossy(&request[..len]).contains(method));
                    let body = body.to_string();
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(reply.as_bytes()).await.unwrap();
                }
            });
            let client = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap();
            let result =
                fetch_verified(&client, port, "synthetic-csrf", "a@example.test", "hud-a").await;
            assert_eq!(result.is_ok(), expected_ok);
            if let Ok(quota) = result {
                assert_eq!(quota.account_id, "hud-a");
            }
            task.await.unwrap();
        }
    }

    #[test]
    fn negative_probe_cache_respects_ttl_pid_and_account_mismatch() {
        let now = Instant::now();
        let unavail = ProbeEntry::Unavailable {
            pid: 42,
            cached_at: now,
        };
        assert_eq!(
            lookup_probe_cache(Some(&unavail), now + Duration::from_secs(599), |p| p == 42, || Some(42)),
            CacheLookup::HitUnavailable
        );
        // Expired after 10 minutes -> miss
        assert_eq!(
            lookup_probe_cache(Some(&unavail), now + Duration::from_secs(600), |p| p == 42, || Some(42)),
            CacheLookup::Miss
        );
        // Process exited or PID changed -> miss
        assert_eq!(
            lookup_probe_cache(Some(&unavail), now + Duration::from_secs(10), |_| false, || Some(42)),
            CacheLookup::Miss
        );
        assert_eq!(
            lookup_probe_cache(Some(&unavail), now + Duration::from_secs(10), |_| true, || Some(99)),
            CacheLookup::Miss
        );
        // Non-mismatch failure records Unavailable; mismatch does not
        assert_eq!(
            next_probe_entry_on_failure(42, false, now),
            Some(ProbeEntry::Unavailable {
                pid: 42,
                cached_at: now
            })
        );
        assert_eq!(next_probe_entry_on_failure(42, true, now), None);
    }
}
