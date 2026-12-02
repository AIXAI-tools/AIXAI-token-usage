/// <reference types="vite/client" />
import { invoke } from "@tauri-apps/api/core";
import { esc, t } from "../util";

export type GCreditsView = {
  enabled: boolean;
  state: "not_connected" | "waiting_export" | "synced" | "sync_failed";
  currency: "TWD" | "USD";
  total: number;
  remaining: number;
  estimated: boolean;
  month_used: number;
  /** 本月用量裡 Gemini API 佔多少 */
  month_used_gemini: number;
  /** 每月發放額（顯示幣別） */
  grant_month: number;
  prepaid_left: number | null;
  synced_through: string | null;
  today_extra: number;
  failed_days: number;
  /** 上次同步時間（Unix 秒） */
  last_sync: number | null;
  /** 上次失敗原因；成功或等資料是 null */
  last_error: "auth" | "api" | "network" | null;
  /** 找到帳單匯出表了沒 */
  has_table: boolean;
  outlook:
    | { kind: "ok" }
    | { kind: "under"; amount: number }
    | { kind: "on_prepaid"; prepaid_left: number }
    | { kind: "paused" }
    | { kind: "waiting" };
  /** since：第一次出現在帳單的月份 "2026-11" */
  grants: { label: string; since: string; left: number }[];
};

export type GCreditsUiState = {
  connecting: boolean;
  syncing: boolean;
  error: string | null;
};

export type ColabView = {
  state: "ok" | "not_installed" | "failed";
  balance: number | null;
  rate_hourly: number | null;
  assignments: number | null;
  checked_at: number | null;
};

const clamp = (n: number) => Math.max(0, Math.min(100, n));

/** 金額格式：NT$318 / US$10.00 */
export function formatMoney(amount: number, currency: "TWD" | "USD", withPrefix = true): string {
  const num = currency === "USD" ? amount.toFixed(2) : String(Math.round(amount));
  if (!withPrefix) return num;
  return currency === "USD" ? `US$${num}` : `NT$${num}`;
}

/** "2026-11-22" -> "11/22" */
function shortSyncedDate(iso: string): string {
  const m = iso.match(/^\d{4}-0?(\d+)-0?(\d+)$/);
  return m ? `${m[1]}/${m[2]}` : iso;
}

/** 連續失敗幾天以上，主畫面才提醒「N 天沒同步」（剛失敗一次不吵） */
const STALE_DAYS = 3;

function secondLineHtml(v: GCreditsView): string {
  const used = esc(formatMoney(v.month_used, v.currency));
  if (v.estimated) {
    return t("gcredits.used_script", { used });
  }
  if (v.prepaid_left !== null && v.outlook.kind !== "on_prepaid" && v.outlook.kind !== "paused") {
    const prepaid = esc(formatMoney(v.prepaid_left, v.currency));
    return t("gcredits.used_with_prepaid", { used, prepaid });
  }
  // 抵免額全部服務共用：本月用量含全部，另標 Gemini API 佔多少
  return t("gcredits.used_all", { used, gemini: esc(formatMoney(v.month_used_gemini, v.currency)) });
}

function thirdLineHtml(v: GCreditsView): string {
  if (v.state === "sync_failed" && v.failed_days >= STALE_DAYS) {
    const days = Math.round(v.failed_days);
    const link = `<a href="#" data-act="gc-reconnect">${esc(t("gcredits.reconnect"))}</a>`;
    return t("gcredits.sync_failed", { days, link });
  }
  if (v.estimated) {
    const link = `<a href="#" data-act="gc-open-settings">${esc(t("gcredits.link_cta"))}</a>`;
    return t("gcredits.link_prompt", { link });
  }
  if (v.state === "waiting_export" || v.outlook.kind === "waiting") {
    return t("gcredits.outlook.waiting");
  }
  switch (v.outlook.kind) {
    case "under":
      return t("gcredits.outlook.under", {
        grant: esc(formatMoney(v.grant_month, v.currency)),
        amount: esc(formatMoney(v.outlook.amount, v.currency)),
      });
    case "on_prepaid":
      return t("gcredits.outlook.on_prepaid", {
        prepaid: esc(formatMoney(v.outlook.prepaid_left, v.currency)),
      });
    case "paused":
      return t("gcredits.outlook.paused");
    case "ok":
    default:
      return t("gcredits.outlook.ok");
  }
}

