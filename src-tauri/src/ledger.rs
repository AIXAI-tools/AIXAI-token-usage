//! 用量歷史的唯一寫入者（TASK-044、TASK-046B）：載入一次後留在記憶體，多條執行緒同時記也不會互相蓋掉。
//! 鎖裡只做讀檔、記錄、存檔；不可在裡面開視窗、送事件或拿別的鎖（會和主執行緒互等）。
use crate::plan_types::Sample;
use crate::{applog, history};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const ADMIT_INTERVAL: i64 = 270;
const SAVE_INTERVAL: i64 = 300;
const BIG_DROP: f64 = 20.0;
const RESET_SHIFT: u64 = 600;
const DAY: i64 = 86_400;

pub struct Recorded {
    /// 已記下的歷史＋各帳號還沒記下的最新一筆，依時間排好，給畫面用
    pub history: Vec<Sample>,
    /// 這次真的記下的帳號數
    pub admitted: usize,
}

struct Book {
    admitted: Vec<Sample>,
    /// 各帳號還沒記下的最新一筆，不進 history.json，只在回傳給畫面時合併
    latest: HashMap<(String, String), Sample>,
    dirty: bool,
    last_saved: Option<i64>,
}

static BOOKS: Mutex<Option<HashMap<PathBuf, Book>>> = Mutex::new(None);

fn exhausted(prev: &Sample, cur: &Sample) -> bool {
    (prev.weekly_used < 100.0 && cur.weekly_used >= 100.0)
        || (prev.five_used.unwrap_or(0.0) < 100.0 && cur.five_used.is_some_and(|c| c >= 100.0))
}

fn big_drop(prev: &Sample, cur: &Sample) -> bool {
    prev.weekly_used - cur.weekly_used >= BIG_DROP
}

fn reset_changed(prev: &Sample, cur: &Sample) -> bool {
    // 兩筆都還沒用（0%）時窗口還沒開始，重置時間會一直往後滑，不算重置變動
    if prev.weekly_used == 0.0 && cur.weekly_used == 0.0 {
        return false;
    }
    match (prev.weekly_resets_at, cur.weekly_resets_at) {
        (Some(a), Some(b)) => a.abs_diff(b) >= RESET_SHIFT,
        (None, None) => false,
        _ => true,
    }
}

fn crossed_midnight(prev: &Sample, cur: &Sample, tz_offset: i64) -> bool {
    prev.t.saturating_add(tz_offset).div_euclid(DAY) != cur.t.saturating_add(tz_offset).div_euclid(DAY)
}

fn urgent_reason(prev: Option<&Sample>, cur: &Sample) -> bool {
    prev.is_some_and(|p| exhausted(p, cur) || big_drop(p, cur) || reset_changed(p, cur))
}

/// 決定這筆樣本要不要記進長期歷史；prev＝同帳號上一筆已記下的樣本
pub fn admit(prev: Option<&Sample>, cur: &Sample, tz_offset: i64) -> bool {
    let Some(prev) = prev else { return true };
    cur.t.saturating_sub(prev.t) >= ADMIT_INTERVAL
        || exhausted(prev, cur)
        || big_drop(prev, cur)
        || reset_changed(prev, cur)
        || crossed_midnight(prev, cur, tz_offset)
}

