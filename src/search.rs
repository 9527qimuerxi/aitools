//! 全局文件搜索索引：优先用 NTFS USN 日志（类似 Everything 的全盘文件名索引），
//! 无权限或非 NTFS 分区时退回目录遍历扫描。
//!
//! 内存优化（mmap 磁盘索引）：
//! - 基础索引（全量文件名表）写入数据目录的二进制文件，运行时只做只读内存映射，
//!   常驻私有内存很小，文件页由系统页缓存管理、可按需回收
//! - 运行期间的增删改（来自 USN 日志增量）只记录在很小的内存 overlay 里
//! - overlay 过大或 USN 日志失效时后台重建该卷的索引文件
#![allow(non_snake_case, non_camel_case_types)]

use crate::util;
use crate::win::*;
use std::collections::HashMap;
use std::ffi::c_void;
use std::fs;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::Duration;

const FSCTL_QUERY_USN_JOURNAL: u32 = 0x0009_00F4;
const FSCTL_READ_USN_JOURNAL: u32 = 0x0009_00BB;
const FSCTL_ENUM_USN_DATA: u32 = 0x0009_00B3;
const FSCTL_CREATE_USN_JOURNAL: u32 = 0x0009_00E7;

const ERROR_HANDLE_EOF: u32 = 38;
const ERROR_JOURNAL_NOT_FOUND: u32 = 1179;

const USN_REASON_FILE_CREATE: u32 = 0x0000_0100;
const USN_REASON_FILE_DELETE: u32 = 0x0000_0200;
const USN_REASON_RENAME_NEW_NAME: u32 = 0x0000_2000;
const USN_REASON_INTEREST_MAIN: u32 =
    USN_REASON_FILE_CREATE | USN_REASON_FILE_DELETE | USN_REASON_RENAME_NEW_NAME;

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;

const NO_LOWER: u32 = u32::MAX;

const MAGIC: &[u8; 8] = b"TMSIX03\0";
const HEADER_SIZE: usize = 48;
const ENTRY_SIZE: usize = 24;

/// 索引文件条目（磁盘上紧凑编码为 24 字节，按 rec 升序排列）
/// 6 字节 rec + 6 字节 parent + 4 字节 name_off + 4 字节 lower_off + 2 字节 name_len/目录标记 + 2 字节 lower_len
#[derive(Clone, Copy)]
struct DiskEntry {
    rec: u64,
    parent: u64,
    name_off: u32,
    lower_off: u32,
    name_len: u16,
    lower_len: u16,
    flags: u8,
}

fn put_u48(buf: &mut [u8], off: usize, v: u64) {
    let b = v.to_le_bytes();
    buf[off..off + 6].copy_from_slice(&b[..6]);
}

fn get_u48(buf: &[u8], off: usize) -> u64 {
    let mut b = [0u8; 8];
    b[..6].copy_from_slice(&buf[off..off + 6]);
    u64::from_le_bytes(b)
}

impl DiskEntry {
    fn encode(&self, out: &mut [u8; ENTRY_SIZE]) {
        put_u48(out, 0, self.rec & 0x0000_FFFF_FFFF_FFFF);
        put_u48(out, 6, self.parent & 0x0000_FFFF_FFFF_FFFF);
        out[12..16].copy_from_slice(&self.name_off.to_le_bytes());
        out[16..20].copy_from_slice(&self.lower_off.to_le_bytes());
        let len_flags = (self.name_len & 0x7FFF) | if self.flags & 1 != 0 { 0x8000 } else { 0 };
        out[20..22].copy_from_slice(&len_flags.to_le_bytes());
        out[22..24].copy_from_slice(&self.lower_len.to_le_bytes());
    }

    fn decode(buf: &[u8]) -> Self {
        let rec = get_u48(buf, 0);
        let parent = get_u48(buf, 6);
        let name_off = read_u32(buf, 12);
        let lower_off = read_u32(buf, 16);
        let len_flags = read_u16(buf, 20);
        let lower_len = read_u16(buf, 22);
        DiskEntry {
            rec,
            parent,
            name_off,
            lower_off,
            name_len: len_flags & 0x7FFF,
            lower_len,
            flags: if len_flags & 0x8000 != 0 { 1 } else { 0 },
        }
    }
}

#[derive(Clone, Copy)]
struct DriveMeta {
    journal_id: u64,
    next_usn: i64,
    entries_count: usize,
    names_off: usize,
}

#[repr(C)]
#[derive(Default)]
struct UsnJournalData {
    journal_id: u64,
    first_usn: i64,
    next_usn: i64,
    lowest_valid_usn: i64,
    max_usn: i64,
    maximum_size: u64,
    allocation_delta: u64,
}

#[repr(C)]
struct MftEnumData {
    start_file_reference_number: u64,
    low_usn: i64,
    high_usn: i64,
}

#[repr(C)]
struct ReadUsnJournalData {
    start_usn: i64,
    reason_mask: u32,
    return_only_on_close: u32,
    timeout: u64,
    bytes_to_wait_for: u64,
    usn_journal_id: u64,
}

#[repr(C)]
struct CreateUsnJournalData {
    maximum_size: u64,
    allocation_delta: u64,
}

fn invalid_handle() -> HANDLE {
    (-1isize) as HANDLE
}

