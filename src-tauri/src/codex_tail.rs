//! 只讀 Codex 對話紀錄（`rollout-*.jsonl`）檔尾的額度資料。
//!
//! 為什麼：Codex 每次回應都會把 `rate_limits` 附加進對話紀錄，且常開著檔不關。
//! Windows 下開著檔不關時，資料夾列表快取的檔案大小與修改時間都不準，只有開檔後讀到的長度才準；
//! 加上單檔可能超過 200 MB，因此只從檔尾分階讀取，絕不把整個大檔讀進記憶體。
use crate::model::{now_epoch, UsageWindow, WindowLabel};
use serde_json::Value;
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

/// 分階擴大讀檔尾的上限：先試 64 KB，找不到再 256 KB、最後 1 MB，到此為止
const TAIL_SIZES: [u64; 3] = [64 * 1024, 256 * 1024, 1024 * 1024];
/// 跨檔掃描最多看最近 50 個檔、累計最多讀 8 MB，避免冷啟動 I/O 過大
const RECENT_LIMIT: usize = 50;
const MAX_LATEST_BYTES: u64 = 8 * 1024 * 1024;
/// 超過目前時間 60 秒以上的紀錄視為異常時間，略過不採信
const MAX_FUTURE_SECS: i64 = 60;
/// 對話紀錄超過 10 分鐘沒變長就移出追蹤清單
const IDLE_TIMEOUT_SECS: i64 = 600;

#[derive(Debug, Clone, PartialEq)]
pub struct TailReading {
    /// 那一行的 timestamp（epoch 秒）
    pub at: i64,
    pub windows: Vec<UsageWindow>,
}

/// 最近的對話紀錄裡，資料時間最新的一筆（備援用）
pub fn latest(sessions: &Path) -> Option<TailReading> {
    latest_at(sessions, now_epoch())
}

struct ActiveFile {
    /// 上一次讀檔尾時的檔案長度；None 代表剛加入清單還沒讀過
    read_len: Option<u64>,
    /// 最後一次偵測到長度變動的時間（epoch 秒）
    last_changed: i64,
}

/// 正在寫的對話紀錄
pub struct Tails {
    sessions: PathBuf,
    /// 最近掃描或輪詢看過的檔案長度，用來偵測接續舊檔寫入
    known: HashMap<PathBuf, u64>,
    active: HashMap<PathBuf, ActiveFile>,
    scanned: bool,
    last_emitted_at: Option<i64>,
}

impl Tails {
    pub fn new(sessions: PathBuf) -> Self {
        Self {
            sessions,
            known: HashMap::new(),
            active: HashMap::new(),
            scanned: false,
            last_emitted_at: None,
        }
    }

    /// 監看發現的檔：放進清單。不是 rollout-*.jsonl、不在 sessions 底下的忽略
    pub fn add(&mut self, path: &Path, now: i64) {
        if !is_rollout_name(path) || !is_under(&self.sessions, path) {
            return;
        }
        self.active
            .entry(path.to_path_buf())
            .or_insert(ActiveFile { read_len: None, last_changed: now });
    }

    /// 看最近 50 個檔的長度，和上次看到的不同就放進清單。第一次只記長度、不放進清單
    pub fn scan(&mut self, now: i64) {
        for path in recent_rollouts(&self.sessions, RECENT_LIMIT) {
            let Some(len) = file_len(&path) else {
                continue;
            };
            let prev = self.known.insert(path.clone(), len);
            if !self.scanned {
                continue;
            }
            if prev != Some(len) {
                self.active
                    .entry(path)
                    .and_modify(|e| e.last_changed = now)
                    .or_insert(ActiveFile { read_len: None, last_changed: now });
            }
        }
        self.scanned = true;
    }

