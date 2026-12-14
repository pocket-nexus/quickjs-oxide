<script>
  let { m } = $props();
</script>

<view class="w-full h-full p-4 flex-col gap-2 bg-slate-950">
  <view class="flex-row items-center justify-between">
    <text class="text-base font-bold text-emerald-400">{m.playing ? `PLAY ${m.elapsedSec}s` : `PAUSE ${m.elapsedSec}s`}</text>
    <text class="text-xs text-slate-400">{`Track #${m.activeTrackId} · Vol ${m.volume}`}</text>
  </view>
  <view class="flex-col gap-1">
    {#each m.tracks as tr (tr.id)}
      <view class={tr.id === m.activeTrackId ? "px-3 py-1.5 rounded flex-row items-center justify-between bg-emerald-900" : "px-3 py-1.5 rounded flex-row items-center justify-between bg-slate-900"}>
        <text class="text-xs font-bold text-white">{`${tr.id}. ${tr.title}`}</text>
        <text class={tr.liked ? "text-xs text-amber-400" : "text-xs text-slate-400"}>{tr.liked ? "LIKED" : "NONE"}</text>
      </view>
    {/each}
  </view>
</view>
