//! 什麼時候去問 agy 的額度（TASK-048，純邏輯）。
//! agy 工作時會一直寫對話紀錄：有寫就去問，兩次至少隔 gap；停了 KEEP 這麼久就關掉常駐查詢。
use std::time::{Duration, Instant};

/// 開始有動靜時先等一下：簡短的回答通常幾秒內結束，等它扣完額度再問
const SETTLE: Duration = Duration::from_secs(3);
/// 停這麼久就當作沒人在用
const KEEP: Duration = Duration::from_secs(3 * 60);

#[derive(Default)]
pub struct Pulse {
    seen: Option<Instant>,
    due: Option<Instant>,
    asked: Option<Instant>,
}

#[derive(Debug, PartialEq)]
pub enum Step {
    Wait,
    Ask,
    Stop,
}

impl Pulse {
    /// agy 有動靜
    pub fn seen(&mut self, now: Instant, gap: Duration) {
        self.seen = Some(now);
        if self.due.is_none() {
            let soon = now + SETTLE;
            self.due = Some(self.asked.map_or(soon, |t| soon.max(t + gap)));
        }
    }

    pub fn step(&mut self, now: Instant) -> Step {
        if self.due.is_some_and(|t| t <= now) {
            self.due = None;
            self.asked = Some(now);
            return Step::Ask;
        }
        if self.due.is_none() && self.seen.is_some_and(|t| now >= t + KEEP) {
            self.seen = None;
            return Step::Stop;
        }
        Step::Wait
    }

    /// 多久之後要再看一次；None＝沒人在用，等事件就好
    pub fn wait(&self, now: Instant) -> Option<Duration> {
        self.due.or(self.seen.map(|t| t + KEEP)).map(|t| t.saturating_duration_since(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GAP: Duration = Duration::from_secs(20);

    /// 每秒走一步，events＝有動靜的秒數。回傳問的時間與關閉的時間
    fn play(events: &[u64], until: u64) -> (Vec<u64>, Vec<u64>) {
        let (start, mut p) = (Instant::now(), Pulse::default());
        let (mut asks, mut stops) = (vec![], vec![]);
        for s in 0..until {
            let now = start + Duration::from_secs(s);
            if events.contains(&s) {
                p.seen(now, GAP);
            }
            match p.step(now) {
                Step::Ask => asks.push(s),
                Step::Stop => stops.push(s),
                Step::Wait => {}
            }
        }
        (asks, stops)
    }

    #[test]
    fn short_answer_is_asked_once_after_it_settles() {
        assert_eq!(play(&[10, 12], 400), (vec![13], vec![192]));
    }

    #[test]
    fn long_work_is_asked_every_gap_and_once_after_the_end() {
        let work: Vec<u64> = (0..=60).collect();
        let (asks, stops) = play(&work, 400);
        assert_eq!(asks, [3, 23, 43, 63]);
        assert_eq!(stops, [240]);
        // 任何一次動靜，到下一次問都不超過 gap＋SETTLE
        assert!(work.iter().all(|e| asks.iter().any(|a| a >= e && a - e <= 23)));
    }

    #[test]
    fn nothing_to_do_when_idle() {
        assert_eq!(play(&[], 400), (vec![], vec![]));
        assert_eq!(Pulse::default().wait(Instant::now()), None);
    }
}
