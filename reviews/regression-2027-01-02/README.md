# Entropy 回归结果 · 2027-01-02

[原审核报告](../code-review-2027-01-02.md)列出的 8 项问题在原复现场景中均通过回归。**扩展测试发现 7 个失败场景，其中 6 个 P0、1 个 P1。** 建议暂缓 CTA 实盘切换、网格 Live 对冲启用及 M5 恢复运行，直到相应的 P0 场景通过验收。

检验版本为 `codex/console-v2` 的 `58211e5b44471009a55a61b09ce89fb96b60b431`，相对审核报告版本 `2629fdb` 有 4 个修复提交。下文行号均对应检验版本。所有故障均在本地临时副本、模拟交易所或临时 SQLite 中复现。没有核验生产机二进制、运行配置和实际持仓，也没有发送真实订单。

## 原报告逐项核对

| 原编号 | 已通过的场景 | 扩展结论 |
| --- | --- | --- |
| 01 CTA 止损 | 拒单、部分成交、超时、小额残仓、重启后续平 | 账户返回不完整或复核失败时可能误判空仓 |
| 02 CTA 补单 | 撤单期间全成不再下单，成交 0.4 只补 0.6，撤单超时停止补单 | 上一轮遗留挂单未拦截 |
| 03 网格 | 一次换所、读取失败、部分平仓、停止后重启和恢复重试 | 再改一次配置会丢失旧对冲腿归属 |
| 04 M5 | 普通停止、撤单失败与恢复、先处理成交事件再继续平仓 | 进程重启和成交回报延迟时仍会带单或带仓停止 |
| 05 CTA 峰值 | 首次权益 1,500、1,550、1,800，重启保留峰值，真实回撤 250 触发保护 | 所测场景通过 |
| 06 首日入金 | 原样例分账、总账由 −995 恢复为 +5，追加、跨日提现和历史补录通过 | 首份快照前净提现仍多算收益 |
| 07 CTA 看板 | 实盘有仓、空仓、影子、缺明细、过期快照 | 所测接口场景通过 |
| 08 Arbitrum | 三链合计、新链基准、增量收益、RPC 缺失标记 | 所测模拟采集与核算通过 |

## 新发现的问题与验收建议

下表对应 7 个独立复现用例，沿用原报告的编号和优先级。各项均待修复。金额以美元计，账本时间为北京时间。

| 编号 | 优先级 | 失败场景 | 实测结果 |
| --- | --- | --- | --- |
| 01a | P0 | 撤单期间成交，随后账户复核超时 | 再次读到 1 单位持仓，仍未发送平仓请求 |
| 01b | P0 | 拒单后账户回包缺少持仓字段 | 待平仓标志被清除，累计只请求 1 次 |
| 02 | P0 | 首次下单时存在未撤销的同向旧单 | 同时存在 2 张买单 |
| 03 | P0 | 旧对冲腿待平仓时再次关闭对冲 | 旧对冲腿仍持有 −5.1 HYPE，归属已清除 |
| 04a | P0 | M5 撤单失败时重启引擎 | 已停止，仍有 2 张挂单 |
| 04b | P0 | M5 平仓停止后才处理成交回报 | 已停止，仍持有 0.1 ETH |
| 06 | P1 | 首日首次快照前净提现 200 | 实际盈利 5，两表均记为盈利 205 |

### 01a、01b · CTA 止损误判清仓

