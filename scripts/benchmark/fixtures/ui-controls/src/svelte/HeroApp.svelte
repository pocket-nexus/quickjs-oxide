<script>
  let { m } = $props();
</script>

<view class={m.highContrast ? "w-full h-full p-4 flex-col gap-3 bg-black" : "w-full h-full p-4 flex-col gap-3 bg-slate-950"}>
  <view class="flex-row items-center justify-between">
    <text class="text-lg font-bold text-white">{`Hero #${m.ticks} · ${m.fps}fps`}</text>
    <text class={m.powerMode === 2 ? "text-xs font-bold text-emerald-400" : "text-xs font-bold text-slate-400"}>{`Heap ${m.heapKb}KB · Mode ${m.powerMode}`}</text>
  </view>
  <view class="flex-col gap-2">
    {#each m.cards as c (c.id)}
      <view class={c.online ? "px-3 py-2 rounded-lg flex-row items-center justify-between bg-slate-900" : "px-3 py-2 rounded-lg flex-row items-center justify-between bg-slate-800"}>
        <text class="text-sm font-bold text-white">{c.name}</text>
        <text class={c.online ? "text-xs text-emerald-400" : "text-xs text-slate-400"}>{`${c.loadPct}%`}</text>
      </view>
    {/each}
  </view>
</view>
