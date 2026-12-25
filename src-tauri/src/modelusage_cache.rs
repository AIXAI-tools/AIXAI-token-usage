//! 模型用量的增量掃描（約定 quota-plan.md 第 4 節，TASK-041）。
//! 每個對話紀錄檔記住「讀到哪裡」和已解析的用量，之後只讀新增的部分；沒變動的檔完全不讀。
//! 記錄存在本機 model-usage-cache.json，重開程式也不用整份重讀。
//! 只存時間、模型家族、token 數與去重鍵的雜湊，不存對話內容、訊息編號或專案內容。
use crate::modelusage::{parse_line, usage_of, Entry};
use crate::plan_types::ModelUsage;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Instant, UNIX_EPOCH};

/// 解析規則（取哪些欄位、家族怎麼分）改變時加 1，舊快取會作廢重讀。權重改價不用改：加權值每次重算
const VERSION: u32 = 1;
/// 續讀前核對「上次讀到的位置」前面這麼多位元組，不一樣就代表檔案被改寫過
const MARK_BYTES: u64 = 256;
const SCAN_EVERY: i64 = 30 * 60;

/// （時間, 去重鍵的雜湊；0＝沒有鍵, 家族, input, output, cache_read, cache_write）
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Row(i64, u64, String, u64, u64, u64, u64);

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
struct FileState {
    len: u64,
    mtime: u64,
    /// 已讀到的位置，一定停在換行之後
    offset: u64,
    /// offset 前面一小段內容的雜湊
    mark: u64,
    rows: Vec<Row>,
    /// 檔尾還沒換行的那一行；下次會從 offset 重讀，所以分開放
    tail: Option<Row>,
}

#[derive(Serialize, Deserialize, Default)]
struct Store {
    version: u32,
    files: HashMap<String, FileState>,
}

#[derive(Debug, Default)]
pub struct Scan {
    pub rows: Vec<(i64, ModelUsage)>,
    /// 跟上次的記錄比，有沒有任何檔案新增、變動或過期
    pub changed: bool,
    pub files: usize,
    pub files_read: usize,
    pub bytes_read: u64,
}

fn hash(bytes: &[u8]) -> u64 {
    let d = Sha256::digest(bytes);
    u64::from_le_bytes(d[..8].try_into().unwrap_or_default())
}

fn to_row(e: Entry) -> Row {
    let key = e.key.map_or(0, |k| hash(k.as_bytes()).max(1));
    Row(e.time, key, e.family.to_string(), e.input, e.output, e.cache_read, e.cache_write)
}

/// 指到同一處的資料夾只留一個（分頁帳號的 projects 是連到同一份的 junction，重複掃會重複計算）
pub fn unique_dirs(dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    dirs.into_iter().filter(|d| seen.insert(fs::canonicalize(d).unwrap_or_else(|_| d.clone()))).collect()
}

/// 依資料夾順序列出修改時間 ≥ since 的 .jsonl：（路徑, 大小, 修改時間 ns）
fn list(dir: &Path, since: i64, out: &mut Vec<(PathBuf, u64, u64)>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let p = entry.path();
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() || (kind.is_symlink() && p.is_dir()) {
            list(&p, since, out);
            continue;
        }
        if p.extension().and_then(|x| x.to_str()) != Some("jsonl") { continue; }
        // 不用 entry.metadata()：Windows 的目錄資訊會慢半拍，正在寫的檔大小不準
        let Ok(meta) = fs::metadata(&p) else { continue };
        let Some(modified) = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()) else { continue };
        if modified.as_secs() < since.max(0) as u64 { continue; }
        out.push((p, meta.len(), modified.as_nanos() as u64));
    }
}

fn mark_at(f: &mut File, offset: u64) -> Option<u64> {
    let n = offset.min(MARK_BYTES);
    f.seek(SeekFrom::Start(offset - n)).ok()?;
    let mut buf = vec![0; n as usize];
    f.read_exact(&mut buf).ok()?;
    Some(hash(&buf))
}

