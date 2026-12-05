// Pixel-faithful M5Stack Tab5 Factory Demo views on perceus-ui v2:
// - Declarative TSX components (`StartupBranch`, `ChargingArrowsBranch`, `WifiAnt*`) +
//   `s.windows[k]` indexed window rendering + natural boolean reads on `s.hud` (`s.hud.charging`, etc.).
// - Multi-parameter `(s: Tab5State, ctx: number) => void` borrowed views (`TREE_BORROW`) —
//   no mandatory global `beginRender` state!

import {
  Image,
  NODE_IMAGE,
  NODE_TEXT,
  NODE_VIEW,
  POCKET_PROP_HEIGHT,
  POCKET_PROP_INSET_L,
  POCKET_PROP_INSET_T,
  POCKET_PROP_OPACITY,
  POCKET_PROP_SCALE,
  POCKET_PROP_TRANSLATE_X,
  POCKET_PROP_TRANSLATE_Y,
  POCKET_PROP_WIDTH,
  POCKET_ROOT_ID,
  PROP_BG_COLOR,
  PROP_BORDER_RADIUS,
  PROP_FG_COLOR,
  PROP_H,
  PROP_OPACITY,
  PROP_ROTATION,
  PROP_SCALE_X,
  PROP_SCALE_Y,
  PROP_VALUE,
  PROP_VISIBLE,
  PROP_W,
  PROP_X,
  PROP_Y,
  PROP_Z_INDEX,
  Text,
  View,
  allocNodeSlots,
  allocNumSlots,
  allocTextSlots,
  bindPress,
  commitUiSession,
  createKeyedListRegion,
  createPocketRenderHost,
  createShowRegion,
  createUiSession,
  mountNode,
  patchImage,
  patchProp,
  patchStyle,
  patchText,
  reconcileKeyedList,
  resetSessions,
  setStaticImage,
  setStaticProp,
  setStaticText,
  showNodeBase,
  showNumBase,
  showTextBase,
  slotNode,
  syncShowRegion,
} from "../../src/index";
import * as ST from "./styles";
import { TAB5_MONTH_NAMES, devCapLeft, devCapLeftLen, devCapRight, devCapRightLen } from "./device";
import {
  ComEntry,
  EXT_PINS,
  HALF,
  I2cCell,
  MBUS_PINS,
  STATE_CLOSED,
  STATE_OPENED,
  STATE_OPENING,
  SdItem,
  audioRecState,
  camMessage,
  comEntries,
  comListVer,
  extPinHigh,
  extScrollY,
  i2cCells,
  i2cListVer,
  lblAx,
  lblAy,
  lblAz,
  lblBri,
  lblCountdown,
  lblCpu,
  lblCurr,
  lblDate,
  lblPanelIc,
  lblTime,
  lblVol,
  lblVolt,
  mbusPinHigh,
  mbusScrollY,
  rtcCalMonth,
  rtcCalYear,
  rtcCellCur,
  rtcCellDay,
  rtcDropdown,
  rtcMonthLabel,
  rtcRolHourStr,
  rtcRolMinStr,
  rtcRolSecStr,
  rtcSelDay,
  rtcSelMonth,
  rtcSelYear,
  rtcYearBase,
  sdIsErr,
  sdItems,
  sdListVer,
  sdMsg,
  toastId,
  toastState,
  toastText,
  toastW,
  toastY,
} from "./controllers";
import { Tab5State, WinBox } from "./model";

declare const NODES_StartupBranch: number;
declare function mount_StartupBranch(
  ctx: number,
  parentId: number,
  anchorId: number,
  nb: number,
  qb: number,
  sb: number
): number;
declare function mount_ChargingArrowsBranch(
  ctx: number,
  parentId: number,
  anchorId: number,
  nb: number,
  qb: number,
  sb: number
): number;

let uiCtx: number = 0;
let rootViewNode: number = 0;

let shStartup: number = 0;
let shLauncher: number = 0;

let nbLauncher: number = 0;
let qbLauncher: number = 0;
let tbLauncher: number = 0;

let shCharging: number = 0;
let shUsbC: number = 0;
let shUsbA: number = 0;
let shHp: number = 0;
let shCamCanvas: number = 0;

const shBg = new Int32Array(15);
const shWin = new Int32Array(15);
const winTone = [
  ST.S_DARK_WIN_TONE,
  ST.S_PWROFF_TONE,
  ST.S_SLPTCH_TONE,
  ST.S_SLPSHK_TONE,
  ST.S_SLPRTC_TONE,
  ST.S_DARK_WIN_TONE,
  ST.S_DARK_WIN_TONE,
  ST.S_DARK_WIN_TONE,
  ST.S_DARK_WIN_TONE,
  ST.S_I2C_WIN_TONE,
  ST.S_DARK_WIN_TONE,
  ST.S_DARK_WIN_TONE,
  ST.S_DARK_WIN_TONE,
  ST.S_DARK_WIN_TONE,
  ST.S_WIFI_TONE,
];
const winContentW = [400, 351.5, 351.5, 351.5, 351.5, 400, 335, 201.5, 283, 256, 136.5, 260, 206.5, 321.5, 301];
const winContentH = [240, 145.5, 145.5, 145.5, 145.5, 240, 85.5, 104, 205.5, 178, 190, 273.5, 102, 217.5, 166];

let shWifiAntExt: number = 0;
let shWifiAntInt: number = 0;
let shWifiClose: number = 0;

let shRtcLoad: number = 0;
let shRtcBody: number = 0;
let shRtcDdYear: number = 0;
let shRtcDdMon: number = 0;

let shMicSpin: number = 0;
let shMic3s: number = 0;
let shHpSpin: number = 0;
let shHp3s: number = 0;
let shMusicSpin: number = 0;
let shMusicStop: number = 0;
let shMusicPlay: number = 0;

let lsSdEntries: number = -1;
let shSdMsg: number = 0;

let lsI2cFound: number = -1;
let shI2cExtOn: number = 0;
let shI2cExtOff: number = 0;

let shExtLoad: number = 0;
let shExtPins: number = 0;
let shMbusLoad: number = 0;
let shMbusPins: number = 0;

let lsComLines: number = -1;

const shToasts = new Int32Array(3);

// Declarative TSX templates compiled to static mount functions by `compile.mjs`
export function StartupBranch(_ctx: number, _nb: number, _qb: number, _sb: number): void {
  return (
    <View style={ST.S_STARTUP_BG}>
      <View style={ST.S_LOGO_TAB_WRAP}>
        <Image style={ST.S_LOGO_TAB_IMG} src="assets/logo-tab.png" />
      </View>
      <View style={ST.S_LOGO_5_WRAP}>
        <Image style={ST.S_LOGO_5_IMG} src="assets/logo-5.png" />
      </View>
      <View style={ST.S_VER_WRAP}>
        <Text style={ST.S_VER_TEXT} text="V0.5" />
      </View>
    </View>
  );
}

export function ChargingArrowsBranch(_ctx: number, _nb: number, _qb: number, _sb: number): void {
  return (
    <View style={ST.S_LAUNCHER}>
      <Image style={ST.S_CHG_ARROW_UP} src="assets/chg-arrow-up.png" />
      <Image style={ST.S_CHG_ARROW_DOWN} src="assets/chg-arrow-down.png" />
    </View>
  );
}

export function initTab5Ui(): number {
  resetSessions();
  const host = createPocketRenderHost();
  uiCtx = createUiSession(host, 1536, 1536, 384);

  rootViewNode = mountNode(uiCtx, allocNodeSlots(uiCtx, 1), NODE_VIEW, POCKET_ROOT_ID, 0, ST.S_ROOT);
  shStartup = createShowRegion(uiCtx, rootViewNode, 0, NODES_StartupBranch, 3, 0, false);
  shLauncher = createShowRegion(uiCtx, rootViewNode, 0, 48, 12, 12, false);
  return uiCtx;
}

export function getTab5UiCtx(): number {
  return uiCtx;
}

// ---------------------------------------------------------------------------
// Startup screen (`screen === 0`) — multi-param `TREE_BORROW` `(s: Tab5State, ctx: number)`
// ---------------------------------------------------------------------------

export function renderStartupView(s: Tab5State, ctx: number): void {
  const hud = s.hud;
  if (syncShowRegion(ctx, shStartup, hud.screen === 0, mount_StartupBranch)) {
    const nb = showNodeBase(ctx, shStartup);
    const qb = showNumBase(ctx, shStartup);
    patchProp(ctx, qb + 0, slotNode(ctx, nb + 1), POCKET_PROP_INSET_T, hud.tabY * HALF);
    patchProp(ctx, qb + 1, slotNode(ctx, nb + 1), POCKET_PROP_OPACITY, hud.tabFade);
    patchProp(ctx, qb + 2, slotNode(ctx, nb + 3), POCKET_PROP_INSET_L, (610 + hud.logo5X) * HALF);
  }
}

// ---------------------------------------------------------------------------
// Launcher desktop (`screen === 1`)
// ---------------------------------------------------------------------------

function mountArrowUsbC(ctx: number, p: number, a: number, nb: number): number {
  const img = mountNode(ctx, nb, NODE_IMAGE, p, a, ST.S_ARROW_USBC);
  setStaticImage(img, "assets/arrow-state-on.png");
  return img;
}
function mountArrowUsbA(ctx: number, p: number, a: number, nb: number): number {
  const img = mountNode(ctx, nb, NODE_IMAGE, p, a, ST.S_ARROW_USBA);
  setStaticImage(img, "assets/arrow-state-on.png");
  return img;
}
function mountArrowHp(ctx: number, p: number, a: number, nb: number): number {
  const img = mountNode(ctx, nb, NODE_IMAGE, p, a, ST.S_ARROW_HP);
  setStaticImage(img, "assets/arrow-state-on.png");
  return img;
}

function makeDismissMounter(winKind: number): (ctx: number, p: number, a: number, nb: number) => number {
  return function mountDismiss(ctx: number, p: number, a: number, nb: number): number {
    const bg = mountNode(ctx, nb, NODE_VIEW, p, a, ST.S_LAUNCHER);
    bindPress(bg, ST.ACT_DISMISS_WIN, winKind);
    return bg;
  };
}

