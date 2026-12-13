// 雲端助理（子頁）：顯示 Manus（官方 API）、Muse（Chrome 本機記錄）與無法讀取數字的助理。
import { invoke } from "@tauri-apps/api/core";
import { $, closeBtn, dict, esc, formatRemaining, hhmm, mmdd, t, zhTW, type ViewName } from "../util";
import { duetAutoHtml, duetNoneHtml, startDuetRead, type DuetReading } from "./cloudDuet";
import { geminiAutoHtml, geminiNoneHtml, startGeminiRead, type GeminiReading } from "./cloudGemini";

export type ManusAccount = { label: string; state: "ok" | "auth" | "failed"; total_credits: number | null; refresh_credits: number | null; max_refresh_credits: number | null; next_refresh: number | null; checked_at: number | null; active: boolean };
export type MuseAccount = { label: string; plan: string | null; weekly_used_pct: number | null; weekly_reset: number | null; extra_left: number | null; checked_at: number; active: boolean };
export type CloudAssistView = { manus: ManusAccount[]; muse: MuseAccount[]; duet: DuetReading | null; gemini: GeminiReading | null };
export type CloudSettingsUi = { adding: boolean; saving: boolean; label: string; error: string | null };

/** 這些網址要和 Rust 端 open_usage_page 的白名單一致（見 contracts/cloud-assist.md §5、§7） */
export const CLOUD_URLS = { muse: "https://muse.ai", manus: "https://manus.im/app", manusKeys: "https://manus.im/app#settings/developers", duet: "https://claude.ai/new#settings/usage", gemini: "https://gemini.google.com/usage", chatgpt: "https://chatgpt.com", instinct: "https://instinct.com" } as const;

const STALE_SEC = 7 * 86400;

/** 展開狀態只存記憶體 */
let museOpen = false;
let manusOpen = false;
const openDetails = new Set<string>();

const tag = (kind: "auto" | "mute", text: string) => `<span class="res-tag ${kind}">${esc(text)}</span>`;
const urlLink = (url: string, text: string) => `<a href="#" data-cloud-url="${esc(url)}">${esc(text)}</a>`;
const settingsLink = (text: string) => `<a href="#" data-cloud-act="open-settings">${esc(text)}</a>`;
const fmtNum = (n: number) => Math.round(n).toLocaleString("en-US");

function fmtExtraTokens(n: number): string {
  if (dict === zhTW && n >= 1e8) { const yi = n / 1e8; return `${Number.isInteger(yi) ? yi : yi.toFixed(1)} 億`; }
  if (n >= 1e9) return `${(n / 1e9).toFixed(1)}B`;
  if (n >= 1e6) return `${(n / 1e6).toFixed(1)}M`;
  return fmtNum(n);
}
const museExpired = (a: MuseAccount, now: number) => a.weekly_reset != null && now > a.weekly_reset;
const museStaleDays = (a: MuseAccount, now: number) => (now - a.checked_at > STALE_SEC ? Math.floor((now - a.checked_at) / 86400) : null);
const manusLow = (a: ManusAccount) => a.total_credits != null && a.max_refresh_credits != null && a.total_credits < a.max_refresh_credits;

function museDetailParts(a: MuseAccount): string {
  const parts: string[] = [];
  parts.push(esc(a.plan ? `${a.label} · ${a.plan}` : a.label));
  if (a.weekly_reset != null) parts.push(esc(t("cloud.muse_reset_at", { when: `${mmdd(a.weekly_reset)} ${hhmm(a.weekly_reset)}` })));
  if (a.extra_left != null) parts.push(esc(t("cloud.muse_extra_left", { n: fmtExtraTokens(a.extra_left) })));
  parts.push(esc(t("cloud.muse_read_at", { when: `${mmdd(a.checked_at)} ${hhmm(a.checked_at)}` })));
  parts.push(urlLink(CLOUD_URLS.muse, t("cloud.muse_open")));
  return parts.map((p) => `<span>${p}</span>`).join("");
}

