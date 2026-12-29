use crate::collector::Service;
use crate::util;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

static TOKEN: OnceLock<String> = OnceLock::new();
static ACTIVE_CONNS: AtomicUsize = AtomicUsize::new(0);
const MAX_CONNS: usize = 64;

struct ConnGuard;
impl Drop for ConnGuard {
    fn drop(&mut self) {
        ACTIVE_CONNS.fetch_sub(1, Ordering::Relaxed);
    }
}

fn make_token() -> String {
    let mut buf = [0u8; 16];
    let ok = unsafe {
        crate::win::BCryptGenRandom(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32, 0x2)
    } == 0;
    if ok {
        return buf.iter().map(|b| format!("{:02x}", b)).collect();
    }
    // 极端情况下系统 CSPRNG 不可用时的退路
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let pid = unsafe { crate::win::GetCurrentProcessId() } as u64;
    let stack_addr = &nanos as *const u64 as u64;
    let mut seed = nanos ^ pid.rotate_left(17) ^ stack_addr.rotate_left(33) ^ 0x9E37_79B9_7F4A_7C15;
    let mut out = String::with_capacity(32);
    for _ in 0..2 {
        seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        out.push_str(&format!("{:016x}", z));
    }
    out
}

fn token_ok(given: Option<&str>) -> bool {
    let expected = TOKEN.get().map(|s| s.as_bytes()).unwrap_or(&[]);
    let Some(g) = given else { return false };
    let g = g.trim().as_bytes();
    if expected.is_empty() || g.len() != expected.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..g.len() {
        diff |= g[i] ^ expected[i];
    }
    diff == 0
}

pub fn start(service: Arc<Service>, preferred: u16) -> (String, u16) {
    let token = make_token();
    let _ = TOKEN.set(token.clone());
    // 令牌写入数据目录，仅供本机脚本/工具读取（浏览器页面无法读取本地文件）
    let dir = util::data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join("api.token"), &token);
    let mut bound = None;
    for port in preferred..preferred.saturating_add(20) {
        if let Ok(l) = TcpListener::bind(("127.0.0.1", port)) {
            bound = Some((l, port));
            break;
        }
    }
    let Some((listener, port)) = bound else {
        util::log("api bind failed: no free port");
        return (token, preferred);
    };
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            if ACTIVE_CONNS.load(Ordering::Relaxed) >= MAX_CONNS {
                drop(stream);
                continue;
            }
            ACTIVE_CONNS.fetch_add(1, Ordering::Relaxed);
            let svc = service.clone();
            if std::thread::Builder::new()
                .spawn(move || {
                    let _guard = ConnGuard;
                    handle(svc, stream);
                })
                .is_err()
            {
                ACTIVE_CONNS.fetch_sub(1, Ordering::Relaxed);
            }
        }
    });
    (token, port)
}

fn quote_query(v: &str) -> String {
    v.replace("%20", " ").replace('+', " ")
}

fn handle(svc: Arc<Service>, mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut buf = [0u8; 4096];
    let Ok(n) = stream.read(&mut buf) else { return };
    if n == 0 {
        return;
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let mut lines = req.lines();
    let first = lines.next().unwrap_or("");
    let parts: Vec<&str> = first.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[0];
    let target = parts[1];
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut content_len = 0usize;
    let mut given_token: Option<&str> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("x-tm-token") {
                given_token = Some(v.trim());
            }
        }
    }
    // 所有接口都必须携带本机令牌：阻止网页跨站请求/本地其他用户随意清空或读取统计
    if !token_ok(given_token) {
        respond(&mut stream, 401, "{\"error\":\"unauthorized\"}");
        return;
    }
    if method == "POST" {
        if content_len > 0 && content_len < 1024 {
            let mut extra = vec![0u8; content_len];
            let _ = stream.read_exact(&mut extra);
        }
        if path == "/api/clear" {
            let body = svc.clear().to_string();
            respond(&mut stream, 200, &body);
            return;
        }
        respond(&mut stream, 404, "{\"error\":\"not found\"}");
        return;
    }

    let mut params: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for kv in query.split('&') {
        if let Some((k, v)) = kv.split_once('=') {
            params.insert(k, v);
        }
    }

    let body = match path {
        "/api/health" => serde_json::json!({"ok": true, "time": util::now_ts()}).to_string(),
        "/api/realtime" => serde_json::to_string(&svc.collector.snapshot()).unwrap_or_else(|_| "{}".into()),
        "/api/daily" => {
            let days = params
                .get("days")
                .and_then(|v| quote_query(v).parse::<i64>().ok())
                .unwrap_or(30);
            svc.daily(days).to_string()
        }
        "/api/history" => {
            let by = params.get("by").copied().unwrap_or("day");
            let limit = params
                .get("limit")
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(365);
            match svc.history(by, limit) {
                Ok(v) => v.to_string(),
                Err(_) => {
                    respond(&mut stream, 400, "{\"error\":\"invalid period\"}");
                    return;
                }
            }
        }
        "/api/pause" | "/api/toggle_pause" => {
            let paused = svc.collector.toggle_pause();
            serde_json::json!({"paused": paused}).to_string()
        }
        _ => {
            respond(&mut stream, 404, "{\"error\":\"not found\"}");
            return;
        }
    };
    respond(&mut stream, 200, &body);
}

fn respond(stream: &mut TcpStream, code: u16, body: &str) {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        _ => "OK",
    };
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        code,
        reason,
        body.as_bytes().len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body.as_bytes());
}