fn read_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}
fn read_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}
fn read_u64(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

/// 把简化通配符转换为正则：* 匹配任意多个字符，? 匹配任意一个字符，其余字符全部按字面匹配
fn wildcard_pattern(q: &str) -> String {
    let mut pat = String::from("^");
    let mut lit = String::new();
    for ch in q.chars() {
        match ch {
            '*' | '?' => {
                if !lit.is_empty() {
                    pat.push_str(&regex::escape(&lit));
                    lit.clear();
                }
                pat.push_str(if ch == '*' { ".*" } else { "." });
            }
            _ => lit.push(ch),
        }
    }
    if !lit.is_empty() {
        pat.push_str(&regex::escape(&lit));
    }
    pat.push('$');
    pat
}

/// 查询匹配器：普通关键词走忽略大小写的子串匹配；简化通配符默认生效；完整正则仅通过 re: 或 /.../ 显式启用
pub enum NameMatcher {
    Literal { q: String, q_bytes: Vec<u8> },
    Regex(regex::Regex),
}

impl NameMatcher {
    fn new(raw: &str) -> Result<Self, String> {
        let q = raw.trim();
        // 完整正则只作为显式高级语法保留
        let explicit_pat = if let Some(rest) = q.strip_prefix("re:") {
            Some(rest)
        } else if q.len() >= 2 && q.starts_with('/') && q.ends_with('/') {
            Some(&q[1..q.len() - 1])
        } else {
            None
        };
        if let Some(pat) = explicit_pat {
            return match regex::RegexBuilder::new(pat)
                .case_insensitive(true)
                .size_limit(8 * 1024 * 1024)
                .build()
            {
                Ok(re) => Ok(NameMatcher::Regex(re)),
                Err(e) => Err(format!("正则表达式错误：{}", e)),
            };
        }
        // 默认简化写法：* 任意多个字符，? 任意一个字符（匹配完整文件名）
        if q.contains('*') || q.contains('?') {
            let pat = wildcard_pattern(q);
            if let Ok(re) = regex::RegexBuilder::new(&pat)
                .case_insensitive(true)
                .size_limit(8 * 1024 * 1024)
                .build()
            {
                return Ok(NameMatcher::Regex(re));
            }
        }
        let lower = q.to_lowercase();
        let bytes = lower.as_bytes().to_vec();
        Ok(NameMatcher::Literal {
            q: lower,
            q_bytes: bytes,
        })
    }
}

/// ASCII 忽略大小写子串匹配（needle 必须已是小写）
fn ascii_contains(hay: &[u8], needle: &[u8]) -> bool {
    let nl = needle.len();
    if nl == 0 {
        return true;
    }
    if nl > hay.len() {
        return false;
    }
    let first = needle[0];
    let max = hay.len() - nl;
    let mut i = 0;
    while i <= max {
        if hay[i].to_ascii_lowercase() == first {
            let mut j = 1;
            while j < nl && hay[i + j].to_ascii_lowercase() == needle[j] {
                j += 1;
            }
            if j == nl {
                return true;
            }
        }
        i += 1;
    }
    false
}

// ===== mmap 文件 =====

struct MmapFile {
    ptr: *const u8,
    len: usize,
    file: HANDLE,
    mapping: HANDLE,
}

unsafe impl Send for MmapFile {}
unsafe impl Sync for MmapFile {}

impl MmapFile {
    fn open(path: &Path) -> Option<Self> {
        let w = util::wide(&path.to_string_lossy());
        unsafe {
            let hf = CreateFileW(
                w.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                ptr::null_mut(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            );
            if hf == invalid_handle() || hf.is_null() {
                return None;
            }
            let mut size: i64 = 0;
            if GetFileSizeEx(hf, &mut size) == 0 || size <= 0 {
                CloseHandle(hf);
                return None;
            }
            let hm = CreateFileMappingW(hf, ptr::null_mut(), PAGE_READONLY, 0, 0, ptr::null());
            if hm.is_null() {
                CloseHandle(hf);
                return None;
            }
            let p = MapViewOfFile(hm, FILE_MAP_READ, 0, 0, 0);
            if p.is_null() {
                CloseHandle(hm);
                CloseHandle(hf);
                return None;
            }
            Some(MmapFile {
                ptr: p as *const u8,
                len: size as usize,
                file: hf,
                mapping: hm,
            })
        }
    }
}

impl Drop for MmapFile {
    fn drop(&mut self) {
        unsafe {
            if !self.ptr.is_null() {
                UnmapViewOfFile(self.ptr as *const c_void);
            }
            if !self.mapping.is_null() {
                CloseHandle(self.mapping);
            }
            if !self.file.is_null() && self.file != invalid_handle() {
                CloseHandle(self.file);
            }
        }
    }
}

/// 单个卷的只读磁盘索引
struct BaseIndex {
    _file: MmapFile,
    ptr: *const u8,
    meta: DriveMeta,
}

unsafe impl Send for BaseIndex {}
unsafe impl Sync for BaseIndex {}

impl BaseIndex {
    fn open(path: &Path, letter: char) -> Option<Arc<BaseIndex>> {
        let file = MmapFile::open(path)?;
        let ptr = file.ptr;
        let len = file.len;
        if len < HEADER_SIZE {
            return None;
        }
        let hdr = unsafe { std::slice::from_raw_parts(ptr, HEADER_SIZE) };
        if &hdr[0..8] != MAGIC {
            return None;
        }
        if hdr[8] != letter as u8 {
            return None;
        }
        let journal_id = read_u64(hdr, 16);
        let next_usn = read_u64(hdr, 24) as i64;
        let entries_count = read_u64(hdr, 32) as usize;
        let names_len = read_u64(hdr, 40) as usize;
        let names_off = HEADER_SIZE.checked_add(entries_count.checked_mul(ENTRY_SIZE)?)?;
        let total = names_off.checked_add(names_len)?;
        if total > len {
            return None;
        }
        // 索引文件位于用户可写目录，加载时必须校验全部偏移/长度与 UTF-8，
        // 否则被篡改的文件会让下面的 name_str 越界读取或触发 from_utf8_unchecked 未定义行为。
        let raw = unsafe { std::slice::from_raw_parts(ptr, len) };
        if std::str::from_utf8(&raw[names_off..total]).is_err() {
            return None;
        }
        for i in 0..entries_count {
            let start = HEADER_SIZE + i * ENTRY_SIZE;
            let e = DiskEntry::decode(&raw[start..start + ENTRY_SIZE]);
            if e.name_len == 0
                || (e.name_off as usize).checked_add(e.name_len as usize)? > names_len
            {
                return None;
            }
            if e.lower_off != NO_LOWER {
                if e.lower_len == 0
                    || (e.lower_off as usize).checked_add(e.lower_len as usize)? > names_len
                {
                    return None;
                }
            } else if e.lower_len != 0 {
                return None;
            }
        }
        Some(Arc::new(BaseIndex {
            _file: file,
            ptr,
            meta: DriveMeta {
                journal_id,
                next_usn,
                entries_count,
                names_off,
            },
        }))
    }

    fn entry(&self, i: usize) -> DiskEntry {
        unsafe {
            let bytes = std::slice::from_raw_parts(
                self.ptr.add(HEADER_SIZE + i * ENTRY_SIZE),
                ENTRY_SIZE,
            );
            DiskEntry::decode(bytes)
        }
    }

    fn lookup(&self, rec: u64) -> Option<DiskEntry> {
        let mut lo = 0usize;
        let mut hi = self.meta.entries_count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let e = self.entry(mid);
            if e.rec < rec {
                lo = mid + 1;
            } else if e.rec > rec {
                hi = mid;
            } else {
                return Some(e);
            }
        }
        None
    }

    fn name_str(&self, off: u32, len: u16) -> &str {
        let start = self.meta.names_off + off as usize;
        let bytes = unsafe { std::slice::from_raw_parts(self.ptr.add(start), len as usize) };
        unsafe { std::str::from_utf8_unchecked(bytes) }
    }

    fn display_name(&self, e: &DiskEntry) -> &str {
        self.name_str(e.name_off, e.name_len)
    }

    fn lower_str(&self, e: &DiskEntry) -> &str {
        self.name_str(e.lower_off, e.lower_len)
    }

    fn matches(&self, e: &DiskEntry, m: &NameMatcher) -> bool {
        match m {
            NameMatcher::Regex(re) => re.is_match(self.display_name(e)),
            NameMatcher::Literal { q, q_bytes } => {
                if e.lower_off != NO_LOWER {
                    self.lower_str(e).contains(q.as_str())
                } else {
                    if !q.is_ascii() {
                        return false;
                    }
                    ascii_contains(self.display_name(e).as_bytes(), q_bytes)
                }
            }
        }
    }
}

impl DiskEntry {
    fn is_dir(&self) -> bool {
        self.flags & 1 != 0
    }
}

// ===== 内存 overlay（运行期增量）=====

#[derive(Clone, Copy)]
struct Entry {
    rec: u64,
    parent: u64,
    name_off: u32,
    name_len: u16,
    lower_off: u32,
    lower_len: u16,
    is_dir: bool,
}

pub struct DriveMap {
    slots: HashMap<u64, u32>,
    entries: Vec<Entry>,
    arena: String,
}

impl DriveMap {
    fn new() -> Self {
        DriveMap {
            slots: HashMap::new(),
            entries: Vec::new(),
            arena: String::new(),
        }
    }

    fn insert(&mut self, rec: u64, parent: u64, name: &str, is_dir: bool) {
        let name_off = self.arena.len() as u32;
        self.arena.push_str(name);
        let name_len = name.len() as u16;
        let (lower_off, lower_len) = if name.is_ascii() {
            (NO_LOWER, 0)
        } else {
            let l = name.to_lowercase();
            let off = self.arena.len() as u32;
            self.arena.push_str(&l);
            (off, l.len() as u16)
        };
        let e = Entry {
            rec,
            parent,
            name_off,
            name_len,
            lower_off,
            lower_len,
            is_dir,
        };
        if let Some(&idx) = self.slots.get(&rec) {
            self.entries[idx as usize] = e;
        } else {
            let idx = self.entries.len() as u32;
            self.entries.push(e);
            self.slots.insert(rec, idx);
        }
    }

    /// 删除记录：即使基础索引里有此记录，也要在 overlay 里放墓碑遮蔽
    fn remove_shadow(&mut self, rec: u64) -> bool {
        if let Some(&idx) = self.slots.get(&rec) {
            let e = &mut self.entries[idx as usize];
            if e.name_len == 0 {
                return false;
            }
            e.name_len = 0;
            e.lower_len = 0;
            return true;
        }
        let idx = self.entries.len() as u32;
        self.entries.push(Entry {
            rec,
            parent: 0,
            name_off: 0,
            name_len: 0,
            lower_off: NO_LOWER,
            lower_len: 0,
            is_dir: false,
        });
        self.slots.insert(rec, idx);
        true
    }

    fn name(&self, e: &Entry) -> &str {
        let s = e.name_off as usize;
        &self.arena[s..s + e.name_len as usize]
    }

    fn matches(&self, e: &Entry, m: &NameMatcher) -> bool {
        match m {
            NameMatcher::Regex(re) => re.is_match(self.name(e)),
            NameMatcher::Literal { q, q_bytes } => {
                if e.lower_off != NO_LOWER {
                    let s = e.lower_off as usize;
                    let hay = &self.arena[s..s + e.lower_len as usize];
                    hay.contains(q.as_str())
                } else {
                    if !q.is_ascii() {
                        return false;
                    }
                    ascii_contains(self.name(e).as_bytes(), q_bytes)
                }
            }
        }
    }
}

// ===== 运行期结构 =====

pub struct RuntimeDrive {
    pub letter: char,
    base: Arc<BaseIndex>,
    overlay: RwLock<DriveMap>,
}

#[derive(Clone)]
pub struct SearchResult {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
}

pub struct IndexStatus {
    pub building: bool,
    pub total: usize,
    pub note: String,
}

pub struct SearchIndex {
    drives: RwLock<Vec<Arc<RuntimeDrive>>>,
    pub status: Mutex<IndexStatus>,
    pub version: AtomicU64,
    query_gen: AtomicU64,
    enabled: AtomicBool,
    epoch: AtomicU64,
}

struct Volume {
    letter: char,
    handle: HANDLE,
    journal_id: u64,
    next_usn: i64,
    drive: Arc<RuntimeDrive>,
}

pub struct SearchOutcome {
    pub results: Vec<SearchResult>,
    pub truncated: bool,
    pub cancelled: bool,
    pub error: Option<String>,
}

enum Lookup<'a> {
    Overlay(&'a Entry),
    Base(DiskEntry),
}

impl<'a> Lookup<'a> {
    fn parent(&self) -> u64 {
        match self {
            Lookup::Overlay(e) => e.parent,
            Lookup::Base(e) => e.parent,
        }
    }
}

fn lookup_hybrid<'a>(base: &'a BaseIndex, ov: &'a DriveMap, rec: u64) -> Option<Lookup<'a>> {
    if let Some(&idx) = ov.slots.get(&rec) {
        let e = &ov.entries[idx as usize];
        if e.name_len == 0 {
            return None;
        }
        return Some(Lookup::Overlay(e));
    }
    base.lookup(rec).map(Lookup::Base)
}

fn lookup_name<'a>(
    base: &'a BaseIndex,
    ov: &'a DriveMap,
    l: &Lookup<'a>,
) -> &'a str {
    match l {
        Lookup::Overlay(e) => ov.name(e),
        Lookup::Base(e) => base.display_name(e),
    }
}

