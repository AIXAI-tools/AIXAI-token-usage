//! 額度數字收不收的規則（TASK-043，純函式）。
//! 官方查詢說了算；間接來源（狀態檔、其他分頁、Codex 本機紀錄）要先證明是同一個帳號，
//! 而且同一個窗口裡只能往上加。
//!
//! 為什麼：狀態檔的 email 是「寫檔當下登入誰」，數字卻可能是上一個帳號的；閒置分頁也會用舊數字重寫檔案。
use crate::cache::hide_idle_extras;
use crate::model::UsageWindow;

/// 重置時間相差這麼多秒以內算同一個窗口（Codex 實測會跳 1～349 秒）
const TOLERANCE: i64 = 600;
const DAY: i64 = 86_400;
const WEEK: i64 = 7 * DAY;
/// 各來源四捨五入方式不同，差 1% 以內不算變小
const ROUNDING: f64 = 1.0;

/// 這個帳號手上已經有的數字
pub struct Known<'a> {
    pub windows: &'a [UsageWindow],
    pub at: i64,
}

pub fn same_reset(a: i64, b: i64) -> bool {
    a.abs_diff(b) <= TOLERANCE as u64
}

/// Claude 每個帳號的每週重置固定 7 天一輪，「星期幾的幾點」各不相同，可以當帳號指紋
fn same_slot(a: i64, b: i64) -> bool {
    let d = a.saturating_sub(b).rem_euclid(WEEK);
    d.min(WEEK - d) <= TOLERANCE
}

fn same_window(a: &UsageWindow, b: &UsageWindow) -> bool {
    a.label == b.label && a.group == b.group
}

/// 主要的每週窗口何時重置（不含單一模型、不含分組）
pub fn week_reset(windows: &[UsageWindow]) -> Option<i64> {
    windows.iter().find(|w| w.label.kind == "weekly" && w.label.bucket.is_none() && w.group.is_none()).and_then(|w| w.resets_at)
}

/// 重置時間已過 → 當成 0%。保留 resets_at，之後還要拿來核對帳號
fn expire(w: &UsageWindow, now: i64) -> UsageWindow {
    let mut w = w.clone();
    if w.resets_at.is_some_and(|r| r <= now) {
        w.used_percent = 0.0;
        w.reset_done = true;
    }
    w
}

/// 新資料是不是這個帳號的
fn is_owner(provider: &str, known: &Known, others: &[i64], new: &[UsageWindow], now: i64) -> Result<bool, &'static str> {
    if provider == "antigravity" {
        // 每一組各有自己的每週窗口：用過、還沒到期的，重置時間就該一樣
        let differs = |n: &UsageWindow| {
            let old = known.windows.iter().find(|o| same_window(o, n));
            old.is_some_and(|o| o.used_percent >= 0.5 && o.resets_at.is_some_and(|a| a > now && !n.resets_at.is_some_and(|b| same_reset(a, b))))
        };
        return if new.iter().any(|n| n.label.kind == "weekly" && differs(n)) { Err("different weekly window") } else { Ok(true) };
    }
    let Some(mine) = week_reset(known.windows) else { return Ok(true) };
    let Some(theirs) = week_reset(new) else {
        // 沒有每週窗口可以核對，改看 5 小時窗口是不是同一個
        let same = new.iter().any(|n| known.windows.iter().any(|o| same_window(o, n) && matches!((o.resets_at, n.resets_at), (Some(a), Some(b)) if same_reset(a, b))));
        return if same { Ok(true) } else { Err("cannot confirm account") };
    };
    if provider != "claude" {
        // Codex 的一週從第一次使用起算，不是固定循環；舊窗口還沒到期就該是同一個
        return if same_reset(mine, theirs) || (mine <= now && theirs > mine) { Ok(true) } else { Err("different weekly window") };
    }
    if same_slot(mine, theirs) {
        return Ok(true);
    }
    let foreign = |r: i64| others.iter().any(|o| same_slot(*o, r));
    if foreign(theirs) {
        return Err("numbers belong to another account");
    }
    // 手上的才是別人的（以前掛錯的），或是太久沒更新、官方可能改了重置時間 → 改信新的
    if foreign(mine) || now.saturating_sub(known.at) >= DAY {
        return Ok(false);
    }
    Err("weekly reset does not match account")
}

