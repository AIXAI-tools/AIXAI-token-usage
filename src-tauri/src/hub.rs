//! 額度中樞（TASK-045）：cache、offline、snapshot 只有這裡能寫。
//! 鎖的順序固定 config → cache → offline → snapshot → gate。
//! 鎖裡只改記憶體（頂多寫一行紀錄檔）：不讀寫資料檔、不送事件、不發通知、不碰視窗，
//! 否則背景執行緒拿著鎖等主執行緒、主執行緒又在等這把鎖，就會整個卡死。
use crate::cache::{self, Cache, Offline};
use crate::config::Config;
use crate::model::{now_epoch, Provider, Reason, Snapshot, UsageWindow};
use crate::snapshot::{from_cache, settle, with_offline, Fetched};
use crate::state::AppState;
use crate::tabstatus::{self, Tab};
use crate::merge;
use std::collections::HashMap;

/// 一次拿到的全部額度資料。設定唯讀：要改設定，先在 config 的鎖裡改好存檔，再呼叫 touch
pub(crate) struct Quota<'a> {
    pub(crate) cfg: &'a Config,
    pub(crate) cache: &'a mut Cache,
    pub(crate) offline: &'a mut Offline,
    pub(crate) snap: &'a mut Snapshot,
}

/// 改額度資料的唯一入口：改完依設定重排卡片，序號加一（前端只收序號比較大的）
pub(crate) fn with_quota<T>(state: &AppState, f: impl FnOnce(&mut Quota) -> T) -> T {
    let cfg = state.config.lock().unwrap();
    let mut cache = state.cache.lock().unwrap();
    let mut offline = state.offline.lock().unwrap();
    let mut snap = state.snapshot.lock().unwrap();
    let mut q = Quota { cfg: &cfg, cache: &mut cache, offline: &mut offline, snap: &mut snap };
    let out = f(&mut q);
    arrange(&mut q, &state.gate.lock().unwrap());
    q.snap.rev += 1;
    out
}

/// 設定或「查詢中」變了：重排卡片
pub(crate) fn touch(state: &AppState) {
    with_quota(state, |_| {});
}

/// 帳號的有無、順序、名稱、顯示都以目前設定為準，不看查詢當時的，所以查詢途中改的不會被蓋回來
fn arrange(q: &mut Quota, gate: &Gate) {
    let mut cards = std::mem::take(&mut q.snap.providers);
    let away: Vec<Provider> = cards.iter().filter(|p| p.offline).cloned().collect();
    let order = |p: &Provider| q.cfg.accounts.iter().position(|a| a.id == p.key);
    cards.retain(|p| !p.offline && order(p).is_some());
    cards.sort_by_key(order);
    for p in &mut cards {
        if let Some(a) = q.cfg.accounts.iter().find(|a| a.id == p.key) {
            p.name = a.name.clone();
            p.visible = a.visible;
        }
        let switched = p.reason.as_ref().is_some_and(|r| r.key == "agy_switched");
        p.refreshing = p.visible && !switched && gate.is_busy(&p.id);
    }
    q.snap.providers = with_offline(cards, q.offline, &q.cfg.offline_hidden, now_epoch());
    // 在別的分頁使用中的帳號也要知道是不是正在用
    for p in q.snap.providers.iter_mut().filter(|p| p.offline) {
        if let (Some(old), Some(at)) = (away.iter().find(|o| o.key == p.key), p.as_of) {
            p.used_at = used_at(old, p, at);
        }
    }
    q.snap.refreshing = !gate.idle();
}

/// 兩次數字隔超過這麼久（秒），看不出是什麼時候用的，不算「剛剛在用」
const USED_GAP: i64 = 15 * 60;

/// 有沒有哪一條額度的用量上升。重置、用券會讓數字變小，不算
fn rose(old: &[UsageWindow], new: &[UsageWindow]) -> bool {
    new.iter().any(|n| old.iter().any(|o| o.label == n.label && o.group == n.group && n.used_percent > o.used_percent + 0.01))
}

/// 用量最後一次上升的時間：這次有上升就是 at，沒有就沿用；換了帳號重新算
fn used_at(old: &Provider, new: &Provider, at: i64) -> Option<i64> {
    if old.account_full != new.account_full {
        return None;
    }
    let recent = old.as_of.is_some_and(|t| at - t <= USED_GAP);
    if recent && rose(&old.windows, &new.windows) { Some(at) } else { old.used_at }
}

/// 一個帳號這次的結果
pub(crate) enum Reading {
    /// 不用查（隱藏中、或 agy 已換成別的帳號）：用手上的數字，附上原因
    Keep(Option<Reason>),
    Queried(Fetched),
}