fn resolve_path(
    base: &BaseIndex,
    ov: &DriveMap,
    letter: char,
    first_rec: u64,
    first: Lookup,
) -> String {
    let mut parts: Vec<&str> = Vec::with_capacity(8);
    parts.push(lookup_name(base, ov, &first));
    let mut cur_rec = first_rec;
    let mut parent = first.parent();
    let mut guard = 0;
    while parent != 5 && parent != 0 && guard < 64 {
        guard += 1;
        if parent == cur_rec {
            break;
        }
        match lookup_hybrid(base, ov, parent) {
            Some(p) => {
                parts.push(lookup_name(base, ov, &p));
                let next = p.parent();
                cur_rec = parent;
                if next == cur_rec {
                    break;
                }
                parent = next;
            }
            None => break,
        }
    }
    let mut s = String::new();
    s.push(letter);
    s.push_str(":\\");
    for (i, part) in parts.iter().rev().enumerate() {
        if i > 0 {
            s.push('\\');
        }
        s.push_str(part);
    }
    s
}

impl SearchIndex {
    pub fn start(enabled: bool) -> Arc<Self> {
        let idx = Arc::new(SearchIndex {
            drives: RwLock::new(Vec::new()),
            status: Mutex::new(IndexStatus {
                building: enabled,
                total: 0,
                note: String::new(),
            }),
            version: AtomicU64::new(0),
            query_gen: AtomicU64::new(0),
            enabled: AtomicBool::new(enabled),
            epoch: AtomicU64::new(1),
        });
        let bg = idx.clone();
        thread::spawn(move || indexer_main(bg));
        idx
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    /// 关闭/开启文件搜索：关闭时停止索引线程并释放已加载的索引内存
    pub fn set_enabled(&self, on: bool) {
        if on {
            if self.enabled.swap(true, Ordering::AcqRel) {
                return;
            }
            self.epoch.fetch_add(1, Ordering::SeqCst);
            {
                let mut s = self.status.lock().unwrap();
                s.building = true;
                s.total = 0;
                s.note.clear();
            }
            self.version.fetch_add(1, Ordering::Relaxed);
        } else {
            if !self.enabled.swap(false, Ordering::AcqRel) {
                return;
            }
            self.epoch.fetch_add(1, Ordering::SeqCst);
            self.query_gen.fetch_add(1, Ordering::SeqCst);
            self.drives.write().unwrap().clear();
            {
                let mut s = self.status.lock().unwrap();
                s.building = false;
                s.total = 0;
                s.note.clear();
            }
            self.version.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// 开启一轮新查询，返回代次号（旧查询会被取消）
    pub fn next_query(&self) -> u64 {
        self.query_gen.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn search(&self, query: &str, limit: usize, gen: u64) -> SearchOutcome {
        let raw = query.trim();
        if raw.is_empty() {
            return SearchOutcome {
                results: Vec::new(),
                truncated: false,
                cancelled: false,
                error: None,
            };
        }
        let matcher = match NameMatcher::new(raw) {
            Ok(m) => m,
            Err(e) => {
                return SearchOutcome {
                    results: Vec::new(),
                    truncated: false,
                    cancelled: false,
                    error: Some(e),
                };
            }
        };
        let drives = self.drives.read().unwrap();
        let mut out: Vec<(String, SearchResult)> = Vec::new();
        let mut truncated = false;
        let mut checked = 0u32;
        'outer: for rd in drives.iter() {
            let ov = rd.overlay.read().unwrap();
            let base: &BaseIndex = &rd.base;
            let has_ov = !ov.slots.is_empty();
            for i in 0..base.meta.entries_count {
                let e = base.entry(i);
                if has_ov && ov.slots.contains_key(&e.rec) {
                    continue;
                }
                checked = checked.wrapping_add(1);
                if checked & 0xFFF == 0 && self.query_gen.load(Ordering::Relaxed) != gen {
                    return SearchOutcome {
                        results: Vec::new(),
                        truncated: false,
                        cancelled: true,
                        error: None,
                    };
                }
                if !base.matches(&e, &matcher) {
                    continue;
                }
                let name = base.display_name(&e).to_string();
                let path = resolve_path(base, &ov, rd.letter, e.rec, Lookup::Base(e));
                let lower = name.to_lowercase();
                out.push((
                    lower,
                    SearchResult {
                        name,
                        path,
                        is_dir: e.is_dir(),
                    },
                ));
                if out.len() >= limit {
                    truncated = true;
                    break 'outer;
                }
            }
            for oe in ov.entries.iter() {
                if oe.name_len == 0 {
                    continue;
                }
                checked = checked.wrapping_add(1);
                if checked & 0xFFF == 0 && self.query_gen.load(Ordering::Relaxed) != gen {
                    return SearchOutcome {
                        results: Vec::new(),
                        truncated: false,
                        cancelled: true,
                        error: None,
                    };
                }
                if !ov.matches(oe, &matcher) {
                    continue;
                }
                let name = ov.name(oe).to_string();
                let path = resolve_path(base, &ov, rd.letter, oe.rec, Lookup::Overlay(oe));
                let lower = name.to_lowercase();
                out.push((
                    lower,
                    SearchResult {
                        name,
                        path,
                        is_dir: oe.is_dir,
                    },
                ));
                if out.len() >= limit {
                    truncated = true;
                    break 'outer;
                }
            }
        }
        if self.query_gen.load(Ordering::Relaxed) != gen {
            return SearchOutcome {
                results: Vec::new(),
                truncated: false,
                cancelled: true,
                error: None,
            };
        }
        out.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.path.cmp(&b.1.path)));
        let results: Vec<SearchResult> = out.into_iter().map(|(_, r)| r).collect();
        drop(drives);
        // 搜索会触碰整个 mmap 索引；完成后裁剪工作集，把映射页还给系统页缓存管理，
        // 常驻内存立刻回落（下次查询时按需重新缺页读入）
        unsafe {
            SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
        }
        SearchOutcome {
            results,
            truncated,
            cancelled: false,
            error: None,
        }
    }
}

// ===== 索引文件写入 =====

struct DriveBuilder {
    entries: Vec<DiskEntry>,
    names: String,
}

impl DriveBuilder {
    fn new(cap: usize) -> Self {
        DriveBuilder {
            entries: Vec::with_capacity(cap),
            names: String::with_capacity(cap * 16),
        }
    }
    fn add(&mut self, rec: u64, parent: u64, name: &str, is_dir: bool) {
        let name_off = self.names.len() as u32;
        self.names.push_str(name);
        let name_len = name.len() as u16;
        let (lower_off, lower_len) = if name.is_ascii() {
            (NO_LOWER, 0)
        } else {
            let l = name.to_lowercase();
            let off = self.names.len() as u32;
            self.names.push_str(&l);
            (off, l.len() as u16)
        };
        self.entries.push(DiskEntry {
            rec,
            parent,
            name_off,
            lower_off,
            name_len,
            lower_len,
            flags: if is_dir { 1 } else { 0 },
        });
    }
    fn finish(mut self, letter: char, journal_id: u64, next_usn: i64) -> Vec<u8> {
        self.entries.sort_unstable_by_key(|e| e.rec);
        let list_bytes = self.entries.len() * ENTRY_SIZE;
        let mut out =
            Vec::with_capacity(HEADER_SIZE + list_bytes + self.names.len());
        out.extend_from_slice(MAGIC);
        out.push(letter as u8);
        out.extend_from_slice(&[0u8; 7]);
        out.extend_from_slice(&journal_id.to_le_bytes());
        out.extend_from_slice(&next_usn.to_le_bytes());
        out.extend_from_slice(&(self.entries.len() as u64).to_le_bytes());
        out.extend_from_slice(&(self.names.len() as u64).to_le_bytes());
        debug_assert_eq!(ENTRY_SIZE, 24);
        let mut enc = [0u8; ENTRY_SIZE];
        for e in self.entries.iter() {
            e.encode(&mut enc);
            out.extend_from_slice(&enc);
        }
        out.extend_from_slice(self.names.as_bytes());
        out
    }
}

fn index_path(letter: char) -> PathBuf {
    util::data_dir().join(format!("search-{}.bin", letter))
}

fn save_index_file(letter: char, bytes: &[u8]) -> bool {
    let dir = util::data_dir();
    let _ = fs::create_dir_all(&dir);
    let path = index_path(letter);
    let tmp = dir.join(format!("search-{}.bin.tmp", letter));
    if fs::write(&tmp, bytes).is_err() {
        return false;
    }
    fs::rename(&tmp, &path).is_ok()
}

// ===== USN / 解析 =====

/// 解析 USN_RECORD_V2 缓冲区，回调 (frn, parent_frn, 文件名, 是否目录, reason)
/// 内部复用同一个字符串缓冲，避免每条记录一次堆分配
fn parse_records(buf: &[u8], mut f: impl FnMut(u64, u64, &str, bool, u32)) {
    let mut name_buf = String::new();
    let mut off = 0usize;
    while off + 60 <= buf.len() {
        let rec_len = read_u32(buf, off) as usize;
        if rec_len < 60 || off + rec_len > buf.len() {
            break;
        }
        let major = read_u16(buf, off + 4);
        if major == 2 {
            let frn = read_u64(buf, off + 8);
            let parent = read_u64(buf, off + 16);
            let reason = read_u32(buf, off + 40);
            let attrs = read_u32(buf, off + 52);
            let name_len = read_u16(buf, off + 56) as usize;
            let name_off = read_u16(buf, off + 58) as usize;
            if name_len >= 2 && name_off + name_len <= rec_len {
                let units = name_len / 2;
                name_buf.clear();
                for r in
                    char::decode_utf16((0..units).map(|i| read_u16(buf, off + name_off + i * 2)))
                {
                    match r {
                        Ok(c) => name_buf.push(c),
                        Err(_) => name_buf.push('\u{FFFD}'),
                    }
                }
                f(
                    frn,
                    parent,
                    &name_buf,
                    attrs & FILE_ATTRIBUTE_DIRECTORY != 0,
                    reason,
                );
            }
        }
        off += rec_len;
    }
}

fn rec_of(frn: u64) -> u64 {
    frn & 0x0000_FFFF_FFFF_FFFF
}

fn total_entries(idx: &SearchIndex) -> usize {
    let drives = idx.drives.read().unwrap();
    drives
        .iter()
        .map(|rd| {
            let ov = rd.overlay.read().unwrap();
            let mut n = rd.base.meta.entries_count;
            for e in ov.entries.iter() {
                if e.name_len > 0 && rd.base.lookup(e.rec).is_none() {
                    n += 1;
                }
            }
            n
        })
        .sum::<usize>()
}

fn fixed_drives() -> Vec<(char, bool)> {
    let mut out = Vec::new();
    let mask = unsafe { GetLogicalDrives() };
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        let root = util::wide(&format!("{}:\\", letter));
        let dt = unsafe { GetDriveTypeW(root.as_ptr()) };
        if dt != DRIVE_FIXED {
            continue;
        }
        let mut fsbuf = [0u16; 32];
        let ok = unsafe {
            GetVolumeInformationW(
                root.as_ptr(),
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                fsbuf.as_mut_ptr(),
                fsbuf.len() as u32,
            )
        };
        let fsname = if ok != 0 {
            let n = fsbuf.iter().position(|&c| c == 0).unwrap_or(0);
            String::from_utf16_lossy(&fsbuf[..n])
        } else {
            String::new()
        };
        out.push((letter, fsname.eq_ignore_ascii_case("ntfs")));
    }
    out
}

