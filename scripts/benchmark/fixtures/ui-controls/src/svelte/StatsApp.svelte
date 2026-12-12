<script>
  let { m } = $props();
</script>

<view class="w-full h-full p-3 flex-col gap-2 bg-slate-950">
  <view class="flex-row items-center justify-between">
    <text class="text-base font-bold text-white">{`Telemetry T${m.ticks}`}</text>
    <text class={m.alerts > 0 ? "text-xs font-bold text-amber-400" : "text-xs font-bold text-emerald-400"}>{`Alerts:${m.alerts} Peak:${m.peak}`}</text>
  </view>
  <view class="flex-col gap-1">
    {#each m.channels as ch (ch.id)}
      <view class={ch.hot ? "px-2 py-1 rounded flex-row items-center justify-between bg-amber-900" : "px-2 py-1 rounded flex-row items-center justify-between bg-slate-900"}>
        <text class="text-xs text-slate-300">{`CH-${ch.id}`}</text>
        <text class="text-xs font-bold text-white">{`${ch.sample}mV`}</text>
      </view>
    {/each}
  </view>
</view>