function museSection(accounts: MuseAccount[], now: number): string {
  if (accounts.length === 0) {
    return `<div class="res-row"><span class="res-name"><b>Muse</b></span><span class="res-val muted">—</span></div>` +
      `<div class="res-sub"><span>${esc(t("cloud.muse_empty"))}</span>${urlLink(CLOUD_URLS.muse, t("cloud.muse_open_short"))}</div>`;
  }
  if (accounts.length === 1) {
    const a = accounts[0];
    const exp = museExpired(a, now);
    const stale = museStaleDays(a, now);
    const pct = a.weekly_used_pct != null ? Math.round(Math.max(0, Math.min(100, a.weekly_used_pct))) : null;
    const warn = !exp && pct != null && pct >= 80;
    const valText = exp ? t("cloud.muse_reset_done") : pct != null ? t("cloud.muse_used", { n: pct }) : "—";
    const valCls = `res-val${warn ? " ca-val-o" : ""}${exp || pct == null ? " muted" : ""}${stale != null ? " ca-dim" : ""}`;
    const bar = !exp && pct != null ? `<div class="ca-bar"><i class="${warn ? "o" : ""}" style="width:${pct}%"></i></div>` : "";
    const meta: string[] = [];
    if (a.plan) meta.push(esc(a.plan));
    if (stale != null) meta.push(esc(t("cloud.muse_days_ago", { n: stale })));
    else if (!exp && a.weekly_reset != null) meta.push(esc(t("cloud.muse_reset_soon", { date: mmdd(a.weekly_reset) })));
    if (a.extra_left != null) meta.push(esc(t("cloud.muse_extra_left", { n: fmtExtraTokens(a.extra_left) })));
    meta.push(tag("mute", t("cloud.muse_tag")));
    meta.push(urlLink(CLOUD_URLS.muse, t("cloud.muse_open")));
    return `<div class="res-row"><span class="res-name"><b>Muse</b></span><span class="${valCls}">${esc(valText)}</span></div>${bar}` +
      `<div class="res-sub">${meta.map((m) => m.startsWith("<") ? m : `<span>${m}</span>`).join("")}</div>`;
  }
  const active = accounts.find((a) => a.active) ?? accounts[0];
  const validPcts = accounts.filter((a) => !museExpired(a, now) && a.weekly_used_pct != null).map((a) => Math.round(a.weekly_used_pct!));
  const minPct = validPcts.length > 0 ? Math.min(...validPcts) : null;
  const resets = accounts.filter((a) => !museExpired(a, now) && a.weekly_reset != null).map((a) => a.weekly_reset!);
  const valText = minPct != null ? t("cloud.muse_min_used", { n: minPct }) : t("cloud.muse_reset_done");
  const head = `<button type="button" class="ca-grp" data-cloud-act="toggle-muse" aria-expanded="${museOpen}">` +
    `<span class="res-name">${museOpen ? "▾" : "▸"} <b>Muse</b> <span class="ca-cnt">${esc(t("cloud.accounts_count", { n: accounts.length }))}</span></span>` +
    `<span class="res-val${minPct == null ? " muted" : ""}">${esc(valText)}</span></button>`;
  if (!museOpen) {
    const parts = [esc(t("cloud.muse_in_use", { label: active.label }))];
    if (resets.length > 0) parts.push(esc(t("cloud.muse_reset_soon", { date: mmdd(Math.min(...resets)) })));
    return `${head}<div class="res-sub"><span>${parts.join(" · ")}</span>${tag("mute", t("cloud.muse_tag"))}</div>`;
  }
  const rows = accounts.map((a) => {
    const key = `muse:${a.label}`;
    const open = openDetails.has(key);
    const exp = museExpired(a, now);
    const stale = museStaleDays(a, now);
    const pct = a.weekly_used_pct != null ? Math.round(Math.max(0, Math.min(100, a.weekly_used_pct))) : null;
    const warn = !exp && pct != null && pct >= 80;
    const rs = exp ? t("cloud.muse_reset_done")
      : stale != null ? t("cloud.muse_days_ago", { n: stale })
      : a.weekly_reset != null ? formatRemaining(a.weekly_reset - now) : "—";
    const pctText = exp || pct == null ? "—" : `${pct}%`;
    const btn = `<button type="button" class="ca-acct-btn${a.active ? " on" : ""}" data-cloud-det="${esc(key)}" aria-expanded="${open}">` +
      `<span class="ca-dt${a.active ? " g" : ""}"></span>${esc(a.label)} ${open ? "▾" : "▸"}</button>`;
    const bar = `<span class="ca-mini"><i class="${warn ? "o" : ""}" style="width:${!exp && pct != null ? pct : 0}%"></i></span>`;
    const num = `<span class="ca-pct${warn ? " o" : ""}${stale != null || exp ? " ca-dim" : ""}">${esc(pctText)}</span>`;
    const right = `<span class="ca-rs${stale != null || exp ? " ca-dim" : ""}">${esc(rs)}</span>`;
    const det = open ? `<div class="ca-det">${museDetailParts(a)}</div>` : "";
    return `${btn}${bar}${num}${right}${det}`;
  }).join("");
  return `${head}<div class="ca-accts">${rows}</div>`;
}