- `test_cancel_fill_unknown_account`。初始无仓但有挂单，撤单超时且挂单在此期间成交。撤单后查询账户也超时，挂单列表随后为空。程序以撤单前的空仓作为兜底数据并清掉待平仓标志。下一轮已读到 1 单位持仓，累计平仓请求仍为 0。见[平仓后账户复核](../../cta-barbell/bot.py#L841-L852)。
- `test_missing_positions_after_rejection`。拒单后账户回包只有净值，缺少 `assetPositions`。程序将缺失字段视为空列表，随后即使恢复读到 1 单位持仓，也只发过第一次平仓请求。见[持仓解析](../../cta-barbell/bot.py#L303-L321)和[待平仓状态更新](../../cta-barbell/bot.py#L496-L521)。

验收时要求账户读取成功、持仓字段完整、挂单和持仓均为空才能解除待平仓状态。若已停机后又发现残仓，应重新启动平仓检查。

### 02 · CTA 首笔下单未检查旧单

`test_existing_live_order` 在模拟交易所预留 X 的同向买单 1 单位，让旧单无法撤销，再发起目标增量 1。首次下单前没有读取既有挂单，结束时同时有两张买单。此处验证的是重复挂单风险，未假定两单均成交。见[目标仓位初始化](../../cta-barbell/bot.py#L559-L589)和[挂单请求](../../cta-barbell/bot.py#L619-L624)。建议启动和每轮首单前核对遗留订单，确认旧单终态后按最新持仓重新计算。

### 03 · 网格二次切换丢失旧对冲腿

`regression_second_switch` 先在 Hyperliquid（HL）建立对冲空头仓位，在读取 HL 失败时切换到 Arcus，确认旧对冲腿仍待平仓。此时再次将对冲改为 Off。恢复读取并执行对账后，HL 仍为 **−5.1 HYPE**，本地 `pending_flatten_venue=None`、`live_adopted=false`。见[对冲配置切换](../../perp-grid-rs/crates/grid-engine/src/engine.rs#L1027-L1099)。建议优先使用已保存的待平仓交易所及标的，无法确认时拒绝覆盖旧对冲腿归属。

### 04a、04b · M5 两种停机时序

- `regression_restart`。普通停止请求撤单失败，状态为 Stopping。保留模拟交易所和数据库，重建引擎并对账。任务显示 Stopped，交易所仍有 **2 张挂单**。重启后订单归属表未恢复，原 `flatten=false` 也被恢复为 true。见[引擎初始化](../../perp-vol-rs/crates/vol-engine/src/engine.rs#L387-L402)、[状态恢复](../../perp-vol-rs/crates/vol-engine/src/engine.rs#L442-L455)和[挂单归属核对](../../perp-vol-rs/crates/vol-engine/src/mm_exec.rs#L837-L900)。
- `regression_queued_fill`。买单已在模拟交易所成交，成交事件还未被引擎消费时执行平仓停止。再推进 3 个循环，任务仍为 Stopped，本地和交易所均有 **0.1 ETH**。见[已停止任务处理](../../perp-vol-rs/crates/vol-engine/src/mm_exec.rs#L136)和[停止条件](../../perp-vol-rs/crates/vol-engine/src/mm_exec.rs#L922-L943)。

验收时应覆盖重启恢复订单归属和原停止意图，平仓停止前应核实交易所实际持仓，延迟到达的成交应能重新触发处理。共享账户应保留其他任务的订单。

### 06 · 做市首份快照前的净提现

`test_first_snapshot_after_withdrawal` 假设期初 1,200，09:00 提现 200，首次记录 10:00 为 1,000，11:00 为 1,005。分账和总账都报 **+205**，预期为 **+5**。见[期初余额计算](../../entropy-ledger/ledger_store.py#L160-L189)。计算首份快照之前的净现金流时，负数应同样反推期初余额。此场景与已通过的跨日提现不同。

## 测试与复跑

原有 Rust 测试通过 301 项（套利 151、网格 37、刷量 51、MEV 62），另有 1 项依赖归档 RPC，按仓库默认设置跳过。原有 Python 测试通过 60 项，含上次失败的 6 项。两处变更 HTML 的内联 JavaScript 语法检查及 Git 空白检查通过。未运行浏览器端到端、链上分叉或生产验证。

### 复跑 7 个扩展用例

[CTA 用例](repro_cta.py)、[账本用例](repro_ledger.py)和 [Rust 模拟测试补丁](simulation.patch)均单独存放。以下命令从仓库根目录执行，使用 Python 3.12 和 Rust 1.91.1。仅对临时副本应用补丁，保留当前工作区。复测后续修复时，将 `REV` 改为对应提交，并确认补丁能正常应用。

在 `58211e5` 上，Python、网格、M5 三组命令分别预期报告 4、1、2 项断言失败。三组应分别执行，安装或编译错误不属于复现成功。

```sh
REV=58211e5
E="$PWD/reviews/regression-2027-01-02"
D=$(mktemp -d)
git archive "$REV" perp-grid-rs perp-vol-rs cta-barbell entropy-ledger | tar xf - -C "$D"
(cd "$D" && git apply "$E/simulation.patch")
python3.12 -m venv "$D/venv"
"$D/venv/bin/python" -m pip install -r "$E/requirements.txt"
PYTHONPATH="$D/cta-barbell:$D/entropy-ledger" "$D/venv/bin/python" -m pytest -q -s --tb=short -p no:cacheprovider "$E/repro_cta.py" "$E/repro_ledger.py"
(cd "$D/perp-grid-rs" && cargo test --locked -p grid-engine regression_ -- --nocapture)
(cd "$D/perp-vol-rs" && cargo test --locked -p vol-engine regression_ -- --nocapture)
```
