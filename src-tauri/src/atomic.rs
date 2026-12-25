//! 原子寫檔：先寫同資料夾的暫存檔再改名，讀的人只會看到舊的或新的完整內容（TASK-044）
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

static SEQ: AtomicU32 = AtomicU32::new(0);

/// 失敗時舊檔保持原樣。暫存檔名含程序編號與流水號，同時寫不會互撞
pub fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut name = path.file_name().ok_or(std::io::ErrorKind::InvalidInput)?.to_os_string();
    name.push(format!(".{}-{}.tmp", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    let tmp = path.with_file_name(name);
    let result = std::fs::write(&tmp, bytes).and_then(|_| replace(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// 別的程式（防毒、備份、同時在讀）短暫佔用時稍等再試
fn replace(tmp: &Path, path: &Path) -> std::io::Result<()> {
    let mut last = Ok(());
    for _ in 0..10 {
        last = std::fs::rename(tmp, path);
        if last.is_ok() || path.is_dir() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    last
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_whole_file_and_leaves_no_temp() {
        let dir = std::env::temp_dir().join(format!("aitoken-atomic-{}-{}", std::process::id(), crate::model::now_epoch()));
        let path = dir.join("new").join("a.json"); // 資料夾不存在會建立
        write(&path, b"old").unwrap();
        write(&path, b"new").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        // 四條執行緒同時寫：結果一定是其中一份完整內容
        std::thread::scope(|s| {
            for i in 0..4u8 {
                let path = &path;
                s.spawn(move || (0..20).for_each(|_| write(path, &vec![b'a' + i; 50_000]).unwrap()));
            }
        });
        let got = std::fs::read(&path).unwrap();
        assert!(got.len() == 50_000 && got.iter().all(|b| *b == got[0]));
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        // 目的地是資料夾 → 失敗，不留暫存檔
        assert!(write(path.parent().unwrap(), b"x").is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    }
}
