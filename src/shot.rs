//! 快捷截图：全局 F1 触发，鼠标拖拽选择区域，Ctrl+S 保存 PNG、Ctrl+C 复制到剪贴板、Esc/右键取消

use crate::util::*;
use crate::win::*;
use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const HOTKEY_ID: i32 = 0x51;
const HK_SAVE: i32 = 0x52;
const HK_COPY: i32 = 0x53;
const HK_ESC: i32 = 0x54;
const OVERLAY_CLASS: &str = "TrafficMonitorShotOverlay";
const PIN_CLASS: &str = "TrafficMonitorShotPin";
const GWLP_USERDATA: i32 = -21;
const HWND_TOPMOST: HWND = usize::MAX as HWND;

struct PinState {
    mem_dc: HDC,
    bmp: HBITMAP,
    w: i32,
    h: i32,
    dragging: bool,
    drag_off: (i32, i32),
}

static PINS: OnceLock<Mutex<Vec<usize>>> = OnceLock::new();

fn pins() -> &'static Mutex<Vec<usize>> {
    PINS.get_or_init(|| Mutex::new(Vec::new()))
}

struct ShotState {
    active: bool,
    hwnd: HWND,
    shot_dc: HDC,
    shot_bmp: HBITMAP,
    base_dc: HDC,
    base_bmp: HBITMAP,
    back_dc: HDC,
    back_bmp: HBITMAP,
    bits: usize,
    w: i32,
    h: i32,
    sel: Option<(i32, i32, i32, i32)>,
    dragging: bool,
    start: (i32, i32),
    rects: Vec<(i32, i32, i32, i32)>,
    drawing_rect: bool,
    rect_start: (i32, i32),
    rect_cur: Option<(i32, i32, i32, i32)>,
    status: String,
    close_at: Option<Instant>,
}

impl ShotState {
    fn new() -> Self {
        ShotState {
            active: false,
            hwnd: ptr::null_mut(),
            shot_dc: ptr::null_mut(),
            shot_bmp: ptr::null_mut(),
            base_dc: ptr::null_mut(),
            base_bmp: ptr::null_mut(),
            back_dc: ptr::null_mut(),
            back_bmp: ptr::null_mut(),
            bits: 0,
            w: 0,
            h: 0,
            sel: None,
            dragging: false,
            start: (0, 0),
            rects: Vec::new(),
            drawing_rect: false,
            rect_start: (0, 0),
            rect_cur: None,
            status: String::new(),
            close_at: None,
        }
    }
}

unsafe impl Send for ShotState {}

fn r(l: i32, t: i32, rr: i32, b: i32) -> RECT {
    RECT { left: l, top: t, right: rr, bottom: b }
}

static STATE: OnceLock<Mutex<ShotState>> = OnceLock::new();
static MAIN: AtomicUsize = AtomicUsize::new(0);
static HOTKEY_MODS: AtomicU32 = AtomicU32::new(0);
static HOTKEY_VK: AtomicU32 = AtomicU32::new(VK_F1);
static FONT: OnceLock<usize> = OnceLock::new();
static GDIP: OnceLock<bool> = OnceLock::new();

fn state() -> &'static Mutex<ShotState> {
    STATE.get_or_init(|| Mutex::new(ShotState::new()))
}

fn font() -> HFONT {
    *FONT.get_or_init(|| make_font(17, FW_NORMAL) as usize) as HFONT
}

fn main_hwnd() -> HWND {
    MAIN.load(Ordering::Relaxed) as HWND
}

/// 虚拟键码对应的显示名称；不支持的按键返回 None
pub fn vk_name(vk: u32) -> Option<String> {
    match vk {
        0x70..=0x87 => Some(format!("F{}", vk - 0x6F)),
        0x41..=0x5A => char::from_u32(vk).map(|c| c.to_string()),
        0x30..=0x39 => char::from_u32(vk).map(|c| c.to_string()),
        0x20 => Some("Space".to_string()),
        0x09 => Some("Tab".to_string()),
        0x2C => Some("PrintScreen".to_string()),
        0x2D => Some("Insert".to_string()),
        0x2E => Some("Delete".to_string()),
        0x24 => Some("Home".to_string()),
        0x23 => Some("End".to_string()),
        0x21 => Some("PageUp".to_string()),
        0x22 => Some("PageDown".to_string()),
        _ => None,
    }
}

pub fn hotkey_label(mods: u32, vk: u32) -> String {
    let mut parts: Vec<String> = Vec::new();
    if mods & MOD_CONTROL != 0 {
        parts.push("Ctrl".to_string());
    }
    if mods & MOD_ALT != 0 {
        parts.push("Alt".to_string());
    }
    if mods & MOD_SHIFT != 0 {
        parts.push("Shift".to_string());
    }
    if mods & MOD_WIN != 0 {
        parts.push("Win".to_string());
    }
    parts.push(vk_name(vk).unwrap_or_else(|| format!("VK{:02X}", vk)));
    parts.join("+")
}

pub fn current_hotkey() -> (u32, u32) {
    (
        HOTKEY_MODS.load(Ordering::Relaxed),
        HOTKEY_VK.load(Ordering::Relaxed),
    )
}

pub fn current_label() -> String {
    let (m, v) = current_hotkey();
    hotkey_label(m, v)
}

