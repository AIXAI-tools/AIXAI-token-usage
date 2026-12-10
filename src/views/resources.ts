// AI 資源表（子頁）：一頁列出各平台的額度、重置、AItoken 怎麼讀到。
// 數字只沿用主畫面已讀到的資料（plan view、Google 抵免額、Colab），不新增讀取；
// 官方沒有讀取方式的（Flow、Jules）只顯示說明＋官方連結，不顯示數字、不讓使用者手填。
import { invoke } from "@tauri-apps/api/core";
import { $, closeBtn, esc, formatRemaining, hhmm, mmdd, t, type ViewName } from "../util";
import { colabStatusHtml, connectGCredits, fetchGCreditsView, formatMoney, gcreditsExtraHtml, openGCreditsBilling, openGCreditsCredits, type ColabView, type GCreditsView } from "./gcredits";
import type { PlanView, ProviderId } from "./planTypes";

/** 這些網址要和 Rust 端 open_usage_page 的白名單一致 */
export const RESOURCE_URLS = {
  flow: "https://one.google.com/ai/activity",
  jules: "https://jules.google",
  stitch: "https://stitch.withgoogle.com",
} as const;

/** Claude in Chrome 讀到的 Flow 點數（Rust flow_credits_view；沒讀過是 null） */
export type FlowCredits = { credits: number; checked_at: number; daily?: number | null; monthly?: number | null; next_refresh?: number | null };

/** AI Pro 的 Flow 點數：每月 1,000（帳單週期開始補）＋每天 50（不累積） */
export const FLOW_MONTHLY = 1000;
export const FLOW_DAILY = 50;

/**
 * 平常照「每天 50／每月 1,000」估算，讀到實際數字時用實際值：
 * - 讀到後跨日 → 每日點數估回 50（官方：當天第一次生成時補）
 * - 過了下次補點時間 → 每月點數估回 1,000
 * 估算不扣讀到之後的用量（沒有資料），所以是「最多剩」。
 */
export function flowEstimate(f: FlowCredits, nowSec: number): { total: number; estimated: boolean } {
  const read = new Date(f.checked_at * 1000);
  const newDay = read.toDateString() !== new Date(nowSec * 1000).toDateString();
  const newCycle = f.next_refresh != null && nowSec >= f.next_refresh;
  if (!newDay && !newCycle) return { total: f.credits, estimated: false };
  const daily = newDay ? FLOW_DAILY : f.daily;
  const monthly = newCycle ? FLOW_MONTHLY : f.monthly;
  if (daily != null && monthly != null) return { total: daily + monthly, estimated: true };
  // 頁面沒分開顯示時：只換掉知道的那一部分
  if (newCycle) return { total: FLOW_MONTHLY + (daily ?? FLOW_DAILY), estimated: true };
  return { total: f.credits, estimated: true };
}

export type ResourcesInput = {
  plan: PlanView | null;
  gcredits: GCreditsView | null;
  colab: ColabView | null;
  flow: FlowCredits | null;
  /** Unix 秒 */
  now: number;
};

const PROVIDERS: { id: ProviderId; name: string }[] = [
  { id: "claude", name: "Claude" },
  { id: "codex", name: "Codex" },
  { id: "antigravity", name: "Antigravity" },
];

const tag = (kind: "auto" | "mute", text: string) => `<span class="res-tag ${kind}">${esc(text)}</span>`;
const link = (url: string, text: string) => `<a href="#" data-res-url="${esc(url)}">${esc(text)}</a>`;

function item(name: string, value: string, subs: string[], muted = false): string {
  const val = `<span class="res-val${muted ? " muted" : ""}">${value}</span>`;
  return `<div class="res-row"><span class="res-name">${name}</span>${val}</div>${subs.map((s) => `<div class="res-sub">${s}</div>`).join("")}`;
}

function providerItems(v: ResourcesInput): string[] {
  const rows = v.plan?.rows ?? [];
  const out: string[] = [];
  for (const p of PROVIDERS) {
    const mine = rows.filter((r) => r.provider === p.id);
    if (mine.length === 0) continue;
    const value = t("res.week_left", { list: mine.map((r) => `${esc(r.label)} <b>${Math.round(Math.max(0, Math.min(100, r.weekly_left)))}%</b>`).join(" · ") });
    const next = Math.min(...mine.map((r) => r.weekly_resets_at));
    const rule = `${esc(t("res.rule_5h_week"))} · ${esc(t("res.next_reset", { in: formatRemaining(next - v.now) }))}`;
    out.push(item(`<b>${esc(p.name)}</b>`, value, [`<span>${rule}</span>${tag("auto", t(`res.src_${p.id}`))}`]));
  }
  return out;
}

/** Google Cloud 那列可以點開看明細（2026-12-10 從主畫面搬來） */
let gcOpen = false;