    /// 清單裡有變長的才讀檔尾；回傳這次讀到的裡面資料時間最新、而且比上次回傳的新的一筆。10 分鐘沒變長就移出清單
    pub fn poll(&mut self, now: i64) -> Option<TailReading> {
        let mut best: Option<TailReading> = None;
        let mut remove: Vec<(PathBuf, bool)> = Vec::new();
        for (path, entry) in &mut self.active {
            let mut file = match File::open(path) {
                Ok(f) => f,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    remove.push((path.clone(), true));
                    continue;
                }
                Err(_) => {
                    if now.saturating_sub(entry.last_changed) >= IDLE_TIMEOUT_SECS {
                        remove.push((path.clone(), false));
                    }
                    continue;
                }
            };
            let cur_len = match file.metadata() {
                Ok(m) => m.len(),
                Err(_) => {
                    if now.saturating_sub(entry.last_changed) >= IDLE_TIMEOUT_SECS {
                        remove.push((path.clone(), false));
                    }
                    continue;
                }
            };
            // 變長或變短（被重寫）都視為有變動，重新讀檔尾
            if entry.read_len != Some(cur_len) {
                entry.read_len = Some(cur_len);
                entry.last_changed = now;
                self.known.insert(path.clone(), cur_len);
                let (reading, _) = read_tail_from_file(&mut file, cur_len, now, u64::MAX);
                if let Some(r) = reading {
                    if best.as_ref().is_none_or(|b| r.at > b.at) {
                        best = Some(r);
                    }
                }
            } else if now.saturating_sub(entry.last_changed) >= IDLE_TIMEOUT_SECS {
                remove.push((path.clone(), false));
            }
        }
        for (path, deleted) in remove {
            self.active.remove(&path);
            if deleted {
                self.known.remove(&path);
            }
        }
        let reading = best?;
        if self.last_emitted_at.is_some_and(|prev| reading.at <= prev) {
            return None;
        }
        self.last_emitted_at = Some(reading.at);
        Some(reading)
    }

    pub fn is_active(&self) -> bool {
        !self.active.is_empty()
    }
}

/// 必須開檔後透過 handle 讀長度；Codex 開著檔不關時 DirEntry::metadata() 會給出舊大小
fn file_len(path: &Path) -> Option<u64> {
    File::open(path).ok()?.metadata().ok().map(|m| m.len())
}

fn latest_at(sessions: &Path, now: i64) -> Option<TailReading> {
    let mut best: Option<TailReading> = None;
    let mut budget = MAX_LATEST_BYTES;
    for path in recent_rollouts(sessions, RECENT_LIMIT) {
        if budget == 0 {
            break;
        }
        let (reading, used) = read_tail_with_budget(&path, now, budget);
        budget = budget.saturating_sub(used);
        if let Some(r) = reading {
            if best.as_ref().is_none_or(|b| r.at > b.at) {
                best = Some(r);
            }
        }
    }
    best
}

/// 從檔尾往前找最後一筆可用的額度；同時回傳讀了多少位元組
fn read_tail_with_budget(path: &Path, now: i64, max_bytes: u64) -> (Option<TailReading>, u64) {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return (None, 0),
    };
    let len = match file.metadata() {
        Ok(m) => m.len(),
        Err(_) => return (None, 0),
    };
    read_tail_from_file(&mut file, len, now, max_bytes)
}

fn read_tail_from_file(file: &mut File, len: u64, now: i64, max_bytes: u64) -> (Option<TailReading>, u64) {
    if len == 0 {
        return (None, 0);
    }
    let mut total_read = 0u64;
    let mut buf = Vec::new();
    for &window in &TAIL_SIZES {
        let start = len.saturating_sub(window);
        let to_read = len - start;
        if total_read.saturating_add(to_read) > max_bytes {
            break;
        }
        if file.seek(SeekFrom::Start(start)).is_err() {
            break;
        }
        buf.clear();
        if file.by_ref().take(to_read).read_to_end(&mut buf).is_err() {
            break;
        }
        total_read = total_read.saturating_add(buf.len() as u64);
        if let Some(reading) = scan_tail_bytes(&buf, start == 0, now) {
            return (Some(reading), total_read);
        }
        if start == 0 {
            break;
        }
    }
    (None, total_read)
}