fn register_hotkey(main: HWND, mods: u32, vk: u32) -> Result<(), u32> {
    let ok = unsafe { RegisterHotKey(main, HOTKEY_ID, mods | MOD_NOREPEAT, vk) };
    if ok != 0 {
        Ok(())
    } else {
        Err(unsafe { GetLastError() })
    }
}

/// 修改全局截图快捷键：先注销旧热键，注册失败时恢复旧热键
pub fn set_hotkey(main: HWND, mods: u32, vk: u32) -> Result<(), String> {
    if main.is_null() {
        return Err("主窗口尚未就绪".to_string());
    }
    let (old_mods, old_vk) = current_hotkey();
    if old_mods == mods && old_vk == vk {
        return Ok(());
    }
    unsafe {
        UnregisterHotKey(main, HOTKEY_ID);
    }
    match register_hotkey(main, mods, vk) {
        Ok(()) => {
            HOTKEY_MODS.store(mods, Ordering::Relaxed);
            HOTKEY_VK.store(vk, Ordering::Relaxed);
            log(&format!(
                "screenshot hotkey {} registered",
                hotkey_label(mods, vk)
            ));
            Ok(())
        }
        Err(e) => {
            let _ = register_hotkey(main, old_mods, old_vk);
            Err(format!(
                "快捷键 {} 注册失败（错误码 {}），可能已被其他程序占用",
                hotkey_label(mods, vk),
                e
            ))
        }
    }
}

/// 在 GUI 启动时调用：注册全局截图热键
pub fn init(main: HWND) {
    MAIN.store(main as usize, Ordering::Relaxed);
    let (mods, vk) = load_screenshot_hotkey();
    HOTKEY_MODS.store(mods, Ordering::Relaxed);
    HOTKEY_VK.store(vk, Ordering::Relaxed);
    let label = hotkey_label(mods, vk);
    if let Err(e) = register_hotkey(main, mods, vk) {
        log(&format!("screenshot hotkey {} register failed err={}", label, e));
    } else {
        log(&format!("screenshot hotkey {} registered", label));
    }
}

/// 退出时注销热键并关闭可能仍打开的选区窗口
pub fn shutdown() {
    let m = main_hwnd();
    if !m.is_null() {
        unsafe {
            UnregisterHotKey(m, HOTKEY_ID);
        }
    }
    let h = { state().lock().unwrap().hwnd };
    if !h.is_null() {
        unsafe {
            DestroyWindow(h);
        }
    }
    let open: Vec<usize> = pins().lock().unwrap().drain(..).collect();
    for p in open {
        unsafe {
            DestroyWindow(p as HWND);
        }
    }
}

/// 主窗口收到 WM_HOTKEY 时调用
pub fn on_hotkey() {
    start_capture();
}