/// 記下新樣本，回傳給畫面用的歷史與這次記下的帳號數。
/// before：看得到（加入前的歷史, 這次要記下的樣本），裡面只能寫紀錄檔。
/// 讀不到舊歷史時這次不記也不存檔（回傳空清單），下次再試，免得用一筆新的蓋掉 14 天
pub fn record(path: &Path, fresh: &[Sample], now: i64, tz_offset: i64, before: impl FnOnce(&[Sample], &[Sample])) -> Recorded {
    let mut books = BOOKS.lock().unwrap_or_else(|e| e.into_inner());
    let book = match books.get_or_insert_with(HashMap::new).entry(path.to_path_buf()) {
        Entry::Occupied(e) => e.into_mut(),
        Entry::Vacant(e) => match history::load(path) {
            Ok(admitted) => e.insert(Book { admitted, latest: HashMap::new(), dirty: false, last_saved: None }),
            Err(err) => {
                applog::log(&format!("history load failed ({}); keep file, retry later", err.kind()));
                return Recorded { history: Vec::new(), admitted: 0 };
            }
        },
    };

    let mut to_admit: Vec<Sample> = Vec::new();
    let mut urgent_save = false;
    for cur in fresh {
        let prev = book
            .admitted
            .iter()
            .chain(to_admit.iter())
            .filter(|old| old.account == cur.account && old.provider == cur.provider && old.t <= cur.t)
            .max_by_key(|old| old.t);
        let key = (cur.provider.clone(), cur.account.clone());
        if admit(prev, cur, tz_offset) {
            if urgent_reason(prev, cur) {
                urgent_save = true;
            }
            book.latest.remove(&key);
            to_admit.push(cur.clone());
        } else {
            book.latest.insert(key, cur.clone());
        }
    }

    before(&book.admitted, &to_admit);

    let old = book.admitted.clone();
    history::record(&mut book.admitted, &to_admit, now);
    let mut admitted_accounts = HashSet::new();
    for s in &to_admit {
        if !old.contains(s) && book.admitted.contains(s) {
            admitted_accounts.insert((s.provider.as_str(), s.account.as_str()));
        }
    }
    let admitted = admitted_accounts.len();

    if book.admitted != old {
        book.dirty = true;
    }
    let save_due = book.last_saved.is_none_or(|t| now.saturating_sub(t) >= SAVE_INTERVAL);
    if book.dirty && (save_due || urgent_save) {
        match history::save(path, &book.admitted) {
            Ok(()) => {
                book.dirty = false;
                book.last_saved = Some(now);
            }
            Err(err) => applog::log(&format!("history save failed ({})", err.kind())),
        }
    }

    let mut out = book.admitted.clone();
    if !book.latest.is_empty() {
        out.extend(book.latest.values().cloned());
        out.sort_by_key(|s| s.t);
    }
    Recorded { history: out, admitted }
}

