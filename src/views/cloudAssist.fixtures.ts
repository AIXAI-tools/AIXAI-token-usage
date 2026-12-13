// 開發預覽假資料：網址帶 ?cafixture=single|multi|empty|auth|gemhigh 時使用；?duetui=／?gemui=reading|failed|no_ocr 預覽讀取狀態。
// 不含任何真實金鑰。
import type { CloudAssistView } from "./cloudAssist";

export type CloudFixtureName = "single" | "multi" | "empty" | "auth" | "gemhigh";

export function readCloudFixture(): CloudFixtureName | null {
  const v = new URLSearchParams(location.search).get("cafixture");
  if (v === "single" || v === "multi" || v === "empty" || v === "auth" || v === "gemhigh") return v;
  return null;
}

export function cloudFixtureData(name: CloudFixtureName, nowSec: number): CloudAssistView {
  const day = 86400;
  const hour = 3600;
  const next8am = nowSec + 19 * hour + 48 * 60;
  if (name === "empty") return { manus: [], muse: [], duet: null, gemini: null };
  if (name === "gemhigh") {
    return {
      duet: null,
      gemini: { plan: "PRO", five_hour_pct: 85, five_hour_reset: nowSec + 2 * hour, weekly_pct: 92, weekly_reset: nowSec + 2 * day + 4 * hour, checked_at: nowSec - 60 },
      muse: [],
      manus: [],
    };
  }
  if (name === "single") {
    return {
      duet: { weekly_used: 1.67, weekly_limit: 500, day_used: 1.67, day_limit: 75, weekly_reset: nowSec + 4 * day + 15 * hour, checked_at: nowSec - 3 * 60 },
      gemini: { plan: "PRO", five_hour_pct: 35, five_hour_reset: nowSec + 3 * hour, weekly_pct: 12, weekly_reset: nowSec + 2 * day + 4 * hour, checked_at: nowSec - 2 * 60 },
      muse: [
        {
          label: "ist7",
          plan: "免費方案",
          weekly_used_pct: 13,
          weekly_reset: nowSec + 3 * day + 23 * hour,
          extra_left: 7_000_000_000,
          checked_at: nowSec - 7 * 60,
          active: true,
        },
      ],
      manus: [
        {
          label: "ist7",
          state: "ok",
          total_credits: 1240,
          refresh_credits: 300,
          max_refresh_credits: 300,
          next_refresh: next8am,
          checked_at: nowSec - 60,
          active: true,
        },
      ],
    };
  }
  if (name === "auth") {
    return {
      duet: { weekly_used: 420, weekly_limit: 500, day_used: null, day_limit: null, weekly_reset: nowSec - hour, checked_at: nowSec - 6 * day },
      gemini: null,
      muse: [
        {
          label: "ist7",
          plan: "免費方案",
          weekly_used_pct: 13,
          weekly_reset: nowSec + 3 * day + 23 * hour,
          extra_left: 7_000_000_000,
          checked_at: nowSec - 7 * 60,
          active: true,
        },
      ],
      manus: [
        {
          label: "ist7",
          state: "auth",
          total_credits: 1240,
          refresh_credits: 300,
          max_refresh_credits: 300,
          next_refresh: next8am,
          checked_at: nowSec - 3 * hour,
          active: false,
        },
        {
          label: "aixa",
          state: "ok",
          total_credits: 300,
          refresh_credits: 300,
          max_refresh_credits: 300,
          next_refresh: next8am,
          checked_at: nowSec - 60,
          active: true,
        },
      ],
    };
  }
  // multi：Muse 3 個（含一個已過重設＋超過 7 天未讀、一個 92%），Manus 2 個（含一個低於 300），Gemini 5 小時已過重設
  return {
    duet: null,
    gemini: { plan: "PRO", five_hour_pct: 40, five_hour_reset: nowSec - 30 * 60, weekly_pct: 12, weekly_reset: nowSec + 2 * day + 4 * hour, checked_at: nowSec - 2 * hour },
    muse: [
      {
        label: "aixa",
        plan: "免費方案",
        weekly_used_pct: 40,
        weekly_reset: nowSec - 1 * day,
        extra_left: 2_000_000_000,
        checked_at: nowSec - 9 * day,
        active: false,
      },
      {
        label: "ist7",
        plan: "免費方案",
        weekly_used_pct: 13,
        weekly_reset: nowSec + 3 * day + 23 * hour,
        extra_left: 7_000_000_000,
        checked_at: nowSec - 7 * 60,
        active: true,
      },
      {
        label: "zen",
        plan: "免費方案",
        weekly_used_pct: 92,
        weekly_reset: nowSec + 1 * day + 4 * hour,
        extra_left: 0,
        checked_at: nowSec - 2 * hour,
        active: false,
      },
    ],
    manus: [
      {
        label: "ist7",
        state: "ok",
        total_credits: 1240,
        refresh_credits: 300,
        max_refresh_credits: 300,
        next_refresh: next8am,
        checked_at: nowSec - 60,
        active: true,
      },
      {
        label: "aixa",
        state: "ok",
        total_credits: 180,
        refresh_credits: 180,
        max_refresh_credits: 300,
        next_refresh: next8am,
        checked_at: nowSec - 60,
        active: false,
      },
    ],
  };
}
