// 雲端助理頁的 Gemini 網頁版列：按「看用量頁並讀取」→ 開用量頁 → 後端擷取視窗＋文字辨識（ADR-016）。
import { invoke } from "@tauri-apps/api/core";
import { dict, esc, hhmm, t, zhTW } from "../util";

export type GeminiReading = {
  plan: string | null;
  five_hour_pct: number | null;
  five_hour_reset: number | null;
  weekly_pct: number;
  weekly_reset: number | null;
  checked_at: number;
};
export type GeminiUi = "idle" | "reading" | "failed" | "no_ocr";

export const GEMINI_URL = "https://gemini.google.com/usage";

let ui: GeminiUi = previewUi();

/** 開發預覽：?gemui=reading|failed|no_ocr */
function previewUi(): GeminiUi {
  const v = typeof location !== "undefined" ? new URLSearchParams(location.search).get("gemui") : null;
  return v === "reading" || v === "failed" || v === "no_ocr" ? v : "idle";
}

const clampPct = (n: number) => Math.max(0, Math.min(100, Math.round(n)));
const readLink = (key: string) => `<a href="#" data-cloud-act="gemini-read">${esc(t(key))}</a>`;
const nameHtml = (plan: string | null = null) => `<b>${esc(t("cloud.gemini_name"))}</b>${plan ? esc(` · ${plan}`) : ""}`;
const row = (labelHtml: string, val: string, cls: string) =>
  `<div class="res-row"><span class="res-name">${labelHtml}</span><span class="${cls}">${esc(val)}</span></div>`;

function sameLocalDay(aSec: number, bSec: number): boolean {
  const a = new Date(aSec * 1000);
  const b = new Date(bSec * 1000);
  return a.getFullYear() === b.getFullYear() && a.getMonth() === b.getMonth() && a.getDate() === b.getDate();
}

function fiveHourWhen(ts: number, now: number): string {
  if (sameLocalDay(ts, now)) return hhmm(ts);
  const d = new Date(ts * 1000);
  return `${d.getMonth() + 1}/${d.getDate()} ${hhmm(ts)}`;
}

function weeklyWhen(ts: number): string {
  const d = new Date(ts * 1000);
  const md = `${d.getMonth() + 1}/${d.getDate()}`;
  if (dict === zhTW) {
    const days = ["日", "一", "二", "三", "四", "五", "六"];
    return `${md}（${days[d.getDay()]}）${hhmm(ts)}`;
  }
  const wd = d.toLocaleDateString("en-US", { weekday: "short" });
  return `${md} (${wd}) ${hhmm(ts)}`;
}

/** 讀到且還沒過每週重設 → 放「讀得到額度」 */
export function geminiIsLive(r: GeminiReading | null, now: number): r is GeminiReading {
  return r != null && !(r.weekly_reset != null && now > r.weekly_reset);
}

export function geminiAutoHtml(r: GeminiReading | null, now: number): string {
  if (!geminiIsLive(r, now) || ui === "reading" || ui === "failed" || ui === "no_ocr") return "";
  const wPct = clampPct(r.weekly_pct);
  const wWarn = wPct >= 80;
  const wBar = `<div class="ca-bar"><i class="${wWarn ? "o" : ""}" style="width:${wPct}%"></i></div>`;
  const fiveExpired = r.five_hour_reset != null && now > r.five_hour_reset;

  let body: string;
  if (r.five_hour_pct == null) {
    body = row(nameHtml(r.plan), t("cloud.gemini_week_used_main", { n: wPct }), `res-val${wWarn ? " ca-val-o" : ""}`) + wBar;
  } else {
    const fPct = clampPct(r.five_hour_pct);
    const fWarn = !fiveExpired && fPct >= 80;
    const top = fiveExpired
      ? row(nameHtml(r.plan), t("cloud.gemini_5h_reset_done"), "res-val muted")
      : row(nameHtml(r.plan), t("cloud.gemini_5h_used", { n: fPct }), `res-val${fWarn ? " ca-val-o" : ""}`) +
        `<div class="ca-bar"><i class="${fWarn ? "o" : ""}" style="width:${fPct}%"></i></div>`;
    const weekRow =
      `<div class="res-row"><span class="res-name" style="color:var(--muted)">${esc(t("cloud.gemini_week_label"))}</span>` +
      `<span class="res-val${wWarn ? " ca-val-o" : ""}">${esc(t("cloud.gemini_week_used", { n: wPct }))}</span></div>`;
    body = top + weekRow + wBar;
  }

  const parts: string[] = [];
  if (r.five_hour_pct != null && !fiveExpired && r.five_hour_reset != null) {
    parts.push(`<span>${esc(t("cloud.gemini_5h_reset", { when: fiveHourWhen(r.five_hour_reset, now) }))}</span>`);
  }
  if (r.weekly_reset != null) {
    parts.push(`<span>${esc(t("cloud.gemini_week_reset", { when: weeklyWhen(r.weekly_reset) }))}</span>`);
  }
  parts.push(`<span class="res-tag mute">${esc(t("cloud.gemini_tag", { time: hhmm(r.checked_at) }))}</span>`);
  parts.push(readLink("cloud.gemini_reread"));
  return `${body}<div class="res-sub">${parts.join("")}</div>`;
}

export function geminiNoneHtml(r: GeminiReading | null, now: number): string {
  if (ui === "reading") {
    return row(nameHtml(), t("cloud.gemini_reading"), "res-val muted") + `<div class="res-sub"><span>${esc(t("cloud.gemini_reading_hint"))}</span></div>`;
  }
  if (ui === "failed" || ui === "no_ocr") {
    const msg = t(ui === "no_ocr" ? "cloud.gemini_no_ocr" : "cloud.gemini_failed");
    return row(nameHtml(), "—", "res-val muted") + `<div class="res-sub"><span>${esc(msg)}</span>${readLink("cloud.gemini_retry")}</div>`;
  }
  if (geminiIsLive(r, now)) return "";
  const desc = r != null ? t("cloud.gemini_reset_done") : t("cloud.gemini_desc");
  return row(nameHtml(), "—", "res-val muted") + `<div class="res-sub"><span>${esc(desc)}</span>${readLink("cloud.gemini_link")}</div>`;
}

/** 開用量頁並等後端讀取（最多約 60 秒）；成功後 refresh 重抓雲端助理資料 */
export async function startGeminiRead(render: () => void, refresh: () => Promise<void>) {
  if (ui === "reading") return;
  ui = "reading";
  render();
  await invoke("open_usage_page", { url: GEMINI_URL }).catch(() => {});
  try {
    await invoke<GeminiReading>("gemini_read");
    ui = "idle";
    await refresh();
  } catch (e) {
    if (e === "busy") return;
    ui = e === "no_ocr" ? "no_ocr" : "failed";
  }
  render();
}
