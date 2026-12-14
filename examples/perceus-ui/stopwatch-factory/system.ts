/**
 * App-wide transactions: going home, the status bar, the alarm screen and the
 * 1 Hz wall-clock tick.
 */

import { tx, type Draft } from "perceus-ui";
import { click, type Clock, type Model } from "./model";
import {
  hwBatteryPct,
  hwBridged,
  hwCharging,
  hwDay,
  hwHour,
  hwMinute,
  hwMonth,
  hwSecond,
  hwWeekday,
  hwYear,
  pollBoardBridge,
  sendBoardRequest,
} from "./pak_bridge";

/** Leaves the current app for the launcher, undoing what entering it started. */
export const goHome = tx((m: Draft<Model>) => {
  click(m, "A");
  if (m.page === "badge" && m.badge.mode === "editing") {
    sendBoardRequest("badge_edit_stop");
  } else if (m.page === "fft") {
    sendBoardRequest("mic 0");
  }
  m.alarm.ringing = null;
  m.alarm.pendingDeleteId = null;
  m.alarm.screen = "list";
  m.badge.mode = "view";
  m.setup.screen = "menu";
  m.wheel.screen = "options";
  m.wheel.velocity = 0;
  m.page = "launcher";
});

export const showStatusBar = tx((m: Draft<Model>) => {
  pollBoardBridge();
  m.power.batteryPct = hwBatteryPct();
  m.power.charging = hwCharging();
  m.launcher.statusVisible = true;
  m.launcher.statusCountdownSec = 6;
});

export const hideStatusBar = tx((m: Draft<Model>) => {
  m.launcher.statusVisible = false;
  m.launcher.statusCountdownSec = 0;
});

export const dismissAlarm = tx((m: Draft<Model>) => {
  click(m, "A");
  m.alarm.ringing = null;
});

/** Software RTC used when no board is bridged (simulator, tests). */
const advanceClock = tx((c: Draft<Clock>) => {
  c.second += 1;
  if (c.second < 60) return;
  c.second = 0;
  c.minute += 1;
  if (c.minute < 60) return;
  c.minute = 0;
  c.hour = (c.hour + 1) % 24;
});

/** 1 Hz supervisor: RTC and battery, status-bar auto-hide, alarms, BSOD progress. */
export const onSecondTick = tx((m: Draft<Model>) => {
  pollBoardBridge();
  if (hwBridged()) {
    m.clock.year = hwYear();
    m.clock.month = hwMonth();
    m.clock.day = hwDay();
    m.clock.weekday = hwWeekday();
    m.clock.hour = hwHour();
    m.clock.minute = hwMinute();
    m.clock.second = hwSecond();
    m.power.batteryPct = hwBatteryPct();
    m.power.charging = hwCharging();
  } else {
    advanceClock(m.clock);
  }

  if (m.launcher.statusVisible && m.launcher.statusCountdownSec > 0) {
    m.launcher.statusCountdownSec -= 1;
    if (m.launcher.statusCountdownSec <= 0) {
      m.launcher.statusVisible = false;
    }
  }

  if (m.alarm.ringing !== null) {
    sendBoardRequest("tone 88 0.15");
    sendBoardRequest("vibrate 80 80");
  } else if (m.clock.second === 0) {
    for (const alarm of m.alarm.items) {
      if (alarm.enabled && alarm.hour === m.clock.hour && alarm.minute === m.clock.minute) {
        m.alarm.ringing = { hour: alarm.hour, minute: alarm.minute };
        sendBoardRequest("tone 88 0.25");
        sendBoardRequest("vibrate 120 90");
        break;
      }
    }
  }

  if (m.page === "setup" && m.setup.screen === "bsod") {
    if (m.setup.bsodPct < 100) {
      m.setup.bsodPct = Math.min(100, m.setup.bsodPct + 20);
    } else {
      m.setup.screen = "menu";
      m.setup.bsodPct = 0;
    }
  }
});