/// 在位元組層級先切行再轉 UTF-8，避免起點剛好切在中文字中間導致整段解碼失敗
fn scan_tail_bytes(buf: &[u8], from_start: bool, now: i64) -> Option<TailReading> {
    let slice = if from_start {
        buf
    } else {
        // 不是從檔頭開始讀時，第一段是殘行，直接丟掉
        let pos = buf.iter().position(|&b| b == b'\n')?;
        &buf[pos + 1..]
    };
    for raw_line in slice.rsplit(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if line.is_empty() {
            continue;
        }
        if let Some(reading) = parse_line(line, now) {
            return Some(reading);
        }
    }
    None
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn parse_line(line: &[u8], now: i64) -> Option<TailReading> {
    if !contains_bytes(line, b"\"rate_limits\"") {
        return None;
    }
    let text = std::str::from_utf8(line).ok()?;
    let v: Value = serde_json::from_str(text).ok()?;
    let ts = v.get("timestamp").and_then(Value::as_str)?;
    let at = chrono::DateTime::parse_from_rfc3339(ts).ok()?.timestamp();
    if at > now.saturating_add(MAX_FUTURE_SECS) {
        return None;
    }
    let rl = find_key(&v, "rate_limits")?;
    // 只採主要額度桶（codex 或未標示 limit_id），避免把 premium 等其他桶誤當主額度
    match rl.get("limit_id") {
        None | Some(Value::Null) => {}
        Some(Value::String(id)) if id == "codex" => {}
        _ => return None,
    }
    let windows = parse_log_limits(rl);
    if windows.is_empty() {
        return None;
    }
    Some(TailReading { at, windows })
}

/// sessions/YYYY/MM/DD/rollout-*.jsonl：依年／月／日／檔名倒序，收滿 limit 個就停
fn recent_rollouts(sessions: &Path, limit: usize) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(limit);
    for y in sorted_desc(sessions).into_iter().filter(|p| p.is_dir()) {
        for m in sorted_desc(&y).into_iter().filter(|p| p.is_dir()) {
            for d in sorted_desc(&m).into_iter().filter(|p| p.is_dir()) {
                for f in sorted_desc(&d) {
                    if is_rollout_name(&f) {
                        out.push(f);
                        if out.len() >= limit {
                            return out;
                        }
                    }
                }
            }
        }
    }
    out
}

fn sorted_desc(dir: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<(OsString, PathBuf)> = std::fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| (e.file_name(), e.path()))
        .collect();
    entries.sort_by(|a, b| b.0.cmp(&a.0));
    entries.into_iter().map(|(_, p)| p).collect()
}

fn is_rollout_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("rollout-") && n.ends_with(".jsonl"))
}

fn is_under(base: &Path, path: &Path) -> bool {
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return false;
    }
    let mut b_it = base.components();
    let mut p_it = path.components();
    loop {
        match (b_it.next(), p_it.next()) {
            (None, Some(_)) => return true,
            (None, None) | (Some(_), None) => return false,
            (Some(bc), Some(pc)) => {
                #[cfg(windows)]
                let eq = bc
                    .as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&pc.as_os_str().to_string_lossy());
                #[cfg(not(windows))]
                let eq = bc == pc;
                if !eq {
                    return false;
                }
            }
        }
    }
}

fn find_key<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    match v {
        Value::Object(m) => m.get(key).or_else(|| m.values().find_map(|x| find_key(x, key))),
        Value::Array(a) => a.iter().find_map(|x| find_key(x, key)),
        _ => None,
    }
}