/** "2026-11" -> "2026/11" */
function shortMonth(ym: string): string {
  return ym.replace("-", "/");
}

function detailsHtml(v: GCreditsView): string {
  const grantsHtml = v.grants.length
    ? `<div class="gc-grants">${v.grants
        .map(
          (g, i) =>
            `<span>${esc(t("gcredits.grant_nth", { n: i + 1 }))}</span><span>${esc(t("gcredits.grant_since", { month: shortMonth(g.since) }))}</span><span>${esc(t("gcredits.grant_left", { amount: formatMoney(g.left, v.currency) }))}</span>`,
        )
        .join("")}</div>`
    : "";
  let syncHtml = "";
  if (v.synced_through) {
    const date = esc(shortSyncedDate(v.synced_through));
    const extra = v.today_extra > 0
      ? esc(t("gcredits.today_extra", { amount: formatMoney(v.today_extra, v.currency) }))
      : "";
    syncHtml = `<div class="gc-use"><span class="gc-g">✓</span> ${esc(t("gcredits.synced_through", { date }))}${extra}</div>`;
  }

  const btnsHtml = `<div class="gc-btns"><button type="button" class="pill gc-btn" data-act="gc-open-credits">${esc(t("gcredits.see_all_credits_btn"))}</button><button type="button" class="pill gc-btn" data-act="gc-open-billing">${esc(t("gcredits.open_billing"))}</button></div>`;
  return `${grantsHtml}${syncHtml}${btnsHtml}`;
}

/** 收合時唯一的一行：會不會浪費（或同步／連結問題）用短句講 */
function compactLineHtml(v: GCreditsView): string {
  if ((v.state === "sync_failed" && v.failed_days >= STALE_DAYS) || v.estimated) return thirdLineHtml(v);
  if (v.state === "waiting_export" || v.outlook.kind === "waiting") return t("gcredits.outlook.waiting");
  if (v.outlook.kind === "under") {
    return t("gcredits.compact.under", { amount: esc(formatMoney(v.outlook.amount, v.currency)) });
  }
  if (v.outlook.kind === "ok") return t("gcredits.compact.ok");
  return thirdLineHtml(v);
}

/** 匯出表只看得到被扣過的抵免額：講清楚，並給連到 Cloud 抵免額頁的連結 */
function seenNoteHtml(v: GCreditsView): string {
  if (v.estimated || v.state !== "synced" || v.grants.length === 0) return "";
  const link = `<a href="#" data-act="gc-open-credits">${esc(t("gcredits.see_all_credits"))}</a>`;
  return `<div class="gc-use">${t("gcredits.only_seen", { n: v.grants.length, link })}</div>`;
}

function colabLineHtml(c: ColabView): string {
  if (c.state === "failed") {
    if (c.balance !== null && c.checked_at !== null) {
      return esc(t("gcredits.colab_failed_cached", { time: syncTimeText(c.checked_at) }));
    }
    return esc(t("gcredits.colab_failed"));
  }
  const rate = c.rate_hourly ?? 0;
  if (rate > 0) {
    const h = Math.max(0, Math.round((c.balance ?? 0) / rate));
    return esc(t("gcredits.colab_running", { rate: rate.toFixed(2), h }));
  }
  return esc(t("gcredits.colab_idle"));
}

function colabHtml(c: ColabView | null | undefined, expanded: boolean): string {
  if (!c || c.state === "not_installed") return "";
  const prefix = c.state === "failed" && c.balance !== null ? "≈" : "";
  const valHtml = c.balance !== null ? `<b>${esc(`${prefix}${c.balance.toFixed(1)}`)}</b> CU` : "—";
  const row = `<div class="gc-row"><span class="gc-name">Colab</span><span></span><span class="gc-val">${valHtml}</span></div>`;
  if (!expanded) return row;
  return `${row}<div class="gc-use">${colabLineHtml(c)}</div>`;
}

