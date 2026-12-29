use crate::win::*;
use std::fs;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

pub const C_BG: u32 = rgb(243, 245, 249);
pub const C_CARD: u32 = rgb(255, 255, 255);
pub const C_BORDER: u32 = rgb(224, 229, 236);
pub const C_TEXT: u32 = rgb(30, 41, 59);
pub const C_SUB: u32 = rgb(100, 116, 139);
pub const C_BLUE: u32 = rgb(37, 99, 235);
pub const C_BLUE_SOFT: u32 = rgb(219, 234, 254);
pub const C_GREEN: u32 = rgb(22, 163, 74);
pub const C_RED: u32 = rgb(220, 38, 38);
pub const C_ORANGE: u32 = rgb(234, 88, 12);

pub const fn rgb(r: u32, g: u32, b: u32) -> u32 {
    r | (g << 8) | (b << 16)
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

pub fn now_ts() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn now_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn local_now() -> SYSTEMTIME {
    let mut st = SYSTEMTIME {
        wYear: 0,
        wMonth: 0,
        wDayOfWeek: 0,
        wDay: 0,
        wHour: 0,
        wMinute: 0,
        wSecond: 0,
        wMilliseconds: 0,
    };
    unsafe { GetLocalTime(&mut st) };
    st
}

pub fn local_date() -> String {
    let st = local_now();
    format!("{:04}-{:02}-{:02}", st.wYear, st.wMonth, st.wDay)
}

pub fn local_time_string() -> String {
    let st = local_now();
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    )
}

pub fn data_dir() -> PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let base = std::env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."));
        let dir = base.join("TrafficMonitor").join("data");
        let _ = fs::create_dir_all(&dir);
        dir
    })
    .clone()
}

pub fn log(msg: &str) {
    let path = data_dir().join("rust-agent.log");
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        use std::io::Write;
        let _ = writeln!(f, "{} {}", local_time_string(), msg);
    }
}

fn settings_path() -> PathBuf {
    data_dir().join("settings.json")
}

/// 读取文件搜索开关状态，默认开启
pub fn load_search_enabled() -> bool {
    let path = settings_path();
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("search_enabled").and_then(|b| b.as_bool()))
        .unwrap_or(true)
}

pub fn save_search_enabled(enabled: bool) {
    let path = settings_path();
    let mut v = fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    if let Some(obj) = v.as_object_mut() {
        obj.insert(
            "search_enabled".to_string(),
            serde_json::Value::Bool(enabled),
        );
    }
    if let Ok(s) = serde_json::to_string_pretty(&v) {
        let _ = fs::write(path, s);
    }
}

/// 读取截图快捷键（修饰键位掩码, 虚拟键码），默认 F1
pub fn load_screenshot_hotkey() -> (u32, u32) {
    let path = settings_path();
    let v = fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
    let mods = v
        .as_ref()
        .and_then(|x| x.get("screenshot_hotkey_mods").and_then(|n| n.as_u64()))
        .map(|n| (n as u32) & (MOD_ALT | MOD_CONTROL | MOD_SHIFT | MOD_WIN))
        .unwrap_or(0);
    let vk = v
        .as_ref()
        .and_then(|x| x.get("screenshot_hotkey_vk").and_then(|n| n.as_u64()))
        .map(|n| n as u32)
        .filter(|&k| (1..=254).contains(&k))
        .unwrap_or(VK_F1);
    (mods, vk)
}

pub fn save_screenshot_hotkey(mods: u32, vk: u32) {
    let path = settings_path();
    let mut v = fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    if let Some(obj) = v.as_object_mut() {
        obj.insert(
            "screenshot_hotkey_mods".to_string(),
            serde_json::json!(mods),
        );
        obj.insert("screenshot_hotkey_vk".to_string(), serde_json::json!(vk));
    }
    if let Ok(s) = serde_json::to_string_pretty(&v) {
        let _ = fs::write(path, s);
    }
}


pub fn is_admin() -> bool {
    unsafe { IsUserAnAdmin() != 0 }
}

pub fn fmt_bytes(value: f64, digits: usize, none_text: &str) -> String {
    if !value.is_finite() {
        return none_text.to_string();
    }
    let mut n = value.max(0.0);
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut unit = 0;
    while n >= 1024.0 && unit < units.len() - 1 {
        n /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} B", n.round() as i64)
    } else {
        format!("{:.*} {}", digits, n, units[unit])
    }
}

pub fn fmt_bytes_u(value: u64) -> String {
    fmt_bytes(value as f64, 2, "0 B")
}

pub fn fmt_speed(value: f64) -> String {
    format!("{}/s", fmt_bytes(value, 1, "0 B"))
}