fn start_capture() {
    {
        let st = state().lock().unwrap();
        if st.active {
            return;
        }
    }
    unsafe {
        let hinst = GetModuleHandleW(ptr::null());
        let cls = wide(OVERLAY_CLASS);
        let cursor = LoadCursorW(ptr::null_mut(), IDC_CROSS as *const u16);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(shot_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: ptr::null_mut(),
            hCursor: cursor,
            hbrBackground: ptr::null_mut(),
            lpszMenuName: ptr::null(),
            lpszClassName: cls.as_ptr(),
            hIconSm: ptr::null_mut(),
        };
        RegisterClassExW(&wc);

        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let mut w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let mut h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        if w <= 0 || h <= 0 {
            w = GetSystemMetrics(0);
            h = GetSystemMetrics(1);
        }
        if w <= 0 || h <= 0 {
            log("screenshot screen size invalid");
            return;
        }

        let screen = GetDC(ptr::null_mut());
        let shot_dc = CreateCompatibleDC(screen);
        let mut bi: BITMAPINFO = std::mem::zeroed();
        bi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: (w as u32) * (h as u32) * 4,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };
        let mut bits: *mut c_void = ptr::null_mut();
        let shot_bmp = CreateDIBSection(screen, &bi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
        let ok = if !shot_bmp.is_null() {
            SelectObject(shot_dc, shot_bmp);
            BitBlt(shot_dc, 0, 0, w, h, screen, vx, vy, SRCCOPY)
        } else {
            0
        };

        // 预先合成“变暗的截图”底图，避免每次重绘都先画亮图再叠遮罩导致闪屏
        let dim_dc = CreateCompatibleDC(screen);
        let mut dbits: *mut c_void = ptr::null_mut();
        let dim_bmp = CreateDIBSection(screen, &bi, DIB_RGB_COLORS, &mut dbits, ptr::null_mut(), 0);
        let mut dim_ok = false;
        if !dim_bmp.is_null() {
            SelectObject(dim_dc, dim_bmp);
            if !dbits.is_null() {
                let n = (w as usize) * (h as usize);
                let p = dbits as *mut u32;
                for i in 0..n {
                    *p.add(i) = 0x78000000;
                }
            }
            dim_ok = true;
        }
        let base_dc = CreateCompatibleDC(screen);
        let mut bbits: *mut c_void = ptr::null_mut();
        let base_bmp = CreateDIBSection(screen, &bi, DIB_RGB_COLORS, &mut bbits, ptr::null_mut(), 0);
        if !base_bmp.is_null() && !shot_bmp.is_null() {
            SelectObject(base_dc, base_bmp);
            BitBlt(base_dc, 0, 0, w, h, shot_dc, 0, 0, SRCCOPY);
            if dim_ok {
                let bf = BLENDFUNCTION {
                    BlendOp: 0,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: 1, // AC_SRC_ALPHA
                };
                AlphaBlend(base_dc, 0, 0, w, h, dim_dc, 0, 0, w, h, bf);
            }
        }
        if !dim_dc.is_null() {
            DeleteDC(dim_dc);
        }
        if !dim_bmp.is_null() {
            DeleteObject(dim_bmp);
        }

        // 双缓冲：每帧先画到内存位图，再一次性拷贝到窗口，避免逐层绘制的闪烁
        let back_dc = CreateCompatibleDC(screen);
        let mut kbits: *mut c_void = ptr::null_mut();
        let back_bmp = CreateDIBSection(screen, &bi, DIB_RGB_COLORS, &mut kbits, ptr::null_mut(), 0);
        if !back_bmp.is_null() {
            SelectObject(back_dc, back_bmp);
        }
        ReleaseDC(ptr::null_mut(), screen);

        if shot_bmp.is_null() || base_bmp.is_null() || back_bmp.is_null() || ok == 0 {
            if !shot_dc.is_null() {
                DeleteDC(shot_dc);
            }
            if !shot_bmp.is_null() {
                DeleteObject(shot_bmp);
            }
            if !base_dc.is_null() {
                DeleteDC(base_dc);
            }
            if !base_bmp.is_null() {
                DeleteObject(base_bmp);
            }
            if !back_dc.is_null() {
                DeleteDC(back_dc);
            }
            if !back_bmp.is_null() {
                DeleteObject(back_bmp);
            }
            log("screenshot capture screen failed");
            return;
        }

        let title = wide("截图");
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            cls.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            vx,
            vy,
            w,
            h,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null_mut(),
        );
        if hwnd.is_null() {
            let e = GetLastError();
            DeleteDC(shot_dc);
            DeleteObject(shot_bmp);
            DeleteDC(base_dc);
            DeleteObject(base_bmp);
            DeleteDC(back_dc);
            DeleteObject(back_bmp);
            log(&format!("screenshot overlay create failed err={}", e));
            return;
        }

        {
            let mut st = state().lock().unwrap();
            st.active = true;
            st.hwnd = hwnd;
            st.shot_dc = shot_dc;
            st.shot_bmp = shot_bmp;
            st.base_dc = base_dc;
            st.base_bmp = base_bmp;
            st.back_dc = back_dc;
            st.back_bmp = back_bmp;
            st.bits = bits as usize;
            st.w = w;
            st.h = h;
            st.sel = None;
            st.dragging = false;
            st.start = (0, 0);
            st.rects.clear();
            st.drawing_rect = false;
            st.rect_start = (0, 0);
            st.rect_cur = None;
            st.status = "拖拽选择截图区域  ·  Ctrl+C 复制  ·  Ctrl+S 保存  ·  C 固定  ·  Esc / 右键 取消".to_string();
            st.close_at = None;
        }

        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        SetFocus(hwnd);
        // 选区期间临时注册全局热键，避免焦点不在选区窗口时 Ctrl+S / Ctrl+C / Esc 失效
        let _ = RegisterHotKey(hwnd, HK_SAVE, MOD_CONTROL, VK_S);
        let _ = RegisterHotKey(hwnd, HK_COPY, MOD_CONTROL, VK_C);
        let _ = RegisterHotKey(hwnd, HK_ESC, 0, VK_ESCAPE);
                SetTimer(hwnd, 1, 80, ptr::null_mut());
        InvalidateRect(hwnd, ptr::null(), 1);
        log(&format!("screenshot start {}x{} at {}+{}", w, h, vx, vy));
    }
}

fn clamp_sel(st: &ShotState, x1: i32, y1: i32, x2: i32, y2: i32) -> (i32, i32, i32, i32) {
    let ax = x1.clamp(0, st.w);
    let ay = y1.clamp(0, st.h);
    let bx = x2.clamp(0, st.w);
    let by = y2.clamp(0, st.h);
    (ax.min(bx), ay.min(by), ax.max(bx), ay.max(by))
}

fn clamp_rect_to_sel(sel: (i32, i32, i32, i32), x1: i32, y1: i32, x2: i32, y2: i32) -> (i32, i32, i32, i32) {
    let ax = x1.clamp(sel.0, sel.2);
    let ay = y1.clamp(sel.1, sel.3);
    let bx = x2.clamp(sel.0, sel.2);
    let by = y2.clamp(sel.1, sel.3);
    (ax.min(bx), ay.min(by), ax.max(bx), ay.max(by))
}

fn sel_status(w: i32, h: i32, n: usize) -> String {
    if n == 0 {
        format!(
            "已选 {}×{}  ·  框内拖拽画红框  ·  Ctrl+C 复制  ·  Ctrl+S 保存  ·  C 固定  ·  Esc / 右键 取消",
            w, h
        )
    } else {
        format!(
            "已选 {}×{}  ·  已画 {} 个红框  ·  Ctrl+Z 撤销  ·  Ctrl+C 复制  ·  Ctrl+S 保存  ·  C 固定  ·  Esc 取消",
            w, h, n
        )
    }
}

const ANNOT_R: u8 = 239;
const ANNOT_G: u8 = 68;
const ANNOT_B: u8 = 68;
const ANNOT_T: i32 = 2;

