//! 面板視窗的一生（ADR-022）：建立、顯示、收起先藏著、太久沒開才真的關掉。
//! 圓環圖示、定時查詢、通知都在 Rust 端，不需要 WebView；面板不在也照常運作。
use crate::applog;
use crate::state::{zh_of, AppState};
use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};

const PANEL: &str = "panel";
/// 通知藏著的頁面：要打開了，抓最新的數字、回到主畫面，畫好就呼叫 panel_resize
const OPEN_EVENT: &str = "panel-open";
/// 收起後藏多久才真的關掉
const KEEP: Duration = Duration::from_secs(600);
/// 滑過圖示先準備好的面板，沒點的話留多久
const KEEP_HOVER: Duration = Duration::from_secs(30);
/// 滑鼠停在圖示上這麼久才先準備：只是經過就不建
const HOVER_WAIT: Duration = Duration::from_millis(100);
/// 新建的頁面沒回報尺寸時，等這麼久照樣顯示
const COLD_LIMIT: Duration = Duration::from_millis(1500);
/// 藏著的頁面叫不醒時，等這麼久就整個重建
const WARM_LIMIT: Duration = Duration::from_millis(800);
/// 點圖示時面板會先失焦收起，緊接著的點擊不要又把它打開
const REOPEN_GAP: Duration = Duration::from_millis(300);

/// 主畫面以外的頁面（設定、回報…）：點面板外面不收起，改用標題列的 ✕
pub(crate) static STICKY: AtomicBool = AtomicBool::new(false);
/// 未送出的回報草稿（前端的 JSON，只放記憶體，結束程式就清掉）；重開面板一律從主畫面開始
pub(crate) static DRAFT: Mutex<Option<String>> = Mutex::new(None);
/// 每次滑進、滑出圖示都加一；單數＝滑鼠正停在圖示上
static HOVER: AtomicU64 = AtomicU64::new(0);

/// 面板現在的狀態。拿著鎖時不可以呼叫視窗的方法（那要等主執行緒，會互等卡死）
#[derive(Clone, Copy, Debug)]
struct Life {
    /// 視窗在（可能藏著）
    exists: bool,
    /// 頁面載入完成，聽得到 OPEN_EVENT
    booted: bool,
    /// 使用者要打開，內容還沒畫好所以還沒顯示
    wanted: bool,
    shown: bool,
    /// 叫不醒，關掉後要馬上重建
    rebuild: bool,
    /// 第幾次打開或收起；計時器用它認出自己已經過期
    turn: u64,
    opened_at: Option<Instant>,
    hidden_at: Option<Instant>,
    retire_at: Option<Instant>,
    /// 有執行緒在等 retire_at
    sweeping: bool,
}

#[derive(Debug, PartialEq)]
enum Click {
    Ignore,
    Hide,
    Open,
}

impl Life {
    const NEW: Life = Life {
        exists: false,
        booted: false,
        wanted: false,
        shown: false,
        rebuild: false,
        turn: 0,
        opened_at: None,
        hidden_at: None,
        retire_at: None,
        sweeping: false,
    };

    fn click(&self, now: Instant) -> Click {
        if self.shown {
            Click::Hide
        } else if self.wanted || self.hidden_at.is_some_and(|t| now.duration_since(t) < REOPEN_GAP) {
            Click::Ignore
        } else {
            Click::Open
        }
    }

    /// 失焦時要不要收起：還沒顯示不算、停在主畫面以外的頁面不收
    fn closes_on_blur(&self, sticky: bool) -> bool {
        self.shown && !sticky
    }

    /// 頁面有沒有在動。藏著時不送資料給它（會把暫停的頁面叫醒），打開時它自己會重抓
    fn awake(&self) -> bool {
        self.exists && (self.shown || self.wanted || !self.booted)
    }

    fn open(&mut self, now: Instant) {
        self.wanted = true;
        self.turn += 1;
        self.opened_at = Some(now);
        self.retire_at = None;
    }