unsafe fn open_volume(letter: char) -> Result<HANDLE, String> {
    let name = util::wide(&format!("\\\\.\\{}:", letter));
    let h = CreateFileW(
        name.as_ptr(),
        GENERIC_READ | GENERIC_WRITE,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        ptr::null_mut(),
        OPEN_EXISTING,
        0,
        ptr::null_mut(),
    );
    if h != invalid_handle() && !h.is_null() {
        return Ok(h);
    }
    let h = CreateFileW(
        name.as_ptr(),
        GENERIC_READ,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        ptr::null_mut(),
        OPEN_EXISTING,
        0,
        ptr::null_mut(),
    );
    if h != invalid_handle() && !h.is_null() {
        return Ok(h);
    }
    Err(format!("{}: 无法打开卷（需管理员权限），使用目录扫描", letter))
}

unsafe fn query_journal(h: HANDLE) -> Result<UsnJournalData, u32> {
    let mut data = UsnJournalData::default();
    let mut ret = 0u32;
    let ok = DeviceIoControl(
        h,
        FSCTL_QUERY_USN_JOURNAL,
        ptr::null_mut(),
        0,
        &mut data as *mut _ as *mut c_void,
        size_of::<UsnJournalData>() as u32,
        &mut ret,
        ptr::null_mut(),
    );
    if ok != 0 {
        Ok(data)
    } else {
        Err(GetLastError())
    }
}