function manusDetailParts(a: ManusAccount): string {
  const parts: string[] = [];
  if (a.state === "auth") parts.push(`${esc(t("cloud.manus_auth_err"))}${settingsLink(t("cloud.manus_go_settings"))}`);
  if (a.refresh_credits != null) parts.push(esc(t("cloud.manus_refresh_credits", { n: fmtNum(a.refresh_credits) })));
  if (a.checked_at != null) parts.push(esc(t("cloud.muse_read_at", { when: `${mmdd(a.checked_at)} ${hhmm(a.checked_at)}` })));
  parts.push(urlLink(CLOUD_URLS.manus, t("cloud.manus_open")));
  return parts.map((p) => `<span>${p}</span>`).join("");
}

function manusSection(accounts: ManusAccount[], now: number): string {
  if (accounts.length === 0) {
    return `<div class="res-row"><span class="res-name"><b>Manus</b></span><span class="res-val muted">${esc(t("cloud.manus_unlinked"))}</span></div>` +
      `<div class="res-sub"><span>${esc(t("cloud.manus_empty"))}</span>${settingsLink(t("cloud.manus_go_settings"))}</div>`;
  }
  if (accounts.length === 1) {
    const a = accounts[0];
    const approx = a.state === "failed" && a.total_credits != null ? "≈" : "";
    const low = manusLow(a);
    const valText = a.total_credits != null ? t("cloud.manus_left", { n: `${approx}${fmtNum(a.total_credits)}` }) : "—";
    const valCls = `res-val${low ? " ca-val-o" : ""}${a.total_credits == null ? " muted" : ""}`;
    if (a.state === "auth") {
      return `<div class="res-row"><span class="res-name"><b>Manus</b></span><span class="${valCls}">${esc(valText)}</span></div>` +
        `<div class="res-sub"><span class="ca-val-o">${esc(t("cloud.manus_auth_err"))}${settingsLink(t("cloud.manus_go_settings"))}</span></div>`;
    }
    const subParts: string[] = [];
    if (a.max_refresh_credits != null && a.next_refresh != null) {
      subParts.push(esc(t("cloud.manus_daily_one", { n: fmtNum(a.max_refresh_credits), time: hhmm(a.next_refresh) })));
    }
    subParts.push(tag("auto", t("cloud.manus_tag")));
    subParts.push(urlLink(CLOUD_URLS.manus, t("cloud.manus_open")));
    return `<div class="res-row"><span class="res-name"><b>Manus</b></span><span class="${valCls}">${esc(valText)}</span></div>` +
      `<div class="res-sub">${subParts.map((s) => s.startsWith("<") ? s : `<span>${s}</span>`).join("")}</div>`;
  }
  const withNum = accounts.filter((a) => a.total_credits != null);
  const sum = withNum.reduce((acc, a) => acc + a.total_credits!, 0);
  const hasApprox = withNum.some((a) => a.state === "failed");
  const valText = withNum.length > 0 ? t("cloud.manus_total_left", { n: `${hasApprox ? "≈" : ""}${fmtNum(sum)}` }) : "—";
  const head = `<button type="button" class="ca-grp" data-cloud-act="toggle-manus" aria-expanded="${manusOpen}">` +
    `<span class="res-name">${manusOpen ? "▾" : "▸"} <b>Manus</b> <span class="ca-cnt">${esc(t("cloud.accounts_count", { n: accounts.length }))}</span></span>` +
    `<span class="res-val${withNum.length === 0 ? " muted" : ""}">${esc(valText)}</span></button>`;
  if (!manusOpen) {
    const sample = accounts.find((a) => a.max_refresh_credits != null && a.next_refresh != null);
    const info = sample
      ? esc(t("cloud.manus_daily_each", { n: fmtNum(sample.max_refresh_credits!), time: hhmm(sample.next_refresh!) }))
      : "";
    return `${head}<div class="res-sub">${info ? `<span>${info}</span>` : ""}${tag("auto", t("cloud.manus_tag"))}</div>`;
  }
  const scale = Math.max(1000, ...withNum.map((a) => a.total_credits!));
  const rows = accounts.map((a) => {
    const key = `manus:${a.label}`;
    const open = openDetails.has(key);
    const low = manusLow(a);
    const approx = a.state === "failed" && a.total_credits != null ? "≈" : "";
    const width = a.total_credits != null ? Math.min(100, Math.round((a.total_credits / scale) * 100)) : 0;
    const btn = `<button type="button" class="ca-acct-btn${a.active ? " on" : ""}" data-cloud-det="${esc(key)}" aria-expanded="${open}">` +
      `<span class="ca-dt${a.active ? " g" : ""}"></span>${esc(a.label)} ${open ? "▾" : "▸"}</button>`;
    const bar = `<span class="ca-mini"><i class="${low ? "o" : ""}" style="width:${width}%"></i></span>`;
    const num = `<span class="ca-pct${low ? " o" : ""}">${a.total_credits != null ? esc(`${approx}${fmtNum(a.total_credits)}`) : "—"}</span>`;
    const right = a.state === "auth"
      ? `<span class="ca-rs"><span class="ca-val-o">${esc(t("cloud.manus_auth_err"))}</span>${settingsLink(t("cloud.manus_go_settings"))}</span>`
      : `<span class="ca-rs">${a.next_refresh != null ? esc(formatRemaining(a.next_refresh - now)) : "—"}</span>`;
    const det = open ? `<div class="ca-det">${manusDetailParts(a)}</div>` : "";
    return `${btn}${bar}${num}${right}${det}`;
  }).join("");
  return `${head}<div class="ca-accts">${rows}</div>`;
}