    /// 回傳 false＝本來就沒開
    fn hide(&mut self, now: Instant) -> bool {
        if !self.shown && !self.wanted {
            return false;
        }
        (self.shown, self.wanted) = (false, false);
        self.turn += 1;
        self.hidden_at = Some(now);
        true
    }

    fn may_retire(&self, now: Instant) -> bool {
        self.exists && !self.shown && !self.wanted && self.retire_at.is_some_and(|t| t <= now)
    }

    /// 視窗沒了：只留下和視窗無關的。回傳要不要馬上重建
    fn gone(&mut self) -> bool {
        let rebuild = self.rebuild;
        *self = Life { turn: self.turn + 1, hidden_at: self.hidden_at, sweeping: self.sweeping, ..Life::NEW };
        rebuild
    }
}

static LIFE: Mutex<Life> = Mutex::new(Life::NEW);

fn with_life<T>(f: impl FnOnce(&mut Life) -> T) -> T {
    f(&mut LIFE.lock().unwrap_or_else(|e| e.into_inner()))
}

pub(crate) fn is_shown() -> bool {
    with_life(|l| l.shown)
}

pub(crate) fn is_awake() -> bool {
    with_life(|l| l.awake())
}

pub(crate) fn window(app: &AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window(PANEL)
}

/// 送事件給面板；藏著或沒開就不送
pub(crate) fn emit<T: Serialize + Clone>(app: &AppHandle, event: &str, payload: T) {
    if is_awake() {
        let _ = app.emit_to(PANEL, event, payload);
    }
}

// ---------- 打開與收起（都在主執行緒） ----------

pub(crate) fn toggle(app: &AppHandle) {
    match with_life(|l| l.click(Instant::now())) {
        Click::Ignore => {}
        Click::Hide => hide(app),
        Click::Open => open(app),
    }
}

fn open(app: &AppHandle) {
    let life = with_life(|l| {
        l.open(Instant::now());
        *l
    });
    STICKY.store(false, Ordering::SeqCst); // 重開一律回到主畫面
    match window(app) {
        // 藏著的：叫醒，頁面重畫好會呼叫 panel_resize。還在載入的：載入完會自己呼叫
        Some(win) if life.booted => {
            if !webview::wake(&win) {
                return rebuild(app);
            }
            emit(app, OPEN_EVENT, ());
        }
        Some(_) => {}
        None => build(app, true),
    }
    let limit = if life.booted { WARM_LIMIT } else { COLD_LIMIT };
    after(app, limit, move |app| {
        let now = with_life(|l| *l);
        if !now.wanted || now.turn != life.turn {
            return;
        }
        if life.booted {
            rebuild(app);
        } else {
            reveal(app);
        }
    });
}

/// 內容畫好、尺寸算好之後才顯示，避免先閃一個錯的大小
pub(crate) fn reveal(app: &AppHandle) {
    let Some(life) = with_life(|l| {
        let was = *l;
        if was.wanted {
            (l.wanted, l.shown) = (false, true);
        }
        was.wanted.then_some(was)
    }) else {
        return;
    };
    if let Some(win) = window(app) {
        place(&win);
        let _ = win.show();
        let _ = win.set_focus();
    }
    let ms = life.opened_at.map_or(0, |t| t.elapsed().as_millis());
    applog::log(&format!("panel shown ms={ms} ready={}", life.booted));
}

/// 收起：先藏著並暫停，KEEP 之內再打開就不用重建
pub(crate) fn hide(app: &AppHandle) {
    if !with_life(|l| l.hide(Instant::now())) {
        return;
    }
    let Some(win) = window(app) else { return };
    let _ = win.hide();
    if with_life(|l| l.booted) {
        webview::sleep(&win);
    }
    retire_after(app, keep());
}

