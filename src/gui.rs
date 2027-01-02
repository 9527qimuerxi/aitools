use crate::autostart;
use crate::collector::{Service, Snapshot};
use crate::db::{AppRow, DailyRow, HourRow, Lifetime, PeriodRow};
use crate::search::{SearchIndex, SearchResult};
use crate::util::*;
use crate::win::*;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

static APP: OnceLock<Arc<App>> = OnceLock::new();
static FONTS: OnceLock<Fonts> = OnceLock::new();

fn global() -> Arc<App> {
    APP.get().expect("app not initialized").clone()
}

struct Fonts {
    f11: HFONT,
    f12: HFONT,
    f13: HFONT,
    f14: HFONT,
    f15b: HFONT,
    f16b: HFONT,
    f22b: HFONT,
    f28b: HFONT,
}
unsafe impl Send for Fonts {}
unsafe impl Sync for Fonts {}

fn fonts() -> &'static Fonts {
    FONTS.get_or_init(|| Fonts {
        f11: make_font(12, FW_NORMAL),
        f12: make_font(13, FW_NORMAL),
        f13: make_font(15, FW_NORMAL),
        f14: make_font(16, FW_NORMAL),
        f15b: make_font(17, FW_SEMIBOLD),
        f16b: make_font(18, FW_SEMIBOLD),
        f22b: make_font(26, FW_BOLD),
        f28b: make_font(32, FW_BOLD),
    })
}

const CONTENT_TOP: i32 = 168;
const OPS_Y1: i32 = 114;
const OPS_Y2: i32 = 152;
const DAILY_TOP_H: i32 = 236;
const HEAD_H: i32 = 38;
const ROW_H: i32 = 34;
const BAR_W: f64 = 139.0;
const BAR_W_CPU: f64 = 84.0;
const BAR_W_TRAFFIC: f64 = 84.0;
const BAR_H: f64 = 38.0;

/// 悬浮条显示宽度：CPU/内存与流量各自独立开关，两部分都显示时恢复原来的完整宽度
fn bar_width(show_cpu: bool, show_traffic: bool) -> i32 {
    match (show_cpu, show_traffic) {
        (true, true) => BAR_W as i32,
        (true, false) => BAR_W_CPU as i32,
        (false, true) => BAR_W_TRAFFIC as i32,
        (false, false) => 0,
    }
}

fn ops_rects(w: i32) -> (RECT, RECT, RECT, RECT, RECT) {
    let check = r(w - 148, OPS_Y1, w - 24, OPS_Y2);
    let clear = r(w - 148 - 8 - 88, OPS_Y1, w - 148 - 8, OPS_Y2);
    let refresh_btn = r(clear.left - 8 - 72, OPS_Y1, clear.left - 8, OPS_Y2);
    let pause_btn = r(refresh_btn.left - 8 - 96, OPS_Y1, refresh_btn.left - 8, OPS_Y2);
    let cpu_btn = r(pause_btn.left - 8 - 108, OPS_Y1, pause_btn.left - 8, OPS_Y2);
    (pause_btn, cpu_btn, refresh_btn, clear, check)
}

fn proc_table_rect(w: i32, h: i32) -> RECT {
    r(24, CONTENT_TOP + 112, w - 24, h - 24)
}

fn daily_bottom_rect(w: i32, h: i32) -> RECT {
    r(24, CONTENT_TOP + DAILY_TOP_H + 16, w - 24, h - 24)
}

fn hist_table_rect(w: i32, h: i32) -> RECT {
    r(24, 336, w - 24, h - 24)
}

fn search_table_rect(w: i32, h: i32) -> RECT {
    r(24, 196, w - 24, h - 24)
}

const SEARCH_EDIT_Y: i32 = 122;

fn search_edit_rect(w: i32) -> RECT {
    r(24, SEARCH_EDIT_Y, w - 252, SEARCH_EDIT_Y + 34)
}

fn search_clear_rect(w: i32) -> RECT {
    r(w - 244, SEARCH_EDIT_Y, w - 136, SEARCH_EDIT_Y + 34)
}

fn search_toggle_rect(w: i32) -> RECT {
    r(w - 128, SEARCH_EDIT_Y, w - 24, SEARCH_EDIT_Y + 34)
}

fn hotkey_rect(w: i32) -> RECT {
    r(w - 252, 66, w - 24, 100)
}

/// 长文本按字符数折行（优先在路径分隔符或空格后断行），供气泡提示多行显示
fn wrap_tip(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out = String::new();
    let mut cur = String::new();
    let mut cur_cnt = 0usize;
    for ch in text.chars() {
        cur.push(ch);
        cur_cnt += 1;
        if cur_cnt >= max_chars {
            let mut split_at = None;
            for (i, c) in cur.char_indices().rev() {
                if (c == '\\' || c == ' ') && i > max_chars / 2 {
                    split_at = Some(i + c.len_utf8());
                    break;
                }
            }
            let idx = split_at.unwrap_or(cur.len());
            let rest = cur[idx..].to_string();
            out.push_str(&cur[..idx]);
            out.push('\n');
            cur = rest;
            cur_cnt = cur.chars().count();
        }
    }
    out.push_str(&cur);
    out
}

/// 搜索结果表列布局（名称列、路径列），表头与悬停命中共用
fn search_cols(tbl: RECT) -> (i32, i32, i32) {
    let inner_w = tbl.right - tbl.left;
    let name_w = ((inner_w - 150) * 55 / 100).clamp(320, 640);
    let name_x = tbl.left + 18;
    let path_x = name_x + name_w + 18;
    (name_x, name_w, path_x)
}

/// 用桌面 explorer 的普通权限令牌执行 explorer 命令
fn run_explorer_de_elevated(args: &str) -> bool {
    unsafe {
        let shell = GetShellWindow();
        if shell.is_null() {
            return false;
        }
        let mut shell_pid: u32 = 0;
        GetWindowThreadProcessId(shell, &mut shell_pid);
        if shell_pid == 0 {
            return false;
        }
        let proc = OpenProcess(0x1000, 0, shell_pid); // PROCESS_QUERY_LIMITED_INFORMATION
        if proc.is_null() {
            return false;
        }
        let mut tok: HANDLE = std::ptr::null_mut();
        let ok_tok = OpenProcessToken(proc, 0x0002 | 0x0008, &mut tok); // DUPLICATE | QUERY
        CloseHandle(proc);
        if ok_tok == 0 || tok.is_null() {
            return false;
        }
        let mut primary: HANDLE = std::ptr::null_mut();
        let dup = DuplicateTokenEx(
            tok,
            0x0200_0000, // MAXIMUM_ALLOWED
            std::ptr::null_mut(),
            2, // SecurityImpersonation
            1, // TokenPrimary
            &mut primary,
        );
        CloseHandle(tok);
        if dup == 0 || primary.is_null() {
            return false;
        }
        let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
        let explorer = std::path::Path::new(&windir).join("explorer.exe");
        let explorer_s = explorer.to_string_lossy().to_string();
        let exe_w = wide(&explorer_s);
        let clean: String = args.chars().filter(|&c| c != '\0').collect();
        let mut cmd = wide(&format!("\"{}\" {}", explorer_s, clean));
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = size_of::<STARTUPINFOW>() as u32;
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let ok = CreateProcessWithTokenW(
            primary,
            0,
            exe_w.as_ptr(),
            cmd.as_mut_ptr(),
            0x0000_0400, // CREATE_UNICODE_ENVIRONMENT
            std::ptr::null_mut(),
            std::ptr::null(),
            &si,
            &mut pi,
        );
        CloseHandle(primary);
        if ok != 0 {
            if !pi.hThread.is_null() {
                CloseHandle(pi.hThread);
            }
            if !pi.hProcess.is_null() {
                CloseHandle(pi.hProcess);
            }
            true
        } else {
            false
        }
    }
}

fn open_path_de_elevated(path: &str) -> bool {
    let clean: String = path.chars().filter(|&c| c != '"' && c != '\0').collect();
    run_explorer_de_elevated(&format!("\"{}\"", clean))
}

/// 在资源管理器中打开文件所在文件夹并选中该文件
fn reveal_in_explorer(path: &str) {
    let clean: String = path.chars().filter(|&c| c != '"' && c != '\0').collect();
    if run_explorer_de_elevated(&format!("/select,\"{}\"", clean)) {
        return;
    }
    if let Some(parent) = std::path::Path::new(path).parent() {
        open_path(&parent.to_string_lossy());
    }
}

/// 用系统默认方式打开文件或文件夹
fn open_path(path: &str) {
    if open_path_de_elevated(path) {
        return;
    }
    let verb = wide("open");
    let file = wide(path);
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// 把文本复制到系统剪贴板
fn copy_to_clipboard(owner: HWND, text: &str) {
    let w = wide(text);
    let bytes = w.len() * 2;
    unsafe {
        if OpenClipboard(owner) == 0 {
            return;
        }
        EmptyClipboard();
        let h = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if !h.is_null() {
            let p = GlobalLock(h);
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(w.as_ptr() as *const u8, p as *mut u8, bytes);
                GlobalUnlock(h);
                if SetClipboardData(CF_UNICODETEXT, h).is_null() {
                    GlobalFree(h);
                }
            } else {
                GlobalFree(h);
            }
        }
        CloseClipboard();
    }
}

/// 返回 (首行顶部 y, 可见行数, 滚动条轨道矩形)
fn table_geom(tbl: RECT) -> (i32, usize, RECT) {
    let rows_top = tbl.top + HEAD_H + 1;
    let visible = (((tbl.bottom - 4) - rows_top) / ROW_H).max(0) as usize;
    let track = r(tbl.right - 16, tbl.top + HEAD_H + 4, tbl.right - 4, tbl.bottom - 4);
    (rows_top, visible, track)
}

fn daily_apps_geom(bottom: RECT) -> (i32, usize, RECT) {
    let rows_top = bottom.top + 44 + 32;
    let visible = (((bottom.bottom - 4) - rows_top) / ROW_H).max(0) as usize;
    let track = r(bottom.right - 16, rows_top, bottom.right - 4, bottom.bottom - 4);
    (rows_top, visible, track)
}

/// 返回 (滑块顶部 y, 滑块高度, 可移动距离, 最大偏移行数)
fn scrollbar_geom(track: RECT, total: usize, visible: usize, offset: usize) -> (i32, i32, i32, usize) {
    let th = (track.bottom - track.top).max(1);
    if visible == 0 || total <= visible {
        return (track.top, th, 0, 0);
    }
    let max_off = total - visible;
    let thumb_h = (((th as f64) * visible as f64 / total as f64).round() as i32).clamp(24, th);
    let usable = (th - thumb_h).max(0);
    let off = offset.min(max_off);
    let top = track.top
        + if usable > 0 && max_off > 0 {
            ((usable as f64) * off as f64 / max_off as f64).round() as i32
        } else {
            0
        };
    (top, thumb_h, usable, max_off)
}

fn draw_scrollbar(hdc: HDC, track: RECT, total: usize, visible: usize, offset: usize) {
    if visible == 0 || total <= visible {
        return;
    }
    round_rect(hdc, track, rgb(241, 245, 249), 6);
    let (top, thumb_h, _, _) = scrollbar_geom(track, total, visible, offset);
    round_rect(hdc, r(track.left, top, track.right, top + thumb_h), rgb(148, 163, 184), 6);
}

fn r(l: i32, t: i32, rr: i32, b: i32) -> RECT {
    RECT {
        left: l,
        top: t,
        right: rr,
        bottom: b,
    }
}

fn txt(hdc: HDC, font: HFONT, s: &str, rc: RECT, color: u32, fmt: u32) {
    unsafe {
        SelectObject(hdc, font as HGDIOBJ);
    }
    draw_text(hdc, s, rc, color, fmt);
}

fn measure(hdc: HDC, font: HFONT, s: &str) -> i32 {
    let w = wide(s);
    let mut pt = POINT { x: 0, y: 0 };
    unsafe {
        SelectObject(hdc, font as HGDIOBJ);
        GetTextExtentPoint32W(hdc, w.as_ptr(), (w.len() - 1) as i32, &mut pt);
    }
    pt.x
}

struct UiState {
    tab: usize,
    history_by: usize,
    snapshot: Option<Snapshot>,
    daily_days: Vec<DailyRow>,
    hourly: Vec<HourRow>,
    apps: Vec<AppRow>,
    history_rows: Vec<PeriodRow>,
    lifetime: Lifetime,
    autostart_enabled: bool,
    message: String,
    message_until: Instant,
    message_color: u32,
    last_snapshot: Instant,
    last_daily: Instant,
    last_history: Instant,
    cpu: CpuMem,
    mem_pct: u32,
    last_cpu_sample: Instant,
    tick: u64,
    hover_bar: bool,
    tip_visible: bool,
    bar_x: i32,
    bar_y: i32,
    bar_w: i32,
    bar_h: i32,
    tray_balloon_shown: bool,
    proc_scroll: usize,
    app_scroll: usize,
    hist_scroll: usize,
    /// 正在拖动的滚动条：0 无，1 实时进程表，2 每日应用排行，3 历史汇总表，4 文件搜索结果
    drag_kind: usize,
    /// 按下时鼠标相对滑块顶部的偏移
    drag_grab: i32,
    search_query: String,
    search_results: Vec<SearchResult>,
    search_truncated: bool,
    search_scroll: usize,
    search_gen: u64,
    index_total: usize,
    index_building: bool,
    index_note: String,
    index_version: u64,
    /// 搜索页结果行最近一次单击时间与行号（用于手动判断双击）
    last_click_time: Instant,
    last_click_row: usize,
    /// 悬停的搜索结果单元格（行, 列：0 名称 / 1 路径）
    hover_row: usize,
    hover_col: usize,
    bar_sig: String,
    /// 悬浮条是否显示 CPU/内存（与“流量监控”开关相互独立）
    cpu_mem_on: bool,
    /// 正在等待用户按下新的截图快捷键
    capturing_hotkey: bool,
}

pub struct App {
    pub service: Arc<Service>,
    pub port: u16,
    pub search: Arc<SearchIndex>,
    state: Mutex<UiState>,
    hwnd_main: AtomicUsize,
    hwnd_bar: AtomicUsize,
    hwnd_tip: AtomicUsize,
    hwnd_edit: AtomicUsize,
    hwnd_hover: AtomicUsize,
    tip_text: Mutex<Vec<u16>>,
    hicon: AtomicUsize,
    exiting: AtomicBool,
    tray_added: AtomicBool,
}

