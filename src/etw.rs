//! 基于 ETW（Microsoft-Windows-Kernel-Network）的进程级网络统计。
//! 内核直接在事件负载里给出 PID 和字节数，不依赖连接表反查，短连接也能准确归属。

use crate::util;
use crate::win::{self, GUID, HANDLE};
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::sync::{Mutex, OnceLock};

type TraceHandle = u64;

const EVENT_TRACE_REAL_TIME_MODE: u32 = 0x0000_0100;
const PROCESS_TRACE_MODE_REAL_TIME: u32 = 0x0000_0100;
const PROCESS_TRACE_MODE_EVENT_RECORD: u32 = 0x1000_0000;
const EVENT_CONTROL_CODE_ENABLE_PROVIDER: u32 = 1;
const EVENT_TRACE_CONTROL_STOP: u32 = 1;
const ERROR_ALREADY_EXISTS: u32 = 183;

// Microsoft-Windows-Kernel-Network {7DD42A49-5329-4832-8DFD-43D979153A88}
const KERNEL_NETWORK_GUID: GUID = GUID {
    data1: 0x7DD4_2A49,
    data2: 0x5329,
    data3: 0x4832,
    data4: [0x8D, 0xFD, 0x43, 0xD9, 0x79, 0x15, 0x3A, 0x88],
};

// Microsoft-Windows-Kernel-Process {22FB2CD6-0E7B-422B-A0C7-2FAD1FD0E716}
const KERNEL_PROCESS_GUID: GUID = GUID {
    data1: 0x22FB_2CD6,
    data2: 0x0E7B,
    data3: 0x422B,
    data4: [0xA0, 0xC7, 0x2F, 0xAD, 0x1F, 0xD0, 0xE7, 0x16],
};

fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