export function gcreditsMainHtml(
  v: GCreditsView | null | undefined,
  expanded: boolean,
  colab?: ColabView | null,
): string {
  const hasGc = Boolean(v && v.enabled);
  const colabPart = colabHtml(colab, expanded);
  if (!hasGc && !colabPart) return "";

  const head = `<button type="button" class="plan-group" data-act="gc-toggle" aria-expanded="${expanded}"><span>${expanded ? "▾" : "▸"} ${esc(t("gcredits.title"))}</span></button>`;
  if (!v || !hasGc) {
    return `<section class="plan-sec">${head}${colabPart}</section>`;
  }

  const pct = v.total > 0 ? clamp(Math.round((v.remaining / v.total) * 100)) : 0;
  // 腳本推估，或總額用「US$10 × 今天匯率」換台幣（和發放當天可能差幾塊）→ 加 ≈
  const remPrefix = v.estimated || v.currency !== "USD" ? "≈" : "";
  const remText = `${remPrefix}${formatMoney(v.remaining, v.currency)}`;
  const totText = formatMoney(v.total, v.currency, false);

  const row = `<div class="gc-row"><span class="gc-name">${esc(t("gcredits.service"))}</span><span class="gc-track"><span style="width:${pct}%"></span></span><span class="gc-val"><b>${esc(remText)}</b> / ${esc(totText)}</span></div>`;
  if (!expanded) {
    // 收合：長條＋一句最重要的話（2026-11-30 定：不要佔整塊，最多 2 行）
    return `<section class="plan-sec">${head}${row}<div class="gc-use gc-one">${compactLineHtml(v)}</div>${colabPart}</section>`;
  }
  const line2 = `<div class="gc-use">${secondLineHtml(v)}</div>`;
  const line3 = `<div class="gc-use">${thirdLineHtml(v)}</div>`;

  return `<section class="plan-sec">${head}${row}${line2}${line3}${seenNoteHtml(v)}${detailsHtml(v)}${colabPart}</section>`;
}

/** Unix 秒 → 「今天 13:25」或「11/29 13:25」 */
function syncTimeText(ts: number, now = new Date()): string {
  const d = new Date(ts * 1000);
  const hm = `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`;
  const sameDay = d.toDateString() === now.toDateString();
  return sameDay ? t("gcredits.status_today", { time: hm }) : `${d.getMonth() + 1}/${d.getDate()} ${hm}`;
}

/** 設定頁按鈕下的狀態列：同步中／上次同步時間＋結果（成功、等資料、失敗＋原因） */
export function syncStatusHtml(v: GCreditsView, ui: GCreditsUiState, now = new Date()): string {
  if (ui.syncing) return esc(t("gcredits.status_syncing"));
  if (v.last_sync == null) return "";
  const when = esc(syncTimeText(v.last_sync, now));
  if (v.state === "sync_failed") {
    const reason = esc(t(`gcredits.err_${v.last_error ?? "network"}`));
    return `<span class="gc-r">✕ ${esc(t("gcredits.status_failed"))}</span> · ${when} · ${reason}`;
  }
  if (v.state === "waiting_export") {
    return `✓ ${esc(t("gcredits.status_connected"))} · ${when} · ${esc(t("gcredits.status_waiting"))}`;
  }
  return `<span class="gc-g">✓ ${esc(t("gcredits.status_ok"))}</span> · ${when}`;
}