/// 間接來源的數字。others＝其他 Claude 帳號的每週重置時間。
/// Ok＝要採用的完整窗口清單；Err＝不收的原因（寫紀錄檔用）
pub fn indirect(provider: &str, known: Option<Known>, others: &[i64], new: &[UsageWindow], now: i64) -> Result<Vec<UsageWindow>, &'static str> {
    let Some(known) = known else {
        let foreign = provider == "claude" && week_reset(new).is_some_and(|r| others.iter().any(|o| same_slot(*o, r)));
        return if foreign { Err("numbers belong to another account") } else { Ok(new.to_vec()) };
    };
    if !is_owner(provider, &known, others, new, now)? {
        return Ok(new.to_vec());
    }
    let mut out = Vec::with_capacity(new.len());
    for n in new {
        let mut w = n.clone();
        if let Some(o) = known.windows.iter().find(|o| same_window(o, n)) {
            let lower = n.used_percent + ROUNDING < o.used_percent;
            match (n.resets_at, o.resets_at) {
                (Some(nr), Some(or)) if same_reset(nr, or) => {
                    if !n.reset_done {
                        if lower {
                            return Err("lower than known in the same window");
                        }
                        w.used_percent = n.used_percent.max(o.used_percent);
                    }
                    w.resets_at = o.resets_at;
                }
                (Some(nr), Some(or)) if nr < or => return Err("older window"),
                (None, Some(or)) if or > now && lower => return Err("lower than known in the same window"),
                _ => {}
            }
        }
        out.push(w);
    }
    // 這個來源沒帶到的窗口（例如單一模型的每週額度）沿用原本的
    out.extend(known.windows.iter().filter(|o| !new.iter().any(|n| same_window(o, n))).map(|o| expire(o, now)));
    Ok(hide_idle_extras(out))
}

/// 間接來源不收時，值不值得馬上問官方：帳號對不上（可能換了帳號），或同一窗口一口氣少 20 以上（可能用了重置券）。
/// 只少一點的是閒置分頁的舊數字，不用問
pub fn worth_asking(provider: &str, known: &Known, others: &[i64], new: &[UsageWindow], now: i64) -> bool {
    !matches!(is_owner(provider, known, others, new, now), Ok(true)) || big_drop(known.windows, new)
}

/// 同一個窗口一次差這麼多，不像正常使用
const BIG_STEP: f64 = 20.0;

/// 同一個窗口裡，新的比舊的多幾個百分點
fn steps<'a>(known: &'a [UsageWindow], new: &'a [UsageWindow]) -> impl Iterator<Item = f64> + 'a {
    new.iter().filter(|n| !n.reset_done).filter_map(|n| {
        let same = |o: &&UsageWindow| same_window(o, n) && matches!((o.resets_at, n.resets_at), (Some(a), Some(b)) if same_reset(a, b));
        known.iter().find(same).map(|o| n.used_percent - o.used_percent)
    })
}

/// 一口氣變少：可能用了重置券
pub fn big_drop(known: &[UsageWindow], new: &[UsageWindow]) -> bool {
    steps(known, new).any(|d| d <= -BIG_STEP)
}

/// 一口氣變多：用了重置券之後，閒置分頁會把用券前的高數字寫回來
pub fn big_rise(known: &[UsageWindow], new: &[UsageWindow]) -> bool {
    steps(known, new).any(|d| d >= BIG_STEP)
}