/// 從上次的位置讀到 len 為止；上次的記錄對不上（檔案變小、被改寫）就從頭讀。
/// 打不開檔案回 None，由呼叫端沿用舊記錄、下次再試
fn read_file(path: &Path, len: u64, mtime: u64, prev: Option<&FileState>, bytes_read: &mut u64) -> Option<FileState> {
    let mut f = File::open(path).ok()?;
    let mut st = prev
        .filter(|s| s.offset <= len && mark_at(&mut f, s.offset) == Some(s.mark))
        .cloned()
        .unwrap_or_default();
    st.tail = None;
    f.seek(SeekFrom::Start(st.offset)).ok()?;
    let mut seen: HashSet<u64> = st.rows.iter().map(|r| r.1).collect();
    let mut rd = BufReader::with_capacity(256 * 1024, (&mut f).take(len - st.offset));
    let mut line = Vec::new();
    let mut complete = true;
    loop {
        line.clear();
        match rd.read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(n) => *bytes_read += n as u64,
            Err(_) => { complete = false; break }
        }
        let row = parse_line(&line).map(to_row);
        if line.last() != Some(&b'\n') {
            st.tail = row;
            break;
        }
        st.offset += line.len() as u64;
        // 同一則回應會記好幾行，鍵相同的只留第一筆
        if let Some(r) = row.filter(|r| r.1 == 0 || seen.insert(r.1)) { st.rows.push(r); }
    }
    drop(rd);
    st.mark = mark_at(&mut f, st.offset)?;
    // 沒讀完：大小記成讀到的位置，下次一定會再讀
    st.len = if complete { len } else { st.offset };
    st.mtime = mtime;
    Some(st)
}

fn load(path: &Path) -> Store {
    fs::read(path).ok()
        .and_then(|b| serde_json::from_slice::<Store>(&b).ok())
        .filter(|s| s.version == VERSION)
        .unwrap_or_default()
}

fn save(path: &Path, store: &Store) -> std::io::Result<()> {
    crate::atomic::write(path, &serde_json::to_vec(store)?)
}

/// 跨檔去重（續接對話會把舊回應抄進新檔），順序照 order，先出現的算
fn merge<'a>(files: impl Iterator<Item = &'a FileState>) -> Vec<(i64, ModelUsage)> {
    let mut seen = HashSet::new();
    files
        .flat_map(|s| s.rows.iter().chain(&s.tail))
        .filter(|r| r.1 == 0 || seen.insert(r.1))
        .map(|r| (r.0, usage_of(&r.2, r.3, r.4, r.5, r.6)))
        .collect()
}

/// 掃描 dirs 裡修改時間 ≥ since 的 .jsonl，結果和整份重讀相同
pub fn scan(store_path: &Path, dirs: &[PathBuf], since: i64) -> Scan {
    scan_with_old(store_path, dirs, since, load(store_path))
}

fn scan_with_old(store_path: &Path, dirs: &[PathBuf], since: i64, store: Store) -> Scan {
    let mut old = store.files;
    let mut found = Vec::new();
    for d in dirs { list(d, since, &mut found); }
    let mut out = Scan { files: found.len(), ..Default::default() };
    let mut order = Vec::with_capacity(found.len());
    let mut files = HashMap::with_capacity(found.len());
    for (path, len, mtime) in found {
        let name = path.to_string_lossy().into_owned();
        let prev = old.remove(&name);
        let state = match prev {
            Some(s) if s.len == len && s.mtime == mtime => Some(s),
            prev => {
                out.changed = true;
                out.files_read += 1;
                read_file(&path, len, mtime, prev.as_ref(), &mut out.bytes_read).or(prev)
            }
        };
        if let Some(s) = state {
            order.push(name.clone());
            files.insert(name, s);
        }
    }
    out.changed |= !old.is_empty();
    out.rows = merge(order.iter().filter_map(|n| files.get(n)));
    if out.changed {
        if let Err(e) = save(store_path, &Store { version: VERSION, files }) {
            crate::applog::log(&format!("model usage cache save failed: {}", e.kind()));
        }
    }
    out
}

// ---------- 給 planview 用：目前的結果與背景更新 ----------

#[derive(Default)]
struct Live {
    loaded: bool,
    scanned_at: i64,
    rows: Vec<(i64, ModelUsage)>,
    /// 啟動時 with_rows() 先讀到的快取，給第一次背景掃描沿用，用完即放掉
    pending_store: Option<Store>,
}
static LIVE: Mutex<Option<Live>> = Mutex::new(None);

fn with_live<T>(f: impl FnOnce(&mut Live) -> T) -> T {
    let mut g = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(Live::default))
}

fn store_path() -> Option<PathBuf> {
    crate::config::local_dir().map(|d| d.join("model-usage-cache.json"))
}

