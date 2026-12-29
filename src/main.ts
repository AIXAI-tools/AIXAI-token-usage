import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  $,
  applyLang,
  dict,
  load,
  save,
  zhTW,
  type Prepare,
  type ReportDto,
  type Settings,
  type Snapshot,
  type UpdateState,
  type ViewName,
} from "./util";
import { bindMainEvents, renderMain } from "./views/main";
import { bindSettingsEvents, renderSettings as renderSettingsView } from "./views/settings";
import { bindUpdateEvents, renderUpdate } from "./views/update";
import {
  bindReportEvents,
  newForm,
  renderReport as renderReportView,
  renderReports as renderReportsView,
  type ReportForm,
} from "./views/report";
import { getAgyStatusline } from "./views/agyStatus";
import { getClaudeStatusline, getTerminalLine } from "./views/claudeStatus";
import { dismissModelChange, getModelWatch, reportModelChange, type ModelWatchState } from "./views/modelWatch";
import { bindFeatureEvents, type FeatureState } from "./featureEvents";
import { createPanel, hasDraft } from "./panel";
import { getPlanView, planPending, reopenPlan, repaintMain, startPlan } from "./planFeature";
import { bindResourcesEvents, renderResources, type FlowCredits } from "./views/resources";
import { fetchColabView, fetchGCreditsView, type ColabView, type GCreditsUiState, type GCreditsView } from "./views/gcredits";
import {
  bindCloudAssistEvents,
  fetchCloudAssistView,
  renderCloudAssist,
  type CloudAssistView,
  type CloudSettingsUi,
} from "./views/cloudAssist";
import { cloudFixtureData, readCloudFixture } from "./views/cloudAssist.fixtures";

applyLang(dict === zhTW);
let showUsed = load<boolean>("showUsed", false);
const collapsed = load<Record<string, boolean>>("collapsed", {});

let snapshot: Snapshot = { refreshing: true, providers: [] };
let settings: Settings | null = null;
let view: ViewName = "main";
let upd: UpdateState | null = null;
let addPlatform: "claude" | "codex" = "claude";
let addHint: { dir: string; command: string } | null = null;
let detectMsg = "";
let reportUnread = false;

let rep: ReportForm = newForm();
let prep: Prepare | null = null;
let reports: ReportDto[] = [];
let newReplyIds = new Set<string>();
let repChecking = false;
let mwReportPending = false;
// Claude 狀態列、新模型偵測的狀態（事件在 featureEvents.ts）
const ext: FeatureState = { claudeStatus: null, csInstalling: null, csFailed: null, modelWatch: null, mwChecking: false, term: null, agyStatus: { state: null, busy: false, error: null } };
let gcreditsView: GCreditsView | null = null;
let colabView: ColabView | null = null;
let flowCredits: FlowCredits | null = null;
let gcUi: GCreditsUiState = { connecting: false, syncing: false, error: null };
const caFixture = readCloudFixture();
let cloudView: CloudAssistView = caFixture ? cloudFixtureData(caFixture, Math.floor(Date.now() / 1000)) : { manus: [], muse: [], duet: null, gemini: null };
let cloudUi: CloudSettingsUi = { adding: false, saving: false, label: "", error: null };

async function refreshCloud() {
  const now = Math.floor(Date.now() / 1000);
  cloudView = caFixture ? cloudFixtureData(caFixture, now) : await fetchCloudAssistView();
  if (view === "cloud" || view === "settings") render();
}

async function openUpdate() {
  upd = await invoke<UpdateState>("get_update_state").catch(() => upd);
  view = "update";
  render();
}

function applyDots() {
  $("gear-dot").hidden = !(upd?.has_update || reportUnread || hasDraft(rep));
}

function renderReport() {
  renderReportView(rep, prep, reportUnread);
}

async function openReport(ref: ReportDto | null = null) {
  // 有沒送出的草稿就接著寫：同一則回覆、或從「回報」按鈕回來時都保留
  if (ref) {
    if (rep.ref === ref.id && hasDraft(rep)) { /* 同一則回覆的草稿 */ } else {
      rep = newForm();
      rep.ref = ref.id;
      rep.title = `Re: ${ref.title}`.slice(0, 100);
      mwReportPending = false;
    }
  } else if ((rep.ref || rep.doneId) && !hasDraft(rep)) {
    rep = newForm();
    mwReportPending = false;
  }
  prep = await invoke<Prepare>("report_prepare").catch(() => prep);
  view = "report";
  render();
}

