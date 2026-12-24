# QuickJS-Oxide 底层性能研究

基线为 [4f9aa674](https://github.com/pocket-nexus/quickjs-oxide/tree/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f)。这是一组选项与实验设计。候选的收益尚待验证，文中的 P1、P2、P3 代表建议的验证顺序。它们不改变现有实现、默认配置或合并门槛。

### 与主线对照

复核至 [d0bd0da8](https://github.com/pocket-nexus/quickjs-oxide/compare/4f9aa674...d0bd0da8)。其间已经改进容量记账和 OOM 回滚，修复 slice 的结果容量，低内存模式还调整了增长步长、尾段归还和内建延迟创建。镜像已有首次进入时分配 IC 的路径，永久 Latin-1 可借用，紧凑模式的共享读缓存按需增长，部分捕获单元已消除或延后。B04 关注普通源码路径，D05/D06 处理仍需建立的环境，E06 比较相同容量下的冲突，J10 关注更多存储类型。下文源码行号固定在任务起点，实际部署应从拟合并的主线提交重新建立基线。

## 先回答哪几个问题

建议先做三件事。修正大型函数的未命中归因，同时记录派发对和分配寿命。然后把编译期同时存活的表示拆开，并在两条高频执行路径上试验减少检查和派发。最后用单独的写屏障版本判断分代回收是否值得。内存先看启动页、编译峰值和高存活堆，速度先看能覆盖多个程序的调用与数值路径。

### 指标与可达性

- 建议主指标为同一 release CLI、相同工作量的 37 个程序等权几何平均。分别对每个程序取多次测量中位数，再汇总 candidate/base 的峰值 RSS 比和墙钟时间比。内存少 1/3 和吞吐达到 1.5× 都对应各自比率不超过 2/3。必须由同一候选在同一配置下达到。另报三个套件的分项和最差回退。QuickJS C 是实现参照，分母是当前 Oxide。
- 若只改进 k 个程序，其他不变，受益组几何平均比必须低至 (2/3)^(37/k)。只覆盖五个大程序时要求约 0.050，即使各省一半，全组也只省约 8.9%。空脚本的峰值是启动量级的参照，不能当作每个程序可逐项相减的固定部分。
- 单个工作负载的可加速时间占比为 f，局部提速 s，净新增成本占原总时间 b，则新旧时间比约为 1 − f + f/s + b。若局部吞吐翻倍且 b 为零，至少要覆盖 2/3 的时间。perf 的函数自身周期占比不能直接代入 f。只加速派发也不能拿走 run_at 里的算术、缓存命中和调用开销。
- 峰值要在同一时刻归因。记录解析、栈码、寄存器发布、首次执行、回收前后和退出时的驻留页、live、reserved、静态代码与缓冲。不同阶段峰值不能相加，动态代码可能已经计入堆，最后一次回收的 live 也不能和退出 reserved 直接算碎片。嵌入端另列多实例 PSS、私有脏页、首次调用、稳态吞吐、暂停和硬上限，镜像与源执行分开。

### 首轮验证顺序

1. **先修正统计，E01/E02 与 C01/D01/H01 共用。** [编号逻辑](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/bytecode/builder.rs#L246)把超过可填范围的字段操作放入共享的 ic255。[计数器](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/vm/ic.rs#L590)按槽累加，[报告](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/runtime.rs#L871)逐 PC 读取。构造一次调用，先做 255 次 `o.p`，再分别读一次 `o.hot`、`o.once`、`o.end`，后三条都显示共享的 3 次。保留每种操作的总计，溢出另按单元生命周期与 PC 计数或只标一个汇总桶，全局保留位同样处理。仅诊断构建增加负担。先用桶总数对账，再测大型函数重排和小型溢出表。没有逐 PC 证据时，无法从重复排名推断某个键值得特化。
2. **数值与调用，C01/C02/D01。** 建立只计数的入口、回边和成功路径轨迹，单列计划未适用、守卫失败、成功完成与普通帧。对 Richards、DeltaBlue、Mandelbrot、Navier-Stokes 按节省派发数和热代码尺寸筛一对指令。只允许单入口无中途副作用。检查中断 PC、抛错次序、逻辑调用次数、栈预算和重入。成功计划本身也会消耗周期，单独关闭计划的对照可验证净贡献。
3. **固定视图，I01/I02。** 先在 Mandreel 与 zlib 统计 kind、索引和可连续访问长度。单次按种类特化与直线段内复用检查分开。进入段前确认 owned、固定长度、未分离、索引算术无溢出，且无转换回调或安全点。任一失败回原始 PC。写完不可重放，别名按原顺序处理。用 typed-index 及变长、转移、共享和静态首写验证。
4. **编译峰值，A01/A02/B01/B02。** 倒序释放单个函数已在做。给 finish_parsing、lower_ops、lower_tree、publish 记当前和高水位，并分开记录操作、跨度、常量与源码。先独立试位置增量和源范围共享，再比较压紧 IR 与缩短树重叠期。用 Mandreel、PdfJS、TypeScript 和大量冷子函数测试，测原始执行 RSS 及编译专用代理。只降退出代码量时不能认定编译峰值下降。
5. **小程序，B03/B04。** 对空脚本、短程序和 AWFY 的同源不同入口分开看启动触页。优先减少同一启动路径散落的页和未触达函数反馈，和已有符号序、延迟内建、静态指令方案对照。对首次调用变慢和运行期增页设独立观察项。不能把换成预编译镜像的差值记入默认 CLI。
6. **分配源头，F01/F02/I07/J01/J02。** 在 Splay 先试容量拟合，再试不可变模板共享，不能把同一片槽位节省算两次。对 Storage、Havlak 和 Earley-Boyer 分析每次构造的预留。对 PdfJS 区分首次扁平化和重复原子命中。比较每单位工作分配量、退出占用与峰值 RSS，分清少造垃圾和降低活集。
7. **回收，G01/G02 与 H01–H04。** 先以现有全量追踪为参照。按页聚合与入队去重独立试验。分代先测分配年龄和跨代边，再构建只开屏障的版本，最后开启 minor。每次 minor 前用独立标记状态核对可达年轻对象，弱表做不动点，处理保活列表和终结队列，清掉弱缓存后才能复用索引。回收前后用压力模式比对，避免验证过程触发第二轮可观察终结。按[项目分代门槛](../planned.md#6-the-generational-collector-optional)判断。Splay 的 GC 时间占比要低于 15%，其总耗时至少减少 15%。八项 V8 v7 仍受 2% 指令上限约束，其余程序耗时须在 ±3% 内，并另过 Claim 检查。
8. **专项，K01、K04 与 L01。** 正则已有回溯日志去重和搜索预筛，先量每次写检查了多少日志，再考虑独立线性子集。集合用 map-churn、set-churn 和活迭代器校验。JSON 内建要测直接调用 API 的语料。AWFY Json 执行的是程序自己的解析器。

## 外部思路如何转到这里

- **Firefox WebAssembly** 的 [Baseline 栈表示](https://raw.githubusercontent.com/mozilla-firefox/firefox/main/js/src/wasm/WasmBCStk.h)适合参考常量延迟落位。Oxide 已有 Entry，机会在汇合和消除中间表示。结合[按编译成本设置热度](https://bugzilla.mozilla.org/show_bug.cgi?id=1911071)与 [Ion 大函数优化](https://spidermonkey.dev/blog/2024/10/16/75x-faster-optimizing-the-ion-compiler-backend.html)，将分层先做成受限解释计划。Wasm 验证得到的静态类型不能直接假定于 JS。
- **[QuickJS](https://bellard.org/quickjs/quickjs.html)** 的直接发射和压缩位置表比整体改写执行模型更易隔离验证。共享形状、整数索引键、双宽字符串已经存在。引用计数有及时回收优势，也会使目前可复制的 Value 在写入时付费。先测首写合并的日志成本和环回收频率。
- **V8、JSC、Hermes 与 SpiderMonkey JS** 提供四种互补思路。[反馈延迟分配](https://v8.dev/blog/v8-lite)、[指令与元数据分离](https://webkit.org/blog/9329/a-new-bytecode-format-for-javascriptcore/)、[窄化部分堆值](https://github.com/meta/hermes/blob/static_h/doc/VM.md)与 [CacheIR 的守卫分层](https://firefox-source-docs.mozilla.org/js/cacheir.html)。已用 u32 堆索引，直接照搬指针压缩没有同样的节省。
- **其他语言和系统** 提供不同的成本模型。用 [CPython](https://peps.python.org/pep-0659/) 的局部退化保护多态路径，用 [Go](https://go.dev/blog/greenteagc) 的页队列改善扫描局部性，用 [Luau](https://luau.org/performance/) 的只读捕获减少环境对象，用 [DuckDB](https://duckdb.org/docs/current/internals/vector) 的批次化思路缩短无回调数据通路。Erlang 的不可变假设不适用于 JS。
- **PL 研究** 先抽出可独立验证的部件。以 [Work Packets](https://2025.splashcon.org/details/OOPSLA/161/Work-Packets-A-New-Abstraction-for-GC-Software-Engineering-Optimization-and-Innova) 分组追踪，以 [Iso](https://pldi25.sigplan.org/details/pldi-2025-papers/36/Iso-Request-Private-Garbage-Collection) 的可见性思路评估请求隔离，以 [Weval](https://pldi25.sigplan.org/details/pldi-2025-papers/14/Partial-Evaluation-Whole-Program-Compilation) 和 [Deegen](https://2026.splashcon.org/details/oopsla-2026/46/Deegen-A-JIT-Capable-VM-Generator-for-Dynamic-Languages) 评估离线专门化。论文测得的倍数只对应原论文环境。下文每条引用表示思路来源或对照，具体迁移方案为研究建议。

## 验收与止损

以[执行原则](principles.md)、[基准流程](benchmarking.md)与 [AGENTS.md](../../AGENTS.md) 为准。引擎保持 safe Rust，core 与 regexp 保持 no_std + alloc。分配安全点之前补齐所有根，不能跨安全点持有堆记录借用。GC 弱索引复用、原子生命周期、poll、异常和可重入调用要单测。改变非移动契约、可执行内存或镜像格式的选项需独立评审。

- 首轮只变一个机制，用原分支、仅观测版、功能版区分开销。先验证目标资源确实下降，再看端到端。计数版只作解释。性能二进制由 bench.py build 从独立干净提交构建，固定 CPU、样本数及顺序，串行运行并留原始输出。
- 每项引擎改动均跑 Sweep。run_at 严格小于 16,384 字节，V8 v7 八项每项指令比至多 1.02。解释超过 1.02 的固定探针和指令变化超过 ±1% 的程序。另按区域加 compile、memory、scaling、两组 RegExp 或全套测试，执行语义差分、Test262、gc-stress 及适用的 register-stress。
- 时间结论先做同二进制 A/A，再以相同日程 A/B，8 次 abba-baab，用 paired 的 net-gain 或 noninferior。净收益门槛与 1.5× 目标分别报告。计数器和 Callgrind 仅解释工作量。内存用 memory 的 wait4 进程峰值，至少 3 轮，再对照同一候选的 37 项时间。
- 先冻结代表性外部脚本，至少包含短命 CLI、长寿 runtime、异步挂起和 WebAssembly。嵌入或镜像专用优化明确限定受益范围。若收益只来自改变工作量、跳过错误检查、转移到宿主内存或重复计算同一片段，则不计入总目标。


## 候选实验索引

P1 有本地信号或可以低成本验证关键假设，P2 依赖额外分布或原型，P3 涉及架构、产品约束或特定部署。风险按语义影响、回退难度和实现耦合分低、中、高。每条实验独立计量，相关或替代选项不累加。来源缩写链接到原文，末尾附适用边界。

- A · 编译峰值与前端。优先负载为 Mandreel、PdfJS、Code-Load。
- B · 代码存储与启动。优先负载为 空脚本、AWFY、Mandreel、嵌入端。
- C · 派发、数值与分层执行。优先负载为 Mandelbrot、Richards、Navier-Stokes、zlib。
- D · 函数、闭包与挂起帧。优先负载为 Richards、DeltaBlue、递归与 Promise。
- E · 属性、形状与内联缓存。优先负载为 TypeScript、PdfJS、Splay、动态删除。
- F · 对象布局、分配与碎片。优先负载为 Splay、Earley-Boyer、Storage、堆波动。
- G · 追踪、清扫与局部性。优先负载为 Splay、Havlak、长链、弱引用。
- H · 分代、屏障与回收策略。优先负载为 Splay、Havlak、Storage、长期嵌入。
- I · 数组、TypedArray 与缓冲区。优先负载为 Mandreel、zlib、Storage、Splay。
- J · 字符串、原子与数字文本。优先负载为 PdfJS、Splay、代码生成、短键。
- K · 正则与 JSON。优先负载为 v8-v7-regexp、octane-regexp、真实 JSON 文本。
- L · 集合、BigInt、宿主与部署。优先负载为 Map/Set 缩放、BigInt 探针、嵌入宿主。

### A · 编译峰值与前端

当前已经倒序消费 FunctionIr、复用 LowerScratch，仍先构造完整 FunctionTree，并跨阶段保留未链接函数树。对比总容量、同时存活的容量和最大单函数，防止把 shrink_to_fit 的归因读成泄漏。

从 [src/engine/compiler/lowering.rs · L260](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/src/engine/compiler/lowering.rs#L260)、[src/engine/compiler/model/ir/function.rs · L768](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/src/engine/compiler/model/ir/function.rs#L768)、[src/engine/compiler/register/mod.rs · L327](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/src/engine/compiler/register/mod.rs#L327)、[src/engine/compiler/lexer.rs · L661](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/src/engine/compiler/lexer.rs#L661) 入手。

| 编号 | 顺序与风险 | 实验与机制 | 验证与回退 | 依据 |
| --- | --- | --- | --- | --- |
| A01 | P1 · 中 | **压紧已解析函数体**。解析完成后将常见操作和 pc_site 分列，罕见载荷放旁表，只为有位置的操作编码偏移。 | 比较操作数、跨度表和旁表之和。遇到超大偏移切换宽格式，回放每个异常位置。 | [FF6][FF6] [Q][Q] |
| A02 | P1 · 高 | **跨阶段逐函数交接**。先求捕获、父布局与命名摘要，按依赖顺序把已解析体交给寄存器字节码生成阶段，及时释放栈码。 | 画同时存活的 IR 与栈码曲线。闭包中继、模块与失败回滚不等价就缩至普通脚本。 | [FF2][FF2] [Q][Q] |
| A03 | P2 · 中 | **融合栈深分析**。让栈码验证产出深度、汇合点、异常区域摘要，供 register 分析复用，保留最终字节码验证。 | Code-Load 计每条指令访问次数。不可达块、迭代器关闭或 catch 栈深分歧时保留双算。 | [FF2][FF2] [WT][WT] |
| A04 | P2 · 中 | **稀疏化大函数的控制流信息**。按块存变化的深度与区域，顺序段用增量。仅大且稀疏的集合用非零字表。 | 扫宽窄函数，比较每 PC 字节与随机查找。256 寄存器集合优先保留四个 u64。 | [FF6][FF6] |
| A05 | P2 · 高 | **简单函数直接到寄存器**。无捕获、无异常区的已解析基本块通过符号栈直接产出 Insn，复杂函数走原通路。 | 同一输入双编译对照 CFG、求值顺序和位置。前端分叉维护成本过高则撤。 | [Q][Q] [FF1][FF1] |
| A06 | P2 · 低 | **顺序区间与补丁归并**。对新增活跃区间或跳转补丁先追加，检查单调性，仅乱序时排序，再线性合并。 | 构造大量跳转和嵌套块，观察增长斜率。已线性路径不加排序。 | [FF6][FF6] |
| A07 | P2 · 中 | **词法分块跳过普通字节**。在长注释、未转义 ASCII 字符串里按字查找引号、反斜杠、换行和高位，保留标量尾巴。 | Code-Load 与多语言源码测字节吞吐。CRLF、孤立代理、模板换行位置必须一致。 | [SI][SI] |
| A08 | P2 · 中 | **延后标识符实体化**。无转义名字先用源范围和哈希查找，只在新建或脱离源时转成持有对象。 | 统计重复拼写分配。转义等价、私有名和源载体恢复失败即回退。 | [TS][TS] [Q][Q] |
| A09 | P3 · 高 | **预解析冷子函数**。建立词法作用域和早期错误摘要，保存源范围，在首次执行前完整编译。 | 测未调函数比例、首调尾延迟和重解析字节。严格模式早期错误不能延迟。 | [V9][V9] |
| A10 | P3 · 中 | **重复编译模板缓存**。仅缓存与 realm 无关的不可变产物，键含完整源、语法目标和选项，按字节淘汰。 | 重复 eval 与全新输入分测，验证每次函数身份、导入环境和源位置。无复用就关闭。 | [H1][H1] [V6][V6] |

### B · 代码存储与启动

位置表每项三个 u32，函数源码按范围复制。现有符号排序、静态指令直读、只读缓冲和可选内建延迟创建都应保留为对照。分别测文件页、匿名页、镜像字节和首次调用。

从 [core/src/bytecode/mod.rs · L210](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/bytecode/mod.rs#L210)、[src/engine/compiler/lowering.rs · L1497](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/src/engine/compiler/lowering.rs#L1497)、[core/src/heap/code.rs · L45](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/heap/code.rs#L45)、[core/src/bytecode/static_code.rs](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/bytecode/static_code.rs)、[apps/cli/qjs.order](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/apps/cli/qjs.order) 入手。

| 编号 | 顺序与风险 | 实验与机制 | 验证与回退 | 依据 |
| --- | --- | --- | --- | --- |
| B01 | P1 · 中 | **带检查点的差分位置表**。每 32 或 64 项保留绝对 PC、行列和流偏移，其间写变长 PC 差与有符号行列差。 | 对每个 PC 比较 position()，含回跳及同一行倒退。计解码尾延迟和检查点字节。 | [Q][Q] [J1][J1] |
| B02 | P1 · 中 | **共享源文本与小切片脱离**。脚本用不可变字节块加 start/end，长寿小闭包在留住大源时复制自身。 | 比较整树和只留一个闭包的 retained bytes。逐字节检查 toString、匿名命名和代理码元。 | [TS][TS] [V9][V9] |
| B03 | P1 · 低 | **按冷启动触页重排**。在现有 qjs.order 上区分空脚本、初始化、编译、热执行轨迹，按共同触页聚类，再拆冷错误路径。 | 清页后记映射、缺页和 RSS，复查 layout 及稳态周期。单机布局红利不可外推。 | [BO][BO] |
| B04 | P2 · 中 | **冷单元延迟分配反馈**。沿用新主线镜像的思路到源码编译路径，保留站点编号，在首次入帧时分配该单元的 IC 范围，稀有单元可先走无缓存入口。 | Mandreel 比较已执行单元与预留项。新增分配须能在发布帧前正确扎根、处理 OOM。 | [V6][V6] [J1][J1] |
| B05 | P2 · 中 | **只读镜像共享常量描述**。将重复字符串片段、不可变数值池和键描述放在只读页，实例仅保存解析后索引。 | 多 runtime 对比 PSS、私有脏页和加载时间。禁止跨堆共享 StringId。 | [H1][H1] [WT][WT] |
| B06 | P2 · 中 | **冷字节码窄编码**。仅离线冷函数尝试短立即数、局部与相对短跳转，首次升温展开到原 8 字节 Insn。 | 算净节省含双份代码和跳转目录。单独报告 XIP 被破坏时的代价。 | [QO][QO] [J1][J1] |
| B07 | P2 · 中 | **按需实例化字节码记录**。先保存子树的不可变模板，只在首次创建对应闭包时建立该子函数常量范围与子表。 | 统计从未建闭包的单元。原子归属、静态常量可达性和 OOM 顺序必须明确。 | [V6][V6] [H1][H1] |
| B08 | P3 · 高 | **可重建代码的老化**。只对显式允许重编译的缓存条目记最后使用代，先回收专用块，再考虑基础代码。 | 长寿 REPL 测峰谷和重编译尾延迟。活动帧、挂起帧、模块以及宿主持有代码不可驱逐。 | [V6][V6] |
| B09 | P3 · 高 | **共享只读初始 realm 描述**。在现有延迟方法表之上冻结原型布局和描述符，首次修改时创建实例侧覆盖表。 | 多实例复用测私有字节。枚举次序、对象身份和 prototype 改写必须实例隔离。 | [J1][J1] [H1][H1] |
| B10 | P3 · 中 | **离线部署按能力裁剪**。仅对显式声明能力的 qjs-rt 镜像按可达内建族裁剪，动态名称无法证明时保留对应族。 | 比镜像包大小与首次触页，重放反射和动态调用。完整 CLI 保持原有 API。 | [Q][Q] [H1][H1] |

### C · 派发、数值与分层执行

先记录相邻 opcode 的动态频次、进入分支、失配原因和净少派发数。已有比较跳转、立即数形式、IncGetElem 和算术快路。run_at 的周期样本还包含内联算术、访存和检查。

从 [core/src/vm/interp.rs · L2153](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/vm/interp.rs#L2153)、[core/src/bytecode/opcode.rs](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/bytecode/opcode.rs)、[core/src/bytecode/validate.rs](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/bytecode/validate.rs)、[src/engine/compiler/register/mod.rs · L616](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/src/engine/compiler/register/mod.rs#L616) 入手。

| 编号 | 顺序与风险 | 实验与机制 | 验证与回退 | 依据 |
| --- | --- | --- | --- | --- |
| C01 | P1 · 中 | **高频指令对融合**。以省掉的动态派发数除以新增热代码字节排序，只试一组未覆盖的算术加消费指令。 | 拒绝跳入第二条、跨 handler 或重复副作用。失败回原 PC，比较周期及循环体尺寸。 | [PY][PY] [PU][PU] |
| C02 | P1 · 中 | **热循环短块特化**。入口与回边消耗预算，扣除构建成本后，给高频直线数值段生成独立执行计划。 | 先影子统计稳定类型与可跳过派发。若代码体积、失配和重建成本吃掉收益则停。 | [FF3][FF3] [FF4][FF4] [FF5][FF5] [V2][V2] |
| C03 | P2 · 中 | **无改码 quickening**。每个热门算术点用饱和计数在通用、Int32 和 f64 模板间切换，失配增加冷却期。 | 混合类型翻转测抖动。静态只读指令不改，侧表成本需小于节省。 | [PY][PY] [J1][J1] |
| C04 | P2 · 中 | **块内去除重复类型守卫**。短块入口一次证明输入为数字，值被重定义或遇可重入点时终止推断。 | 记录每次入口摊掉的标签检查。溢出、NaN、负零和 ToPrimitive 路径逐项差分。 | [V2][V2] [FF7][FF7] |
| C05 | P2 · 中 | **延迟内部数值规范化**。在已证明只消费 double 的短表达式链中保留 f64，到存槽、分支或需要整数时恢复表示。 | 比较装箱和类型分支。除零、整数边界、负零及位运算转换须一致。 | [V2][V2] |
| C06 | P2 · 中 | **汇合边并行拷贝**。为符号栈等价的后继沿用寄存器布局，其余边放置最少拷贝，用单个临时拆环。 | 看动态 Mov 数与 spill 量。异常边、迭代器和调用窗口被覆盖时放弃。 | [FF1][FF1] [FF6][FF6] |
| C07 | P2 · 中 | **基本块顺序与条件反转**。按实测热边排列 fall-through，保持回边轮询与原始源位置的显式映射。 | 看分支失误、额外跳转和指令缓存。不能因重新排列改变中断次数。 | [BO][BO] |
| C08 | P3 · 高 | **去优化恢复表**。为可回退的专用块记录逐守卫 PC、已提交值和活跃寄存器映射，按出口恢复。 | 强制每个出口失败，用副作用日志与解释器对照。映射大于代码收益则缩短块。 | [VB][VB] [V1][V1] |
| C09 | P3 · 高 | **离线解释器部分求值**。让 qjsc 对固定控制流生成安全 Rust 或优化后字节码，动态访问仍调用已有通用语义。 | 对同一脚本比编译预算、包体和交叉点。单独列部署结果，不纳入默认 CLI 比率。 | [WE][WE] [PU][PU] |
| C10 | P3 · 高 | **单一规格生成模板**。从一份操作数、异常和副作用描述生成基础与融合处理器、校验表和模板补丁。只拼合法字节码。 | 穷举模板输入回放，测生成代码体积。原生模板执行需另议平台约束。 | [DE][DE] [CP][CP] |

### D · 函数、闭包与挂起帧

调用窗口已经与参数重叠，静态短函数已有 8 字节完成计划。优化前区分计划成功、守卫失败和普通压帧，不能把成功路径的全部样本当成浪费。

从 [core/src/vm/interp/call_plan.rs · L11](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/vm/interp/call_plan.rs#L11)、[core/src/bytecode/call_plan.rs · L106](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/bytecode/call_plan.rs#L106)、[core/src/vm/interp.rs · L107](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/vm/interp.rs#L107)、[core/src/vm/suspend.rs](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/vm/suspend.rs)、[core/src/vm/iter.rs](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/vm/iter.rs) 入手。

| 编号 | 顺序与风险 | 实验与机制 | 验证与回退 | 依据 |
| --- | --- | --- | --- | --- |
| D01 | P1 · 中 | **按失败原因退避调用计划**。对稳定失败的计划按调用点暂退到普通帧，冷却后偶尔重试。将计划自身成本与省掉的帧比较。 | 统计成功率及成功与失败的指令数，覆盖替换方法、代理和原型变化。全成功时不加热路径负担。 | [PY][PY] [FF4][FF4] |
| D02 | P2 · 中 | **同构调用守卫合并**。连续只读委托共享接收者与容量检查，保留每层方法实际值验证、逻辑栈深和 poll 预算。 | DeltaBlue 逐层替换函数与触发中断，要求一次写前全部守卫完成。 | [FF7][FF7] [V1][V1] |
| D03 | P2 · 中 | **内建调用按身份直达**。对稳定的 Math 或字符串方法检查当前函数身份和原始参数类型，直达无分配内建。 | 测包装与反复替换，不能略过 getter、参数求值或方法读取。 | [LU][LU] [J2][J2] |
| D04 | P2 · 中 | **按活跃区段初始化帧**。对必定先写后读的寄存器延迟清空，先确保 GC 不会将陈旧索引当作根。 | 只在有根图或等价清理时启用。对比清零字节，交替异常返回、重入与强制 GC。 | [V1][V1] [WT][WT] |
| D05 | P2 · 中 | **不可变捕获按值**。证明初始化已完成且再无写入的绑定，闭包创建时复制 Value，避免单槽 Scope。 | 统计每闭包少建的对象。TDZ、模块活绑定、共享可变捕获和循环绑定保留单元格。 | [LU][LU] [PE][PE] |
| D06 | P2 · 高 | **同寿命捕获合并环境**。仅将被同一组闭包引用的多个可变绑定合并为一个带槽环境，按索引共享。 | 检查保留大对象的反例、闭包写入可见性和每次迭代独立环境。 | [LU][LU] |
| D07 | P2 · 中 | **挂起帧稀疏保存**。按 yield 或 await 的正常、throw、return 后继活跃集取并集，只复制必要寄存器。 | 测每次挂起字节含掩码。finally、yield*、额外实参及拒绝恢复全部差分。 | [WT][WT] [V1][V1] |
| D08 | P2 · 低 | **迭代协议守卫缓存**。缓存原生数组迭代器与 next 身份的失效条件，减少每次启动的两次查找，仍逐步读取长度。 | 统计 pristine 启动密度。覆盖自定义迭代、替换 next、空洞及 IteratorClose。 | [J2][J2] |
| D09 | P3 · 高 | **虚拟化临时记录**。仅对无逃逸、无调用的短块把临时对象字段保留在寄存器。遇身份观察前按原顺序实体化。 | 检查 OOM 可观察性、别名、异常、WeakRef 与容量记账，无法还原则禁用。 | [V2][V2] [VB][VB] |
| D10 | P3 · 中 | **作业队列分批取出**。同一宿主检查点内先消费连续已就绪作业，保留每个作业独立的根区与完成状态。 | 测海量短 Promise。队列尾追加、拒绝跟踪、WeakRef 保活截止和宿主检查点一项都不能合并。 | [WP][WP] [DA][DA] |

### E · 属性、形状与内联缓存

Get 与 Set 共用每函数 255 个可填字段站点，溢出混入同一保留计数。已有四形状行、最近命中提升和 4096 项直接映射读缓存。先做逐 PC 诊断，再决定改哪层。

从 [core/src/bytecode/builder.rs · L246](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/bytecode/builder.rs#L246)、[core/src/runtime.rs · L871](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/runtime.rs#L871)、[core/src/vm/ic.rs · L417](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/vm/ic.rs#L417)、[core/src/vm/property.rs · L291](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/vm/property.rs#L291)、[core/src/shape.rs · L499](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/shape.rs#L499) 入手。

| 编号 | 顺序与风险 | 实验与机制 | 验证与回退 | 依据 |
| --- | --- | --- | --- | --- |
| E01 | P1 · 中 | **重分配稀缺站点**。保持 c 宽度，优先分给循环内、调用前或离线高频位点，每次分配固定且可重放。 | 先按 PC 区分溢出和真实失配。更新编号验证、镜像与反汇编契约，检查冷位点损失。 | [FF4][FF4] [J1][J1] |
| E02 | P1 · 中 | **溢出点稀疏扩展**。仅 c 为 255 时按单元与 PC 查有上限的侧表，热后才插入，GC 时按现有弱引用规则修剪。 | 与重排方案互斥起测。TypeScript 看每 KiB 额外命中，普通位点若变慢则撤。 | [FF7][FF7] [V6][V6] |
| E03 | P2 · 中 | **字典属性带版本缓存**。为字典结构增加代号并缓存条目位置，命中重读实际值，删除、重排和属性重配时失效。 | 区分 dictionary、accessor、proxy 失配。代号回绕要清缓存，不能缓存 getter 返回值。 | [V5][V5] [J2][J2] |
| E04 | P2 · 中 | **负查找缓存**。缓存确定缺失的键，守卫接收者形状和整条原型有效性，跳过重复链查找。 | 动态新增继承属性、不可缓存原型与代理全部验证，测负查找占比和失效风暴。 | [FF7][FF7] [J2][J2] |
| E05 | P2 · 中 | **相同访问计划合并**。多种形状指向同一槽和同一守卫时只存形状集合与一份计划，避免重复行提升。 | Splay 记录多态提升写流量，原型持有者或有效单元不同则分开。 | [FF7][FF7] |
| E06 | P2 · 低 | **两路组相联大缓存**。与主线默认和紧凑模式各自等字节对照，把直接映射读表改为两路，按取样冲突和命中间隔决定替换。 | 先离线回放形状键流。额外探测或弱清理成本超过冲突节省就放弃。 | [SW][SW] |
| E07 | P2 · 中 | **末属性删除转移**。可配置末尾数据属性可退回父形状，清除值槽并使相关原型依赖失效。 | 比较 delete 后重加及枚举顺序，非末位、稀疏或访问器走原字典路径。 | [J3][J3] |
| E08 | P2 · 中 | **共享大形状查找前缀**。仅当多个宽兄弟形状都形成 lookup 表，建共享前缀表与很短的尾部增量。 | 记录实际建表数和字节，链长上限后切完整表。保留现有新增属性免建表路径。 | [V5][V5] |
| E09 | P3 · 中 | **分键失效全局绑定**。在全局插入频繁且多数读互不相关时，额外按键族记代号，回绕统一清理。 | 对未命中来源分类。若全局已接近全命中，额外状态通常没有价值。 | [J2][J2] |
| E10 | P3 · 中 | **访问器调用缓存**。只缓存查找步骤和 getter 所在槽，现场读函数并以原 receiver 调用。 | 计访问器占比，覆盖 getter 自改写、抛错和重入。调用前重新建立活跃根。 | [FF7][FF7] [V1][V1] |

### F · 对象布局、分配与碎片

对象头为 20 字节，Value 为 8 字节，引用载荷已经是 32 位索引。值堆已有 2 的幂和 3×2 的幂两类容量、分裂与合并。用请求长度直方图和驻留页交叉判断浪费。

从 [core/src/heap/arena.rs · L50](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/heap/arena.rs#L50)、[core/src/heap/values.rs · L183](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/heap/values.rs#L183)、[core/src/heap/object.rs](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/heap/object.rs)、[core/src/heap/mod.rs · L582](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/heap/mod.rs#L582)、[core/src/value.rs](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/value.rs) 入手。

| 编号 | 顺序与风险 | 实验与机制 | 验证与回退 | 依据 |
| --- | --- | --- | --- | --- |
| F01 | P1 · 中 | **十槽等高频容量补点**。先离线用长度直方图拟合少数新容量，十元素常量数组由 12 槽试降至 10 槽。 | 每个匹配数组最多少 16 字节槽位。重放增长、空闲链与拆分，防止碎片吞掉收益。 | [MI][MI] |
| F02 | P1 · 中 | **按构造点学习槽数**。以稳定构造后的槽数分布降低默认最小预留，少字段站点也能缩小，震荡时回原策略。 | Havlak 与空对象测每对象浪费和首次扩容次数。守住原型、构造返回其他对象和 OOM。 | [V5][V5] |
| F03 | P2 · 低 | **按 arena 独立调节增长**。用最近几轮末尾浪费和增长次数，在默认与 compact 步长之间做滞回选择。 | 回放增长和 churn，容量预检与实际步长必须共用一函数。看 RSS、缺页、复制字节。 | [MI][MI] [MB][MB] |
| F04 | P2 · 中 | **非空大小类位图**。维护非空 class 的汇总字，按位查找下一可分裂类，并保留长空闲段优先策略。 | 只在 class 搜索确实热时启用。分配、释放及 sweep 后验证位图与空闲链一致。 | [IM][IM] |
| F05 | P2 · 高 | **页内顺序分配与整页归还**。用稳定逻辑索引映射到固定页，页内 bump，空页释放，按最低可用页复用。 | 对标单 Vec。逐次访问多一次间接寻址，跨页范围另管，ID 复用顺序必须可重放。 | [MI][MI] [IM][IM] |
| F06 | P2 · 高 | **共享全空对象布局**。原型信息仍在 shape。只在实际具有元素或特殊载荷时分配冷字段，比较 16 字节头与侧表。 | 理想每对象省 4 字节，需扣掉侧表容量。若 Array 与 Scope 访问损失过高则停。 | [V5][V5] [H2][H2] |
| F07 | P2 · 高 | **窄化同质槽段**。先只对长整数或对象 ID 段用 u32 存储，种类与空洞信息另存，写入其他值时整体拓宽。 | 比较宽化次数、元数据和 GC 解码。寄存器保留 64 位，禁止截断任意 f64。 | [H2][H2] [V4][V4] |
| F08 | P2 · 中 | **批量预留对象与槽**。为已证明固定布局的纯内部批次一次计算 Need，预留后逐个可见化，分配仍逐笔记账。 | 检查 cap、stress 和最终化时点。含用户回调、可观察失败或根不全时拆回单步。 | [DA][DA] [MI][MI] |
| F09 | P3 · 高 | **值段单独重排**。只迁移由可枚举唯一 owner 持有的槽段，GC 安全点更新 start，ObjectId 不变。 | 先审计所有 Range 和缓存偏移。现有范围不移契约若不可修改就搁置，峰值需含迁移副本。 | [IM][IM] |
| F10 | P3 · 中 | **短记录按热字段分列**。对经常只看 kind、flags、shape 的路径建紧凑热列，冷列按 ID 并排索引。 | 与缩头方案单独对照，量同一访问读取的缓存行、边界检查与 sweeper 带宽。 | [DA][DA] [HC][HC] |

### G · 追踪、清扫与局部性

当前由显式 Value 栈出栈时标记，按 shape、槽、元素与 payload 扫描。WeakMap 已有按 key 等待表。不能省略弱处理、有效单元、缓存清理和空闲段所有权检查。

从 [core/src/heap/gc.rs · L502](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/heap/gc.rs#L502)、[core/src/heap/gc.rs · L593](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/heap/gc.rs#L593)、[core/src/heap/gc.rs · L901](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/heap/gc.rs#L901)、[core/src/heap/values.rs · L420](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/heap/values.rs#L420)、[core/src/vm/ic.rs · L642](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/vm/ic.rs#L642) 入手。

| 编号 | 顺序与风险 | 实验与机制 | 验证与回退 | 依据 |
| --- | --- | --- | --- | --- |
| G01 | P1 · 中 | **入队时去重**。常见对象发现时 test-and-set，首次加入扫描队列。把已标记和已扫描语义显式区分。 | 先量重复入栈比例和栈峰值。标记键时必须同步释放等待的 ephemeron 值。 | [GO][GO] |
| G02 | P1 · 中 | **按页聚合标记**。对象逻辑页维护 seen、scanned 和 queued，FIFO 出队取差集；稀疏链回到普通栈。 | 按 64、256、1024 个头试验，记录每页有效位、重入队与缓存未命中。对照逐对象栈。 | [GO][GO] [WP][WP] |
| G03 | P2 · 中 | **区分无引用元素**。写入持续维持保守的 mayContainRefs 信息，确定纯数字或空洞的段不再逐值检查。 | 统计跳过槽数。所有批拷贝、截断、拓宽和慢写均须覆盖，未知一律扫描。 | [V3][V3] |
| G04 | P2 · 中 | **只扫描已用前缀**。普通对象用 shape 已用宽度，数组用经过证明的元素上界。容量尾部维持 EMPTY 不变量。 | 先用全扫描验证上界，字典洞、访问器双槽及普通数字键不使用数组长度。 | [V5][V5] |
| G05 | P2 · 中 | **同类追踪批处理**。分别积攒对象、字符串、代码记录索引，批满调用单态扫描内核，尾批标记到固定点。 | 看 tag 分支和批次队列峰值。不同类型链互指时必须排空所有队列。 | [WP][WP] |
| G06 | P2 · 低 | **空白缓存段免修剪**。为 IC 块保留可能已填标记，仅检查含弱引用的块，动态区释放时清摘要。 | Mandreel 测 prune 访问字节。所有行、大表与键原子必须在索引复用前清理。 | [V6][V6] |
| G07 | P2 · 中 | **值堆增量维护空段**。只把本轮改变的页合入空闲索引，保留跨页首尾相邻信息，脏页太多时全重建。 | 比较 finish_sweep 读写字节，使用 verify 检查重叠、漏段、尾部归还与确定性。 | [IM][IM] |
| G08 | P2 · 中 | **稀疏清标记**。只记录本轮首次非零的标记字或页，下一轮只清这些字，密集时退回整段清零。 | 测脏字比例与日志开销。与 sticky marks 共享位前需区分 minor 和 major。 | [GO][GO] |
| G09 | P3 · 高 | **分片延后清扫**。弱引用和逻辑死亡先全部结算，后续按分配请求处理待清页，保留清扫债务上限。 | 对象析构、外部资源和堆上限必须及时结算。测最慢分配，不能只看 GC 暂停。 | [H3][H3] [WP][WP] |
| G10 | P3 · 高 | **精确寄存器根图**。在可分配 PC 记录可能活跃的堆值，异常、调用方、native 扩展窗口及额外实参合并。 | 先影子比对全窗口并定位 retained 子图。遗漏一个路径即关，扣掉根图内存。 | [WT][WT] [V1][V1] |

### H · 分代、屏障与回收策略

仓库已提出非移动 sticky marks。应先用相同分配序列测存活曲线，再分别量写屏障税和年轻代收益。普通 GC 默认最小 1 MiB、增长 2，大缓冲不参与倍增。

从 [docs/planned.md · L174](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/docs/planned.md#L174)、[core/src/heap/gc.rs · L411](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/heap/gc.rs#L411)、[core/src/heap/mod.rs · L676](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/heap/mod.rs#L676)、[core/src/heap/table.rs](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/heap/table.rs)、[core/src/vm/ic.rs · L195](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/vm/ic.rs#L195) 入手。

| 编号 | 顺序与风险 | 实验与机制 | 验证与回退 | 依据 |
| --- | --- | --- | --- | --- |
| H01 | P1 · 中 | **按分配点估算存活曲线**。诊断构建给抽样记录加分配序号、站点和大小。全回收时统计活过的分配字节区间及老到新边。 | 按字节和对象数分别统计。全回收之间的死亡时间是区间估计，需要多阈值验证。 | [IS][IS] [ST][ST] |
| H02 | P2 · 中 | **只开屏障的对照**。先仍执行全回收，所有强写经过可审计原语，老对象首次产生年轻引用时记一次。 | 统计每百万次写的屏障成本。内联 SetField、SetElem、cell、字典、内建批写及内部槽都须纳入。 | [ST][ST] [RC][RC] |
| H03 | P2 · 高 | **非移动年轻代**。全回收后保留老标记，用分配日志枚举年轻对象，minor 只追年轻图与记忆集，再晋升存活者。 | 全追踪影子校验、弱表和回绕测试通过后用 docs/planned.md §6 门槛。老代垃圾滞留过多即缩周期。 | [ST][ST] [ER][ER] |
| H04 | P2 · 高 | **大数组脏卡与小对象记忆集**。小对象按 owner 去重，长元素按卡标脏。值堆内存可复用，卡要绑定当前 owner 或迁移时重建。 | 对比随机写和连续写，每次 minor 记录重复扫描槽与屏障税。 | [V8][V8] [ST][ST] |
| H05 | P2 · 中 | **按存活率调节 minor 预算**。在安全点按复制或扫描成本、存活率和晋升速度分段调节，设上限与滞回。 | 防止老代突增与提前晋升。固定阈值作对照，取吞吐、累计暂停及峰值三维结果。 | [RC][RC] [MB][MB] |
| H06 | P2 · 中 | **平方根余量策略**。从分配速率、全追踪吞吐和 live 估算额外空间，在多实例总预算内夹紧，先离线回放。 | 保留缓冲剔除、碎片修正与硬 cap。小堆、单堆与阶段突变要分开报告。 | [MB][MB] |
| H07 | P3 · 中 | **宿主内存压力提示**。仅在回收边界消费宿主提供的压力等级与 I/O 成本，给堆与可丢弃缓存分配预算。 | 用固定总 RAM 的多实例测试，比较换页与抖动。无宿主信号时维持默认。 | [FL][FL] |
| H08 | P3 · 高 | **请求私有分配区**。为短 eval 追踪逃逸到全局、宿主句柄、任务和模块的引用。仅已隔离且无逃逸的区域整体回收。 | 长寿 REPL 与独立请求分别测。逃逸频繁或可达性难以证明时使用已有 transient。 | [IS][IS] [ER][ER] |
| H09 | P3 · 高 | **首写合并与延迟减计数**。只在选定长寿槽记录周期初值与末值，离线估算少做的增减次数，环由完整追踪验证。 | 把日志、溢出、弱边和栈根加入成本。无回收优势就保留纯追踪。 | [Q][Q] [RC][RC] |
| H10 | P3 · 高 | **宿主持有根压缩**。仅为重复引用同一对象的外部持有者合并计数，计数非零者进入根列表，内部环仍追踪。 | 比较重复导出比率与宿主释放开销，防索引复用及溢出。并发协调不引入核心。 | [PT][PT] |

### I · 数组、TypedArray 与缓冲区

typed::fast_get 与 fast_set 已经存在，仍需由视图追到缓冲记录、验证状态，再按种类选择读写。共享、可伸缩和只读静态缓冲语义不同。任何缓存都不得跨分配保存借用。

从 [core/src/vm/typed.rs · L306](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/vm/typed.rs#L306)、[core/src/heap/buffer.rs · L182](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/heap/buffer.rs#L182)、[core/src/builtins/array.rs · L302](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/builtins/array.rs#L302)、[core/src/builtins/typed_array.rs](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/builtins/typed_array.rs)、[core/src/heap/mod.rs · L725](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/heap/mod.rs#L725) 入手。

| 编号 | 顺序与风险 | 实验与机制 | 验证与回退 | 依据 |
| --- | --- | --- | --- | --- |
| I01 | P1 · 中 | **固定视图按种类特化**。先按读写种类和失败原因采样，对最常见的 owned 固定视图生成窄 kernel，保留即时 detached 与越界检查。 | 比较每次访问的记录读取数和周期。共享、BigInt、可伸缩及首次写时复制仍走原路径。 | [V2][V2] [V3][V3] |
| I02 | P1 · 中 | **同视图相邻访问共用检查**。只在不可分配、无回调的直线段短借用同一字节切片，检查最小最大下标与算术溢出。 | 逐项保留别名读写顺序。失配在第一次可见写之前退出，不能在部分写后重放。 | [DA][DA] [FF7][FF7] |
| I03 | P2 · 高 | **视图到存储的索引捷径**。为高频视图保存已验证的存储索引及失效代号，减少二次追踪，不缓存裸地址。 | 所有 detach、resize、转移、静态转私有和回收复用要撤销。与短借用方案单独比较。 | [J2][J2] |
| I04 | P2 · 低 | **数组长度整数快路**。Array 单数值参数若已是非负 Int32，直接用长度，其他保留完整 ToUint32 与 RangeError 检查。 | Storage 测构造指令数，覆盖负数、-0、小数、超界、单元素与派生原型。 | [LU][LU] |
| I05 | P2 · 中 | **密集数组批量填充**。参数转换完再确认区间全是普通自有可写元素，直接填充切片并统一报告脏卡。 | fill 的代理、继承 setter、不可扩展和转换期改长全走慢路。看长短区间交叉点。 | [DA][DA] [V3][V3] |
| I06 | P2 · 中 | **整段复制 dense slice**。在已有 plain 分支上，若源区间物理存在且目标已分配，按块复制值和 EMPTY，覆盖不足部分单走。 | 数组结果必须独立，继承索引和变长处理与基准一致。观察复制字节及短数组回退点。 | [DA][DA] [V3][V3] |
| I07 | P2 · 高 | **常量数组写时复制**。NewArrayK 初始共享不可变常量段，每次创建仍有新数组身份。首写、改长、定义或删除时脱离。 | Splay 统计从未写入比例与脱离峰值。常量源必须强可达，OOM 后原对象保持有效。 | [DA][DA] [H1][H1] |
| I08 | P2 · 中 | **紧密度状态机**。给无洞数组维护保守的连续前缀，读取前缀时跳过 hole 判断，截断与删除立即缩短证明范围。 | 测维护成本，稀疏索引、原型索引和填洞后恢复分别覆盖。 | [V3][V3] |
| I09 | P3 · 高 | **分段稀疏索引**。稀疏但属性默认的索引按高位分页，每页用位图和紧凑值。复杂描述符继续用现有路径。 | 测跨页访问及删长倒序、最大索引、不可配置属性与整数枚举。 | [IM][IM] [V3][V3] |
| I10 | P3 · 中 | **长 TypedArray 批转换**。对无回调用途按源和目标种类选择整段转换，重叠时按规范快照或定向复制。 | 对比相同及不同视图、Float16、NaN 位、clamped 半偶舍入。共享内存保留原子语义。 | [DA][DA] |

### J · 字符串、原子与数字文本

已有 Latin-1 与 UTF-16 规范表示、延迟哈希、rope 和 ConcatN。先量扁平化、相等比较以及原子化的字节来源。数组索引已能以内联 PropertyKey 表示。

从 [core/src/heap/mod.rs · L1209](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/heap/mod.rs#L1209)、[core/src/heap/string.rs · L124](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/heap/string.rs#L124)、[core/src/heap/atom.rs](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/heap/atom.rs)、[core/src/vm/number.rs · L41](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/vm/number.rs#L41)、[core/src/builtins/string.rs](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/builtins/string.rs) 入手。

| 编号 | 顺序与风险 | 实验与机制 | 验证与回退 | 依据 |
| --- | --- | --- | --- | --- |
| J01 | P1 · 中 | **按块遍历 rope**。对哈希、相等、前缀查找等单次顺序消费者遍历叶片，不强制构造平串，深度或复用过高再摊平。 | PdfJS 记扁平化字节、保留子串和迭代栈峰值。按 UTF-16 码元跨叶处理。 | [TS][TS] [DA][DA] |
| J02 | P1 · 中 | **借用键探测原子表**。把 intern_latin1 的先查后建扩至 intern_string 和 intern_units，消去命中前的 clone 或转换。 | 分调用入口记录命中前复制量。若某入口已借用则跳过，跨分配前确保源可达。 | [SW][SW] [PE][PE] |
| J03 | P2 · 中 | **短串内联**。在不增大 StringRecord 的前提下，把一小段 Latin-1 或 UTF-16 放在现有变体的空余载荷中。 | 以长度直方图确定界线，统计额外分支与外部 malloc 数。长串和原子不得普遍增肥。 | [H2][H2] |
| J04 | P2 · 中 | **常量片段拼接模板**。对重复的前后缀预计算宽度和总长，只在所有操作数为已知字符串后一次分配写入。 | 与已有 ConcatN 对照，Splay 测重复叶字符串。必须保留 ToPrimitive 顺序及异常。 | [Q][Q] [DA][DA] |
| J05 | P2 · 中 | **重复结果弱驻留**。用有上限的近期表保存长且反复出现的字符串，用哈希、长度及内容全等确认，GC 前清除死项。 | 按命中节约的净字节评估，随机唯一串关闭。不能把任意用户文本永久 pin。 | [SW][SW] |
| J06 | P2 · 中 | **按重量限制 rope 深度**。当一侧过重或深度超阈值，合并小叶或局部重平衡，避免长链遍历与重复复制。 | 比较尾追加、交替拼接和频繁索引。跟踪新建节点数、扁平化次数及额外内存。 | [DA][DA] |
| J07 | P2 · 中 | **小切片复制阈值**。大子串共享只读叶片，小子串若会钉住巨型母串则复制。按保留字节而非长度单独决策。 | 切高低代理与可降 Latin-1 的子串，验证规范化、哈希与生命周期。 | [TS][TS] |
| J08 | P2 · 中 | **十进制最短格式化**。在整数快路之后试安全 Rust 的 Dragonbox 类最短表示，单独实现 ECMAScript 指数布局。 | 与现有 radix 和 QuickJS 基准做边界差分，尤其 ties-to-even、负零和极小数。 | [V7][V7] |
| J09 | P2 · 低 | **分块查找与双路匹配**。短 needle 用按字筛首尾，超长或高度重复输入改用 Two-Way 子串查找，避免反复比较前缀。 | 分别测 Latin-1、混宽与长重复。空串、起始位置与未配对代理按码元处理。 | [TW][TW] |
| J10 | P3 · 高 | **宿主只读文本直借**。主线已能借用永久 Latin-1。扩到静态 UTF-16 片段和有受控 owner 的外部文本，先证明生命周期。 | 测大文本桥接复制和实际 RSS。外部字节单独计费，防止只把内存移出账本。 | [TS][TS] [H1][H1] |

### K · 正则与 JSON

已有 Latin-1 匹配、必需字面量分析、ASCII 位图、重复融合和 scratch 复用。AWFY Json 自带 JS 解析器，内建 JSON 的收益要另测真实 API。

从 [regexp/src/executor.rs · L247](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/regexp/src/executor.rs#L247)、[regexp/src/executor.rs · L1095](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/regexp/src/executor.rs#L1095)、[regexp/src/compiler/search.rs](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/regexp/src/compiler/search.rs)、[core/src/builtins/regexp.rs · L589](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/builtins/regexp.rs#L589)、[core/src/builtins/json.rs · L918](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/builtins/json.rs#L918) 入手。

| 编号 | 顺序与风险 | 实验与机制 | 验证与回退 | 依据 |
| --- | --- | --- | --- | --- |
| K01 | P1 · 中 | **捕获撤销日志常数时间去重**。当前每次扫描 checkpoint 之后的日志。按捕获槽记最后保存的检查点代号，嵌套回溯时恢复代号。 | 观察 set_capture 写次数、日志峰值与回滚深度。嵌套量词重复清空和 lookaround 须逐组一致。 | [RE][RE] |
| K02 | P2 · 中 | **匹配结果按需投影**。当内建 test 或已知替换只消费区间时，跳过未使用捕获的结果物化，仍保留匹配内部依赖。 | 测每次匹配分配与 UTF-16 复制。自定义 exec、indices、命名组和 lastIndex 一致。 | [RE][RE] |
| K03 | P2 · 中 | **字面量多模式预筛**。对含多个可证明必要分支前缀的模式生成小型 Aho–Corasick，候选仍交原 VM 决定。 | 编译成本纳入短输入。忽略大小写、Unicode 集及不确定分支退回，不改变左优先。 | [AC][AC] [VA][VA] |
| K04 | P3 · 高 | **线性匹配子引擎**。编译期识别可证明等价子集，采用有序 Thompson 状态集。单独验证无捕获后顾和捕获重置。 | 先差分再设状态预算，量输入倍增斜率和内存。反向引用及未证明的环视留原 VM。 | [RE][RE] [VA][VA] |
| K05 | P2 · 中 | **JSON 普通值迭代序列化**。用显式栈遍历普通数据属性，先守卫无 replacer、无 getter、无自定义 toJSON 和无代理。 | 循环引用、BigInt 异常和深度限制保持原行为。有可见效果之后禁止从头重放。 | [V7][V7] |
| K06 | P2 · 中 | **按形状缓存 JSON 键片段**。对稳定可枚举自有字符串键保存转义后片段和槽序，值每次重读，整数索引另处理。 | 测同构对象列表，防字典变更、Symbol、访问器和非枚举属性导致失效错误。 | [V7][V7] |
| K07 | P2 · 低 | **分段 JSON 输出**。短结果仍用连续缓冲，长结果分段扩展，最终一次合并并按需要拓宽。 | 同时量扩容复制量和最终合并时双份峰值。逃逸代理及 rawJSON 文本保持原样。 | [V7][V7] |
| K08 | P2 · 中 | **结构字符预扫描**。先对长普通字符串分块找引号、转义和控制符，再尝试为大 JSON 建结构索引。 | 单独比较 parse 与 json5、小输入和错误定位。索引占用或第二遍扫描无益则只保留局部跳过。 | [SI][SI] |
| K09 | P2 · 中 | **同构 JSON 解析模板**。前一个对象的键序与属性布局作为预测，逐键验证后直接写槽，偏离时接回通用定义。 | 重复键覆盖、__proto__、reviver 源位置和数字键顺序都要回放。 | [V5][V5] [V7][V7] |
| K10 | P3 · 中 | **十进制解析分层**。短有效位先累积整数与指数，只在可证明正确舍入时返回；困难尾数回到原解析。 | 测试长数字、上下溢、-0 与错误偏移。必须按位一致，避免重复造字符串。 | [NUM][NUM] [SI][SI] |

### L · 集合、BigInt、宿主与部署

Map 与 Set 已使用开放寻址及有序槽，删除过多时压实并修正迭代器。BigInt 仍有符号和 limb 存储。跨边界成本、长期稳定性与 CLI 峰值独立计分。

从 [core/src/heap/table.rs · L26](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/heap/table.rs#L26)、[core/src/builtins/collection.rs](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/builtins/collection.rs)、[core/src/heap/bigint.rs](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/heap/bigint.rs)、[core/src/vm/bigint.rs](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/vm/bigint.rs)、[core/src/embed.rs](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/core/src/embed.rs)、[src/engine/api/core/convert.rs](https://github.com/pocket-nexus/quickjs-oxide/blob/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f/src/engine/api/core/convert.rs) 入手。

| 编号 | 顺序与风险 | 实验与机制 | 验证与回退 | 依据 |
| --- | --- | --- | --- | --- |
| L01 | P2 · 中 | **按组探测集合索引**。索引旁存空、删除和短哈希控制字节，安全 Rust 按组比较后只访问候选槽。 | map-int、set 与混合键测探测次数及字节。SameValueZero、NaN、±0 和迭代顺序不变。 | [SW][SW] |
| L02 | P2 · 低 | **小集合线性表示**。很小的 Map/Set 延迟建索引，在连续有序槽上线性比对，超过阈值一次转表。 | 用 size 分布和查询次数选交叉点。WeakMap 的 GC 行为另审，首次只覆盖强集合。 | [SW][SW] |
| L03 | P2 · 中 | **窄化集合桶索引**。在低容量表用 u8 或 u16 保存槽号，预留空和墓碑标记，扩容前一次拓宽。 | 记录峰值桶字节及迁移次数。边界值、删除再插入、弱键清理需覆盖。 | [H2][H2] [SW][SW] |
| L04 | P2 · 中 | **按探测成本整理墓碑**。用取样探测长度决定是否仅重建索引或同步压实有序槽，设置滞回避免频繁迁移。 | 交替增删与活迭代器测试，确认 cursor、clear 后追加、forEach 修改语义。 | [SW][SW] |
| L05 | P2 · 低 | **单 limb BigInt 内联**。将一字大小的数嵌入 BigIntRecord 新的短值变体，保留 BigIntId，避免短 limb 二次分配。 | 跑 32、64、256 位探针，验证负数、零、符号扩展和大值记录尺寸。 | [H2][H2] |
| L06 | P2 · 中 | **小 BigInt 运算专用核**。对可证明装入机器字的普通算术使用检查运算，溢出回通用多字路径，不改变可见类型。 | 量小数值比例和回退率，除零、负移位与 Number 混合异常必须保持。 | [LU][LU] |
| L07 | P2 · 中 | **末次使用缓冲复用**。仅复用 Rust 独占的临时 limb、转码或拼接缓冲，容量过大及时释放。 | 重复调用与嵌套重入分别测，输入别名或结果逃逸时禁用，不能原地修改共享 JS 值。 | [PE][PE] |
| L08 | P2 · 中 | **批量宿主值转换**。对显式批量接口一次预留参数和根区，连续转换基本值，减少每元素进入宿主的固定开销。 | 测空调用、数值列与混合对象。保留异常时部分结果释放、根和重入协议。 | [DA][DA] |
| L09 | P3 · 中 | **按作用域批量释放句柄**。为不会逃逸的宿主临时值建立作用域，退出一次回收句柄片段，显式提升外借的值。 | 比较高频 bridge 的根数与空闲链成本。异步逃逸和异常退出由类型或保守路径处理。 | [PT][PT] [IS][IS] |
| L10 | P3 · 中 | **跨实例共享预验证镜像目录**。多实例复用版本匹配的不可变指令与结构校验结果，堆相关链接和 IC 独立建立。 | 测冷加载与同时存活实例 PSS。镜像字节、格式或功能集变化必须使验证失效。 | [H1][H1] [WT][WT] |

## 参考文献与迁移边界

- **FF1** [Firefox · WasmBCStk.h][FF1]。Baseline 区分常量、局部、寄存器与内存。Oxide 的 Entry 已有符号操作数，新增价值在边界合并。
- **FF2** [Wingo · Firefox Wasm Baseline][FF2]。单趟发射和按需溢出依赖已验证的 Wasm 栈类型。JS 要先处理绑定、异常与副作用。
- **FF3** [Mozilla 1905716 · 热度计数][FF3]。入口与循环头都能触发升层。只数调用会漏掉只调用一次的长循环。
- **FF4** [Mozilla 1911071 · 升层与内联][FF4]。用预计编译成本初始化计数，随内联深度收紧预算。对 Oxide 可将成本换成专用块生成及内存开销。
- **FF5** [Mozilla 1957504 · Firefox 140][FF5]。懒升层扩至一般 Wasm 内容的落地记录。用于区分已实现的机制与早期设想。
- **FF6** [SpiderMonkey · Ion 后端][FF6]。大函数暴露了区间插入、密集位集和移动解析的成本。先看分布再选结构，不能套用该文的编译提速倍数。
- **FF7** [SpiderMonkey · CacheIR][FF7]。把守卫、无副作用操作和末端结果分离，模板与现场字段可分别共享，多个形状也可合并。
- **Q** [QuickJS 2026-06-04 · §4][Q]。直接发射栈字节码、编译期栈上界、压缩行表、共享 shape、原子与引用计数加环回收。64 位构建的 JSValue 为 128 位。
- **QO** [QuickJS · opcode 表][QO]。短立即数、局部变量与分支形式可用于估算冷代码密度。该链接跟随上游 master，版本事实以手册为准。
- **V1** [V8 · Sparkplug][V1]。保留解释器兼容帧，使重入与回退能共享协议。Oxide 可以先让专用块复用同一寄存器窗口。
- **V2** [V8 · Maglev][V2]。在构造 SSA 时用类型、表示和反馈消除重复检查，保留可恢复的执行状态。先限定无调用的短区域。
- **V3** [V8 · Elements kinds][V3]。把紧密与有洞、数值与通用元素区分。需求是少检查和少扫描，已有 8 字节 double 不因改名而变小。
- **V4** [V8 · Pointer compression][V4]。压缩标记值有解压和地址约束。Oxide 已用 u32 索引，剩余机会主要在槽位及冷元数据。
- **V5** [V8 · Fast properties][V5]。对象内字段、属性存储和字典各有合适密度。避免让所有小对象为少数宽对象付费。
- **V6** [V8 · Lite mode][V6]。反馈按需分配，冷字节码可以老化。Oxide 必须先证明代码可重建并遵循静态单元寿命。
- **V7** [V8 · JSON.stringify][V7]。无副作用路径、shape 键复用、分段输出和 Dragonbox 属于可分开测的改动，getter 与 toJSON 要单独守卫。
- **V8** [V8 · Orinoco][V8]。分代、跨代引用与回收工作分解。Oxide 若保持索引稳定，先借鉴记忆集和按代统计。
- **V9** [V8 · Preparser][V9]。预解析保留作用域信息及早期错误，延后低概率执行的函数体。重解析和源文本常驻是成本。
- **VA** [V8 · 非回溯 RegExp][VA]。线性引擎有适用子集，复杂模式需独立处理。时间界和 JS 匹配语义分别验证。
- **VB** [V8 · Wasm speculative optimization][VB]。基于反馈内联并能从失配处恢复。JS 的可观察操作意味着不能随意重放。
- **J1** [JavaScriptCore · 字节码格式][J1]。分离不可变指令与可变元数据，区分窄、宽操作数。XIP 镜像不应在执行时被改写。
- **J2** [JavaScriptCore · Speculation][J2]。结构和依赖失效通知可摊薄检查，前提是每个变更点都能撤销假设。
- **J3** [JavaScriptCore · Delete IC][J3]。缓存删除引起的结构转移。Oxide 可先限制为最后一个可配置数据属性。
- **H1** [Hermes · 移动端字节码][H1]。离线产物与按需访问把启动成本前移。要连同包体和首次触页一起计量。
- **H2** [Hermes · VM / HermesValue32][H2]。对部分存储用窄值，热寄存器保留宽值。double 装箱和逃逸会抵消节省。
- **H3** [Hermes · Hades][H3]。老代并发标记清扫降低暂停，写屏障、空闲链与碎片有代价。单线程嵌入不宜默认并发。
- **PY** [CPython · PEP 659][PY]。少量指令自适应特化，计数饱和与退化抑制震荡。Oxide 可把状态放在侧表。
- **LU** [Luau · Performance][LU]。上值只读分析、导入解析、内建快速调用都需要守卫环境。JS 的闭包身份与属性替换更严格。
- **GO** [Go · Green Tea GC][GO]。按页 FIFO 聚合待扫描对象，用已发现和已扫描两组位图区分重复入队。先测高密度 arena。
- **ER** [Erlang/OTP · GC][ER]。不可变项简化代际边界，年轻代独立回收。JS 可变引用决定不能省掉写屏障。
- **PU** [Wasmtime · Pulley][PU]。把优化中端的结果降到可移植解释字节码，支持离线构建。适合评估 qjsc 的高成本优化。
- **IM** [PLDI 2008 · Immix][IM]。块与行两级回收在局部性和碎片间取舍。仅借鉴空段管理时保留现有索引。
- **ST** [MMTk · StickyImmix][ST]。存活标记跨小回收保留。对照仓库已有分代提案，先测试无复制方案。
- **RC** [PLDI 2022 · LXR][RC]。合并引用计数更新、选择性复制和偶发追踪。取首写合并实验，保留追踪兜底。
- **MB** [OOPSLA 2022 · Optimal Heap Limits][MB]。多堆模型导出平方根预算。单堆阶段变化、碎片和硬上限会破坏假设，只做对照。
- **IS** [PLDI 2025 · Iso][IS]。利用请求私有性和可见性追踪回收。宿主句柄、异步任务和跨请求缓存都会破坏隔离。
- **WP** [OOPSLA 2025 · Work Packets][WP]。按工作项、处理核及依赖组织 GC。可先在单线程用批处理，保留弱引用阶段顺序。
- **FL** [PLDI 2026 · FlexHeap][FL]。在回收边界按 GC 与 I/O 成本划分内存。仅对有页缓存压力且宿主能提供信号的嵌入适用。
- **PT** [PLDI 2026 · Partial Tracing][PT]。少量根计数加追踪处理环。论文针对非托管并发程序，Oxide 只考虑宿主根边界。
- **HC** [OOPSLA 2026 · Hidden Memory Costs][HC]。对 Java GC 的缓存层分析提醒同时检查内存系统干扰。暂停下降未必带来吞吐改善。
- **PE** [PLDI 2021 · Perceus][PE]。基于控制流和所有权复用末次使用的存储。只在可证明唯一的临时缓冲上尝试。
- **WT** [OOPSLA 2022 · In-place Wasm interpreter][WT]。避免全量改写，控制信息放在辅助表。适用于已验证镜像，不能省掉 JS 语义检查。
- **CP** [OOPSLA 2021 · Copy-and-Patch][CP]。用预编译模板填入操作数。先拼受验证的字节码模板，原生可执行内存超出现有约束。
- **WE** [PLDI 2025 · Partial Evaluation, Whole-Program Compilation][WE]。按已知程序专门化解释器。可试离线生成安全 Rust，未知宿主调用保留解释路径。
- **DE** [OOPSLA 2026 · Deegen][DE]。从字节码语义生成多层执行器及切换逻辑。借鉴单一规格以减少重复维护。
- **TS** [OOPSLA 2026 · TwinString][TS]。字符串语义与物理存储分开。只读外部片段需要可靠生命周期和独立记账。
- **RE** [PLDI 2024 · Linear Matching of JavaScript Regular Expressions][RE]。线性匹配覆盖更多 JS 环视和捕获语义。先分子集处理，反向引用仍走原路径。
- **SW** [Abseil · Swiss Tables][SW]。用哈希短指纹和紧凑控制字节筛掉大多数候选。对小表先量元数据成本。
- **DA** [DuckDB · 执行向量][DA]。常量向量、选择向量与统一访问接口把控制流摊到一批数据。JS 仅对无用户回调段落适用。
- **SI** [Langdale & Lemire · simdjson][SI]。先分块定位结构字符，再做语义解析。字符串转义、错误位置和小输入启动成本必须保留。
- **MI** [mimalloc · Free List Sharding][MI]。按页组织空闲空间以提高局部性。单线程借鉴空间划分，无需移植并发自由链。
- **BO** [BOLT · 二进制布局][BO]。用样本反馈安排热块。已有符号排序时重点看函数内部冷分支和页覆盖。
- **TW** [Rust core · Two-Way][TW]。两路匹配利用模式的临界分解，迁移到 JS 时匹配单位按 UTF-16 处理。
- **AC** [Aho–Corasick · Rust 文档][AC]。多个字面量共用状态机，候选过滤必须保留左优先及交叠匹配。
- **NUM** [Lemire · Number Parsing at a Gigabyte per Second][NUM]。常见十进制数缩短转换路径，舍入无法证明时需要完整回退。

[FF1]: https://raw.githubusercontent.com/mozilla-firefox/firefox/main/js/src/wasm/WasmBCStk.h
[FF2]: https://wingolog.org/archives/2020/03/25/firefoxs-low-latency-webassembly-compiler
[FF3]: https://bugzilla.mozilla.org/show_bug.cgi?id=1905716
[FF4]: https://bugzilla.mozilla.org/show_bug.cgi?id=1911071
[FF5]: https://bugzilla.mozilla.org/show_bug.cgi?id=1957504
[FF6]: https://spidermonkey.dev/blog/2024/10/16/75x-faster-optimizing-the-ion-compiler-backend.html
[FF7]: https://firefox-source-docs.mozilla.org/js/cacheir.html
[Q]: https://bellard.org/quickjs/quickjs.html
[QO]: https://raw.githubusercontent.com/bellard/quickjs/master/quickjs-opcode.h
[V1]: https://v8.dev/blog/sparkplug
[V2]: https://v8.dev/blog/maglev
[V3]: https://v8.dev/blog/elements-kinds
[V4]: https://v8.dev/blog/pointer-compression
[V5]: https://v8.dev/blog/fast-properties
[V6]: https://v8.dev/blog/v8-lite
[V7]: https://v8.dev/blog/json-stringify
[V8]: https://v8.dev/blog/trash-talk
[V9]: https://v8.dev/blog/preparser
[VA]: https://v8.dev/blog/non-backtracking-regexp
[VB]: https://v8.dev/blog/wasm-speculative-optimizations
[J1]: https://webkit.org/blog/9329/a-new-bytecode-format-for-javascriptcore/
[J2]: https://webkit.org/blog/10308/speculation-in-javascriptcore/
[J3]: https://webkit.org/blog/10298/inline-caching-delete/
[H1]: https://engineering.fb.com/2019/07/12/android/hermes/
[H2]: https://github.com/meta/hermes/blob/static_h/doc/VM.md
[H3]: https://reactnative.dev/blog/2021/10/26/toward-hermes-being-the-default
[PY]: https://peps.python.org/pep-0659/
[LU]: https://luau.org/performance/
[GO]: https://go.dev/blog/greenteagc
[ER]: https://erlang.org/documentation/doc-10.7/erts-10.7/doc/html/GarbageCollection.html
[PU]: https://bytecodealliance.org/articles/wasmtime-portability
[IM]: https://www.steveblackburn.org/pubs/papers/immix-pldi-2008.pdf
[ST]: https://www.jikesrvm.org/JavaDoc/org/mmtk/plan/stickyimmix/StickyImmix.html
[RC]: https://www.steveblackburn.org/pubs/papers/lxr-pldi-2022.pdf
[MB]: https://2022.splashcon.org/details/splash-2022-oopsla/60/Optimal-Heap-Limits-for-Reducing-Browser-Memory-Use
[IS]: https://pldi25.sigplan.org/details/pldi-2025-papers/36/Iso-Request-Private-Garbage-Collection
[WP]: https://2025.splashcon.org/details/OOPSLA/161/Work-Packets-A-New-Abstraction-for-GC-Software-Engineering-Optimization-and-Innova
[FL]: https://pldi26.sigplan.org/details/pldi-2026-papers/4/FlexHeap-Dynamic-I-O-Aware-Heap-Resizing-for-Managed-Applications
[PT]: https://pldi26.sigplan.org/details/pldi-2026-papers/67/Revisiting-Partial-Tracing-for-Safe-Efficient-and-Concurrent-Garbage-Collection-in-
[HC]: https://2026.splashcon.org/details/oopsla-2026/99/Uncovering-Hidden-Memory-Costs-for-Garbage-Collection
[PE]: https://pldi21.sigplan.org/details/pldi-2021-papers/7/Perceus-Garbage-Free-Reference-Counting-with-Reuse
[WT]: https://arxiv.org/abs/2205.01183
[CP]: https://arxiv.org/abs/2011.13127
[WE]: https://pldi25.sigplan.org/details/pldi-2025-papers/14/Partial-Evaluation-Whole-Program-Compilation
[DE]: https://2026.splashcon.org/details/oopsla-2026/46/Deegen-A-JIT-Capable-VM-Generator-for-Dynamic-Languages
[TS]: https://2026.splashcon.org/details/oopsla-2026/129/TwinString-Preserving-String-Semantics-with-Off-Heap-Data-on-the-JVM
[RE]: https://pldi24.sigplan.org/details/pldi-2024-papers/55/Linear-Matching-of-JavaScript-Regular-Expressions
[SW]: https://abseil.io/about/design/swisstables
[DA]: https://duckdb.org/docs/current/internals/vector
[SI]: https://arxiv.org/abs/1902.08318
[MI]: https://www.microsoft.com/en-us/research/publication/mimalloc-free-list-sharding-in-action/
[BO]: https://arxiv.org/abs/1807.06735
[TW]: https://doc.rust-lang.org/src/core/str/pattern.rs.html
[AC]: https://docs.rs/aho-corasick/latest/aho_corasick/
[NUM]: https://arxiv.org/abs/2101.11408