const DISMISS_MOUNTERS = [
  makeDismissMounter(0), makeDismissMounter(1), makeDismissMounter(2), makeDismissMounter(3),
  makeDismissMounter(4), makeDismissMounter(5), makeDismissMounter(6), makeDismissMounter(7),
  makeDismissMounter(8), makeDismissMounter(9), makeDismissMounter(10), makeDismissMounter(11),
  makeDismissMounter(12), makeDismissMounter(13), makeDismissMounter(14),
];

function mountLauncher(ctx: number, parentId: number, anchorId: number, nb: number, qb: number, tb: number): number {
  nbLauncher = nb;
  qbLauncher = qb;
  tbLauncher = tb;

  const root = mountNode(ctx, nb + 0, NODE_VIEW, parentId, anchorId, ST.S_LAUNCHER);

  setStaticImage(mountNode(ctx, nb + 1, NODE_IMAGE, root, 0, ST.S_BG_0_0), "assets/launcher-bg-0-0.png");
  setStaticImage(mountNode(ctx, nb + 2, NODE_IMAGE, root, 0, ST.S_BG_0_1), "assets/launcher-bg-0-1.png");
  setStaticImage(mountNode(ctx, nb + 3, NODE_IMAGE, root, 0, ST.S_BG_0_2), "assets/launcher-bg-0-2.png");
  setStaticImage(mountNode(ctx, nb + 4, NODE_IMAGE, root, 0, ST.S_BG_1_0), "assets/launcher-bg-1-0.png");
  setStaticImage(mountNode(ctx, nb + 5, NODE_IMAGE, root, 0, ST.S_BG_1_1), "assets/launcher-bg-1-1.png");
  setStaticImage(mountNode(ctx, nb + 6, NODE_IMAGE, root, 0, ST.S_BG_1_2), "assets/launcher-bg-1-2.png");

  const rtcTW = mountNode(ctx, nb + 7, NODE_VIEW, root, 0, ST.S_RTC_TIME_WRAP);
  mountNode(ctx, nb + 8, NODE_TEXT, rtcTW, 0, ST.S_RTC_TIME_TEXT);
  const rtcDW = mountNode(ctx, nb + 9, NODE_VIEW, root, 0, ST.S_RTC_DATE_WRAP);
  mountNode(ctx, nb + 10, NODE_TEXT, rtcDW, 0, ST.S_RTC_DATE_TEXT);
  bindPress(mountNode(ctx, nb + 11, NODE_VIEW, root, 0, ST.S_RTC_BTN), ST.ACT_OPEN_PANEL, 0);

  const briVW = mountNode(ctx, nb + 12, NODE_VIEW, root, 0, ST.S_BRI_VAL_WRAP);
  mountNode(ctx, nb + 13, NODE_TEXT, briVW, 0, ST.S_BRI_VAL_TEXT);
  const icW = mountNode(ctx, nb + 14, NODE_VIEW, root, 0, ST.S_PANEL_IC_WRAP);
  mountNode(ctx, nb + 15, NODE_TEXT, icW, 0, ST.S_PANEL_IC_TEXT);
  bindPress(mountNode(ctx, nb + 16, NODE_VIEW, root, 0, ST.S_BRI_UP_BTN), ST.ACT_BRI_UP, 0);
  bindPress(mountNode(ctx, nb + 17, NODE_VIEW, root, 0, ST.S_BRI_DOWN_BTN), ST.ACT_BRI_DOWN, 0);

  const volVW = mountNode(ctx, nb + 18, NODE_VIEW, root, 0, ST.S_VOL_VAL_WRAP);
  mountNode(ctx, nb + 19, NODE_TEXT, volVW, 0, ST.S_VOL_VAL_TEXT);
  bindPress(mountNode(ctx, nb + 20, NODE_VIEW, root, 0, ST.S_VOL_UP_BTN), ST.ACT_VOL_UP, 0);
  bindPress(mountNode(ctx, nb + 21, NODE_VIEW, root, 0, ST.S_VOL_DOWN_BTN), ST.ACT_VOL_DOWN, 0);

  const voltW = mountNode(ctx, nb + 22, NODE_VIEW, root, 0, ST.S_PWR_VOLT_WRAP);
  mountNode(ctx, nb + 23, NODE_TEXT, voltW, 0, ST.S_PWR_TEXT);
  const currW = mountNode(ctx, nb + 24, NODE_VIEW, root, 0, ST.S_PWR_CURR_WRAP);
  mountNode(ctx, nb + 25, NODE_TEXT, currW, 0, ST.S_PWR_TEXT);
  const cpuW = mountNode(ctx, nb + 26, NODE_VIEW, root, 0, ST.S_CPU_WRAP);
  mountNode(ctx, nb + 27, NODE_TEXT, cpuW, 0, ST.S_CPU_TEXT);
  shCharging = createShowRegion(ctx, root, 0, 3, 0, 0, false);

  const imuXW = mountNode(ctx, nb + 28, NODE_VIEW, root, 0, ST.S_IMU_X_WRAP);
  mountNode(ctx, nb + 29, NODE_TEXT, imuXW, 0, ST.S_IMU_TEXT);
  const imuYW = mountNode(ctx, nb + 30, NODE_VIEW, root, 0, ST.S_IMU_Y_WRAP);
  mountNode(ctx, nb + 31, NODE_TEXT, imuYW, 0, ST.S_IMU_TEXT);
  const imuZW = mountNode(ctx, nb + 32, NODE_VIEW, root, 0, ST.S_IMU_Z_WRAP);
  mountNode(ctx, nb + 33, NODE_TEXT, imuZW, 0, ST.S_IMU_TEXT);
  mountNode(ctx, nb + 34, NODE_VIEW, root, 0, ST.S_IMU_DOT);

  mountNode(ctx, nb + 35, NODE_IMAGE, root, 0, ST.S_SW_CHG_IMG);
  mountNode(ctx, nb + 36, NODE_IMAGE, root, 0, ST.S_SW_QC_IMG);
  mountNode(ctx, nb + 37, NODE_IMAGE, root, 0, ST.S_SW_EXT5V_IMG);
  mountNode(ctx, nb + 38, NODE_IMAGE, root, 0, ST.S_SW_USBA_IMG);
  mountNode(ctx, nb + 39, NODE_IMAGE, root, 0, ST.S_SW_ANT_IMG);

  bindPress(mountNode(ctx, nb + 40, NODE_VIEW, root, 0, ST.S_SW_CHG_BTN), ST.ACT_TOGGLE_CHG, 0);
  bindPress(mountNode(ctx, nb + 41, NODE_VIEW, root, 0, ST.S_SW_QC_BTN), ST.ACT_TOGGLE_QC, 0);
  bindPress(mountNode(ctx, nb + 42, NODE_VIEW, root, 0, ST.S_SW_EXT5V_BTN), ST.ACT_TOGGLE_EXT5V, 0);
  bindPress(mountNode(ctx, nb + 43, NODE_VIEW, root, 0, ST.S_SW_USBA_BTN), ST.ACT_TOGGLE_USBA, 0);
  bindPress(mountNode(ctx, nb + 44, NODE_VIEW, root, 0, ST.S_SW_ANT_BTN), ST.ACT_TOGGLE_ANT, 0);
  bindPress(mountNode(ctx, nb + 45, NODE_VIEW, root, 0, ST.S_WIFI_INFO_BTN), ST.ACT_SHOW_WIFI, 0);

  shUsbC = createShowRegion(ctx, root, 0, 1, 0, 0, false);
  shUsbA = createShowRegion(ctx, root, 0, 1, 0, 0, false);
  shHp = createShowRegion(ctx, root, 0, 1, 0, 0, false);

  const panelBase = allocNodeSlots(ctx, 12);
  const panelStyles = [
    ST.S_BTN_PWR_OFF, ST.S_BTN_SLEEP_TOUCH, ST.S_BTN_SLEEP_SHAKE, ST.S_BTN_SLEEP_RTC,
    ST.S_BTN_CAMERA, ST.S_BTN_DUAL_MIC, ST.S_BTN_HEADPHONE, ST.S_BTN_SD_CARD,
    ST.S_BTN_I2C_SCAN, ST.S_BTN_GPIO_TEST, ST.S_BTN_MUSIC, ST.S_BTN_COM_MON,
  ];
  const panelKinds = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 12, 13];
  for (let i = 0; i < 12; i = i + 1) {
    bindPress(mountNode(ctx, panelBase + i, NODE_VIEW, root, 0, panelStyles[i]), ST.ACT_OPEN_PANEL, panelKinds[i]);
  }

  // Exact `app.tsx` paint order: 14, 0, 1..4, 5 + camCanvas, 6, 7, 8, 9, 10 + 11, 12, 13, Toasts
  shWin[14] = createShowRegion(ctx, root, 0, 14, 5, 0, false);
  shWifiClose = createShowRegion(ctx, root, 0, 1, 0, 0, false);

  shBg[0] = createShowRegion(ctx, root, 0, 1, 0, 0, false);
  shWin[0] = createShowRegion(ctx, root, 0, 4, 5, 0, false);

  for (let k = 1; k <= 4; k = k + 1) {
    shBg[k] = createShowRegion(ctx, root, 0, 1, 0, 0, false);
    shWin[k] = createShowRegion(ctx, root, 0, 12, 5, 1, false);
  }

  shBg[5] = createShowRegion(ctx, root, 0, 1, 0, 0, false);
  shWin[5] = createShowRegion(ctx, root, 0, 4, 5, 1, false);
  shCamCanvas = createShowRegion(ctx, root, 0, 1, 1, 0, false);

  shBg[6] = createShowRegion(ctx, root, 0, 1, 0, 0, false);
  shWin[6] = createShowRegion(ctx, root, 0, 130, 128, 1, false);

  shBg[7] = createShowRegion(ctx, root, 0, 1, 0, 0, false);
  shWin[7] = createShowRegion(ctx, root, 0, 70, 68, 2, false);

  shBg[8] = createShowRegion(ctx, root, 0, 1, 0, 0, false);
  shWin[8] = createShowRegion(ctx, root, 0, 6, 5, 0, false);

  shBg[9] = createShowRegion(ctx, root, 0, 1, 0, 0, false);
  shWin[9] = createShowRegion(ctx, root, 0, 6, 6, 0, false);

  shBg[10] = createShowRegion(ctx, root, 0, 1, 0, 0, false);
  shWin[10] = createShowRegion(ctx, root, 0, 6, 6, 0, false);
  shWin[11] = createShowRegion(ctx, root, 0, 6, 6, 0, false);

  shBg[12] = createShowRegion(ctx, root, 0, 1, 0, 0, false);
  shWin[12] = createShowRegion(ctx, root, 0, 68, 66, 0, false);

  shBg[13] = createShowRegion(ctx, root, 0, 1, 0, 0, false);
  shWin[13] = createShowRegion(ctx, root, 0, 9, 5, 0, false);

  for (let t = 0; t < 3; t = t + 1) {
    shToasts[t] = createShowRegion(ctx, root, 0, 2, 3, 1, false);
  }

  return root;
}

