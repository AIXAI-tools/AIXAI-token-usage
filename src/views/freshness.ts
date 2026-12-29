// 群組標題右邊的新舊標示（TASK-050）：即時／查詢中／閒置／查不到
import { t, type Provider } from "../util";

/** 用量這麼久（秒）沒上升就算閒置。官方每 5 分鐘查一次，只看資料時間會每家永遠都像即時 */
const ACTIVE_SEC = 15 * 60;
/** 這些不是查失敗：還沒設定、等第一筆 */
const NOT_FAILED = ["claude_statusline_missing", "claude_statusline_waiting"];

export type Freshness = { cls: "live" | "busy" | "idle" | "err"; text: string; short?: string };

const pad = (n: number) => String(n).padStart(2, "0");
/** 今天只寫 10:32，不是今天就加日期 */
function clock(at: number, now: number): string {
  const [d, n] = [new Date(at * 1000), new Date(now * 1000)];
  const time = `${pad(d.getHours())}:${pad(d.getMinutes())}`;
  return d.toDateString() === n.toDateString() ? time : `${d.getMonth() + 1}/${d.getDate()} ${time}`;
}

/** 一家（可能有好幾個帳號）合起來一個標示；隱藏的、換出去又沒在用的帳號不算。沒有可標的回傳 null */
export function freshness(providers: Provider[], id: string, now = Math.floor(Date.now() / 1000)): Freshness | null {
  const cards = providers.filter((p) => p.id === id && p.visible && !p.offline && p.reason?.key !== "agy_switched" && !NOT_FAILED.includes(p.reason?.key ?? ""));
  if (!cards.length) return null;
  if (cards.some((p) => p.refreshing)) return { cls: "busy", text: t("fresh.busy") };
  const oldest = (list: Provider[]) => {
    const at = list.flatMap((p) => (p.as_of ? [p.as_of] : []));
    return at.length ? clock(Math.min(...at), now) : null;
  };
  const failed = cards.filter((p) => p.status !== "ok" || p.source === "cache");
  if (failed.length) {
    const time = oldest(failed);
    return { cls: "err", text: time ? t("fresh.err_at", { time }) : t("fresh.err"), short: t("fresh.err") };
  }
  // 換出去的帳號若正在別的分頁使用（source＝tab），這一家也算在用
  const using = [...cards, ...providers.filter((p) => p.id === id && p.visible && p.offline && p.source === "tab")];
  const recent = (at?: number | null) => at != null && now - at < ACTIVE_SEC;
  if (using.some((p) => recent(p.used_at) && recent(p.as_of))) return { cls: "live", text: t("fresh.live") };
  const time = oldest(cards);
  return time ? { cls: "idle", text: t("fresh.idle", { time }) } : null;
}
