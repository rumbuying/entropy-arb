# 第三轮回归报告 · 2027-01-02

本轮在 `codex/console-v2` 的 `3e4f042418a8101b0f52dbcd2a76d5869aec7a39` 上验证了 CTA 修复 `a0430bf` 和 M5 修复 `3e4f042`。前两轮 14 个复现用例全部通过。新增 6 个失败用例，按影响归为 4 个问题。**建议暂缓 M5 和 CTA 实盘放行。**

测试使用本地临时副本、模拟交易所、模拟账户接口与临时 SQLite。没有连接生产账户、发送真实订单或确认生产部署版本。下文的仓位、成交、挂单均为模拟结果，优先级按潜在影响评定。

## 回归范围与结果

| 范围 | 结果 |
| --- | --- |
| Rust 库和二进制单测 | 304 通过，其中套利 151、网格 38、刷量 53、MEV 62。依赖 Base 归档 RPC 的 1 项按默认配置跳过 |
| Python 测试 | 63 通过，其中 CTA 12、账本 15、套利看板与脚本 14、MEV 看板与脚本 22 |
| [第一轮用例](../regression-2027-01-02/README.md) | 7/7 通过。CTA 复核异常保留待平仓状态，旧单未撤前无新单。网格二次切换后旧腿归零。M5 重启撤单与延迟成交分开测试均通过。首份快照前提现的分账与总账均为 +5 |
| [第二轮用例](../regression-d21d76e/README.md) | 7/7 通过。CTA 锁定后重启正常，挂单响应为 null 时保持待平仓。撤旧单成交 1、0.4、0 时新买 0、0.6、1，最终仓位均为 1。M5 两种对账时序均保留外部 0.3 ETH，重启后未消费成交也能平仓 |
| 新增扩展测试 | 4 个 M5 用例和 2 个 CTA 参数用例失败。独立临时副本复跑结果一致 |

上轮 M5 重启用例使用支持逐单查询成交的模拟交易所。当前 [VolVenue 默认实现](../../perp-vol-rs/crates/vol-venues/src/traits.rs#L174-L185)返回 `Ok(None)`，表示不支持该能力。代码检索显示 Bulk、Arcus、Lighter、PopDex 适配器均沿用该默认实现，只有 [SimVenue](../../perp-vol-rs/crates/vol-venues/src/sim.rs#L536-L562) 实现了查询。仓库的[查询恢复测试](../../perp-vol-rs/crates/vol-engine/src/engine.rs#L5661-L5695)会重新启用此能力。本轮新增测试对照了持续可用和持续不支持两种情况，在关键步骤关闭引擎的模拟模式加速，交易接口仍由 SimVenue 提供。

## 需要处理的问题

### P0 · 04e 未确认的平仓单触发重复减仓

`third_delayed_ioc_confirmation` 先建立本任务 0.1 ETH 多仓，再加入同账户其他策略的 0.3 ETH 多仓。延迟推送成交回报，首笔 IOC 平仓后净仓为 0.3 ETH。等待 2.6 秒后再执行停止检查。

- 支持查询时，净仓保持 0.3 ETH，待确认退出单为 0。
- 不支持查询时，净仓降至 0.2 ETH，待确认退出单为 2。第二笔减仓消耗了外部仓位。

[停止流程](../../perp-vol-rs/crates/vol-engine/src/mm_exec.rs#L1145-L1157)尝试确认前单后，[重试逻辑](../../perp-vol-rs/crates/vol-engine/src/mm_exec.rs#L1250-L1289)仍按未更新的本地仓位发单。建议把同标的未确认退出量纳入可平数量，先确认上一笔的成交和剩余量。验收时需确保延迟推送跨过重试间隔也只平本任务的 0.1 ETH。

### P0 · 04f 重启后缺少逐单查询，平仓请求未完成

`third_unconsumed_fill_without_lookup_after_restart` 在买单成交 0.1 ETH 后、处理成交回报前请求平仓并重启，恢复事件流但不回放旧事件。对账并推进 10 轮后，支持查询时仓位归零且已停止。不支持查询时任务仍为 Stopping，交易所剩余 0.1 ETH，外部仓位标记也为 0.1 ETH。

当前版本保留了待确认状态，仍需补齐[成交恢复路径](../../perp-vol-rs/crates/vol-engine/src/mm_exec.rs#L615-L659)。建议按持久化订单归属查询历史成交并去重，无法确认时明确告警并提供核对入口。不能仅凭账户净仓推断归属。

### P1 · 04g 无成交撤单后，改价和普通停止都可能卡住

| 用例 | 支持逐单查询 | 持续不支持 |
| --- | --- | --- |
| `third_reprice_without_fill_lookup` | 改价后有 2 张挂单 | 5 轮后仍为 Running，0 挂单，2 张待确认 |
| `third_cancel_without_fill_lookup` | 普通停止完成 | 10 轮后仍为 Stopping，0 挂单、0 持仓、2 张待确认 |

[待确认记录阻止新报价](../../perp-vol-rs/crates/vol-engine/src/mm_exec.rs#L258-L285)，也会[阻止停止完成](../../perp-vol-rs/crates/vol-engine/src/mm_exec.rs#L1291-L1313)。对于无成交撤单，不能依赖后续成交推送来解除等待。建议支持权威的订单终态与累计成交量核对。若适配器无法提供可靠确认，应在启动前说明限制并阻止相关模式运行。

### P0 · 02c CTA 无需调仓时遗漏遗留买单

`test_no_delta_with_leftover_order` 在专用模拟账户保留一张可撤买单。目标与当前仓位分别同时为 0、同时为 1。两种情况下挂单查询次数均为 0，遗留买单仍在，调仓时段已记为完成。未模拟该买单后续成交，风险是后续成交使净仓偏离目标。此问题在对照版本 `5f17339` 同样存在。

[调仓入口](../../cta-barbell/bot.py#L1094-L1128)仅在发生调仓增量时进入执行器。建议每轮先核对本策略遗留订单，包括目标中已移除或当前仓位已达标的标的。确认撤单及期间成交后，再根据固定目标净仓决定是否下单。

## 复跑

受测环境为 Python 3.12.16、Rust 1.91.1。前两轮按对应报告复跑，将 REV 指向 `3e4f042`，各轮使用不同临时副本。仓库 Rust 测试在各工作区执行 `cargo test --workspace --locked --lib --bins`，Python 在各测试目录分别运行 pytest。Git 空白检查通过。

新增的 [M5 补丁](m5.patch)仅向临时副本添加测试。[CTA 脚本](repro_cta_idle.py)复用第一轮的模拟账户。以下命令从仓库根目录执行，两个测试命令应独立运行。当前版本预期分别出现 2 个和 4 个断言失败。

```sh
REV=3e4f042
D=$(mktemp -d)
F="$PWD/reviews/regression-3e4f042"
E="$PWD/reviews/regression-2027-01-02"
git archive "$REV" perp-vol-rs cta-barbell | tar xf - -C "$D"
(cd "$D" && git apply "$F/m5.patch")
python3.12 -m venv "$D/venv"
"$D/venv/bin/python" -m pip install -r "$E/requirements.txt"
PYTHONPATH="$E:$D/cta-barbell" "$D/venv/bin/python" -m pytest -qs --tb=short -p no:cacheprovider "$F/repro_cta_idle.py"
(cd "$D/perp-vol-rs" && cargo test --locked -p vol-engine third_ -- --nocapture)
```