export function gcreditsSettingsHtml(v: GCreditsView | null | undefined, ui: GCreditsUiState): string {
  if (!v) return "";
  if (!v.enabled) {
    return `<section class="sec" id="gcredits-settings"><h3>${esc(t("gcredits.settings_title"))}</h3><div class="msg">${esc(t("gcredits.disabled"))}</div></section>`;
  }

  const s1Ok = v.state !== "not_connected";
  // 真的找到帳單匯出表才算完成（11-30 實測：同步失敗、沒找到表也打勾，誤導）
  const s2Ok = s1Ok && v.has_table;
  const s3Ok = v.state === "synced";

  const step1Cls = s1Ok ? "ok" : "now";
  const step2Cls = s2Ok ? "ok" : s1Ok ? "now" : "";
  const step3Cls = s3Ok ? "ok" : s2Ok ? "now" : "";

  const step1Desc = s1Ok ? t("gcredits.step1_done") : t("gcredits.step1_todo");
  const step1Btn = !s1Ok
    ? `<div class="gc-step-act"><button type="button" class="pill primary" data-act="gc-connect" ${ui.connecting ? "disabled" : ""}>${esc(ui.connecting ? t("gcredits.connecting") : t("gcredits.connect_btn"))}</button></div>`
    : "";

  const step2Desc = s2Ok ? t("gcredits.step2_done") : t("gcredits.step2_todo");
  const step2Btn = s1Ok && !s2Ok
    ? `<div class="gc-step-act"><button type="button" class="pill primary" data-act="gc-open-setup">${esc(t("gcredits.open_setup_btn"))}</button></div>`
    : "";

  let step3Desc = t("gcredits.step3_todo");
  if (v.state === "synced" && v.synced_through) {
    step3Desc = t("gcredits.step3_done", { date: shortSyncedDate(v.synced_through) });
  } else if (v.state === "sync_failed" && v.failed_days >= STALE_DAYS) {
    step3Desc = t("gcredits.step3_failed", { days: Math.round(v.failed_days) });
  }

  const connectedBtns = s1Ok
    ? `<div class="gc-actions"><button type="button" class="pill" data-act="gc-sync-now" ${ui.syncing ? "disabled" : ""}>${esc(ui.syncing ? t("gcredits.syncing") : t("gcredits.sync_now"))}</button>${v.state === "sync_failed" ? `<button type="button" class="pill primary" data-act="gc-connect" ${ui.connecting ? "disabled" : ""}>${esc(ui.connecting ? t("gcredits.connecting") : t("gcredits.reconnect"))}</button>` : ""}<button type="button" class="pill" data-act="gc-disconnect">${esc(t("gcredits.disconnect"))}</button></div>`
    : "";

  const errHtml = ui.error ? `<div class="msg">${esc(ui.error)}</div>` : "";
  const statusHtml = s1Ok ? `<div class="gc-status">${syncStatusHtml(v, ui)}</div>` : "";

  return `<section class="sec" id="gcredits-settings">
    <h3>${esc(t("gcredits.settings_title"))}</h3>
    <div class="gc-steps">
      <div class="gc-step ${step1Cls}"><span class="gc-step-n">${s1Ok ? "✓" : "1"}</span><div>${esc(t("gcredits.step1_title"))}<div class="gc-step-d">${esc(step1Desc)}</div>${step1Btn}</div></div>
      <div class="gc-step ${step2Cls}"><span class="gc-step-n">${s2Ok ? "✓" : "2"}</span><div>${esc(t("gcredits.step2_title"))}<div class="gc-step-d">${esc(step2Desc)}</div>${step2Btn}</div></div>
      <div class="gc-step ${step3Cls}"><span class="gc-step-n">${s3Ok ? "✓" : "3"}</span><div>${esc(t("gcredits.step3_title"))}<div class="gc-step-d">${esc(step3Desc)}</div></div></div>
    </div>
    ${connectedBtns}
    ${statusHtml}
    ${errHtml}
    <div class="gc-hint">${esc(t("gcredits.settings_hint"))}</div>
  </section>`;
}

export async function fetchGCreditsView(): Promise<GCreditsView | null> {
  if (import.meta.env.DEV) {
    const { getDevGCreditsFixture } = await import("./gcredits.fixtures");
    const fix = getDevGCreditsFixture();
    if (fix) return fix;
  }
  return invoke<GCreditsView>("gcredits_view").catch(() => null);
}

export async function fetchColabView(): Promise<ColabView | null> {
  if (import.meta.env.DEV) {
    const { getDevColabFixture } = await import("./gcredits.fixtures");
    const fix = getDevColabFixture();
    if (fix !== undefined) return fix;
  }
  return invoke<ColabView>("colab_view").catch(() => null);
}

export async function connectGCredits(): Promise<{ ok: boolean; error?: string }> {
  return invoke<{ ok: boolean; error?: string }>("gcredits_connect").catch((e) => ({
    ok: false,
    error: String(e),
  }));
}

export async function disconnectGCredits(): Promise<boolean> {
  const res = await invoke<{ ok: boolean }>("gcredits_disconnect").catch(() => ({ ok: false }));
  return res.ok;
}

export async function syncNowGCredits(): Promise<GCreditsView | null> {
  return invoke<GCreditsView>("gcredits_sync_now").catch(() => null);
}

export function openGCreditsSetup(): void {
  void invoke<boolean>("gcredits_open_setup").catch(() => {});
}

export function openGCreditsCredits(): void {
  void invoke<boolean>("gcredits_open_credits").catch(() => {});
}

export function openGCreditsBilling(): void {
  void invoke<boolean>("gcredits_open_billing").catch(() => {});
}
