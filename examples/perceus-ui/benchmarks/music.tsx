/** @jsxImportSource perceus-ui */
/**
 * Cross-Framework Benchmark Workload: Music Player
 *
 * Covers now-playing progress & seek, track queue `<For>` with favorite sub-tx
 * and queue reordering, playback transport (`Play/Pause`, `Prev`, `Next`, `Shuffle`
 * via seeded `nextRandom`), and 12-band animated equalizer (`buffer` + `<Index>`).
 */

import {
  For,
  Index,
  Show,
  Text,
  View,
  buffer,
  cx,
  defineApp,
  find,
  nextRandom,
  tx,
  type Draft,
  type Focus,
  type Sub,
} from "perceus-ui";
import { Badge, Button, Card, Progress, Slider } from "perceus-ui/kit";

export const EQ_BANDS = 12;
export const eqBars = buffer(Float32Array, EQ_BANDS);

export interface Track {
  id: number;
  title: string;
  artist: string;
  durationSec: number;
  liked: boolean;
}

export interface MusicModel {
  seed: number;
  playing: boolean;
  currentTrackId: number;
  positionSec: number;
  volume: number;
  shuffleOn: boolean;
  queue: Track[];
}

export const init = (): MusicModel => ({
  seed: 0x5150cafe,
  playing: true,
  currentTrackId: 1,
  positionSec: 42,
  volume: 80,
  shuffleOn: false,
  queue: [
    { id: 1, title: "Linear Dreams", artist: "Perceus Quartet", durationSec: 185, liked: true },
    { id: 2, title: "Zero Garbage", artist: "Oxide Ensemble", durationSec: 210, liked: false },
    { id: 3, title: "Octal PSRAM Nights", artist: "S3 Synth", durationSec: 164, liked: true },
    { id: 4, title: "Sixty Hertz Dial", artist: "AMOLED Pulse", durationSec: 198, liked: false },
  ],
});

function updateEqualizer(playing: boolean, posSec: number, volume: number): void {
  const scale = playing ? volume / 100 : 0.1;
  for (let i = 0; i < eqBars.length; i++) {
    const wave = Math.abs(Math.sin(posSec * 0.9 + i * 0.65));
    eqBars[i] = Math.round(6 + wave * 42 * scale);
  }
}

export const togglePlay = tx((m: Draft<MusicModel>) => {
  m.playing = !m.playing;
  updateEqualizer(m.playing, m.positionSec, m.volume);
});

export const selectTrack = tx((m: Draft<MusicModel>, trackId: number) => {
  m.currentTrackId = trackId;
  m.positionSec = 0;
  m.playing = true;
  updateEqualizer(true, 0, m.volume);
});

export const toggleLikeTrack = tx((t: Draft<Track>) => {
  t.liked = !t.liked;
});

export const nextTrack = tx((m: Draft<MusicModel>) => {
  if (m.queue.length === 0) return;
  if (m.shuffleOn && m.queue.length > 1) {
    const r = nextRandom(m);
    const idx = Math.floor(r * m.queue.length);
    m.currentTrackId = m.queue[idx]!.id;
  } else {
    let curIdx = -1;
    for (let i = 0; i < m.queue.length; i++) {
      if (m.queue[i]!.id === m.currentTrackId) {
        curIdx = i;
        break;
      }
    }
    const nextIdx = curIdx >= 0 ? (curIdx + 1) % m.queue.length : 0;
    m.currentTrackId = m.queue[nextIdx]!.id;
  }
  m.positionSec = 0;
  updateEqualizer(m.playing, 0, m.volume);
});

export const prevTrack = tx((m: Draft<MusicModel>) => {
  if (m.queue.length === 0) return;
  if (m.positionSec > 5) {
    m.positionSec = 0;
    return;
  }
  let curIdx = -1;
  for (let i = 0; i < m.queue.length; i++) {
    if (m.queue[i]!.id === m.currentTrackId) {
      curIdx = i;
      break;
    }
  }
  const prevIdx = curIdx > 0 ? curIdx - 1 : m.queue.length - 1;
  m.currentTrackId = m.queue[prevIdx]!.id;
  m.positionSec = 0;
});

export const advancePlayback = tx((m: Draft<MusicModel>) => {
  if (!m.playing || m.queue.length === 0) return;
  let dur = 180;
  for (let i = 0; i < m.queue.length; i++) {
    if (m.queue[i]!.id === m.currentTrackId) {
      dur = m.queue[i]!.durationSec;
      break;
    }
  }
  if (m.positionSec + 1 >= dur) {
    nextTrack(m);
  } else {
    m.positionSec += 1;
    updateEqualizer(true, m.positionSec, m.volume);
  }
});