/// 只換這一個帳號。查詢途中帳號被移除 → 丟掉，回傳 None。now＝開始查的時間
pub(crate) fn apply(state: &AppState, key: &str, removable: bool, reading: Reading, now: i64) -> Option<Provider> {
    with_quota(state, |q| {
        let a = q.cfg.accounts.iter().find(|a| a.id == key)?;
        let mut p = match reading {
            Reading::Keep(reason) => from_cache(a, removable, q.cache, reason, now),
            Reading::Queried(f) => {
                q.snap.updated_at = Some(now_epoch());
                settle(a, removable, f, q.cache, q.offline, now)
            }
        };
        match q.snap.providers.iter_mut().find(|x| x.key == key) {
            Some(x) => {
                p.used_at = used_at(x, &p, p.as_of.unwrap_or(now));
                *x = p.clone();
            }
            None => q.snap.providers.push(p.clone()),
        }
        Some(p)
    })
}

/// 間接來源（狀態檔、對話紀錄尾段）套用的結果
#[derive(Debug, PartialEq)]
pub(crate) enum Verdict {
    /// 沒有比手上的新，或是閒置分頁的舊數字
    Ignored,
    /// 比較新，但數字一樣：只更新了資料時間
    Same,
    Changed,
    /// 不收，而且看起來帳號或額度變了，該問官方
    AskOfficial,
}

/// 用間接來源更新目前帳號的卡片。官方查得到時來源照樣標「即時」，不會一直在「即時」和「狀態列」之間跳
pub(crate) fn apply_indirect(state: &AppState, key: &str, at: i64, windows: &[UsageWindow], now: i64) -> Verdict {
    with_quota(state, |q| {
        let Some(a) = q.cfg.accounts.iter().find(|a| a.id == key) else { return Verdict::Ignored };
        // 還沒有這個帳號的數字可以核對：等官方查詢
        let Some(entry) = q.cache.get_mut(key) else { return Verdict::Ignored };
        if at <= entry.queried_at || at > now + 60 || windows.is_empty() {
            return Verdict::Ignored;
        }
        let others: Vec<i64> = if a.provider == "claude" { q.offline.iter().filter_map(|o| merge::week_reset(&o.windows)).collect() } else { vec![] };
        let known = || merge::Known { windows: &entry.windows, at: entry.queried_at };
        let merged = match merge::indirect(&a.provider, Some(known()), &others, windows, now) {
            Ok(w) if merge::big_rise(&entry.windows, &w) => return Verdict::AskOfficial,
            Ok(w) => w,
            Err(_) if merge::worth_asking(&a.provider, &known(), &others, windows, now) => return Verdict::AskOfficial,
            Err(_) => return Verdict::Ignored,
        };
        let changed = merged != entry.windows;
        entry.windows = merged.clone();
        entry.queried_at = at;
        if let Some(p) = q.snap.providers.iter_mut().find(|p| p.key == key) {
            if p.status != "ok" || p.source.as_deref() != Some("live") {
                let source = match a.provider.as_str() {
                    "claude" => "statusline",
                    "codex" => "local_log",
                    _ => "live", // agy 狀態列給的就是官方剛回報的數字
                };
                p.source = Some(source.into());
            }
            p.status = "ok".into();
            p.reason = None;
            if p.as_of.is_some_and(|t| at - t <= USED_GAP) && rose(&p.windows, &merged) {
                p.used_at = Some(at);
            }
            p.as_of = Some(at);
            p.windows = merged;
        }
        if changed { Verdict::Changed } else { Verdict::Same }
    })
}

/// 換出去的帳號如果在別的分頁（獨立設定資料夾）使用中，改用那個分頁寫的數字。回傳數字有沒有變（只更新時間的不算）
pub(crate) fn apply_tabs(state: &AppState, tabs: &[Tab], now: i64) -> bool {
    with_quota(state, |q| {
        let current: Vec<i64> = q.snap.providers.iter().filter(|p| p.id == "claude" && !p.offline).filter_map(|p| merge::week_reset(&p.windows)).collect();
        let before: Vec<_> = q.offline.iter().map(|o| o.windows.clone()).collect();
        tabstatus::merge(q.offline, &current, tabs, now);
        q.offline.iter().map(|o| &o.windows).ne(&before)
    })
}

/// 已經寫進檔案的內容；這把鎖同時保證一次只有一條執行緒在寫，舊的不會蓋掉新的
#[derive(Default)]
pub(crate) struct Saved {
    cache: Option<Cache>,
    offline: Option<Offline>,
}

