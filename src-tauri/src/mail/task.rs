//! Windows Task Scheduler integration for background reminders.
//!
//! The app registers a per-user task (`boxfuture-mail`) that runs the current executable
//! with `--mail-worker --data-dir <dir>` every 5 minutes. When the current process is
//! running at low integrity (e.g. a portable copy inherited from a low-integrity workspace),
//! Task Scheduler rejects direct registration, so we ask for one UAC confirmation and let
//! the same executable run the registration steps elevated. The task itself is created
//! with `/RL LIMITED`, so it still runs with a normal (non-elevated) token.

use std::path::{Path, PathBuf};
use std::process::Command;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;

use crate::db;
use crate::domain::now_iso;

pub const TASK_NAME: &str = "boxfuture-mail";
const RESULT_FILE: &str = "mail-task-result.txt";
const ERROR_LOG: &str = "mail-worker-error.log";
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn decode_b64_path(raw: &str) -> Result<PathBuf, String> {
    let bytes = STANDARD
        .decode(raw.trim())
        .map_err(|_| "数据目录参数无效".to_string())?;
    let s = String::from_utf8(bytes).map_err(|_| "数据目录参数不是 UTF-8".to_string())?;
    if s.trim().is_empty() {
        return Err("数据目录为空".into());
    }
    Ok(PathBuf::from(s))
}

/// The data directory is base64-encoded rather than quoted: this avoids Windows argv
/// quoting pitfalls for paths with trailing backslashes, quotes or non-ASCII characters.
fn app_command(exe: &Path, data_dir: &Path) -> String {
    let data_b64 = STANDARD.encode(data_dir.to_string_lossy().as_bytes());
    format!(
        "\"{}\" --mail-worker --data-dir-b64 \"{}\"",
        exe.display(),
        data_b64
    )
}

fn output_text(out: &std::process::Output) -> String {
    let mut s = String::new();
    if !out.stdout.is_empty() {
        s.push_str(&String::from_utf8_lossy(&out.stdout));
    }
    if !out.stderr.is_empty() {
        if !s.is_empty() {
            s.push(' ');
        }
        s.push_str(&String::from_utf8_lossy(&out.stderr));
    }
    s.trim().to_string()
}

fn run_schtasks(args: &[&str]) -> Result<std::process::Output, String> {
    let mut cmd = Command::new("schtasks.exe");
    cmd.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.output()
        .map_err(|e| format!("无法启动 Windows 计划任务工具 schtasks.exe：{e}"))
}

fn looks_not_found(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("cannot find")
        || lower.contains("does not exist")
        || text.contains("找不到")
        || text.contains("不存在")
}

/// Register the task from a process that already has the needed rights.
fn register_direct(exe: &Path, data_dir: &Path) -> Result<(), String> {
    if !exe.is_file() {
        return Err(format!("找不到当前程序：{}", exe.display()));
    }
    let command = app_command(exe, data_dir);
    let out = run_schtasks(&[
        "/Create", "/F", "/TN", TASK_NAME, "/TR", &command, "/SC", "MINUTE", "/MO", "5", "/RL",
        "LIMITED",
    ])?;
    if out.status.success() {
        Ok(())
    } else {
        let text = output_text(&out);
        Err(if text.is_empty() {
            "schtasks 创建计划任务失败".to_string()
        } else {
            text
        })
    }
}

/// Remove the task from a process that already has the needed rights. A missing task is OK.
fn unregister_direct() -> Result<(), String> {
    let out = run_schtasks(&["/Delete", "/F", "/TN", TASK_NAME])?;
    if out.status.success() {
        return Ok(());
    }
    let text = output_text(&out);
    if looks_not_found(&text) {
        return Ok(());
    }
    Err(if text.is_empty() {
        "schtasks 删除计划任务失败".to_string()
    } else {
        text
    })
}

fn helper_result_path(data_dir: &Path) -> PathBuf {
    data_dir.join(RESULT_FILE)
}

/// Run inside the elevated helper process: register/unregister and write a one-line result.
fn helper_run(data_dir: &Path, register: bool) -> i32 {
    let result = (|| -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| format!("无法确定当前程序路径：{e}"))?;
        if register {
            register_direct(&exe, data_dir)
        } else {
            unregister_direct()
        }
    })();
    let text = match &result {
        Ok(()) => "OK".to_string(),
        Err(e) => format!("ERR:{}", e.replace(['\r', '\n'], " ")),
    };
    let _ = std::fs::create_dir_all(data_dir);
    let _ = std::fs::write(helper_result_path(data_dir), text);
    if result.is_ok() {
        0
    } else {
        1
    }
}

