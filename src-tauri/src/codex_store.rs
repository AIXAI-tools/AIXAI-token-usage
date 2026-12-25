//! 查 Codex 額度時專用的資料庫資料夾（TASK-056）。
//!
//! 為什麼：Codex 每次啟動都會檢查 ~/.codex 裡的資料庫，查一次額度要讀 46～54 MB。
//! 官方環境變數 CODEX_SQLITE_HOME 可以指定資料庫放哪裡，換成本程式自己的小資料夾只讀約 1 MB。
//! 登入和設定仍在使用者原本的 CODEX_HOME，這裡完全不碰。
//!
//! 地雷：資料庫是空的而 CODEX_HOME 有對話紀錄時，Codex 會把紀錄整份讀一遍來重建索引（可能好幾 GB）。
//! 所以第一次使用、以及 Codex 換版後，要先用「空的家目錄」啟動一次（暖身），讓它記下重建已完成。
//! 這靠的是官方的內部行為，可能改版：連續失敗幾次就不再使用，等 Codex 換版再試。
use crate::applog;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

const MAX_FAILS: u32 = 3;
/// 同時間只有一個人暖身
static SEEDING: Mutex<()> = Mutex::new(());

/// 上次暖身用的執行檔；任何一項不同＝Codex 換版了
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Seed {
    exe: PathBuf,
    len: u64,
    mtime: u64,
    /// 暖身完成
    ready: bool,
    /// 連續失敗的次數（暖身或啟動）
    fails: u32,
}

pub struct Store {
    dir: PathBuf,
    seed: Seed,
}

impl Store {
    /// base＝本程式的資料夾。warm_up(空的家目錄, 資料庫資料夾) 負責啟動一次 Codex，成功回 true。
    /// 回 None＝不能用，呼叫端照 Codex 預設的方式啟動
    pub fn open(base: &Path, exe: &Path, codex_home: Option<&Path>, warm_up: impl FnOnce(&Path, &Path) -> bool) -> Option<Store> {
        let meta = std::fs::metadata(exe).ok()?;
        let mtime = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_secs();
        let now = Seed { exe: exe.to_path_buf(), len: meta.len(), mtime, ready: false, fails: 0 };
        // 每個帳號各用一個資料夾，互不影響
        let name = codex_home.map_or("default".to_string(), |h| {
            Sha256::digest(h.to_string_lossy().to_lowercase().as_bytes())[..8].iter().map(|b| format!("{b:02x}")).collect()
        });
        let dir = base.join("codex-store").join(name);
        let _one = SEEDING.lock().unwrap_or_else(|e| e.into_inner());
        let saved: Option<Seed> = std::fs::read(dir.join("seed.json")).ok().and_then(|b| serde_json::from_slice(&b).ok());
        let seed = saved.filter(|s| Seed { ready: false, fails: 0, ..s.clone() } == now).unwrap_or(now);
        if seed.fails >= MAX_FAILS {
            return None;
        }
        let mut store = Store { dir, seed };
        if store.seed.ready {
            return Some(store);
        }
        let home = store.dir.join("empty-home");
        std::fs::create_dir_all(&home).and_then(|_| std::fs::create_dir_all(store.sqlite_home())).ok()?;
        if !warm_up(&home, &store.sqlite_home()) {
            applog::log("codex store warm-up failed; use codex defaults this time");
            store.report(false);
            return None;
        }
        applog::log("codex store ready");
        store.seed.ready = true;
        store.seed.fails = 0;
        store.save();
        Some(store)
    }

    pub fn sqlite_home(&self) -> PathBuf {
        self.dir.join("db")
    }

    /// 這次用專用資料夾有沒有順利啟動
    pub fn report(&mut self, ok: bool) {
        let fails = if ok { 0 } else { self.seed.fails + 1 };
        if fails != self.seed.fails {
            self.seed.fails = fails;
            self.save();
        }
        if fails == MAX_FAILS {
            applog::log("codex store failed repeatedly; use codex defaults until codex is updated");
        }
    }

    fn save(&self) {
        let saved = serde_json::to_vec(&self.seed).map_err(std::io::Error::other).and_then(|b| crate::atomic::write(&self.dir.join("seed.json"), &b));
        if let Err(e) = saved {
            applog::log(&format!("codex store save failed ({})", e.kind()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(name: &str) -> (PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("aitoken-codexstore-{name}-{}-{}", std::process::id(), chrono::Utc::now().timestamp_millis()));
        std::fs::create_dir_all(&base).unwrap();
        let exe = base.join("codex.exe");
        std::fs::write(&exe, "v1").unwrap();
        (base, exe)
    }

    #[test]
    fn warms_up_once_until_codex_changes() {
        let (base, exe) = setup("once");
        let s = Store::open(&base, &exe, None, |home, db| {
            // 暖身的家目錄不能有對話紀錄，否則會整份重讀
            assert!(std::fs::read_dir(home).unwrap().next().is_none() && db.is_dir() && home != db);
            true
        })
        .unwrap();
        assert!(s.sqlite_home().starts_with(base.join("codex-store").join("default")));
        assert!(Store::open(&base, &exe, None, |_, _| panic!("不該再暖身")).is_some());
        std::fs::write(&exe, "v2 longer").unwrap();
        let mut warmed = false;
        assert!(Store::open(&base, &exe, None, |_, _| { warmed = true; true }).is_some());
        assert!(warmed);
        // 另一個帳號用自己的資料夾
        let other = Store::open(&base, &exe, Some(Path::new("C:/x/.codex-2")), |_, _| true).unwrap();
        assert_ne!(other.sqlite_home(), s.sqlite_home());
    }

    #[test]
    fn failed_warm_up_is_retried_next_time() {
        let (base, exe) = setup("retry");
        assert!(Store::open(&base, &exe, None, |_, _| false).is_none());
        assert!(Store::open(&base, &exe, None, |_, _| true).is_some());
        assert!(Store::open(&base, &base.join("missing.exe"), None, |_, _| true).is_none());
        // 一直失敗就不再試，免得每輪都多等一次；換版後重來
        let (base, exe) = setup("giveup");
        let mut tries = 0;
        for _ in 0..5 {
            assert!(Store::open(&base, &exe, None, |_, _| { tries += 1; false }).is_none());
        }
        assert_eq!(tries, MAX_FAILS);
        std::fs::write(&exe, "new version").unwrap();
        assert!(Store::open(&base, &exe, None, |_, _| true).is_some());
    }

    #[test]
    fn repeated_failures_turn_it_off_until_update() {
        let (base, exe) = setup("fails");
        let open = |exe: &Path| Store::open(&base, exe, None, |_, _| true);
        // 中間成功一次就重新計算
        for ok in [false, false, true, false, false] {
            open(&exe).unwrap().report(ok);
        }
        open(&exe).unwrap().report(false);
        assert!(open(&exe).is_none());
        std::fs::write(&exe, "new version").unwrap();
        assert!(open(&exe).is_some());
    }
}
