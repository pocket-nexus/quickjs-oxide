// M5Stack Tab5 Factory Application — Perceus-UI v4 Composable FBIP Elm Entry Point.

import { mountPocketElmApp } from "../../src/index";
import { Tab5App } from "./app";
import { devUptimeMs, flushTab5Requests, initTab5Textures, syncTab5Bridge } from "./device";
import { Tab5State, createInitialTab5State, tab5Subscriptions } from "./state";

mountPocketElmApp<Tab5State>({
  init: createInitialTab5State,
  view: Tab5App,
  subscriptions: tab5Subscriptions,
  initHost: initTab5Textures,
  sync: () => syncTab5Bridge(),
  flush: flushTab5Requests,
  nowMs: () => devUptimeMs,
});