export function renderLauncherHudView(s: Tab5State, ctx: number): void {
  const hud = s.hud;
  if (!syncShowRegion(ctx, shLauncher, hud.screen === 1, mountLauncher)) {
    return;
  }
  const nb = nbLauncher;
  const qb = qbLauncher;
  const tb = tbLauncher;

  patchText(ctx, tb + 0, slotNode(ctx, nb + 8), lblTime);
  patchText(ctx, tb + 1, slotNode(ctx, nb + 10), lblDate);

  patchProp(ctx, qb + 0, slotNode(ctx, nb + 12), POCKET_PROP_TRANSLATE_Y, hud.briShift);
  patchText(ctx, tb + 2, slotNode(ctx, nb + 13), lblBri);
  patchText(ctx, tb + 3, slotNode(ctx, nb + 15), lblPanelIc);

  patchProp(ctx, qb + 1, slotNode(ctx, nb + 18), POCKET_PROP_TRANSLATE_Y, hud.volShift);
  patchText(ctx, tb + 4, slotNode(ctx, nb + 19), lblVol);

  patchText(ctx, tb + 5, slotNode(ctx, nb + 23), lblVolt);
  patchText(ctx, tb + 6, slotNode(ctx, nb + 25), lblCurr);
  patchText(ctx, tb + 7, slotNode(ctx, nb + 27), lblCpu);
  syncShowRegion(ctx, shCharging, hud.charging, mount_ChargingArrowsBranch);

  patchText(ctx, tb + 8, slotNode(ctx, nb + 29), lblAx);
  patchText(ctx, tb + 9, slotNode(ctx, nb + 31), lblAy);
  patchText(ctx, tb + 10, slotNode(ctx, nb + 33), lblAz);

  const dotNode = slotNode(ctx, nb + 34);
  patchProp(ctx, qb + 2, dotNode, POCKET_PROP_TRANSLATE_X, hud.dotX);
  patchProp(ctx, qb + 3, dotNode, POCKET_PROP_TRANSLATE_Y, hud.dotY);
  patchProp(ctx, qb + 4, dotNode, POCKET_PROP_SCALE, hud.dotScale);

  patchImage(ctx, 0, slotNode(ctx, nb + 35), hud.chgOn ? "assets/sw-chg-on.png" : "assets/sw-chg-off.png");
  patchImage(ctx, 1, slotNode(ctx, nb + 36), hud.qcOn ? "assets/sw-qc-on.png" : "assets/sw-qc-off.png");
  patchImage(ctx, 2, slotNode(ctx, nb + 37), hud.ext5vOn ? "assets/sw-on.png" : "assets/sw-off.png");
  patchImage(ctx, 3, slotNode(ctx, nb + 38), hud.usbA5vOn ? "assets/sw-on.png" : "assets/sw-off.png");
  patchImage(ctx, 4, slotNode(ctx, nb + 39), hud.antExt ? "assets/sw-rf-h.png" : "assets/sw-rf-l.png");

  syncShowRegion(ctx, shUsbC, hud.usbC, mountArrowUsbC);
  syncShowRegion(ctx, shUsbA, hud.usbA, mountArrowUsbA);
  syncShowRegion(ctx, shHp, hud.hp, mountArrowHp);
}

// ---------------------------------------------------------------------------
// Shared `<WindowFrame>` helper + Chart + Spinner builders
// ---------------------------------------------------------------------------

function mountWinOuter(ctx: number, k: number, p: number, a: number, nb: number): number {
  const outer = mountNode(ctx, nb + 0, NODE_VIEW, p, a, winTone[k]);
  const inner = mountNode(ctx, nb + 1, NODE_VIEW, outer, 0, ST.S_WIN_CONTENT);
  setStaticProp(ctx, inner, POCKET_PROP_WIDTH, winContentW[k]);
  setStaticProp(ctx, inner, POCKET_PROP_HEIGHT, winContentH[k]);
  return outer;
}

function patchWinBox(ctx: number, k: number, win: WinBox): void {
  const nb = showNodeBase(ctx, shWin[k]);
  const qb = showNumBase(ctx, shWin[k]);
  const outer = slotNode(ctx, nb + 0);
  const cw = win.w > 0 ? win.w : 0;
  const ch = win.h > 0 ? win.h : 0;
  const cop = win.op < 0 ? 0 : win.op > 1 ? 1 : win.op;
  patchProp(ctx, qb + 0, outer, POCKET_PROP_INSET_L, (640 + win.x - cw * HALF) * HALF);
  patchProp(ctx, qb + 1, outer, POCKET_PROP_INSET_T, (360 + win.y - ch * HALF) * HALF);
  patchProp(ctx, qb + 2, outer, POCKET_PROP_WIDTH, cw * HALF);
  patchProp(ctx, qb + 3, outer, POCKET_PROP_HEIGHT, ch * HALF);
  patchProp(ctx, qb + 4, outer, POCKET_PROP_OPACITY, cop);
}

function mountChartBars(ctx: number, wrapId: number, nbStart: number): void {
  const box = mountNode(ctx, nbStart, NODE_VIEW, wrapId, 0, ST.S_CHART_BOX);
  for (let i = 0; i < 60; i = i + 1) {
    const bar = mountNode(ctx, nbStart + 1 + i, NODE_VIEW, box, 0, ST.S_CHART_BAR);
    setStaticProp(ctx, bar, POCKET_PROP_HEIGHT, 0.6);
  }
}

function patchChartBars(ctx: number, nbStart: number, qbStart: number, buf: Int32Array, len: number): void {
  for (let i = 0; i < 60; i = i + 1) {
    const srcIdx = len - 60 + i;
    let lv = srcIdx >= 0 && srcIdx < len ? buf[srcIdx] : 0;
    if (lv < 1) lv = 1;
    else if (lv > 100) lv = 100;
    patchProp(ctx, qbStart + i, slotNode(ctx, nbStart + 1 + i), POCKET_PROP_HEIGHT, lv * 0.6);
  }
}

// ---------------------------------------------------------------------------
// Window mounts (0..14)
// ---------------------------------------------------------------------------

function mountWifiAntExt(ctx: number, p: number, a: number, nb: number): number {
  const w = mountNode(ctx, nb + 0, NODE_VIEW, p, a, ST.S_WIFI_ANT_BOX);
  setStaticText(ctx, mountNode(ctx, nb + 1, NODE_TEXT, w, 0, ST.S_TEXT_XS_WHITE), "Using external antenna");
  setStaticText(ctx, mountNode(ctx, nb + 2, NODE_TEXT, w, 0, ST.S_TEXT_XS_WHITE), "please make sure it's connected.");
  return w;
}
function mountWifiAntInt(ctx: number, p: number, a: number, nb: number): number {
  const w = mountNode(ctx, nb + 0, NODE_VIEW, p, a, ST.S_WIFI_ANT_BOX);
  setStaticText(ctx, mountNode(ctx, nb + 1, NODE_TEXT, w, 0, ST.S_TEXT_XS_WHITE), "Using internal antenna.");
  return w;
}
function mountWifiCloseBtn(ctx: number, p: number, a: number, nb: number): number {
  const b = mountNode(ctx, nb, NODE_VIEW, p, a, ST.S_WIFI_CLOSE_BTN);
  bindPress(b, ST.ACT_DISMISS_WIN, 14);
  return b;
}
function mountWin14(ctx: number, p: number, a: number, nb: number): number {
  const outer = mountWinOuter(ctx, 14, p, a, nb);
  const inner = slotNode(ctx, nb + 1);
  mountNode(ctx, nb + 2, NODE_VIEW, inner, 0, ST.S_WIFI_DOT);
  const l1 = mountNode(ctx, nb + 3, NODE_VIEW, inner, 0, ST.S_WIFI_LBL1);
  setStaticText(ctx, mountNode(ctx, nb + 4, NODE_TEXT, l1, 0, ST.S_TEXT_XS_WHITE), "Connect to:");
  const l2 = mountNode(ctx, nb + 5, NODE_VIEW, inner, 0, ST.S_WIFI_LBL2);
  setStaticText(ctx, mountNode(ctx, nb + 6, NODE_TEXT, l2, 0, ST.S_TEXT_XS_WHITE), "And open url:");
  const b1 = mountNode(ctx, nb + 7, NODE_VIEW, inner, 0, ST.S_WIFI_SSID_BOX);
  setStaticText(ctx, mountNode(ctx, nb + 8, NODE_TEXT, b1, 0, ST.S_TEXT_XS_WHITE), "M5Tab5-UserDemo-WiFi");
  const b2 = mountNode(ctx, nb + 9, NODE_VIEW, inner, 0, ST.S_WIFI_URL_BOX);
  setStaticText(ctx, mountNode(ctx, nb + 10, NODE_TEXT, b2, 0, ST.S_TEXT_XS_WHITE), "http://192.168.4.1");
  shWifiAntExt = createShowRegion(ctx, inner, 0, 3, 0, 0, false);
  shWifiAntInt = createShowRegion(ctx, inner, 0, 2, 0, 0, false);
  return outer;
}

let nbRtcCells: number = 0;
let qbRtcCells: number = 0;
let tbRtcCells: number = 0;
let nbRtcBody: number = 0;
let tbRtcBody: number = 0;
const WEEK_LABELS = ["Su", "Mo", "Tu", "We", "Th", "Fr", "Sa"];