impl App {
    fn main_hwnd(&self) -> HWND {
        self.hwnd_main.load(Ordering::Relaxed) as HWND
    }
    fn bar_hwnd(&self) -> HWND {
        self.hwnd_bar.load(Ordering::Relaxed) as HWND
    }
    fn tip_hwnd(&self) -> HWND {
        self.hwnd_tip.load(Ordering::Relaxed) as HWND
    }
    fn icon(&self) -> HICON {
        self.hicon.load(Ordering::Relaxed) as HICON
    }
    fn edit_hwnd(&self) -> HWND {
        self.hwnd_edit.load(Ordering::Relaxed) as HWND
    }
    fn hover_tip_hwnd(&self) -> HWND {
        self.hwnd_hover.load(Ordering::Relaxed) as HWND
    }
    fn tooltip_info(&self, text: *mut u16) -> TOOLINFOW {
        TOOLINFOW {
            cbSize: size_of::<TOOLINFOW>() as u32,
            uFlags: TTF_TRACK | TTF_ABSOLUTE,
            hwnd: self.main_hwnd(),
            uId: 1,
            rect: r(0, 0, 0, 0),
            hinst: std::ptr::null_mut(),
            lpszText: text,
            lParam: 0,
        }
    }
    fn hide_tooltip(&self) {
        let tip = self.hover_tip_hwnd();
        if tip.is_null() {
            return;
        }
        let mut ti = self.tooltip_info(std::ptr::null_mut());
        unsafe {
            SendMessageW(
                tip,
                TTM_TRACKACTIVATE,
                0,
                &mut ti as *mut TOOLINFOW as LPARAM,
            );
        }
    }
    fn clear_hover(&self) {
        {
            let mut st = self.state.lock().unwrap();
            st.hover_row = usize::MAX;
            st.hover_col = usize::MAX;
        }
        self.hide_tooltip();
        let main = self.main_hwnd();
        if !main.is_null() {
            unsafe {
                KillTimer(main, 3);
            }
        }
    }
    /// 鼠标移动时更新悬停单元格；命中名称/路径列时稍后弹出完整内容提示
    fn on_hover_move(&self, x: i32, y: i32) {
        let main = self.main_hwnd();
        if main.is_null() {
            return;
        }
        let mut rc = r(0, 0, 0, 0);
        unsafe {
            GetClientRect(main, &mut rc);
        }
        let w = rc.right;
        let h = rc.bottom;
        {
            let mut tme: TRACKMOUSEEVENT = unsafe { std::mem::zeroed() };
            tme.cbSize = size_of::<TRACKMOUSEEVENT>() as u32;
            tme.dwFlags = TME_LEAVE;
            tme.hwndTrack = main;
            unsafe {
                TrackMouseEvent(&mut tme);
            }
        }
        let cell = {
            let st = self.state.lock().unwrap();
            if st.tab != 3 || st.drag_kind != 0 || st.search_results.is_empty() {
                None
            } else {
                let tbl = search_table_rect(w, h);
                let (rows_top, visible, _) = table_geom(tbl);
                let total = st.search_results.len();
                let off = st.search_scroll.min(total.saturating_sub(visible));
                let mut hit = None;
                if visible > 0 && y >= rows_top && y < rows_top + visible as i32 * ROW_H {
                    let i = ((y - rows_top) / ROW_H) as usize;
                    if off + i < total {
                        let (name_x, name_w, path_x) = search_cols(tbl);
                        if x >= name_x && x < name_x + name_w {
                            hit = Some((off + i, 0usize));
                        } else if x >= path_x && x < tbl.right - 110 {
                            hit = Some((off + i, 1usize));
                        }
                    }
                }
                hit
            }
        };
        let new_row = cell.map(|c| c.0).unwrap_or(usize::MAX);
        let new_col = cell.map(|c| c.1).unwrap_or(usize::MAX);
        let changed = {
            let mut st = self.state.lock().unwrap();
            if st.hover_row == new_row && st.hover_col == new_col {
                false
            } else {
                st.hover_row = new_row;
                st.hover_col = new_col;
                true
            }
        };
        if changed {
            self.hide_tooltip();
            unsafe {
                if cell.is_some() {
                    SetTimer(main, 3, 420, std::ptr::null_mut());
                } else {
                    KillTimer(main, 3);
                }
            }
        }
    }
    fn on_hover_timer(&self) {
        let text = {
            let st = self.state.lock().unwrap();
            if st.tab != 3
                || st.hover_row == usize::MAX
                || st.hover_row >= st.search_results.len()
            {
                None
            } else {
                let row = &st.search_results[st.hover_row];
                match st.hover_col {
                    0 => Some(row.name.clone()),
                    1 => Some(row.path.clone()),
                    _ => None,
                }
            }
        };
        let text = match text {
            Some(t) => t,
            None => {
                self.hide_tooltip();
                return;
            }
        };
        let tip = self.hover_tip_hwnd();
        if tip.is_null() {
            return;
        }
        let mut buf = self.tip_text.lock().unwrap();
        *buf = wide(&wrap_tip(&text, 68));
        let mut ti = self.tooltip_info(buf.as_mut_ptr());
        unsafe {
            SendMessageW(
                tip,
                TTM_UPDATETIPTEXTW,
                0,
                &mut ti as *mut TOOLINFOW as LPARAM,
            );
            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            let sw = GetSystemMetrics(0);
            let sh = GetSystemMetrics(1);
            let px = (pt.x + 16).min((sw - 560).max(0)).max(0);
            let py = (pt.y + 22).min((sh - 160).max(0)).max(0);
            let pos = ((px & 0xffff) | ((py & 0xffff) << 16)) as isize;
            SendMessageW(tip, TTM_TRACKPOSITION, 0, pos as LPARAM);
            SendMessageW(
                tip,
                TTM_TRACKACTIVATE,
                1,
                &mut ti as *mut TOOLINFOW as LPARAM,
            );
        }
    }

    fn refresh(&self, force: bool) {
        let now = Instant::now();
        let snap = if force {
            Some(self.service.collector.snapshot())
        } else {
            let st = self.state.lock().unwrap();
            if now.duration_since(st.last_snapshot) >= Duration::from_secs(1) {
                Some(self.service.collector.snapshot())
            } else {
                None
            }
        };
        if let Some(s) = snap {
            let mut st = self.state.lock().unwrap();
            st.snapshot = Some(s);
            st.last_snapshot = now;
        }
        let (tab, need_daily, need_history, by) = {
            let st = self.state.lock().unwrap();
            (
                st.tab,
                now.duration_since(st.last_daily) >= Duration::from_secs(3),
                now.duration_since(st.last_history) >= Duration::from_secs(5),
                st.history_by,
            )
        };
        if (tab == 1 && need_daily) || force {
            let v = self.service.daily(7);
            let days: Vec<DailyRow> = serde_json::from_value(v["daily"].clone()).unwrap_or_default();
            let hourly: Vec<HourRow> = serde_json::from_value(v["hourly"].clone()).unwrap_or_default();
            let apps: Vec<AppRow> = serde_json::from_value(v["apps"].clone()).unwrap_or_default();
            let mut st = self.state.lock().unwrap();
            st.daily_days = days;
            st.hourly = hourly;
            st.apps = apps;
            st.last_daily = now;
        }
        if (tab == 2 && need_history) || force {
            let by_name = ["day", "month", "year"][by.min(2)];
            if let Ok(v) = self.service.history(by_name, 365) {
                let rows: Vec<PeriodRow> = serde_json::from_value(v["rows"].clone()).unwrap_or_default();
                let total: Lifetime = serde_json::from_value(v["total"].clone()).unwrap_or_default();
                let mut st = self.state.lock().unwrap();
                st.history_rows = rows;
                st.lifetime = total;
                st.last_history = now;
            }
        }
    }

    fn set_message(&self, msg: &str, color: u32) {
        let mut st = self.state.lock().unwrap();
        st.message = msg.to_string();
        st.message_color = color;
        st.message_until = Instant::now() + Duration::from_secs(5);
    }

    /// 浮窗双击：打开主窗口并直接切到“文件搜索”页签
    fn show_main_search(&self) {
        {
            let mut st = self.state.lock().unwrap();
            st.tab = 3;
            st.last_daily = Instant::now() - Duration::from_secs(10);
            st.last_history = Instant::now() - Duration::from_secs(10);
        }
        self.refresh(false);
        self.show_main();
        self.sync_search_edit(true);
        let hwnd = self.main_hwnd();
        if !hwnd.is_null() {
            unsafe {
                InvalidateRect(hwnd, std::ptr::null(), 1);
            }
        }
    }

    fn show_main(&self) {
        let hwnd = self.main_hwnd();
        if hwnd.is_null() {
            return;
        }
        unsafe {
            ShowWindow(hwnd, SW_SHOW);
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
            InvalidateRect(hwnd, std::ptr::null(), 1);
        }
    }

    fn hide_main(&self) {
        let hwnd = self.main_hwnd();
        if !hwnd.is_null() {
            unsafe {
                ShowWindow(hwnd, SW_HIDE);
            }
            self.show_minimize_balloon();
        }
    }

    fn show_minimize_balloon(&self) {
        if !self.tray_added.load(Ordering::Relaxed) {
            self.add_tray();
        }
        let hwnd = self.main_hwnd();
        if hwnd.is_null() || !self.tray_added.load(Ordering::Relaxed) {
            return;
        }
        let mut st = self.state.lock().unwrap();
        if st.tray_balloon_shown {
            return;
        }
        st.tray_balloon_shown = true;
        drop(st);
        let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = 1;
        nid.uFlags = NIF_INFO;
        nid.dwInfoFlags = NIIF_INFO;
        copy_u16(&mut nid.szInfo, "流量监控已最小化到系统托盘，点击隐藏图标区中的图标可重新打开。");
        copy_u16(&mut nid.szInfoTitle, "流量监控");
        unsafe {
            let ok = Shell_NotifyIconW(NIM_MODIFY, &mut nid);
            crate::util::log(&format!("tray balloon ok={} err={}", ok, GetLastError()));
        }
    }

    fn add_tray(&self) {
        if self.tray_added.load(Ordering::Relaxed) {
            return;
        }
        let hwnd = self.main_hwnd();
        if hwnd.is_null() {
            return;
        }
        self.add_tray_attempt(hwnd);
    }

