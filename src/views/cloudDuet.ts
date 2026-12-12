// 雲端助理頁的 Claude Duet 列：按「看用量頁並讀取」→ 開用量頁 → 後端擷取視窗＋文字辨識（ADR-016）。
import { invoke } from "@tauri-apps/api/core";
import { dict, esc, hhmm, t, zhTW } from "../util";

export type DuetReading = { weekly_used: number; weekly_limit: number; day_used: number | null; day_limit: number | null; weekly_reset: number | null; checked_at: number };
export type DuetUi = "idle" | "reading" | "failed" | "no_ocr";

export const DUET_URL = "https://claude.ai/new#settings/usage";

let ui: DuetUi = previewUi();

/** 開發預覽：?duetui=reading|failed|no_ocr */
function previewUi(): DuetUi {
  const v = typeof location !== "undefined" ? new URLSearchParams(location.search).get("duetui") : null;
  return v === "reading" || v === "failed" || v === "no_ocr" ? v : "idle";
}

const money = (n: number) => (Number.isInteger(n) ? String(n) : n.toFixed(2));
const readLink = (key: string) => `<a href="#" data-cloud-act="duet-read">${esc(t(key))}</a>`;
const row = (val: string, cls: string) => `<div class="res-row"><span class="res-name"><b>${esc(t("cloud.duet_name"))}</b></span><span class="${cls}">${esc(val)}</span></div>`;

function weekdayTime(ts: number): string {
  const wd = new Date(ts * 1000).toLocaleDateString(dict === zhTW ? "zh-TW" : "en-US", { weekday: "short" });
  return `${wd} ${hhmm(ts)}`;
}

/** 讀到且還沒過每週重設 → 放「讀得到額度」 */
export function duetIsLive(r: DuetReading | null, now: number): r is DuetReading {
  return r != null && !(r.weekly_reset != null && now > r.weekly_reset);
}

export function duetAutoHtml(r: DuetReading | null, now: number): string {
  if (!duetIsLive(r, now) || ui === "reading" || ui === "failed" || ui === "no_ocr") return "";
  const pct = Math.max(0, Math.min(100, (r.weekly_used / r.weekly_limit) * 100));
  const warn = pct >= 80;
  const val = t("cloud.duet_used", { used: money(r.weekly_used), limit: money(r.weekly_limit) });
  const parts: string[] = [];
  if (r.weekly_reset != null) parts.push(`<span>${esc(t("cloud.duet_reset", { when: weekdayTime(r.weekly_reset) }))}</span>`);
  if (r.day_used != null && r.day_limit != null) parts.push(`<span>${esc(t("cloud.duet_day", { used: money(r.day_used), limit: money(r.day_limit) }))}</span>`);
  parts.push(`<span class="res-tag mute">${esc(t("cloud.duet_tag", { time: hhmm(r.checked_at) }))}</span>`);
  parts.push(readLink("cloud.duet_reread"));
  return row(val, `res-val${warn ? " ca-val-o" : ""}`) +
    `<div class="ca-bar"><i class="${warn ? "o" : ""}" style="width:${pct.toFixed(1)}%"></i></div>` +
    `<div class="res-sub">${parts.join("")}</div>`;
}

export function duetNoneHtml(r: DuetReading | null, now: number): string {
  if (ui === "reading") return row(t("cloud.duet_reading"), "res-val muted") + `<div class="res-sub"><span>${esc(t("cloud.duet_reading_hint"))}</span></div>`;
  if (ui === "failed" || ui === "no_ocr") {
    const msg = t(ui === "no_ocr" ? "cloud.duet_no_ocr" : "cloud.duet_failed");
    return row("—", "res-val muted") + `<div class="res-sub"><span>${esc(msg)}</span>${readLink("cloud.duet_retry")}</div>`;
  }
  if (duetIsLive(r, now)) return "";
  const desc = r != null ? t("cloud.duet_reset_done") : t("cloud.duet_desc");
  return row("—", "res-val muted") + `<div class="res-sub"><span>${esc(desc)}</span>${readLink("cloud.duet_link")}</div>`;
}

/** 開用量頁並等後端讀取（最多約 60 秒）；成功後 refresh 重抓雲端助理資料 */
export async function startDuetRead(render: () => void, refresh: () => Promise<void>) {
  if (ui === "reading") return;
  ui = "reading";
  render();
  await invoke("open_usage_page", { url: DUET_URL }).catch(() => {});
  try {
    await invoke<DuetReading>("duet_read");
    ui = "idle";
    await refresh();
  } catch (e) {
    if (e === "busy") return;
    ui = e === "no_ocr" ? "no_ocr" : "failed";
  }
  render();
}