async function openModelReport() {
  const draft = await reportModelChange();
  if (!draft) return;
  rep = newForm();
  rep.kind = "idea";
  rep.title = draft.title.slice(0, 100);
  rep.body = draft.body.slice(0, 5000);
  rep.a_sys = true;
  rep.a_status = false;
  rep.a_shot = false;
  rep.a_log = false;
  rep.want = true;
  mwReportPending = true;
  prep = await invoke<Prepare>("report_prepare").catch(() => prep);
  view = "report";
  render();
}

function renderReports() {
  renderReportsView(reports, newReplyIds, repChecking);
}

async function loadReports() {
  reports = await invoke<ReportDto[]>("report_list").catch(() => reports);
}

async function openReports() {
  await loadReports();
  newReplyIds = new Set(reports.flatMap((r) => r.replies.filter((p) => p.unread).map((p) => p.rid)));
  view = "reports";
  render();
  // 進來看過就算已讀（本次畫面仍標「新」）
  for (const r of reports) if (r.replies.some((p) => p.unread)) void invoke("report_mark_seen", { id: r.id }).catch(() => {});
}

function settingsState() {
  const claudeSources = Object.fromEntries(
    snapshot.providers.filter((p) => p.id === "claude").map((p) => [p.key, { source: p.source, as_of: p.as_of }]),
  );
  const agyLiveAt = snapshot.providers.find((p) => p.id === "antigravity" && p.source === "live")?.as_of ?? null;
  return { settings, upd, reportUnread: reportUnread || hasDraft(rep), addPlatform, addHint, detectMsg, ...ext, claudeSources, agyLiveAt, gcredits: gcreditsView, gcUi, cloudManus: cloudView.manus, cloudUi };
}

function renderSettings() {
  renderSettingsView(settingsState());
}

async function loadHint() {
  addHint = await invoke<{ dir: string; command: string } | null>("add_account_hint", { platform: addPlatform }).catch(() => null);
}

async function openSettings() {
  settings = await invoke<Settings>("get_settings").catch(() => settings);
  detectMsg = "";
  await Promise.all([
    loadHint(),
    getClaudeStatusline().then((cs) => { if (cs) ext.claudeStatus = cs; }),
    getTerminalLine().then((tl) => { if (tl) ext.term = tl; }),
    getAgyStatusline().then((s) => { ext.agyStatus = { state: s, busy: false, error: null }; }),
    fetchGCreditsView().then((v) => { if (v) gcreditsView = v; }),
    refreshCloud(),
  ]);
  view = "settings";
  $("view-settings").innerHTML = ""; // 重新打開時從最上面開始（不沿用上次的捲動位置）
  render();
}

function closeSettings() {
  view = "main";
  render();
}

let lastHeight = 0;
let reopening = false; // 藏著的面板正在換成最新數字：畫好之前不回報高度，Rust 收到高度才會顯示
function fit() {
  if (reopening || (view === "main" && planPending())) return;
  // 面板高度跟著內容走，交給 Rust 端調整並貼齊右下角
  const h = Math.ceil($("panel").getBoundingClientRect().height);
  if (h > 0 && h !== lastHeight) {
    lastHeight = h;
    invoke("panel_resize", { height: h }).catch(() => {});
  }
}

