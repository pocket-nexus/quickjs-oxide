<script>
  let { m } = $props();
</script>

<view class="w-full h-full p-2 flex-col gap-1 bg-slate-950">
  <text class="text-xs font-bold text-slate-400">{`Rows:${m.rows.length} Sel:${m.selectedId}`}</text>
  <view class="flex-col gap-0.5">
    {#each m.rows as r (r.id)}
      <view class={r.id === m.selectedId ? "px-2 py-1 rounded flex-row items-center justify-between bg-blue-800" : "px-2 py-1 rounded flex-row items-center justify-between bg-slate-900"}>
        <text class="text-xs text-white">{`R${r.id}:${r.score}`}</text>
      </view>
    {/each}
  </view>
</view>