unsafe fn open_journal(h: HANDLE) -> Result<UsnJournalData, u32> {
    match query_journal(h) {
        Ok(j) => Ok(j),
        Err(e) if e == ERROR_JOURNAL_NOT_FOUND => {
            let cj = CreateUsnJournalData {
                maximum_size: 0,
                allocation_delta: 0,
            };
            let mut ret = 0u32;
            let ok = DeviceIoControl(
                h,
                FSCTL_CREATE_USN_JOURNAL,
                &cj as *const _ as *mut c_void,
                size_of::<CreateUsnJournalData>() as u32,
                ptr::null_mut(),
                0,
                &mut ret,
                ptr::null_mut(),
            );
            if ok == 0 {
                return Err(GetLastError());
            }
            query_journal(h)
        }
        Err(e) => Err(e),
    }
}

fn push_or_replace_drive(idx: &SearchIndex, rd: Arc<RuntimeDrive>) {
    let mut drives = idx.drives.write().unwrap();
    if let Some(pos) = drives.iter().position(|d| d.letter == rd.letter) {
        drives[pos] = rd;
    } else {
        drives.push(rd);
    }
}

/// 枚举 MFT + 写索引文件 + 映射，返回可实时更新的卷
fn build_usn_volume(idx: &Arc<SearchIndex>, letter: char) -> Result<Volume, String> {
    let h = unsafe { open_volume(letter) }?;
    let jd = match unsafe { open_journal(h) } {
        Ok(j) => j,
        Err(e) => {
            unsafe {
                CloseHandle(h);
            }
            return Err(format!(
                "{}: 打开 USN 日志失败（err={}），使用目录扫描",
                letter, e
            ));
        }
    };
    let next_usn = jd.next_usn;
    let mut b = DriveBuilder::new(1 << 18);
    let mut med = MftEnumData {
        start_file_reference_number: 0,
        low_usn: 0,
        high_usn: i64::MAX,
    };
    let mut buf = vec![0u8; 1 << 20];
    let mut err_note = None;
    loop {
        if !idx.enabled.load(Ordering::Acquire) {
            unsafe {
                CloseHandle(h);
            }
            return Err("搜索已关闭".into());
        }
        let mut ret = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                h,
                FSCTL_ENUM_USN_DATA,
                &mut med as *mut _ as *mut c_void,
                size_of::<MftEnumData>() as u32,
                buf.as_mut_ptr() as *mut c_void,
                buf.len() as u32,
                &mut ret,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            let e = unsafe { GetLastError() };
            if e == ERROR_HANDLE_EOF {
                break;
            }
            err_note = Some(e);
            break;
        }
        if ret < 8 || ret as usize > buf.len() {
            break;
        }
        let next = read_u64(&buf, 0);
        parse_records(&buf[8..ret as usize], |frn, parent, name, is_dir, _reason| {
            let rec = rec_of(frn);
            let prec = rec_of(parent);
            if rec == 5 || name.is_empty() {
                return;
            }
            if prec == 5 && name.starts_with('$') {
                return;
            }
            b.add(rec, prec, name, is_dir);
        });
        if next == 0 || next == med.start_file_reference_number {
            break;
        }
        med.start_file_reference_number = next;
    }
    if let Some(e) = err_note {
        unsafe {
            CloseHandle(h);
        }
        return Err(format!(
            "{}: 枚举 MFT 失败（err={}），使用目录扫描",
            letter, e
        ));
    }
    if !idx.enabled.load(Ordering::Acquire) {
        unsafe {
            CloseHandle(h);
        }
        return Err("搜索已关闭".into());
    }
    let bytes = b.finish(letter, jd.journal_id, next_usn);
    if !save_index_file(letter, &bytes) {
        unsafe {
            CloseHandle(h);
        }
        return Err(format!("{}: 写入索引文件失败", letter));
    }
    drop(bytes);
    let base = match BaseIndex::open(&index_path(letter), letter) {
        Some(b) => b,
        None => {
            unsafe {
                CloseHandle(h);
            }
            return Err(format!("{}: 打开索引文件失败", letter));
        }
    };
    let rd = Arc::new(RuntimeDrive {
        letter,
        base,
        overlay: RwLock::new(DriveMap::new()),
    });
    push_or_replace_drive(idx, rd.clone());
    idx.version.fetch_add(1, Ordering::Relaxed);
    Ok(Volume {
        letter,
        handle: h,
        journal_id: jd.journal_id,
        next_usn,
        drive: rd,
    })
}

