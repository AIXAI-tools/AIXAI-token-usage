//! Claude Code 狀態列小程式（TASK-053）。用法：aitoken-statusline.exe -Key <帳號代號> -Dir "<Claude 設定資料夾>"
//! agy 視窗用：aitoken-statusline.exe -Agy
//! 參數格式和 statusline.ps1 相同：外層工具（例如分頁管理程式）靠這個格式換帳號，不可改。
//! 和腳本一樣永遠正常結束、不印錯誤，因為輸出會直接顯示在狀態列。
#[path = "../statusline_cli.rs"]
mod statusline_cli;

use std::io::{Read, Write};
use std::path::PathBuf;

fn main() {
    std::panic::set_hook(Box::new(|_| {}));
    let _ = std::panic::catch_unwind(real_main);
}

fn real_main() {
    let args: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    let mut out = std::io::stdout().lock();
    // AItoken 換上小程式前先試跑，確定沒被防毒或政策擋住
    if args.first().is_some_and(|a| a == "-Check") {
        let _ = out.write_all(b"ok");
        return;
    }
    let value = |name: &str| args.iter().position(|a| a.eq_ignore_ascii_case(name)).and_then(|i| args.get(i + 1));
    let agy = args.first().is_some_and(|a| a == "-Agy");
    let account = value("-Key").zip(value("-Dir"));
    if !agy && account.is_none() {
        return;
    }
    let Some(app) = std::env::current_exe().ok().and_then(|p| p.parent().map(PathBuf::from)) else { return };
    let mut raw = Vec::new();
    let _ = std::io::stdin().lock().read_to_end(&mut raw);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    if agy {
        statusline_cli::run_agy(&app, &raw, now, &mut out);
        let _ = out.flush();
        return;
    }
    let Some((key, dir)) = account else { return };
    let env = statusline_cli::Env {
        home: std::env::var_os("USERPROFILE").map(PathBuf::from),
        columns: std::env::var("COLUMNS").ok().and_then(|c| c.trim().parse().ok()).unwrap_or(0),
        now,
    };
    statusline_cli::run(&app, key, dir.as_ref(), &raw, &env, &mut out);
    let _ = out.flush();
}