/// 頁面載入完成、開始聽事件時呼叫一次
#[tauri::command]
pub(crate) fn panel_booted(app: AppHandle) {
    let life = with_life(|l| {
        l.booted = true;
        *l
    });
    if life.wanted {
        emit(&app, OPEN_EVENT, ()); // 先準備好的頁面，在載入途中被點開
    } else if let (false, Some(win)) = (life.shown, window(&app)) {
        webview::sleep(&win);
    }
}

fn build(app: &AppHandle, focused: bool) {
    let width = width(zh_of(&app.state::<AppState>().config.lock().unwrap()));
    with_life(|l| (l.exists, l.booted) = (true, false));
    let built = WebviewWindowBuilder::new(app, PANEL, WebviewUrl::App("index.html".into()))
        .title("AIXAI Token Usage")
        .inner_size(width, 420.0)
        .visible(false)
        .decorations(false)
        .resizable(false)
        .skip_taskbar(true)
        .always_on_top(true)
        .shadow(true)
        // 滑過圖示先準備的不可以搶走你正在打字的視窗
        .focused(focused)
        // 面板很簡單，不需要顯示卡加速：關掉 GPU 程序省記憶體。
        // 設了這個會取代 wry 的預設參數，所以預設的 --disable-features 要自己寫回來。
        .additional_browser_args("--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --disable-gpu")
        .build();
    let win = match built {
        Ok(win) => win,
        Err(e) => {
            applog::log(&format!("panel window failed: {e}"));
            with_life(|l| l.gone());
            return;
        }
    };
    let handle = app.clone();
    win.on_window_event(move |e| match e {
        WindowEvent::Focused(false) if with_life(|l| l.closes_on_blur(STICKY.load(Ordering::SeqCst))) => {
            let h = handle.clone();
            let _ = handle.run_on_main_thread(move || hide(&h));
        }
        WindowEvent::Destroyed => {
            let again = with_life(|l| l.gone());
            if again {
                after(&handle, Duration::ZERO, open);
            }
        }
        _ => {}
    });
}

/// 藏著的頁面壞了（例如網頁程序被結束）：關掉重來，不讓使用者看到空白
fn rebuild(app: &AppHandle) {
    applog::log("panel did not wake up, rebuilding");
    with_life(|l| l.rebuild = true);
    destroy(app);
}

fn destroy(app: &AppHandle) {
    if let Some(win) = window(app) {
        let _ = win.destroy();
    } else {
        with_life(|l| l.gone());
    }
}

// ---------- 計時 ----------

/// 等一段時間，再回主執行緒做事
fn after(app: &AppHandle, wait: Duration, f: impl FnOnce(&AppHandle) + Send + 'static) {
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(wait);
        let h = app.clone();
        let _ = app.run_on_main_thread(move || f(&h));
    });
}

/// 收起後留多久。測試用：AITOKEN_PANEL_KEEP＝秒數
fn keep() -> Duration {
    std::env::var("AITOKEN_PANEL_KEEP").ok().and_then(|s| s.parse().ok()).map_or(KEEP, Duration::from_secs)
}

/// 過這麼久還沒打開就真的關掉。反覆開關也只留一個執行緒在等
fn retire_after(app: &AppHandle, wait: Duration) {
    let sweeping = with_life(|l| {
        l.retire_at = Some(Instant::now() + wait);
        std::mem::replace(&mut l.sweeping, true)
    });
    if sweeping {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        while let Some(wait) = with_life(|l| {
            let left = l.retire_at.map(|t| t.saturating_duration_since(Instant::now())).filter(|d| !d.is_zero());
            l.sweeping = left.is_some();
            left
        }) {
            std::thread::sleep(wait);
        }
        let h = app.clone();
        let _ = app.run_on_main_thread(move || {
            if with_life(|l| l.may_retire(Instant::now())) {
                destroy(&h);
            }
        });
    });
}

