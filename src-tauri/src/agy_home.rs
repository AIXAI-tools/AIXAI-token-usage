//! 本程式專用的 agy 家目錄：讓查額度不會跳出更新視窗，也不碰使用者自己的 ~/.gemini。
use crate::applog;
use crate::model::Reason;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

/// 本程式專用的 agy 家目錄（%LOCALAPPDATA%\tools.aixai.token-usage\agy-home；測試時跟著 AITOKEN_DATA_DIR）。
/// 每次呼叫都把 last_check.timestamp 的修改時間設成現在 → agy 走「15 分鐘內已檢查」路徑，不開更新程序。
pub fn private_home() -> Result<PathBuf, Reason> {
    let base = std::env::var_os("AITOKEN_DATA_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(|l| PathBuf::from(l).join("tools.aixai.token-usage")))
        .ok_or_else(|| Reason::error("no data dir"))?;
    let home = base.join("agy-home");
    touch_last_check(&home).map_err(|e| Reason::error(e.kind().to_string()))?;
    Ok(home)
}

fn touch_last_check(home: &Path) -> std::io::Result<()> {
    let dir = home.join(".gemini").join("antigravity-cli");
    std::fs::create_dir_all(&dir)?;
    let f = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("last_check.timestamp"))?;
    f.set_modified(SystemTime::now())
}

const LOG_KEEP: Duration = Duration::from_secs(24 * 3600);

/// 每查一次，agy 就在專用家目錄留一份約 15 KB 的紀錄檔，自己不會清（實測不到兩個月 13,000 多份）。每小時清一次
pub fn tidy_soon() {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.is_some_and(|t| t.elapsed() < Duration::from_secs(3600)) {
        return;
    }
    *last = Some(Instant::now());
    let Ok(home) = private_home() else { return };
    std::thread::spawn(move || {
        let n = tidy(&home, SystemTime::now());
        if n > 0 {
            applog::log(&format!("agy private logs removed: {n}"));
        }
    });
}

/// 只刪專用家目錄裡超過一天的查詢紀錄、常駐查詢留下的空對話，每種一次最多 2000 個；使用者自己的 ~/.gemini 不碰
fn tidy(home: &Path, now: SystemTime) -> usize {
    let base = home.join(".gemini").join("antigravity-cli");
    let clear = |folder: &str, ours: fn(&str) -> bool, remove: fn(PathBuf) -> std::io::Result<()>| {
        let old = |e: &std::fs::DirEntry| {
            let age = e.metadata().ok().and_then(|m| now.duration_since(m.modified().ok()?).ok());
            ours(&e.file_name().to_string_lossy()) && age.is_some_and(|a| a > LOG_KEEP)
        };
        let Ok(dir) = std::fs::read_dir(base.join(folder)) else { return 0 };
        dir.flatten().filter(old).take(2000).filter(|e| remove(e.path()).is_ok()).count()
    };
    clear("log", |n| (n.starts_with("cli-") || n.starts_with("acp-server-")) && n.ends_with(".log"), std::fs::remove_file)
        + clear("conversations", |n| n.contains(".db"), std::fs::remove_file)
        + clear("brain", |_| true, remove_empty)
}

/// 刪掉空的對話資料夾（裡面會有一層空資料夾）。只要有檔案，remove_dir 就會失敗，不會刪到內容
fn remove_empty(dir: PathBuf) -> std::io::Result<()> {
    for child in std::fs::read_dir(&dir)?.flatten() {
        std::fs::remove_dir(child.path())?;
    }
    std::fs::remove_dir(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touch_last_check_sets_recent_mtime() {
        let home = std::env::temp_dir().join(format!("aitoken-test-agyhome-{}", std::process::id()));
        let f = home.join(".gemini").join("antigravity-cli").join("last_check.timestamp");
        touch_last_check(&home).unwrap();
        // 把時間改舊，再 touch 一次，必須回到「現在」
        std::fs::OpenOptions::new().append(true).open(&f).unwrap().set_modified(SystemTime::UNIX_EPOCH).unwrap();
        touch_last_check(&home).unwrap();
        let age = std::fs::metadata(&f).unwrap().modified().unwrap().elapsed().unwrap_or_default();
        assert!(age < Duration::from_secs(60));
        assert_eq!(std::fs::metadata(&f).unwrap().len(), 0); // 不寫內容
    }

    #[test]
    fn tidy_removes_only_old_leftovers() {
        let home = std::env::temp_dir().join(format!("aitoken-test-agytidy-{}", std::process::id()));
        let base = home.join(".gemini").join("antigravity-cli");
        for d in ["log/cli-folder.log", "conversations", "brain/empty/scratch", "brain/used"] {
            std::fs::create_dir_all(base.join(d)).unwrap();
        }
        let gone = ["log/cli-1.log", "log/acp-server-1.log", "conversations/a.db"];
        let kept = ["log/cli-2.log", "log/other.log", "log/cli-3.txt", "brain/used/note.txt", "settings.json"];
        for f in gone.iter().chain(&kept) {
            std::fs::write(base.join(f), "x").unwrap();
        }
        assert_eq!(tidy(&home, SystemTime::now()), 0);
        let later = SystemTime::now() + Duration::from_secs(86_400 + 60);
        std::fs::OpenOptions::new().append(true).open(base.join("log/cli-2.log")).unwrap().set_modified(later).unwrap();
        assert_eq!(tidy(&home, later), 4);
        assert!(!gone.iter().any(|f| base.join(f).exists()) && !base.join("brain/empty").exists());
        assert!(kept.iter().all(|f| base.join(f).exists()) && base.join("log/cli-folder.log").is_dir());
        assert_eq!(tidy(&home.join("missing"), SystemTime::now()), 0);
    }
}