pub fn fmt_speed_compact(value: f64) -> String {
    let mut n = value.max(0.0);
    let units = ["B/s", "K/s", "M/s", "G/s"];
    let mut i = 0;
    while n >= 1024.0 && i < units.len() - 1 {
        n /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{} B/s", n.round() as i64)
    } else if n >= 100.0 {
        format!("{:.0} {}", n, units[i])
    } else if n >= 10.0 {
        format!("{:.1} {}", n, units[i])
    } else {
        format!("{:.2} {}", n, units[i])
    }
}

pub struct CpuMem {
    prev_idle: u64,
    prev_kernel: u64,
    prev_user: u64,
    pub cpu: u32,
}

fn ft_to_u64(ft: &FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64
}

impl CpuMem {
    pub fn new() -> Self {
        let mut s = Self {
            prev_idle: 0,
            prev_kernel: 0,
            prev_user: 0,
            cpu: 0,
        };
        s.sample();
        s
    }
    pub fn sample(&mut self) {
        let mut idle = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        unsafe {
            GetSystemTimes(&mut idle, &mut kernel, &mut user);
        }
        let (i, k, u) = (ft_to_u64(&idle), ft_to_u64(&kernel), ft_to_u64(&user));
        if self.prev_kernel != 0 {
            let di = i.saturating_sub(self.prev_idle);
            let dk = k.saturating_sub(self.prev_kernel);
            let du = u.saturating_sub(self.prev_user);
            let total = dk + du;
            if total > 0 {
                let busy = total.saturating_sub(di);
                self.cpu = ((busy as f64) * 100.0 / (total as f64)).round() as u32;
            }
        }
        self.prev_idle = i;
        self.prev_kernel = k;
        self.prev_user = u;
    }
    pub fn mem(&self) -> (u32, f64, f64) {
        let mut m = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            dwMemoryLoad: 0,
            ullTotalPhys: 0,
            ullAvailPhys: 0,
            ullTotalPageFile: 0,
            ullAvailPageFile: 0,
            ullTotalVirtual: 0,
            ullAvailVirtual: 0,
            ullAvailExtendedVirtual: 0,
        };
        unsafe {
            GlobalMemoryStatusEx(&mut m);
        }
        let total = m.ullTotalPhys as f64 / 1024.0 / 1024.0 / 1024.0;
        let used = (m.ullTotalPhys.saturating_sub(m.ullAvailPhys)) as f64 / 1024.0 / 1024.0 / 1024.0;
        (m.dwMemoryLoad, used, total)
    }
}

pub fn make_font(size_px: i32, weight: i32) -> HFONT {
    let face = wide("Microsoft YaHei UI");
    unsafe {
        CreateFontW(
            -size_px,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            1,
            0,
            0,
            CLEARTYPE_QUALITY,
            0,
            face.as_ptr(),
        )
    }
}

pub fn draw_text(hdc: HDC, text: &str, mut rc: RECT, color: u32, format: u32) {
    let w = wide(text);
    unsafe {
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, color);
        DrawTextW(hdc, w.as_ptr(), -1, &mut rc, format);
    }
}

pub fn fill_rect(hdc: HDC, rc: RECT, color: u32) {
    unsafe {
        let b = CreateSolidBrush(color);
        FillRect(hdc, &rc, b);
        DeleteObject(b);
    }
}

pub fn round_rect(hdc: HDC, rc: RECT, color: u32, radius: i32) {
    unsafe {
        let b = CreateSolidBrush(color);
        let p = CreatePen(PS_SOLID, 1, color);
        let ob = SelectObject(hdc, b);
        let op = SelectObject(hdc, p);
        RoundRect(hdc, rc.left, rc.top, rc.right, rc.bottom, radius, radius);
        SelectObject(hdc, ob);
        SelectObject(hdc, op);
        DeleteObject(b);
        DeleteObject(p);
    }
}

pub fn stroke_round_rect(hdc: HDC, rc: RECT, fill: u32, border: u32, radius: i32) {
    unsafe {
        let b = CreateSolidBrush(fill);
        let p = CreatePen(PS_SOLID, 1, border);
        let ob = SelectObject(hdc, b);
        let op = SelectObject(hdc, p);
        RoundRect(hdc, rc.left, rc.top, rc.right, rc.bottom, radius, radius);
        SelectObject(hdc, ob);
        SelectObject(hdc, op);
        DeleteObject(b);
        DeleteObject(p);
    }
}

pub fn write_pid_file(pid: u32, port: u16) {
    let dir = data_dir();
    let _ = fs::write(dir.join("agent.pid"), pid.to_string());
    let _ = fs::write(dir.join("agent.port"), port.to_string());
}

pub fn cleanup_state() {
    let dir = data_dir();
    let _ = fs::remove_file(dir.join("agent.pid"));
    let _ = fs::remove_file(dir.join("agent.port"));
}