/// 滑鼠滑進、滑出圖示：停一下就先在背景把面板準備好，點下去就不用等
pub(crate) fn hover(app: &AppHandle, inside: bool) {
    let was_inside = HOVER.load(Ordering::SeqCst) % 2 == 1;
    if inside == was_inside {
        return;
    }
    let turn = HOVER.fetch_add(1, Ordering::SeqCst) + 1;
    if !inside || with_life(|l| l.exists) {
        return;
    }
    after(app, HOVER_WAIT, move |app| {
        if HOVER.load(Ordering::SeqCst) == turn && !with_life(|l| l.exists) {
            build(app, false);
            retire_after(app, KEEP_HOVER.min(keep()));
        }
    });
}

// ---------- 大小與位置 ----------

/// 依實際生效語言選擇邏輯寬度；英文寬度由現有表頭與欄距量測。
pub(crate) fn width(zh: bool) -> f64 {
    if zh { 336.0 } else { 440.0 }
}

/// 面板貼在螢幕工作區（不含工作列）的右下角
pub(crate) fn place(win: &WebviewWindow) {
    let monitor = win.current_monitor().ok().flatten().or_else(|| win.primary_monitor().ok().flatten());
    let (Some(m), Ok(mut size)) = (monitor, win.outer_size()) else { return };
    let area = m.work_area();
    // 工作區比面板還小時先縮到放得下，再貼齊右下角。
    if size.width > area.size.width || size.height > area.size.height {
        if let Ok(inner) = win.inner_size() {
            let fitted = tauri::PhysicalSize::new(
                inner.width.saturating_sub(size.width.saturating_sub(area.size.width)).max(1),
                inner.height.saturating_sub(size.height.saturating_sub(area.size.height)).max(1),
            );
            if win.set_size(fitted).is_ok() {
                size.width = size.width.min(area.size.width);
                size.height = size.height.min(area.size.height);
            }
        }
    }
    let margin = (12.0 * m.scale_factor()) as i32;
    let x = axis(area.position.x, area.size.width, size.width, margin);
    let y = axis(area.position.y, area.size.height, size.height, margin);
    let _ = win.set_position(PhysicalPosition::new(x, y));
}

fn axis(origin: i32, available: u32, size: u32, margin: i32) -> i32 {
    origin + (available as i32 - size as i32 - margin).max(0)
}

// ---------- 頁面暫停與叫醒 ----------

