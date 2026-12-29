#![windows_subsystem = "windows"]

mod autostart;
mod collector;
mod db;
mod gui;
mod etw;
mod search;
mod shot;
mod server;
mod util;
mod win;

use collector::{Collector, Service};
use db::TrafficDB;
use std::sync::Arc;
use win::*;

fn main() {
    run_app();
}

fn run_app() {
    let data_dir = util::data_dir();

    // 单实例
    let mtx_name = util::wide("Local\\TrafficMonitorRustSingleton");
    unsafe {
        let h = CreateMutexW(std::ptr::null_mut(), 0, mtx_name.as_ptr());
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let cls = util::wide("TrafficMonitorRustMain");
            let wnd = FindWindowW(cls.as_ptr(), std::ptr::null());
            if !wnd.is_null() {
                ShowWindow(wnd, SW_SHOW);
                ShowWindow(wnd, SW_RESTORE);
                SetForegroundWindow(wnd);
            }
            return;
        }
        // 即使提前 return 也不关闭；进程退出由系统回收句柄
        let _keep = h;
    }

    let db_path = data_dir.join("traffic.db");
    let db = match TrafficDB::open(&db_path) {
        Ok(d) => Arc::new(d),
        Err(e) => {
            let title = util::wide("流量监控");
            let msg = util::wide(&format!("无法打开数据库：{}", e));
            unsafe {
                MessageBoxW(std::ptr::null_mut(), msg.as_ptr(), title.as_ptr(), 0x10);
            }
            return;
        }
    };
    let collector = Collector::new(db.clone());
    collector.start();
    let service = Arc::new(Service {
        collector: collector.clone(),
        db: db.clone(),
    });
    let (_api_token, port) = server::start(service.clone(), 8765);
    let pid = unsafe { GetCurrentProcessId() };
    util::write_pid_file(pid, port);
    util::log(&format!(
        "rust agent 启动 PID={} 端口={} 模式={}",
        pid,
        port,
        if collector.admin() { "精确" } else { "基础" }
    ));

    gui::run(service, port);

    collector.flush();
    collector.stop();
    db.close();
    util::cleanup_state();
    util::log("rust agent 已退出");
}