fn read_usn(v: &mut Volume) -> Result<bool, u32> {
    let mut data = ReadUsnJournalData {
        start_usn: v.next_usn,
        reason_mask: USN_REASON_INTEREST_MAIN,
        return_only_on_close: 0,
        timeout: 0,
        bytes_to_wait_for: 0,
        usn_journal_id: v.journal_id,
    };
    let mut buf = vec![0u8; 1 << 20];
    let mut ret = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            v.handle,
            FSCTL_READ_USN_JOURNAL,
            &mut data as *mut _ as *mut c_void,
            size_of::<ReadUsnJournalData>() as u32,
            buf.as_mut_ptr() as *mut c_void,
            buf.len() as u32,
            &mut ret,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(unsafe { GetLastError() });
    }
    if ret < 8 || ret as usize > buf.len() {
        return Ok(false);
    }
    let start = read_u64(&buf, 0) as i64;
    v.next_usn = start;
    if ret <= 8 {
        return Ok(false);
    }
    let mut changed = false;
    {
        let mut ov = v.drive.overlay.write().unwrap();
        parse_records(
            &buf[8..ret as usize],
            |frn, parent, name, is_dir, reason| {
                let rec = rec_of(frn);
                let prec = rec_of(parent);
                if rec == 5 || name.is_empty() {
                    return;
                }
                if reason & USN_REASON_FILE_DELETE != 0
                    && reason & (USN_REASON_FILE_CREATE | USN_REASON_RENAME_NEW_NAME) == 0
                {
                    if ov.remove_shadow(rec) {
                        changed = true;
                    }
                    return;
                }
                if prec == 5 && name.starts_with('$') {
                    return;
                }
                ov.insert(rec, prec, name, is_dir);
                changed = true;
            },
        );
    }
    Ok(changed)
}