function mountRtcLoading(ctx: number, p: number, a: number, nb: number): number {
  const w = mountNode(ctx, nb + 0, NODE_VIEW, p, a, ST.S_RTC_LOAD_WRAP);
  setStaticText(ctx, mountNode(ctx, nb + 1, NODE_TEXT, w, 0, ST.S_TEXT_LOADING), "Loading ...");
  return w;
}
function mountRtcDdYears(ctx: number, p: number, a: number, nb: number, _qb: number, tb: number): number {
  const box = mountNode(ctx, nb + 0, NODE_VIEW, p, a, ST.S_RTC_YEAR_LIST);
  for (let i = 0; i < 26; i = i + 1) {
    const yr = rtcYearBase - i;
    const item = mountNode(ctx, nb + 1 + i * 2, NODE_VIEW, box, 0, ST.S_RTC_YEAR_ITEM);
    bindPress(item, ST.ACT_RTC_PICK_YEAR, yr);
    const txt = mountNode(ctx, nb + 2 + i * 2, NODE_TEXT, item, 0, ST.S_TEXT_2XS_EEE);
    patchText(ctx, tb + i, txt, "" + yr);
  }
  return box;
}
function mountRtcDdMonths(ctx: number, p: number, a: number, nb: number): number {
  const box = mountNode(ctx, nb + 0, NODE_VIEW, p, a, ST.S_RTC_MON_LIST);
  for (let m = 0; m < 12; m = m + 1) {
    const item = mountNode(ctx, nb + 1 + m * 2, NODE_VIEW, box, 0, ST.S_RTC_MON_ITEM);
    bindPress(item, ST.ACT_RTC_PICK_MON, m + 1);
    setStaticText(ctx, mountNode(ctx, nb + 2 + m * 2, NODE_TEXT, item, 0, ST.S_TEXT_2XS_EEE), TAB5_MONTH_NAMES[m]);
  }
  return box;
}
function mountRtcBody(ctx: number, p: number, a: number, nb: number, _qb: number, tb: number): number {
  nbRtcBody = nb;
  tbRtcBody = tb;
  const wrap = mountNode(ctx, nb + 0, NODE_VIEW, p, a, ST.S_SPIN_ROOT);
  const cal = mountNode(ctx, nb + 1, NODE_VIEW, wrap, 0, ST.S_RTC_CAL_BOX);

  const yrBtn = mountNode(ctx, nb + 2, NODE_VIEW, cal, 0, ST.S_RTC_DD_YEAR_BTN);
  bindPress(yrBtn, ST.ACT_RTC_DROPDOWN, 1);
  mountNode(ctx, nb + 3, NODE_TEXT, yrBtn, 0, ST.S_TEXT_2XS_EEE);
  const c1 = mountNode(ctx, nb + 4, NODE_VIEW, yrBtn, 0, ST.S_RTC_CARET_BOX);
  mountNode(ctx, nb + 5, NODE_VIEW, c1, 0, ST.S_RTC_CARET_L);
  mountNode(ctx, nb + 6, NODE_VIEW, c1, 0, ST.S_RTC_CARET_R);

  const moBtn = mountNode(ctx, nb + 7, NODE_VIEW, cal, 0, ST.S_RTC_DD_MON_BTN);
  bindPress(moBtn, ST.ACT_RTC_DROPDOWN, 2);
  mountNode(ctx, nb + 8, NODE_TEXT, moBtn, 0, ST.S_TEXT_2XS_EEE);
  const c2 = mountNode(ctx, nb + 9, NODE_VIEW, moBtn, 0, ST.S_RTC_CARET_BOX);
  mountNode(ctx, nb + 10, NODE_VIEW, c2, 0, ST.S_RTC_CARET_L);
  mountNode(ctx, nb + 11, NODE_VIEW, c2, 0, ST.S_RTC_CARET_R);

  const wkRow = mountNode(ctx, nb + 12, NODE_VIEW, cal, 0, ST.S_RTC_WEEK_ROW);
  const wkSlots = allocNodeSlots(ctx, 14);
  for (let w = 0; w < 7; w = w + 1) {
    const wc = mountNode(ctx, wkSlots + w * 2, NODE_VIEW, wkRow, 0, ST.S_RTC_WEEK_CELL);
    setStaticText(ctx, mountNode(ctx, wkSlots + w * 2 + 1, NODE_TEXT, wc, 0, ST.S_TEXT_WEEKDAY), WEEK_LABELS[w]);
  }

  const grid = mountNode(ctx, nb + 13, NODE_VIEW, cal, 0, ST.S_RTC_GRID);
  nbRtcCells = allocNodeSlots(ctx, 84);
  qbRtcCells = allocNumSlots(ctx, 84);
  tbRtcCells = allocTextSlots(ctx, 42);
  for (let i = 0; i < 42; i = i + 1) {
    const cell = mountNode(ctx, nbRtcCells + i * 2, NODE_VIEW, grid, 0, ST.S_RTC_DAY_NORM);
    bindPress(cell, ST.ACT_RTC_PICK_DAY, i);
    mountNode(ctx, nbRtcCells + i * 2 + 1, NODE_TEXT, cell, 0, ST.S_TEXT_2XS_EEE);
  }

  shRtcDdYear = createShowRegion(ctx, cal, 0, 53, 0, 26, false);
  shRtcDdMon = createShowRegion(ctx, cal, 0, 25, 0, 0, false);

  const rH = mountNode(ctx, nb + 14, NODE_VIEW, wrap, 0, ST.S_RTC_ROL_H);
  mountNode(ctx, nb + 15, NODE_TEXT, rH, 0, ST.S_TEXT_XS_WHITE);
  const col1 = mountNode(ctx, nb + 16, NODE_VIEW, wrap, 0, ST.S_RTC_COLON_1);
  setStaticText(ctx, mountNode(ctx, nb + 17, NODE_TEXT, col1, 0, ST.S_TEXT_XS_EEE), ":");
  const rM = mountNode(ctx, nb + 18, NODE_VIEW, wrap, 0, ST.S_RTC_ROL_M);
  mountNode(ctx, nb + 19, NODE_TEXT, rM, 0, ST.S_TEXT_XS_WHITE);
  const col2 = mountNode(ctx, nb + 20, NODE_VIEW, wrap, 0, ST.S_RTC_COLON_2);
  setStaticText(ctx, mountNode(ctx, nb + 21, NODE_TEXT, col2, 0, ST.S_TEXT_XS_EEE), ":");
  const rS = mountNode(ctx, nb + 22, NODE_VIEW, wrap, 0, ST.S_RTC_ROL_S);
  mountNode(ctx, nb + 23, NODE_TEXT, rS, 0, ST.S_TEXT_XS_WHITE);
  const apBtn = mountNode(ctx, nb + 24, NODE_VIEW, wrap, 0, ST.S_RTC_APPLY_BTN);
  bindPress(apBtn, ST.ACT_RTC_APPLY, 0);
  setStaticText(ctx, mountNode(ctx, nb + 25, NODE_TEXT, apBtn, 0, ST.S_TEXT_XS_WHITE), "Apply");

  return wrap;
}
function mountWin0(ctx: number, p: number, a: number, nb: number): number {
  const outer = mountWinOuter(ctx, 0, p, a, nb);
  const inner = slotNode(ctx, nb + 1);
  const tw = mountNode(ctx, nb + 2, NODE_VIEW, inner, 0, ST.S_RTC_TITLE_WRAP);
  setStaticText(ctx, mountNode(ctx, nb + 3, NODE_TEXT, tw, 0, ST.S_TEXT_2XS_TITLE), "RTC Setting");
  shRtcLoad = createShowRegion(ctx, inner, 0, 2, 0, 0, false);
  shRtcBody = createShowRegion(ctx, inner, 0, 26, 0, 5, false);
  return outer;
}