fn draw_rect_gdi(g: HDC, rc: (i32, i32, i32, i32)) {
    let (l, t, rr, b) = rc;
    if rr <= l || b <= t {
        return;
    }
    let c = rgb(ANNOT_R as u32, ANNOT_G as u32, ANNOT_B as u32);
    fill_rect(g, r(l, t, rr, (t + ANNOT_T).min(b)), c);
    fill_rect(g, r(l, (b - ANNOT_T).max(t), rr, b), c);
    fill_rect(g, r(l, t, (l + ANNOT_T).min(rr), b), c);
    fill_rect(g, r((rr - ANNOT_T).max(l), t, rr, b), c);
}

fn end_overlay(hwnd: HWND) {
    unsafe {
        ReleaseCapture();
        DestroyWindow(hwnd);
    }
}

unsafe extern "system" fn shot_proc(hwnd: HWND, msg: UINT, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            paint_shot(hwnd);
            0
        }
        WM_LBUTTONDOWN => {
            let x = (lp & 0xffff) as i16 as i32;
            let y = ((lp >> 16) & 0xffff) as i16 as i32;
            // 点击底部“固定”按钮
            let hit_pin = {
                let st = state().lock().unwrap();
                if st.active && !st.dragging && st.sel.is_some() {
                    let b = pin_button_rect(&st);
                    x >= b.0 && x <= b.2 && y >= b.1 && y <= b.3
                } else {
                    false
                }
            };
            if hit_pin {
                do_pin(hwnd);
                return 0;
            }
            {
                let mut st = state().lock().unwrap();
                if !st.active {
                    return 0;
                }
                let inside_sel = if !st.dragging && !st.drawing_rect {
                    st.sel.map(|s| x >= s.0 && x <= s.2 && y >= s.1 && y <= s.3).unwrap_or(false)
                } else {
                    false
                };
                if inside_sel {
                    if let Some(sel) = st.sel {
                        st.drawing_rect = true;
                        st.rect_start = (x, y);
                        st.rect_cur = Some(clamp_rect_to_sel(sel, x, y, x, y));
                        st.status = "松开鼠标完成红框  ·  Ctrl+Z 撤销  ·  Esc / 右键 取消".to_string();
                    }
                } else {
                    st.drawing_rect = false;
                    st.rect_cur = None;
                    st.rects.clear();
                    st.dragging = true;
                    st.start = (x, y);
                    st.sel = Some(clamp_sel(&st, x, y, x, y));
                    st.status = "松开鼠标完成选区  ·  Ctrl+C 复制  ·  Ctrl+S 保存  ·  C 固定  ·  Esc / 右键 取消".to_string();
                }
                st.close_at = None;
            }
            SetCapture(hwnd);
            InvalidateRect(hwnd, ptr::null(), 0);
            0
        }
        WM_MOUSEMOVE => {
            let x = (lp & 0xffff) as i16 as i32;
            let y = ((lp >> 16) & 0xffff) as i16 as i32;
            let changed = {
                let mut st = state().lock().unwrap();
                if st.active && st.drawing_rect {
                    if let Some(sel) = st.sel {
                        st.rect_cur = Some(clamp_rect_to_sel(sel, st.rect_start.0, st.rect_start.1, x, y));
                        true
                    } else {
                        false
                    }
                } else if st.active && st.dragging {
                    let cur = clamp_sel(&st, st.start.0, st.start.1, x, y);
                    st.sel = Some(cur);
                    true
                } else {
                    false
                }
            };
            if changed {
                InvalidateRect(hwnd, ptr::null(), 0);
            }
            0
        }
        WM_LBUTTONUP => {
            let x = (lp & 0xffff) as i16 as i32;
            let y = ((lp >> 16) & 0xffff) as i16 as i32;
            let mut need_invalid = false;
            {
                let mut st = state().lock().unwrap();
                if st.active && st.drawing_rect {
                    st.drawing_rect = false;
                    let cur = st.rect_cur.take().or_else(|| {
                        st.sel.map(|sel| clamp_rect_to_sel(sel, st.rect_start.0, st.rect_start.1, x, y))
                    });
                    if let Some(rc) = cur {
                        if rc.2 - rc.0 >= 4 && rc.3 - rc.1 >= 4 {
                            st.rects.push(rc);
                        }
                    }
                    if let Some(sel) = st.sel {
                        st.status = sel_status(sel.2 - sel.0, sel.3 - sel.1, st.rects.len());
                    }
                    need_invalid = true;
                } else if st.active && st.dragging {
                    st.dragging = false;
                    let cur = clamp_sel(&st, st.start.0, st.start.1, x, y);
                    if cur.2 - cur.0 < 3 || cur.3 - cur.1 < 3 {
                        st.sel = None;
                        st.rects.clear();
                        st.status =
                            "拖拽选择截图区域  ·  Ctrl+C 复制  ·  Ctrl+S 保存  ·  C 固定  ·  Esc / 右键 取消".to_string();
                    } else {
                        st.sel = Some(cur);
                        st.rects.clear();
                        st.status = sel_status(cur.2 - cur.0, cur.3 - cur.1, 0);
                    }
                    need_invalid = true;
                }
            }
            ReleaseCapture();
            if need_invalid {
                InvalidateRect(hwnd, ptr::null(), 0);
            }
            0
        }
        WM_RBUTTONDOWN => {
            end_overlay(hwnd);
            0
        }
        WM_KEYDOWN => {
            handle_key(hwnd, wp as u32);
            0
        }
        WM_HOTKEY => {
            let id = wp as i32;
            if id == HK_SAVE {
                do_save(hwnd);
            } else if id == HK_COPY {
                do_copy(hwnd);
            } else if id == HK_ESC {
                end_overlay(hwnd);
            }
            0
        }
        WM_TIMER => {
            if wp == 1 {
                let expired = {
                    let st = state().lock().unwrap();
                    st.close_at.map(|t| Instant::now() >= t).unwrap_or(false)
                };
                if expired {
                    end_overlay(hwnd);
                }
            }
            0
        }
        WM_DESTROY => {
            on_destroy(hwnd);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn handle_key(hwnd: HWND, vk: u32) {
    if vk == VK_ESCAPE {
        end_overlay(hwnd);
        return;
    }
    if vk == 0x43 && (unsafe { GetKeyState(VK_CONTROL) } as u16 & 0x8000) == 0 {
        // 单独按 C：固定当前选区截图（Ctrl+C 仍为复制）
        do_pin(hwnd);
        return;
    }
    let ctrl = (unsafe { GetKeyState(VK_CONTROL) } as u16 & 0x8000) != 0;
    if !ctrl {
        return;
    }
    if vk == VK_S {
        do_save(hwnd);
    } else if vk == VK_C {
        do_copy(hwnd);
    } else if vk == 0x5A {
        // Ctrl+Z：撤销上一个红框
        let changed = {
            let mut st = state().lock().unwrap();
            if st.active && !st.dragging && !st.drawing_rect && st.rects.pop().is_some() {
                if let Some(sel) = st.sel {
                    st.status = sel_status(sel.2 - sel.0, sel.3 - sel.1, st.rects.len());
                }
                true
            } else {
                false
            }
        };
        if changed {
            unsafe {
                InvalidateRect(hwnd, ptr::null(), 1);
            }
        }
    }
}

/// 从截屏 DIB 中裁剪选区像素（32bpp 顶向下，BGRA），并把红框标注合成到结果中
fn crop_pixels(st: &ShotState, sel: (i32, i32, i32, i32)) -> (i32, i32, Vec<u8>) {
    let (x1, y1, x2, y2) = sel;
    let rw = (x2 - x1).max(0);
    let rh = (y2 - y1).max(0);
    if rw <= 0 || rh <= 0 || st.bits == 0 {
        return (0, 0, Vec::new());
    }
    let stride = st.w as usize * 4;
    let src = st.bits as *const u8;
    let row_bytes = rw as usize * 4;
    let mut out = vec![0u8; row_bytes * rh as usize];
    unsafe {
        for row in 0..rh as usize {
            let from = src.add((y1 as usize + row) * stride + x1 as usize * 4);
            let to = out.as_mut_ptr().add(row * row_bytes);
            ptr::copy_nonoverlapping(from, to, row_bytes);
        }
    }
    for &(ax1, ay1, ax2, ay2) in &st.rects {
        draw_rect_pixels(&mut out, rw, rh, ax1 - x1, ay1 - y1, ax2 - x1, ay2 - y1);
    }
    (rw, rh, out)
}

fn set_annot_pixel(pixels: &mut [u8], rw: i32, rh: i32, x: i32, y: i32) {
    if x < 0 || y < 0 || x >= rw || y >= rh {
        return;
    }
    let idx = ((y as usize) * (rw as usize) + x as usize) * 4;
    if idx + 3 < pixels.len() {
        pixels[idx] = ANNOT_B;
        pixels[idx + 1] = ANNOT_G;
        pixels[idx + 2] = ANNOT_R;
        pixels[idx + 3] = 255;
    }
}

fn draw_rect_pixels(pixels: &mut [u8], rw: i32, rh: i32, l: i32, t: i32, rr: i32, b: i32) {
    let l = l.max(0);
    let t = t.max(0);
    let rr = rr.min(rw);
    let b = b.min(rh);
    if rr <= l || b <= t {
        return;
    }
    for k in 0..ANNOT_T {
        for x in l..rr {
            set_annot_pixel(pixels, rw, rh, x, t + k);
            set_annot_pixel(pixels, rw, rh, x, b - 1 - k);
        }
        for y in t..b {
            set_annot_pixel(pixels, rw, rh, l + k, y);
            set_annot_pixel(pixels, rw, rh, rr - 1 - k, y);
        }
    }
}

fn gdiplus_ready() -> bool {
    *GDIP.get_or_init(|| {
        let input = GdiplusStartupInput {
            GdiplusVersion: 1,
            DebugEventCallback: ptr::null_mut(),
            SuppressBackgroundThread: 0,
            SuppressExternalCodecs: 0,
        };
        let mut token: usize = 0;
        let st = unsafe { GdiplusStartup(&mut token, &input, ptr::null_mut()) };
        st == 0
    })
}

fn screenshot_dir() -> PathBuf {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        PathBuf::from(profile).join("Pictures").join("Screenshots")
    } else {
        data_dir().join("screenshots")
    }
}