/// 官方查詢的數字照收，只做兩件事：同一個窗口的重置時間沿用舊的（避免差幾秒被當成新窗口）；
/// keep_scoped＝官方這次沒給單一模型清單，沿用上次的
pub fn steady(known: &[UsageWindow], new: &mut Vec<UsageWindow>, keep_scoped: bool, now: i64) {
    for n in new.iter_mut() {
        let Some(o) = known.iter().find(|o| same_window(o, n)) else { continue };
        // 兩邊都是 0% 時窗口還沒開始，重置時間會一直往後滑，不固定
        if let (Some(a), Some(b), true) = (n.resets_at, o.resets_at, n.used_percent > 0.0 || o.used_percent > 0.0) {
            if same_reset(a, b) {
                n.resets_at = Some(b);
            }
        }
    }
    if keep_scoped {
        let kept: Vec<_> = known.iter().filter(|o| o.label.bucket.is_some() && !new.iter().any(|n| same_window(o, n))).map(|o| expire(o, now)).collect();
        new.extend(hide_idle_extras(kept));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::WindowLabel;

    const NOW: i64 = 1_798_186_000; // 2026-12-25 16:06:40（台灣）
    const HOUR: i64 = 3600;
    /// 三個帳號的每週重置時間（和真實情況一樣各不相同）
    const IST: i64 = NOW + 4 * DAY + 5 * HOUR;
    const RUBY: i64 = NOW + DAY + 4 * HOUR;
    const AIXA: i64 = NOW + 5 * DAY + 13 * HOUR;

    fn five(used: f64, reset: i64) -> UsageWindow { UsageWindow::new(WindowLabel::from_minutes(300, None), used, Some(reset)) }
    fn week(used: f64, reset: i64) -> UsageWindow { UsageWindow::new(WindowLabel::from_minutes(10080, None), used, Some(reset)) }
    fn model(used: f64, reset: i64) -> UsageWindow { UsageWindow::new(WindowLabel::from_minutes(10080, Some("Fable".into())), used, Some(reset)) }
    fn claude(known: &[UsageWindow], others: &[i64], new: &[UsageWindow]) -> Result<Vec<UsageWindow>, &'static str> {
        indirect("claude", Some(Known { windows: known, at: NOW - 60 }), others, new, NOW)
    }
    fn used(w: &[UsageWindow]) -> Vec<f64> { w.iter().map(|w| w.used_percent).collect() }

    #[test]
    fn idle_tab_cannot_pull_numbers_down() {
        // 12-25 真實順序：37 → 33 → 38
        let r = NOW + 3 * HOUR;
        let a = claude(&[five(30.0, r), week(47.0, IST)], &[RUBY], &[five(37.0, r), week(48.0, IST)]).unwrap();
        assert_eq!(used(&a), [37.0, 48.0]);
        assert!(claude(&a, &[RUBY], &[five(33.0, r), week(48.0, IST)]).is_err());
        assert_eq!(used(&claude(&a, &[RUBY], &[five(38.0, r + 5), week(48.0, IST)]).unwrap()), [38.0, 48.0]);
        // 差 1% 以內是四捨五入，取大的；重置時間沿用手上的
        let b = claude(&a, &[], &[five(36.5, r + 300), week(48.0, IST - 1)]).unwrap();
        assert_eq!((used(&b), b[0].resets_at, b[1].resets_at), (vec![37.0, 48.0], Some(r), Some(IST)));
    }

    #[test]
    fn swapped_account_numbers_are_refused_both_ways() {
        // 12-25 16:07 真實情況：檔案寫 ruby，數字是 ist 的（ruby 的重置比較早）
        let ruby = [five(62.0, NOW + 200), week(24.0, RUBY)];
        assert!(claude(&ruby, &[IST, AIXA], &[five(6.0, NOW + 4 * HOUR), week(1.0, IST)]).is_err());
        // 反過來：檔案寫 ist，數字是 ruby 的
        let ist = [five(6.0, NOW + 4 * HOUR), week(1.0, IST)];
        assert!(claude(&ist, &[RUBY, AIXA], &[five(62.0, NOW + 200), week(24.0, RUBY)]).is_err());
        // 第一次看到的帳號：數字和別的已知帳號同一個重置時段 → 不收；沒見過的時段 → 收
        assert!(indirect("claude", None, &[IST], &[week(69.0, IST)], NOW).is_err());
        assert!(indirect("claude", None, &[IST], &[week(69.0, RUBY)], NOW).is_ok());
    }

    #[test]
    fn agy_groups_are_checked_one_by_one() {
        let w = |group: &str, base: UsageWindow| UsageWindow { group: Some(group.into()), ..base };
        let known = [w("Gemini", five(10.0, NOW + HOUR)), w("Gemini", week(12.0, IST)), w("Claude and GPT", week(50.0, RUBY))];
        let go = |new: &[UsageWindow], now: i64| indirect("antigravity", Some(Known { windows: &known, at: NOW - 60 }), &[], new, now);
        let new = [w("Gemini", five(11.5, NOW + HOUR + 20)), w("Gemini", week(12.4, IST)), w("Claude and GPT", week(51.0, RUBY))];
        assert_eq!(used(&go(&new, NOW).unwrap()), [11.5, 12.4, 51.0]);
        // 只要有一組的每週重置對不上，就可能是別的帳號：全部不收，去問官方
        let other = [w("Gemini", week(12.4, IST)), w("Claude and GPT", week(51.0, AIXA))];
        assert!(go(&other, NOW).is_err());
        assert!(worth_asking("antigravity", &Known { windows: &known, at: NOW }, &[], &other, NOW));
        // 那一組的舊窗口已經到期，新的重置時間是正常的；沒帶到的 5 小時窗口沿用
        assert_eq!(go(&other, RUBY + 60).unwrap().len(), 3);
        // 閒置視窗的舊數字不收，也不用問
        let idle = [w("Gemini", week(9.0, IST))];
        assert!(go(&idle, NOW).is_err() && !worth_asking("antigravity", &Known { windows: &known, at: NOW }, &[], &idle, NOW));
    }

    #[test]
    fn wrong_or_stale_card_can_recover() {
        // 手上的 ruby 早就被掛成 ist 的 → 改信新的，舊窗口一個都不留
        let wrong = [week(1.0, IST), model(50.0, IST)];
        assert_eq!(used(&claude(&wrong, &[IST], &[week(25.0, RUBY)]).unwrap()), [25.0]);
        // 官方改了重置時間：一天內先不信，超過一天就採用
        let old = [week(40.0, AIXA)];
        let at = |age: i64| indirect("claude", Some(Known { windows: &old, at: NOW - age }), &[IST], &[week(3.0, RUBY)], NOW);
        assert!(at(HOUR).is_err());
        assert_eq!(used(&at(DAY).unwrap()), [3.0]);
        // 再久也不收別人的
        assert!(indirect("claude", Some(Known { windows: &old, at: 0 }), &[IST], &[week(3.0, IST)], NOW).is_err());
    }

    #[test]
    fn new_and_old_cycles() {
        let known = [five(90.0, NOW - 60), week(80.0, NOW - 60), model(56.0, NOW - 60)];
        // 新週期：收；過期的單一模型窗口歸零後不顯示
        let w = claude(&known, &[], &[five(2.0, NOW + 5 * HOUR), week(1.0, NOW - 60 + WEEK)]).unwrap();
        assert_eq!(used(&w), [2.0, 1.0]);
        // 上一個週期的舊資料：不收
        assert!(claude(&w, &[], &[five(90.0, NOW - 60), week(80.0, NOW - 60)]).is_err());
        // 狀態檔自己標成已重置（同一窗口）→ 收 0%
        let mut done = week(0.0, NOW - 60);
        done.reset_done = true;
        assert_eq!(used(&claude(&known, &[], &[done]).unwrap()), [0.0, 0.0]);
        // 狀態檔拿掉了每週窗口：5 小時對得上才收，並保留每週
        let known = [five(10.0, NOW + HOUR), week(80.0, IST), model(56.0, IST)];
        assert_eq!(used(&claude(&known, &[], &[five(12.0, NOW + HOUR)]).unwrap()), [12.0, 80.0, 56.0]);
        assert!(claude(&known, &[], &[five(12.0, NOW + 4 * HOUR)]).is_err());
    }

    #[test]
    fn codex_log_must_match_the_weekly_window() {
        let try_new = |known_reset: i64, new: UsageWindow| indirect("codex", Some(Known { windows: &[week(59.0, known_reset)], at: NOW }), &[], &[new], NOW);
        assert!(try_new(IST, week(41.0, IST)).is_err()); // 12-18 真實情況：59% 被舊的 41% 蓋掉
        assert_eq!(used(&try_new(IST, week(60.0, IST + 349)).unwrap()), [60.0]);
        assert!(try_new(IST, week(60.0, RUBY)).is_err());
        assert_eq!(used(&try_new(NOW - 60, week(2.0, RUBY)).unwrap()), [2.0]); // 舊窗口到期後的新窗口
    }

    #[test]
    fn official_numbers_always_win_but_keep_reset_time() {
        let known = [five(98.0, NOW + HOUR), week(55.0, IST), model(56.0, IST)];
        let mut new = vec![five(3.0, NOW + 5 * HOUR), week(0.0, IST + 1)]; // 12-25 15:59 官方重置
        steady(&known, &mut new, false, NOW);
        assert_eq!((used(&new), new[1].resets_at), (vec![3.0, 0.0], Some(IST)));
        let mut new = vec![week(56.0, IST)];
        steady(&known, &mut new, true, NOW);
        assert_eq!(used(&new), [56.0, 56.0]);
        // 都是 0%：時間照新的，不固定
        let mut new = vec![five(0.0, NOW + 5 * HOUR + 300)];
        steady(&[five(0.0, NOW + 5 * HOUR)], &mut new, false, NOW);
        assert_eq!(new[0].resets_at, Some(NOW + 5 * HOUR + 300));
    }

    /// 用真實歷史重播：AITOKEN_REPLAY=<events.json> cargo test -- --ignored replay_real_history --nocapture
    /// events.json：[{provider, account, source, t, used, reset}]，依時間排序（產生方式見 TASK-043-report.md）
    #[test]
    #[ignore]
    fn replay_real_history() {
        let text = std::fs::read_to_string(std::env::var("AITOKEN_REPLAY").unwrap()).unwrap();
        let events: Vec<serde_json::Value> = serde_json::from_str(&text).unwrap();
        let mut state: std::collections::HashMap<String, (Vec<UsageWindow>, i64)> = Default::default();
        let (mut taken, mut refused, mut wrong) = (0, 0, 0);
        for (i, e) in events.iter().enumerate() {
            let (p, a, t) = (e["provider"].as_str().unwrap(), e["account"].as_str().unwrap(), e["t"].as_i64().unwrap());
            let key = format!("{p}:{a}");
            let mut new = vec![week(e["used"].as_f64().unwrap(), e["reset"].as_i64().unwrap())];
            if e["source"] == "live" {
                if let Some((k, _)) = state.get(&key) { steady(k, &mut new, false, t); }
                state.insert(key, (new, t));
                continue;
            }
            let others: Vec<i64> = state.iter().filter(|(k, _)| k.starts_with("claude:") && **k != key).filter_map(|(_, v)| week_reset(&v.0)).collect();
            let known = state.get(&key).map(|(w, at)| Known { windows: w, at: *at });
            let had = state.get(&key).map(|(w, _)| w[0].used_percent);
            match indirect(p, known, &others, &new, t) {
                Ok(w) => { taken += 1; state.insert(key, (w, t)); }
                Err(why) => {
                    refused += 1;
                    let next = events[i + 1..].iter().find(|n| n["provider"] == e["provider"] && n["account"] == e["account"] && n["source"] == "live");
                    // 下一次官方查到的是同一窗口、而且不比它高 → 其實是對的，算誤擋
                    let bad = next.is_some_and(|n| same_reset(n["reset"].as_i64().unwrap(), new[0].resets_at.unwrap()) && n["used"].as_f64().unwrap() <= new[0].used_percent && had.is_some_and(|h| h < new[0].used_percent));
                    wrong += i32::from(bad);
                    println!("{} {a} 手上 {had:?} 來的 {} 下一次官方 {:?} → 擋（{why}）{}", e["at"], new[0].used_percent, next.map(|n| n["used"].clone()), if bad { "誤擋" } else { "" });
                }
            }
        }
        println!("間接來源：採用 {taken}、擋掉 {refused}、其中誤擋 {wrong}");
        assert_eq!(wrong, 0);
    }
}