/// 解析本機紀錄（snake_case）
pub fn parse_log_limits(rl: &Value) -> Vec<UsageWindow> {
    let mut out = vec![];
    for key in ["primary", "secondary"] {
        let Some(w) = rl.get(key).filter(|w| w.is_object()) else { continue };
        let (Some(used), Some(mins)) = (
            w.get("used_percent").and_then(Value::as_f64),
            w.get("window_minutes").and_then(Value::as_u64),
        ) else {
            continue;
        };
        out.push(UsageWindow::new(
            WindowLabel::from_minutes(mins, None),
            used,
            w.get("resets_at").and_then(Value::as_i64),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "aitoken-codex-tail-{name}-{}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn limit_line(ts: &str, limit_id: Option<&str>, primary_used: Option<f64>, secondary_used: Option<f64>) -> String {
        let id_part = match limit_id {
            Some(id) => format!(r#""limit_id":"{id}","#),
            None => String::new(),
        };
        let p_part = match primary_used {
            Some(u) => format!(r#"{{"used_percent":{u},"window_minutes":300,"resets_at":1798190000}}"#),
            None => "null".into(),
        };
        let s_part = match secondary_used {
            Some(u) => format!(r#"{{"used_percent":{u},"window_minutes":10080,"resets_at":1798500000}}"#),
            None => "null".into(),
        };
        format!(
            r#"{{"timestamp":"{ts}","payload":{{"type":"token_count","rate_limits":{{{id_part}"primary":{p_part},"secondary":{s_part}}}}}}}"#
        )
    }

    fn ts_epoch(ts: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(ts).unwrap().timestamp()
    }

    #[test]
    fn parses_log_line() {
        let line = r#"{"timestamp":"x","payload":{"type":"token_count","rate_limits":{"limit_id":"codex","primary":{"used_percent":6.0,"window_minutes":300,"resets_at":1793686963},"secondary":{"used_percent":93.0,"window_minutes":10080,"resets_at":1793895360}}}}"#;
        let v: Value = serde_json::from_str(line).unwrap();
        let w = parse_log_limits(find_key(&v, "rate_limits").unwrap());
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].used_percent, 6.0);
    }

    #[test]
    fn read_tail_filters_and_falls_back() {
        let tmp = TempDir::new("filters");
        let now = ts_epoch("2026-12-25T10:10:00Z");

        // 正常一筆
        let f1 = tmp.0.join("rollout-ok.jsonl");
        let l_ok = limit_line("2026-12-25T10:00:00.123Z", Some("codex"), Some(12.0), Some(45.0));
        std::fs::write(&f1, format!("{l_ok}\n")).unwrap();
        let r = read_tail_with_budget(&f1, now, u64::MAX).0.unwrap();
        assert_eq!(r.at, ts_epoch("2026-12-25T10:00:00.123Z"));
        assert_eq!(r.windows.len(), 2);
        assert_eq!(r.windows[0].used_percent, 12.0);
        assert_eq!(r.windows[1].used_percent, 45.0);

        // 最後一筆是 premium 空的 → 取前一筆
        let f2 = tmp.0.join("rollout-premium-empty.jsonl");
        let l_prem_empty = limit_line("2026-12-25T10:01:00Z", Some("premium"), None, None);
        std::fs::write(&f2, format!("{l_ok}\n{l_prem_empty}\n")).unwrap();
        let r = read_tail_with_budget(&f2, now, u64::MAX).0.unwrap();
        assert_eq!(r.windows[0].used_percent, 12.0);

        // 最後一行寫到一半 → 取前一筆
        let f3 = tmp.0.join("rollout-half.jsonl");
        std::fs::write(&f3, format!("{l_ok}\n{{\"timestamp\":\"2026-12-25T10:02:00Z\",\"payload\":{{\"rate_limits\":{{\"limit_id\":\"codex\"" )).unwrap();
        let r = read_tail_with_budget(&f3, now, u64::MAX).0.unwrap();
        assert_eq!(r.windows[0].used_percent, 12.0);

        // 沒有 limit_id 的也收
        let f4 = tmp.0.join("rollout-no-id.jsonl");
        let l_no_id = limit_line("2026-12-25T10:03:00Z", None, Some(22.0), None);
        std::fs::write(&f4, format!("{l_no_id}\n")).unwrap();
        let r = read_tail_with_budget(&f4, now, u64::MAX).0.unwrap();
        assert_eq!(r.windows.len(), 1);
        assert_eq!(r.windows[0].used_percent, 22.0);

        // 其他 limit_id 有數字也不收
        let f5 = tmp.0.join("rollout-other-id.jsonl");
        let l_other = limit_line("2026-12-25T10:04:00Z", Some("gpt-pro"), Some(88.0), Some(99.0));
        std::fs::write(&f5, format!("{l_other}\n")).unwrap();
        assert!(read_tail_with_budget(&f5, now, u64::MAX).0.is_none());

        // timestamp 比現在晚 60 秒以上跳過，60 秒以內收
        let f6 = tmp.0.join("rollout-future.jsonl");
        let l_future_ok = limit_line("2026-12-25T10:11:00Z", Some("codex"), Some(33.0), None);
        let l_future_too_far = limit_line("2026-12-25T10:11:01Z", Some("codex"), Some(99.0), None);
        std::fs::write(&f6, format!("{l_future_ok}\n{l_future_too_far}\n")).unwrap();
        let r = read_tail_with_budget(&f6, now, u64::MAX).0.unwrap();
        assert_eq!(r.windows[0].used_percent, 33.0);
    }

    #[test]
    fn read_tail_expands_for_utf8_and_caps_at_1mb() {
        let tmp = TempDir::new("expand");
        let now = ts_epoch("2026-12-25T10:10:00Z");
        let l_ok = limit_line("2026-12-25T10:00:00Z", Some("codex"), Some(17.0), Some(51.0));

        // 額度那行後面接 100 KB 的中文內容 → 擴大到 256 KB 找得到，且不會因切在多字節中文字中間而失敗
        let f_100k = tmp.0.join("rollout-100k-zh.jsonl");
        let zh_line = format!("{{\"msg\":\"{}\"}}\n", "中文測試內容".repeat(50));
        let mut content = format!("{l_ok}\n");
        while content.len() < 110 * 1024 {
            content.push_str(&zh_line);
        }
        std::fs::write(&f_100k, content.as_bytes()).unwrap();
        let r = read_tail_with_budget(&f_100k, now, u64::MAX).0.unwrap();
        assert_eq!(r.windows[0].used_percent, 17.0);

        // 額度那行後面接 2 MB → 超過 1 MB 上限，回 None
        let f_2m = tmp.0.join("rollout-2m.jsonl");
        let mut file = File::create(&f_2m).unwrap();
        writeln!(file, "{l_ok}").unwrap();
        let filler = format!("{{\"msg\":\"{}\"}}\n", "x".repeat(4096));
        let mut written = 0usize;
        while written < 2 * 1024 * 1024 {
            file.write_all(filler.as_bytes()).unwrap();
            written += filler.len();
        }
        file.flush().unwrap();
        assert!(read_tail_with_budget(&f_2m, now, u64::MAX).0.is_none());
    }

    #[test]
    fn read_tail_50mb_sparse_file_is_fast() {
        let tmp = TempDir::new("sparse50m");
        let now = ts_epoch("2026-12-25T10:10:00Z");
        let path = tmp.0.join("rollout-50m.jsonl");
        let mut file = File::create(&path).unwrap();
        file.set_len(50 * 1024 * 1024).unwrap();
        file.seek(SeekFrom::End(0)).unwrap();
        let l_ok = limit_line("2026-12-25T10:05:00Z", Some("codex"), Some(42.0), Some(77.0));
        // 前面補換行，模擬真實 JSONL 檔尾完整一行
        write!(file, "\n{l_ok}\n").unwrap();
        file.flush().unwrap();

        let t0 = Instant::now();
        let r = read_tail_with_budget(&path, now, u64::MAX).0.unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(r.windows[0].used_percent, 42.0);
        assert!(elapsed < Duration::from_millis(100), "50 MB tail read took {:?}", elapsed);
    }

    #[test]
    fn latest_prefers_newer_data_timestamp_over_newer_filename() {
        let tmp = TempDir::new("latest");
        let now = ts_epoch("2026-12-25T10:10:00Z");
        let old_dir = tmp.0.join("2026").join("12").join("20");
        let new_dir = tmp.0.join("2026").join("12").join("25");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::create_dir_all(&new_dir).unwrap();

        // 檔名較舊、資料時間較新
        let f_old_name = old_dir.join("rollout-2026-12-20T01-00-00.jsonl");
        std::fs::write(
            &f_old_name,
            format!("{}\n", limit_line("2026-12-25T10:08:00Z", Some("codex"), Some(61.0), None)),
        )
        .unwrap();

        // 檔名較新、資料時間較舊
        let f_new_name = new_dir.join("rollout-2026-12-25T09-00-00.jsonl");
        std::fs::write(
            &f_new_name,
            format!("{}\n", limit_line("2026-12-25T10:02:00Z", Some("codex"), Some(15.0), None)),
        )
        .unwrap();

        let r = latest_at(&tmp.0, now).unwrap();
        assert_eq!(r.at, ts_epoch("2026-12-25T10:08:00Z"));
        assert_eq!(r.windows[0].used_percent, 61.0);
    }

    #[test]
    fn tails_lifecycle_scan_poll_idle_and_missing() {
        let tmp = TempDir::new("tails");
        let day = tmp.0.join("2026").join("12").join("20");
        std::fs::create_dir_all(&day).unwrap();
        let f_old = day.join("rollout-old.jsonl");
        let t0 = ts_epoch("2026-12-25T10:00:00Z");
        std::fs::write(
            &f_old,
            format!("{}\n", limit_line("2026-12-25T09:50:00Z", Some("codex"), Some(10.0), None)),
        )
        .unwrap();

        let mut tails = Tails::new(tmp.0.clone());

        // add 忽略非 rollout 檔與 sessions 外的檔
        tails.add(&day.join("notes.jsonl"), t0);
        tails.add(&std::env::temp_dir().join("rollout-outside.jsonl"), t0);
        assert!(!tails.is_active());

        // 第一次 scan 只記長度、不放進清單
        tails.scan(t0);
        assert!(!tails.is_active());
        assert!(tails.poll(t0).is_none());

        // 舊檔被接續寫入後再 scan → poll 得到新數字
        let mut f = OpenOptions::new().append(true).open(&f_old).unwrap();
        writeln!(f, "{}", limit_line("2026-12-25T10:00:00Z", Some("codex"), Some(25.0), None)).unwrap();
        f.flush().unwrap();
        drop(f);

        tails.scan(t0 + 5);
        assert!(tails.is_active());
        let r1 = tails.poll(t0 + 5).unwrap();
        assert_eq!(r1.windows[0].used_percent, 25.0);

        // 沒變時 poll 回 None
        assert!(tails.poll(t0 + 10).is_none());

        // 同一筆不重複回傳（就算附加了其他文字讓檔長變了，最後一筆額度時間未變也不重送）
        let mut f = OpenOptions::new().append(true).open(&f_old).unwrap();
        writeln!(f, r#"{{"type":"note","text":"still same"}}"#).unwrap();
        f.flush().unwrap();
        drop(f);
        assert!(tails.poll(t0 + 15).is_none());

        // 599 秒還在清單、600 秒移出（最後變動時間為 t0 + 15）
        assert!(tails.poll(t0 + 15 + 599).is_none());
        assert!(tails.is_active());
        assert!(tails.poll(t0 + 15 + 600).is_none());
        assert!(!tails.is_active());

        // 檔案被刪掉：poll 不 panic 且移出清單
        tails.add(&f_old, t0 + 700);
        assert!(tails.is_active());
        std::fs::remove_file(&f_old).unwrap();
        assert!(tails.poll(t0 + 705).is_none());
        assert!(!tails.is_active());
    }

    #[test]
    fn tails_sees_growth_while_writer_keeps_file_open() {
        let tmp = TempDir::new("open-writer");
        let day = tmp.0.join("2026").join("12").join("25");
        std::fs::create_dir_all(&day).unwrap();
        let path = day.join("rollout-live.jsonl");
        let t0 = ts_epoch("2026-12-25T10:00:00Z");

        // 寫入端開著檔不關，持續寫入並 flush
        let mut writer = OpenOptions::new().create(true).write(true).truncate(true).open(&path).unwrap();
        writeln!(writer, "{}", limit_line("2026-12-25T10:00:00Z", Some("codex"), Some(30.0), None)).unwrap();
        writer.flush().unwrap();

        let mut tails = Tails::new(tmp.0.clone());
        tails.add(&path, t0);
        let r1 = tails.poll(t0).unwrap();
        assert_eq!(r1.windows[0].used_percent, 30.0);

        // 寫入端不關檔直接附加下一筆並 flush
        writeln!(writer, "{}", limit_line("2026-12-25T10:00:30Z", Some("codex"), Some(35.0), None)).unwrap();
        writer.flush().unwrap();

        let r2 = tails.poll(t0 + 30).unwrap();
        assert_eq!(r2.windows[0].used_percent, 35.0);

        // 檔被截短重寫（仍不關檔）→ 當成有變，重讀
        writer.set_len(0).unwrap();
        writer.seek(SeekFrom::Start(0)).unwrap();
        writeln!(writer, "{}", limit_line("2026-12-25T10:01:00Z", Some("codex"), Some(5.0), None)).unwrap();
        writer.flush().unwrap();

        let r3 = tails.poll(t0 + 60).unwrap();
        assert_eq!(r3.windows[0].used_percent, 5.0);
        drop(writer);
    }
}