fn save_png(rw: i32, rh: i32, pixels: &[u8]) -> Result<PathBuf, String> {
    if !gdiplus_ready() {
        return Err("GDI+ 初始化失败".to_string());
    }
    let dir = screenshot_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建目录失败：{}", e))?;
    let now = local_now();
    let base = format!(
        "Screenshot_{:04}{:02}{:02}_{:02}{:02}{:02}",
        now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond
    );
    let mut path = dir.join(format!("{}.png", base));
    let mut n = 1;
    while path.exists() {
        path = dir.join(format!("{}_{}.png", base, n));
        n += 1;
    }

    let mut bitmap: *mut c_void = ptr::null_mut();
    // PixelFormat32bppRGB = 0x22009
    let st = unsafe {
        GdipCreateBitmapFromScan0(
            rw,
            rh,
            rw * 4,
            0x22009,
            pixels.as_ptr() as *mut u8,
            &mut bitmap,
        )
    };
    if st != 0 || bitmap.is_null() {
        return Err(format!("创建位图失败 (err={})", st));
    }
    let png_clsid = GUID {
        data1: 0x557C_F406,
        data2: 0x1A04,
        data3: 0x11D3,
        data4: [0x9A, 0x73, 0x00, 0x00, 0xF8, 0x1E, 0xF3, 0x2E],
    };
    let wpath = wide(path.to_string_lossy().as_ref());
    let res = unsafe { GdipSaveImageToFile(bitmap, wpath.as_ptr(), &png_clsid, ptr::null_mut()) };
    unsafe {
        GdipDisposeImage(bitmap);
    }
    if res != 0 {
        return Err(format!("保存 PNG 失败 (err={})", res));
    }
    Ok(path)
}