fn ps_quote(s: &str) -> String {
    s.replace('\'', "''")
}

/// Ask for UAC elevation once and run the helper mode of the same executable.
fn run_elevated(helper_flag: &str, data_dir: &Path) -> Result<(), String> {
    #[cfg(not(windows))]
    {
        let _ = (helper_flag, data_dir);
        return Err("后台提醒目前仅支持 Windows".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let exe = std::env::current_exe().map_err(|e| format!("无法确定当前程序路径：{e}"))?;
        let exe_s = exe.to_string_lossy().to_string();
        let data_b64 = STANDARD.encode(data_dir.to_string_lossy().as_bytes());
        let result_path = helper_result_path(data_dir);
        let _ = std::fs::remove_file(&result_path);
        let ps = format!(
            "$p = Start-Process -FilePath '{}' -ArgumentList '{}','--data-dir-b64','{}' -Verb RunAs -PassThru -Wait -WindowStyle Hidden; exit $p.ExitCode",
            ps_quote(&exe_s),
            helper_flag,
            data_b64
        );
        let out = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                &ps,
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("无法启动管理员确认（PowerShell）：{e}"))?;
        let result = std::fs::read_to_string(&result_path).ok();
        let _ = std::fs::remove_file(&result_path);
        if let Some(text) = result {
            let text = text.trim();
            if text == "OK" {
                return Ok(());
            }
            if let Some(err) = text.strip_prefix("ERR:") {
                return Err(err.trim().to_string());
            }
        }
        let detail = output_text(&out);
        if detail.is_empty() {
            Err("未完成管理员确认（UAC 可能被取消），后台提醒未启用".into())
        } else {
            Err(format!("后台提醒注册失败：{detail}"))
        }
    }
}

/// Enable/disable the background task. Tries direct registration first, then one UAC
/// elevation. Returns `Ok(())` only when the task was actually installed or removed.
pub fn set_enabled(enabled: bool, data_dir: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法确定当前程序路径：{e}"))?;
    let direct = if enabled {
        register_direct(&exe, data_dir)
    } else {
        unregister_direct()
    };
    match direct {
        Ok(()) => Ok(()),
        Err(direct_err) => {
            let flag = if enabled {
                "--mail-task-register"
            } else {
                "--mail-task-unregister"
            };
            match run_elevated(flag, data_dir) {
                Ok(()) => Ok(()),
                Err(elev_err) => {
                    if elev_err.contains("UAC") || elev_err.contains("管理员确认") {
                        Err(elev_err)
                    } else {
                        Err(format!("{elev_err}（直接注册失败：{direct_err}）"))
                    }
                }
            }
        }
    }
}

pub fn default_data_dir() -> PathBuf {
    if let Ok(v) = std::env::var("BOXFUTURE_DATA_DIR") {
        if !v.trim().is_empty() {
            return PathBuf::from(v.trim());
        }
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.trim().is_empty() {
            return PathBuf::from(appdata).join("boxfuture");
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        if !local.trim().is_empty() {
            return PathBuf::from(local).join("boxfuture");
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("data")))
        .unwrap_or_else(|| PathBuf::from("data"))
}

fn set_worker_state(conn: &rusqlite::Connection, error: Option<&str>) {
    let now = now_iso();
    let _ = conn.execute(
        "UPDATE mail_state SET last_worker_at=?, last_worker_error=? WHERE id=1",
        rusqlite::params![now, error],
    );
}

fn write_worker_log(data_dir: &Path, message: &str) {
    let line = format!("[{}] {}\n", now_iso(), message.replace(['\r', '\n'], " "));
    let _ = std::fs::create_dir_all(data_dir);
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(data_dir.join(ERROR_LOG))
    {
        let _ = f.write_all(line.as_bytes());
    }
}

/// Headless worker entry (`--mail-worker`). Opens the database, runs one reminder tick,
/// records a heartbeat/error, and exits. Designed to be invoked by Task Scheduler.
pub fn run_worker(data_dir: &Path) -> i32 {
    let db_path = data_dir.join("boxfuture.db");
    if !db_path.is_file() {
        write_worker_log(
            data_dir,
            &format!("database not found at {}", db_path.display()),
        );
        return 1;
    }
    let conn = match db::open(&db_path) {
        Ok(c) => c,
        Err(e) => {
            write_worker_log(data_dir, &format!("cannot open database: {}", e.message));
            return 1;
        }
    };
    set_worker_state(&conn, None);
    // The background switch is the source of truth. A scheduled task that lingers after
    // the user disabled background reminders (or after a failed cleanup) must not send.
    let background_on = db::get_setting(&conn, "mail_background_installed")
        .ok()
        .flatten()
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    if !background_on {
        return 0;
    }
    match crate::mail::run_reminder_tick(&conn, data_dir) {
        Ok(crate::mail::reminder::TickOutcome::Failed { error, .. }) => {
            set_worker_state(&conn, Some(&error));
            1
        }
        Ok(_) => {
            set_worker_state(&conn, None);
            0
        }
        Err(e) => {
            set_worker_state(&conn, Some(&e.message));
            write_worker_log(data_dir, &e.message);
            1
        }
    }
}

fn arg_value<'a>(args: &'a [String], key: &str) -> Option<&'a str> {
    let eq = format!("{key}=");
    let mut i = 0;
    while i < args.len() {
        if args[i] == key {
            return args.get(i + 1).map(|s| s.as_str());
        }
        if let Some(v) = args[i].strip_prefix(&eq) {
            return Some(v);
        }
        i += 1;
    }
    None
}