/// 无 USN 权限/非 NTFS 时的回退：目录遍历生成索引文件并映射
fn walk_build(idx: &Arc<SearchIndex>, letter: char) {
    let root = format!("{}:\\", letter);
    let mut b = DriveBuilder::new(1 << 16);
    let mut next_id: u64 = 1u64 << 44;
    let mut stack: Vec<(PathBuf, u64)> = vec![(PathBuf::from(root), 5)];
    let mut checked: u32 = 0;
    while let Some((dir, parent_rec)) = stack.pop() {
        if !idx.enabled.load(Ordering::Acquire) {
            return;
        }
        let rd = match fs::read_dir(&dir) {
            Ok(r) => r,
            Err(_) => continue,
        };
        for ent in rd.flatten() {
            checked = checked.wrapping_add(1);
            if checked & 0x3FF == 0 && !idx.enabled.load(Ordering::Acquire) {
                return;
            }
            let name = match ent.file_name().into_string() {
                Ok(s) => s,
                Err(_) => continue,
            };
            let ft = match ent.file_type() {
                Ok(t) => t,
                Err(_) => continue,
            };
            if ft.is_symlink() {
                continue;
            }
            if parent_rec == 5 && name.starts_with('$') {
                continue;
            }
            let is_dir = ft.is_dir();
            let rec = next_id;
            next_id += 1;
            b.add(rec, parent_rec, &name, is_dir);
            if is_dir {
                stack.push((ent.path(), rec));
            }
        }
    }
    if !idx.enabled.load(Ordering::Acquire) {
        return;
    }
    let bytes = b.finish(letter, 0, 0);
    if !save_index_file(letter, &bytes) {
        return;
    }
    drop(bytes);
    if let Some(base) = BaseIndex::open(&index_path(letter), letter) {
        let rd = Arc::new(RuntimeDrive {
            letter,
            base,
            overlay: RwLock::new(DriveMap::new()),
        });
        push_or_replace_drive(idx, rd);
        idx.version.fetch_add(1, Ordering::Relaxed);
    }
}

fn close_volumes(volumes: &mut Vec<Volume>) {
    for v in volumes.drain(..) {
        unsafe {
            if !v.handle.is_null() {
                CloseHandle(v.handle);
            }
        }
    }
}