/// 官方建議的省記憶體做法：先設成看不見，再請 WebView2 暫停頁面；設回看得見就會自己醒來。
/// https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/performance
mod webview {
    use super::*;
    use tauri::webview::PlatformWebview;
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2_19, ICoreWebView2_3, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW,
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
    };
    use webview2_com::TrySuspendCompletedHandler;
    use windows_core::{Interface, Result};

    pub(super) fn sleep(win: &WebviewWindow) {
        run(win, "sleep", |w| unsafe {
            w.controller().SetIsVisible(false)?;
            memory(w, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW);
            let done = TrySuspendCompletedHandler::create(Box::new(|result, ok| {
                // 又被打開了所以沒暫停是正常的
                if !(ok || is_awake()) {
                    applog::log(&format!("panel not suspended: {result:?}"));
                }
                Ok(())
            }));
            w.controller().CoreWebView2()?.cast::<ICoreWebView2_3>()?.TrySuspend(&done)
        });
    }

    /// 回傳 false＝頁面壞了
    pub(super) fn wake(win: &WebviewWindow) -> bool {
        run(win, "wake", |w| unsafe {
            memory(w, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL);
            w.controller().SetIsVisible(true)
        })
    }

    /// 舊版 WebView2 沒有這個功能：只是少省一點，不算失敗
    unsafe fn memory(w: &PlatformWebview, level: COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL) {
        if let Ok(v) = w.controller().CoreWebView2().and_then(|v| v.cast::<ICoreWebView2_19>()) {
            let _ = v.SetMemoryUsageTargetLevel(level);
        }
    }

    /// 在主執行緒呼叫時會當場做完，所以拿得到成功與否
    fn run(win: &WebviewWindow, what: &'static str, f: impl FnOnce(&PlatformWebview) -> Result<()> + Send + 'static) -> bool {
        let (tx, rx) = std::sync::mpsc::channel();
        let _ = win.with_webview(move |w| {
            let done = f(&w);
            if let Err(e) = &done {
                applog::log(&format!("panel {what} failed: {e}"));
            }
            let _ = tx.send(done.is_ok());
        });
        rx.try_recv().unwrap_or(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn width_follows_effective_language() {
        use crate::state::zh_for_language;
        assert_eq!(width(zh_for_language("zh-TW", false)), 336.0);
        assert_eq!(width(zh_for_language("en", true)), 440.0);
        assert_eq!(width(zh_for_language("system", true)), 336.0);
        assert_eq!(width(zh_for_language("system", false)), 440.0);
    }

    #[test]
    fn placement_stays_in_work_area() {
        for (origin, available, size, margin) in [
            (0, 1920, 428, 12), (-1920, 1920, 642, 18),
            (1920, 900, 856, 24), (0, 428, 428, 12), (0, 900, 900, 12),
        ] {
            let position = axis(origin, available, size, margin);
            assert!(position >= origin);
            assert!(position + size as i32 <= origin + available as i32);
        }
    }

    #[test]
    fn blur_closes_only_main_view_after_shown() {
        let shown = Life { exists: true, booted: true, shown: true, ..Life::NEW };
        assert!(shown.closes_on_blur(false)); // 主畫面：點外面收起
        assert!(!shown.closes_on_blur(true)); // 設定、回報…：點外面不收
        assert!(!Life { wanted: true, shown: false, ..shown }.closes_on_blur(false)); // 還沒顯示的失焦不算
        assert!(!Life { shown: false, ..shown }.closes_on_blur(false)); // 藏起來時自己也會失焦一次
    }

    #[test]
    fn click_opens_hides_or_waits() {
        let now = Instant::now();
        let mut l = Life::NEW;
        assert_eq!(l.click(now), Click::Open);
        l.exists = true;
        l.open(now);
        assert_eq!(l.click(now), Click::Ignore); // 正在打開
        (l.wanted, l.shown, l.booted) = (false, true, true);
        assert_eq!(l.click(now), Click::Hide);
        // 點圖示那一下，面板先因為失焦收起了，不可以又打開
        assert!(l.hide(now));
        assert_eq!(l.click(now + Duration::from_millis(200)), Click::Ignore);
        assert_eq!(l.click(now + Duration::from_millis(301)), Click::Open);
    }

    #[test]
    fn hidden_page_gets_nothing_until_wanted() {
        let now = Instant::now();
        let mut l = Life::NEW;
        assert!(!l.awake()); // 沒有視窗
        l.exists = true;
        assert!(l.awake()); // 載入中：漏掉的話第一個畫面會是舊的
        l.booted = true;
        assert!(!l.awake()); // 先準備好、還沒打開
        l.open(now);
        assert!(l.awake());
        (l.wanted, l.shown) = (false, true);
        assert!(l.awake());
        l.hide(now);
        assert!(!l.awake());
    }

    #[test]
    fn retires_only_when_due_and_still_hidden() {
        let now = Instant::now();
        let mut l = Life { exists: true, booted: true, shown: true, ..Life::NEW };
        assert!(l.hide(now));
        assert!(!l.hide(now)); // 收起時的失焦會再叫一次，不可以把時間往後延
        l.retire_at = Some(now + KEEP);
        assert!(!l.may_retire(now + Duration::from_secs(599)));
        assert!(l.may_retire(now + KEEP));
        l.open(now + Duration::from_secs(300));
        assert!(!l.may_retire(now + KEEP)); // 中途打開過
        let turn = l.turn;
        assert!(!l.gone());
        assert!(!l.exists && !l.wanted && l.turn > turn); // 舊的計時器不會動到新視窗
        l.rebuild = true;
        assert!(l.gone() && !l.rebuild); // 只重建一次
    }
}
