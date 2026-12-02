/// <reference types="vite/client" />
import type { ColabView, GCreditsView } from "./gcredits";

// 數字取自 2026-11-30 實測（Cloud 抵免額頁＋帳單匯出）；last_sync 用固定時間，畫面顯示月/日 時:分
const LAST_SYNC = 1796016216; // 2026-11-30 13:23（台北）

const base: GCreditsView = {
  enabled: true,
  state: "synced",
  currency: "TWD",
  total: 324,
  remaining: 210,
  estimated: false,
  month_used: 114,
  month_used_gemini: 2,
  grant_month: 324,
  prepaid_left: null,
  synced_through: "2026-11-30",
  today_extra: 0,
  failed_days: 0,
  last_sync: LAST_SYNC,
  last_error: null,
  has_table: true,
  outlook: { kind: "under", amount: 210 },
  grants: [{ label: "Google AI Pro", since: "2026-11", left: 210 }],
};

export const gcreditsFixtures: Record<string, GCreditsView> = {
  /** 本月用量比發放少 → 橘字 */
  under: base,
  /** 本月已用到發放額 → 綠字 */
  ok: {
    ...base,
    total: 648,
    remaining: 270,
    month_used: 378,
    month_used_gemini: 300,
    outlook: { kind: "ok" },
    grants: [
      { label: "Google AI Pro", since: "2026-11", left: 0 },
      { label: "Google AI Pro", since: "2026-12", left: 270 },
    ],
  },
  /** 剛失敗一次（Google 拒絕、還沒找到表）：主畫面不吵，設定頁狀態列寫原因、第 2 步沒打勾 */
  sync_failed_fresh: {
    ...base,
    state: "sync_failed",
    failed_days: 1,
    last_error: "api",
    has_table: false,
    grants: [],
    total: 324,
    remaining: 324,
    month_used: 0,
    month_used_gemini: 0,
    synced_through: null,
    outlook: { kind: "waiting" },
  },
  /** 連續失敗 3 天（登入過期）：主畫面加「3 天沒同步」 */
  sync_failed: { ...base, state: "sync_failed", failed_days: 3, last_error: "auth" },
  waiting_export: {
    ...base,
    state: "waiting_export",
    has_table: false,
    total: 324,
    remaining: 324,
    month_used: 0,
    month_used_gemini: 0,
    synced_through: null,
    outlook: { kind: "waiting" },
    grants: [],
  },
  not_connected: {
    ...base,
    state: "not_connected",
    currency: "USD",
    total: 10,
    remaining: 8.75,
    estimated: true,
    month_used: 1.25,
    month_used_gemini: 0,
    grant_month: 10,
    synced_through: null,
    today_extra: 1.25,
    last_sync: null,
    has_table: false,
    outlook: { kind: "waiting" },
    grants: [],
  },
  on_prepaid: { ...base, remaining: 0, outlook: { kind: "on_prepaid", prepaid_left: 120 }, prepaid_left: 120 },
  paused: { ...base, remaining: 0, outlook: { kind: "paused" }, prepaid_left: 0 },
  disabled: { ...base, enabled: false, state: "not_connected" },
};

export function getDevGCreditsFixture(): GCreditsView | null {
  if (!import.meta.env.DEV) return null;
  const key = new URLSearchParams(window.location.search).get("gcfixture");
  if (!key) return null;
  return gcreditsFixtures[key] ?? null;
}

export const colabFixtures: Record<string, ColabView> = {
  idle: { state: "ok", balance: 596.7, rate_hourly: 0, assignments: 0, checked_at: LAST_SYNC },
  running: { state: "ok", balance: 482.3, rate_hourly: 1.97, assignments: 1, checked_at: LAST_SYNC },
  failed: { state: "failed", balance: 596.7, rate_hourly: 0, assignments: 0, checked_at: LAST_SYNC },
  failed_empty: { state: "failed", balance: null, rate_hourly: null, assignments: null, checked_at: null },
  none: { state: "not_installed", balance: null, rate_hourly: null, assignments: null, checked_at: null },
};

export function getDevColabFixture(): ColabView | null | undefined {
  if (!import.meta.env.DEV) return undefined;
  const key = new URLSearchParams(window.location.search).get("colabfixture");
  if (!key) return undefined;
  if (key === "none") return null;
  return colabFixtures[key];
}
