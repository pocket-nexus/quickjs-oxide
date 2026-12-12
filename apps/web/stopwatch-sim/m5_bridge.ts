/**
 * Browser mock for `globalThis.m5` consumed by `examples/perceus-ui/stopwatch-factory/pak_bridge.ts`.
 *
 * Bridges the StopWatch simulator's interactive controls (IMU tilt sliders, auto-wave,
 * PMIC battery/charging/brightness/volume, buzzer/vibe LEDs, simulated mic FFT) directly
 * into `m5.sync(cbNum, cbTxt, cbArr)`, `m5.request(cmd)`, and `m5.textures(bind)`.
 */

export interface M5BrowserControls {
  getTiltX(): number;
  getTiltY(): number;
  isAutoWave(): boolean;
  getBatteryPct(): number;
  isCharging(): boolean;
  onBrightnessChanged(pct: number): void;
  onVolumeChanged(pct: number): void;
  onBeep(freqHz: number, ms: number): void;
  onVibe(ms: number): void;
  onRequestLog(cmd: string): void;
}

export function installBrowserM5Bridge(
  controls: M5BrowserControls,
  textureMap: Record<string, number>,
): { getMicActive(): boolean } {
  let micActive = false;
  let brightness = 80;
  let volume = 80;
  let buttonSfx = true;
  let buttonVibrate = true;
  let wifiOn = false;
  let badgeCanvas = 512;

  const spectrum = new Array<number>(20).fill(0);

  const m5Api = {
    textures(bind: (name: string, handle: number) => void) {
      for (const [name, handle] of Object.entries(textureMap)) {
        bind(name, handle);
      }
    },

    sync(
      cbNum?: (name: string, val: number) => void,
      cbTxt?: (name: string, val: string) => void,
      cbArr?: (name: string, val: number[]) => void,
    ) {
      const now = new Date();
      const tSec = performance.now() * 0.001;

      if (cbNum) {
        cbNum("year", now.getFullYear());
        cbNum("month", now.getMonth() + 1);
        cbNum("day", now.getDate());
        cbNum("weekday", now.getDay());
        cbNum("hour", now.getHours());
        cbNum("minute", now.getMinutes());
        cbNum("second", now.getSeconds());

        cbNum("batteryPct", controls.getBatteryPct());
        cbNum("charging", controls.isCharging() ? 1 : 0);

        let ax = controls.getTiltX();
        let ay = controls.getTiltY();
        if (controls.isAutoWave()) {
          ax = Math.sin(tSec * 1.9) * 0.65;
          ay = Math.cos(tSec * 1.35) * 0.55;
        }
        const az = Math.sqrt(Math.max(0.01, 1 - Math.min(0.99, ax * ax + ay * ay)));
        cbNum("accelX", ax);
        cbNum("accelY", ay);
        cbNum("accelZ", az);

        cbNum("brightness", brightness);
        cbNum("volume", volume);
        cbNum("buttonSfx", buttonSfx ? 1 : 0);
        cbNum("buttonVibrate", buttonVibrate ? 1 : 0);
        cbNum("wifiOn", wifiOn ? 1 : 0);
        cbNum("badgeCanvas", badgeCanvas);

        if (micActive) {
          let peakBin = 0;
          let peakVal = 0;
          for (let i = 0; i < 20; i++) {
            const wave1 = 0.5 + 0.5 * Math.sin(tSec * 4.2 + i * 0.55);
            const wave2 = 0.5 + 0.5 * Math.cos(tSec * 7.1 - i * 0.35);
            const env = Math.exp(-Math.pow((i - 6 - Math.sin(tSec * 1.1) * 4) / 5.5, 2));
            const v = Math.min(1, Math.max(0.04, (wave1 * 0.45 + wave2 * 0.35) * (0.35 + env * 0.85)));
            spectrum[i] = v;
            if (v > peakVal) {
              peakVal = v;
              peakBin = i;
            }
          }
          cbNum("peakHz", 180 + peakBin * 195);
        } else {
          cbNum("peakHz", 0);
        }
      }

      if (cbArr && micActive) {
        cbArr("spectrum", spectrum);
      }

      if (cbTxt) {
        cbTxt("apSsid", "M5StopWatch-WebSim");
        cbTxt("apMessage", wifiOn ? "WebSim AP active (192.168.4.1)" : "Connect to Wi-Fi AP to upload badge image.");
      }
    },

    request(cmd: string) {
      controls.onRequestLog(cmd);
      const parts = cmd.trim().split(/\s+/);
      const op = parts[0] ?? "";
      const arg = parts[1] ?? "";
      if (op === "mic") {
        micActive = arg === "1";
      } else if (op === "brightness") {
        const v = Number(arg);
        if (Number.isFinite(v)) {
          brightness = Math.max(10, Math.min(100, v));
          controls.onBrightnessChanged(brightness);
        }
      } else if (op === "volume") {
        const v = Number(arg);
        if (Number.isFinite(v)) {
          volume = Math.max(0, Math.min(100, v));
          controls.onVolumeChanged(volume);
        }
      } else if (op === "beep" || op === "sfx") {
        controls.onBeep(Number(parts[1]) || 1400, Number(parts[2]) || 40);
      } else if (op === "vibrate" || op === "vibe") {
        controls.onVibe(Number(parts[1]) || 35);
      } else if (op === "buttonSfx") {
        buttonSfx = arg !== "0";
      } else if (op === "buttonVibrate") {
        buttonVibrate = arg !== "0";
      } else if (op === "wifi") {
        wifiOn = arg === "1";
      } else if (op === "badgeCanvas") {
        const v = Number(arg);
        if (Number.isFinite(v)) badgeCanvas = v;
      }
    },
  };

  (globalThis as Record<string, unknown>).m5 = m5Api;
  return {
    getMicActive: () => micActive,
  };
}