export const setMusicVolume = tx((m: Draft<MusicModel>, vol: number) => {
  m.volume = vol;
  updateEqualizer(m.playing, m.positionSec, vol);
});

export const toggleShuffle = tx((m: Draft<MusicModel>) => {
  m.shuffleOn = !m.shuffleOn;
});

function formatMmSs(sec: number): string {
  const s = Math.max(0, Math.floor(sec));
  const mm = String(Math.floor(s / 60)).padStart(2, "0");
  const ss = String(s % 60).padStart(2, "0");
  return `${mm}:${ss}`;
}

function subscriptions(m: Focus<MusicModel>, sub: Sub) {
  if (m.playing) {
    sub.every(1000, () => advancePlayback(m));
  }
}

function MusicBenchView(m: Focus<MusicModel>) {
  const current = find(m.queue, (t) => t.id === m.currentTrackId);

  return (
    <View class="w-full h-full p-4 bg-[#020617] flex-col gap-3">
      <Show
        when={current}
        fallback={<Text class="text-sm text-[#94a3b8]">Queue empty</Text>}
      >
        {(track) => (
          <Card
            title={track.title}
            subtitle={track.artist}
            tone="accent"
            headerRight={
              <Badge
                text={m.playing ? "PLAYING" : "PAUSED"}
                tone={m.playing ? "success" : "default"}
              />
            }
          >
            <View class="h-14 px-2 py-1 rounded-lg bg-[#090d1f] flex-row items-end justify-between">
              <Index each={eqBars}>
                {(barVal) => (
                  <View
                    class="w-3 rounded-sm bg-[#a855f7]"
                    style={{ height: Math.max(4, Math.round(barVal)) }}
                  />
                )}
              </Index>
            </View>

            <Progress value={m.positionSec} max={track.durationSec} width={260} />
            <View class="flex-row justify-between">
              <Text class="text-xs text-[#94a3b8]" debugName="music-pos">
                {formatMmSs(m.positionSec)}
              </Text>
              <Text class="text-xs text-[#94a3b8]">{formatMmSs(track.durationSec)}</Text>
            </View>
          </Card>
        )}
      </Show>

      <View class="flex-row items-center justify-center gap-2">
        <Button label="Prev" variant="secondary" debugName="music-prev" onPress={() => prevTrack(m)} />
        <Button
          label={m.playing ? "Pause" : "Play"}
          variant="primary"
          debugName="music-play-toggle"
          onPress={() => togglePlay(m)}
        />
        <Button label="Next" variant="secondary" debugName="music-next" onPress={() => nextTrack(m)} />
        <Button
          label={m.shuffleOn ? "Shuffle*" : "Shuffle"}
          variant={m.shuffleOn ? "primary" : "ghost"}
          debugName="music-shuffle"
          onPress={() => toggleShuffle(m)}
        />
      </View>

      <Slider
        label="Volume"
        value={m.volume}
        min={0}
        max={100}
        step={5}
        showValue
        debugName="music-volume"
        onChange={(v) => setMusicVolume(m, v)}
      />

      <View class="flex-col gap-1.5">
        <For each={m.queue} key={(t) => t.id}>
          {(track) => {
            const active = track.id === m.currentTrackId;
            return (
              <View
                class={cx(
                  "px-3 py-2 rounded-lg flex-row items-center justify-between",
                  active ? "bg-[#312e81]" : "bg-[#0f172a]",
                )}
                debugName={`track-row-${track.id}`}
                onPress={() => selectTrack(m, track.id)}
              >
                <View class="flex-col">
                  <Text class="text-sm font-bold text-white">{track.title}</Text>
                  <Text class="text-xs text-[#94a3b8]">{track.artist}</Text>
                </View>
                <View
                  class="px-2 py-1 rounded bg-[#1e293b]"
                  debugName={`track-like-${track.id}`}
                  onPress={() => toggleLikeTrack(track)}
                >
                  <Text class="text-xs text-white">{track.liked ? "♥" : "♡"}</Text>
                </View>
              </View>
            );
          }}
        </For>
      </View>
    </View>
  );
}

export default defineApp({
  init,
  view: MusicBenchView,
  subscriptions,
});