function gcreditsItem(g: GCreditsView | null): string {
  const linked = Boolean(g && g.enabled && g.state !== "not_connected");
  const ok = linked && g!.state !== "waiting_export";
  const value = ok && g
    ? t("gcredits.left_of", { left: esc(`≈${formatMoney(g.remaining, g.currency, 1)}`), total: String(Math.round(g.total)) })
    : "—";
  const src = ok ? tag("auto", t("res.src_gcredits")) : tag("mute", t(linked ? "res.waiting" : "res.not_connected"));
  const name = esc(t("res.gcredits"));
  const head = linked
    ? `<button type="button" class="res-toggle" data-act="gc-toggle" aria-expanded="${gcOpen}">${gcOpen ? "▾" : "▸"} <b>${name}</b></button>`
    : `<b>${name}</b>`;
  const extra = linked && g ? `<div class="res-gc">${gcreditsExtraHtml(g, gcOpen)}</div>` : "";
  return item(head, value, [`<span>${esc(t("res.gcredits_rule"))}</span>${src}`], !ok) + extra;
}

function colabItem(c: ColabView | null): string {
  const ok = Boolean(c && c.state === "ok" && c.balance !== null);
  // 查詢失敗但有上次的數字：照舊顯示「≈上次餘額」
  const cached = c?.state === "failed" && c.balance !== null;
  const value = (ok || cached) && c ? `<b>${cached ? "≈" : ""}${c.balance!.toFixed(1)}</b> CU` : "—";
  const src = ok ? tag("auto", t("res.src_colab")) : tag("mute", t(c?.state === "not_installed" ? "res.not_installed" : "res.read_failed"));
  const status = c && c.state !== "not_installed" ? ` · ${colabStatusHtml(c)}` : "";
  return item("<b>Colab</b>", value, [`<span>${esc(t("res.colab_rule"))}${status}</span>${src}`], !ok && !cached);
}

function flowItem(f: FlowCredits | null, nowSec: number): string {
  const rule = `<span>${esc(t("res.flow_rule"))}</span>`;
  const see = link(RESOURCE_URLS.flow, t("res.see_left"));
  if (!f) return item(`<b>${esc(t("res.flow"))}</b>`, "—", [rule, `${tag("mute", t("res.flow_never"))}${see}`], true);
  const est = flowEstimate(f, nowSec);
  const num = est.total.toLocaleString("en-US");
  const value = t("res.flow_left", { n: `${est.estimated ? "≈" : ""}<b>${num}</b>` });
  const when = `${mmdd(f.checked_at)} ${hhmm(f.checked_at)}`;
  const src = est.estimated ? t("res.flow_estimated", { when }) : t("res.flow_read", { when });
  return item(`<b>${esc(t("res.flow"))}</b>`, value, [rule, `${tag("auto", t("res.src_flow"))}<span>${esc(src)}</span>${see}`]);
}

export function resourcesHtml(v: ResourcesInput): string {
  const auto = [...providerItems(v), gcreditsItem(v.gcredits), colabItem(v.colab), flowItem(v.flow, v.now)].join("");
  const manual = [
    item("<b>Jules</b>", "—", [`<span>${esc(t("res.jules_rule"))}</span>${link(RESOURCE_URLS.jules, t("res.open"))}`], true),
  ].join("");
  const tools = [
    item(esc("Chrome DevTools MCP"), esc(t("res.free")), [], true),
    item(esc(t("res.stitch")), esc(t("res.unused")), [link(RESOURCE_URLS.stitch, t("res.open"))], true),
  ].join("");
  return `
  <header class="head">
    <button id="res-back" class="icon-btn" type="button" aria-label="${esc(t("res.back"))}" title="${esc(t("res.back"))}">‹</button>
    <span class="title">${esc(t("res.title"))}</span>
    ${closeBtn()}
  </header>
  <section class="res-sec"><h3>${esc(t("res.sec_auto"))}</h3>${auto}</section>
  <section class="res-sec"><h3>${esc(t("res.sec_manual"))}</h3>${manual}</section>
  <section class="res-sec"><h3>${esc(t("res.sec_tools"))}</h3>${tools}</section>
  <div class="res-foot">${esc(t("res.foot"))}</div>`;
}

export function renderResources(v: ResourcesInput) {
  $("view-resources").innerHTML = resourcesHtml(v);
}

export function bindResourcesEvents(actions: {
  setView: (v: ViewName) => void;
  render: () => void;
  openSettings: () => Promise<void>;
  setGCredits: (v: GCreditsView) => void;
}) {
  $("res-open").addEventListener("click", () => { actions.setView("resources"); actions.render(); });
  $("view-resources").addEventListener("click", (e) => {
    const el = e.target as HTMLElement;
    if (el.closest("#res-back")) { actions.setView("main"); actions.render(); return; }
    const act = el.closest<HTMLElement>("[data-act]")?.dataset.act;
    if (act) {
      e.preventDefault();
      if (act === "gc-toggle") { gcOpen = !gcOpen; actions.render(); }
      else if (act === "gc-open-billing") openGCreditsBilling();
      else if (act === "gc-open-credits") openGCreditsCredits();
      else if (act === "gc-open-settings") void actions.openSettings();
      else if (act === "gc-reconnect") {
        void connectGCredits().then(async (res) => {
          if (!res.ok) return;
          const v = await fetchGCreditsView();
          if (v) actions.setGCredits(v);
          actions.render();
        });
      }
      return;
    }
    const a = el.closest<HTMLElement>("[data-res-url]");
    if (a) {
      e.preventDefault();
      void invoke("open_usage_page", { url: a.dataset.resUrl }).catch(() => {});
    }
  });
}
