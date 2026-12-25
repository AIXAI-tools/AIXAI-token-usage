//! 共用狀態：AppState、右鍵選單項目、語言判斷
use crate::cache::{Cache, Offline};
use crate::config::Config;
use crate::hub;
use crate::model::Snapshot;
use crate::{notify, reports, update};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Instant;
use tauri::menu::{CheckMenuItem, MenuItem, Submenu};

/// 右鍵選單上要隨語言／狀態更新的項目（獨立管理，不放進 AppState：測試程式連結到選單元件會無法啟動）
pub(crate) struct MenuItems {
    pub(crate) refresh: MenuItem<tauri::Wry>,
    pub(crate) lang_menu: Submenu<tauri::Wry>,
    pub(crate) lang_system: CheckMenuItem<tauri::Wry>,
    pub(crate) lang_zh: CheckMenuItem<tauri::Wry>,
    pub(crate) lang_en: CheckMenuItem<tauri::Wry>,
    pub(crate) autostart: CheckMenuItem<tauri::Wry>,
    pub(crate) quit: MenuItem<tauri::Wry>,
}

pub(crate) struct AppState {
    // cache、offline、snapshot 只透過 hub 改
    pub(crate) snapshot: Mutex<Snapshot>,
    /// 哪幾家正在查
    pub(crate) gate: Mutex<hub::Gate>,
    pub(crate) saved: Mutex<hub::Saved>,
    pub(crate) last_hidden: Mutex<Option<Instant>>,
    pub(crate) config: Mutex<Config>,
    pub(crate) config_path: PathBuf,
    pub(crate) cache: Mutex<Cache>,
    pub(crate) cache_path: PathBuf,
    /// 換出去的 Claude 帳號（離線卡片）
    pub(crate) offline: Mutex<Offline>,
    pub(crate) offline_path: PathBuf,
    pub(crate) tracker: Mutex<notify::Tracker>,
    pub(crate) update: Mutex<update::Shared>,
    pub(crate) reports: Mutex<reports::Store>,
    pub(crate) reports_path: PathBuf,
    /// 進設定頁前擷取的主畫面（本程式面板自己的畫面，PNG）
    pub(crate) shot: Mutex<Option<Vec<u8>>>,
}

/// 測試用：全新的狀態，資料夾放在暫存區
#[cfg(test)]
pub(crate) fn test_state(name: &str) -> AppState {
    let dir = std::env::temp_dir().join(format!("aitoken-{name}-{}-{}", std::process::id(), crate::model::now_epoch()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut config = Config::default();
    config.ensure_defaults();
    config.sort_accounts();
    let reports_path = dir.join("reports.json");
    AppState {
        snapshot: Mutex::default(),
        gate: Mutex::default(),
        saved: Mutex::default(),
        last_hidden: Mutex::default(),
        config: Mutex::new(config),
        config_path: dir.join("config.json"),
        cache: Mutex::default(),
        cache_path: dir.join("cache.json"),
        offline: Mutex::default(),
        offline_path: dir.join("offline.json"),
        tracker: Mutex::default(),
        update: Mutex::new(update::Shared::new()),
        reports: Mutex::new(reports::Store::load(&reports_path)),
        reports_path,
        shot: Mutex::default(),
    }
}

pub(crate) fn is_zh_system() -> bool {
    sys_locale::get_locale().is_some_and(|l| l.to_lowercase().starts_with("zh"))
}

pub(crate) fn zh_of(cfg: &Config) -> bool {
    zh_for_language(&cfg.language, is_zh_system())
}

pub(crate) fn zh_for_language(language: &str, system_zh: bool) -> bool {
    match language {
        "zh-TW" => true,
        "en" => false,
        _ => system_zh,
    }
}

pub(crate) fn platform_name(id: &str) -> &'static str {
    match id {
        "codex" => "Codex",
        "claude" => "Claude",
        _ => "Antigravity",
    }
}
