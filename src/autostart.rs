use crate::util;
use crate::win::CREATE_NO_WINDOW;
use std::os::windows::process::CommandExt;
use std::process::Command;

const TASK_NAME: &str = "TrafficMonitor";

const ENABLE_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$exe = $env:TM_AUTOSTART_EXE
$arg = $env:TM_AUTOSTART_ARG
$cwd = $env:TM_AUTOSTART_CWD
$user = "$env:USERDOMAIN\$env:USERNAME"
if ($arg) {
  $action = New-ScheduledTaskAction -Execute $exe -Argument $arg -WorkingDirectory $cwd
} else {
  $action = New-ScheduledTaskAction -Execute $exe -WorkingDirectory $cwd
}
$trigger = New-ScheduledTaskTrigger -AtLogOn -User $user
$principal = New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive -RunLevel Highest
$settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -MultipleInstances IgnoreNew
Register-ScheduledTask -TaskName 'TrafficMonitor' -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Force | Out-Null
Write-Output 'OK'
"#;

const DISABLE_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$t = Get-ScheduledTask -TaskName 'TrafficMonitor' -ErrorAction SilentlyContinue
if ($t) { $t | Unregister-ScheduledTask -Confirm:$false }
Write-Output 'OK'
"#;

pub fn is_enabled() -> bool {
    Command::new("schtasks")
        .args(["/Query", "/TN", TASK_NAME])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn run_ps(script: &str, envs: &[(&str, String)]) -> Result<String, String> {
    let mut cmd = Command::new("powershell");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        script,
    ])
    .creation_flags(CREATE_NO_WINDOW);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Err(if !stderr.is_empty() { stderr } else if !stdout.is_empty() { stdout } else { "注册开机启动任务失败。".into() })
    }
}

pub fn set_enabled(enabled: bool) -> Result<(), String> {
    if enabled {
        if !util::is_admin() {
            return Err("需要以管理员身份运行本程序后才能设置开机自启动。".into());
        }
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let cwd = exe.parent().map(|p| p.to_path_buf()).unwrap_or_default();
        run_ps(
            ENABLE_SCRIPT,
            &[
                ("TM_AUTOSTART_EXE", exe.to_string_lossy().to_string()),
                ("TM_AUTOSTART_ARG", String::new()),
                ("TM_AUTOSTART_CWD", cwd.to_string_lossy().to_string()),
            ],
        )?;
        Ok(())
    } else {
        run_ps(DISABLE_SCRIPT, &[])?;
        Ok(())
    }
}