export function cloudAssistHtml(data: CloudAssistView, now: number): string {
  const auto = museSection(data.muse, now) + manusSection(data.manus, now) + duetAutoHtml(data.duet, now) + geminiAutoHtml(data.gemini, now);
  const none =
    duetNoneHtml(data.duet, now) +
    geminiNoneHtml(data.gemini, now) +
    `<div class="res-row"><span class="res-name"><b>${esc(t("cloud.chatgpt_name"))}</b></span><span class="res-val muted">—</span></div>` +
    `<div class="res-sub"><span>${esc(t("cloud.chatgpt_desc"))}</span>${urlLink(CLOUD_URLS.chatgpt, t("cloud.chatgpt_link"))}</div>` +
    `<div class="res-row"><span class="res-name"><b>${esc(t("cloud.instinct_name"))}</b>${esc(t("cloud.instinct_beta"))}</span><span class="res-val muted">—</span></div>` +
    `<div class="res-sub"><span>${esc(t("cloud.instinct_desc"))}</span>${urlLink(CLOUD_URLS.instinct, t("cloud.instinct_link"))}</div>`;
  return `
  <header class="head">
    <button id="cloud-back" class="icon-btn" type="button" aria-label="${esc(t("cloud.back"))}" title="${esc(t("cloud.back"))}">‹</button>
    <span class="title">${esc(t("cloud.title"))}</span>
    <button id="cloud-refresh" class="icon-btn" type="button" aria-label="${esc(t("refresh"))}" title="${esc(t("refresh"))}">
      <svg width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true"><path d="M13 8a5 5 0 1 1-1.5-3.6"></path><path d="M13 2.5v2.5h-2.5"></path></svg>
    </button>
    ${closeBtn()}
  </header>
  <section class="res-sec"><h3>${esc(t("cloud.sec_auto"))}</h3>${auto}</section>
  <section class="res-sec"><h3>${esc(t("cloud.sec_none"))}</h3>${none}</section>
  <div class="res-foot">${esc(t("updated", { time: hhmm(now) }))}</div>`;
}

export function renderCloudAssist(data: CloudAssistView, now: number) {
  $("view-cloud").innerHTML = cloudAssistHtml(data, now);
}

