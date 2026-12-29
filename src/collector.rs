use crate::db::{AppRow, DailyRow, HourRow, PeriodRow, TrafficDB};
use crate::etw;
use crate::util;
use crate::win::*;
use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

const SAMPLE_INTERVAL: f64 = 2.0;
const DB_INTERVAL: f64 = 15.0;
const ENDPOINT_INTERVAL: f64 = 1.0;

#[derive(Clone)]
pub struct ProcInfo {
    pub pid: u32,
    pub name: String,
    pub up_speed: Option<f64>,
    pub down_speed: Option<f64>,
    pub up_total: Option<u64>,
    pub down_total: Option<u64>,
    pub connections: usize,
}

impl Serialize for ProcInfo {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut st = s.serialize_struct("proc", 7)?;
        st.serialize_field("pid", &self.pid)?;
        st.serialize_field("name", &self.name)?;
        st.serialize_field("up_speed", &self.up_speed)?;
        st.serialize_field("down_speed", &self.down_speed)?;
        st.serialize_field("up_total", &self.up_total)?;
        st.serialize_field("down_total", &self.down_total)?;
        st.serialize_field("connections", &self.connections)?;
        st.end()
    }
}

#[derive(Clone, Serialize)]
pub struct Snapshot {
    pub ts: i64,
    pub admin: bool,
    pub mode: String,
    pub divert_error: String,
    pub paused: bool,
    pub uptime: u64,
    pub up_speed: f64,
    pub down_speed: f64,
    pub today_up: u64,
    pub today_down: u64,
    pub session_up: u64,
    pub session_down: u64,
    pub history: Vec<[i64; 3]>,
    pub processes: Vec<ProcInfo>,
}

struct Inner {
    paused: bool,
    up_speed: f64,
    down_speed: f64,
    total_up: u64,
    total_down: u64,
    history: VecDeque<(i64, u64, u64)>,
    procs: Vec<ProcInfo>,
    db_sys_up: u64,
    db_sys_down: u64,
    app_pending: HashMap<u32, (String, u64, u64)>,
    last_db_save: f64,
    pid_names: HashMap<u32, String>,
    proc_names: HashMap<u32, String>,
    pid_conns: HashMap<u32, usize>,
    pid_tot_up: HashMap<u32, u64>,
    pid_tot_down: HashMap<u32, u64>,
    last_endpoint_refresh: f64,
    etw_ok: bool,
    etw_error: String,
    etw_boot: u64,
    prev_etw: HashMap<u32, (u64, u64)>,
    etw_names: HashMap<u32, String>,
}

pub struct Collector {
    db: Arc<TrafficDB>,
    inner: Mutex<Inner>,
    running: Arc<AtomicBool>,
    admin: bool,
    start_time: f64,
    prev_sys: Mutex<HashMap<u32, (u64, u64)>>,
}

/// 复用缓冲区读取系统网卡计数器：按 ifIndex 返回每个接口的 (发送, 接收) 累计值
fn system_counters(buf: &mut Vec<u8>) -> HashMap<u32, (u64, u64)> {
    let mut out: HashMap<u32, (u64, u64)> = HashMap::new();
    let mut size: u32 = 0;
    unsafe {
        GetIfTable(std::ptr::null_mut(), &mut size, 0);
    }
    if size == 0 {
        return out;
    }
    let need = size as usize + 1024;
    if buf.len() < need {
        buf.resize(need, 0);
    }
    let mut sz = buf.len() as u32;
    let rc = unsafe { GetIfTable(buf.as_mut_ptr() as *mut MIB_IFTABLE, &mut sz, 0) };
    if rc != 0 {
        return out;
    }
    unsafe {
        let num = *(buf.as_ptr() as *const u32) as usize;
        let base = buf.as_ptr().add(4) as *const MIB_IFROW;
        for i in 0..num {
            let row = &*base.add(i);
            // IF_TYPE_SOFTWARE_LOOPBACK = 24，另外按名称兜底排除回环
            let name = util::from_wide(&row.wszName).to_lowercase();
            let descr_bytes = &row.bDescr[..(row.dwDescrLen as usize).min(256)];
            let descr = String::from_utf8_lossy(descr_bytes).to_lowercase();
            // 只统计真实物理/基础接口：排除回环、WAN Miniport、Wi-Fi Direct、VPN 隧道
            // 以及挂载在物理网卡上的 WFP/QoS/Filter 虚拟接口（它们会复制同一份计数器导致翻倍）
            let skip = row.dwType == 24
                || name.contains("loopback")
                || descr.contains("loopback")
                || descr.contains("wan miniport")
                || descr.contains("wi-fi direct")
                || descr.contains("filter")
                || descr.contains("packet scheduler")
                || descr.contains("virtual wifi")
                || descr.contains("native wifi")
                || descr.contains("tap-windows")
                || descr.contains("tunnel")
                || descr.contains("teredo")
                || descr.contains("6to4")
                || descr.contains("ip-https")
                || descr.contains("kernel debug")
                || descr.contains("pseudo");
            if skip {
                continue;
            }
            out.insert(row.dwIndex, (row.dwOutOctets as u64, row.dwInOctets as u64));
        }
    }
    out
}