function mountWin1(ctx: number, p: number, a: number, nb: number): number {
  const outer = mountWinOuter(ctx, 1, p, a, nb);
  const inner = slotNode(ctx, nb + 1);
  const h = mountNode(ctx, nb + 2, NODE_VIEW, inner, 0, ST.S_PWR_HDR_WRAP);
  setStaticText(ctx, mountNode(ctx, nb + 3, NODE_TEXT, h, 0, ST.S_TEXT_LG_WHITE), "Your device will shut down.");
  const sub = mountNode(ctx, nb + 4, NODE_VIEW, inner, 0, ST.S_PWR_SUB_WRAP);
  mountNode(ctx, nb + 5, NODE_TEXT, sub, 0, ST.S_TEXT_XS_WHITE);
  const cBtn = mountNode(ctx, nb + 6, NODE_VIEW, inner, 0, ST.S_PWROFF_CANCEL);
  bindPress(cBtn, ST.ACT_DISMISS_WIN, 1);
  setStaticText(ctx, mountNode(ctx, nb + 7, NODE_TEXT, cBtn, 0, ST.S_TEXT_XS_WHITE), "Cancel");
  const okBtn = mountNode(ctx, nb + 8, NODE_VIEW, inner, 0, ST.S_PWROFF_OK);
  bindPress(okBtn, ST.ACT_POWER_EXEC, 1);
  setStaticText(ctx, mountNode(ctx, nb + 9, NODE_TEXT, okBtn, 0, ST.S_TEXT_XS_WHITE), "Shut Down");
  return outer;
}
function mountWin2(ctx: number, p: number, a: number, nb: number): number {
  const outer = mountWinOuter(ctx, 2, p, a, nb);
  const inner = slotNode(ctx, nb + 1);
  const h = mountNode(ctx, nb + 2, NODE_VIEW, inner, 0, ST.S_PWR_HDR_WRAP);
  setStaticText(ctx, mountNode(ctx, nb + 3, NODE_TEXT, h, 0, ST.S_TEXT_LG_WHITE), "Your device will enter sleepmode.");
  const sub = mountNode(ctx, nb + 4, NODE_VIEW, inner, 0, ST.S_PWR_SUB_WRAP);
  setStaticText(ctx, mountNode(ctx, nb + 5, NODE_TEXT, sub, 0, ST.S_TEXT_XS_WHITE), "Touch the screen to wake it up.");
  const cBtn = mountNode(ctx, nb + 6, NODE_VIEW, inner, 0, ST.S_SLPTCH_CANCEL);
  bindPress(cBtn, ST.ACT_DISMISS_WIN, 2);
  setStaticText(ctx, mountNode(ctx, nb + 7, NODE_TEXT, cBtn, 0, ST.S_TEXT_XS_WHITE), "Cancel");
  const okBtn = mountNode(ctx, nb + 8, NODE_VIEW, inner, 0, ST.S_SLPTCH_OK);
  bindPress(okBtn, ST.ACT_POWER_EXEC, 2);
  setStaticText(ctx, mountNode(ctx, nb + 9, NODE_TEXT, okBtn, 0, ST.S_TEXT_XS_WHITE), "Sleep");
  return outer;
}
function mountWin3(ctx: number, p: number, a: number, nb: number): number {
  const outer = mountWinOuter(ctx, 3, p, a, nb);
  const inner = slotNode(ctx, nb + 1);
  const h = mountNode(ctx, nb + 2, NODE_VIEW, inner, 0, ST.S_PWR_HDR_WRAP);
  setStaticText(ctx, mountNode(ctx, nb + 3, NODE_TEXT, h, 0, ST.S_TEXT_LG_WHITE), "Your device will shut down.");
  const sub = mountNode(ctx, nb + 4, NODE_VIEW, inner, 0, ST.S_SLPSHK_SUB2);
  setStaticText(ctx, mountNode(ctx, nb + 5, NODE_TEXT, sub, 0, ST.S_TEXT_XS_WHITE), "Please place it still before confirming.");
  setStaticText(ctx, mountNode(ctx, nb + 6, NODE_TEXT, sub, 0, ST.S_TEXT_XS_WHITE), "Shake the device to wake it up.");
  const cBtn = mountNode(ctx, nb + 7, NODE_VIEW, inner, 0, ST.S_SLPSHK_CANCEL);
  bindPress(cBtn, ST.ACT_DISMISS_WIN, 3);
  setStaticText(ctx, mountNode(ctx, nb + 8, NODE_TEXT, cBtn, 0, ST.S_TEXT_XS_WHITE), "Cancel");
  const okBtn = mountNode(ctx, nb + 9, NODE_VIEW, inner, 0, ST.S_SLPSHK_OK);
  bindPress(okBtn, ST.ACT_POWER_EXEC, 3);
  setStaticText(ctx, mountNode(ctx, nb + 10, NODE_TEXT, okBtn, 0, ST.S_TEXT_XS_WHITE), "Sleep");
  return outer;
}
function mountWin4(ctx: number, p: number, a: number, nb: number): number {
  const outer = mountWinOuter(ctx, 4, p, a, nb);
  const inner = slotNode(ctx, nb + 1);
  const h = mountNode(ctx, nb + 2, NODE_VIEW, inner, 0, ST.S_PWR_HDR_WRAP);
  setStaticText(ctx, mountNode(ctx, nb + 3, NODE_TEXT, h, 0, ST.S_TEXT_LG_WHITE), "Your device will shut down.");
  const sub = mountNode(ctx, nb + 4, NODE_VIEW, inner, 0, ST.S_PWR_SUB_WRAP);
  setStaticText(ctx, mountNode(ctx, nb + 5, NODE_TEXT, sub, 0, ST.S_TEXT_XS_WHITE), "It will automatically wake up in 10 seconds.");
  const cBtn = mountNode(ctx, nb + 6, NODE_VIEW, inner, 0, ST.S_SLPRTC_CANCEL);
  bindPress(cBtn, ST.ACT_DISMISS_WIN, 4);
  setStaticText(ctx, mountNode(ctx, nb + 7, NODE_TEXT, cBtn, 0, ST.S_TEXT_XS_WHITE), "Cancel");
  const okBtn = mountNode(ctx, nb + 8, NODE_VIEW, inner, 0, ST.S_SLPRTC_OK);
  bindPress(okBtn, ST.ACT_POWER_EXEC, 4);
  setStaticText(ctx, mountNode(ctx, nb + 9, NODE_TEXT, okBtn, 0, ST.S_TEXT_XS_WHITE), "Sleep");
  return outer;
}
function mountWin5(ctx: number, p: number, a: number, nb: number): number {
  const outer = mountWinOuter(ctx, 5, p, a, nb);
  const inner = slotNode(ctx, nb + 1);
  const msgW = mountNode(ctx, nb + 2, NODE_VIEW, inner, 0, ST.S_CAM_MSG_WRAP);
  mountNode(ctx, nb + 3, NODE_TEXT, msgW, 0, ST.S_TEXT_XS_EEE);
  return outer;
}
function mountCamCanvas(ctx: number, p: number, a: number, nb: number): number {
  const c = mountNode(ctx, nb, NODE_VIEW, p, a, ST.S_CAM_CANVAS_WIN);
  bindPress(c, ST.ACT_CAM_SIZE, 0);
  return c;
}

function mountSpinner38(ctx: number, p: number, a: number, nb: number, wrapStyle: number): number {
  const outer = mountNode(ctx, nb + 0, NODE_VIEW, p, a, wrapStyle);
  const root = mountNode(ctx, nb + 1, NODE_VIEW, outer, 0, ST.S_SPIN_ROOT);
  mountNode(ctx, nb + 2, NODE_VIEW, root, 0, ST.S_SPIN_TRACK_38);
  const rot = mountNode(ctx, nb + 3, NODE_VIEW, root, 0, ST.S_SPIN_ROTATE);
  mountNode(ctx, nb + 4, NODE_VIEW, rot, 0, ST.S_SPIN_ARC_ORANGE);
  return outer;
}
function mountMicSpinner(ctx: number, p: number, a: number, nb: number): number {
  return mountSpinner38(ctx, p, a, nb, ST.S_MIC_SPIN_WRAP);
}
function mountHpSpinner(ctx: number, p: number, a: number, nb: number): number {
  return mountSpinner38(ctx, p, a, nb, ST.S_HP_SPIN_WRAP);
}
function mountText3S(ctx: number, p: number, a: number, nb: number): number {
  const t = mountNode(ctx, nb, NODE_TEXT, p, a, ST.S_TEXT_2XS_F4);
  setStaticText(ctx, t, "3S");
  return t;
}
function mountWin6(ctx: number, p: number, a: number, nb: number): number {
  const outer = mountWinOuter(ctx, 6, p, a, nb);
  const inner = slotNode(ctx, nb + 1);
  mountChartBars(ctx, mountNode(ctx, nb + 2, NODE_VIEW, inner, 0, ST.S_MIC_CHART_A), nb + 3);
  mountChartBars(ctx, mountNode(ctx, nb + 64, NODE_VIEW, inner, 0, ST.S_MIC_CHART_B), nb + 65);
  shMicSpin = createShowRegion(ctx, inner, 0, 5, 1, 0, false);
  const btn = mountNode(ctx, nb + 126, NODE_VIEW, inner, 0, ST.S_MIC_BTN_IDLE);
  bindPress(btn, ST.ACT_MIC_REC, 1);
  mountNode(ctx, nb + 127, NODE_TEXT, btn, 0, ST.S_TEXT_2XS_F4);
  shMic3s = createShowRegion(ctx, btn, 0, 1, 0, 0, false);
  return outer;
}
function mountWin7(ctx: number, p: number, a: number, nb: number): number {
  const outer = mountWinOuter(ctx, 7, p, a, nb);
  const inner = slotNode(ctx, nb + 1);
  mountChartBars(ctx, mountNode(ctx, nb + 2, NODE_VIEW, inner, 0, ST.S_HP_CHART), nb + 3);
  shHpSpin = createShowRegion(ctx, inner, 0, 5, 1, 0, false);
  const btn = mountNode(ctx, nb + 64, NODE_VIEW, inner, 0, ST.S_HP_BTN_IDLE);
  bindPress(btn, ST.ACT_MIC_REC, 2);
  mountNode(ctx, nb + 65, NODE_TEXT, btn, 0, ST.S_TEXT_2XS_F4);
  shHp3s = createShowRegion(ctx, btn, 0, 1, 0, 0, false);
  const stW = mountNode(ctx, nb + 66, NODE_VIEW, inner, 0, ST.S_HP_STATUS_WRAP);
  mountNode(ctx, nb + 67, NODE_TEXT, stW, 0, ST.S_TEXT_HP_DISC);
  return outer;
}
function mountMusicSpinner(ctx: number, p: number, a: number, nb: number): number {
  const outer = mountNode(ctx, nb + 0, NODE_VIEW, p, a, ST.S_MUSIC_SPIN_WRAP);
  const root = mountNode(ctx, nb + 1, NODE_VIEW, outer, 0, ST.S_SPIN_ROOT);
  mountNode(ctx, nb + 2, NODE_VIEW, root, 0, ST.S_SPIN_TRACK_45);
  const rot = mountNode(ctx, nb + 3, NODE_VIEW, root, 0, ST.S_SPIN_ROTATE);
  mountNode(ctx, nb + 4, NODE_VIEW, rot, 0, ST.S_SPIN_ARC_45);
  return outer;
}
function mountMusicStopTxt(ctx: number, p: number, a: number, nb: number): number {
  const t = mountNode(ctx, nb, NODE_TEXT, p, a, ST.S_MUSIC_BTN_TEXT);
  setStaticText(ctx, t, "STOP");
  return t;
}
function mountMusicPlayTxt(ctx: number, p: number, a: number, nb: number): number {
  const w = mountNode(ctx, nb + 0, NODE_VIEW, p, a, ST.S_MUSIC_PLAY_BTN);
  bindPress(w, ST.ACT_MUSIC_TOGGLE, 0);
  setStaticText(ctx, mountNode(ctx, nb + 1, NODE_TEXT, w, 0, ST.S_MUSIC_BTN_TEXT), "PLAY");
  setStaticText(ctx, mountNode(ctx, nb + 2, NODE_TEXT, w, 0, ST.S_MUSIC_BTN_TEXT), "MUSIC");
  return w;
}
function mountWin12(ctx: number, p: number, a: number, nb: number): number {
  const outer = mountWinOuter(ctx, 12, p, a, nb);
  const inner = slotNode(ctx, nb + 1);
  mountNode(ctx, nb + 2, NODE_VIEW, inner, 0, ST.S_MUSIC_CARD_BG);
  mountChartBars(ctx, mountNode(ctx, nb + 3, NODE_VIEW, inner, 0, ST.S_MUSIC_CHART_WRAP), nb + 4);
  const sub = mountNode(ctx, nb + 65, NODE_VIEW, inner, 0, ST.S_MUSIC_SUB_WRAP);
  setStaticText(ctx, mountNode(ctx, nb + 66, NODE_TEXT, sub, 0, ST.S_MUSIC_SUB_TEXT), "Speaker Output Capture");
  shMusicSpin = createShowRegion(ctx, inner, 0, 5, 0, 0, false);
  const btn = mountNode(ctx, nb + 67, NODE_VIEW, inner, 0, ST.S_MUSIC_PLAY_BTN);
  bindPress(btn, ST.ACT_MUSIC_TOGGLE, 0);
  shMusicStop = createShowRegion(ctx, btn, 0, 1, 0, 0, false);
  shMusicPlay = createShowRegion(ctx, inner, 0, 3, 0, 0, false);
  return outer;
}

