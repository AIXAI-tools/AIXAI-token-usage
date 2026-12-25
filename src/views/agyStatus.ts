import { invoke } from "@tauri-apps/api/core";
import { esc, hhmm, t } from "../util";

// ---- 與 Rust 端 agy_statusline.rs 對應 ----
export type AgyStatusline = {
  on: boolean;
  /** 打開之後最近一次收到資料的時間 */
  last_at: number | null;
  /** 使用者原本就有自己的狀態列 */
  has_prev: boolean;
};

export type AgyUi = { state: AgyStatusline | null; busy: boolean; error: string | null };

export function getAgyStatusline(): Promise<AgyStatusline | null> {
  return invoke<AgyStatusline>("get_agy_statusline").catch(() => null);
}

/** 失敗時回傳 { error }（例 settings_invalid），讓畫面能提示 */
export function setAgyStatusline(on: boolean): Promise<AgyStatusline | { error: string }> {
  return invoke<AgyStatusline>("set_agy_statusline", { on }).catch((e) => ({ error: String(e) }));
}

function failText(error: string): string {
  if (error === "settings_invalid") return t("as.fail_invalid");
  if (error === "changed") return t("as.fail_changed");
  return t("cs.fail");
}

/** 設定頁「Antigravity 額度來源」；沒有 agy 帳號或讀不到狀態時不顯示。liveAt＝官方數字最近讀到的時間 */
export function agySectionHtml(ui: AgyUi, hasAccount: boolean, liveAt: number | null): string {
  const s = ui.state;
  if (!s || !hasAccount) return "";
  const usage = liveAt != null
    ? `<small class="cs-ok">${esc(t("cs.usage_ok", { time: hhmm(liveAt) }))}</small>`
    : `<small class="cs-warn">${esc(t("cs.usage_fail"))}</small>`;
  const on = ui.busy ? !s.on : s.on; // 切換中先停在新的位置
  const sub = !s.on ? t("as.off") : s.last_at != null ? t("as.on_at", { time: hhmm(s.last_at) }) : t("as.on_wait");
  return `<section class="sec">
      <h3>${esc(t("as.title"))}</h3>
      <div class="srow"><span class="grow cs-label"><span>${esc(t("cs.usage_label"))}<span class="cs-tag main">${esc(t("cs.tag_main"))}</span></span>${usage}</span></div>
      <div class="srow"><span class="grow cs-label"><span>${esc(t("as.active_label"))}</span><small>${esc(t("as.active_hint"))}</small></span></div>
      <div class="srow"><span class="grow cs-label"><span>${esc(t("as.row_label"))}</span><small class="${s.on ? "cs-ok" : ""}">${esc(ui.busy ? t("cs.installing") : sub)}</small>${s.has_prev ? `<small>${esc(t("as.prev"))}</small>` : ""}${ui.error ? `<small class="cs-err">${esc(failText(ui.error))}</small>` : ""}</span><label class="switch"><input id="as-on" type="checkbox" aria-label="${esc(t("as.row_label"))}" ${on ? "checked" : ""} ${ui.busy ? "disabled" : ""}><span></span></label></div>
    </section>`;
}