/// Parse CLI flags handled before Tauri starts. Returns `Some(exit_code)` when this
/// invocation is a mail worker / elevated task helper, and `None` for the normal GUI.
pub fn cli(args: &[String]) -> Option<i32> {
    let has = |flag: &str| args.iter().any(|a| a == flag);
    if has("--mail-worker") {
        let dir = arg_value(args, "--data-dir-b64")
            .and_then(|v| decode_b64_path(v).ok())
            .or_else(|| arg_value(args, "--data-dir").map(PathBuf::from))
            .unwrap_or_else(default_data_dir);
        return Some(run_worker(&dir));
    }
    if has("--mail-task-register") || has("--mail-task-unregister") {
        let register = has("--mail-task-register");
        let dir = arg_value(args, "--data-dir-b64")
            .and_then(|v| decode_b64_path(v).ok())
            .or_else(|| arg_value(args, "--data-dir").map(PathBuf::from))
            .unwrap_or_else(default_data_dir);
        return Some(helper_run(&dir, register));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_quoted_task_command() {
        let dir = Path::new(r"C:\Users\me\AppData\Roaming\boxfuture");
        let cmd = app_command(Path::new(r"C:\Program Files\boxfuture\boxfuture.exe"), dir);
        let b64 = STANDARD.encode(dir.to_string_lossy().as_bytes());
        assert_eq!(
            cmd,
            format!(
                r#""C:\Program Files\boxfuture\boxfuture.exe" --mail-worker --data-dir-b64 "{}""#,
                b64
            )
        );
    }

    #[test]
    fn base64_data_dir_roundtrip() {
        let original = PathBuf::from(r"C:\Users\me\AppData\Roaming\boxfuture");
        let encoded = STANDARD.encode(original.to_string_lossy().as_bytes());
        assert_eq!(decode_b64_path(&encoded).unwrap(), original);
        assert!(decode_b64_path("!!!notbase64").is_err());
    }

    #[test]
    fn task_command_encodes_tricky_data_dir_and_worker_decodes_it() {
        let dir = Path::new("D:\\boxfuture data\\");
        let cmd = app_command(Path::new(r"C:\Program Files\boxfuture\boxfuture.exe"), dir);
        assert!(cmd.contains("--mail-worker --data-dir-b64"));
        let b64 = cmd
            .split("--data-dir-b64 \"")
            .nth(1)
            .and_then(|s| s.strip_suffix('"'))
            .unwrap();
        assert_eq!(decode_b64_path(b64).unwrap(), dir);
    }

    #[test]
    fn not_found_detection_handles_common_messages() {
        assert!(looks_not_found(
            "ERROR: The system cannot find the file specified."
        ));
        assert!(looks_not_found("错误: 系统找不到指定的文件。"));
        assert!(!looks_not_found("ERROR: Access is denied."));
    }

    #[test]
    fn task_name_is_stable_and_user_level() {
        assert_eq!(TASK_NAME, "boxfuture-mail");
        // The task command must pass the data directory explicitly so the headless worker
        // opens the same database as the app.
        let c = app_command(Path::new("C:\\x\\boxfuture.exe"), Path::new("D:\\data"));
        assert!(c.contains("--mail-worker --data-dir-b64"));
    }
}