function render() {
  const isMain = view === "main";
  $("view-main").hidden = !isMain;
  $("view-settings").hidden = view !== "settings";
  $("view-update").hidden = view !== "update";
  $("view-report").hidden = view !== "report";
  $("view-reports").hidden = view !== "reports";
  $("view-resources").hidden = view !== "resources";
  $("view-cloud").hidden = view !== "cloud";
  applyDots();
  panel.sync();
  if (view === "report") {
    renderReport();
    fit();
    return;
  }
  if (view === "reports") {
    renderReports();
    fit();
    return;
  }
  if (view === "settings") {
    renderSettings();
    fit();
    return;
  }
  if (view === "update") {
    renderUpdate(upd);
    fit();
    return;
  }
  if (view === "resources") {
    renderResources({ plan: getPlanView(), gcredits: gcreditsView, colab: colabView, flow: flowCredits, now: Math.floor(Date.now() / 1000) });
    fit();
    return;
  }
  if (view === "cloud") {
    renderCloudAssist(cloudView, Math.floor(Date.now() / 1000));
    fit();
    return;
  }
  renderMain(snapshot, showUsed, collapsed, ext.modelWatch, ext.csInstalling, ext.csFailed);
  // 有額度規劃時由它畫完再量；在這裡先量會量到還沒換上去的版面，視窗會縮一下又放大
  if (!getPlanView()) fit();
}

// ---- 事件 ----
bindMainEvents({
  collapsed,
  toggleShowUsed: () => {
    showUsed = !showUsed;
    save("showUsed", showUsed);
  },
  setSnapshot,
  render,
  openSettings,
});

bindSettingsEvents(
  settingsState,
  {
    setSettings: (s) => { settings = s; },
    setAddPlatform: (p) => { addPlatform = p; },
    setDetectMsg: (m) => { detectMsg = m; },
    loadHint,
    closeSettings,
    openUpdate,
    openReport,
    setGCredits: (v) => { gcreditsView = v; },
    setGCUi: (u) => { gcUi = { ...gcUi, ...u }; },
    setCloudUi: (u) => { cloudUi = { ...cloudUi, ...u }; },
    refreshCloud,
    fit,
  },
);
bindResourcesEvents({
  openSettings,
  setGCredits: (v) => { gcreditsView = v; },
  setView: (v) => {
    view = v;
    // 打開資源表時重讀一次 Flow 點數（Claude in Chrome 剛寫入的也看得到）
    if (v === "resources") void invoke<FlowCredits | null>("flow_credits_view").then((f) => { flowCredits = f; if (view === "resources") render(); }).catch(() => {});
  },
  render,
});
bindCloudAssistEvents({
  openSettings,
  refresh: refreshCloud,
  setView: (v) => {
    view = v;
    if (v === "cloud") void refreshCloud();
  },
  render,
});
bindUpdateEvents({
  getView: () => view,
  setView: (v) => { view = v; },
  setUpd: (u) => { upd = u; },
  render,
});
bindReportEvents(
  () => ({ rep, prep, reportUnread, reports, newReplyIds, repChecking }),
  {
    getView: () => view,
    setView: (v) => { view = v; },
    setRep: (r) => { rep = r; },
    setReports: (l) => { reports = l; },
    setRepChecking: (b) => { repChecking = b; },
    render,
    fit,
    openReports,
    openReport,
    openUpdate,
    onReportSent: () => {
      panel.sync(); // 送出成功後草稿換成「已送出」畫面，避免重開又送一次
      if (!mwReportPending) return;
      mwReportPending = false;
      void (async () => {
        const mw = ext.modelWatch ?? await getModelWatch();
        for (const c of mw?.pending ?? []) {
          const next = await dismissModelChange(c.platform);
          if (next) ext.modelWatch = next;
        }
        if (view === "main" || view === "settings") render();
      })();
    },
  },
);

bindFeatureEvents(ext, {
  getView: () => view,
  render,
  setSnapshot,
  claudeSettled: () => (claudeBusy() ? new Promise((done) => claudeWaiters.push(done)) : Promise.resolve()),
  openModelReport,
});

// 面板收起與還原（panel.ts）：放在 bindReportEvents 之後，回報表單先更新內容、草稿才同步到最新
const panel = createPanel({
  getView: () => view,
  getRep: () => rep,
  getMwPending: () => mwReportPending,
  restore: (d) => {
    rep = { ...newForm(), ...d.rep };
    mwReportPending = !!d.mwReportPending;
  },
  onDraftChange: () => { applyDots(); if (view === "settings") renderSettings(); },
});

async function pullSettings() {
  const s = await invoke<Settings>("get_settings").catch(() => null);
  if (s) {
    settings = s;
    applyLang(s.zh);
  }
}

async function syncSettings() {
  await pullSettings();
  render();
}