fn indexer_main(idx: Arc<SearchIndex>) {
    let drives = fixed_drives();
    loop {
        while !idx.enabled.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(100));
        }
        let epoch = idx.epoch.load(Ordering::Acquire);
        let stale = || idx.epoch.load(Ordering::Acquire) != epoch || !idx.enabled.load(Ordering::Acquire);
        if drives.is_empty() {
            let mut s = idx.status.lock().unwrap();
            s.building = false;
            s.total = 0;
            s.note = "未找到可索引的固定磁盘".into();
            return;
        }
        {
            let mut s = idx.status.lock().unwrap();
            s.building = true;
            s.total = 0;
            s.note.clear();
        }
        idx.version.fetch_add(1, Ordering::Relaxed);

        let mut volumes: Vec<Volume> = Vec::new();
        let mut notes: Vec<String> = Vec::new();
        let mut aborted = false;
        for &(letter, ntfs) in &drives {
            if stale() {
                aborted = true;
                break;
            }
            let cached: Option<Arc<BaseIndex>> = BaseIndex::open(&index_path(letter), letter);
            let mut done = false;
            if ntfs {
                if let Ok(h) = unsafe { open_volume(letter) } {
                    if !idx.enabled.load(Ordering::Acquire) {
                        unsafe {
                            CloseHandle(h);
                        }
                        aborted = true;
                        break;
                    }
                    let qj = unsafe { query_journal(h) };
                    let mut reuse = false;
                    if let (Some(base), Ok(j)) = (cached.as_ref(), qj.as_ref()) {
                        if base.meta.journal_id == j.journal_id && base.meta.next_usn >= j.first_usn {
                            reuse = true;
                        }
                    }
                    if reuse {
                        let base = cached.clone().unwrap();
                        let j = qj.unwrap();
                        let rd = Arc::new(RuntimeDrive {
                            letter,
                            base: base.clone(),
                            overlay: RwLock::new(DriveMap::new()),
                        });
                        let mut vol = Volume {
                            letter,
                            handle: h,
                            journal_id: j.journal_id,
                            next_usn: base.meta.next_usn,
                            drive: rd.clone(),
                        };
                        // 追平离线期间的变更
                        for _ in 0..128 {
                            if !idx.enabled.load(Ordering::Acquire) {
                                break;
                            }
                            match read_usn(&mut vol) {
                                Ok(true) => continue,
                                _ => break,
                            }
                        }
                        if !idx.enabled.load(Ordering::Acquire) {
                            unsafe {
                                CloseHandle(h);
                            }
                            aborted = true;
                            break;
                        }
                        push_or_replace_drive(&idx, rd);
                        volumes.push(vol);
                        done = true;
                    } else {
                        unsafe {
                            CloseHandle(h);
                        }
                    }
                } else {
                    notes.push(format!("{}: 无管理员权限，使用缓存/目录扫描", letter));
                }
            } else {
                notes.push(format!("{}: 非 NTFS 分区，使用目录扫描", letter));
            }
            if done {
                continue;
            }
            if ntfs {
                match build_usn_volume(&idx, letter) {
                    Ok(v) => {
                        volumes.push(v);
                        continue;
                    }
                    Err(note) => {
                        if !idx.enabled.load(Ordering::Acquire) {
                            aborted = true;
                            break;
                        }
                        notes.push(note);
                    }
                }
            }
            if !idx.enabled.load(Ordering::Acquire) {
                aborted = true;
                break;
            }
            // 回退：有缓存先用缓存，否则目录遍历
            if let Some(base) = cached {
                let rd = Arc::new(RuntimeDrive {
                    letter,
                    base,
                    overlay: RwLock::new(DriveMap::new()),
                });
                push_or_replace_drive(&idx, rd);
            } else {
                walk_build(&idx, letter);
            }
        }
        if aborted || stale() {
            close_volumes(&mut volumes);
            idx.drives.write().unwrap().clear();
            continue;
        }
        {
            let total = total_entries(&idx);
            let mut s = idx.status.lock().unwrap();
            s.building = false;
            s.total = total;
            s.note = notes.join("；");
            util::log(&format!(
                "search index ready: total={} usn_volumes={} notes={}",
                total,
                volumes.len(),
                s.note
            ));
        }
        idx.version.fetch_add(1, Ordering::Relaxed);

        let mut stop = false;
        while !stale() {
            for _ in 0..15 {
                thread::sleep(Duration::from_millis(100));
                if stale() {
                    stop = true;
                    break;
                }
            }
            if stop {
                break;
            }
            let mut changed = false;
            let mut i = 0;
            while i < volumes.len() {
                if stale() {
                    stop = true;
                    break;
                }
                let res = read_usn(&mut volumes[i]);
                match res {
                    Ok(c) => changed |= c,
                    Err(_) => {
                        // USN 日志失效/被重建：重建该卷索引文件
                        let letter = volumes[i].letter;
                        unsafe {
                            CloseHandle(volumes[i].handle);
                        }
                        volumes.remove(i);
                        if stale() {
                            stop = true;
                            break;
                        }
                        match build_usn_volume(&idx, letter) {
                            Ok(nv) => {
                                volumes.push(nv);
                                changed = true;
                            }
                            Err(_) => {
                                if stale() {
                                    stop = true;
                                    break;
                                }
                                walk_build(&idx, letter);
                            }
                        }
                        continue;
                    }
                }
                // overlay 太大则重建索引文件，把它刷回磁盘基础索引
                let ov_len = volumes[i].drive.overlay.read().unwrap().entries.len();
                if ov_len > 150_000 {
                    let letter = volumes[i].letter;
                    unsafe {
                        CloseHandle(volumes[i].handle);
                    }
                    volumes.remove(i);
                    if stale() {
                        stop = true;
                        break;
                    }
                    match build_usn_volume(&idx, letter) {
                        Ok(nv) => {
                            volumes.push(nv);
                            changed = true;
                        }
                        Err(_) => {
                            if stale() {
                                stop = true;
                                break;
                            }
                            walk_build(&idx, letter);
                        }
                    }
                    continue;
                }
                i += 1;
            }
            if stop {
                break;
            }
            let total = total_entries(&idx);
            let mut s = idx.status.lock().unwrap();
            if s.total != total {
                s.total = total;
                changed = true;
            }
            drop(s);
            if changed {
                idx.version.fetch_add(1, Ordering::Relaxed);
            }
        }
        close_volumes(&mut volumes);
        idx.drives.write().unwrap().clear();
    }
}