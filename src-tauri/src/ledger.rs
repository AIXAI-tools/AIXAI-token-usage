//! 用量歷史的唯一寫入者（TASK-044）：載入一次後留在記憶體，多條執行緒同時記也不會互相蓋掉。
//! 鎖裡只做讀檔、記錄、存檔；不可在裡面開視窗、送事件或拿別的鎖（會和主執行緒互等）。
use crate::plan_types::Sample;
use crate::{applog, history};
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static BOOKS: Mutex<Option<HashMap<PathBuf, Vec<Sample>>>> = Mutex::new(None);

/// 記下新樣本，回傳目前的歷史。before 看得到加入前的歷史，裡面只能寫紀錄檔。
/// 讀不到舊歷史時這次不記也不存檔（回傳空清單），下次再試，免得用一筆新的蓋掉 14 天
pub fn record(path: &Path, fresh: &[Sample], now: i64, before: impl FnOnce(&[Sample])) -> Vec<Sample> {
    let mut books = BOOKS.lock().unwrap_or_else(|e| e.into_inner());
    let h = match books.get_or_insert_with(HashMap::new).entry(path.to_path_buf()) {
        Entry::Occupied(e) => e.into_mut(),
        Entry::Vacant(e) => match history::load(path) {
            Ok(h) => e.insert(h),
            Err(err) => {
                applog::log(&format!("history load failed ({}); keep file, retry later", err.kind()));
                return Vec::new();
            }
        },
    };
    before(h);
    let old = h.clone();
    history::record(h, fresh, now);
    if *h != old {
        if let Err(err) = history::save(path, h) {
            applog::log(&format!("history save failed ({})", err.kind()));
        }
    }
    h.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("aitoken-ledger-{name}-{}-{}", std::process::id(), crate::model::now_epoch()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    fn sample(t: i64, used: f64) -> Sample {
        Sample { t, account: "a".into(), provider: "claude".into(), weekly_used: used, weekly_resets_at: Some(9_000_000), five_used: None }
    }

    #[test]
    fn parallel_records_lose_nothing() {
        let path = dir("parallel").join("history.json");
        std::thread::scope(|s| {
            for i in 0..8 {
                let path = &path;
                s.spawn(move || {
                    for j in 0..50 {
                        let t = 1_000_000 + i * 1000 + j;
                        record(path, &[sample(t, t as f64)], 1_010_000, |_| {});
                    }
                });
            }
        });
        let mem = record(&path, &[], 1_010_000, |_| {});
        assert_eq!(mem.len(), 400);
        assert_eq!(history::load(&path).unwrap(), mem);
    }

    #[test]
    fn same_count_but_different_content_is_saved() {
        let path = dir("same-count").join("history.json");
        let day = 86_400;
        record(&path, &[sample(day, 1.0)], day, |_| {});
        // 15 天後：舊的過期刪掉一筆、新的加一筆，筆數一樣
        let mut seen = 0;
        record(&path, &[sample(16 * day, 2.0)], 16 * day, |old| seen = old.len());
        assert_eq!(seen, 1);
        assert_eq!(history::load(&path).unwrap(), [sample(16 * day, 2.0)]);
    }

    #[test]
    fn unreadable_history_is_never_overwritten() {
        let path = dir("unreadable").join("history.json");
        std::fs::create_dir_all(path.join("keep")).unwrap(); // 同名資料夾＝讀不到
        assert!(record(&path, &[sample(1, 1.0)], 1, |_| panic!("不該看到歷史")).is_empty());
        assert!(path.join("keep").is_dir());
    }

    #[test]
    fn broken_history_is_kept_aside() {
        let d = dir("broken");
        let path = d.join("history.json");
        std::fs::write(&path, "[{\"t\":1,\"acc").unwrap();
        assert_eq!(record(&path, &[sample(100, 5.0)], 100, |_| {}).len(), 1);
        let kept: Vec<_> = std::fs::read_dir(&d).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("history.broken-")).collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(std::fs::read_to_string(kept[0].path()).unwrap(), "[{\"t\":1,\"acc");
    }
}