/// 用目前已知的用量計算，不掃描、不等待；程式剛啟動時先用上次存的記錄
pub fn with_rows<T>(f: impl FnOnce(&[(i64, ModelUsage)]) -> T) -> T {
    with_live(|l| {
        if !l.loaded {
            l.loaded = true;
            if let Some(p) = store_path() {
                let store = load(&p);
                let mut names: Vec<_> = store.files.keys().collect();
                names.sort();
                l.rows = merge(names.into_iter().map(|n| &store.files[n]));
                l.pending_store = Some(store);
            }
        }
        f(&l.rows)
    })
}

/// 距離上次掃描滿 30 分鐘就在背景掃一次；數字有變才呼叫 changed 重算畫面
pub fn refresh_in_background(dirs: Vec<PathBuf>, since: i64, now: i64, changed: impl FnOnce() + Send + 'static) {
    let (due, initial_store) = with_live(|l| {
        let due = now - l.scanned_at >= SCAN_EVERY;
        if due {
            l.scanned_at = now; // 先記時間，掃描期間不會再開第二個
            (true, l.pending_store.take())
        } else {
            (false, None)
        }
    });
    let (true, Some(path)) = (due, store_path()) else { return };
    std::thread::spawn(move || {
        let t = Instant::now();
        let s = match initial_store {
            Some(store) => scan_with_old(&path, &dirs, since, store),
            None => scan(&path, &dirs, since),
        };
        crate::applog::log(&format!(
            "model usage scan rows={} files={} read={} bytes={} ms={}",
            s.rows.len(), s.files, s.files_read, s.bytes_read, t.elapsed().as_millis()
        ));
        let differs = with_live(|l| {
            l.loaded = true;
            let differs = l.rows != s.rows;
            l.rows = s.rows;
            differs
        });
        if differs { changed(); }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!("aitoken-mucache-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(p.join("projects")).unwrap();
            Self(p)
        }
        fn dirs(&self) -> Vec<PathBuf> { vec![self.0.join("projects")] }
        fn store(&self) -> PathBuf { self.0.join("cache.json") }
        fn file(&self, n: &str) -> PathBuf { self.0.join("projects").join(n) }
        fn scan(&self) -> Scan { scan(&self.store(), &self.dirs(), 0) }
        /// 不用快取、從頭讀，當作正確答案
        fn full(&self) -> Vec<(i64, ModelUsage)> {
            let p = self.0.join("full.json");
            let _ = fs::remove_file(&p);
            scan(&p, &self.dirs(), 0).rows
        }
    }
    impl Drop for Tmp { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }

    fn line(id: u32, output: u64) -> String {
        format!("{{\"timestamp\":\"2026-11-14T06:20:03.123Z\",\"requestId\":\"req_{id}\",\"message\":{{\"id\":\"msg_{id}\",\"model\":\"claude-opus-5-5\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":{output}}},\"content\":[\"PRIVATE\"]}}}}\n")
    }
    fn append(p: &Path, s: &str) { fs::OpenOptions::new().append(true).open(p).unwrap().write_all(s.as_bytes()).unwrap(); }
    fn outputs(s: &Scan) -> Vec<u64> { s.rows.iter().map(|(_, u)| u.output).collect() }

    #[test]
    fn unchanged_files_are_not_read_and_appends_read_only_new_bytes() {
        let t = Tmp::new("append");
        fs::write(t.file("a.jsonl"), line(1, 10) + &line(1, 10) + &line(2, 20)).unwrap();
        fs::write(t.file("b.jsonl"), line(3, 30)).unwrap();
        let first = t.scan();
        assert_eq!((outputs(&first), first.files_read, first.changed), (vec![10, 20, 30], 2, true));
        let again = t.scan();
        assert_eq!((again.bytes_read, again.files_read, again.changed), (0, 0, false));
        assert_eq!(again.rows, first.rows);
        // 新增一筆新的，加一筆上次就看過的（同一則回應的後續區塊）
        let added = line(2, 20) + &line(4, 40);
        append(&t.file("a.jsonl"), &added);
        let more = t.scan();
        assert_eq!((outputs(&more), more.bytes_read, more.files_read), (vec![10, 20, 40, 30], added.len() as u64, 1));
        assert_eq!(more.rows, t.full());
    }

    #[test]
    fn half_written_last_line_is_counted_once_when_finished() {
        let t = Tmp::new("half");
        let (l1, l2) = (line(1, 10), line(2, 20));
        fs::write(t.file("a.jsonl"), format!("{l1}{}", &l2[..40])).unwrap();
        assert_eq!(outputs(&t.scan()), vec![10]);
        append(&t.file("a.jsonl"), l2[40..].trim_end()); // 內容完整但還沒換行
        assert_eq!(outputs(&t.scan()), vec![10, 20]);
        append(&t.file("a.jsonl"), &format!("\n{}", line(3, 30)));
        assert_eq!(outputs(&t.scan()), vec![10, 20, 30]);
        assert_eq!(t.scan().rows, t.full());
    }

    #[test]
    fn truncated_or_rewritten_files_are_read_again() {
        let t = Tmp::new("rewrite");
        fs::write(t.file("a.jsonl"), line(1, 10) + &line(2, 20)).unwrap();
        t.scan();
        fs::write(t.file("a.jsonl"), line(5, 50)).unwrap(); // 變小
        assert_eq!(outputs(&t.scan()), vec![50]);
        fs::write(t.file("a.jsonl"), line(6, 60) + &line(7, 70) + &line(8, 80)).unwrap(); // 變大但前面不同
        assert_eq!(outputs(&t.scan()), vec![60, 70, 80]);
        fs::remove_file(t.file("a.jsonl")).unwrap();
        let gone = t.scan();
        assert!(gone.rows.is_empty() && gone.changed);
    }

    #[test]
    fn same_response_in_two_files_counts_once_even_if_one_grows_later() {
        let t = Tmp::new("cross");
        fs::write(t.file("a.jsonl"), line(1, 10)).unwrap();
        fs::write(t.file("b.jsonl"), line(1, 10) + &line(2, 20)).unwrap();
        assert_eq!(outputs(&t.scan()), vec![10, 20]);
        append(&t.file("a.jsonl"), &line(2, 20));
        let s = t.scan();
        assert_eq!(outputs(&s), vec![10, 20]);
        assert_eq!(s.rows, t.full());
        // a 不見了：b 裡原本被當成重複的那筆要補回來
        fs::remove_file(t.file("a.jsonl")).unwrap();
        assert_eq!(outputs(&t.scan()), vec![10, 20]);
    }

    #[test]
    fn bad_lines_old_files_and_broken_cache() {
        let t = Tmp::new("bad");
        fs::create_dir_all(t.file("nested")).unwrap();
        let mut bytes = b"{broken \"usage\"\n\xff\xfe \"usage\"\n".to_vec();
        bytes.extend(b"{\"timestamp\":\"2026-11-14T06:20:03Z\",\"message\":{\"model\":\"<synthetic>\",\"usage\":{}}}\n");
        bytes.extend(line(1, 10).bytes());
        fs::write(t.file("nested/a.jsonl"), bytes).unwrap();
        fs::write(t.file("nested/a.txt"), line(9, 90)).unwrap();
        assert_eq!(outputs(&t.scan()), vec![10]);
        assert!(scan(&t.store(), &t.dirs(), i64::MAX).rows.is_empty()); // 全部太舊
        for broken in ["{", "{\"version\":999,\"files\":{}}"] {
            fs::write(t.store(), broken).unwrap();
            let s = t.scan();
            assert_eq!((outputs(&s), s.files_read), (vec![10], 1));
        }
        assert!(!t.store().with_extension("json.tmp").exists());
    }

    #[test]
    fn cache_file_has_no_content_or_message_ids() {
        let t = Tmp::new("privacy");
        fs::write(t.file("a.jsonl"), line(1, 10)).unwrap();
        t.scan();
        let text = fs::read_to_string(t.store()).unwrap();
        assert!(["PRIVATE", "msg_1", "req_1"].iter().all(|s| !text.contains(s)));
    }

    #[cfg(windows)]
    #[test]
    fn junction_to_the_same_folder_is_scanned_once() {
        let t = Tmp::new("junction");
        fs::write(t.file("a.jsonl"), line(1, 10)).unwrap();
        let (real, link) = (t.0.join("projects"), t.0.join("link"));
        let ok = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(&real)
            .stdout(std::process::Stdio::null()).status().unwrap().success();
        assert!(ok);
        assert_eq!(unique_dirs(vec![real.clone(), link.clone(), t.0.join("missing")]), vec![real, t.0.join("missing")]);
        fs::remove_dir(link).unwrap(); // 先拆連結，清理時才不會碰到原資料夾
    }
}
