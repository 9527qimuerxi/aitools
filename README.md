# TrafficMonitor (Rust 原生版)

用 Rust 重写的流量监控程序，界面与采集全部由本进程原生实现（Win32 + GDI），不再依赖 Python / PyInstaller / Tk。

## 功能

- 系统级网卡实时上传/下载速度（排除回环接口）
- 进程级精确流量：管理员身份运行时通过 ETW 内核事件按 PID 统计
- 三页主面板：实时监控、每日统计（近 7 天柱状图 + 今日 24 小时分布 + 应用排行）、历史汇总（按日/月/年）
- 顶部置顶网速悬浮条（双行居中显示、右键菜单；双击不打开主面板，通过托盘图标打开）
- 系统托盘图标：左键打开主面板，右键打开/暂停/退出；悬停显示今日流量与 CPU/内存
- 最小化/关闭按钮隐藏到后台托盘，托盘保持运行
- 开机自启动：通过任务计划程序注册最高权限任务 `TrafficMonitor`（需要管理员身份运行本程序才能开启）
- 本地 HTTP 接口（127.0.0.1:8765 起自动选空闲端口）：`/api/health`、`/api/realtime`、`/api/daily`、`/api/history`、`/api/pause`、`POST /api/clear`
- 数据目录与 Python 版一致：`%APPDATA%\TrafficMonitor\data`（`traffic.db` SQLite，兼容旧记录）

## 环境位置

- Rust 工具链：`D:\install\rust\cargo\bin`、`D:\install\rust\rustup`
- 链接器 / MinGW gcc：`D:\install\rust\msys64\mingw64\bin`
- Cargo 依赖包缓存：`D:\install\rust\cargo\registry`
- 环境变量脚本：`D:\install\rust\env.ps1`、`D:\install\rust\env.bat`
- Cargo 镜像与构建配置：`D:\install\rust\cargo\config.toml`（清华 / rsproxy 镜像）

## 构建

```bat
build.bat
```

或手动：

```powershell
. D:\install\rust\env.ps1
cd D:\code\AICode\traffic-monitor-rust
cargo build --release
```

产物：`target\release\TrafficMonitor.exe`，`build.bat` 会同时复制到 `dist\` 并生成 `dist\TrafficMonitor-rust-win64.zip`。