function sdKey(it: SdItem): number {
  return it.id;
}
function mountSdRow(ctx: number, p: number, a: number, nb: number): number {
  const r = mountNode(ctx, nb + 0, NODE_VIEW, p, a, ST.S_SD_ROW);
  mountNode(ctx, nb + 1, NODE_VIEW, r, 0, ST.S_SD_ICON_FILE);
  mountNode(ctx, nb + 2, NODE_VIEW, r, 0, ST.S_SD_GAP_FILE);
  mountNode(ctx, nb + 3, NODE_TEXT, r, 0, ST.S_SD_TEXT_FILE);
  return r;
}
function patchSdRow(it: SdItem, ctx: number, nb: number, qb: number, tb: number, _idx: number): void {
  patchStyle(ctx, qb + 0, slotNode(ctx, nb + 1), it.dir ? ST.S_SD_ICON_DIR : ST.S_SD_ICON_FILE);
  patchStyle(ctx, qb + 1, slotNode(ctx, nb + 2), it.dir ? ST.S_SD_GAP_DIR : ST.S_SD_GAP_FILE);
  const tx = slotNode(ctx, nb + 3);
  patchStyle(ctx, qb + 2, tx, it.dir ? ST.S_SD_TEXT_DIR : ST.S_SD_TEXT_FILE);
  patchText(ctx, tb + 0, tx, it.name);
}
function mountSdMsg(ctx: number, p: number, a: number, nb: number): number {
  const w = mountNode(ctx, nb + 0, NODE_VIEW, p, a, ST.S_SD_MSG_WRAP);
  mountNode(ctx, nb + 1, NODE_TEXT, w, 0, ST.S_TEXT_XS_EEE);
  return w;
}
function mountWin8(ctx: number, p: number, a: number, nb: number): number {
  const outer = mountWinOuter(ctx, 8, p, a, nb);
  const inner = slotNode(ctx, nb + 1);
  const tw = mountNode(ctx, nb + 2, NODE_VIEW, inner, 0, ST.S_SD_TITLE_WRAP);
  setStaticText(ctx, mountNode(ctx, nb + 3, NODE_TEXT, tw, 0, ST.S_TEXT_2XS_TITLE), "SD-Card File Scan");
  const listBox = mountNode(ctx, nb + 4, NODE_VIEW, inner, 0, ST.S_SD_LIST_BOX);
  lsSdEntries = createKeyedListRegion(ctx, listBox, 0, 8, 4, 3, 1, false);
  shSdMsg = createShowRegion(ctx, inner, 0, 2, 1, 1, false);
  return outer;
}

function i2cKey(c: I2cCell): number {
  return c.addr;
}
function mountI2cCell(ctx: number, p: number, a: number, nb: number): number {
  const box = mountNode(ctx, nb + 0, NODE_VIEW, p, a, ST.S_I2C_CELL_BOX);
  mountNode(ctx, nb + 1, NODE_TEXT, box, 0, ST.S_I2C_CELL_TEXT);
  return box;
}
function patchI2cCell(c: I2cCell, ctx: number, nb: number, qb: number, tb: number, _idx: number): void {
  const box = slotNode(ctx, nb + 0);
  patchProp(ctx, qb + 0, box, POCKET_PROP_INSET_L, c.left);
  patchProp(ctx, qb + 1, box, POCKET_PROP_INSET_T, c.top);
  patchText(ctx, tb + 0, slotNode(ctx, nb + 1), c.text);
}
function mountI2cExtOn(ctx: number, p: number, a: number, nb: number): number {
  const w = mountNode(ctx, nb + 0, NODE_VIEW, p, a, ST.S_I2C_EXT5V_ON_WRAP);
  bindPress(w, ST.ACT_I2C_EXT5V, 0);
  setStaticImage(mountNode(ctx, nb + 1, NODE_IMAGE, w, 0, ST.S_I2C_EXT5V_ON_IMG), "assets/porta-i2c-ext5v-on.png");
  return w;
}
function mountI2cExtOff(ctx: number, p: number, a: number, nb: number): number {
  const b = mountNode(ctx, nb, NODE_VIEW, p, a, ST.S_I2C_EXT5V_OFF_BTN);
  bindPress(b, ST.ACT_I2C_EXT5V, 0);
  return b;
}
function mountWin9(ctx: number, p: number, a: number, nb: number): number {
  const outer = mountWinOuter(ctx, 9, p, a, nb);
  const inner = slotNode(ctx, nb + 1);
  mountNode(ctx, nb + 2, NODE_IMAGE, inner, 0, ST.S_I2C_CHART_IMG);
  lsI2cFound = createKeyedListRegion(ctx, inner, 0, 32, 2, 2, 1, false);
  bindPress(mountNode(ctx, nb + 3, NODE_VIEW, inner, 0, ST.S_I2C_BTN_PORTA), ST.ACT_I2C_BUS, 2);
  bindPress(mountNode(ctx, nb + 4, NODE_VIEW, inner, 0, ST.S_I2C_BTN_INT), ST.ACT_I2C_BUS, 1);
  shI2cExtOn = createShowRegion(ctx, inner, 0, 2, 0, 0, false);
  shI2cExtOff = createShowRegion(ctx, inner, 0, 1, 0, 0, false);
  return outer;
}

let nbExtRows: number = 0;
let qbExtRows: number = 0;
let tbExtRows: number = 0;
let nbMbusRows: number = 0;
let qbMbusRows: number = 0;
let tbMbusRows: number = 0;

function mountExtLoading(ctx: number, p: number, a: number, nb: number): number {
  const w = mountNode(ctx, nb + 0, NODE_VIEW, p, a, ST.S_EXT_LOAD_WRAP);
  setStaticText(ctx, mountNode(ctx, nb + 1, NODE_TEXT, w, 0, ST.S_TEXT_LOADING), "Loading ...");
  return w;
}
function mountMbusLoading(ctx: number, p: number, a: number, nb: number): number {
  const w = mountNode(ctx, nb + 0, NODE_VIEW, p, a, ST.S_MBUS_LOAD_WRAP);
  setStaticText(ctx, mountNode(ctx, nb + 1, NODE_TEXT, w, 0, ST.S_TEXT_LOADING), "Loading ...");
  return w;
}
function mountExtPinsGroup(ctx: number, p: number, a: number, nb: number, qb: number, tb: number): number {
  nbExtRows = nb;
  qbExtRows = qb;
  tbExtRows = tb;
  const wrap = mountNode(ctx, nb + 0, NODE_VIEW, p, a, ST.S_SPIN_ROOT);
  for (let i = 0; i < 6; i = i + 1) {
    const base = nb + 1 + i * 5;
    const row = mountNode(ctx, base + 0, NODE_VIEW, wrap, 0, ST.S_GPIO_ROW_BOX);
    setStaticProp(ctx, row, POCKET_PROP_INSET_L, (273 - 230) * 0.25);
    setStaticProp(ctx, row, POCKET_PROP_INSET_T, (55 + 81 * i) * HALF);
    const pw = mountNode(ctx, base + 1, NODE_VIEW, row, 0, ST.S_GPIO_PIN_WRAP);
    setStaticText(ctx, mountNode(ctx, base + 2, NODE_TEXT, pw, 0, ST.S_GPIO_PIN_TEXT), "G" + EXT_PINS[i]);
    const btn = mountNode(ctx, base + 3, NODE_VIEW, row, 0, ST.S_GPIO_BTN_LOW);
    bindPress(btn, ST.ACT_GPIO_EXT, i);
    mountNode(ctx, base + 4, NODE_TEXT, btn, 0, ST.S_TEXT_XS_WHITE);
  }
  return wrap;
}
function mountMbusPinsGroup(ctx: number, p: number, a: number, nb: number, qb: number, tb: number): number {
  nbMbusRows = nb;
  qbMbusRows = qb;
  tbMbusRows = tb;
  const wrap = mountNode(ctx, nb + 0, NODE_VIEW, p, a, ST.S_SPIN_ROOT);
  for (let i = 0; i < 18; i = i + 1) {
    const base = nb + 1 + i * 5;
    const center = i > 8 ? 260 - 124 : 260 + 124;
    const row = mountNode(ctx, base + 0, NODE_VIEW, wrap, 0, ST.S_GPIO_ROW_BOX);
    setStaticProp(ctx, row, POCKET_PROP_INSET_L, (center - 115) * HALF);
    setStaticProp(ctx, row, POCKET_PROP_INSET_T, (55 + 81 * (i % 9)) * HALF);
    const pw = mountNode(ctx, base + 1, NODE_VIEW, row, 0, ST.S_GPIO_PIN_WRAP);
    setStaticText(ctx, mountNode(ctx, base + 2, NODE_TEXT, pw, 0, ST.S_GPIO_PIN_TEXT), "G" + MBUS_PINS[i]);
    const btn = mountNode(ctx, base + 3, NODE_VIEW, row, 0, ST.S_GPIO_BTN_LOW);
    bindPress(btn, ST.ACT_GPIO_MBUS, i);
    mountNode(ctx, base + 4, NODE_TEXT, btn, 0, ST.S_TEXT_XS_WHITE);
  }
  return wrap;
}
function mountWin10(ctx: number, p: number, a: number, nb: number): number {
  const outer = mountWinOuter(ctx, 10, p, a, nb);
  const inner = slotNode(ctx, nb + 1);
  const sc = mountNode(ctx, nb + 2, NODE_VIEW, inner, 0, ST.S_EXT_SCROLL);
  const tw = mountNode(ctx, nb + 3, NODE_VIEW, sc, 0, ST.S_EXT_TITLE_WRAP);
  setStaticText(ctx, mountNode(ctx, nb + 4, NODE_TEXT, tw, 0, ST.S_TEXT_2XS_TITLE), "Ext.Port1");
  shExtLoad = createShowRegion(ctx, sc, 0, 2, 0, 0, false);
  shExtPins = createShowRegion(ctx, sc, 0, 31, 6, 6, false);
  return outer;
}
function mountWin11(ctx: number, p: number, a: number, nb: number): number {
  const outer = mountWinOuter(ctx, 11, p, a, nb);
  const inner = slotNode(ctx, nb + 1);
  const sc = mountNode(ctx, nb + 2, NODE_VIEW, inner, 0, ST.S_MBUS_SCROLL);
  const tw = mountNode(ctx, nb + 3, NODE_VIEW, sc, 0, ST.S_MBUS_TITLE_WRAP);
  setStaticText(ctx, mountNode(ctx, nb + 4, NODE_TEXT, tw, 0, ST.S_TEXT_2XS_TITLE), "MBUS");
  shMbusLoad = createShowRegion(ctx, sc, 0, 2, 0, 0, false);
  shMbusPins = createShowRegion(ctx, sc, 0, 91, 18, 18, false);
  return outer;
}