pub(crate) fn friendly_name(exe: &str) -> String {
    let lower = exe.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    match stem {
        "chrome" => "Chrome".into(),
        "msedge" => "Microsoft Edge".into(),
        "firefox" => "Firefox".into(),
        "wechat" | "weixin" => "微信".into(),
        "qq" => "QQ".into(),
        "tim" => "TIM".into(),
        "explorer" => "资源管理器".into(),
        "svchost" => "Svchost".into(),
        "steam" => "Steam".into(),
        "code" => "VS Code".into(),
        "powershell" | "pwsh" => "PowerShell".into(),
        "windowsterminal" => "Windows Terminal".into(),
        "trafficmonitor" => "流量监控".into(),
        "python" | "pythonw" => "Python".into(),
        "java" => "Java".into(),
        "idea64" => "IntelliJ IDEA".into(),
        "cloudmusic" => "网易云音乐".into(),
        "bilibili" => "哔哩哔哩".into(),
        "telegram" => "Telegram".into(),
        "docker desktop" => "Docker Desktop".into(),
        "wps" => "WPS Office".into(),
        "wpscloudsvr" => "WPS 云服务".into(),
        "wpscenter" => "WPS 中心".into(),
        "wpsupdate" => "WPS 更新程序".into(),
        "updateself" => "WPS 更新程序".into(),
        "ksolaunch" => "WPS Office".into(),
        "wtoolex" => "WPS 组件".into(),
        "et" | "wpsmail" => "WPS 表格".into(),
        "wpp" => "WPS 演示".into(),
        "doubaowork" | "doubao" => "豆包".into(),
        "chrome_proxy" | "chrome_crashpad_handler" => "Chrome".into(),
        "msedgewebview2" => "Edge WebView2".into(),
        "steamwebhelper" => "Steam 网页助手".into(),
        "steamservice" => "Steam 服务".into(),
        "searchhost" => "Windows 搜索".into(),
        "taskhostw" => "Windows 任务主机".into(),
        "dwm" => "桌面窗口管理器".into(),
        "runtimebroker" => "运行时进程".into(),
        "startmenuexperiencehost" => "Windows 开始菜单".into(),
        "textinputhost" => "输入法进程".into(),
        "shellexperiencehost" => "Windows 外壳体验主机".into(),
        "applicationframehost" => "Windows 应用框架".into(),
        "ctfmon" => "输入法".into(),
        "conhost" => "控制台窗口主机".into(),
        "lsass" => "本地安全认证".into(),
        "services" => "系统服务".into(),
        "system" => "系统内核".into(),
        "wininit" => "Windows 初始化".into(),
        "spoolsv" => "打印后台处理程序".into(),
        "vpnagent" => "VPN 客户端".into(),
        "nvcontainer" => "NVIDIA 容器".into(),
        "nvidia web helper" => "NVIDIA 网页助手".into(),
        "bbservice" => "BB 服务".into(),
        _ => {
            if exe.is_empty() {
                "未知进程".into()
            } else {
                let trimmed = exe
                    .strip_suffix(".exe")
                    .or_else(|| exe.strip_suffix(".EXE"))
                    .unwrap_or(exe);
                trimmed.to_string()
            }
        }
    }
}