    fn add_tray_attempt(&self, hwnd: HWND) {
        let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = 1;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY;
        nid.hIcon = self.icon();
        copy_tip(&mut nid.szTip, "流量监控");
        let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &mut nid) };
        let err = unsafe { GetLastError() };
        crate::util::log(&format!("tray add ok={} err={} icon={:p}", ok, err, self.icon()));
        if ok != 0 {
            self.tray_added.store(true, Ordering::Relaxed);
        }
    }

    fn remove_tray(&self) {
        if !self.tray_added.swap(false, Ordering::Relaxed) {
            return;
        }
        let hwnd = self.main_hwnd();
        if hwnd.is_null() {
            return;
        }
        let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = 1;
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &mut nid);
        }
    }

    
    fn update_bar(&self, refresh_tip: bool) {
        let bar = self.bar_hwnd();
        if bar.is_null() {
            return;
        }
        let cpu_on = self.state.lock().unwrap().cpu_mem_on;
        // 流量监控（暂停统计）与 CPU/内存显示是两个独立开关：
        // 各自关闭只隐藏对应部分，两部分都关闭时才收起整个悬浮窗
        let traffic_on = !self.service.collector.is_paused();
        if !cpu_on && !traffic_on {
            unsafe {
                ShowWindow(bar, SW_HIDE);
            }
            self.hide_tip();
            return;
        }
        let s = dpi_scale();
        let w = bar_width(cpu_on, traffic_on);
        let h = BAR_H as i32;
        if is_fullscreen() {
            unsafe {
                ShowWindow(bar, SW_HIDE);
            }
            self.hide_tip();
            return;
        }
        let Some((x, y)) = taskbar_bar_geometry(s, w, h) else {
            unsafe {
                ShowWindow(bar, SW_HIDE);
            }
            self.hide_tip();
            return;
        };
        let (changed, hidden, bx, by, bw, bh) = {
            let mut st = self.state.lock().unwrap();
            let changed = st.bar_x != x || st.bar_y != y || st.bar_w != w || st.bar_h != h;
            let hidden = unsafe { IsWindowVisible(bar) == 0 };
            st.bar_x = x;
            st.bar_y = y;
            st.bar_w = w;
            st.bar_h = h;
            (changed, hidden, st.bar_x, st.bar_y, st.bar_w, st.bar_h)
        };
        if changed || hidden {
            unsafe {
                let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, h, h);
                SetWindowRgn(bar, rgn, 1);
                SetWindowPos(
                    bar,
                    -1isize as HWND,
                    x,
                    y,
                    w,
                    h,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOOWNERZORDER,
                );
                // 宽度/布局切换（例如开关 CPU/内存或流量部分）后立即重绘
                InvalidateRect(bar, std::ptr::null(), 0);
            }
        }
        // 悬浮条移动/切换任务栏后，提示窗也跟着更新位置
        let hover = self.state.lock().unwrap().hover_bar;
        if hover && refresh_tip {
            self.update_tip(bx, by, bw, bh);
        }
    }

    fn tip_lines(&self) -> Vec<(String, u32)> {
        let (_us, _ds, today_up, today_down, paused) = self.service.collector.live_state();
        let mut lines = vec![
            ("流量监控".to_string(), C_TEXT),
            (format!("今日下载：{}", fmt_bytes_u(today_down)), C_GREEN),
            (format!("今日上传：{}", fmt_bytes_u(today_up)), C_ORANGE),
            (format!("合计：{}", fmt_bytes_u(today_up + today_down)), C_TEXT),
            (format!("按 {} 截图（Ctrl+C 复制 / Ctrl+S 保存）", crate::shot::current_label()), C_SUB),
        ];
        if paused {
            lines.push(("（流量监控已关闭）".to_string(), C_ORANGE));
        }
        lines
    }

    fn update_tip(&self, bx: i32, by: i32, bw: i32, bh: i32) {
        let tip = self.tip_hwnd();
        if tip.is_null() {
            return;
        }
        let lines = self.tip_lines();
        let f = fonts();
        let hdc = unsafe { GetDC(tip) };
        let mut max_w = 220;
        for (line, _) in &lines {
            let lw = measure(hdc, f.f13, line);
            if lw > max_w {
                max_w = lw;
            }
        }
        unsafe {
            ReleaseDC(tip, hdc);
        }
        let w = (max_w + 34).max(250);
        let h = lines.len() as i32 * 22 + 22;
        let sw = unsafe { GetSystemMetrics(0) };
        let sh = unsafe { GetSystemMetrics(1) };
        let mut x = bx + bw / 2 - w / 2;
        if x < 8 {
            x = 8;
        }
        if x + w > sw - 8 {
            x = sw - w - 8;
        }
        let mut y = if by > sh / 2 { by - h - 8 } else { by + bh + 8 };
        if y < 8 {
            y = by + bh + 8;
        }
        if y + h > sh - 8 {
            y = sh - h - 8;
        }
        let was_visible = {
            let mut st = self.state.lock().unwrap();
            let v = st.tip_visible;
            st.tip_visible = true;
            v
        };
        unsafe {
            SetWindowPos(
                tip,
                -1isize as HWND,
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOOWNERZORDER,
            );
            if was_visible {
                InvalidateRect(tip, std::ptr::null(), 0);
            }
        }
    }

    fn hide_tip(&self) {
        let tip = self.tip_hwnd();
        let was = {
            let mut st = self.state.lock().unwrap();
            st.hover_bar = false;
            let v = st.tip_visible;
            st.tip_visible = false;
            v
        };
        if !tip.is_null() && was {
            unsafe {
                ShowWindow(tip, SW_HIDE);
            }
        }
    }

    fn on_bar_mouse_move(&self) {
        let bar = self.bar_hwnd();
        if bar.is_null() {
            return;
        }
        let mut tme: TRACKMOUSEEVENT = unsafe { std::mem::zeroed() };
        tme.cbSize = size_of::<TRACKMOUSEEVENT>() as u32;
        tme.dwFlags = TME_LEAVE;
        tme.hwndTrack = bar;
        unsafe {
            TrackMouseEvent(&mut tme);
        }
        let (need_show, bx, by, bw, bh) = {
            let mut st = self.state.lock().unwrap();
            let need = !st.hover_bar || !st.tip_visible;
            st.hover_bar = true;
            (need, st.bar_x, st.bar_y, st.bar_w, st.bar_h)
        };
        if need_show {
            self.update_tip(bx, by, bw, bh);
        }
    }

    fn paint_tip(&self) {
        let tip = self.tip_hwnd();
        if tip.is_null() {
            return;
        }
        unsafe {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(tip, &mut ps);
            let mut crc = r(0, 0, 0, 0);
            GetClientRect(tip, &mut crc);
            let w = crc.right.max(1);
            let h = crc.bottom.max(1);
            let memdc = CreateCompatibleDC(hdc);
            let bmp = CreateCompatibleBitmap(hdc, w, h);
            let oldbmp = SelectObject(memdc, bmp);
            fill_rect(memdc, r(0, 0, w, h), C_CARD);
            let f = fonts();
            stroke_round_rect(memdc, r(0, 0, w, h), C_CARD, C_BORDER, 8);
            let lines = self.tip_lines();
            for (i, (line, color)) in lines.iter().enumerate() {
                let font = if i == 0 { f.f14 } else { f.f13 };
                let c = if i == 0 { C_TEXT } else { *color };
                let ry = 11 + i as i32 * 22;
                txt(
                    memdc,
                    font,
                    line,
                    r(14, ry, w - 14, ry + 22),
                    c,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
            }
            BitBlt(hdc, 0, 0, w, h, memdc, 0, 0, SRCCOPY);
            SelectObject(memdc, oldbmp);
            DeleteObject(bmp);
            DeleteDC(memdc);
            EndPaint(tip, &ps);
        }
    }

    fn exit(&self) {
        self.exiting.store(true, Ordering::SeqCst);
        self.service.collector.flush();
        self.service.collector.stop();
        self.remove_tray();
        let bar = self.bar_hwnd();
        if !bar.is_null() {
            unsafe {
                DestroyWindow(bar);
            }
        }
        let main = self.main_hwnd();
        if !main.is_null() {
            unsafe {
                DestroyWindow(main);
            }
        } else {
            unsafe { PostQuitMessage(0) };
        }
    }

    /// 定位/显示/隐藏搜索输入框（仅在“文件搜索”页签显示）
    fn sync_search_edit(&self, focus: bool) {
        let edit = self.edit_hwnd();
        let main = self.main_hwnd();
        if edit.is_null() || main.is_null() {
            return;
        }
        let tab = self.state.lock().unwrap().tab;
        let mut rc = r(0, 0, 0, 0);
        unsafe {
            GetClientRect(main, &mut rc);
        }
        if tab == 3 && self.search.is_enabled() {
            let er = search_edit_rect(rc.right);
            let x = er.left;
            let y = er.top;
            let w = (er.right - er.left).max(120);
            let h = er.bottom - er.top;
            unsafe {
                SetWindowPos(
                    edit,
                    std::ptr::null_mut(),
                    x,
                    y,
                    w,
                    h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                ShowWindow(edit, SW_SHOW);
                if focus {
                    SetFocus(edit);
                }
            }
        } else {
            unsafe {
                ShowWindow(edit, SW_HIDE);
            }
        }
    }

    fn on_search_text_changed(&self) {
        let edit = self.edit_hwnd();
        if edit.is_null() {
            return;
        }
        let mut buf = [0u16; 512];
        let n = unsafe { GetWindowTextW(edit, buf.as_mut_ptr(), buf.len() as i32) };
        let n = n.max(0) as usize;
        let q = String::from_utf16_lossy(&buf[..n.min(buf.len() - 1)])
            .trim()
            .to_string();
        self.start_search(q);
    }

    fn start_search(&self, q: String) {
        let main = self.main_hwnd();
        self.clear_hover();
        if !self.search.is_enabled() {
            let mut st = self.state.lock().unwrap();
            st.search_query.clear();
            st.search_results.clear();
            st.search_truncated = false;
            st.search_scroll = 0;
            drop(st);
            unsafe {
                if !main.is_null() {
                    InvalidateRect(main, std::ptr::null(), 0);
                }
            }
            return;
        }
        // 新查询代次：取消仍在跑的旧查询线程
        let gen = self.search.next_query();
        let same_query = {
            let st = self.state.lock().unwrap();
            st.search_query == q && !q.is_empty()
        };
        {
            let mut st = self.state.lock().unwrap();
            st.search_query = q.clone();
            st.search_gen = gen;
            // 仅在新查询/清空时回到顶部；索引自动刷新重跑同一查询时保留当前滚动位置
            if !same_query {
                st.search_scroll = 0;
            }
            if q.is_empty() {
                st.search_results.clear();
                st.search_truncated = false;
            }
        }
        unsafe {
            if !main.is_null() {
                InvalidateRect(main, std::ptr::null(), 0);
            }
        }
        if q.is_empty() {
            return;
        }
        let app = self.clone_arc();
        std::thread::spawn(move || {
            let out = app.search.search(&q, 500, gen);
            if out.cancelled {
                return;
            }
            let err = out.error;
            {
                let mut st = app.state.lock().unwrap();
                if st.search_gen != gen {
                    return;
                }
                st.search_results = out.results;
                st.search_truncated = out.truncated;
                if let Some(e) = err {
                    st.search_results.clear();
                    st.search_truncated = false;
                    st.message = e;
                    st.message_color = C_RED;
                    st.message_until = Instant::now() + Duration::from_secs(5);
                }
                if !same_query {
                    st.search_scroll = 0;
                }
            }
            let m = app.main_hwnd();
            if !m.is_null() {
                unsafe {
                    InvalidateRect(m, std::ptr::null(), 0);
                }
            }
        });
    }

    fn clone_arc(&self) -> Arc<App> {
        global()
    }

    fn on_timer(&self) {
        self.refresh(false);
        self.update_bar(true);
        // 同步文件索引状态；有新变化且当前在搜索页时刷新搜索结果
        let (idx_total, idx_building, idx_note, idx_ver) = {
            let s = self.search.status.lock().unwrap();
            (
                s.total,
                s.building,
                s.note.clone(),
                self.search.version.load(Ordering::Relaxed),
            )
        };
        let mut rerun: Option<String> = None;
        {
            let mut st = self.state.lock().unwrap();
            st.index_total = idx_total;
            st.index_building = idx_building;
            st.index_note = idx_note;
            if st.index_version != idx_ver {
                st.index_version = idx_ver;
                if st.tab == 3 && self.search.is_enabled() && !st.search_query.is_empty() {
                    rerun = Some(st.search_query.clone());
                }
            }
        }
        if let Some(q) = rerun {
            self.start_search(q);
        }
        let (_tick, hover) = {
            let mut st = self.state.lock().unwrap();
            st.tick += 1;
            (st.tick, st.hover_bar && st.tip_visible)
        };
        let main = self.main_hwnd();
        let tip = self.tip_hwnd();
        unsafe {
            // 主窗口隐藏时不必排队重绘；可见时才刷新
            if !main.is_null() && IsWindowVisible(main) != 0 {
                InvalidateRect(main, std::ptr::null(), 0);
            }
            if hover && !tip.is_null() {
                InvalidateRect(tip, std::ptr::null(), 0);
            }
        }
    }

    /// 悬浮条按内容变化重绘：速度/CPU/内存/暂停状态未变化时不重绘，避免每 300ms 无意义刷屏
    fn refresh_bar_if_changed(&self) {
        let (uspeed, dspeed, paused) = self.service.collector.speed_state();
        let (cpu, mem_pct) = {
            let mut st = self.state.lock().unwrap();
            if st.last_cpu_sample.elapsed() >= Duration::from_millis(1500) {
                st.cpu.sample();
                st.mem_pct = st.cpu.mem().0;
                st.last_cpu_sample = Instant::now();
            }
            (st.cpu.cpu, st.mem_pct)
        };
        let changed = {
            let mut st = self.state.lock().unwrap();
            let cpu_on = st.cpu_mem_on;
            let sig = if paused {
                format!("paused|{}|{}|{}", cpu, mem_pct, cpu_on)
            } else {
                format!(
                    "{}|{}|{}|{}|{}",
                    fmt_speed_compact(dspeed),
                    fmt_speed_compact(uspeed),
                    cpu,
                    mem_pct,
                    cpu_on
                )
            };
            if st.bar_sig == sig {
                false
            } else {
                st.bar_sig = sig;
                true
            }
        };
        if changed {
            let bar = self.bar_hwnd();
            if !bar.is_null() && unsafe { IsWindowVisible(bar) } != 0 {
                unsafe {
                    InvalidateRect(bar, std::ptr::null(), 0);
                }
            }
        }
    }

    fn on_main_wheel(&self, delta: i32) {
        let main = self.main_hwnd();
        if main.is_null() {
            return;
        }
        self.clear_hover();
        let mut rc = r(0, 0, 0, 0);
        unsafe {
            GetClientRect(main, &mut rc);
        }
        let w = rc.right;
        let h = rc.bottom;
        let dir = if delta > 0 { -3i32 } else { 3i32 };
        {
            let mut st = self.state.lock().unwrap();
            match st.tab {
                0 => {
                    let tbl = proc_table_rect(w, h);
                    let (_, visible, _) = table_geom(tbl);
                    let total = st.snapshot.as_ref().map(|s| s.processes.len()).unwrap_or(0);
                    let max = total.saturating_sub(visible) as i32;
                    st.proc_scroll = (st.proc_scroll as i32 + dir).clamp(0, max) as usize;
                }
                1 => {
                    let bottom = daily_bottom_rect(w, h);
                    let (_, visible, _) = daily_apps_geom(bottom);
                    let total = st.apps.len();
                    let max = total.saturating_sub(visible) as i32;
                    st.app_scroll = (st.app_scroll as i32 + dir).clamp(0, max) as usize;
                }
                2 => {
                    let tbl = hist_table_rect(w, h);
                    let (_, visible, _) = table_geom(tbl);
                    let total = st.history_rows.len();
                    let max = total.saturating_sub(visible) as i32;
                    st.hist_scroll = (st.hist_scroll as i32 + dir).clamp(0, max) as usize;
                }
                _ => {
                    let tbl = search_table_rect(w, h);
                    let (_, visible, _) = table_geom(tbl);
                    let total = st.search_results.len();
                    let max = total.saturating_sub(visible) as i32;
                    st.search_scroll = (st.search_scroll as i32 + dir).clamp(0, max) as usize;
                }
            }
        }
        unsafe { InvalidateRect(main, std::ptr::null(), 0) };
    }

    fn focus_after_hotkey_capture(&self) {
        let tab = self.state.lock().unwrap().tab;
        let main = self.main_hwnd();
        if tab == 3 && self.search.is_enabled() {
            self.sync_search_edit(true);
        } else if !main.is_null() {
            unsafe {
                SetFocus(main);
            }
        }
    }

    fn finish_hotkey_capture(&self, msg: &str, color: u32) {
        {
            let mut st = self.state.lock().unwrap();
            st.capturing_hotkey = false;
            if !msg.is_empty() {
                st.message = msg.to_string();
                st.message_color = color;
                st.message_until = Instant::now() + Duration::from_secs(5);
            }
        }
        self.focus_after_hotkey_capture();
        let main = self.main_hwnd();
        if !main.is_null() {
            unsafe { InvalidateRect(main, std::ptr::null(), 1) };
        }
    }

    /// 主窗口收到按键且处于快捷键录制状态时处理；返回 true 表示已消费该消息
    fn on_capture_key(&self, vk: u32) -> bool {
        if !self.state.lock().unwrap().capturing_hotkey {
            return false;
        }
        // 单独按修饰键时继续等待主键
        if matches!(
            vk,
            0x10 | 0x11 | 0x12 | 0x5B | 0x5C | 0xA0..=0xA5
        ) {
            return true;
        }
        if vk == VK_ESCAPE {
            self.finish_hotkey_capture("已取消修改截图快捷键", C_SUB);
            return true;
        }
        if crate::shot::vk_name(vk).is_none() {
            self.set_message(
                "不支持的按键，请使用 F1-F12、字母、数字或功能键（Esc 取消）",
                C_ORANGE,
            );
            let main = self.main_hwnd();
            if !main.is_null() {
                unsafe { InvalidateRect(main, std::ptr::null(), 1) };
            }
            return true;
        }
        let mut mods = 0u32;
        unsafe {
            if (GetKeyState(VK_CONTROL) as u16 & 0x8000) != 0 {
                mods |= MOD_CONTROL;
            }
            if (GetKeyState(VK_MENU) as u16 & 0x8000) != 0 {
                mods |= MOD_ALT;
            }
            if (GetKeyState(VK_SHIFT) as u16 & 0x8000) != 0 {
                mods |= MOD_SHIFT;
            }
        }
        let main = self.main_hwnd();
        match crate::shot::set_hotkey(main, mods, vk) {
            Ok(()) => {
                save_screenshot_hotkey(mods, vk);
                let label = crate::shot::hotkey_label(mods, vk);
                self.finish_hotkey_capture(&format!("截图快捷键已修改为 {}", label), C_BLUE);
            }
            Err(e) => {
                self.set_message(&e, C_RED);
                if !main.is_null() {
                    unsafe { InvalidateRect(main, std::ptr::null(), 1) };
                }
            }
        }
        true
    }

    fn cancel_capture_on_blur(&self) {
        let mut st = self.state.lock().unwrap();
        if st.capturing_hotkey {
            st.capturing_hotkey = false;
            st.message = "已取消修改截图快捷键".to_string();
            st.message_color = C_SUB;
            st.message_until = Instant::now() + Duration::from_secs(5);
            drop(st);
            let main = self.main_hwnd();
            if !main.is_null() {
                unsafe { InvalidateRect(main, std::ptr::null(), 1) };
            }
        }
    }

    fn on_main_click(&self, x: i32, y: i32) {
        let main = self.main_hwnd();
        if main.is_null() {
            return;
        }
        self.clear_hover();
        let mut rc = r(0, 0, 0, 0);
        unsafe {
            GetClientRect(main, &mut rc);
        }
        let w = rc.right;
        let h = rc.bottom;
        // 截图快捷键按钮：点击后等待按下新快捷键
        let hk_rc = hotkey_rect(w);
        if x >= hk_rc.left && x <= hk_rc.right && y >= hk_rc.top && y <= hk_rc.bottom {
            let now = {
                let mut st = self.state.lock().unwrap();
                st.capturing_hotkey = !st.capturing_hotkey;
                st.capturing_hotkey
            };
            if now {
                unsafe {
                    SetFocus(main);
                }
                self.set_message("请按下新的截图快捷键（Esc 取消）", C_BLUE);
            } else {
                self.focus_after_hotkey_capture();
            }
            unsafe { InvalidateRect(main, std::ptr::null(), 1) };
            return;
        }
        if self.state.lock().unwrap().capturing_hotkey {
            let mut st = self.state.lock().unwrap();
            st.capturing_hotkey = false;
            drop(st);
            unsafe { InvalidateRect(main, std::ptr::null(), 1) };
        }
        // 页签
        if (64..=108).contains(&y) {
            for i in 0..4 {
                let left = 24 + i as i32 * 104;
                if x >= left && x <= left + 96 {
                    {
                        let mut st = self.state.lock().unwrap();
                        st.tab = i;
                        st.last_daily = Instant::now() - Duration::from_secs(10);
                        st.last_history = Instant::now() - Duration::from_secs(10);
                    }
                    self.refresh(false);
                    self.sync_search_edit(true);
                    unsafe { InvalidateRect(main, std::ptr::null(), 1) };
                    return;
                }
            }
        }
        // 文件搜索页：清空 / 关闭搜索按钮（其余页签无此按钮）
        if self.state.lock().unwrap().tab == 3 {
            let tg = search_toggle_rect(w);
            if x >= tg.left && x <= tg.right && y >= tg.top && y <= tg.bottom {
                if self.search.is_enabled() {
                    self.search.set_enabled(false);
                    save_search_enabled(false);
                    let edit = self.edit_hwnd();
                    if !edit.is_null() {
                        let empty = wide("");
                        unsafe {
                            SetWindowTextW(edit, empty.as_ptr());
                        }
                    }
                    {
                        let mut st = self.state.lock().unwrap();
                        st.search_query.clear();
                        st.search_results.clear();
                        st.search_truncated = false;
                        st.search_scroll = 0;
                        st.index_total = 0;
                        st.index_building = false;
                        st.index_note.clear();
                    }
                    self.sync_search_edit(false);
                    self.set_message("文件搜索已关闭，已停止全盘索引", C_BLUE);
                } else {
                    self.search.set_enabled(true);
                    save_search_enabled(true);
                    {
                        let mut st = self.state.lock().unwrap();
                        st.index_building = true;
                        st.index_total = 0;
                        st.index_note.clear();
                    }
                    self.sync_search_edit(true);
                    self.set_message("文件搜索已开启，正在建立索引", C_BLUE);
                }
                unsafe { InvalidateRect(main, std::ptr::null(), 1) };
                return;
            }
            let clr = search_clear_rect(w);
            if self.search.is_enabled()
                && x >= clr.left
                && x <= clr.right
                && y >= clr.top
                && y <= clr.bottom
            {
                let edit = self.edit_hwnd();
                if !edit.is_null() {
                    let empty = wide("");
                    unsafe {
                        SetWindowTextW(edit, empty.as_ptr());
                        SetFocus(edit);
                    }
                }
                self.start_search(String::new());
                unsafe { InvalidateRect(main, std::ptr::null(), 0) };
                return;
            }
        }
        // 顶部操作区（文件搜索页不显示这些流量相关按钮）
        if self.state.lock().unwrap().tab != 3 && (OPS_Y1..=OPS_Y2 + 2).contains(&y) {
            let (pause_btn, cpu_btn, refresh_btn, clear, check) = ops_rects(w);
            if x >= check.left && x <= check.right {
                let want = {
                    let st = self.state.lock().unwrap();
                    !st.autostart_enabled
                };
                match autostart::set_enabled(want) {
                    Ok(()) => {
                        {
                            let mut st = self.state.lock().unwrap();
                            st.autostart_enabled = want;
                        }
                        self.set_message(if want { "已开启开机自启动" } else { "已关闭开机自启动" }, C_BLUE);
                    }
                    Err(e) => self.set_message(&e, C_RED),
                }
                unsafe { InvalidateRect(main, std::ptr::null(), 1) };
                return;
            }
            if x >= clear.left && x <= clear.right {
                let title = wide("确认清理");
                let text = wide("确定要清空全部历史流量统计记录吗？此操作不可撤销。");
                let ans = unsafe { MessageBoxW(main, text.as_ptr(), title.as_ptr(), 0x134) };
                if ans == 6 {
                    let _ = self.service.clear();
                    self.refresh(true);
                    self.set_message("历史记录已清空", C_BLUE);
                    unsafe { InvalidateRect(main, std::ptr::null(), 1) };
                }
                return;
            }
            if x >= refresh_btn.left && x <= refresh_btn.right {
                self.refresh(true);
                self.set_message("数据已刷新", C_BLUE);
                unsafe { InvalidateRect(main, std::ptr::null(), 1) };
                return;
            }
            if x >= pause_btn.left && x <= pause_btn.right {
                let paused = self.service.collector.toggle_pause();
                self.refresh(true);
                self.set_message(if paused { "流量监控已关闭" } else { "流量监控已开启" }, if paused { C_ORANGE } else { C_BLUE });
                // 关闭时立刻收起悬浮条的流量部分（CPU/内存仍显示则保留），开启时立刻恢复
                self.update_bar(false);
                unsafe {
                    let bar = self.bar_hwnd();
                    if !bar.is_null() && IsWindowVisible(bar) != 0 {
                        InvalidateRect(bar, std::ptr::null(), 0);
                    }
                    InvalidateRect(main, std::ptr::null(), 1);
                }
                return;
            }
            if x >= cpu_btn.left && x <= cpu_btn.right {
                let now_on = {
                    let mut st = self.state.lock().unwrap();
                    st.cpu_mem_on = !st.cpu_mem_on;
                    st.cpu_mem_on
                };
                self.set_message(if now_on { "CPU/内存显示已开启" } else { "CPU/内存显示已关闭" }, if now_on { C_BLUE } else { C_ORANGE });
                // 与“关闭流量监控”独立：只影响悬浮条上的 CPU/内存部分
                self.update_bar(false);
                unsafe {
                    let bar = self.bar_hwnd();
                    if !bar.is_null() && IsWindowVisible(bar) != 0 {
                        InvalidateRect(bar, std::ptr::null(), 0);
                    }
                    InvalidateRect(main, std::ptr::null(), 1);
                }
                return;
            }
        }
        // 历史汇总页的日/月/年按钮
        {
            let tab = self.state.lock().unwrap().tab;
            if tab == 2 && (282..=322).contains(&y) {
                for i in 0..3 {
                    let left = 24 + i as i32 * 76;
                    if x >= left && x <= left + 68 {
                        {
                            let mut st = self.state.lock().unwrap();
                            if st.history_by != i {
                                st.history_by = i;
                                st.last_history = Instant::now() - Duration::from_secs(10);
                            }
                        }
                        self.refresh(false);
                        unsafe { InvalidateRect(main, std::ptr::null(), 1) };
                        return;
                    }
                }
            }
        }
        // 列表滚动条：按住滑块拖动；点击轨道空白处翻一页
        {
            let mut st = self.state.lock().unwrap();
            let info = match st.tab {
                0 => {
                    let tbl = proc_table_rect(w, h);
                    let (_, visible, track) = table_geom(tbl);
                    let total = st.snapshot.as_ref().map(|s| s.processes.len()).unwrap_or(0);
                    (track, visible, total, st.proc_scroll)
                }
                1 => {
                    let bottom = daily_bottom_rect(w, h);
                    let (_, visible, track) = daily_apps_geom(bottom);
                    (track, visible, st.apps.len(), st.app_scroll)
                }
                2 => {
                    let tbl = hist_table_rect(w, h);
                    let (_, visible, track) = table_geom(tbl);
                    (track, visible, st.history_rows.len(), st.hist_scroll)
                }
                _ => {
                    let tbl = search_table_rect(w, h);
                    let (_, visible, track) = table_geom(tbl);
                    (track, visible, st.search_results.len(), st.search_scroll)
                }
            };
            let (track, visible, total, offset) = info;
            if visible > 0
                && total > visible
                && x >= track.left - 2
                && x <= track.right + 6
                && y >= track.top
                && y <= track.bottom
            {
                let (thumb_top, thumb_h, _, max_off) = scrollbar_geom(track, total, visible, offset);
                if y >= thumb_top && y <= thumb_top + thumb_h {
                    // 按住滑块，进入拖动
                    st.drag_kind = st.tab + 1;
                    st.drag_grab = y - thumb_top;
                    drop(st);
                    unsafe {
                        SetCapture(main);
                    }
                    return;
                }
                // 点击轨道：上翻 / 下翻一页
                let step = visible.saturating_sub(1).max(1) as i32;
                let new_off = if y < thumb_top {
                    (offset as i32 - step).clamp(0, max_off as i32)
                } else {
                    (offset as i32 + step).clamp(0, max_off as i32)
                } as usize;
                match st.tab {
                    0 => st.proc_scroll = new_off,
                    1 => st.app_scroll = new_off,
                    2 => st.hist_scroll = new_off,
                    _ => st.search_scroll = new_off,
                }
                drop(st);
                unsafe { InvalidateRect(main, std::ptr::null(), 0) };
            }
        }
        // 文件搜索页：双击结果行打开文件/文件夹
        {
            let mut st = self.state.lock().unwrap();
            if st.tab == 3 {
                let tbl = search_table_rect(w, h);
                let (rows_top, visible, _) = table_geom(tbl);
                let total = st.search_results.len();
                let off = st.search_scroll.min(total.saturating_sub(visible));
                let mut hit: Option<usize> = None;
                if visible > 0
                    && x >= tbl.left
                    && x <= tbl.right - 18
                    && y >= rows_top
                    && y < rows_top + visible as i32 * ROW_H
                {
                    let i = ((y - rows_top) / ROW_H) as usize;
                    if off + i < total {
                        hit = Some(off + i);
                    }
                }
                if let Some(row) = hit {
                    let now = Instant::now();
                    let dbl = st.last_click_row == row
                        && now.duration_since(st.last_click_time) <= Duration::from_millis(500);
                    if dbl {
                        // 防止三击重复打开
                        st.last_click_time = now - Duration::from_secs(10);
                        let path = st.search_results[row].path.clone();
                        drop(st);
                        open_path(&path);
                        return;
                    }
                    st.last_click_time = now;
                    st.last_click_row = row;
                }
            }
        }
    }

    fn on_main_mouse_move(&self, wp: WPARAM, y: i32) {
        let kind = {
            let mut st = self.state.lock().unwrap();
            if st.drag_kind != 0 && (wp & 0x0001) == 0 {
                // 左键已松开（例如拖动中丢失捕获），结束拖动
                st.drag_kind = 0;
                unsafe { ReleaseCapture() };
                0
            } else {
                st.drag_kind
            }
        };
        if kind == 0 {
            return;
        }
        let main = self.main_hwnd();
        if main.is_null() {
            return;
        }
        let mut rc = r(0, 0, 0, 0);
        unsafe {
            GetClientRect(main, &mut rc);
        }
        let w = rc.right;
        let h = rc.bottom;
        let mut st = self.state.lock().unwrap();
        let grab = st.drag_grab;
        let (track, visible, total) = match kind {
            1 => {
                let (_, visible, track) = table_geom(proc_table_rect(w, h));
                let total = st.snapshot.as_ref().map(|s| s.processes.len()).unwrap_or(0);
                (track, visible, total)
            }
            2 => {
                let (_, visible, track) = daily_apps_geom(daily_bottom_rect(w, h));
                (track, visible, st.apps.len())
            }
            3 => {
                let (_, visible, track) = table_geom(hist_table_rect(w, h));
                (track, visible, st.history_rows.len())
            }
            _ => {
                let (_, visible, track) = table_geom(search_table_rect(w, h));
                (track, visible, st.search_results.len())
            }
        };
        if visible == 0 || total <= visible {
            return;
        }
        let th = (track.bottom - track.top).max(1);
        let max_off = total - visible;
        let thumb_h = (((th as f64) * visible as f64 / total as f64).round() as i32).clamp(24, th);
        let usable = (th - thumb_h).max(1);
        let rel = (y - grab - track.top).clamp(0, usable);
        let off = ((rel as f64 / usable as f64) * max_off as f64).round() as usize;
        match kind {
            1 => st.proc_scroll = off,
            2 => st.app_scroll = off,
            3 => st.hist_scroll = off,
            _ => st.search_scroll = off,
        }
        drop(st);
        unsafe { InvalidateRect(main, std::ptr::null(), 0) };
    }

    /// 文件搜索页：右键结果行复制完整路径
    fn on_main_right_click(&self, x: i32, y: i32) {
        let main = self.main_hwnd();
        if main.is_null() {
            return;
        }
        let mut rc = r(0, 0, 0, 0);
        unsafe {
            GetClientRect(main, &mut rc);
        }
        let w = rc.right;
        let h = rc.bottom;
        let hit = {
            let st = self.state.lock().unwrap();
            if st.tab != 3 {
                None
            } else {
                let tbl = search_table_rect(w, h);
                let (rows_top, visible, _) = table_geom(tbl);
                let total = st.search_results.len();
                let off = st.search_scroll.min(total.saturating_sub(visible));
                let mut res = None;
                if visible > 0
                    && x >= tbl.left
                    && x <= tbl.right
                    && y >= rows_top
                    && y < rows_top + visible as i32 * ROW_H
                {
                    let i = ((y - rows_top) / ROW_H) as usize;
                    if off + i < total {
                        res = Some(st.search_results[off + i].path.clone());
                    }
                }
                res
            }
        };
        if let Some(path) = hit {
            let cmd = unsafe {
                let menu = CreatePopupMenu();
                let open_folder = wide("打开所在文件夹");
                let copy_txt = wide("复制路径");
                AppendMenuW(menu, MF_STRING, 3001, open_folder.as_ptr());
                AppendMenuW(menu, MF_STRING, 3002, copy_txt.as_ptr());
                let mut pt = POINT { x: 0, y: 0 };
                GetCursorPos(&mut pt);
                SetForegroundWindow(main);
                let cmd = TrackPopupMenu(
                    menu,
                    TPM_RETURNCMD | TPM_RIGHTBUTTON,
                    pt.x,
                    pt.y,
                    0,
                    main,
                    std::ptr::null(),
                );
                DestroyMenu(menu);
                cmd
            };
            match cmd {
                3001 => {
                    reveal_in_explorer(&path);
                    self.set_message("已在资源管理器中打开所在文件夹", C_BLUE);
                }
                3002 => {
                    copy_to_clipboard(main, &path);
                    self.set_message(&format!("已复制路径：{}", path), C_BLUE);
                }
                _ => return,
            }
            unsafe { InvalidateRect(main, std::ptr::null(), 1) };
        }
    }

    fn on_main_lbutton_up(&self) {
        let was = {
            let mut st = self.state.lock().unwrap();
            let k = st.drag_kind;
            st.drag_kind = 0;
            k
        };
        if was != 0 {
            unsafe {
                ReleaseCapture();
            }
        }
    }

    fn on_tray(&self, lp: LPARAM) {
        let msg = lp as u32;
        match msg {
            WM_LBUTTONUP => self.show_main(),
            WM_LBUTTONDBLCLK => self.show_main(),
            WM_RBUTTONUP => self.show_menu(),
            _ => {}
        }
    }

    fn show_menu(&self) {
        let hwnd = self.main_hwnd();
        let paused = self.service.collector.is_paused();
        let cpu_on = self.state.lock().unwrap().cpu_mem_on;
        unsafe {
            let menu = CreatePopupMenu();
            let open = wide("打开主面板");
            let toggle = wide(if paused { "开启流量监控" } else { "关闭流量监控" });
            let cpu_txt = wide(if cpu_on { "关闭CPU内存显示" } else { "开启CPU内存显示" });
            let exit_txt = wide("退出");
            let auto_txt = wide("开机自启动");
            let auto_on = autostart::is_enabled();
            AppendMenuW(menu, MF_STRING, 1001, open.as_ptr());
            AppendMenuW(menu, MF_STRING, 1002, toggle.as_ptr());
            AppendMenuW(
                menu,
                MF_STRING | if cpu_on { MF_CHECKED } else { 0 },
                1006,
                cpu_txt.as_ptr(),
            );
            AppendMenuW(
                menu,
                MF_STRING | if auto_on { MF_CHECKED } else { 0 },
                1004,
                auto_txt.as_ptr(),
            );
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            AppendMenuW(menu, MF_STRING, 1003, exit_txt.as_ptr());
            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            SetForegroundWindow(hwnd);
            let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, std::ptr::null());
            DestroyMenu(menu);
            match cmd {
                1001 => self.show_main(),
                1002 => {
                    let p = self.service.collector.toggle_pause();
                    self.refresh(true);
                    self.set_message(if p { "流量监控已关闭" } else { "流量监控已开启" }, if p { C_ORANGE } else { C_BLUE });
                    // 只收起/恢复悬浮条上的流量部分，CPU/内存显示按自己的开关决定
                    self.update_bar(false);
                    InvalidateRect(hwnd, std::ptr::null(), 1);
                    let bar = self.bar_hwnd();
                    if !bar.is_null() && IsWindowVisible(bar) != 0 {
                        InvalidateRect(bar, std::ptr::null(), 0);
                    }
                }
                1006 => {
                    let now_on = {
                        let mut st = self.state.lock().unwrap();
                        st.cpu_mem_on = !st.cpu_mem_on;
                        st.cpu_mem_on
                    };
                    self.set_message(if now_on { "CPU/内存显示已开启" } else { "CPU/内存显示已关闭" }, if now_on { C_BLUE } else { C_ORANGE });
                    // 只收起/恢复悬浮条上的 CPU/内存部分，与流量监控开关互不影响
                    self.update_bar(false);
                    InvalidateRect(hwnd, std::ptr::null(), 1);
                    let bar = self.bar_hwnd();
                    if !bar.is_null() && IsWindowVisible(bar) != 0 {
                        InvalidateRect(bar, std::ptr::null(), 0);
                    }
                }
                1003 => self.exit(),
                1004 => {
                    let want = !auto_on;
                    match autostart::set_enabled(want) {
                        Ok(()) => {
                            {
                                let mut st = self.state.lock().unwrap();
                                st.autostart_enabled = want;
                            }
                            self.set_message(
                                if want { "已开启开机自启动" } else { "已关闭开机自启动" },
                                C_BLUE,
                            );
                            InvalidateRect(hwnd, std::ptr::null(), 1);
                        }
                        Err(e) => {
                            {
                                let mut st = self.state.lock().unwrap();
                                st.message = e;
                                st.message_color = C_RED;
                                st.message_until = Instant::now() + Duration::from_secs(4);
                            }
                            let title = wide("开机自启动");
                            let body = wide(&self.state.lock().unwrap().message.clone());
                            MessageBoxW(hwnd, body.as_ptr(), title.as_ptr(), 0x40);
                            InvalidateRect(hwnd, std::ptr::null(), 1);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn paint_main(&self) {
        let hwnd = self.main_hwnd();
        if hwnd.is_null() {
            return;
        }
        unsafe {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut crc = r(0, 0, 0, 0);
            GetClientRect(hwnd, &mut crc);
            let w = crc.right.max(1);
            let h = crc.bottom.max(1);
            let memdc = CreateCompatibleDC(hdc);
            let bmp = CreateCompatibleBitmap(hdc, w, h);
            let oldbmp = SelectObject(memdc, bmp);
            fill_rect(memdc, r(0, 0, w, h), C_BG);
            self.draw_main(memdc, w, h);
            BitBlt(hdc, 0, 0, w, h, memdc, 0, 0, SRCCOPY);
            SelectObject(memdc, oldbmp);
            DeleteObject(bmp);
            DeleteDC(memdc);
            EndPaint(hwnd, &ps);
        }
    }

    fn draw_main(&self, hdc: HDC, w: i32, h: i32) {
        let f = fonts();
        let st = self.state.lock().unwrap();
        let paused = st.snapshot.as_ref().map(|s| s.paused).unwrap_or(false);
        let precise = st.snapshot.as_ref().map(|s| s.mode == "precise").unwrap_or(false);
        // 头部
        txt(hdc, f.f22b, "流量监控", r(24, 6, 280, 44), C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
        txt(
            hdc,
            f.f12,
            &format!("Rust 原生版 · 本地运行 · {} 截图 · 端口 {}", crate::shot::current_label(), self.port),
            r(24, 42, 460, 64),
            C_SUB,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
        // 模式标签
        let pill = r(w - 204, 14, w - 24, 48);
        if precise {
            round_rect(hdc, pill, C_BLUE_SOFT, 17);
            txt(hdc, f.f12, "精确模式", r(pill.left, pill.top, pill.right, pill.bottom), C_BLUE, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        } else {
            round_rect(hdc, pill, rgb(254, 243, 199), 17);
            txt(hdc, f.f12, "基础模式（需管理员）", r(pill.left, pill.top, pill.right, pill.bottom), C_ORANGE, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }
        // 页签
        let tabs = ["实时监控", "每日统计", "历史汇总", "文件搜索"];
        for (i, name) in tabs.iter().enumerate() {
            let left = 24 + i as i32 * 104;
            let active = st.tab == i;
            txt(
                hdc,
                if active { f.f15b } else { f.f14 },
                name,
                r(left, 66, left + 96, 102),
                if active { C_BLUE } else { C_SUB },
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
            if active {
                round_rect(hdc, r(left + 14, 100, left + 82, 103), C_BLUE, 2);
            }
        }
        let hk_label = if st.capturing_hotkey {
            "请按下新快捷键（Esc 取消）".to_string()
        } else {
            format!("截图快捷键：{}", crate::shot::current_label())
        };
        draw_button(hdc, f, hotkey_rect(w), &hk_label, st.capturing_hotkey);
        fill_rect(hdc, r(24, 104, w - 24, 105), C_BORDER);

        // 操作区（文件搜索页签不展示流量相关按钮）
        if st.tab != 3 {
            let status = if !st.message.is_empty() && Instant::now() < st.message_until {
                st.message.clone()
            } else if paused {
                "流量监控已关闭（不再统计流量）".to_string()
            } else {
                let up = st.snapshot.as_ref().map(|s| s.uptime).unwrap_or(0);
                let hh = up / 3600;
                let mm = (up % 3600) / 60;
                let ss = up % 60;
                format!("运行中 · 已运行 {:02}:{:02}:{:02}", hh, mm, ss)
            };
            let status_color = if !st.message.is_empty() && Instant::now() < st.message_until {
                st.message_color
            } else if paused {
                C_ORANGE
            } else {
                C_SUB
            };
            let (pause_btn, cpu_btn, refresh_btn, clear, check) = ops_rects(w);
            txt(hdc, f.f13, &status, r(24, OPS_Y1, cpu_btn.left - 10, OPS_Y2), status_color, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);

            draw_button(hdc, f, pause_btn, if paused { "开启流量监控" } else { "关闭流量监控" }, true);
            draw_button(hdc, f, cpu_btn, if st.cpu_mem_on { "关闭CPU内存" } else { "开启CPU内存" }, false);
            draw_button(hdc, f, refresh_btn, "刷新", false);
            draw_button(hdc, f, clear, "清空记录", false);
            // 复选框
            let box_rc = r(check.left + 2, check.top + 7, check.left + 22, check.top + 27);
            if st.autostart_enabled {
                round_rect(hdc, box_rc, C_BLUE, 5);
                txt(hdc, f.f12, "✓", r(box_rc.left, box_rc.top - 1, box_rc.right, box_rc.bottom), rgb(255, 255, 255), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            } else {
                stroke_round_rect(hdc, box_rc, C_CARD, C_BORDER, 5);
            }
            txt(hdc, f.f13, "开机自启动", r(box_rc.right + 6, check.top, check.right, check.bottom), C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
        }

        match st.tab {
            0 => self.draw_realtime(hdc, &st, w, h),
            1 => self.draw_daily(hdc, &st, w, h),
            2 => self.draw_history(hdc, &st, w, h),
            _ => self.draw_search(hdc, &st, w, h),
        }
    }

    fn draw_realtime(&self, hdc: HDC, st: &UiState, w: i32, h: i32) {
        let f = fonts();
        let (down, up, dspeed, uspeed, precise) = match &st.snapshot {
            Some(s) => (s.today_down, s.today_up, s.down_speed, s.up_speed, s.mode == "precise"),
            None => (0, 0, 0.0, 0.0, false),
        };
        let gap = 16;
        let cw = (w - 48 - gap * 2) / 3;
        let y = CONTENT_TOP;
        let card_h = 100;
        let cards = [
            ("今日下载", fmt_bytes_u(down), C_GREEN, "本次运行累计统计"),
            ("今日上传", fmt_bytes_u(up), C_ORANGE, "本次运行累计统计"),
        ];
        for (i, (title, val, color, sub)) in cards.iter().enumerate() {
            let rc = r(24 + i as i32 * (cw + gap), y, 24 + i as i32 * (cw + gap) + cw, y + card_h);
            stroke_round_rect(hdc, rc, C_CARD, C_BORDER, 12);
            txt(hdc, f.f13, title, r(rc.left + 18, rc.top + 12, rc.right - 16, rc.top + 36), C_SUB, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
            txt(hdc, f.f28b, val, r(rc.left + 18, rc.top + 36, rc.right - 16, rc.top + 78), *color, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
            txt(hdc, f.f11, sub, r(rc.left + 18, rc.top + 78, rc.right - 16, rc.top + 98), C_SUB, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
        }
        let rc = r(24 + 2 * (cw + gap), y, w - 24, y + card_h);
        stroke_round_rect(hdc, rc, C_CARD, C_BORDER, 12);
        txt(hdc, f.f13, "实时速度", r(rc.left + 18, rc.top + 12, rc.right - 16, rc.top + 36), C_SUB, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
        txt(
            hdc,
            f.f16b,
            &format!("↓ {}", fmt_speed(dspeed)),
            r(rc.left + 18, rc.top + 36, rc.right - 16, rc.top + 66),
            C_GREEN,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
        txt(
            hdc,
            f.f16b,
            &format!("↑ {}", fmt_speed(uspeed)),
            r(rc.left + 18, rc.top + 66, rc.right - 16, rc.top + 96),
            C_ORANGE,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );

        // 进程表
        let tbl = proc_table_rect(w, h);
        if tbl.bottom > tbl.top + 40 {
            stroke_round_rect(hdc, tbl, C_CARD, C_BORDER, 12);
            let head_h = HEAD_H;
            fill_rect(hdc, r(tbl.left + 1, tbl.top + 1, tbl.right - 1, tbl.top + head_h), rgb(248, 250, 252));
            let cols = [
                ("进程", tbl.left + 18, 200, DT_LEFT),
                ("下载速度", tbl.left + 230, 110, DT_RIGHT),
                ("上传速度", tbl.left + 345, 110, DT_RIGHT),
                ("下载总量", tbl.left + 465, 120, DT_RIGHT),
                ("上传总量", tbl.left + 590, 120, DT_RIGHT),
                ("连接数", tbl.right - 112, 84, DT_RIGHT),
            ];
            for (name, x, cw2, align) in cols {
                txt(hdc, f.f12, name, r(x, tbl.top, x + cw2, tbl.top + head_h), C_SUB, align | DT_VCENTER | DT_SINGLELINE);
            }
            fill_rect(hdc, r(tbl.left + 1, tbl.top + head_h, tbl.right - 1, tbl.top + head_h + 1), C_BORDER);
            let procs = st.snapshot.as_ref().map(|s| s.processes.as_slice()).unwrap_or(&[]);
            if procs.is_empty() {
                let msg = if precise {
                    "暂无进程级流量数据，正在等待网络活动…"
                } else if !st.snapshot.as_ref().map(|s| s.admin).unwrap_or(false) {
                    "未以管理员身份运行，仅统计系统级流量；以管理员身份启动可启用进程级精确统计"
                } else {
                    "抓包服务尚未就绪，正在等待数据…"
                };
                txt(hdc, f.f13, msg, r(tbl.left + 18, tbl.top + 60, tbl.right - 18, tbl.bottom - 20), C_SUB, DT_CENTER | DT_VCENTER | DT_WORDBREAK);
            } else {
                let (rows_top, visible, track) = table_geom(tbl);
                let total = procs.len();
                let off = st.proc_scroll.min(total.saturating_sub(visible));
                for (i, p) in procs.iter().skip(off).take(visible).enumerate() {
                    let idx = off + i;
                    let ry = rows_top + i as i32 * ROW_H;
                    if idx % 2 == 1 {
                        fill_rect(hdc, r(tbl.left + 1, ry, tbl.right - 1, ry + ROW_H), rgb(249, 250, 252));
                    }
                    txt(hdc, f.f13, &p.name, r(tbl.left + 18, ry, tbl.left + 220, ry + ROW_H), C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
                    let d_spd = p.down_speed.map(fmt_speed).unwrap_or_else(|| "--".into());
                    let u_spd = p.up_speed.map(fmt_speed).unwrap_or_else(|| "--".into());
                    let d_tot = p.down_total.map(fmt_bytes_u).unwrap_or_else(|| "--".into());
                    let u_tot = p.up_total.map(fmt_bytes_u).unwrap_or_else(|| "--".into());
                    txt(hdc, f.f12, &d_spd, r(tbl.left + 230, ry, tbl.left + 340, ry + ROW_H), C_GREEN, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
                    txt(hdc, f.f12, &u_spd, r(tbl.left + 345, ry, tbl.left + 455, ry + ROW_H), C_ORANGE, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
                    txt(hdc, f.f12, &d_tot, r(tbl.left + 465, ry, tbl.left + 585, ry + ROW_H), C_SUB, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
                    txt(hdc, f.f12, &u_tot, r(tbl.left + 590, ry, tbl.left + 710, ry + ROW_H), C_SUB, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
                    txt(hdc, f.f12, &p.connections.to_string(), r(tbl.right - 112, ry, tbl.right - 26, ry + ROW_H), C_SUB, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
                }
                draw_scrollbar(hdc, track, total, visible, off);
            }
        }
    }

    fn draw_daily(&self, hdc: HDC, st: &UiState, w: i32, h: i32) {
        let f = fonts();
        let y = CONTENT_TOP;
        let content_h = h - 24 - y;
        let left_w = (w - 48) * 55 / 100;
        let top_h = DAILY_TOP_H;
        let left = r(24, y, 24 + left_w, y + top_h);
        let right = r(left.right + 16, y, w - 24, y + top_h);
        draw_bar_chart_daily(hdc, f, left, "近 7 天流量", &st.daily_days);
        draw_bar_chart_hourly(hdc, f, right, "今日 24 小时分布", &st.hourly);

        let bottom = daily_bottom_rect(w, h);
        if bottom.bottom > bottom.top + 40 && content_h > 100 {
            stroke_round_rect(hdc, bottom, C_CARD, C_BORDER, 12);
            txt(hdc, f.f15b, "近 7 天应用流量排行", r(bottom.left + 18, bottom.top + 10, bottom.right - 18, bottom.top + 42), C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
            let hy = bottom.top + 44;
            let cols = [
                ("排名", bottom.left + 18, 48, DT_LEFT),
                ("进程", bottom.left + 76, 260, DT_LEFT),
                ("上传", bottom.left + 360, 120, DT_RIGHT),
                ("下载", bottom.left + 500, 120, DT_RIGHT),
                ("合计", bottom.left + 640, 120, DT_RIGHT),
            ];
            for (name, x, cw, align) in cols {
                txt(hdc, f.f12, name, r(x, hy, x + cw, hy + 30), C_SUB, align | DT_VCENTER | DT_SINGLELINE);
            }
            fill_rect(hdc, r(bottom.left + 1, hy + 31, bottom.right - 1, hy + 32), C_BORDER);
            if st.apps.is_empty() {
                txt(
                    hdc,
                    f.f13,
                    "暂无应用流量统计（需要以管理员身份运行并开启 ETW 监听）",
                    r(bottom.left + 18, hy + 40, bottom.right - 18, bottom.bottom - 14),
                    C_SUB,
                    DT_CENTER | DT_VCENTER | DT_WORDBREAK,
                );
            } else {
                let (rows_top, visible, track) = daily_apps_geom(bottom);
                let total = st.apps.len();
                let off = st.app_scroll.min(total.saturating_sub(visible));
                for (i, a) in st.apps.iter().skip(off).take(visible).enumerate() {
                    let idx = off + i;
                    let ry = rows_top + i as i32 * ROW_H;
                    if idx % 2 == 1 {
                        fill_rect(hdc, r(bottom.left + 1, ry, bottom.right - 1, ry + ROW_H), rgb(249, 250, 252));
                    }
                    txt(hdc, f.f12, &format!("{}", idx + 1), r(bottom.left + 18, ry, bottom.left + 70, ry + ROW_H), C_SUB, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
                    txt(hdc, f.f13, &a.name, r(bottom.left + 76, ry, bottom.left + 340, ry + ROW_H), C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
                    txt(hdc, f.f12, &fmt_bytes_u(a.up), r(bottom.left + 360, ry, bottom.left + 484, ry + ROW_H), C_ORANGE, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
                    txt(hdc, f.f12, &fmt_bytes_u(a.down), r(bottom.left + 500, ry, bottom.left + 624, ry + ROW_H), C_GREEN, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
                    txt(hdc, f.f12, &fmt_bytes_u(a.up + a.down), r(bottom.left + 640, ry, bottom.left + 770, ry + ROW_H), C_TEXT, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
                }
                draw_scrollbar(hdc, track, total, visible, off);
            }
        }
    }

    fn draw_history(&self, hdc: HDC, st: &UiState, w: i32, h: i32) {
        let f = fonts();
        let gap = 16;
        let cw = (w - 48 - gap * 2) / 3;
        let lt = &st.lifetime;
        let cards = [
            ("历史下载总量", fmt_bytes_u(lt.down), C_GREEN, format!("共 {} 条系统采样", lt.samples)),
            ("历史上传总量", fmt_bytes_u(lt.up), C_ORANGE, format!("共 {} 条应用采样", lt.app_samples)),
            (
                "记录时间跨度",
                if lt.first.is_empty() { "暂无记录".into() } else { format!("{} ~ {}", lt.first, lt.last) },
                C_BLUE,
                "本地永久保存，仅在手动清理时删除".into(),
            ),
        ];
        for (i, (title, val, color, sub)) in cards.iter().enumerate() {
            let rc = r(24 + i as i32 * (cw + gap), CONTENT_TOP, 24 + i as i32 * (cw + gap) + cw, CONTENT_TOP + 100);
            stroke_round_rect(hdc, rc, C_CARD, C_BORDER, 12);
            txt(hdc, f.f13, title, r(rc.left + 18, rc.top + 12, rc.right - 16, rc.top + 36), C_SUB, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
            let val_size = if i == 2 { f.f16b } else { f.f28b };
            txt(hdc, val_size, val, r(rc.left + 18, rc.top + 36, rc.right - 16, rc.top + 78), *color, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
            txt(hdc, f.f11, sub, r(rc.left + 18, rc.top + 78, rc.right - 16, rc.top + 98), C_SUB, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
        }
        // 时间粒度
        let labels = ["按日", "按月", "按年"];
        for (i, name) in labels.iter().enumerate() {
            let left = 24 + i as i32 * 76;
            let rc = r(left, 284, left + 68, 320);
            let active = st.history_by == i;
            if active {
                round_rect(hdc, rc, C_BLUE, 8);
                txt(hdc, f.f13, name, rc, rgb(255, 255, 255), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            } else {
                stroke_round_rect(hdc, rc, C_CARD, C_BORDER, 8);
                txt(hdc, f.f13, name, rc, C_SUB, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            }
        }
        txt(
            hdc,
            f.f12,
            &format!("共 {} 条汇总记录", st.history_rows.len()),
            r(w - 280, 284, w - 24, 320),
            C_SUB,
            DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
        );

        let tbl = hist_table_rect(w, h);
        if tbl.bottom > tbl.top + 40 {
            stroke_round_rect(hdc, tbl, C_CARD, C_BORDER, 12);
            let head_h = HEAD_H;
            let hy = tbl.top;
            let cols = [
                ("时间", tbl.left + 18, 260, DT_LEFT),
                ("下载", tbl.left + 350, 150, DT_RIGHT),
                ("上传", tbl.left + 520, 150, DT_RIGHT),
                ("合计", tbl.left + 690, 150, DT_RIGHT),
            ];
            for (name, x, cw2, align) in cols {
                txt(hdc, f.f12, name, r(x, hy, x + cw2, hy + head_h), C_SUB, align | DT_VCENTER | DT_SINGLELINE);
            }
            fill_rect(hdc, r(tbl.left + 1, hy + head_h, tbl.right - 1, hy + head_h + 1), C_BORDER);
            if st.history_rows.is_empty() {
                txt(hdc, f.f13, "暂无历史记录", r(tbl.left + 18, tbl.top + 60, tbl.right - 18, tbl.bottom - 20), C_SUB, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            } else {
                let (rows_top, visible, track) = table_geom(tbl);
                let total = st.history_rows.len();
                let off = st.hist_scroll.min(total.saturating_sub(visible));
                for (i, row) in st.history_rows.iter().skip(off).take(visible).enumerate() {
                    let idx = off + i;
                    let ry = rows_top + i as i32 * ROW_H;
                    if idx % 2 == 1 {
                        fill_rect(hdc, r(tbl.left + 1, ry, tbl.right - 1, ry + ROW_H), rgb(249, 250, 252));
                    }
                    txt(hdc, f.f13, &row.label, r(tbl.left + 18, ry, tbl.left + 278, ry + ROW_H), C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
                    txt(hdc, f.f12, &fmt_bytes_u(row.down), r(tbl.left + 350, ry, tbl.left + 500, ry + ROW_H), C_GREEN, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
                    txt(hdc, f.f12, &fmt_bytes_u(row.up), r(tbl.left + 520, ry, tbl.left + 670, ry + ROW_H), C_ORANGE, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
                    txt(hdc, f.f12, &fmt_bytes_u(row.up + row.down), r(tbl.left + 690, ry, tbl.left + 840, ry + ROW_H), C_TEXT, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
                }
                draw_scrollbar(hdc, track, total, visible, off);
            }
        }
    }

    fn draw_search(&self, hdc: HDC, st: &UiState, w: i32, h: i32) {
        let f = fonts();
        let enabled = self.search.is_enabled();
        // 右侧按钮：清空、关闭/开启搜索
        let clr = search_clear_rect(w);
        let tg = search_toggle_rect(w);
        let has_q = enabled && !st.search_query.trim().is_empty();
        stroke_round_rect(hdc, clr, C_CARD, C_BORDER, 10);
        txt(
            hdc,
            f.f13,
            "清空",
            clr,
            if has_q { C_TEXT } else { C_SUB },
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        stroke_round_rect(hdc, tg, C_CARD, C_BORDER, 10);
        txt(
            hdc,
            f.f13,
            if enabled { "关闭搜索" } else { "开启搜索" },
            tg,
            if enabled { C_ORANGE } else { C_BLUE },
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        if !enabled {
            let er = search_edit_rect(w);
            stroke_round_rect(hdc, er, C_CARD, C_BORDER, 10);
            txt(
                hdc,
                f.f13,
                "文件搜索已关闭",
                r(er.left + 14, er.top, er.right - 14, er.bottom),
                C_SUB,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            let info_y = SEARCH_EDIT_Y + 38;
            if info_y + 30 < h {
                txt(
                    hdc,
                    f.f12,
                    "已停止索引并释放占用，点击右侧“开启搜索”可重新启用",
                    r(24, info_y, w - 24, info_y + 28),
                    C_SUB,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
            }
            let tbl = search_table_rect(w, h);
            if tbl.bottom > tbl.top + 40 {
                stroke_round_rect(hdc, tbl, C_CARD, C_BORDER, 12);
                txt(
                    hdc,
                    f.f13,
                    "文件搜索已关闭",
                    r(tbl.left + 18, tbl.top + 60, tbl.right - 18, tbl.bottom - 20),
                    C_SUB,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
            }
            return;
        }
        // 输入框区域（SEARCH_EDIT_Y .. +34）由 EDIT 子控件覆盖，这里仅画提示与状态
        let info_y = SEARCH_EDIT_Y + 38;
        let mut info = if st.index_building {
            format!("正在建立索引… 已索引 {} 项", st.index_total)
        } else {
            format!("已索引 {} 项（全盘 NTFS 实时索引）", st.index_total)
        };
        if !st.index_note.is_empty() {
            info.push_str(" · ");
            info.push_str(&st.index_note);
        }
        let show_msg = !st.message.is_empty() && Instant::now() < st.message_until;
        if info_y + 30 < h {
            if show_msg {
                txt(
                    hdc,
                    f.f12,
                    &st.message,
                    r(24, info_y, w - 300, info_y + 28),
                    st.message_color,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
            } else {
                txt(
                    hdc,
                    f.f12,
                    &info,
                    r(24, info_y, w - 300, info_y + 28),
                    C_SUB,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
            }
        }
        let q = st.search_query.trim();
        let count_text = if q.is_empty() {
            String::new()
        } else if st.search_truncated {
            format!("结果过多，仅显示前 {} 条（双击打开 / 右键复制路径）", st.search_results.len())
        } else {
            format!("找到 {} 个结果（双击打开 / 右键复制路径）", st.search_results.len())
        };
        if !count_text.is_empty() && info_y + 30 < h {
            txt(
                hdc,
                f.f12,
                &count_text,
                r(w - 324, info_y, w - 24, info_y + 28),
                C_BLUE,
                DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
            );
        }

        let tbl = search_table_rect(w, h);
        if tbl.bottom <= tbl.top + 40 {
            return;
        }
        stroke_round_rect(hdc, tbl, C_CARD, C_BORDER, 12);
        let head_h = HEAD_H;
        let hy = tbl.top;
        let (name_x, name_w, path_x) = search_cols(tbl);
        let cols = [
            ("名称", name_x, name_w, DT_LEFT),
            ("路径", path_x, tbl.right - 110 - path_x, DT_LEFT),
            ("类型", tbl.right - 100, 78, DT_RIGHT),
        ];
        for (name, x, cw2, align) in cols {
            if cw2 > 0 {
                txt(
                    hdc,
                    f.f12,
                    name,
                    r(x, hy, x + cw2, hy + head_h),
                    C_SUB,
                    align | DT_VCENTER | DT_SINGLELINE,
                );
            }
        }
        fill_rect(
            hdc,
            r(tbl.left + 1, hy + head_h, tbl.right - 1, hy + head_h + 1),
            C_BORDER,
        );
        if q.is_empty() {
            txt(
                hdc,
                f.f13,
                if st.index_building {
                    "正在建立全盘索引，完成后即可输入关键词搜索文件或文件夹名称"
                } else {
                    "在上方输入关键词或通配符（* 任意多个字符，? 任意一个字符，如 *.pdf、report?.xlsx）"
                },
                r(tbl.left + 18, tbl.top + 60, tbl.right - 18, tbl.bottom - 20),
                C_SUB,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
        } else if st.search_results.is_empty() {
            txt(
                hdc,
                f.f13,
                "没有匹配的文件",
                r(tbl.left + 18, tbl.top + 60, tbl.right - 18, tbl.bottom - 20),
                C_SUB,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
        } else {
            let (rows_top, visible, track) = table_geom(tbl);
            let total = st.search_results.len();
            let off = st.search_scroll.min(total.saturating_sub(visible));
            for (i, row) in st.search_results.iter().skip(off).take(visible).enumerate() {
                let idx = off + i;
                let ry = rows_top + i as i32 * ROW_H;
                if idx % 2 == 1 {
                    fill_rect(hdc, r(tbl.left + 1, ry, tbl.right - 1, ry + ROW_H), rgb(249, 250, 252));
                }
                txt(
                    hdc,
                    f.f13,
                    &row.name,
                    r(name_x, ry, name_x + name_w, ry + ROW_H),
                    C_TEXT,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
                txt(
                    hdc,
                    f.f12,
                    &row.path,
                    r(path_x, ry, tbl.right - 110, ry + ROW_H),
                    C_SUB,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
                txt(
                    hdc,
                    f.f12,
                    if row.is_dir { "文件夹" } else { "文件" },
                    r(tbl.right - 100, ry, tbl.right - 22, ry + ROW_H),
                    if row.is_dir { C_BLUE } else { C_TEXT },
                    DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
                );
            }
            draw_scrollbar(hdc, track, total, visible, off);
        }
    }

    fn paint_bar(&self) {
        let hwnd = self.bar_hwnd();
        if hwnd.is_null() {
            return;
        }
        unsafe {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut crc = r(0, 0, 0, 0);
            GetClientRect(hwnd, &mut crc);
            let w = crc.right.max(1);
            let h = crc.bottom.max(1);
            let memdc = CreateCompatibleDC(hdc);
            let bmp = CreateCompatibleBitmap(hdc, w, h);
            let oldbmp = SelectObject(memdc, bmp);
            let (bx, by, bw, bh) = {
                let st = self.state.lock().unwrap();
                (st.bar_x, st.bar_y, st.bar_w, st.bar_h)
            };
            let sample = sample_taskbar_bg(bx, by, bw, bh);
            let (bg, border, sub, down_c, up_c, divider, _dim) = bar_palette(sample);
            fill_rect(memdc, r(0, 0, w, h), bg);
            let f = fonts();
            let (uspeed, dspeed, paused) = self.service.collector.speed_state();
            let (cpu, mem_pct, cpu_on) = {
                let st = self.state.lock().unwrap();
                (st.cpu.cpu, st.mem_pct, st.cpu_mem_on)
            };
            let show_cpu = cpu_on;
            let show_traffic = !paused;
            let radius = ((12.0 * dpi_scale()).round() as i32).min(h / 2);
            let p = CreatePen(PS_SOLID, 1, border);
            let b = CreateSolidBrush(bg);
            let ob = SelectObject(memdc, b);
            let op = SelectObject(memdc, p);
            RoundRect(memdc, 0, 0, w, h, radius, radius);
            SelectObject(memdc, ob);
            SelectObject(memdc, op);
            DeleteObject(p);
            DeleteObject(b);
            let half = h / 2;
            if show_cpu {
                // 只显示 CPU/内存时占满整条，和流量同时显示时让出右侧位置给分隔线与网速
                let cpu_right = if show_traffic { 68 } else { w - 4 };
                txt(
                    memdc,
                    f.f12,
                    &format!("CPU {}%", cpu),
                    r(6, 0, cpu_right, half),
                    sub,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
                txt(
                    memdc,
                    f.f12,
                    &format!("内存 {}%", mem_pct),
                    r(6, half, cpu_right, h - 1),
                    sub,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
            }
            if show_cpu && show_traffic {
                fill_rect(memdc, r(70, 8, 71, h - 8), divider);
            }
            if show_traffic {
                let tx = if show_cpu { 72 } else { 6 };
                let down_txt = format!("↓{}", fmt_speed_compact(dspeed).replace(' ', ""));
                let up_txt = format!("↑{}", fmt_speed_compact(uspeed).replace(' ', ""));
                txt(
                    memdc,
                    f.f12,
                    &down_txt,
                    r(tx, 1, w - 4, half),
                    down_c,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
                txt(
                    memdc,
                    f.f12,
                    &up_txt,
                    r(tx, half, w - 4, h - 1),
                    up_c,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
            }
            BitBlt(hdc, 0, 0, w, h, memdc, 0, 0, SRCCOPY);
            SelectObject(memdc, oldbmp);
            DeleteObject(bmp);
            DeleteDC(memdc);
            EndPaint(hwnd, &ps);
        }
    }
}

fn mix_rgb(a: u32, b: u32, p: f32) -> u32 {
    let ar = (a & 0xff) as f32;
    let ag = ((a >> 8) & 0xff) as f32;
    let ab = ((a >> 16) & 0xff) as f32;
    let br = (b & 0xff) as f32;
    let bg = ((b >> 8) & 0xff) as f32;
    let bb = ((b >> 16) & 0xff) as f32;
    rgb(
        (ar + (br - ar) * p).round().clamp(0.0, 255.0) as u32,
        (ag + (bg - ag) * p).round().clamp(0.0, 255.0) as u32,
        (ab + (bb - ab) * p).round().clamp(0.0, 255.0) as u32,
    )
}

/// 从悬浮窗紧邻的任务栏区域取一个背景像素，用来让悬浮窗颜色与任务栏保持一致
fn sample_taskbar_bg(bx: i32, by: i32, bw: i32, bh: i32) -> Option<u32> {
    unsafe {
        let tb_cls = wide("Shell_TrayWnd");
        let tb = FindWindowW(tb_cls.as_ptr(), std::ptr::null());
        if tb.is_null() || IsWindowVisible(tb) == 0 {
            return None;
        }
        let mut rc = r(0, 0, 0, 0);
        if GetWindowRect(tb, &mut rc) == 0 {
            return None;
        }
        let dc = GetDC(std::ptr::null_mut());
        if dc.is_null() {
            return None;
        }
        let cx = bx + bw / 2;
        let mut pts: Vec<(i32, i32)> = Vec::new();
        if by - 2 >= rc.top + 1 {
            pts.push((cx, by - 2));
        }
        if by + bh + 2 < rc.bottom {
            pts.push((cx, by + bh + 2));
        }
        if bx + bw + 2 < rc.right {
            pts.push((bx + bw + 2, by + bh / 2));
        }
        if bx - 2 > rc.left {
            pts.push((bx - 2, by + bh / 2));
        }
        let mut found = None;
        for (x, y) in pts {
            let c = GetPixel(dc, x, y);
            if c != 0xffff_ffff && c != 0 {
                found = Some(c);
                break;
            }
        }
        ReleaseDC(std::ptr::null_mut(), dc);
        found
    }
}

fn bar_palette(sample: Option<u32>) -> (u32, u32, u32, u32, u32, u32, u32) {
    if let Some(bg) = sample {
        let rr = (bg & 0xff) as f32;
        let gg = ((bg >> 8) & 0xff) as f32;
        let bb = ((bg >> 16) & 0xff) as f32;
        let lum = 0.299 * rr + 0.587 * gg + 0.114 * bb;
        if lum > 140.0 {
            return (
                bg,
                bg,
                mix_rgb(bg, rgb(15, 23, 42), 0.74),
                rgb(30, 112, 214),
                rgb(194, 65, 12),
                mix_rgb(bg, rgb(15, 23, 42), 0.12),
                mix_rgb(bg, rgb(15, 23, 42), 0.45),
            );
        }
        let fg = rgb(241, 245, 249);
        return (
            bg,
            bg,
            mix_rgb(bg, fg, 0.74),
            rgb(112, 202, 255),
            rgb(255, 187, 112),
            mix_rgb(bg, fg, 0.16),
            mix_rgb(bg, fg, 0.45),
        );
    }
    let light = detect_light_theme();
    if light {
        (
            rgb(243, 243, 243),
            rgb(243, 243, 243),
            rgb(71, 85, 105),
            rgb(30, 112, 214),
            rgb(194, 65, 12),
            rgb(214, 214, 214),
            rgb(113, 113, 122),
        )
    } else {
        (
            rgb(32, 32, 32),
            rgb(32, 32, 32),
            rgb(190, 194, 200),
            rgb(112, 202, 255),
            rgb(255, 187, 112),
            rgb(58, 58, 58),
            rgb(128, 132, 138),
        )
    }
}

fn dpi_scale() -> f64 {
    unsafe {
        let dc = GetDC(std::ptr::null_mut());
        if dc.is_null() {
            return 1.0;
        }
        let dpi = GetDeviceCaps(dc, 88) as f64;
        ReleaseDC(std::ptr::null_mut(), dc);
        (dpi / 96.0).max(1.0)
    }
}

fn detect_light_theme() -> bool {
    let c = unsafe { GetSysColor(COLOR_WINDOW) };
    let r = c & 0xff;
    let g = (c >> 8) & 0xff;
    let b = (c >> 16) & 0xff;
    r > 180 && g > 180 && b > 180
}

fn get_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), 128) };
    if n <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..n as usize])
    }
}

/// 窗口矩形是否铺满所在显示器的完整区域（含任务栏区域）
fn covers_monitor(hwnd: HWND) -> bool {
    unsafe {
        let mut rect = r(0, 0, 0, 0);
        if GetWindowRect(hwnd, &mut rect) == 0 {
            return false;
        }
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if mon.is_null() {
            return false;
        }
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(mon, &mut info) == 0 {
            return false;
        }
        let m = info.rcMonitor;
        rect.left <= m.left && rect.top <= m.top && rect.right >= m.right && rect.bottom >= m.bottom
    }
}

/// 询问系统当前是否处于全屏应用状态。
/// QUNS_BUSY(2)=有全屏应用在跑；QUNS_RUNNING_D3D_FULL_SCREEN(3)=独占全屏；
/// QUNS_APP(7)=沉浸式全屏应用。浏览器/Electron 客户端（哔哩哔哩、抖音等）全屏播放视频时
/// 会通过 ITaskbarList2::MarkFullscreenWindow 登记，系统会返回 QUNS_BUSY。
fn shell_fullscreen_state() -> bool {
    unsafe {
        let mut q: i32 = 1; // QUNS_NOT_PRESENT
        let hr = SHQueryUserNotificationState(&mut q);
        hr >= 0 && matches!(q, 2 | 3 | 7)
    }
}

fn is_fullscreen() -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() {
            return false;
        }
        let cls = get_class_name(fg);
        if matches!(
            cls.as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "ForegroundStaging"
                | "TrafficMonitorRustMain" | "TrafficMonitorRustBar" | "TrafficMonitorRustTip"
        ) {
            return false;
        }
        if !covers_monitor(fg) {
            return false;
        }
        // 系统级全屏状态优先：Chromium/Electron 全屏播放视频时窗口可能仍带着最大化样式
        // （IsZoomed 为真），只靠窗口矩形和 IsZoomed 会漏判，导致悬浮条压在全屏画面上。
        if shell_fullscreen_state() {
            return true;
        }
        // 普通最大化窗口的矩形也会覆盖整个显示器（尤其是任务栏自动隐藏时），
        // 它不是全屏程序，不能据此隐藏悬浮条
        if IsZoomed(fg) != 0 {
            return false;
        }
        true
    }
}

fn taskbar_above(bar: HWND) -> bool {
    unsafe {
        let tb_cls = wide("Shell_TrayWnd");
        let tb = FindWindowW(tb_cls.as_ptr(), std::ptr::null());
        if tb.is_null() {
            return false;
        }
        let mut cur = bar;
        loop {
            cur = GetWindow(cur, GW_HWNDPREV);
            if cur.is_null() {
                return false;
            }
            if cur == tb {
                return true;
            }
        }
    }
}

/// 高频轻量置顶守护：点击托盘隐藏图标区时任务栏会抢到悬浮条上方，
/// 这里约每 10ms 检查一次 z 序，仅在被盖住时才重新置顶，避免肉眼可见的闪回延迟。
/// 同时负责全屏画面（全屏看视频、玩游戏）时立即收起悬浮条，绝不再把它置顶到全屏窗口之上。
fn start_zorder_guard(app: Arc<App>) {
    std::thread::spawn(move || {
        while !app.exiting.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
            if app.exiting.load(Ordering::Relaxed) {
                break;
            }
            let bar = app.bar_hwnd();
            if bar.is_null() {
                continue;
            }
            if is_fullscreen() {
                // 交给 update_bar 隐藏悬浮条与悬停提示（它内部会重置 hover 状态）
                let tip_shown = app.state.lock().unwrap().tip_visible;
                if unsafe { IsWindowVisible(bar) } != 0 || tip_shown {
                    app.update_bar(false);
                }
                continue;
            }
            unsafe {
                if IsWindowVisible(bar) == 0 {
                    continue;
                }
                if taskbar_above(bar) {
                    SetWindowPos(
                        bar,
                        -1isize as HWND,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                    );
                }
            }
        }
    });
}

fn taskbar_bar_geometry(scale: f64, w: i32, h: i32) -> Option<(i32, i32)> {
    if !detect_light_theme() {
        // 深色主题下仍尝试停靠任务栏，下面的矩形探测逻辑与主题无关
    }
    unsafe {
        let tb_cls = wide("Shell_TrayWnd");
        let tb_hwnd = FindWindowW(tb_cls.as_ptr(), std::ptr::null());
        if tb_hwnd.is_null() || IsWindowVisible(tb_hwnd) == 0 {
            return None;
        }
        let mut tb = r(0, 0, 0, 0);
        if GetWindowRect(tb_hwnd, &mut tb) == 0 {
            return None;
        }
        let mon = MonitorFromWindow(tb_hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        let mon_rect = if !mon.is_null() && GetMonitorInfoW(mon, &mut info) != 0 {
            info.rcMonitor
        } else {
            r(0, 0, GetSystemMetrics(0), GetSystemMetrics(1))
        };
        let ix1 = tb.left.max(mon_rect.left);
        let iy1 = tb.top.max(mon_rect.top);
        let ix2 = tb.right.min(mon_rect.right);
        let iy2 = tb.bottom.min(mon_rect.bottom);
        if ix2 - ix1 < 20 || iy2 - iy1 < 20 {
            return None;
        }
        let tray_cls = wide("TrayNotifyWnd");
        let tray_hwnd = FindWindowExW(tb_hwnd, std::ptr::null_mut(), tray_cls.as_ptr(), std::ptr::null());
        let mut tray = r(0, 0, 0, 0);
        let has_tray = !tray_hwnd.is_null() && GetWindowRect(tray_hwnd, &mut tray) != 0;
        let tb_w = tb.right - tb.left;
        let tb_h = tb.bottom - tb.top;
        let margin = (6.0 * scale).round() as i32;
        if tb_w >= tb_h {
            let mut y = tb.top + (tb_h - h) / 2;
            let right = if has_tray {
                tray.left.min(tb.right) - margin
            } else {
                tb.right - (230.0 * scale) as i32
            };
            let mut x = right - w;
            let min_x = tb.left.max(mon_rect.left) + margin;
            if x < min_x {
                x = min_x;
            }
            let min_y = tb.top.max(mon_rect.top);
            let max_y = tb.bottom.min(mon_rect.bottom) - h;
            if y < min_y {
                y = min_y;
            }
            if y > max_y {
                y = max_y.max(min_y);
            }
            Some((x, y))
        } else {
            let mut x = tb.left + (tb_w - w) / 2;
            let mut y = if has_tray {
                tray.top - h - margin
            } else {
                tb.bottom - (250.0 * scale) as i32 - h
            };
            let min_x = tb.left.max(mon_rect.left);
            let max_x = tb.right.min(mon_rect.right) - w;
            if x < min_x {
                x = min_x;
            }
            if x > max_x {
                x = max_x.max(min_x);
            }
            let min_y = tb.top.max(mon_rect.top) + margin;
            if y < min_y {
                y = min_y;
            }
            Some((x, y))
        }
    }
}

fn copy_u16(dst: &mut [u16], text: &str) {
    let w = wide(text);
    let n = w.len().min(dst.len().saturating_sub(1));
    dst[..n].copy_from_slice(&w[..n]);
    dst[n] = 0;
}

fn copy_tip(dst: &mut [u16; 128], text: &str) {
    let w = wide(text);
    let n = w.len().min(127);
    dst[..n].copy_from_slice(&w[..n]);
    dst[n] = 0;
}

fn draw_button(hdc: HDC, f: &Fonts, rc: RECT, label: &str, primary: bool) {
    if primary {
        round_rect(hdc, rc, C_BLUE, 12);
        txt(hdc, f.f13, label, rc, rgb(255, 255, 255), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
    } else {
        stroke_round_rect(hdc, rc, C_CARD, C_BORDER, 12);
        txt(hdc, f.f13, label, rc, C_TEXT, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
    }
}

fn draw_bar_chart_daily(hdc: HDC, f: &Fonts, rc: RECT, title: &str, rows: &[DailyRow]) {
    stroke_round_rect(hdc, rc, C_CARD, C_BORDER, 12);
    txt(hdc, f.f15b, title, r(rc.left + 18, rc.top + 10, rc.right - 18, rc.top + 42), C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    let plot = r(rc.left + 18, rc.top + 50, rc.right - 18, rc.bottom - 34);
    let ph = plot.bottom - plot.top;
    if rows.is_empty() {
        txt(hdc, f.f13, "暂无数据", r(plot.left, plot.top, plot.right, plot.bottom), C_SUB, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        return;
    }
    let maxv = rows
        .iter()
        .map(|r| (r.up + r.down) as f64)
        .fold(0.0f64, f64::max)
        .max(1.0);
    let n = rows.len().max(1) as i32;
    let slot = (plot.right - plot.left) / n;
    let bar_w = (slot / 3).clamp(4, 16);
    fill_rect(hdc, r(plot.left, plot.bottom, plot.right, plot.bottom + 1), C_BORDER);
    for (i, row) in rows.iter().enumerate() {
        let cx = plot.left + i as i32 * slot + slot / 2;
        let dh = ((row.down as f64 / maxv) * ph as f64 * 0.85) as i32;
        let uh = ((row.up as f64 / maxv) * ph as f64 * 0.85) as i32;
        let bx = cx - bar_w;
        if dh > 0 {
            round_rect(hdc, r(bx, plot.bottom - dh, bx + bar_w, plot.bottom - 1), C_GREEN, 3);
        }
        if uh > 0 {
            round_rect(hdc, r(cx + 1, plot.bottom - uh, cx + 1 + bar_w, plot.bottom - 1), C_ORANGE, 3);
        }
        let label = if row.date.len() >= 10 { &row.date[5..] } else { row.date.as_str() };
        txt(hdc, f.f11, label, r(cx - slot / 2, plot.bottom + 2, cx + slot / 2, rc.bottom - 4), C_SUB, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
    }
}

fn draw_bar_chart_hourly(hdc: HDC, f: &Fonts, rc: RECT, title: &str, rows: &[HourRow]) {
    stroke_round_rect(hdc, rc, C_CARD, C_BORDER, 12);
    txt(hdc, f.f15b, title, r(rc.left + 18, rc.top + 10, rc.right - 18, rc.top + 42), C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    let plot = r(rc.left + 18, rc.top + 50, rc.right - 18, rc.bottom - 34);
    let ph = plot.bottom - plot.top;
    let maxv = rows
        .iter()
        .map(|r| (r.up + r.down) as f64)
        .fold(0.0f64, f64::max)
        .max(1.0);
    let slot = (plot.right - plot.left) / 24;
    let bar_w = (slot - 2).clamp(2, 12);
    fill_rect(hdc, r(plot.left, plot.bottom, plot.right, plot.bottom + 1), C_BORDER);
    for (i, row) in rows.iter().enumerate() {
        let total = (row.up + row.down) as f64;
        let bh = ((total / maxv) * ph as f64 * 0.88) as i32;
        let bx = plot.left + i as i32 * slot + (slot - bar_w) / 2;
        if bh > 0 {
            round_rect(hdc, r(bx, plot.bottom - bh, bx + bar_w, plot.bottom - 1), C_BLUE, 2);
        }
        if i % 6 == 0 || i == 23 {
            txt(
                hdc,
                f.f11,
                &row.hour.to_string(),
                r(bx - 10, plot.bottom + 2, bx + bar_w + 10, rc.bottom - 4),
                C_SUB,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
        }
    }
}

unsafe extern "system" fn main_proc(hwnd: HWND, msg: UINT, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            global().paint_main();
            0
        }
        WM_TIMER => {
            if wp == 1 {
                global().on_timer();
            } else if wp == 3 {
                global().on_hover_timer();
            } else if wp == 2 {
                let app = global();
                app.update_bar(false);
                app.refresh_bar_if_changed();
            }
            0
        }
        WM_LBUTTONDOWN => {
            let x = (lp & 0xffff) as i16 as i32;
            let y = ((lp >> 16) & 0xffff) as i16 as i32;
            global().on_main_click(x, y);
            0
        }
        WM_MOUSEWHEEL => {
            // WM_MOUSEWHEEL 的滚轮增量在高位 wParam 中（lParam 是屏幕坐标）
            let delta = ((wp >> 16) & 0xffff) as i16 as i32;
            global().on_main_wheel(delta);
            0
        }
        WM_MOUSEMOVE => {
            let x = (lp & 0xffff) as i16 as i32;
            let y = ((lp >> 16) & 0xffff) as i16 as i32;
            let app = global();
            app.on_main_mouse_move(wp, y);
            app.on_hover_move(x, y);
            0
        }
        WM_MOUSELEAVE => {
            global().clear_hover();
            0
        }
        WM_LBUTTONUP => {
            global().on_main_lbutton_up();
            0
        }
        WM_RBUTTONUP => {
            let x = (lp & 0xffff) as i16 as i32;
            let y = ((lp >> 16) & 0xffff) as i16 as i32;
            global().on_main_right_click(x, y);
            0
        }
        WM_SIZE => {
            global().sync_search_edit(false);
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_HOTKEY => {
            if wp as i32 == 0x51 {
                crate::shot::on_hotkey();
            }
            0
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            if global().on_capture_key(wp as u32) {
                0
            } else {
                DefWindowProcW(hwnd, msg, wp, lp)
            }
        }
        WM_KEYUP | WM_SYSKEYUP | WM_SYSCHAR => {
            if global().state.lock().unwrap().capturing_hotkey {
                0
            } else {
                DefWindowProcW(hwnd, msg, wp, lp)
            }
        }
        WM_KILLFOCUS => {
            global().cancel_capture_on_blur();
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_COMMAND => {
            let id = (wp & 0xffff) as u32;
            let code = ((wp >> 16) & 0xffff) as u32;
            if id == 501 && code == EN_CHANGE {
                global().on_search_text_changed();
            }
            0
        }
        WM_TRAY => {
            global().on_tray(lp);
            0
        }
        WM_SYSCOMMAND => {
            if (wp & 0xfff0) as usize == SC_MINIMIZE as usize {
                global().hide_main();
                0
            } else {
                DefWindowProcW(hwnd, msg, wp, lp)
            }
        }
        WM_CLOSE => {
            if global().exiting.load(Ordering::SeqCst) {
                DestroyWindow(hwnd);
                0
            } else {
                global().hide_main();
                0
            }
        }
        WM_DESTROY => {
            crate::shot::shutdown();
            crate::etw::stop();
            global().remove_tray();
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe extern "system" fn bar_proc(hwnd: HWND, msg: UINT, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            global().paint_bar();
            0
        }
        WM_NCHITTEST => HTCLIENT,
        WM_MOUSEMOVE => {
            global().on_bar_mouse_move();
            0
        }
        WM_MOUSELEAVE => {
            global().hide_tip();
            0
        }
        WM_LBUTTONDOWN => 0,
        WM_LBUTTONDBLCLK => {
            global().show_main_search();
            0
        }
        WM_RBUTTONUP => {
            global().show_menu();
            0
        }
        WM_CLOSE => 0,
        WM_DESTROY => 0,
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe extern "system" fn tip_proc(hwnd: HWND, msg: UINT, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            global().paint_tip();
            0
        }
        WM_NCHITTEST => HTTRANSPARENT,
        WM_LBUTTONDOWN => 0,
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn get_hinst() -> HINSTANCE {
    unsafe { GetModuleHandleW(std::ptr::null()) }
}

pub fn run(service: Arc<Service>, port: u16) {
    unsafe {
        let _ = SetProcessDpiAwareness(1);
    }
    let hinst = get_hinst();
    let icon = unsafe {
        LoadImageW(
            hinst,
            1usize as *const u16,
            IMAGE_ICON,
            0,
            0,
            LR_DEFAULTSIZE,
        ) as HICON
    };
    let cpu = CpuMem::new();
    let mem_pct = cpu.mem().0;
    let init_daily = service.daily(7);
    let init_hist = service.history("day", 365).unwrap_or(serde_json::json!({"rows":[],"total":{}}));
    let app = Arc::new(App {
        state: Mutex::new(UiState {
            tab: 0,
            history_by: 0,
            snapshot: Some(service.collector.snapshot()),
            daily_days: serde_json::from_value(init_daily["daily"].clone()).unwrap_or_default(),
            hourly: serde_json::from_value(init_daily["hourly"].clone()).unwrap_or_default(),
            apps: serde_json::from_value(init_daily["apps"].clone()).unwrap_or_default(),
            history_rows: serde_json::from_value(init_hist["rows"].clone()).unwrap_or_default(),
            lifetime: serde_json::from_value(init_hist["total"].clone()).unwrap_or_default(),
            autostart_enabled: autostart::is_enabled(),
            message: String::new(),
            message_until: Instant::now(),
            message_color: C_BLUE,
            last_snapshot: Instant::now(),
            last_daily: Instant::now(),
            last_history: Instant::now(),
            cpu,
            mem_pct,
            last_cpu_sample: Instant::now(),
            tick: 0,
            hover_bar: false,
            tip_visible: false,
            bar_x: 0,
            bar_y: 0,
            bar_w: 0,
            bar_h: 0,
            tray_balloon_shown: false,
            proc_scroll: 0,
            app_scroll: 0,
            hist_scroll: 0,
            drag_kind: 0,
            drag_grab: 0,
            search_query: String::new(),
            search_results: Vec::new(),
            search_truncated: false,
            search_scroll: 0,
            search_gen: 0,
            index_total: 0,
            index_building: true,
            index_note: String::new(),
            index_version: u64::MAX,
            last_click_time: Instant::now(),
            last_click_row: usize::MAX,
            hover_row: usize::MAX,
            hover_col: usize::MAX,
            bar_sig: String::new(),
            cpu_mem_on: true,
            capturing_hotkey: false,
        }),
        service,
        port,
        search: SearchIndex::start(load_search_enabled()),
        hwnd_main: AtomicUsize::new(0),
        hwnd_bar: AtomicUsize::new(0),
        hwnd_tip: AtomicUsize::new(0),
        hwnd_edit: AtomicUsize::new(0),
        hwnd_hover: AtomicUsize::new(0),
        tip_text: Mutex::new(Vec::new()),
        hicon: AtomicUsize::new(icon as usize),
        exiting: AtomicBool::new(false),
        tray_added: AtomicBool::new(false),
    });
    let _ = APP.set(app.clone());

    let main_class = wide("TrafficMonitorRustMain");
    let bar_class = wide("TrafficMonitorRustBar");
    let tip_class = wide("TrafficMonitorRustTip");
    let title = wide("流量监控");
    let bar_title = wide("流量监控网速");
    unsafe {
        let cursor = LoadCursorW(std::ptr::null_mut(), IDC_ARROW as *const u16);
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(main_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: main_class.as_ptr(),
            hIconSm: icon,
        };
        RegisterClassExW(&wc);
        let wc2 = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(bar_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: bar_class.as_ptr(),
            hIconSm: icon,
        };
        RegisterClassExW(&wc2);
        let wc3 = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(tip_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: std::ptr::null_mut(),
            hCursor: cursor,
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: tip_class.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        RegisterClassExW(&wc3);

        let main_hwnd = CreateWindowExW(
            0,
            main_class.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            100,
            80,
            980,
            720,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null_mut(),
        );
        app.hwnd_main.store(main_hwnd as usize, Ordering::Relaxed);
        // 文件搜索页的输入框（真实 EDIT 子控件，支持中文输入法/剪贴板）
        let edit_class = wide("EDIT");
        let edit_hwnd = CreateWindowExW(
            0,
            edit_class.as_ptr(),
            wide("").as_ptr(),
            WS_CHILD | ES_AUTOHSCROLL,
            24,
            CONTENT_TOP + 4,
            400,
            34,
            main_hwnd,
            501usize as *mut std::ffi::c_void,
            hinst,
            std::ptr::null_mut(),
        );
        if !edit_hwnd.is_null() {
            let f = fonts();
            SendMessageW(edit_hwnd, WM_SETFONT, f.f14 as usize, 1);
            SendMessageW(edit_hwnd, EM_SETLIMITTEXT, 260, 0);
            app.hwnd_edit.store(edit_hwnd as usize, Ordering::Relaxed);
            app.sync_search_edit(false);
        }
        // 搜索结果悬停提示（原始 Win32 tooltip，手动跟踪显示）
        let tip_class_w = wide("tooltips_class32");
        let hover_hwnd = CreateWindowExW(
            WS_EX_TOPMOST,
            tip_class_w.as_ptr(),
            std::ptr::null(),
            WS_POPUP | TTS_ALWAYSTIP | TTS_NOPREFIX,
            0,
            0,
            0,
            0,
            main_hwnd,
            std::ptr::null_mut(),
            hinst,
            std::ptr::null_mut(),
        );
        if !hover_hwnd.is_null() {
            app.hwnd_hover.store(hover_hwnd as usize, Ordering::Relaxed);
            SendMessageW(hover_hwnd, TTM_SETMAXTIPWIDTH, 0, 560);
            let mut ti = app.tooltip_info(std::ptr::null_mut());
            SendMessageW(
                hover_hwnd,
                TTM_ADDTOOLW,
                0,
                &mut ti as *mut TOOLINFOW as LPARAM,
            );
        }
        let small_icon = LoadImageW(hinst, 1usize as *const u16, IMAGE_ICON, 16, 16, 0) as HICON;
        let big_icon = LoadImageW(hinst, 1usize as *const u16, IMAGE_ICON, 32, 32, 0) as HICON;
        if !small_icon.is_null() {
            SendMessageW(main_hwnd, WM_SETICON, ICON_SMALL, small_icon as LPARAM);
        }
        if !big_icon.is_null() {
            SendMessageW(main_hwnd, WM_SETICON, ICON_BIG, big_icon as LPARAM);
        }
        // 默认启动时不显示主窗口：开机自启后只保留悬浮窗和托盘图标，双击悬浮窗/托盘图标再打开
        ShowWindow(main_hwnd, SW_HIDE);

        let bar_w = BAR_W as i32;
        let bar_h = BAR_H as i32;
        let bar_hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            bar_class.as_ptr(),
            bar_title.as_ptr(),
            WS_POPUP,
            0,
            0,
            bar_w,
            bar_h,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null_mut(),
        );
        app.hwnd_bar.store(bar_hwnd as usize, Ordering::Relaxed);
        let tip_title = wide("流量监控提示");
        let tip_hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            tip_class.as_ptr(),
            tip_title.as_ptr(),
            WS_POPUP,
            0,
            0,
            260,
            140,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null_mut(),
        );
        app.hwnd_tip.store(tip_hwnd as usize, Ordering::Relaxed);

        app.add_tray();
        app.update_bar(false);
        crate::shot::init(main_hwnd);
        start_zorder_guard(app.clone());
        SetTimer(main_hwnd, 1, 1000, std::ptr::null_mut());
        SetTimer(main_hwnd, 2, 300, std::ptr::null_mut());

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}