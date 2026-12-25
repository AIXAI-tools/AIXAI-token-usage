//! 把狀態列小程式放到 AItoken 資料夾，並換掉設定檔裡的指令（TASK-053）。
//!
//! 為什麼複製一份：Claude Code 每次回應都會執行它，直接用安裝資料夾裡的，更新 AItoken 時檔案會被佔用。
//! 為什麼只換自己那一段：使用者或其他工具常把狀態列指令再包一層，整條換掉會弄丟別人的包裝。
use crate::atomic;
use serde_json::Value;
use std::fs;
use std::ops::Range;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const NAME: &str = "aitoken-statusline.exe";
const PS1_HEAD: &str = "powershell -NoProfile -ExecutionPolicy Bypass -File \"";

/// 小程式放好了、也真的能執行（可能被防毒或公司政策擋住）→ 回 true
pub fn ready(app_dir: &Path) -> bool {
    let bundled = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join(NAME)));
    bundled.is_some_and(|b| deploy(app_dir, &b))
}

fn deploy(app_dir: &Path, bundled: &Path) -> bool {
    let Ok(want) = fs::read(bundled) else { return false };
    let path = app_dir.join(NAME);
    if fs::read(&path).ok().as_ref() != Some(&want) {
        // 換不掉（剛好在執行）就先用舊的，下次啟動再換
        let _ = atomic::write(&path, &want);
    }
    works(&path)
}

fn works(exe: &Path) -> bool {
    let mut cmd = Command::new(exe);
    cmd.arg("-Check").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let Ok(mut child) = cmd.spawn() else { return false };
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until && matches!(child.try_wait(), Ok(None)) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = child.kill(); // 已經結束的話沒有作用
    child.wait_with_output().is_ok_and(|o| o.status.success() && o.stdout == b"ok")
}

/// Git Bash 和 PowerShell 都能直接執行的寫法：不加引號、用斜線。
/// 路徑有空格等特殊字元時改用 8.3 短檔名；還是不行就回 None（繼續用腳本）
pub fn shell_path(app_dir: &Path) -> Option<String> {
    let safe = |p: String| {
        let p = p.replace('\\', "/");
        p.chars().all(|c| c.is_alphanumeric() || ":/._-~".contains(c)).then(|| format!("{p}/{NAME}"))
    };
    // 只縮短資料夾：檔名也縮短的話，之後會認不出是自己的指令
    safe(app_dir.to_string_lossy().into_owned()).or_else(|| safe(short_path(app_dir)?))
}

#[cfg(windows)]
fn short_path(path: &Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut buf = [0u16; 1024];
    // SAFETY: 兩個緩衝區在呼叫期間都有效，長度照實傳入
    let n = unsafe { windows_sys::Win32::Storage::FileSystem::GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
    (n > 0 && n < buf.len()).then(|| String::from_utf16_lossy(&buf[..n]))
}

#[cfg(not(windows))]
fn short_path(_: &Path) -> Option<String> {
    None
}

/// 要寫進設定檔的指令。exe＝小程式可以用
pub fn command(app_dir: &Path, key: &str, dir: &Path, exe: bool) -> String {
    let head = match shell_path(app_dir).filter(|_| exe) {
        Some(p) => p,
        None => format!("{PS1_HEAD}{}\"", app_dir.join("statusline.ps1").display()),
    };
    format!("{head} -Key {key} -Dir \"{}\"", dir.display())
}

/// 指令裡屬於我們的那一段（腳本版或小程式版），前後可能有別人的包裝
pub fn own_segment(command: &str) -> Option<Range<usize>> {
    let (start, args) = if let Some(i) = command.find(PS1_HEAD) {
        let file = i + PS1_HEAD.len();
        let end = file + command[file..].find('"')?;
        if !command[file..end].ends_with("statusline.ps1") {
            return None;
        }
        (i, end + 1)
    } else {
        let end = command.find(NAME)? + NAME.len();
        (command[..end].rfind(char::is_whitespace).map_or(0, |i| i + 1), end)
    };
    let rest = command[args..].strip_prefix(" -Key ")?;
    let (key, rest) = rest.split_once(" -Dir \"")?;
    let dir = rest.find('"')?;
    (!key.contains(char::is_whitespace)).then(|| start..command.len() - rest.len() + dir + 1)
}

/// 把設定檔裡我們那一段換成 want，其他內容和排版一個字都不動。
/// Ok(None)＝已經一樣；Ok(Some(新內容))＝要寫回去；Err＝找不到，不要動
pub fn swap(settings: &str, want: &str) -> Result<Option<String>, &'static str> {
    let read = |s: &str| serde_json::from_str::<Value>(s.trim_start_matches('\u{feff}')).map_err(|_| "settings_invalid");
    let mut v = read(settings)?;
    let command = v.pointer("/statusLine/command").and_then(Value::as_str).ok_or("not_found")?.to_string();
    let range = own_segment(&command).ok_or("not_found")?;
    if &command[range.clone()] == want {
        return Ok(None);
    }
    let escaped = |s: &str| {
        let q = Value::from(s).to_string();
        q[1..q.len() - 1].to_string()
    };
    let old = escaped(&command[range.clone()]);
    if settings.matches(&old).count() != 1 {
        return Err("not_found");
    }
    let new = settings.replacen(&old, &escaped(want), 1);
    // 除了這條指令，其他內容必須完全相同
    v["statusLine"]["command"] = format!("{}{want}{}", &command[..range.start], &command[range.end..]).into();
    if read(&new)? != v {
        return Err("not_found");
    }
    Ok(Some(new))
}