/// 有變才寫檔。不可在 with_quota 裡面呼叫
pub(crate) fn save(state: &AppState) {
    let mut saved = state.saved.lock().unwrap();
    let cache = state.cache.lock().unwrap().clone();
    if saved.cache.as_ref() != Some(&cache) {
        cache::save(&state.cache_path, &cache);
        saved.cache = Some(cache);
    }
    let offline = state.offline.lock().unwrap().clone();
    if saved.offline.as_ref() != Some(&offline) {
        cache::save_offline(&state.offline_path, &offline);
        saved.offline = Some(offline);
    }
}

/// 每一家同時間最多一條查詢。值＝查完要不要再查一次
#[derive(Default)]
pub(crate) struct Gate(HashMap<&'static str, bool>);

impl Gate {
    /// true＝由呼叫的人去查；false＝已經在查了。again＝查詢途中設定變了，查完要再查一次（連要幾次都只多查一次）
    pub(crate) fn begin(&mut self, family: &'static str, again: bool) -> bool {
        match self.0.get_mut(family) {
            Some(more) => {
                *more |= again;
                false
            }
            None => {
                self.0.insert(family, false);
                true
            }
        }
    }

    /// 查完一次。true＝還要再查一次；false＝結束，讓出位置
    pub(crate) fn finish(&mut self, family: &'static str) -> bool {
        let more = self.0.get_mut(family).is_some_and(std::mem::take);
        if !more {
            self.0.remove(family);
        }
        more
    }

    /// 查詢的執行緒意外中斷：讓出位置，不然這一家會永遠停在「查詢中」
    pub(crate) fn release(&mut self, family: &'static str) {
        self.0.remove(family);
    }

    pub(crate) fn is_busy(&self, family: &str) -> bool {
        self.0.contains_key(family)
    }

    pub(crate) fn idle(&self) -> bool {
        self.0.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::OfflineEntry;
    use crate::model::{UsageWindow, WindowLabel};
    use crate::state::test_state;

    const NOW: i64 = 1_800_000_000;
    const DAY: i64 = 86_400;

    fn week(used: f64, reset: i64) -> Vec<UsageWindow> {
        vec![UsageWindow::new(WindowLabel::from_minutes(10080, None), used, Some(reset))]
    }
    fn live(email: &str, used: f64, reset: i64) -> Reading {
        Reading::Queried(Fetched { email: Some(email.into()), as_of: None, outcome: Ok((week(used, reset), "live")), keep_scoped: false })
    }
    fn keys(state: &AppState) -> Vec<String> {
        state.snapshot.lock().unwrap().providers.iter().map(|p| p.key.clone()).collect()
    }
    fn card(state: &AppState, key: &str) -> Provider {
        state.snapshot.lock().unwrap().providers.iter().find(|p| p.key == key).unwrap().clone()
    }

    #[test]
    fn account_removed_during_query_stays_removed() {
        let state = test_state("hub-removed");
        apply(&state, "codex:default", false, live("c@example.invalid", 10.0, NOW + DAY), NOW);
        assert_eq!(keys(&state), ["codex:default"]);
        // 查詢途中移除
        state.config.lock().unwrap().accounts.retain(|a| a.id != "codex:default");
        with_quota(&state, |q| q.cache.remove("codex:default"));
        assert!(keys(&state).is_empty());
        assert!(apply(&state, "codex:default", false, live("c@example.invalid", 20.0, NOW + DAY), NOW).is_none());
        assert!(keys(&state).is_empty() && state.cache.lock().unwrap().is_empty());
    }

    #[test]
    fn rename_and_hide_during_query_survive_the_old_result() {
        let state = test_state("hub-rename");
        apply(&state, "claude:default", false, live("a@example.invalid", 10.0, NOW + DAY), NOW);
        {
            let mut cfg = state.config.lock().unwrap();
            let a = cfg.find_mut("claude:default").unwrap();
            a.name = "新名稱".into();
            a.visible = false;
        }
        apply(&state, "claude:default", false, live("a@example.invalid", 20.0, NOW + DAY), NOW);
        let p = card(&state, "claude:default");
        assert_eq!((p.name.as_str(), p.visible, p.windows[0].used_percent), ("新名稱", false, 20.0));
    }

    #[test]
    fn login_swap_shows_new_account_and_offline_card_together() {
        let state = test_state("hub-swap");
        apply(&state, "claude:default", false, live("a@example.invalid", 30.0, NOW + DAY), NOW);
        let rev = state.snapshot.lock().unwrap().rev;
        apply(&state, "claude:default", false, live("b@example.invalid", 5.0, NOW + 3 * DAY), NOW);
        let snap = state.snapshot.lock().unwrap().clone();
        assert_eq!(snap.rev, rev + 1); // 同一次更新裡就有兩張卡
        assert_eq!(snap.providers.len(), 2);
        assert_eq!(snap.providers[0].account_full.as_deref(), Some("b@example.invalid"));
        assert!(snap.providers[1].offline);
        assert_eq!(snap.providers[1].key, format!("offline:{}", cache::offline_id("a@example.invalid")));
    }

    #[test]
    fn forgotten_offline_account_does_not_come_back() {
        let state = test_state("hub-forget");
        *state.offline.lock().unwrap() = vec![OfflineEntry { email: "old@example.invalid".into(), queried_at: NOW - DAY, windows: week(50.0, NOW + DAY), from_tab: false }];
        apply(&state, "claude:default", false, live("a@example.invalid", 10.0, NOW + 2 * DAY), NOW);
        assert_eq!(keys(&state).len(), 2);
        with_quota(&state, |q| cache::forget_offline(q.offline, &cache::offline_id("old@example.invalid")));
        // 忘記之前就開始的那次查詢，結果現在才回來
        apply(&state, "claude:default", false, live("a@example.invalid", 11.0, NOW + 2 * DAY), NOW);
        assert_eq!(keys(&state), ["claude:default"]);
        save(&state);
        assert!(cache::load_offline(&state.offline_path).is_empty());
        assert_eq!(cache::load(&state.cache_path), *state.cache.lock().unwrap());
    }

    #[test]
    fn cards_follow_config_order_whoever_answers_first() {
        let state = test_state("hub-order");
        for key in ["claude:default", "codex:default"] {
            apply(&state, key, false, live("a@example.invalid", 10.0, NOW + DAY), NOW);
        }
        assert_eq!(keys(&state), ["codex:default", "claude:default"]);
    }

    const IND: &str = "claude:default";
    fn status(state: &AppState, at: i64, used: f64, reset: i64) -> Verdict {
        apply_indirect(state, IND, at, &week(used, reset), at)
    }

    #[test]
    fn live_numbers_only_go_up_and_keep_the_live_mark() {
        let state = test_state("hub-indirect");
        assert_eq!(status(&state, NOW, 10.0, NOW + DAY), Verdict::Ignored); // 還沒有官方數字可以核對
        apply(&state, IND, false, live("a@example.invalid", 40.0, NOW + DAY), NOW);
        assert_eq!(status(&state, NOW, 50.0, NOW + DAY), Verdict::Ignored); // 沒有比較新
        assert_eq!(status(&state, NOW + 5, 42.0, NOW + DAY + 100), Verdict::Changed);
        assert_eq!(status(&state, NOW + 6, 42.0, NOW + DAY), Verdict::Same);
        assert_eq!(status(&state, NOW + 7, 35.0, NOW + DAY), Verdict::Ignored); // 閒置分頁的舊數字
        let p = card(&state, IND);
        assert_eq!((p.source.as_deref(), p.as_of, p.windows[0].used_percent), (Some("live"), Some(NOW + 6), 42.0));
        assert_eq!(state.cache.lock().unwrap()[IND].queried_at, NOW + 6);
    }

    #[test]
    fn doubtful_live_numbers_ask_official_instead() {
        let state = test_state("hub-doubt");
        apply(&state, IND, false, live("a@example.invalid", 40.0, NOW + DAY), NOW);
        assert_eq!(status(&state, NOW + 5, 10.0, NOW + DAY), Verdict::AskOfficial); // 可能用了重置券
        assert_eq!(status(&state, NOW + 5, 45.0, NOW + 3 * DAY), Verdict::AskOfficial); // 別的帳號的每週重置時間
        assert_eq!(status(&state, NOW + 5, 60.0, NOW + DAY), Verdict::AskOfficial); // 用券前的高數字又被寫回來
        assert_eq!(card(&state, IND).windows[0].used_percent, 40.0);
    }

    #[test]
    fn older_official_answer_does_not_roll_back_newer_live_numbers() {
        let state = test_state("hub-older-official");
        apply(&state, IND, false, live("a@example.invalid", 40.0, NOW + DAY), NOW);
        assert_eq!(status(&state, NOW + 5, 45.0, NOW + DAY), Verdict::Changed);
        // NOW+3 就開始查，結果現在才回來
        apply(&state, IND, false, live("a@example.invalid", 41.0, NOW + DAY), NOW + 3);
        let p = card(&state, IND);
        assert_eq!((p.source.as_deref(), p.as_of, p.windows[0].used_percent), (Some("live"), Some(NOW + 5), 45.0));
        // 查詢途中收過即時數字，但官方一口氣少很多＝用了重置券，照官方
        apply(&state, IND, false, live("a@example.invalid", 2.0, NOW + DAY), NOW + 4);
        assert_eq!(card(&state, IND).windows[0].used_percent, 2.0);
        apply(&state, IND, false, live("a@example.invalid", 45.0, NOW + DAY), NOW + 8);
        // 之後才開始的查詢：官方說變少就是變少
        apply(&state, IND, false, live("a@example.invalid", 20.0, NOW + DAY), NOW + 10);
        assert_eq!(card(&state, IND).windows[0].used_percent, 20.0);
    }

    #[test]
    fn used_at_moves_only_when_usage_rises() {
        let state = test_state("hub-used-at");
        let used = |state: &AppState| card(state, IND).used_at;
        let ask = |email: &str, v: f64, at: i64| drop(apply(&state, IND, false, live(email, v, NOW + DAY), at));
        ask("a@example.invalid", 40.0, NOW);
        assert_eq!(used(&state), None); // 第一次看到，不知道什麼時候用的
        ask("a@example.invalid", 40.0, NOW + 300);
        assert_eq!(used(&state), None);
        ask("a@example.invalid", 41.0, NOW + 600);
        assert_eq!(used(&state), Some(NOW + 600));
        assert_eq!(status(&state, NOW + 650, 42.0, NOW + DAY), Verdict::Changed);
        assert_eq!(status(&state, NOW + 700, 42.0, NOW + DAY), Verdict::Same); // 閒置分頁重寫同一份
        assert_eq!(used(&state), Some(NOW + 650));
        // 查失敗：沿用。用券變少：不算用
        apply(&state, IND, false, Reading::Queried(Fetched { email: None, as_of: None, outcome: Err(Reason::new("timeout")), keep_scoped: false }), NOW + 800);
        ask("a@example.invalid", 2.0, NOW + 900);
        assert_eq!(used(&state), Some(NOW + 650));
        // 隔太久才又看到上升（例如睡眠醒來）：看不出什麼時候用的
        ask("a@example.invalid", 9.0, NOW + 9000);
        assert_eq!(used(&state), Some(NOW + 650));
        // 換帳號重新算
        ask("b@example.invalid", 50.0, NOW + 9100);
        assert_eq!(used(&state), None);
    }

    #[test]
    fn account_used_in_another_tab_counts_as_in_use() {
        let state = test_state("hub-tab-used");
        *state.offline.lock().unwrap() = vec![OfflineEntry { email: "b@example.invalid".into(), queried_at: NOW, windows: week(50.0, NOW + DAY), from_tab: true }];
        touch(&state);
        let key = format!("offline:{}", cache::offline_id("b@example.invalid"));
        assert_eq!(card(&state, &key).used_at, None);
        with_quota(&state, |q| (q.offline[0].queried_at, q.offline[0].windows) = (NOW + 60, week(51.0, NOW + DAY)));
        assert_eq!(card(&state, &key).used_at, Some(NOW + 60));
        touch(&state); // 沒有新數字：沿用
        assert_eq!(card(&state, &key).used_at, Some(NOW + 60));
    }

    #[test]
    fn gate_allows_one_query_and_one_repeat() {
        let mut g = Gate::default();
        assert!(g.begin("claude", false));
        assert!(g.begin("codex", false)); // 別家不受影響
        assert!(!g.begin("claude", false)); // 定時或手動：正在查就不多查
        assert!(!g.finish("claude"));
        assert!(g.begin("claude", true));
        for _ in 0..5 {
            assert!(!g.begin("claude", true));
        }
        assert!(g.finish("claude")); // 只多查一次
        assert!(g.is_busy("claude") && !g.finish("claude"));
        assert!(!g.is_busy("claude") && g.is_busy("codex") && !g.idle());
    }

    #[test]
    fn only_the_busy_family_is_marked_refreshing() {
        let state = test_state("hub-busy");
        for key in ["claude:default", "codex:default"] {
            apply(&state, key, false, live("a@example.invalid", 10.0, NOW + DAY), NOW);
        }
        state.gate.lock().unwrap().begin("claude", false);
        touch(&state);
        assert!(card(&state, "claude:default").refreshing && !card(&state, "codex:default").refreshing);
        assert!(state.snapshot.lock().unwrap().refreshing);
        state.gate.lock().unwrap().finish("claude");
        touch(&state);
        assert!(!card(&state, "claude:default").refreshing && !state.snapshot.lock().unwrap().refreshing);
    }
}