function comKey(c: ComEntry): number {
  return c.id;
}
function mountComRow(ctx: number, p: number, a: number, nb: number): number {
  return mountNode(ctx, nb, NODE_TEXT, p, a, ST.S_TEXT_2XS_EEE);
}
function patchComRow(c: ComEntry, ctx: number, nb: number, _qb: number, tb: number, _idx: number): void {
  patchText(ctx, tb, slotNode(ctx, nb), c.text);
}
function mountWin13(ctx: number, p: number, a: number, nb: number): number {
  const outer = mountWinOuter(ctx, 13, p, a, nb);
  const inner = slotNode(ctx, nb + 1);
  const logBox = mountNode(ctx, nb + 2, NODE_VIEW, inner, 0, ST.S_COM_LOG_BOX);
  lsComLines = createKeyedListRegion(ctx, logBox, 0, 16, 1, 0, 1, false);
  const info = mountNode(ctx, nb + 3, NODE_VIEW, inner, 0, ST.S_COM_INFO_WRAP);
  setStaticText(ctx, mountNode(ctx, nb + 4, NODE_TEXT, info, 0, ST.S_COM_INFO_TEXT), "Port: RS485");
  setStaticText(ctx, mountNode(ctx, nb + 5, NODE_TEXT, info, 0, ST.S_COM_INFO_TEXT), "Baud: 115200");
  const sendBtn = mountNode(ctx, nb + 6, NODE_VIEW, inner, 0, ST.S_COM_SEND_BTN);
  bindPress(sendBtn, ST.ACT_COM_SEND, 0);
  setStaticText(ctx, mountNode(ctx, nb + 7, NODE_TEXT, sendBtn, 0, ST.S_COM_SEND_TEXT), 'Send "Hello M5Stack!"');
  return outer;
}

function patchSimplePowerWin(
  ctx: number,
  k: number,
  win: WinBox,
  mounter: (ctx: number, p: number, a: number, nb: number) => number
): void {
  const st = win.state;
  syncShowRegion(ctx, shBg[k], st === STATE_OPENING || st === STATE_OPENED, DISMISS_MOUNTERS[k]);
  if (syncShowRegion(ctx, shWin[k], st !== STATE_CLOSED, mounter)) {
    patchWinBox(ctx, k, win);
  }
}