fn set_clipboard_dib(owner: HWND, rw: i32, rh: i32, pixels: &[u8]) -> bool {
    let header_size = std::mem::size_of::<BITMAPINFOHEADER>();
    let img_size = rw as usize * rh as usize * 4;
    let total = header_size + img_size;
    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE, total);
        if hmem.is_null() {
            return false;
        }
        let base = GlobalLock(hmem) as *mut u8;
        if base.is_null() {
            GlobalFree(hmem);
            return false;
        }
        let hdr = BITMAPINFOHEADER {
            biSize: header_size as u32,
            biWidth: rw,
            biHeight: rh,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: img_size as u32,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };
        ptr::copy_nonoverlapping(
            &hdr as *const BITMAPINFOHEADER as *const u8,
            base,
            header_size,
        );
        // 剪贴板 CF_DIB 使用自底向上行序，并把 alpha 置为不透明
        let dst = base.add(header_size);
        let row_bytes = rw as usize * 4;
        for row in 0..rh as usize {
            let src_row = (rh as usize - 1 - row) * row_bytes;
            let dst_row = dst.add(row * row_bytes);
            ptr::copy_nonoverlapping(pixels.as_ptr().add(src_row), dst_row, row_bytes);
            for x in 0..rw as usize {
                *dst_row.add(x * 4 + 3) = 0xFF;
            }
        }
        GlobalUnlock(hmem);
        if OpenClipboard(owner) == 0 {
            GlobalFree(hmem);
            return false;
        }
        EmptyClipboard();
        let ok = !SetClipboardData(CF_DIB, hmem).is_null();
        CloseClipboard();
        if !ok {
            GlobalFree(hmem);
        }
        ok
    }
}

fn do_save(hwnd: HWND) {
    let cropped = {
        let st = state().lock().unwrap();
        if !st.active || st.dragging {
            return;
        }
        match st.sel {
            Some(sel) => crop_pixels(&st, sel),
            None => return,
        }
    };
    let (rw, rh, pixels) = cropped;
    if rw <= 0 || rh <= 0 {
        return;
    }
    match save_png(rw, rh, &pixels) {
        Ok(path) => {
            let text = format!("已保存到：{}", path.display());
            log(&format!("screenshot saved: {}", path.display()));
            {
                let mut st = state().lock().unwrap();
                st.status = text.clone();
                st.close_at = Some(Instant::now() + Duration::from_millis(2400));
            }
            notify_balloon("截图已保存", &text);
            unsafe {
                InvalidateRect(hwnd, ptr::null(), 1);
            }
        }
        Err(e) => {
            let text = format!("保存失败：{}", e);
            log(&format!("screenshot save failed: {}", e));
            {
                let mut st = state().lock().unwrap();
                st.status = text;
                st.close_at = Some(Instant::now() + Duration::from_millis(2400));
            }
            unsafe {
                InvalidateRect(hwnd, ptr::null(), 1);
            }
        }
    }
}

fn do_copy(hwnd: HWND) {
    let cropped = {
        let st = state().lock().unwrap();
        if !st.active || st.dragging {
            return;
        }
        match st.sel {
            Some(sel) => crop_pixels(&st, sel),
            None => return,
        }
    };
    let (rw, rh, pixels) = cropped;
    if rw <= 0 || rh <= 0 {
        return;
    }
    if set_clipboard_dib(hwnd, rw, rh, &pixels) {
        log(&format!("screenshot copied to clipboard {}x{}", rw, rh));
        notify_balloon("截图已复制", "截图已复制到剪贴板");
        end_overlay(hwnd);
    } else {
        let mut st = state().lock().unwrap();
        st.status = "复制到剪贴板失败".to_string();
        st.close_at = Some(Instant::now() + Duration::from_millis(1800));
        drop(st);
        unsafe {
            InvalidateRect(hwnd, ptr::null(), 1);
        }
    }
}

fn notify_balloon(title: &str, body: &str) {
    let main = main_hwnd();
    if main.is_null() {
        return;
    }
    unsafe {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = main;
        nid.uID = 1;
        nid.uFlags = NIF_INFO;
        nid.dwInfoFlags = NIIF_INFO;
        let t: Vec<u16> = title.encode_utf16().take(nid.szInfoTitle.len() - 1).collect();
        nid.szInfoTitle[..t.len()].copy_from_slice(&t);
        let b: Vec<u16> = body.encode_utf16().take(nid.szInfo.len() - 1).collect();
        nid.szInfo[..b.len()].copy_from_slice(&b);
        Shell_NotifyIconW(NIM_MODIFY, &mut nid);
    }
}

