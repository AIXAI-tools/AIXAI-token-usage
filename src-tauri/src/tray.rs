//! 系統匣圖示、右鍵選單
use crate::model::{Provider, Snapshot};
use crate::panel;
use crate::refresh::refresh_all;
use crate::state::{zh_of, AppState, MenuItems};
use crate::ring;
use std::sync::Mutex;
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager};
use tauri_plugin_autostart::ManagerExt;

pub(crate) const TRAY_ID: &str = "main";

/// 每個平台取所有「顯示中」帳號的最低剩餘 %
pub(crate) fn lefts(snap: &Snapshot) -> [Option<f64>; 3] {
    let get = |id: &str| {
        snap.providers
            .iter()
            .filter(|p| p.id == id && p.visible)
            .filter_map(Provider::lowest_left)
            .fold(None, |acc: Option<f64>, v| Some(acc.map_or(v, |a| a.min(v))))
    };
    [get("codex"), get("claude"), get("antigravity")]
}

/// 更新圓環圖示：交給主執行緒做，做的當下才拿快照，所以不會畫到舊的；三個數字都沒變就不重畫
pub(crate) fn update_tray(app: &AppHandle) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || draw_tray(&handle));
}

fn draw_tray(app: &AppHandle) {
    static DRAWN: Mutex<Option<[Option<i64>; 3]>> = Mutex::new(None);
    let Some(tray) = app.tray_by_id(TRAY_ID) else { return };
    let l = lefts(&app.state::<AppState>().snapshot.lock().unwrap());
    let shown = l.map(|v| v.map(|x| x.round() as i64));
    if DRAWN.lock().unwrap().replace(shown) == Some(shown) {
        return;
    }
    let _ = tray.set_icon(Some(Image::new_owned(ring::draw(l), ring::SIZE, ring::SIZE)));
    let fmt = |v: Option<f64>| v.map_or("—".to_string(), |x| format!("{}%", x.round()));
    let tip = format!(
        "AIXAI Token Usage\nCodex {} · Claude {} · Antigravity {}",
        fmt(l[0]),
        fmt(l[1]),
        fmt(l[2])
    );
    let _ = tray.set_tooltip(Some(tip));
}

// ---------- 右鍵選單 ----------

pub(crate) fn apply_menu_language(app: &AppHandle) {
    let state = app.state::<AppState>();
    let (zh, lang) = {
        let c = state.config.lock().unwrap();
        (zh_of(&c), c.language.clone())
    };
    let Some(m) = app.try_state::<MenuItems>() else { return };
    let tr = |a: &'static str, b: &'static str| if zh { a } else { b };
    let _ = m.refresh.set_text(tr("立即重新整理", "Refresh now"));
    let _ = m.lang_menu.set_text(tr("語言", "Language"));
    let _ = m.lang_system.set_text(tr("跟隨系統", "System default"));
    let _ = m.lang_zh.set_text("繁體中文");
    let _ = m.lang_en.set_text("English");
    let _ = m.autostart.set_text(tr("開機自動啟動", "Start with Windows"));
    let _ = m.quit.set_text(tr("結束", "Quit"));
    let _ = m.lang_system.set_checked(lang == "system");
    let _ = m.lang_zh.set_checked(lang == "zh-TW");
    let _ = m.lang_en.set_checked(lang == "en");
    let _ = m.autostart.set_checked(app.autolaunch().is_enabled().unwrap_or(false));
}

pub(crate) fn change_language(app: &AppHandle, lang: &str) {
    if !["system", "zh-TW", "en"].contains(&lang) {
        return;
    }
    {
        let state = app.state::<AppState>();
        let mut c = state.config.lock().unwrap();
        c.language = lang.into();
        let _ = c.save(&state.config_path);
    }
    apply_menu_language(app);
    if let Some(win) = panel::window(app) {
        let width = panel::width(zh_of(&app.state::<AppState>().config.lock().unwrap()));
        if let (Ok(size), Ok(scale)) = (win.inner_size(), win.scale_factor()) {
            let _ = win.set_size(tauri::LogicalSize::new(width, size.height as f64 / scale));
            panel::place(&win);
        }
    }
    panel::emit(app, "settings-changed", ());
}

pub(crate) fn toggle_autostart(app: &AppHandle) {
    let al = app.autolaunch();
    if al.is_enabled().unwrap_or(false) {
        let _ = al.disable();
    } else {
        let _ = al.enable();
    }
    apply_menu_language(app);
    panel::emit(app, "settings-changed", ());
}

/// 建立右鍵選單與系統匣圖示（setup 內呼叫）
pub(crate) fn build_tray(app: &mut tauri::App, zh: bool, lang: &str) -> tauri::Result<()> {
    // 右鍵選單：立即重新整理／語言 ▸／開機自動啟動／結束
    let tr = |a: &'static str, b: &'static str| if zh { a } else { b };
    let refresh_item = MenuItem::with_id(app, "refresh", tr("立即重新整理", "Refresh now"), true, None::<&str>)?;
    let lang_system = CheckMenuItem::with_id(app, "lang:system", tr("跟隨系統", "System default"), true, lang == "system", None::<&str>)?;
    let lang_zh = CheckMenuItem::with_id(app, "lang:zh-TW", "繁體中文", true, lang == "zh-TW", None::<&str>)?;
    let lang_en = CheckMenuItem::with_id(app, "lang:en", "English", true, lang == "en", None::<&str>)?;
    let lang_menu = Submenu::with_items(app, tr("語言", "Language"), true, &[&lang_system, &lang_zh, &lang_en])?;
    let autostart = CheckMenuItem::with_id(
        app,
        "autostart",
        tr("開機自動啟動", "Start with Windows"),
        true,
        app.autolaunch().is_enabled().unwrap_or(false),
        None::<&str>,
    )?;
    let quit_item = MenuItem::with_id(app, "quit", tr("結束", "Quit"), true, None::<&str>)?;
    let sep1 = PredefinedMenuItem::separator(app)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(app, &[&refresh_item, &sep1, &lang_menu, &autostart, &sep2, &quit_item])?;
    app.manage(MenuItems {
        refresh: refresh_item,
        lang_menu,
        lang_system,
        lang_zh,
        lang_en,
        autostart,
        quit: quit_item,
    });

    TrayIconBuilder::with_id(TRAY_ID)
        .icon(Image::new_owned(ring::draw([None, None, None]), ring::SIZE, ring::SIZE))
        .tooltip("AIXAI Token Usage")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "refresh" => refresh_all(app),
            "autostart" => toggle_autostart(app),
            "quit" => app.exit(0),
            id => {
                if let Some(lang) = id.strip_prefix("lang:") {
                    change_language(app, lang);
                }
            }
        })
        .on_tray_icon_event(|tray, event| match event {
            TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } => panel::toggle(tray.app_handle()),
            TrayIconEvent::Enter { .. } => panel::hover(tray.app_handle(), true),
            TrayIconEvent::Leave { .. } => panel::hover(tray.app_handle(), false),
            _ => {}
        })
        .build(app)?;
    Ok(())
}