static APP_NAME_CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

fn wide_z(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

unsafe fn file_description(path: &str) -> Option<String> {
    let wpath = wide_z(path);
    let mut handle = 0u32;
    let size = GetFileVersionInfoSizeW(wpath.as_ptr(), &mut handle);
    if size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    if GetFileVersionInfoW(wpath.as_ptr(), 0, size, buf.as_mut_ptr() as *mut c_void) == 0 {
        return None;
    }
    let key = wide_z("\\VarFileInfo\\Translation");
    let mut ptr: *mut c_void = std::ptr::null_mut();
    let mut len = 0u32;
    if VerQueryValueW(buf.as_ptr() as *const c_void, key.as_ptr(), &mut ptr, &mut len) == 0
        || ptr.is_null()
        || len < 4
    {
        return None;
    }
    let n = (len as usize / 4).min(32);
    let words = std::slice::from_raw_parts(ptr as *const u16, n * 2);
    let mut pairs: Vec<(u16, u16)> = words.chunks_exact(2).map(|c| (c[0], c[1])).collect();
    pairs.sort_by_key(|&(lang, _)| {
        if lang == 0x0804 { 0 } else if lang == 0x0404 { 1 } else if (lang & 0x3ff) == 0x04 { 2 } else { 3 }
    });
    for (lang, cp) in pairs {
        let sub = format!("\\StringFileInfo\\{:04x}{:04x}\\FileDescription", lang, cp);
        let wsub = wide_z(&sub);
        let mut vptr: *mut c_void = std::ptr::null_mut();
        let mut vlen = 0u32;
        if VerQueryValueW(buf.as_ptr() as *const c_void, wsub.as_ptr(), &mut vptr, &mut vlen) != 0
            && !vptr.is_null()
            && vlen > 0
        {
            let slice = std::slice::from_raw_parts(vptr as *const u16, vlen as usize);
            let text = util::from_wide(slice).trim().to_string();
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

fn process_path(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(h);
        if ok == 0 || len == 0 {
            return None;
        }
        Some(util::from_wide(&buf[..len as usize]))
    }
}

/// 优先查可执行文件版本信息里的本地化文件说明（中文应用自动显示中文名），失败再用内置映射
pub(crate) fn friendly_name_from_path(path: &str) -> String {
    let base = path.rsplit('\\').next().unwrap_or(path);
    let key = base.to_ascii_lowercase();
    if let Some(cache) = APP_NAME_CACHE.get() {
        if let Ok(g) = cache.lock() {
            if let Some(v) = g.get(&key) {
                return v.clone();
            }
        }
    }
    let mapped = friendly_name(base);
    let stem = key.strip_suffix(".exe").unwrap_or(&key);
    let name = if mapped.to_ascii_lowercase() != stem {
        mapped
    } else {
        unsafe { file_description(path) }.unwrap_or(mapped)
    };
    let cache = APP_NAME_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut g) = cache.lock() {
        g.insert(key, name.clone());
    }
    name
}

fn app_name_for_pid(pid: u32, exe: &str) -> String {
    let key = exe.to_ascii_lowercase();
    if let Some(cache) = APP_NAME_CACHE.get() {
        if let Ok(g) = cache.lock() {
            if let Some(v) = g.get(&key) {
                return v.clone();
            }
        }
    }
    let path = process_path(pid).unwrap_or_else(|| exe.to_string());
    friendly_name_from_path(&path)
}

fn process_names() -> HashMap<u32, String> {
    let mut out = HashMap::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap == usize::MAX as *mut c_void {
            return out;
        }
        let mut pe: PROCESSENTRY32W = std::mem::zeroed();
        pe.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut pe) != 0 {
            loop {
                let exe = util::from_wide(&pe.szExeFile);
                out.insert(pe.th32ProcessID, app_name_for_pid(pe.th32ProcessID, &exe));
                if Process32NextW(snap, &mut pe) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    out
}

    struct EndpointData {
    conns: HashMap<u32, usize>,
    names: HashMap<u32, String>,
    all_names: HashMap<u32, String>,
}

fn push_conn(conns: &mut HashMap<u32, usize>, pids: &mut HashSet<u32>, pid: u32) {
    *conns.entry(pid).or_insert(0) += 1;
    pids.insert(pid);
}

fn collect_endpoints() -> EndpointData {
    let mut conns: HashMap<u32, usize> = HashMap::new();
    let mut pids: HashSet<u32> = HashSet::new();

    unsafe {
        // TCP IPv4
        let mut size: u32 = 0;
        GetExtendedTcpTable(std::ptr::null_mut(), &mut size, 0, AF_INET, TCP_TABLE_OWNER_PID_ALL, 0);
        if size > 0 {
            let mut buf = vec![0u8; size as usize + 1024];
            let mut sz = buf.len() as u32;
            if GetExtendedTcpTable(buf.as_mut_ptr() as *mut c_void, &mut sz, 0, AF_INET, TCP_TABLE_OWNER_PID_ALL, 0) == 0 {
                let num = *(buf.as_ptr() as *const u32) as usize;
                let rows = buf.as_ptr().add(4) as *const MIB_TCPROW_OWNER_PID;
                for i in 0..num {
                    let r = &*rows.add(i);
                    if r.dwOwningPid == 0 {
                        continue;
                    }
                    push_conn(&mut conns, &mut pids, r.dwOwningPid);
                }
            }
        }
        // UDP IPv4
        let mut size: u32 = 0;
        GetExtendedUdpTable(std::ptr::null_mut(), &mut size, 0, AF_INET, UDP_TABLE_OWNER_PID, 0);
        if size > 0 {
            let mut buf = vec![0u8; size as usize + 1024];
            let mut sz = buf.len() as u32;
            if GetExtendedUdpTable(buf.as_mut_ptr() as *mut c_void, &mut sz, 0, AF_INET, UDP_TABLE_OWNER_PID, 0) == 0 {
                let num = *(buf.as_ptr() as *const u32) as usize;
                let rows = buf.as_ptr().add(4) as *const MIB_UDPROW_OWNER_PID;
                for i in 0..num {
                    let r = &*rows.add(i);
                    if r.dwOwningPid == 0 {
                        continue;
                    }
                    push_conn(&mut conns, &mut pids, r.dwOwningPid);
                }
            }
        }
        // TCP IPv6
        let mut size: u32 = 0;
        GetExtendedTcpTable(std::ptr::null_mut(), &mut size, 0, AF_INET6, TCP_TABLE_OWNER_PID_ALL, 0);
        if size > 0 {
            let mut buf = vec![0u8; size as usize + 1024];
            let mut sz = buf.len() as u32;
            if GetExtendedTcpTable(buf.as_mut_ptr() as *mut c_void, &mut sz, 0, AF_INET6, TCP_TABLE_OWNER_PID_ALL, 0) == 0 {
                let num = *(buf.as_ptr() as *const u32) as usize;
                let rows = buf.as_ptr().add(4) as *const MIB_TCP6ROW_OWNER_PID;
                for i in 0..num {
                    let r = &*rows.add(i);
                    if r.dwOwningPid == 0 {
                        continue;
                    }
                    push_conn(&mut conns, &mut pids, r.dwOwningPid);
                }
            }
        }
        // UDP IPv6
        let mut size: u32 = 0;
        GetExtendedUdpTable(std::ptr::null_mut(), &mut size, 0, AF_INET6, UDP_TABLE_OWNER_PID, 0);
        if size > 0 {
            let mut buf = vec![0u8; size as usize + 1024];
            let mut sz = buf.len() as u32;
            if GetExtendedUdpTable(buf.as_mut_ptr() as *mut c_void, &mut sz, 0, AF_INET6, UDP_TABLE_OWNER_PID, 0) == 0 {
                let num = *(buf.as_ptr() as *const u32) as usize;
                let rows = buf.as_ptr().add(4) as *const MIB_UDP6ROW_OWNER_PID;
                for i in 0..num {
                    let r = &*rows.add(i);
                    if r.dwOwningPid == 0 {
                        continue;
                    }
                    push_conn(&mut conns, &mut pids, r.dwOwningPid);
                }
            }
        }
    }

    let all_names = process_names();
    let mut names = HashMap::new();
    for pid in pids {
        names.insert(pid, all_names.get(&pid).cloned().unwrap_or_else(|| format!("PID {}", pid)));
    }
        EndpointData {
        conns,
        names,
        all_names,
    }
}

impl Collector {
    pub fn new(db: Arc<TrafficDB>) -> Arc<Self> {
        let mut tmp_buf = Vec::new();
        let prev = system_counters(&mut tmp_buf);
        let admin = util::is_admin();
        Arc::new(Self {
            db,
            inner: Mutex::new(Inner {
                paused: false,
                up_speed: 0.0,
                down_speed: 0.0,
                total_up: 0,
                total_down: 0,
                history: VecDeque::with_capacity(90),
                procs: vec![],
                db_sys_up: 0,
                db_sys_down: 0,
                app_pending: HashMap::new(),
                last_db_save: util::now_f64(),
                pid_names: HashMap::new(),
                proc_names: HashMap::new(),
                pid_conns: HashMap::new(),
                pid_tot_up: HashMap::new(),
                pid_tot_down: HashMap::new(),
                last_endpoint_refresh: 0.0,
                etw_ok: false,
                etw_error: String::new(),
                etw_boot: 0,
                prev_etw: HashMap::new(),
                etw_names: HashMap::new(),
            }),
            running: Arc::new(AtomicBool::new(false)),
            admin,
            start_time: util::now_f64(),
            prev_sys: Mutex::new(prev),
        })
    }

    pub fn admin(&self) -> bool {
        self.admin
    }

    pub fn start(self: &Arc<Self>) {
        if self.running.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = self.clone();
        std::thread::spawn(move || me.sample_loop());
        if self.admin {
            etw::start();
        }
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
        if self.admin {
            etw::stop();
        }
    }

    pub fn set_paused(&self, paused: bool) -> bool {
        let changed = {
            let mut g = self.inner.lock().unwrap();
            if g.paused == paused {
                false
            } else {
                g.paused = paused;
                if paused {
                    g.etw_ok = false;
                    g.up_speed = 0.0;
                    g.down_speed = 0.0;
                    for p in g.procs.iter_mut() {
                        if p.up_speed.is_some() {
                            p.up_speed = Some(0.0);
                        }
                        if p.down_speed.is_some() {
                            p.down_speed = Some(0.0);
                        }
                    }
                }
                true
            }
        };
        if !changed {
            return paused;
        }
        if paused {
            // 关闭前先落盘待写入的流量，再彻底停止 ETW 会话
            self.flush();
            if self.admin {
                etw::stop();
            }
        } else {
            // 清空基线，恢复后不把关闭期间的流量计入
            if let Ok(mut p) = self.prev_sys.lock() {
                p.clear();
            }
            if let Ok(mut g) = self.inner.lock() {
                g.prev_etw.clear();
                g.etw_boot = 0;
            }
            if self.admin {
                etw::start();
            }
        }
        paused
    }

    pub fn toggle_pause(&self) -> bool {
        let cur = self.is_paused();
        self.set_paused(!cur)
    }

    pub fn is_paused(&self) -> bool {
        self.inner.lock().map(|g| g.paused).unwrap_or(false)
    }

    pub fn clear_pending(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.db_sys_up = 0;
            g.db_sys_down = 0;
            g.app_pending.clear();
        }
    }

    pub fn flush(&self) {
        let (up, down, deltas) = {
            let Ok(mut g) = self.inner.lock() else { return };
            let pair = (g.db_sys_up, g.db_sys_down);
            g.db_sys_up = 0;
            g.db_sys_down = 0;
            let deltas: Vec<(u32, String, u64, u64)> = g
                .app_pending
                .drain()
                .map(|(pid, (name, u, d))| (pid, name, u, d))
                .collect();
            (pair.0, pair.1, deltas)
        };
        if up != 0 || down != 0 || !deltas.is_empty() {
            let _ = self.db.save(util::now_f64(), up, down, &deltas);
        }
    }

    
    /// 轻量读取实时速度与暂停状态（不查数据库，供悬浮窗高频刷新）
    pub fn speed_state(&self) -> (f64, f64, bool) {
        let g = self.inner.lock().unwrap();
        (g.up_speed, g.down_speed, g.paused)
    }

    pub fn live_state(&self) -> (f64, f64, u64, u64, bool) {
        let (db_up, db_down) = self.db.today_totals();
        let g = self.inner.lock().unwrap();
        (
            g.up_speed,
            g.down_speed,
            db_up + g.db_sys_up,
            db_down + g.db_sys_down,
            g.paused,
        )
    }

    pub fn snapshot(&self) -> Snapshot {
        let (db_up, db_down) = self.db.today_totals();
        let g = self.inner.lock().unwrap();
        let mut procs = g.procs.clone();
        procs.sort_by(|a, b| {
            let sa = a.down_speed.unwrap_or(0.0) + a.up_speed.unwrap_or(0.0);
            let sb = b.down_speed.unwrap_or(0.0) + b.up_speed.unwrap_or(0.0);
            sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
        });
        procs.truncate(300);
        Snapshot {
            ts: util::now_ts(),
            admin: self.admin,
            mode: if g.etw_ok { "precise".into() } else { "basic".into() },
            divert_error: if g.etw_ok { String::new() } else { g.etw_error.clone() },
            paused: g.paused,
            uptime: (util::now_f64() - self.start_time).max(0.0) as u64,
            up_speed: g.up_speed,
            down_speed: g.down_speed,
            today_up: db_up + g.db_sys_up,
            today_down: db_down + g.db_sys_down,
            session_up: g.total_up,
            session_down: g.total_down,
            history: g.history.iter().map(|(t, u, d)| [*t, *u as i64, *d as i64]).collect(),
            processes: procs,
        }
    }

    fn sample_loop(self: Arc<Self>) {
        let mut if_buf: Vec<u8> = Vec::new();
        while self.running.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_secs_f64(SAMPLE_INTERVAL));
            if !self.running.load(Ordering::Relaxed) {
                break;
            }
            // 流量监控关闭时不做任何采样/连接表查询/ETW 读取
            if self.is_paused() {
                continue;
            }
            let cur = system_counters(&mut if_buf);
            // 按接口逐个计算增量：接口重启/计数器回绕/ifIndex 被复用时只重置基线，
            // 不能把当前累计值当增量，否则会把历史累计值（如数百 MB）一次性虚增进统计
            let (up, down) = {
                let mut p = self.prev_sys.lock().unwrap();
                let mut u = 0u64;
                let mut d = 0u64;
                for (idx, &(cs, cr)) in cur.iter() {
                    if let Some(&(ps, pr)) = p.get(idx) {
                        u += if cs >= ps { cs - ps } else { 0 };
                        d += if cr >= pr { cr - pr } else { 0 };
                    }
                }
                *p = cur;
                (u, d)
            };

            // 连接表映射定期刷新
            let refresh = {
                let mut g = self.inner.lock().unwrap();
                let now = util::now_f64();
                if now - g.last_endpoint_refresh >= ENDPOINT_INTERVAL {
                    g.last_endpoint_refresh = now;
                    true
                } else {
                    false
                }
            };
            if refresh {
                let ep = collect_endpoints();
                let mut g = self.inner.lock().unwrap();
                g.pid_conns = ep.conns;
                g.pid_names = ep.names;
                g.proc_names = ep.all_names;
            }

            let etw_snap = if self.admin { etw::snapshot() } else { None };
            let (etw_ok_now, etw_err_now) = etw::status();

            let now = util::now_f64();
            let save_job: Option<(f64, u64, u64, Vec<(u32, String, u64, u64)>)> = {
                let mut g = self.inner.lock().unwrap();
                g.etw_ok = etw_ok_now;
                if g.etw_error != etw_err_now {
                    g.etw_error = etw_err_now;
                }
                g.db_sys_up += up;
                g.db_sys_down += down;
                g.up_speed = (up as f64 / SAMPLE_INTERVAL).round();
                g.down_speed = (down as f64 / SAMPLE_INTERVAL).round();
                g.total_up += up;
                g.total_down += down;
                let ups = g.up_speed as u64;
                let downs = g.down_speed as u64;
                g.history.push_back((util::now_ts(), ups, downs));
                while g.history.len() > 90 {
                    g.history.pop_front();
                }

                // 使用 ETW（内核直接给出 PID，短连接也能准确归属）
                let mut speed_by_pid: HashMap<u32, (u64, u64)> = HashMap::new();
                if let Some((etw_map, etw_boot, etw_names)) = etw_snap {
                    if etw_boot != g.etw_boot {
                        g.etw_boot = etw_boot;
                        g.prev_etw.clear();
                        g.etw_names.clear();
                    }
                    for (pid, name) in etw_names {
                        g.etw_names.insert(pid, name);
                    }
                    for (&pid, &(cu, cd)) in etw_map.iter() {
                        let (pu, pd) = g.prev_etw.get(&pid).copied().unwrap_or((0, 0));
                        let u = if cu >= pu { cu - pu } else { cu };
                        let d = if cd >= pd { cd - pd } else { cd };
                        if u > 0 || d > 0 {
                            speed_by_pid.insert(pid, (u, d));
                        }
                    }
                    g.prev_etw = etw_map;
                }

                for (&pid, &(u, d)) in speed_by_pid.iter() {
                    *g.pid_tot_up.entry(pid).or_insert(0) += u;
                    *g.pid_tot_down.entry(pid).or_insert(0) += d;
                    let name = if pid == 0 {
                        "未知进程".to_string()
                    } else {
                        g.pid_names
                            .get(&pid)
                            .or_else(|| g.etw_names.get(&pid))
                            .or_else(|| g.proc_names.get(&pid))
                            .cloned()
                            .unwrap_or_else(|| format!("PID {}", pid))
                    };
                    // 把 15 秒内的每次 2 秒采样累加起来，避免入库时只保存最后一次采样
                    let e = g.app_pending.entry(pid).or_insert_with(|| (name.clone(), 0, 0));
                    e.0 = name;
                    e.1 = e.1.saturating_add(u);
                    e.2 = e.2.saturating_add(d);
                }

                let precise = g.etw_ok;
                let mut all_pids: HashSet<u32> = HashSet::new();
                all_pids.extend(g.pid_names.keys().copied());
                all_pids.extend(speed_by_pid.keys().copied());
                for (&pid, &v) in g.pid_tot_up.iter() {
                    if v > 0 {
                        all_pids.insert(pid);
                    }
                }
                for (&pid, &v) in g.pid_tot_down.iter() {
                    if v > 0 {
                        all_pids.insert(pid);
                    }
                }
                let mut procs = Vec::with_capacity(all_pids.len());
                for pid in all_pids {
                    let (u, d) = speed_by_pid.get(&pid).copied().unwrap_or((0, 0));
                    let tot_u = g.pid_tot_up.get(&pid).copied().unwrap_or(0);
                    let tot_d = g.pid_tot_down.get(&pid).copied().unwrap_or(0);
                    let known = pid == 0
                        || g.pid_names.contains_key(&pid)
                        || speed_by_pid.contains_key(&pid)
                        || tot_u > 0
                        || tot_d > 0;
                    if u == 0 && d == 0 && !known {
                        continue;
                    }
                    let name = if pid == 0 {
                        "未知进程".to_string()
                    } else {
                        g.pid_names
                            .get(&pid)
                            .or_else(|| g.etw_names.get(&pid))
                            .or_else(|| g.proc_names.get(&pid))
                            .cloned()
                            .unwrap_or_else(|| format!("PID {}", pid))
                    };
                    procs.push(ProcInfo {
                        pid,
                        name,
                        up_speed: if precise { Some((u as f64 / SAMPLE_INTERVAL).round()) } else { None },
                        down_speed: if precise { Some((d as f64 / SAMPLE_INTERVAL).round()) } else { None },
                        up_total: if precise { Some(tot_u) } else { None },
                        down_total: if precise { Some(tot_d) } else { None },
                        connections: if pid == 0 {
                            0
                        } else {
                            g.pid_conns.get(&pid).copied().unwrap_or(0)
                        },
                    });
                }
                // 同一应用（同名进程）的多个 PID 合并成一条数据
                let mut merged: HashMap<String, ProcInfo> = HashMap::with_capacity(procs.len());
                for p in procs {
                    if let Some(e) = merged.get_mut(&p.name) {
                        e.up_speed = match (e.up_speed, p.up_speed) {
                            (Some(a), Some(b)) => Some(a + b),
                            _ => None,
                        };
                        e.down_speed = match (e.down_speed, p.down_speed) {
                            (Some(a), Some(b)) => Some(a + b),
                            _ => None,
                        };
                        e.up_total = match (e.up_total, p.up_total) {
                            (Some(a), Some(b)) => Some(a + b),
                            _ => None,
                        };
                        e.down_total = match (e.down_total, p.down_total) {
                            (Some(a), Some(b)) => Some(a + b),
                            _ => None,
                        };
                        e.connections += p.connections;
                    } else {
                        merged.insert(p.name.clone(), p);
                    }
                }
                let mut procs: Vec<ProcInfo> = merged.into_values().collect();
                procs.sort_by(|a, b| {
                    let sa = a.down_speed.unwrap_or(0.0) + a.up_speed.unwrap_or(0.0);
                    let sb = b.down_speed.unwrap_or(0.0) + b.up_speed.unwrap_or(0.0);
                    sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
                });
                g.procs = procs;

                if now - g.last_db_save >= DB_INTERVAL {
                    let pu = g.db_sys_up;
                    let pd = g.db_sys_down;
                    g.db_sys_up = 0;
                    g.db_sys_down = 0;
                    g.last_db_save = now;
                    let deltas: Vec<(u32, String, u64, u64)> = g
                        .app_pending
                        .drain()
                        .map(|(pid, (name, u, d))| (pid, name, u, d))
                        .collect();
                    Some((now, pu, pd, deltas))
                } else {
                    None
                }
            };
            if let Some((ts, pu, pd, deltas)) = save_job {
                let _ = self.db.save(ts, pu, pd, &deltas);
            }
        }
    }
}