/// 還沒存的立刻存（結束程式時用）
pub fn flush() {
    let mut books = BOOKS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(map) = books.as_mut() else { return };
    for (path, book) in map.iter_mut() {
        if !book.dirty {
            continue;
        }
        match history::save(path, &book.admitted) {
            Ok(()) => book.dirty = false,
            Err(err) => applog::log(&format!("history save failed ({})", err.kind())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // flush() 會存全部路徑；用鎖避免平行測試時別的測試的 flush 提前把本測試的 dirty 檔寫掉
    static TEST_GUARD: Mutex<()> = Mutex::new(());

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("aitoken-ledger-{name}-{}-{}", std::process::id(), crate::model::now_epoch()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    fn sample(t: i64, used: f64) -> Sample {
        Sample { t, account: "a".into(), provider: "claude".into(), weekly_used: used, weekly_resets_at: Some(9_000_000), five_used: None }
    }
    fn sample_full(t: i64, account: &str, provider: &str, weekly: f64, reset: Option<i64>, five: Option<f64>) -> Sample {
        Sample { t, account: account.into(), provider: provider.into(), weekly_used: weekly, weekly_resets_at: reset, five_used: five }
    }

    #[test]
    fn parallel_records_lose_nothing() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let path = dir("parallel").join("history.json");
        std::thread::scope(|s| {
            for i in 0..8 {
                let path = &path;
                s.spawn(move || {
                    for j in 0..50 {
                        let t = 1_000_000 + (i * 50 + j) * 300;
                        record(path, &[sample(t, t as f64)], 1_200_000, 0, |_, _| {});
                    }
                });
            }
        });
        let mem = record(&path, &[], 1_200_000, 0, |_, _| {});
        assert_eq!(mem.history.len(), 400);
        flush();
        assert_eq!(history::load(&path).unwrap(), mem.history);
    }

    #[test]
    fn same_count_but_different_content_is_saved() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let path = dir("same-count").join("history.json");
        let day = 86_400;
        record(&path, &[sample(day, 1.0)], day, 0, |_, _| {});
        // 15 天後：舊的過期刪掉一筆、新的加一筆，筆數一樣
        let mut seen = 0;
        record(&path, &[sample(16 * day, 2.0)], 16 * day, 0, |old, _| seen = old.len());
        assert_eq!(seen, 1);
        flush();
        assert_eq!(history::load(&path).unwrap(), [sample(16 * day, 2.0)]);
    }

    #[test]
    fn unreadable_history_is_never_overwritten() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let path = dir("unreadable").join("history.json");
        std::fs::create_dir_all(path.join("keep")).unwrap(); // 同名資料夾＝讀不到
        let rec = record(&path, &[sample(1, 1.0)], 1, 0, |_, _| panic!("不該看到歷史"));
        assert!(rec.history.is_empty());
        assert_eq!(rec.admitted, 0);
        flush();
        assert!(path.join("keep").is_dir());
    }

    #[test]
    fn broken_history_is_kept_aside() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let d = dir("broken");
        let path = d.join("history.json");
        std::fs::write(&path, "[{\"t\":1,\"acc").unwrap();
        let rec = record(&path, &[sample(100, 5.0)], 100, 0, |_, _| {});
        assert_eq!(rec.history.len(), 1);
        assert_eq!(rec.admitted, 1);
        let kept: Vec<_> = std::fs::read_dir(&d).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("history.broken-")).collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(std::fs::read_to_string(kept[0].path()).unwrap(), "[{\"t\":1,\"acc");
    }

    #[test]
    fn admit_rules_and_boundaries() {
        let base = sample_full(1_000_000, "a", "claude", 50.0, Some(9_000_000), Some(40.0));
        // 1. 沒有上一筆 vs 有上一筆且間隔不足
        assert!(admit(None, &base, 0));
        assert!(!admit(Some(&base), &sample_full(1_000_010, "a", "claude", 51.0, Some(9_000_000), Some(41.0)), 0));

        // 2. 269 / 270 秒邊界
        assert!(!admit(Some(&base), &sample_full(1_000_269, "a", "claude", 51.0, Some(9_000_000), Some(41.0)), 0));
        assert!(admit(Some(&base), &sample_full(1_000_270, "a", "claude", 51.0, Some(9_000_000), Some(41.0)), 0));

        // 3. 用完：weekly_used 與 five_used
        assert!(admit(Some(&base), &sample_full(1_000_010, "a", "claude", 100.0, Some(9_000_000), Some(40.0)), 0));
        assert!(!admit(Some(&base), &sample_full(1_000_010, "a", "claude", 99.9, Some(9_000_000), Some(40.0)), 0));
        let full_w = sample_full(1_000_000, "a", "claude", 100.0, Some(9_000_000), Some(40.0));
        assert!(!admit(Some(&full_w), &sample_full(1_000_010, "a", "claude", 100.0, Some(9_000_000), Some(40.0)), 0));

        assert!(admit(Some(&base), &sample_full(1_000_010, "a", "claude", 50.0, Some(9_000_000), Some(100.0)), 0));
        assert!(!admit(Some(&base), &sample_full(1_000_010, "a", "claude", 50.0, Some(9_000_000), Some(99.9)), 0));
        let full_f = sample_full(1_000_000, "a", "claude", 50.0, Some(9_000_000), Some(100.0));
        assert!(!admit(Some(&full_f), &sample_full(1_000_010, "a", "claude", 50.0, Some(9_000_000), Some(100.0)), 0));

        // 4. weekly_used 大降 20 以上
        assert!(admit(Some(&base), &sample_full(1_000_010, "a", "claude", 30.0, Some(9_000_000), Some(40.0)), 0));
        assert!(!admit(Some(&base), &sample_full(1_000_010, "a", "claude", 30.1, Some(9_000_000), Some(40.0)), 0));

        // 5. 每週重置時間差 600 秒以上，或一邊有一邊沒有；兩筆 weekly_used 都是 0 時不算
        assert!(admit(Some(&base), &sample_full(1_000_010, "a", "claude", 50.0, Some(9_000_600), Some(40.0)), 0));
        assert!(!admit(Some(&base), &sample_full(1_000_010, "a", "claude", 50.0, Some(9_000_599), Some(40.0)), 0));
        assert!(admit(Some(&base), &sample_full(1_000_010, "a", "claude", 50.0, None, Some(40.0)), 0));
        let no_reset = sample_full(1_000_000, "a", "claude", 50.0, None, Some(40.0));
        assert!(admit(Some(&no_reset), &sample_full(1_000_010, "a", "claude", 50.0, Some(9_000_000), Some(40.0)), 0));
        assert!(!admit(Some(&no_reset), &sample_full(1_000_010, "a", "claude", 50.0, None, Some(40.0)), 0));
        let zero = sample_full(1_000_000, "a", "claude", 0.0, Some(9_000_000), None);
        assert!(!admit(Some(&zero), &sample_full(1_000_010, "a", "claude", 0.0, Some(9_005_000), None), 0));
        assert!(!admit(Some(&zero), &sample_full(1_000_010, "a", "claude", 0.0, None, None), 0));

        // 6. 跨過本地午夜（tz_offset = +8 小時 = 28800）
        let tz = 28_800;
        let midnight = 20 * DAY - tz;
        let before = sample_full(midnight - 1, "a", "claude", 50.0, Some(9_000_000), None);
        let at_midnight = sample_full(midnight, "a", "claude", 50.0, Some(9_000_000), None);
        let after = sample_full(midnight + 1, "a", "claude", 50.0, Some(9_000_000), None);
        assert!(admit(Some(&before), &at_midnight, tz));
        assert!(!admit(Some(&sample_full(midnight - 2, "a", "claude", 50.0, Some(9_000_000), None)), &before, tz));
        assert!(!admit(Some(&at_midnight), &after, tz));
    }

    #[test]
    fn high_frequency_same_account_throttled_and_isolated() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let path = dir("high-freq").join("history.json");
        let t0 = 1_000_000;
        let mut total_admitted = 0;
        for i in 0..=120 {
            let t = t0 + i * 5;
            let used = 10.0 + i as f64 * 0.1;
            let rec = record(&path, &[sample(t, used)], t, 0, |_, _| {});
            total_admitted += rec.admitted;
            assert_eq!(rec.history.last().unwrap().weekly_used, used);
        }
        assert!(total_admitted <= 3, "10 分鐘內已記下應為 3 筆以內，實際 {total_admitted}");
        flush();
        assert!(history::load(&path).unwrap().len() <= 3);

        // A 帳號的不影響 B 帳號
        let b1 = sample_full(t0 + 605, "b", "claude", 20.0, Some(9_000_000), None);
        let rec_b1 = record(&path, &[b1], t0 + 605, 0, |_, _| {});
        assert_eq!(rec_b1.admitted, 1);

        let a_latest = sample_full(t0 + 610, "a", "claude", 25.0, Some(9_000_000), None);
        let b_latest = sample_full(t0 + 615, "b", "claude", 22.0, Some(9_000_000), None);
        record(&path, std::slice::from_ref(&a_latest), t0 + 610, 0, |_, _| {});
        let rec = record(&path, std::slice::from_ref(&b_latest), t0 + 615, 0, |_, _| {});
        assert!(rec.history.contains(&a_latest));
        assert!(rec.history.contains(&b_latest));
        assert!(rec.history.windows(2).all(|w| w[0].t <= w[1].t));
    }

    #[test]
    fn agy_jitter_does_not_inflate_usage() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let path = dir("agy-jitter").join("history.json");
        let t0 = 1_000_000;
        let pattern = [50.0, 52.0, 49.0, 53.0];
        let mut first = None;
        let mut last = None;
        let mut final_hist = Vec::new();
        for i in 0..=24 {
            let t = t0 + i * 10;
            let s = sample_full(t, "agy:a", "antigravity", pattern[(i as usize) % pattern.len()], Some(9_000_000), None);
            if first.is_none() {
                first = Some(s.clone());
            }
            last = Some(s.clone());
            final_hist = record(&path, &[s], t, 0, |_, _| {}).history;
        }
        let got = history::used_between(&final_hist, "agy:a", t0, t0 + 300);
        let baseline = history::used_between(&[first.unwrap(), last.unwrap()], "agy:a", t0, t0 + 300);
        assert!(got <= baseline + 1e-9, "got={got} baseline={baseline}");
    }

    #[test]
    fn save_throttling_urgent_write_and_flush() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let path = dir("save-throttle").join("history.json");
        let t0 = 1_000_000;
        record(&path, &[sample(t0, 1.0)], t0, 0, |_, _| {});
        let first_bytes = std::fs::read(&path).unwrap();

        // 100 次小變動（含第 1 次共 100 次）：檔案內容維持不變（只寫過 1 次）
        for i in 1..100 {
            let t = t0 + i * 2;
            record(&path, &[sample(t, 1.0 + i as f64 * 0.1)], t, 0, |_, _| {});
        }
        assert_eq!(std::fs::read(&path).unwrap(), first_bytes);

        // 用完那一筆馬上寫檔
        let full = sample(t0 + 200, 100.0);
        record(&path, std::slice::from_ref(&full), t0 + 200, 0, |_, _| {});
        let after_full = history::load(&path).unwrap();
        assert_eq!(after_full.len(), 2);
        assert_eq!(after_full[1], full);

        // 270 秒後記進記憶體但未滿 300 秒存檔間隔 → 檔案尚未更新
        let pending = sample(t0 + 470, 95.0);
        let rec = record(&path, std::slice::from_ref(&pending), t0 + 470, 0, |_, _| {});
        assert_eq!(rec.admitted, 1);
        assert_eq!(history::load(&path).unwrap().len(), 2);

        // flush 後檔案等於記憶體裡已記下的歷史
        flush();
        let flushed = history::load(&path).unwrap();
        assert_eq!(flushed.len(), 3);
        assert_eq!(flushed, rec.history);
    }
}