const SESSION_NAME: &str = "TrafficMonitorNetEtw";

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct EventDescriptor {
    id: u16,
    version: u8,
    channel: u8,
    level: u8,
    opcode: u8,
    task: u16,
    keyword: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct EventHeader {
    size: u16,
    header_type: u16,
    flags: u16,
    event_property: u16,
    thread_id: u32,
    process_id: u32,
    time_stamp: i64,
    provider_id: GUID,
    event_descriptor: EventDescriptor,
    processor_time: u64,
    activity_id: GUID,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct EtwBufferContext {
    processor_index: u16,
    logger_id: u16,
}

#[repr(C)]
struct EventRecord {
    event_header: EventHeader,
    buffer_context: EtwBufferContext,
    extended_data_count: u16,
    user_data_length: u16,
    extended_data: *mut c_void,
    user_data: *mut c_void,
    user_context: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct WnodeHeader {
    buffer_size: u32,
    provider_id: u32,
    historical_context: u64,
    timestamp_or_handle: i64,
    guid: GUID,
    client_context: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct EventTraceProperties {
    wnode: WnodeHeader,
    buffer_size: u32,
    minimum_buffers: u32,
    maximum_buffers: u32,
    maximum_file_size: u32,
    log_file_mode: u32,
    flush_timer: u32,
    enable_flags: u32,
    age_limit: i32,
    number_of_buffers: u32,
    free_buffers: u32,
    events_lost: u32,
    buffers_written: u32,
    log_buffers_lost: u32,
    real_time_buffers_lost: u32,
    logger_thread_id: HANDLE,
    log_file_name_offset: u32,
    logger_name_offset: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct EventTraceHeader {
    size: u16,
    field_type_flags: u16,
    version: u32,
    thread_id: u32,
    process_id: u32,
    time_stamp: i64,
    guid: GUID,
    processor_time: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct EventTrace {
    header: EventTraceHeader,
    instance_id: u32,
    parent_instance_id: u32,
    parent_guid: GUID,
    mof_data: *mut c_void,
    mof_length: u32,
    client_context: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TimeZoneInformation {
    bias: i32,
    standard_name: [u16; 32],
    standard_date: [u16; 8],
    standard_bias: i32,
    daylight_name: [u16; 32],
    daylight_date: [u16; 8],
    daylight_bias: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TraceLogfileHeader {
    buffer_size: u32,
    version: u32,
    provider_version: u32,
    number_of_processors: u32,
    end_time: i64,
    timer_resolution: u32,
    maximum_file_size: u32,
    log_file_mode: u32,
    buffers_written: u32,
    log_instance_guid: GUID,
    logger_name: *const u16,
    log_file_name: *const u16,
    time_zone: TimeZoneInformation,
    boot_time: i64,
    perf_freq: i64,
    start_time: i64,
    reserved_flags: u32,
    buffers_lost: u32,
}

type EventRecordCallback = unsafe extern "system" fn(*mut EventRecord);

#[repr(C)]
struct EventTraceLogfile {
    log_file_name: *const u16,
    logger_name: *const u16,
    current_time: i64,
    buffers_read: u32,
    process_trace_mode: u32,
    current_event: EventTrace,
    logfile_header: TraceLogfileHeader,
    buffer_callback: *mut c_void,
    buffer_size: u32,
    filled: u32,
    events_lost: u32,
    event_record_callback: Option<EventRecordCallback>,
    is_kernel_trace: u32,
    context: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Luid {
    low: u32,
    high: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct TokenPrivileges {
    privilege_count: u32,
    luid: Luid,
    attributes: u32,
}

#[link(name = "advapi32")]
extern "system" {
    fn StartTraceW(
        trace_handle: *mut TraceHandle,
        instance_name: *const u16,
        properties: *mut EventTraceProperties,
    ) -> u32;
    fn ControlTraceW(
        trace_handle: TraceHandle,
        instance_name: *const u16,
        properties: *mut EventTraceProperties,
        control_code: u32,
    ) -> u32;
    fn EnableTraceEx2(
        trace_handle: TraceHandle,
        provider_id: *const GUID,
        control_code: u32,
        level: u8,
        match_any_keyword: u64,
        match_all_keyword: u64,
        timeout: u32,
        enable_parameters: *mut c_void,
    ) -> u32;
    fn OpenTraceW(logfile: *mut EventTraceLogfile) -> TraceHandle;
    fn ProcessTrace(
        handle_array: *mut TraceHandle,
        handle_count: u32,
        start_time: *mut i64,
        end_time: *mut i64,
    ) -> u32;
    fn CloseTrace(trace_handle: TraceHandle) -> u32;
    fn OpenProcessToken(process: HANDLE, access: u32, token: *mut HANDLE) -> i32;
    fn LookupPrivilegeValueW(system_name: *const u16, name: *const u16, luid: *mut Luid) -> i32;
    fn AdjustTokenPrivileges(
        token: HANDLE,
        disable_all: i32,
        new_state: *const TokenPrivileges,
        buffer_length: u32,
        previous_state: *mut TokenPrivileges,
        return_length: *mut u32,
    ) -> i32;
}

struct EtwData {
    ok: bool,
    error: String,
    boot_id: u64,
    totals: HashMap<u32, (u64, u64)>,
    names: HashMap<u32, String>,
}

/// 首次看到某个 PID 时立即记录进程名，进程退出后仍能显示真实名称（如短命的 wpsupdate）
fn query_process_name(pid: u32) -> Option<String> {
    unsafe {
        let h = win::OpenProcess(win::PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = win::QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len);
        win::CloseHandle(h);
        if ok == 0 || len == 0 {
            return None;
        }
        let path = util::from_wide(&buf[..len as usize]);
        Some(crate::collector::friendly_name_from_path(&path))
    }
}

static STATE: OnceLock<Mutex<EtwData>> = OnceLock::new();

fn state() -> &'static Mutex<EtwData> {
    STATE.get_or_init(|| {
        Mutex::new(EtwData {
            ok: false,
            error: String::new(),
            boot_id: 0,
            totals: HashMap::new(),
            names: HashMap::new(),
        })
    })
}

fn set_error(msg: &str) {
    util::log(&format!("etw: {}", msg));
    if let Ok(mut g) = state().lock() {
        g.ok = false;
        g.error = msg.to_string();
    }
}

fn is_loopback_payload(id: u16, data: &[u8]) -> bool {
    match id {
        10 | 11 | 42 | 43 => {
            // daddr(4) + saddr(4) 在 PID/size 之后
            if data.len() < 16 {
                return false;
            }
            data[8] == 127 && data[12] == 127
        }
        26 | 27 | 58 | 59 => {
            if data.len() < 40 {
                return false;
            }
            let v6_lo = [0u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
            let d = &data[8..24];
            let s = &data[24..40];
            d == v6_lo && s == v6_lo
        }
        _ => false,
    }
}

/// 处理 Kernel-Process 的 ProcessStart 事件：进程一创建就记录 PID → 程序名，
/// 哪怕它瞬间退出、网络事件稍后才到达，也能识别归属程序。
unsafe fn handle_process_start(data: &[u8]) {
    if data.len() < 20 {
        return;
    }
    let pid = u32::from_ne_bytes([data[0], data[1], data[2], data[3]]);
    if pid == 0 {
        return;
    }
    // 负载中 ImageName 是 UTF-16 路径（\Device\HarddiskVolumeX\...），在 PID 之后扫描反斜杠起始串
    let mut off = 8usize;
    while off + 8 <= data.len() {
        let first = u16::from_ne_bytes([data[off], data[off + 1]]);
        if first == b'\\' as u16 {
            let mut chars = Vec::new();
            let mut p = off;
            while p + 2 <= data.len() {
                let c = u16::from_ne_bytes([data[p], data[p + 1]]);
                if c == 0 || c > 0x7f {
                    break;
                }
                chars.push(c);
                p += 2;
            }
            if chars.len() >= 6 {
                let path = util::from_wide(&chars);
                if path.contains('\\') {
                    let name = crate::collector::friendly_name_from_path(&path);
                    if let Ok(mut g) = state().lock() {
                        g.names.insert(pid, name);
                    }
                    return;
                }
            }
        }
        off += 2;
    }
}

unsafe extern "system" fn on_event(rec: *mut EventRecord) {
    if rec.is_null() {
        return;
    }
    let rec = &*rec;
    let id = rec.event_header.event_descriptor.id;
    if rec.user_data.is_null() || rec.user_data_length == 0 {
        return;
    }
    let data = std::slice::from_raw_parts(rec.user_data as *const u8, rec.user_data_length as usize);
    if guid_eq(&rec.event_header.provider_id, &KERNEL_PROCESS_GUID) {
        if id == 1 {
            handle_process_start(data);
        }
        return;
    }
    if !guid_eq(&rec.event_header.provider_id, &KERNEL_NETWORK_GUID) {
        return;
    }
    let up = matches!(id, 10 | 26 | 42 | 58); // send 事件
    let down = matches!(id, 11 | 27 | 43 | 59); // recv 事件
    if !up && !down {
        return;
    }
    if rec.user_data_length < 8 {
        return;
    }
    if is_loopback_payload(id, data) {
        return;
    }
    // 所有 Kernel-Network send/recv 模板的前两个字段都是 PID、size
    let pid = u32::from_ne_bytes([data[0], data[1], data[2], data[3]]);
    let size = u32::from_ne_bytes([data[4], data[5], data[6], data[7]]) as u64;
    if pid == 0 || size == 0 {
        return;
    }
    if let Ok(mut g) = state().lock() {
        let is_new = !g.totals.contains_key(&pid);
        let e = g.totals.entry(pid).or_insert((0, 0));
        if up {
            e.0 = e.0.saturating_add(size);
        } else {
            e.1 = e.1.saturating_add(size);
        }
        if is_new && !g.names.contains_key(&pid) {
            if let Some(n) = query_process_name(pid) {
                g.names.insert(pid, n);
            }
        }
    }
}

fn enable_privilege(name: &str) {
    let wname = util::wide(name);
    unsafe {
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(win::GetCurrentProcess(), 0x0028, &mut token) == 0 {
            return;
        }
        let mut luid = Luid::default();
        if LookupPrivilegeValueW(ptr::null(), wname.as_ptr(), &mut luid) != 0 {
            let tp = TokenPrivileges {
                privilege_count: 1,
                luid,
                attributes: 0x2, // SE_PRIVILEGE_ENABLED
            };
            AdjustTokenPrivileges(token, 0, &tp, 0, ptr::null_mut(), ptr::null_mut());
        }
        win::CloseHandle(token);
    }
}

fn make_props(name_w: &[u16]) -> Vec<u8> {
    let total = size_of::<EventTraceProperties>() + name_w.len() * 2;
    let mut buf = vec![0u8; total];
    unsafe {
        let p = buf.as_mut_ptr() as *mut EventTraceProperties;
        (*p).wnode.buffer_size = total as u32;
        (*p).buffer_size = 64;
        (*p).minimum_buffers = 4;
        (*p).maximum_buffers = 16;
        (*p).log_file_mode = EVENT_TRACE_REAL_TIME_MODE;
        (*p).flush_timer = 1;
        (*p).logger_name_offset = size_of::<EventTraceProperties>() as u32;
        let dst = buf.as_mut_ptr().add(size_of::<EventTraceProperties>()) as *mut u16;
        ptr::copy_nonoverlapping(name_w.as_ptr(), dst, name_w.len());
    }
    buf
}

fn run() {
    enable_privilege("SeSystemProfilePrivilege");
    enable_privilege("SeDebugPrivilege");
    let name_w = util::wide(SESSION_NAME);
    // 清理可能残留的同名实时会话
    unsafe {
        let mut props = make_props(&name_w);
        ControlTraceW(
            0,
            name_w.as_ptr(),
            props.as_mut_ptr() as *mut EventTraceProperties,
            EVENT_TRACE_CONTROL_STOP,
        );
    }
    let mut trace_handle: TraceHandle = 0;
    unsafe {
        let mut props = make_props(&name_w);
        let mut rc = StartTraceW(
            &mut trace_handle,
            name_w.as_ptr(),
            props.as_mut_ptr() as *mut EventTraceProperties,
        );
        if rc == ERROR_ALREADY_EXISTS {
            let mut stop_props = make_props(&name_w);
            ControlTraceW(
                0,
                name_w.as_ptr(),
                stop_props.as_mut_ptr() as *mut EventTraceProperties,
                EVENT_TRACE_CONTROL_STOP,
            );
            std::thread::sleep(std::time::Duration::from_millis(200));
            let mut props = make_props(&name_w);
            rc = StartTraceW(
                &mut trace_handle,
                name_w.as_ptr(),
                props.as_mut_ptr() as *mut EventTraceProperties,
            );
        }
        if rc != 0 {
            set_error(&format!("StartTrace failed winerr={}", rc));
            return;
        }
        // TCPv4/UDPv4(0x10) + TCPv6/UDPv6(0x20)，级别 Verbose 保证捕获 Informational 事件
        let rc = EnableTraceEx2(
            trace_handle,
            &KERNEL_NETWORK_GUID,
            EVENT_CONTROL_CODE_ENABLE_PROVIDER,
            5,
            0x30,
            0,
            0,
            ptr::null_mut(),
        );
        if rc != 0 {
            set_error(&format!("EnableTraceEx2 failed winerr={}", rc));
            let mut stop_props = make_props(&name_w);
            ControlTraceW(
                0,
                name_w.as_ptr(),
                stop_props.as_mut_ptr() as *mut EventTraceProperties,
                EVENT_TRACE_CONTROL_STOP,
            );
            return;
        }
        // 同时监听进程创建事件，用于给短命进程建立 PID → 程序名映射
        let rc_proc = EnableTraceEx2(
            trace_handle,
            &KERNEL_PROCESS_GUID,
            EVENT_CONTROL_CODE_ENABLE_PROVIDER,
            5,
            0x10, // WINEVENT_KEYWORD_PROCESS
            0,
            0,
            ptr::null_mut(),
        );
        if rc_proc != 0 {
            util::log(&format!("etw: EnableTraceEx2(Kernel-Process) failed winerr={}", rc_proc));
        }

        let mut logfile: EventTraceLogfile = std::mem::zeroed();
        logfile.logger_name = name_w.as_ptr();
        logfile.process_trace_mode = PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
        logfile.event_record_callback = Some(on_event);
        let consumer = OpenTraceW(&mut logfile);
        if consumer == u64::MAX {
            let err = win::GetLastError();
            set_error(&format!("OpenTrace failed winerr={}", err));
            let mut stop_props = make_props(&name_w);
            ControlTraceW(
                0,
                name_w.as_ptr(),
                stop_props.as_mut_ptr() as *mut EventTraceProperties,
                EVENT_TRACE_CONTROL_STOP,
            );
            return;
        }
        if let Ok(mut g) = state().lock() {
            g.ok = true;
            g.error.clear();
            g.boot_id = ((win::GetCurrentProcessId() as u64) << 32) | (util::now_ts() as u64);
            g.totals.clear();
            g.names.clear();
        }
        util::log("etw kernel-network session started");

        let mut process_handle = consumer;
        ProcessTrace(&mut process_handle, 1, ptr::null_mut(), ptr::null_mut());
        CloseTrace(consumer);
        if let Ok(mut g) = state().lock() {
            g.ok = false;
        }
        util::log("etw process trace ended");
    }
}

static ETW_THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

/// 管理员模式下启动 ETW 实时消费线程（会先停止已有会话/线程）
pub fn start() {
    stop();
    let mut slot = match ETW_THREAD.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    if slot.as_ref().map(|h| h.is_finished()).unwrap_or(true) {
        *slot = Some(std::thread::spawn(run));
    }
}

/// 停止 ETW 会话并等待消费线程退出
pub fn stop() {
    let name_w = util::wide(SESSION_NAME);
    unsafe {
        let mut props = make_props(&name_w);
        ControlTraceW(
            0,
            name_w.as_ptr(),
            props.as_mut_ptr() as *mut EventTraceProperties,
            EVENT_TRACE_CONTROL_STOP,
        );
    }
    let handle = ETW_THREAD.lock().ok().and_then(|mut g| g.take());
    if let Some(h) = handle {
        if !h.is_finished() {
            let _ = h.join();
        }
    }
    if let Ok(mut g) = state().lock() {
        g.ok = false;
        g.boot_id = 0;
        g.totals.clear();
        g.names.clear();
    }
}

/// 读取 ETW 状态：成功时返回 (PID 累计流量表, boot_id, PID 名称表)
pub fn snapshot() -> Option<(HashMap<u32, (u64, u64)>, u64, HashMap<u32, String>)> {
    let g = state().lock().ok()?;
    if !g.ok {
        return None;
    }
    Some((g.totals.clone(), g.boot_id, g.names.clone()))
}

pub fn status() -> (bool, String) {
    if let Ok(g) = state().lock() {
        (g.ok, g.error.clone())
    } else {
        (false, String::new())
    }
}