fn on_destroy(hwnd: HWND) {
    let mut st = state().lock().unwrap();
    if st.hwnd != hwnd {
        return;
    }
    unsafe {
        KillTimer(hwnd, 1);
        UnregisterHotKey(hwnd, HK_SAVE);
        UnregisterHotKey(hwnd, HK_COPY);
        UnregisterHotKey(hwnd, HK_ESC);
                if !st.shot_dc.is_null() {
            DeleteDC(st.shot_dc);
        }
        if !st.shot_bmp.is_null() {
            DeleteObject(st.shot_bmp);
        }
        if !st.base_dc.is_null() {
            DeleteDC(st.base_dc);
        }
        if !st.base_bmp.is_null() {
            DeleteObject(st.base_bmp);
        }
        if !st.back_dc.is_null() {
            DeleteDC(st.back_dc);
        }
        if !st.back_bmp.is_null() {
            DeleteObject(st.back_bmp);
        }
    }
    st.shot_dc = ptr::null_mut();
    st.shot_bmp = ptr::null_mut();
    st.base_dc = ptr::null_mut();
    st.base_bmp = ptr::null_mut();
    st.back_dc = ptr::null_mut();
    st.back_bmp = ptr::null_mut();
    st.bits = 0;
    st.sel = None;
    st.dragging = false;
    st.rects.clear();
    st.drawing_rect = false;
    st.rect_start = (0, 0);
    st.rect_cur = None;
    st.close_at = None;
    st.hwnd = ptr::null_mut();
    st.active = false;
}

/// 底部“固定”按钮区域（相对截图浮层坐标）
fn pin_button_rect(st: &ShotState) -> (i32, i32, i32, i32) {
    (st.w - 132, st.h - 38, st.w - 18, st.h - 10)
}

/// 把当前选区固定到屏幕上：点击底部“固定 (C)”按钮，或按 C
fn do_pin(hwnd: HWND) {
    let data = {
        let st = state().lock().unwrap();
        if !st.active || st.dragging {
            return;
        }
        let sel = match st.sel {
            Some(s) => s,
            None => return,
        };
        let (rw, rh, pixels) = crop_pixels(&st, sel);
        if rw <= 0 || rh <= 0 {
            return;
        }
        let mut wr: RECT = unsafe { std::mem::zeroed() };
        unsafe {
            GetWindowRect(hwnd, &mut wr);
        }
        (wr.left + sel.0, wr.top + sel.1, rw, rh, pixels)
    };
    let (x, y, rw, rh, pixels) = data;
    if unsafe { create_pin(x, y, rw, rh, &pixels) } {
        end_overlay(hwnd);
    }
}

unsafe fn create_pin(x: i32, y: i32, rw: i32, rh: i32, pixels: &[u8]) -> bool {
    let hinst = GetModuleHandleW(ptr::null());
    let cls = wide(PIN_CLASS);
    let cursor = LoadCursorW(ptr::null_mut(), IDC_SIZEALL as *const u16);
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_DBLCLKS,
        lpfnWndProc: Some(pin_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst,
        hIcon: ptr::null_mut(),
        hCursor: cursor,
        hbrBackground: ptr::null_mut(),
        lpszMenuName: ptr::null(),
        lpszClassName: cls.as_ptr(),
        hIconSm: ptr::null_mut(),
    };
    RegisterClassExW(&wc);
    let title = wide("已固定截图");
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
        cls.as_ptr(),
        title.as_ptr(),
        WS_POPUP,
        x,
        y,
        rw,
        rh,
        ptr::null_mut(),
        ptr::null_mut(),
        hinst,
        ptr::null_mut(),
    );
    if hwnd.is_null() {
        log(&format!("screenshot pin create window failed err={}", GetLastError()));
        return false;
    }
    let screen = GetDC(ptr::null_mut());
    let mem_dc = CreateCompatibleDC(screen);
    let mut bi: BITMAPINFO = std::mem::zeroed();
    bi.bmiHeader = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: rw,
        biHeight: -rh,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        biSizeImage: (rw as u32) * (rh as u32) * 4,
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };
    let mut bits: *mut c_void = ptr::null_mut();
    let bmp = CreateDIBSection(screen, &bi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
    ReleaseDC(ptr::null_mut(), screen);
    if mem_dc.is_null() || bmp.is_null() || bits.is_null() {
        DestroyWindow(hwnd);
        if !mem_dc.is_null() {
            DeleteDC(mem_dc);
        }
        if !bmp.is_null() {
            DeleteObject(bmp);
        }
        return false;
    }
    SelectObject(mem_dc, bmp);
    ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u8, pixels.len());
    let state = Box::new(PinState {
        mem_dc,
        bmp,
        w: rw,
        h: rh,
        dragging: false,
        drag_off: (0, 0),
    });
    let raw = Box::into_raw(state);
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw as isize);
    pins().lock().unwrap().push(hwnd as usize);
    ShowWindow(hwnd, SW_SHOW);
    UpdateWindow(hwnd);
    log(&format!("screenshot pinned {}x{} at {}+{}", rw, rh, x, y));
    true
}