export function renderWindowsView(s: Tab5State, ctx: number): void {
  const hud = s.hud;
  if (hud.screen !== 1) return;
  const wins = s.windows;

  // Win 14: Wifi AP
  const w14 = wins[14];
  if (syncShowRegion(ctx, shWin[14], w14.state !== STATE_CLOSED, mountWin14)) {
    patchWinBox(ctx, 14, w14);
    syncShowRegion(ctx, shWifiAntExt, hud.antExt, mountWifiAntExt);
    syncShowRegion(ctx, shWifiAntInt, !hud.antExt, mountWifiAntInt);
  }
  syncShowRegion(ctx, shWifiClose, w14.state === STATE_OPENING || w14.state === STATE_OPENED, mountWifiCloseBtn);

  // Win 0: RTC
  const w0 = wins[0];
  syncShowRegion(ctx, shBg[0], w0.state === STATE_OPENING || w0.state === STATE_OPENED, DISMISS_MOUNTERS[0]);
  if (syncShowRegion(ctx, shWin[0], w0.state !== STATE_CLOSED, mountWin0)) {
    patchWinBox(ctx, 0, w0);
    syncShowRegion(ctx, shRtcLoad, !hud.rtcReady, mountRtcLoading);
    if (syncShowRegion(ctx, shRtcBody, hud.rtcReady, mountRtcBody)) {
      patchText(ctx, tbRtcBody + 0, slotNode(ctx, nbRtcBody + 3), "" + rtcCalYear);
      patchText(ctx, tbRtcBody + 1, slotNode(ctx, nbRtcBody + 8), rtcMonthLabel);
      patchText(ctx, tbRtcBody + 2, slotNode(ctx, nbRtcBody + 15), rtcRolHourStr);
      patchText(ctx, tbRtcBody + 3, slotNode(ctx, nbRtcBody + 19), rtcRolMinStr);
      patchText(ctx, tbRtcBody + 4, slotNode(ctx, nbRtcBody + 23), rtcRolSecStr);
      for (let i = 0; i < 42; i = i + 1) {
        const cur = rtcCellCur[i] !== 0;
        const day = rtcCellDay[i];
        const sel = cur && day === rtcSelDay && rtcCalMonth === rtcSelMonth && rtcCalYear === rtcSelYear;
        patchStyle(ctx, qbRtcCells + i * 2, slotNode(ctx, nbRtcCells + i * 2), sel ? ST.S_RTC_DAY_SEL : ST.S_RTC_DAY_NORM);
        const tNode = slotNode(ctx, nbRtcCells + i * 2 + 1);
        patchStyle(ctx, qbRtcCells + i * 2 + 1, tNode, cur ? ST.S_TEXT_2XS_EEE : ST.S_TEXT_DAY_DIM);
        patchText(ctx, tbRtcCells + i, tNode, "" + day);
      }
      syncShowRegion(ctx, shRtcDdYear, rtcDropdown === 1, mountRtcDdYears);
      syncShowRegion(ctx, shRtcDdMon, rtcDropdown === 2, mountRtcDdMonths);
    }
  }

  // Win 1..4: Power & Sleep
  const w1 = wins[1];
  syncShowRegion(ctx, shBg[1], w1.state === STATE_OPENING || w1.state === STATE_OPENED, DISMISS_MOUNTERS[1]);
  if (syncShowRegion(ctx, shWin[1], w1.state !== STATE_CLOSED, mountWin1)) {
    patchWinBox(ctx, 1, w1);
    patchText(ctx, showTextBase(ctx, shWin[1]), slotNode(ctx, showNodeBase(ctx, shWin[1]) + 5), lblCountdown);
  }
  patchSimplePowerWin(ctx, 2, wins[2], mountWin2);
  patchSimplePowerWin(ctx, 3, wins[3], mountWin3);
  patchSimplePowerWin(ctx, 4, wins[4], mountWin4);

  // Win 5: Camera
  const w5 = wins[5];
  syncShowRegion(ctx, shBg[5], w5.state === STATE_OPENING || w5.state === STATE_OPENED, DISMISS_MOUNTERS[5]);
  if (syncShowRegion(ctx, shWin[5], w5.state !== STATE_CLOSED, mountWin5)) {
    patchWinBox(ctx, 5, w5);
    patchText(ctx, showTextBase(ctx, shWin[5]), slotNode(ctx, showNodeBase(ctx, shWin[5]) + 3), camMessage);
  }
  if (syncShowRegion(ctx, shCamCanvas, hud.camVis, mountCamCanvas)) {
    patchStyle(
      ctx,
      showNumBase(ctx, shCamCanvas),
      slotNode(ctx, showNodeBase(ctx, shCamCanvas)),
      hud.camFull ? ST.S_CAM_CANVAS_FULL : ST.S_CAM_CANVAS_WIN
    );
  }

  // Win 6: Dual Mic
  const w6 = wins[6];
  syncShowRegion(ctx, shBg[6], w6.state === STATE_OPENING || w6.state === STATE_OPENED, DISMISS_MOUNTERS[6]);
  if (syncShowRegion(ctx, shWin[6], w6.state !== STATE_CLOSED, mountWin6)) {
    patchWinBox(ctx, 6, w6);
    const nb = showNodeBase(ctx, shWin[6]);
    const qb = showNumBase(ctx, shWin[6]);
    const tb = showTextBase(ctx, shWin[6]);
    patchChartBars(ctx, nb + 3, qb + 5, devCapLeft, devCapLeftLen);
    patchChartBars(ctx, nb + 65, qb + 65, devCapRight, devCapRightLen);
    if (syncShowRegion(ctx, shMicSpin, audioRecState !== 0, mountMicSpinner)) {
      patchStyle(
        ctx,
        showNumBase(ctx, shMicSpin),
        slotNode(ctx, showNodeBase(ctx, shMicSpin) + 4),
        audioRecState === 1 ? ST.S_SPIN_ARC_ORANGE : ST.S_SPIN_ARC_GREEN
      );
    }
    const bStyle = audioRecState === 1 ? ST.S_MIC_BTN_REC : audioRecState === 2 ? ST.S_MIC_BTN_PLAY : ST.S_MIC_BTN_IDLE;
    patchStyle(ctx, qb + 125, slotNode(ctx, nb + 126), bStyle);
    patchText(ctx, tb + 0, slotNode(ctx, nb + 127), audioRecState === 2 ? "PLAY" : "REC");
    syncShowRegion(ctx, shMic3s, audioRecState === 0, mountText3S);
  }

  // Win 7: Headphone
  const w7 = wins[7];
  syncShowRegion(ctx, shBg[7], w7.state === STATE_OPENING || w7.state === STATE_OPENED, DISMISS_MOUNTERS[7]);
  if (syncShowRegion(ctx, shWin[7], w7.state !== STATE_CLOSED, mountWin7)) {
    patchWinBox(ctx, 7, w7);
    const nb = showNodeBase(ctx, shWin[7]);
    const qb = showNumBase(ctx, shWin[7]);
    const tb = showTextBase(ctx, shWin[7]);
    patchChartBars(ctx, nb + 3, qb + 5, devCapLeft, devCapLeftLen);
    if (syncShowRegion(ctx, shHpSpin, audioRecState !== 0, mountHpSpinner)) {
      patchStyle(
        ctx,
        showNumBase(ctx, shHpSpin),
        slotNode(ctx, showNodeBase(ctx, shHpSpin) + 4),
        audioRecState === 1 ? ST.S_SPIN_ARC_ORANGE : ST.S_SPIN_ARC_GREEN
      );
    }
    const bStyle = audioRecState === 1 ? ST.S_HP_BTN_REC : audioRecState === 2 ? ST.S_HP_BTN_PLAY : ST.S_HP_BTN_IDLE;
    patchStyle(ctx, qb + 65, slotNode(ctx, nb + 64), bStyle);
    patchText(ctx, tb + 0, slotNode(ctx, nb + 65), audioRecState === 2 ? "PLAY" : "REC");
    syncShowRegion(ctx, shHp3s, audioRecState === 0, mountText3S);
    const hpTxt = slotNode(ctx, nb + 67);
    patchStyle(ctx, qb + 66, hpTxt, hud.hp ? ST.S_TEXT_HP_OK : ST.S_TEXT_HP_DISC);
    patchText(ctx, tb + 1, hpTxt, hud.hp ? "Headphone Connected" : "Headphone Disconnected");
  }

  // Win 8: SD Card
  const w8 = wins[8];
  syncShowRegion(ctx, shBg[8], w8.state === STATE_OPENING || w8.state === STATE_OPENED, DISMISS_MOUNTERS[8]);
  if (syncShowRegion(ctx, shWin[8], w8.state !== STATE_CLOSED, mountWin8)) {
    patchWinBox(ctx, 8, w8);
    reconcileKeyedList(ctx, lsSdEntries, sdListVer, sdItems, sdKey, mountSdRow, patchSdRow);
    if (syncShowRegion(ctx, shSdMsg, sdMsg !== "", mountSdMsg)) {
      const mTxt = slotNode(ctx, showNodeBase(ctx, shSdMsg) + 1);
      patchStyle(ctx, showNumBase(ctx, shSdMsg), mTxt, sdIsErr ? ST.S_SD_TEXT_ERR : ST.S_TEXT_XS_EEE);
      patchText(ctx, showTextBase(ctx, shSdMsg), mTxt, sdMsg);
    }
  }

  // Win 9: I2C Scan
  const w9 = wins[9];
  syncShowRegion(ctx, shBg[9], w9.state === STATE_OPENING || w9.state === STATE_OPENED, DISMISS_MOUNTERS[9]);
  if (syncShowRegion(ctx, shWin[9], w9.state !== STATE_CLOSED, mountWin9)) {
    patchWinBox(ctx, 9, w9);
    patchImage(
      ctx,
      10,
      slotNode(ctx, showNodeBase(ctx, shWin[9]) + 2),
      hud.i2cInt ? "assets/internal-i2c-dev-chart.png" : "assets/porta-i2c-dev-chart.png"
    );
    reconcileKeyedList(ctx, lsI2cFound, i2cListVer, i2cCells, i2cKey, mountI2cCell, patchI2cCell);
    syncShowRegion(ctx, shI2cExtOn, !hud.i2cInt && hud.ext5vOn, mountI2cExtOn);
    syncShowRegion(ctx, shI2cExtOff, !hud.i2cInt && !hud.ext5vOn, mountI2cExtOff);
  }

  // Win 10 & 11: Ext.Port1 + MBUS GPIO
  const w10 = wins[10];
  syncShowRegion(ctx, shBg[10], w10.state === STATE_OPENING || w10.state === STATE_OPENED, DISMISS_MOUNTERS[10]);
  if (syncShowRegion(ctx, shWin[10], w10.state !== STATE_CLOSED, mountWin10)) {
    patchWinBox(ctx, 10, w10);
    patchProp(ctx, showNumBase(ctx, shWin[10]) + 5, slotNode(ctx, showNodeBase(ctx, shWin[10]) + 2), POCKET_PROP_TRANSLATE_Y, extScrollY);
    syncShowRegion(ctx, shExtLoad, !hud.gpioReady, mountExtLoading);
    if (syncShowRegion(ctx, shExtPins, hud.gpioReady, mountExtPinsGroup)) {
      for (let i = 0; i < 6; i = i + 1) {
        const hi = extPinHigh[i] !== 0;
        const base = nbExtRows + 1 + i * 5;
        patchStyle(ctx, qbExtRows + i, slotNode(ctx, base + 3), hi ? ST.S_GPIO_BTN_HIGH : ST.S_GPIO_BTN_LOW);
        patchText(ctx, tbExtRows + i, slotNode(ctx, base + 4), hi ? "HIGH" : "LOW");
      }
    }
  }
  const w11 = wins[11];
  if (syncShowRegion(ctx, shWin[11], w11.state !== STATE_CLOSED, mountWin11)) {
    patchWinBox(ctx, 11, w11);
    patchProp(ctx, showNumBase(ctx, shWin[11]) + 5, slotNode(ctx, showNodeBase(ctx, shWin[11]) + 2), POCKET_PROP_TRANSLATE_Y, mbusScrollY);
    syncShowRegion(ctx, shMbusLoad, !hud.gpioReady, mountMbusLoading);
    if (syncShowRegion(ctx, shMbusPins, hud.gpioReady, mountMbusPinsGroup)) {
      for (let i = 0; i < 18; i = i + 1) {
        const hi = mbusPinHigh[i] !== 0;
        const base = nbMbusRows + 1 + i * 5;
        patchStyle(ctx, qbMbusRows + i, slotNode(ctx, base + 3), hi ? ST.S_GPIO_BTN_HIGH : ST.S_GPIO_BTN_LOW);
        patchText(ctx, tbMbusRows + i, slotNode(ctx, base + 4), hi ? "HIGH" : "LOW");
      }
    }
  }

  // Win 12: Music
  const w12 = wins[12];
  syncShowRegion(ctx, shBg[12], w12.state === STATE_OPENING || w12.state === STATE_OPENED, DISMISS_MOUNTERS[12]);
  if (syncShowRegion(ctx, shWin[12], w12.state !== STATE_CLOSED, mountWin12)) {
    patchWinBox(ctx, 12, w12);
    const nb = showNodeBase(ctx, shWin[12]);
    const qb = showNumBase(ctx, shWin[12]);
    patchChartBars(ctx, nb + 4, qb + 5, devCapLeft, devCapLeftLen);
    syncShowRegion(ctx, shMusicSpin, hud.musicOn, mountMusicSpinner);
    syncShowRegion(ctx, shMusicStop, hud.musicOn, mountMusicStopTxt);
    syncShowRegion(ctx, shMusicPlay, !hud.musicOn, mountMusicPlayTxt);
  }

  // Win 13: COM Monitor
  const w13 = wins[13];
  syncShowRegion(ctx, shBg[13], w13.state === STATE_OPENING || w13.state === STATE_OPENED, DISMISS_MOUNTERS[13]);
  if (syncShowRegion(ctx, shWin[13], w13.state !== STATE_CLOSED, mountWin13)) {
    patchWinBox(ctx, 13, w13);
    reconcileKeyedList(ctx, lsComLines, comListVer, comEntries, comKey, mountComRow, patchComRow);
  }
}

// ---------------------------------------------------------------------------
// Animated Toasts (`0..2`)
// ---------------------------------------------------------------------------

function makeToastMounter(slotIdx: number): (ctx: number, p: number, a: number, nb: number) => number {
  return function mountToastSlot(ctx: number, p: number, a: number, nb: number): number {
    const box = mountNode(ctx, nb + 0, NODE_VIEW, p, a, ST.S_TOAST_BOX);
    bindPress(box, ST.ACT_DISMISS_TOAST, slotIdx);
    mountNode(ctx, nb + 1, NODE_TEXT, box, 0, ST.S_TOAST_TEXT);
    return box;
  };
}
const TOAST_MOUNTERS = [makeToastMounter(0), makeToastMounter(1), makeToastMounter(2)];

export function renderToastsView(s: Tab5State, ctx: number): void {
  if (s.hud.screen !== 1) return;
  for (let i = 0; i < 3; i = i + 1) {
    const vis = toastState[i] !== STATE_CLOSED && toastId[i] > 0;
    if (syncShowRegion(ctx, shToasts[i], vis, TOAST_MOUNTERS[i])) {
      const nb = showNodeBase(ctx, shToasts[i]);
      const qb = showNumBase(ctx, shToasts[i]);
      const tb = showTextBase(ctx, shToasts[i]);
      const box = slotNode(ctx, nb + 0);
      const w = toastW[i];
      patchProp(ctx, qb + 0, box, POCKET_PROP_INSET_L, (364 - w * HALF) * HALF);
      patchProp(ctx, qb + 1, box, POCKET_PROP_INSET_T, toastY[i] * HALF);
      patchProp(ctx, qb + 2, box, POCKET_PROP_WIDTH, w * HALF);
      patchText(ctx, tb + 0, slotNode(ctx, nb + 1), toastText[i]);
    }
  }
}

export function commitTab5Render(): void {
  commitUiSession(uiCtx);
}

export function renderAllTab5WithCtx(s: Tab5State, ctx: number): void {
  renderStartupView(s, ctx);
  renderLauncherHudView(s, ctx);
  renderWindowsView(s, ctx);
  renderToastsView(s, ctx);
}

export function renderAllTab5(s: Tab5State): void {
  renderAllTab5WithCtx(s, uiCtx);
}

export const TAB5_VIEWS: Array<(s: Tab5State) => void> = [
  renderAllTab5,
];