export function manusErrorMsg(code: string): string {
  if (code === "label_invalid") return t("cloud.err_label_invalid");
  if (code === "label_taken") return t("cloud.err_label_taken");
  if (code === "key_invalid") return t("cloud.err_key_invalid");
  if (code === "network") return t("cloud.err_network");
  return t("cloud.err_other");
}

export function cloudSettingsHtml(manus: ManusAccount[], ui: CloudSettingsUi): string {
  const rows = manus.map((a) =>
    `<div class="ca-set-row"><span class="ca-set-plat">Manus</span>` +
    `<span class="ca-set-info">${esc(t("cloud.settings_saved", { label: a.label }))}</span>` +
    `<span class="res-sub" style="margin:0"><a href="#" data-cloud-rm="${esc(a.label)}">${esc(t("cloud.settings_remove"))}</a></span></div>`,
  ).join("");
  const form = ui.adding
    ? `<div class="ca-set-form">` +
      `<div class="ca-set-inputs">` +
      `<input id="ca-label" class="name-in ca-in-label" type="text" maxlength="8" value="${esc(ui.label)}" placeholder="${esc(t("cloud.settings_label_ph"))}">` +
      `<input id="ca-key" class="name-in ca-in-key" type="password" autocomplete="off" placeholder="${esc(t("cloud.settings_key_ph"))}">` +
      `</div>` +
      (ui.error ? `<div class="ca-set-err">${esc(ui.error)}</div>` : "") +
      `<div class="ca-set-btns">` +
      `<button type="button" class="pill primary" data-cloud-set="save"${ui.saving ? " disabled" : ""}>${esc(t(ui.saving ? "cloud.settings_saving" : "cloud.settings_save"))}</button>` +
      `<button type="button" class="pill" data-cloud-set="cancel"${ui.saving ? " disabled" : ""}>${esc(t("cloud.settings_cancel"))}</button>` +
      `<span class="grow"></span><span class="res-sub" style="margin:0">${urlLink(CLOUD_URLS.manusKeys, t("cloud.settings_gen_key"))}</span>` +
      `</div></div>`
    : `<div class="ca-set-row"><span class="ca-set-plat"></span><button type="button" class="pill primary" data-cloud-set="open-add">${esc(t("cloud.settings_add_btn"))}</button></div>`;
  return `<section class="sec" id="cloud-settings"><h3>${esc(t("cloud.settings_title"))}</h3>${rows}${form}` +
    `<div class="res-sub" style="margin-top:2px">${esc(t("cloud.settings_muse_hint"))}</div></section>`;
}

export async function fetchCloudAssistView(): Promise<CloudAssistView> {
  return invoke<CloudAssistView>("cloud_assist_view").catch(() => ({ manus: [], muse: [], duet: null, gemini: null }));
}

export function bindCloudAssistEvents(actions: {
  setView: (v: ViewName) => void;
  render: () => void;
  openSettings: () => Promise<void>;
  refresh: () => Promise<void>;
}) {
  $("cloud-open").addEventListener("click", () => {
    actions.setView("cloud");
    actions.render();
  });
  $("view-cloud").addEventListener("click", (e) => {
    const el = e.target as HTMLElement;
    if (el.closest("#cloud-back")) { actions.setView("main"); actions.render(); return; }
    if (el.closest("#cloud-refresh")) { void actions.refresh(); return; }
    const det = el.closest<HTMLElement>("[data-cloud-det]")?.dataset.cloudDet;
    if (det) {
      if (openDetails.has(det)) openDetails.delete(det); else openDetails.add(det);
      actions.render();
      return;
    }
    const act = el.closest<HTMLElement>("[data-cloud-act]")?.dataset.cloudAct;
    if (act) {
      e.preventDefault();
      if (act === "toggle-muse") { museOpen = !museOpen; actions.render(); }
      else if (act === "toggle-manus") { manusOpen = !manusOpen; actions.render(); }
      else if (act === "open-settings") void actions.openSettings();
      else if (act === "duet-read") void startDuetRead(actions.render, actions.refresh);
      else if (act === "gemini-read") void startGeminiRead(actions.render, actions.refresh);
      return;
    }
    const a = el.closest<HTMLElement>("[data-cloud-url]");
    if (a) {
      e.preventDefault();
      void invoke("open_usage_page", { url: a.dataset.cloudUrl }).catch(() => {});
    }
  });
}