unsafe extern "system" fn pin_proc(hwnd: HWND, msg: UINT, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let p = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PinState;
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            if !p.is_null() && !(*p).mem_dc.is_null() {
                let w = (*p).w;
                let h = (*p).h;
                BitBlt(hdc, 0, 0, w, h, (*p).mem_dc, 0, 0, SRCCOPY);
                // 2px 蓝色边框，明确固定范围
                fill_rect(hdc, r(0, 0, w, 2), C_BLUE);
                fill_rect(hdc, r(0, h - 2, w, h), C_BLUE);
                fill_rect(hdc, r(0, 0, 2, h), C_BLUE);
                fill_rect(hdc, r(w - 2, 0, w, h), C_BLUE);
            }
            EndPaint(hwnd, &ps);
            0
        }
        WM_LBUTTONDOWN => {
            if !p.is_null() {
                let mut pt: POINT = std::mem::zeroed();
                let mut wr: RECT = std::mem::zeroed();
                GetCursorPos(&mut pt);
                GetWindowRect(hwnd, &mut wr);
                (*p).dragging = true;
                (*p).drag_off = (pt.x - wr.left, pt.y - wr.top);
                SetCapture(hwnd);
                SetForegroundWindow(hwnd);
                SetFocus(hwnd);
            }
            0
        }
        WM_MOUSEMOVE => {
            if !p.is_null() && (*p).dragging {
                let mut pt: POINT = std::mem::zeroed();
                GetCursorPos(&mut pt);
                let off = (*p).drag_off;
                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    pt.x - off.0,
                    pt.y - off.1,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
            0
        }
        WM_LBUTTONUP => {
            if !p.is_null() && (*p).dragging {
                (*p).dragging = false;
                ReleaseCapture();
            }
            0
        }
        WM_LBUTTONDBLCLK | WM_RBUTTONDOWN => {
            DestroyWindow(hwnd);
            0
        }
        WM_KEYDOWN => {
            if wp as u32 == VK_ESCAPE {
                DestroyWindow(hwnd);
            }
            0
        }
        WM_DESTROY => {
            if !p.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                if !(*p).mem_dc.is_null() {
                    DeleteDC((*p).mem_dc);
                }
                if !(*p).bmp.is_null() {
                    DeleteObject((*p).bmp);
                }
                drop(Box::from_raw(p));
            }
            pins().lock().unwrap().retain(|&h| h != hwnd as usize);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn paint_shot(hwnd: HWND) {
    unsafe {
        let mut ps: PAINTSTRUCT = std::mem::zeroed();
        let hdc = BeginPaint(hwnd, &mut ps);
        let st = state().lock().unwrap();
        if st.active
            && !st.shot_dc.is_null()
            && !st.base_dc.is_null()
            && !st.back_dc.is_null()
        {
            let w = st.w;
            let h = st.h;
            let g = st.back_dc;
            // 整个画面先在内存 DC 中合成，最后只做一次 BitBlt 到窗口
            BitBlt(g, 0, 0, w, h, st.base_dc, 0, 0, SRCCOPY);

            if let Some((x1, y1, x2, y2)) = st.sel {
                let rw = x2 - x1;
                let rh = y2 - y1;
                if rw > 0 && rh > 0 {
                    // 选区内恢复原图亮度
                    BitBlt(g, x1, y1, rw, rh, st.shot_dc, x1, y1, SRCCOPY);
                    // 蓝色选区边框（2px）
                    let t = 2;
                    fill_rect(g, r(x1 - t, y1 - t, x2 + t, y1), C_BLUE);
                    fill_rect(g, r(x1 - t, y2, x2 + t, y2 + t), C_BLUE);
                    fill_rect(g, r(x1 - t, y1, x1, y2), C_BLUE);
                    fill_rect(g, r(x2, y1, x2 + t, y2), C_BLUE);
                    // 红色标注框
                    for &rc in &st.rects {
                        draw_rect_gdi(g, rc);
                    }
                    if st.drawing_rect {
                        if let Some(rc) = st.rect_cur {
                            draw_rect_gdi(g, rc);
                        }
                    }
                    // 尺寸标签
                    let label = format!("{} × {}", rw, rh);
                    let lw = 92;
                    let lx = x1.clamp(0, (w - lw).max(0));
                    let ly = if y1 >= 28 { y1 - 26 } else { y1 + 4 };
                    fill_rect(g, r(lx, ly, lx + lw, ly + 22), C_BLUE);
                    SelectObject(g, font() as HGDIOBJ);
                    draw_text(
                        g,
                        &label,
                        r(lx, ly, lx + lw, ly + 22),
                        rgb(255, 255, 255),
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                    );
                }
            }

            // 底部提示栏
            let bar = r(0, h - 46, w, h);
            fill_rect(g, bar, rgb(15, 23, 42));
            SelectObject(g, font() as HGDIOBJ);
            draw_text(
                g,
                &st.status,
                r(20, h - 46, w - 140, h),
                rgb(226, 232, 240),
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            if st.sel.is_some() && !st.dragging {
                let b = pin_button_rect(&st);
                let br = r(b.0, b.1, b.2, b.3);
                fill_rect(g, br, C_BLUE);
                draw_text(
                    g,
                    "固定 (C)",
                    br,
                    rgb(255, 255, 255),
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
            }

            BitBlt(hdc, 0, 0, w, h, g, 0, 0, SRCCOPY);
        }
        drop(st);
        EndPaint(hwnd, &ps);
    }
}