/// 啟動時要不要換：小程式能用就換上；小程式不見了就換回腳本；其他情況不動
pub fn wanted(app_dir: &Path, key: &str, dir: &Path, ready: bool) -> Option<String> {
    let missing = !app_dir.join(NAME).is_file();
    (ready || missing).then(|| command(app_dir, key, dir, ready))
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: &str = "C:/Users/me/AppData/Roaming/tools.aixai.token-usage";

    #[test]
    fn swap_keeps_everything_else() {
        let (app, dir) = (Path::new(APP), Path::new(r"C:\Users\me\.claude"));
        let (ps1, exe) = (command(app, "abc123", dir, false), command(app, "abc123", dir, true));
        assert_eq!(exe, format!("{APP}/{NAME} -Key abc123 -Dir \"C:\\Users\\me\\.claude\""));
        for (before, after) in [("", ""), ("node \"C:/a b/x.mjs\" python -I \"g.py\" statusline -- ", ""), ("wrap -- ", " | tee \"log\"")] {
            let wrapped = |s: &str| format!("{before}{s}{after}");
            // 刻意用不整齊的排版和順序，換完要原封不動
            let file = |s: &str| format!("\u{feff}{{\n   \"zeta\":1,\"statusLine\" : {{\"command\":{},\"padding\":0}},\n\t\"alpha\":[ \"中文\" ]}}\r\n", Value::from(wrapped(s)));
            assert_eq!(swap(&file(&ps1), &exe).unwrap().unwrap(), file(&exe));
            assert_eq!(swap(&file(&exe), &ps1).unwrap().unwrap(), file(&ps1));
            assert_eq!(swap(&file(&exe), &exe), Ok(None));
        }
    }

    #[test]
    fn unknown_commands_are_left_alone() {
        for c in ["echo hi", "powershell -NoProfile -ExecutionPolicy Bypass -File \"C:/other.ps1\" -Key a -Dir \"b\"", "C:/x/aitoken-statusline.exe", "C:/x/aitoken-statusline.exe -Key a -Dir b"] {
            assert_eq!(own_segment(c), None, "{c}");
            assert!(swap(&serde_json::json!({"statusLine":{"command":c}}).to_string(), "x").is_err());
        }
        assert_eq!(swap("{broken", "x"), Err("settings_invalid"));
        assert_eq!(swap("{}", "x"), Err("not_found"));
    }

    #[test]
    fn paths_that_shells_cannot_run_fall_back_to_script() {
        assert_eq!(shell_path(Path::new(r"C:\Users\王小明")).unwrap(), format!("C:/Users/王小明/{NAME}"));
        // 不存在的資料夾沒有短檔名
        assert_eq!(shell_path(Path::new(r"C:\no such dir")), None);
        // 有空格、但存在的資料夾：不管這台電腦有沒有開短檔名，寫出來的指令都要認得回來
        let d = std::env::temp_dir().join(format!("aitoken slexe {}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let c = command(&d, "k1", Path::new(r"C:\a b"), true);
        assert_eq!(own_segment(&format!("wrap -- {c} | x")), Some(8..8 + c.len()), "{c}");
        assert!(command(Path::new(r"C:\no such dir"), "k", Path::new("d"), true).starts_with(PS1_HEAD));
    }

    #[test]
    fn missing_or_broken_program_is_not_used() {
        let d = std::env::temp_dir().join(format!("aitoken-slexe-{}-{}", std::process::id(), chrono::Utc::now().timestamp_millis()));
        fs::create_dir_all(&d).unwrap();
        assert!(!deploy(&d, &d.join("nope.exe")));
        assert!(wanted(&d, "k", &d, false).unwrap().starts_with(PS1_HEAD));
        fs::write(d.join("bad.exe"), "not a program").unwrap();
        assert!(!deploy(&d, &d.join("bad.exe")));
        // 檔案在、只是這次試跑失敗（例如電腦很忙）→ 不要來回改設定檔
        assert_eq!(wanted(&d, "k", &d, false), None);
    }
}