pub struct Service {
    pub collector: Arc<Collector>,
    pub db: Arc<TrafficDB>,
}

impl Service {
    pub fn daily(&self, days: i64) -> serde_json::Value {
        let days = days.clamp(1, 90);
        let day = util::local_date();
        let daily: Vec<DailyRow> = self.db.daily_totals(days);
        let hourly: Vec<HourRow> = self.db.hourly_totals();
        let apps: Vec<AppRow> = self.db.app_totals(days, 20);
        let apps_day: Vec<AppRow> = self.db.app_totals_for_day(&day, 20);
        serde_json::json!({
            "daily": daily,
            "hourly": hourly,
            "apps": apps,
            "apps_day": apps_day,
            "day": day
        })
    }

    pub fn history(&self, by: &str, limit: i64) -> Result<serde_json::Value, String> {
        let limit = limit.clamp(1, 2000);
        let rows: Vec<PeriodRow> = self.db.period_totals(by, limit)?;
        let total = self.db.lifetime_totals();
        Ok(serde_json::json!({"rows": rows, "total": total}))
    }

    pub fn clear(&self) -> serde_json::Value {
        let (sys_rows, app_rows) = self.db.clear_all();
        self.collector.clear_pending();
        serde_json::json!({"ok": true, "sys_rows": sys_rows, "app_rows": app_rows})
    }
}