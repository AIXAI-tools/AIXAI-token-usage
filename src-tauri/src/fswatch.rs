//! 跨執行緒資料夾監看模組：以 Windows ReadDirectoryChangesW + OVERLAPPED 事件驅動，無變動時 0 次喚醒。

use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::Duration;

#[cfg(windows)]
const BUFFER_BYTES: usize = 64 * 1024;
const COALESCE_QUIET: Duration = Duration::from_millis(150);
const COALESCE_MAX: Duration = Duration::from_millis(500);
const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(30),
];
const RETRY_MAX_DELAY: Duration = Duration::from_secs(10 * 60);
const POLL_FALLBACK: Duration = Duration::from_secs(30);

/// 要監看的資料夾
pub struct Root {
    pub id: &'static str,
    pub path: PathBuf,
    pub recursive: bool,
    /// 只通知這些檔（在來源就濾掉，例如忽略 .tmp）
    pub accept: fn(&Path) -> bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsEvent {
    /// 檔案新增、改名完成、或內容變動（完整路徑）。刪除不通知
    Changed { root: &'static str, path: PathBuf },
    /// 可能漏掉變動，要整個資料夾重讀：剛開始監看、緩衝區滿、資料夾消失後又回來
    Rescan { root: &'static str },
}

/// 丟掉就停止全部監看，等執行緒都結束才返回
pub struct Handle {
    // 不讀它，只靠它被丟掉時停止監看
    #[cfg(windows)]
    _inner: win::HandleInner,
}

#[derive(Clone, Copy)]
#[cfg_attr(not(windows), allow(dead_code))]
struct Timing {
    coalesce_quiet: Duration,
    coalesce_max: Duration,
    retry_delays: [Duration; 3],
    retry_max_delay: Duration,
    poll_fallback: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            coalesce_quiet: COALESCE_QUIET,
            coalesce_max: COALESCE_MAX,
            retry_delays: RETRY_DELAYS,
            retry_max_delay: RETRY_MAX_DELAY,
            poll_fallback: POLL_FALLBACK,
        }
    }
}

pub fn start(roots: Vec<Root>, tx: Sender<FsEvent>) -> Handle {
    start_with(roots, tx, Timing::default())
}

#[cfg(windows)]
fn start_with(roots: Vec<Root>, tx: Sender<FsEvent>, timing: Timing) -> Handle {
    Handle {
        _inner: win::start_with(roots, tx, timing),
    }
}

#[cfg(not(windows))]
fn start_with(_roots: Vec<Root>, _tx: Sender<FsEvent>, _timing: Timing) -> Handle {
    Handle {}
}

#[cfg(windows)]
mod win {
    use super::{FsEvent, Root, Timing, BUFFER_BYTES};
    use std::collections::HashSet;
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};
    use std::ptr;
    use std::sync::mpsc::Sender;
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_INVALID_FUNCTION, ERROR_IO_PENDING,
        ERROR_NOTIFY_ENUM_DIR, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, ReadDirectoryChangesW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED,
        FILE_ACTION_RENAMED_NEW_NAME, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED,
        FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
        FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_EXISTING,
    };
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Threading::{
        CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject, INFINITE,
    };

    const NOTIFY_FILTER: u32 =
        FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_SIZE;
    const WAIT_STOP: u32 = WAIT_OBJECT_0;
    const WAIT_IO: u32 = WAIT_OBJECT_0 + 1;
    // FILE_NOTIFY_INFORMATION 標頭固定 12 位元組：NextEntryOffset(4) + Action(4) + FileNameLength(4)
    const NOTIFY_HEADER_BYTES: usize = 12;

    struct OwnedHandle(HANDLE);

    // SAFETY: Win32 核心物件代號屬於行程全域，跨執行緒傳遞有效。
    unsafe impl Send for OwnedHandle {}
    // SAFETY: 只有停止事件會透過 Arc 共用，SetEvent 與 Wait* 皆為執行緒安全；CloseHandle 只在最後一份 Drop 時呼叫。
    unsafe impl Sync for OwnedHandle {}

    impl OwnedHandle {
        fn raw(&self) -> HANDLE {
            self.0
        }
    }

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                // SAFETY: 代號由 OwnedHandle 擁有，Drop 時已無其他使用者，關閉不會重複釋放。
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    pub(super) struct HandleInner {
        stop_event: Option<Arc<OwnedHandle>>,
        threads: Vec<JoinHandle<()>>,
    }

    impl Drop for HandleInner {
        fn drop(&mut self) {
            if let Some(stop) = &self.stop_event {
                // SAFETY: stop_event 尚未釋放，喚醒所有等待中的監看執行緒。
                unsafe {
                    SetEvent(stop.raw());
                }
            }
            for th in self.threads.drain(..) {
                let _ = th.join();
            }
        }
    }

    /// 單一資料夾的監看階段：確保任何離開路徑都依序完成 CancelIoEx → GetOverlappedResult(bWait=TRUE) → 釋放緩衝區與 OVERLAPPED → 關代號。
    struct WatchSession {
        // 欄位依宣告順序釋放：Drop::drop 先等核心取消完畢，接著釋放 buf 與 overlapped，最後關 io_event 與 dir。
        buf: Vec<u32>,
        overlapped: Box<OVERLAPPED>,
        io_event: OwnedHandle,
        dir: OwnedHandle,
        pending: bool,
        recursive: bool,
    }

    impl WatchSession {
        fn open(path: &Path, recursive: bool) -> Result<Self, u32> {
            let dir = open_dir(path)?;
            let io_event = create_manual_event()?;
            // SAFETY: OVERLAPPED 為純 C 結構，全零初始化合法。
            let mut overlapped = Box::new(unsafe { std::mem::zeroed::<OVERLAPPED>() });
            overlapped.hEvent = io_event.raw();
            Ok(Self {
                // 使用 Vec<u32> 保證 4 位元組對齊，符合 ReadDirectoryChangesW 要求。
                buf: vec![0u32; BUFFER_BYTES / std::mem::size_of::<u32>()],
                overlapped,
                io_event,
                dir,
                pending: false,
                recursive,
            })
        }

        fn issue_read(&mut self) -> Result<(), u32> {
            // SAFETY: io_event 有效且目前無進行中的非同步讀取，重設為未觸發以迎接下一次 I/O。
            unsafe {
                ResetEvent(self.io_event.raw());
                *self.overlapped = std::mem::zeroed();
            }
            self.overlapped.hEvent = self.io_event.raw();

            let buf_bytes = (self.buf.len() * std::mem::size_of::<u32>()) as u32;
            // SAFETY: dir、buf、overlapped 在整個非同步期間存活，buf 已 4 位元組對齊且長度正確；
            // overlapped 放在 Box 中位址固定，結束前一定會透過 complete_read 或 Drop::cancel_pending 等核心完成。
            let ok = unsafe {
                ReadDirectoryChangesW(
                    self.dir.raw(),
                    self.buf.as_mut_ptr().cast(),
                    buf_bytes,
                    if self.recursive { 1 } else { 0 },
                    NOTIFY_FILTER,
                    ptr::null_mut(),
                    &mut *self.overlapped,
                    None,
                )
            };
            if ok != 0 {
                self.pending = true;
                return Ok(());
            }
            // SAFETY: GetLastError 無前置條件，立即讀取剛失敗的 Win32 錯誤碼。
            let err = unsafe { GetLastError() };
            if err == ERROR_IO_PENDING {
                self.pending = true;
                Ok(())
            } else {
                self.pending = false;
                Err(err)
            }
        }

        fn complete_read(&mut self) -> Result<u32, u32> {
            let mut transferred = 0u32;
            // SAFETY: io_event 已觸發，呼叫 GetOverlappedResult(bWait=1) 確認核心已完成並取得寫入位元組數。
            let ok = unsafe {
                GetOverlappedResult(self.dir.raw(), &*self.overlapped, &mut transferred, 1)
            };
            self.pending = false;
            if ok != 0 {
                Ok(transferred)
            } else {
                // SAFETY: GetLastError 無前置條件，立即讀取剛失敗的 Win32 錯誤碼。
                Err(unsafe { GetLastError() })
            }
        }

        fn cancel_pending(&mut self) {
            if !self.pending {
                return;
            }
            let mut transferred = 0u32;
            // SAFETY: dir、overlapped、buf 均尚未釋放；先 CancelIoEx 再以 bWait=1 等核心完全脫離緩衝區。
            unsafe {
                CancelIoEx(self.dir.raw(), &*self.overlapped);
                let _ = GetOverlappedResult(self.dir.raw(), &*self.overlapped, &mut transferred, 1);
            }
            self.pending = false;
        }
    }

    impl Drop for WatchSession {
        fn drop(&mut self) {
            self.cancel_pending();
        }
    }

    enum SessionExit {
        Stop,
        Retry,
        FallbackPoll,
    }

    pub(super) fn start_with(roots: Vec<Root>, tx: Sender<FsEvent>, timing: Timing) -> HandleInner {
        if roots.is_empty() {
            return HandleInner {
                stop_event: None,
                threads: Vec::new(),
            };
        }
        let Ok(stop) = create_manual_event() else {
            return HandleInner {
                stop_event: None,
                threads: Vec::new(),
            };
        };
        let stop = Arc::new(stop);
        let mut threads = Vec::with_capacity(roots.len());
        for root in roots {
            let stop_ref = Arc::clone(&stop);
            let tx_ref = tx.clone();
            let name = format!("fswatch-{}", root.id);
            if let Ok(jh) = thread::Builder::new()
                .name(name)
                .spawn(move || watch_root(root, tx_ref, stop_ref, timing))
            {
                threads.push(jh);
            }
        }
        HandleInner {
            stop_event: Some(stop),
            threads,
        }
    }

    fn create_manual_event() -> Result<OwnedHandle, u32> {
        // SAFETY: 參數皆為空指標或純值，建立手動重設、初始未觸發的匿名事件。
        let h = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if h.is_null() {
            // SAFETY: GetLastError 無前置條件，立即讀取剛失敗的 Win32 錯誤碼。
            Err(unsafe { GetLastError() })
        } else {
            Ok(OwnedHandle(h))
        }
    }

    fn open_dir(path: &Path) -> Result<OwnedHandle, u32> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: wide 以 NUL 結尾，其餘指標為空；只以目錄列舉與非同步旗標開啟。
        let h = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            // SAFETY: GetLastError 無前置條件，立即讀取剛失敗的 Win32 錯誤碼。
            Err(unsafe { GetLastError() })
        } else {
            Ok(OwnedHandle(h))
        }
    }

    fn watch_root(root: Root, tx: Sender<FsEvent>, stop: Arc<OwnedHandle>, timing: Timing) {
        let mut retry_attempt = 0usize;
        loop {
            if is_stopped(&stop) {
                return;
            }
            match WatchSession::open(&root.path, root.recursive) {
                Ok(mut session) => {
                    // 先送出非同步監看再送 Rescan，避免兩者之間的變動漏掉。
                    match session.issue_read() {
                        Ok(()) => {
                            retry_attempt = 0;
                            if tx.send(FsEvent::Rescan { root: root.id }).is_err() {
                                return;
                            }
                            match run_session(&root, &tx, &stop, &mut session, timing) {
                                SessionExit::Stop => return,
                                SessionExit::FallbackPoll => {
                                    drop(session);
                                    poll_fallback(root.id, &tx, &stop, timing.poll_fallback);
                                    return;
                                }
                                SessionExit::Retry => {
                                    // session 在此離開作用域，會先取消 I/O 再關閉資料夾代號。
                                }
                            }
                        }
                        Err(ERROR_INVALID_FUNCTION) => {
                            drop(session);
                            poll_fallback(root.id, &tx, &stop, timing.poll_fallback);
                            return;
                        }
                        Err(_) => {
                            // 關閉代號並進入退避重試。
                        }
                    }
                }
                Err(ERROR_INVALID_FUNCTION) => {
                    poll_fallback(root.id, &tx, &stop, timing.poll_fallback);
                    return;
                }
                Err(_) => {}
            }

            let delay = retry_delay(retry_attempt, timing);
            retry_attempt = retry_attempt.saturating_add(1);
            if wait_stop(&stop, delay) {
                return;
            }
        }
    }

    fn run_session(
        root: &Root,
        tx: &Sender<FsEvent>,
        stop: &OwnedHandle,
        session: &mut WatchSession,
        timing: Timing,
    ) -> SessionExit {
        let handles = [stop.raw(), session.io_event.raw()];
        let mut pending_paths: Vec<PathBuf> = Vec::new();
        let mut pending_set: HashSet<PathBuf> = HashSet::new();
        let mut first_change: Option<Instant> = None;
        let mut last_change: Option<Instant> = None;

        loop {
            let timeout_ms = match (first_change, last_change) {
                (Some(first), Some(last)) => {
                    let now = Instant::now();
                    let deadline = (last + timing.coalesce_quiet).min(first + timing.coalesce_max);
                    if now >= deadline {
                        if !flush_pending(
                            root.id,
                            tx,
                            &mut pending_paths,
                            &mut pending_set,
                            &mut first_change,
                            &mut last_change,
                        ) {
                            return SessionExit::Stop;
                        }
                        continue;
                    }
                    duration_to_wait_ms(deadline.saturating_duration_since(now)).max(1)
                }
                _ => INFINITE,
            };

            // SAFETY: handles 內兩個代號在整個 run_session 期間有效，長度固定為 2。
            let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, timeout_ms) };
            match wait {
                WAIT_STOP => return SessionExit::Stop,
                WAIT_TIMEOUT => {
                    if !flush_pending(
                        root.id,
                        tx,
                        &mut pending_paths,
                        &mut pending_set,
                        &mut first_change,
                        &mut last_change,
                    ) {
                        return SessionExit::Stop;
                    }
                }
                WAIT_IO => match session.complete_read() {
                    Ok(0) | Err(ERROR_NOTIFY_ENUM_DIR) => {
                        // 先重新掛上監看再送 Rescan；若資料夾其實已被刪，issue_read 會立刻失敗並釋放代號。
                        match session.issue_read() {
                            Ok(()) => {
                                pending_paths.clear();
                                pending_set.clear();
                                first_change = None;
                                last_change = None;
                                if tx.send(FsEvent::Rescan { root: root.id }).is_err() {
                                    return SessionExit::Stop;
                                }
                            }
                            Err(ERROR_INVALID_FUNCTION) => return SessionExit::FallbackPoll,
                            Err(_) => return SessionExit::Retry,
                        }
                    }
                    Ok(bytes) => {
                        let added = parse_notifications(
                            &session.buf,
                            bytes,
                            &root.path,
                            root.accept,
                            &mut pending_paths,
                            &mut pending_set,
                        );
                        let reissue = session.issue_read();
                        if added > 0 {
                            let now = Instant::now();
                            if first_change.is_none() {
                                first_change = Some(now);
                            }
                            last_change = Some(now);
                            // 持續有變動時仍須在 coalesce_max 內送出，避免永遠被延後。
                            if first_change.is_some_and(|f| {
                                now.saturating_duration_since(f) >= timing.coalesce_max
                            }) && !flush_pending(
                                root.id,
                                tx,
                                &mut pending_paths,
                                &mut pending_set,
                                &mut first_change,
                                &mut last_change,
                            ) {
                                return SessionExit::Stop;
                            }
                        }
                        match reissue {
                            Ok(()) => {}
                            Err(ERROR_INVALID_FUNCTION) => return SessionExit::FallbackPoll,
                            Err(_) => {
                                let _ = flush_pending(
                                    root.id,
                                    tx,
                                    &mut pending_paths,
                                    &mut pending_set,
                                    &mut first_change,
                                    &mut last_change,
                                );
                                return SessionExit::Retry;
                            }
                        }
                    }
                    Err(ERROR_INVALID_FUNCTION) => return SessionExit::FallbackPoll,
                    Err(_) => return SessionExit::Retry,
                },
                _ => return SessionExit::Retry,
            }
        }
    }

    fn flush_pending(
        root_id: &'static str,
        tx: &Sender<FsEvent>,
        pending_paths: &mut Vec<PathBuf>,
        pending_set: &mut HashSet<PathBuf>,
        first_change: &mut Option<Instant>,
        last_change: &mut Option<Instant>,
    ) -> bool {
        for path in pending_paths.drain(..) {
            if tx.send(FsEvent::Changed { root: root_id, path }).is_err() {
                pending_set.clear();
                *first_change = None;
                *last_change = None;
                return false;
            }
        }
        pending_set.clear();
        *first_change = None;
        *last_change = None;
        true
    }

    fn parse_notifications(
        buf: &[u32],
        bytes_returned: u32,
        root_path: &Path,
        accept: fn(&Path) -> bool,
        pending_paths: &mut Vec<PathBuf>,
        pending_set: &mut HashSet<PathBuf>,
    ) -> usize {
        let max_bytes = buf.len().saturating_mul(std::mem::size_of::<u32>());
        let total = (bytes_returned as usize).min(max_bytes);
        if total < NOTIFY_HEADER_BYTES {
            return 0;
        }
        // SAFETY: total 不超過 buf 的位元組長度，buf 為已初始化的 u32 切片，轉成唯讀 u8 切片安全。
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), total) };

        let mut offset = 0usize;
        let mut added = 0usize;
        while let Some(header_end) = offset.checked_add(NOTIFY_HEADER_BYTES) {
            if header_end > bytes.len() {
                break;
            }
            let Some(next_offset) = read_u32_ne(bytes, offset) else {
                break;
            };
            let Some(action) = read_u32_ne(bytes, offset + 4) else {
                break;
            };
            let Some(name_bytes) = read_u32_ne(bytes, offset + 8) else {
                break;
            };

            let name_len = name_bytes as usize;
            let Some(name_end) = header_end.checked_add(name_len) else {
                break;
            };
            if name_end > bytes.len() {
                break;
            }

            if matches!(
                action,
                FILE_ACTION_ADDED | FILE_ACTION_MODIFIED | FILE_ACTION_RENAMED_NEW_NAME
            ) && name_len > 0
                && name_len.is_multiple_of(2)
            {
                let utf16: Vec<u16> = bytes[header_end..name_end]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_ne_bytes(*c))
                    .collect();
                let rel = OsString::from_wide(&utf16);
                let full = root_path.join(rel);
                if accept(&full) && pending_set.insert(full.clone()) {
                    pending_paths.push(full);
                    added += 1;
                }
            }

            if next_offset == 0 {
                break;
            }
            let Some(next) = offset.checked_add(next_offset as usize) else {
                break;
            };
            if next <= offset || next >= bytes.len() {
                break;
            }
            offset = next;
        }
        added
    }

    fn read_u32_ne(bytes: &[u8], at: usize) -> Option<u32> {
        let slice = bytes.get(at..at + 4)?;
        let arr: [u8; 4] = slice.try_into().ok()?;
        Some(u32::from_ne_bytes(arr))
    }

    fn poll_fallback(
        root_id: &'static str,
        tx: &Sender<FsEvent>,
        stop: &OwnedHandle,
        interval: Duration,
    ) {
        loop {
            if tx.send(FsEvent::Rescan { root: root_id }).is_err() {
                return;
            }
            if wait_stop(stop, interval) {
                return;
            }
        }
    }

    fn retry_delay(attempt: usize, timing: Timing) -> Duration {
        timing
            .retry_delays
            .get(attempt)
            .copied()
            .unwrap_or(timing.retry_max_delay)
    }

    fn is_stopped(stop: &OwnedHandle) -> bool {
        // SAFETY: stop 代號有效，逾時 0 毫秒立即回傳目前狀態。
        unsafe { WaitForSingleObject(stop.raw(), 0) == WAIT_OBJECT_0 }
    }

    fn wait_stop(stop: &OwnedHandle, dur: Duration) -> bool {
        let ms = duration_to_wait_ms(dur);
        // SAFETY: stop 代號有效，阻塞至停止事件觸發或逾時。
        unsafe { WaitForSingleObject(stop.raw(), ms) == WAIT_OBJECT_0 }
    }

    fn duration_to_wait_ms(dur: Duration) -> u32 {
        // 避開 u32::MAX（INFINITE），避免有限等待意外變成無限等待。
        dur.as_millis().min((u32::MAX - 1) as u128) as u32
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::fs;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};
    use std::thread;
    use std::time::{Duration, Instant};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("aixai-fswatch-{}-{}", std::process::id(), name));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn missing(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("aixai-fswatch-{}-{}", std::process::id(), name));
            let _ = fs::remove_dir_all(&dir);
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn accept_all(_: &Path) -> bool {
        true
    }

    fn accept_json(p: &Path) -> bool {
        p.extension().is_some_and(|e| e == "json")
    }

    fn recv_until<F>(rx: &mpsc::Receiver<FsEvent>, timeout: Duration, mut pred: F) -> Vec<FsEvent>
    where
        F: FnMut(&FsEvent) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut out = Vec::new();
        while Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(rem) {
                Ok(ev) => {
                    let hit = pred(&ev);
                    out.push(ev);
                    if hit {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        out
    }

    #[test]
    fn first_event_is_rescan() {
        let tmp = TempDir::new("first_event_is_rescan");
        let (tx, rx) = mpsc::channel();
        let _handle = start(
            vec![Root {
                id: "init",
                path: tmp.path().to_path_buf(),
                recursive: false,
                accept: accept_all,
            }],
            tx,
        );
        let first = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(first, FsEvent::Rescan { root: "init" });
    }

    #[test]
    fn atomic_rename_three_times_filters_tmp() {
        let tmp = TempDir::new("atomic_rename_three_times");
        let target = tmp.path().join("a.json");
        let staging = tmp.path().join("a.tmp");
        fs::write(&target, b"init").unwrap();

        let (tx, rx) = mpsc::channel();
        let _handle = start(
            vec![Root {
                id: "atomic",
                path: tmp.path().to_path_buf(),
                recursive: false,
                accept: accept_json,
            }],
            tx,
        );
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            FsEvent::Rescan { root: "atomic" }
        );

        for round in 0..3 {
            fs::write(&staging, format!("{{\"round\":{round}}}")).unwrap();
            fs::remove_file(&target).unwrap();
            fs::rename(&staging, &target).unwrap();

            let events = recv_until(&rx, Duration::from_secs(1), |ev| {
                matches!(ev, FsEvent::Changed { root: "atomic", path } if path == &target)
            });
            assert!(
                events
                    .iter()
                    .any(|ev| matches!(ev, FsEvent::Changed { root: "atomic", path } if path == &target)),
                "round {round}: 未在 1 秒內收到 a.json 變動，收到: {events:?}"
            );
            assert!(
                !events.iter().any(|ev| matches!(
                    ev,
                    FsEvent::Changed { path, .. } if path.extension().is_some_and(|e| e == "tmp")
                )),
                "round {round}: 不應收到 .tmp 變動，收到: {events:?}"
            );
        }
    }

    #[test]
    fn continuous_writes_flush_within_one_second() {
        let tmp = TempDir::new("continuous_writes");
        let file = tmp.path().join("stream.json");
        let (tx, rx) = mpsc::channel();
        let _handle = start(
            vec![Root {
                id: "stream",
                path: tmp.path().to_path_buf(),
                recursive: false,
                accept: accept_json,
            }],
            tx,
        );
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            FsEvent::Rescan { root: "stream" }
        );

        let file_writer = file.clone();
        let started = Instant::now();
        let writer = thread::spawn(move || {
            let mut n = 0u64;
            while started.elapsed() < Duration::from_secs(2) {
                let _ = fs::write(&file_writer, format!("{{\"n\":{n}}}"));
                n += 1;
                thread::sleep(Duration::from_millis(10));
            }
        });

        let events = recv_until(&rx, Duration::from_secs(1), |ev| {
            matches!(ev, FsEvent::Changed { root: "stream", path } if path == &file)
        });
        let elapsed = started.elapsed();
        writer.join().unwrap();

        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, FsEvent::Changed { root: "stream", path } if path == &file)),
            "連續寫入 2 秒期間未在 1 秒內收到第一個 Changed，耗時 {elapsed:?}"
        );
    }

    #[test]
    fn burst_5000_files_all_seen_or_rescan_then_recovers() {
        let tmp = TempDir::new("burst_5000_files");
        let (tx, rx) = mpsc::channel();
        let _handle = start(
            vec![Root {
                id: "burst",
                path: tmp.path().to_path_buf(),
                recursive: false,
                accept: accept_all,
            }],
            tx,
        );
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            FsEvent::Rescan { root: "burst" }
        );

        let total = 5_000usize;
        for i in 0..total {
            let p = tmp.path().join(format!("f{i:04}.txt"));
            fs::File::create(&p).unwrap();
        }

        let mut seen: HashSet<PathBuf> = HashSet::new();
        let mut saw_rescan = false;
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline && !saw_rescan && seen.len() < total {
            let rem = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(2));
            match rx.recv_timeout(rem) {
                Ok(FsEvent::Rescan { root: "burst" }) => saw_rescan = true,
                Ok(FsEvent::Changed { root: "burst", path }) => {
                    seen.insert(path);
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert!(
            saw_rescan || seen.len() == total,
            "應收到全部 {total} 個檔或第二次 Rescan，實際收到 {} 個且 saw_rescan={saw_rescan}",
            seen.len()
        );

        // 先排空殘餘事件，再寫新檔確認監看仍正常運作。
        while rx.recv_timeout(Duration::from_millis(250)).is_ok() {}
        let after = tmp.path().join("after_burst.txt");
        fs::write(&after, b"ok").unwrap();
        let events = recv_until(&rx, Duration::from_secs(2), |ev| {
            matches!(ev, FsEvent::Changed { root: "burst", path } if path == &after)
        });
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, FsEvent::Changed { root: "burst", path } if path == &after)),
            "大量建檔後再寫新檔應仍收得到，收到: {events:?}"
        );
    }

    #[test]
    fn dir_deleted_and_recreated_recovers() {
        let tmp = TempDir::new("dir_deleted_and_recreated");
        let timing = Timing {
            retry_delays: [
                Duration::from_millis(50),
                Duration::from_millis(50),
                Duration::from_millis(50),
            ],
            retry_max_delay: Duration::from_millis(50),
            ..Timing::default()
        };
        let (tx, rx) = mpsc::channel();
        let _handle = start_with(
            vec![Root {
                id: "recreate",
                path: tmp.path().to_path_buf(),
                recursive: false,
                accept: accept_all,
            }],
            tx,
            timing,
        );
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            FsEvent::Rescan { root: "recreate" }
        );

        fs::remove_dir_all(tmp.path()).unwrap();
        // 等待監看執行緒收到刪除錯誤並關閉舊代號，避免 NTFS delete-pending 暫時擋住同名重建。
        let recreate_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match fs::create_dir(tmp.path()) {
                Ok(()) => break,
                Err(_) if Instant::now() < recreate_deadline => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("重建資料夾失敗: {e}"),
            }
        }

        let rescan_events = recv_until(&rx, Duration::from_secs(2), |ev| {
            ev == &FsEvent::Rescan { root: "recreate" }
        });
        assert!(
            rescan_events
                .iter()
                .any(|ev| ev == &FsEvent::Rescan { root: "recreate" }),
            "資料夾重建後應收到 Rescan，收到: {rescan_events:?}"
        );

        let after = tmp.path().join("back.txt");
        fs::write(&after, b"hi").unwrap();
        let events = recv_until(&rx, Duration::from_secs(2), |ev| {
            matches!(ev, FsEvent::Changed { root: "recreate", path } if path == &after)
        });
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, FsEvent::Changed { root: "recreate", path } if path == &after)),
            "資料夾重建後的變動應收得到，收到: {events:?}"
        );
    }

    #[test]
    fn dir_initially_missing_recovers_when_created() {
        let tmp = TempDir::missing("dir_initially_missing");
        let timing = Timing {
            retry_delays: [
                Duration::from_millis(50),
                Duration::from_millis(50),
                Duration::from_millis(50),
            ],
            retry_max_delay: Duration::from_millis(50),
            ..Timing::default()
        };
        let (tx, rx) = mpsc::channel();
        let _handle = start_with(
            vec![Root {
                id: "missing",
                path: tmp.path().to_path_buf(),
                recursive: false,
                accept: accept_all,
            }],
            tx,
            timing,
        );

        thread::sleep(Duration::from_millis(120));
        assert!(rx.try_recv().is_err(), "資料夾尚未建立前不應收到事件");

        fs::create_dir_all(tmp.path()).unwrap();
        let rescan = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(rescan, FsEvent::Rescan { root: "missing" });

        let file = tmp.path().join("created.txt");
        fs::write(&file, b"ok").unwrap();
        let events = recv_until(&rx, Duration::from_secs(2), |ev| {
            matches!(ev, FsEvent::Changed { root: "missing", path } if path == &file)
        });
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, FsEvent::Changed { root: "missing", path } if path == &file)),
            "資料夾建立後的變動應收得到，收到: {events:?}"
        );
    }

    #[test]
    fn recursive_flag_and_unicode_space_filenames() {
        let tmp = TempDir::new("recursive_and_unicode");
        let sub = tmp.path().join("子資料夾 測試");
        fs::create_dir_all(&sub).unwrap();

        let (tx, rx) = mpsc::channel();
        let _handle = start(
            vec![
                Root {
                    id: "rec",
                    path: tmp.path().to_path_buf(),
                    recursive: true,
                    accept: accept_all,
                },
                Root {
                    id: "flat",
                    path: tmp.path().to_path_buf(),
                    recursive: false,
                    accept: accept_all,
                },
            ],
            tx,
        );

        let mut rescans = HashSet::new();
        let init_deadline = Instant::now() + Duration::from_secs(2);
        while rescans.len() < 2 && Instant::now() < init_deadline {
            if let Ok(FsEvent::Rescan { root }) = rx.recv_timeout(Duration::from_millis(500)) {
                rescans.insert(root);
            }
        }
        assert!(rescans.contains("rec") && rescans.contains("flat"));

        let nested = sub.join("中文 檔案.json");
        fs::write(&nested, b"{}").unwrap();

        let mut saw_rec = false;
        let mut saw_flat_nested = false;
        let check_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < check_deadline {
            let wait = if saw_rec {
                Duration::from_millis(300)
            } else {
                check_deadline.saturating_duration_since(Instant::now())
            };
            match rx.recv_timeout(wait) {
                Ok(FsEvent::Changed { root: "rec", path }) if path == nested => {
                    saw_rec = true;
                }
                Ok(FsEvent::Changed { root: "flat", path }) if path == nested => {
                    saw_flat_nested = true;
                }
                Ok(_) => {}
                Err(_) if saw_rec => break,
                Err(_) => break,
            }
        }
        assert!(saw_rec, "recursive=true 應收到子資料夾中文空白檔名變動");
        assert!(!saw_flat_nested, "recursive=false 不應收到子資料夾變動");

        let top = tmp.path().join("頂層 檔案.json");
        fs::write(&top, b"{}").unwrap();
        let top_events = recv_until(&rx, Duration::from_secs(2), |ev| {
            matches!(ev, FsEvent::Changed { root: "flat", path } if path == &top)
        });
        assert!(
            top_events
                .iter()
                .any(|ev| matches!(ev, FsEvent::Changed { root: "flat", path } if path == &top)),
            "recursive=false 應收到頂層中文空白檔名變動，收到: {top_events:?}"
        );
    }

    #[test]
    fn start_stop_100_times_within_20_seconds() {
        let tmp = TempDir::new("start_stop_100_times");
        let started = Instant::now();
        let active = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));

        let active_w = Arc::clone(&active);
        let done_w = Arc::clone(&done);
        let dir_w = tmp.path().to_path_buf();
        let writer = thread::spawn(move || {
            let mut n = 0u64;
            while !done_w.load(Ordering::Relaxed) {
                if active_w.load(Ordering::Relaxed) {
                    let _ = fs::write(dir_w.join("churn.txt"), format!("{n}"));
                    n += 1;
                }
                thread::sleep(Duration::from_millis(2));
            }
        });

        for i in 0..100 {
            let churn = i % 2 == 1;
            active.store(churn, Ordering::Relaxed);
            let (tx, rx) = mpsc::channel();
            let handle = start(
                vec![Root {
                    id: "stress",
                    path: tmp.path().to_path_buf(),
                    recursive: false,
                    accept: accept_all,
                }],
                tx,
            );
            let first = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(first, FsEvent::Rescan { root: "stress" });
            if churn {
                thread::sleep(Duration::from_millis(5));
            }
            drop(handle);
        }

        done.store(true, Ordering::Relaxed);
        writer.join().unwrap();

        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(20),
            "100 次開關耗時 {elapsed:?}，超過 20 秒上限"
        );
    }

    #[test]
    fn stop_during_10_minute_retry_returns_within_one_second() {
        let tmp = TempDir::missing("stop_during_10m_retry");
        let timing = Timing {
            retry_delays: [
                Duration::from_millis(1),
                Duration::from_millis(1),
                Duration::from_millis(1),
            ],
            retry_max_delay: RETRY_MAX_DELAY,
            ..Timing::default()
        };
        let (tx, _rx) = mpsc::channel();
        let handle = start_with(
            vec![Root {
                id: "retry10m",
                path: tmp.path().to_path_buf(),
                recursive: false,
                accept: accept_all,
            }],
            tx,
            timing,
        );

        // 等前 3 次 1ms 退避跑完，讓執行緒進入 10 分鐘等待。
        thread::sleep(Duration::from_millis(100));

        let t0 = Instant::now();
        drop(handle);
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "停止 10 分鐘重試等待耗時 {elapsed:?}，超過 1 秒上限"
        );
    }
}