const pullSnapshot = () => invoke<Snapshot>("get_snapshot").then(setSnapshot).catch(() => {});

/** 主畫面以外的狀態：開面板時各抓一次，晚一點到沒關係 */
function pullRest() {
  invoke<boolean>("report_unread").then((u) => { reportUnread = u; applyDots(); }).catch(() => {});
  invoke<UpdateState>("get_update_state").then((s) => { upd = s; if (view === "main") applyDots(); }).catch(() => {});
  void getModelWatch().then((mw) => { if (mw) { ext.modelWatch = mw; if (view === "main" || view === "settings") render(); } });
  void getClaudeStatusline().then((cs) => { if (cs) { ext.claudeStatus = cs; if (view === "settings") render(); } });
  void fetchGCreditsView().then((v) => {
    if (!v) return;
    gcreditsView = v;
    if (view === "resources") render();
    else if (view === "settings") renderSettings();
  });
  refreshColab();
}

// 面板收起後先藏著（panel.rs）：藏著時收不到任何事件，所以再打開時全部重抓，畫好才顯示
async function reopen() {
  reopening = true;
  view = "main";
  await Promise.all([pullSnapshot(), pullSettings(), reopenPlan()]);
  render();
  repaintMain();
  (document.activeElement as HTMLElement | null)?.blur();
  $("groups").scrollTop = 0;
  reopening = false;
  lastHeight = 0;
  fit();
  pullRest();
}

// 三家各自送來，先後可能顛倒：只收序號比較新的
function setSnapshot(s: Snapshot) {
  if ((s.rev ?? 0) < (snapshot.rev ?? 0)) return;
  snapshot = s;
  if (!claudeBusy()) claudeWaiters.splice(0).forEach((done) => done());
}
const claudeWaiters: (() => void)[] = [];
const claudeBusy = () => snapshot.providers.some((p) => p.id === "claude" && p.refreshing);

listen<Snapshot>("snapshot", (e) => { setSnapshot(e.payload); if (view === "main") render(); });
listen("settings-changed", () => { void syncSettings(); });
listen<boolean>("reports-changed", (e) => { reportUnread = e.payload; applyDots(); if (view === "settings") renderSettings(); });
listen<UpdateState>("update-state", (e) => { upd = e.payload; render(); });
listen<ModelWatchState>("model-watch", (e) => { ext.modelWatch = e.payload; if (view === "main" || view === "settings") render(); });
listen("open-model-report", () => { void openModelReport(); });
void pullSnapshot().then(render);
pullRest();
const started = syncSettings().then(async () => {
  // 測試用：AITOKEN_START_VIEW=settings 直接進設定頁
  await panel.start(); // 只放回回報草稿，頁面一律從主畫面開始
  const sv0 = await invoke<string>("start_view").catch(() => "");
  if (caFixture) { view = "cloud"; render(); }
  else if (sv0 === "settings") await openSettings();
  else if (sv0 === "update") await openUpdate();
  else if (sv0 === "report") { await invoke("capture_panel_shot").catch(() => {}); await openReport(); }
  else if (sv0 === "reports") await openReports();
});
// 額度規劃：新版面板、計畫分頁、設定頁的重置券（planFeature.ts）
const planned = startPlan({
  getView: () => view,
  getProviders: () => snapshot.providers,
  fit,
  render,
  openSettings,
});
// 都畫好了才通知 Rust：之後收起會藏著，再打開就送 panel-open 來
void Promise.all([started, planned, listen("panel-open", () => { void reopen(); })]).then(() => invoke("panel_booted")).catch(() => {});
// Colab 餘額：開面板時查一次，之後每 5 分鐘再查（後端也快取 5 分鐘）；跑 GPU 時數字才會動
function refreshColab() {
  void fetchColabView().then((c) => {
    const changed = JSON.stringify(c) !== JSON.stringify(colabView);
    colabView = c;
    if (changed && view === "resources") render();
  });
}
setInterval(refreshColab, 300_000);
// 重置倒數每 30 秒重畫一次（不重新查詢）
setInterval(() => { if (view === "main" || view === "resources" || view === "cloud") render(); }, 30_000);
