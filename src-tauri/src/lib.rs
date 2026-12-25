mod agy_acp;
mod agy_home;
mod agy_pulse;
mod agy_statusline;
mod alert;
mod antigravity;
mod applog;
mod atomic;
mod cache;
mod claude;
mod claude_cli;
mod cloudassist;
mod codex;
mod codex_store;
mod codex_tail;
mod colab;
mod commands;
mod config;
mod credits;
mod credstore;
pub mod gauth;
mod feedback;
mod flowcredits;
mod fswatch;
mod gbilling;
mod gcredits;
mod history;
mod hub;
mod ledger;
mod live;
mod manus;
mod merge;
mod model;
mod models;
mod modelusage;
mod modelusage_cache;
mod duetocr;
mod geminiocr;
mod museusage;
mod notify;
mod plan_types;
mod pace;
mod planlive;
mod planner;
mod planview;
mod refresh;
mod reporting;
mod reports;
mod ring;
mod shot;
mod snapshot;
mod state;
mod statusline;
#[cfg(test)]
mod statusline_cli;
mod statusline_exe;
mod tabstatus;
mod terminal;
mod tray;
mod update;
mod updater;
mod watch;
mod winocr;

use config::Config;
use model::{now_epoch, Provider, Snapshot};
use snapshot::{from_cache, with_offline};
use state::{zh_of, AppState};
use std::sync::Mutex;
use tauri::{Manager, RunEvent};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};

pub fn run() {
    tauri::Builder::default()
        // 只允許一份：重複開啟時改為打開原本那份的面板
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if !app.get_webview_window(tray::PANEL).is_some_and(|w| w.is_visible().unwrap_or(false)) {
                tray::toggle_panel(app);
            }
        }))
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(MacosLauncher::LaunchAgent, None::<Vec<&'static str>>))
        .invoke_handler(tauri::generate_handler![
            statusline::get_claude_statusline,
            statusline::install_claude_statusline,
            statusline::set_claude_statusline_show,
            agy_statusline::get_agy_statusline,
            agy_statusline::set_agy_statusline,
            terminal::get_terminal_line,
            terminal::set_terminal_line,
            commands::get_snapshot,
            commands::refresh,
            commands::panel_resize,
            commands::get_settings,
            commands::start_view,
            commands::panel_state_set,
            commands::panel_draft_get,
            commands::panel_close,
            commands::set_account,
            commands::remove_account,
            commands::set_offline_visible,
            commands::forget_offline,
            commands::set_notify,
            commands::set_language,
            commands::detect_accounts,
            commands::add_account_hint,
            commands::open_powershell_login,
            commands::gcredits_connect,
            commands::gcredits_disconnect,
            commands::gcredits_view,
            commands::gcredits_sync_now,
            commands::gcredits_open_setup,
            commands::gcredits_open_billing,
            commands::gcredits_open_credits,
            commands::colab_view,
            commands::flow_credits_view,
            commands::cloud_assist_view,
            duetocr::duet_read,
            geminiocr::gemini_read,
            commands::manus_add,
            commands::manus_remove,
            updater::get_update_state,
            updater::check_update_cmd,
            updater::install_update_cmd,
            updater::open_releases_page,
            reporting::capture_panel_shot,
            reporting::report_prepare,
            reporting::report_preview,
            reporting::report_send,
            reporting::report_list,
            reporting::report_mark_seen,
            reporting::report_check_cmd,
            reporting::report_unread,
            watch::get_model_watch,
            watch::set_model_watch,
            watch::check_models_now,
            watch::dismiss_model_change,
            watch::report_model_change,
            planlive::get_plan_view,
            planview::get_plan_cfg,
            planview::set_plan_cfg,
            planview::add_manual_credit,
            planview::remove_manual_credit,
            planview::mark_credit_used,
            planview::unmark_credit_used,
            planview::open_usage_page,
            planview::open_notification_settings,
            alert::get_alerts,
            alert::alert_resize,
            alert::alert_action,
            alert::alert_close
        ])
        .setup(|app| {
            // 設定與快取資料夾
            let dir = config::data_dir(app.path().app_config_dir().ok()).ok_or("no config dir")?;
            let config_path = dir.join("config.json");
            let cache_path = dir.join("cache.json");
            let offline_path = dir.join("offline.json");
            // Claude 狀態列腳本：已安裝的舊版換成這一版
            if statusline::refresh_script(&dir) {
                applog::log("claude statusline script updated");
            }
            let mut cfg = Config::load(&config_path);
            cfg.ensure_defaults();
            cfg.sort_accounts();

            // 第一次執行：預設開啟開機自動啟動
            if !cfg.autostart_initialized {
                let _ = app.autolaunch().enable();
                cfg.autostart_initialized = true;
            }
            let _ = cfg.save(&config_path);

            let (app_dir, accounts) = (dir.clone(), cfg.accounts.clone());
            if let Some(base) = config::local_dir() {
                applog::init(&base);
            }
            applog::log(&format!("start v{}", update::current_version()));
            // 狀態列改用小程式；要複製檔案和試跑，不擋啟動
            std::thread::spawn(move || {
                statusline::upgrade(&app_dir, &accounts);
                agy_statusline::upgrade(&app_dir);
            });
            // 上次更新留下的安裝檔暫存（新版啟動時安裝已結束）
            if let Some(d) = updater::update_dir() {
                updater::clear_update_dir(&d);
            }

            let reports_path = config::local_dir().map(|d| d.join("reports.json")).unwrap_or_else(|| dir.join("reports.json"));
            let cache = cache::load(&cache_path);
            // 剛啟動時先用快取顯示，第一次查詢完成後換成即時資料
            let now = now_epoch();
            let offline = cache::load_offline(&offline_path);
            let providers: Vec<Provider> = cfg.accounts.iter().map(|a| from_cache(a, a.extra, &cache, None, now)).collect();
            let providers = with_offline(providers, &offline, &cfg.offline_hidden, now);
            let zh = zh_of(&cfg);
            let lang = cfg.language.clone();
            app.manage(AppState {
                snapshot: Mutex::new(Snapshot { rev: 0, updated_at: None, refreshing: true, providers }),
                gate: Mutex::default(),
                saved: Mutex::default(),
                last_hidden: Mutex::new(None),
                config: Mutex::new(cfg),
                config_path,
                cache: Mutex::new(cache),
                cache_path,
                offline: Mutex::new(offline),
                offline_path,
                tracker: Mutex::new(notify::Tracker::default()),
                update: Mutex::new(update::Shared::new()),
                reports: Mutex::new(reports::Store::load(&reports_path)),
                reports_path,
                shot: Mutex::new(None),
            });

            tray::build_tray(app, zh, &lang)?;

            updater::spawn_check_loop(app.handle());
            reporting::spawn_reply_loop(app.handle());
            refresh::spawn_refresh_loop(app.handle());
            live::start(app.handle());
            gcredits::spawn_daily(app.handle());
            watch::start(app.handle());
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building AIXAI Token Usage")
        .run(|app, event| match event {
            // 面板關掉後沒有任何視窗，Tauri 預設會結束程式；只有右鍵「結束」（帶 exit code）才真的結束
            RunEvent::ExitRequested { code: None, api, .. } => api.prevent_exit(),
            // 即時數字和用量歷史不是每次變動都存檔，結束前補存
            RunEvent::Exit => {
                hub::save(&app.state::<AppState>());
                ledger::flush();
            }
            _ => {}
        });
}
