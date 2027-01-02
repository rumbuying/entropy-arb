# Entropy Platform · 全局待办与运维追踪清单 (TODO)

> **最后更新**：2027-01-02 13:10 CST  
> **定位**：跨会话汇总目标 B（`$6k+` 高弹性杠铃体系）当前仍需人工介入/拍板的事项、自动观察项、以及近期已完成的里程碑。

---

## 一、待人工操作 / 拍板项（高优先级）

### 1. [ ] 槽位 3（`cta-barbell`）资金归集与独立子账户切实盘
- **现状**：
  - `lighter-rh` 资金（`$413`）已于 2027-01-01 归集转入 `hl-arb`（剩余 `$8.12`）；`perp-arb-rs` 已解除遗留仓占位阻塞，核心三所（`hl-main` / `lighter-main` / `bulk`）已补满 `6/6` 槽位（含新开 `MET $1,001`、`ETHFI $500`，组合名义 `$4,671/leg`、`est_day = $7.24`）。
  - 旧暂停所遗留待退仓剩 `5` 组：`VVV`（arcus）、`MU`（popdex）、`MRNA`（hl-xyz/arcus）、`W` & `CC`（backpack）；`hl-grid` 闲置余额 `$126.6` 可随时调拨。
  - `cta-barbell-dryrun.service` 实时影子运行中（净值 `$1,790.30`，回撤 `$21.84`，`/cta/` 一级页面已上线）。
- **动作**：待旧所遗留仓自然平出并归集 `$1,500 ~ $1,800` 至独立 HL 子账户（钱包 B）后，按 [cta-barbell/README.md](cta-barbell/README.md) 填入 `.env.live` 并切换 `cta-barbell-live.service`。

### 2. [ ] 网格越界保护「方案一 Live」拍板开启
- **背景**：[perp-grid-rs](perp-grid-rs/) 跨所动态合约保护（方案一 Live）已上线，当前活跃网格保持保守模式：
  - `bulk-hype-long`（Bulk HYPE，`HOLDING_ONLY`）：`overlay_mode = off`
  - `bulk-btc-long`（Bulk BTC，`RUNNING`）：`overlay_mode = shadow`
  - `g-66da71e2`（HL ZEC）：已于 Phase 0 平仓停止
- **动作**：拍板是否为 `bulk-btc-long` / `bulk-hype-long` 切 `Live` 对冲保护并确认 HL 网格子账户保证金预算。

### 3. [ ] `/root/code/Pendle` 仓库收尾（11 commits 未 push + 重复密钥清理）
- **现状**：本地 `main` 领先 `origin/main` 11 个提交，工作区含未提交 Android WIP；根目录残留 `/root/code/Pendle/LP.pem`（与 `~/.ssh/lp_deploy.pem` 重复）；2 个 Pendle 策略 + 1 个 Boros 策略保持 `paused`。
- **动作**：确认 Android WIP 去留后决定是否 push 与清理重复 `LP.pem`。

---

## 二、正在自动运行观察（暂无需干预，达标后再评估）

- [ ] **槽位 2 `hl-mm-live` 72h 实盘复核（截止：2027-01-04 23:00 CST）**：
  - 隔离钱包 `0x5b2ea185...843f`（初始 `$998.91`）当前实盘净值 **`$1,001.47`（`+$2.57`）**，已平仓归零恢复 `grid_quoting`，`req/$ = 0.56`，配额占用回落至 `74.7%`。
  - 72h 达标线：真实净值 `> +$8`、实盘 Markout 转正且 `req/$ < 0.7` → 开启 [mm-live.toml](perp-arb-rs/config/mm-live.toml) 中已调优的 6 币降频 `alt-spike`（`enabled = true`）；若 72h 亏 `> -$40` 则停机复盘。
- [ ] **多链闪电清算实盘观察**（[hyperevm-mev-rs](hyperevm-mev-rs/)）：
  - **HyperEVM**（主战场，无 OEV 原子垄断）：LIVE，热表 `211` 仓，`1.983 HYPE`；
  - **Base**：LIVE，热表 `1,349` 仓，`0.0448 ETH`（Morpho Pull-Oracle 原子交易由 OEV 垄断，侧重吃非原子机会与 Aave V3）；
  - **Arbitrum**：LIVE，热表 `289` 仓，`0.0099 ETH`；
  - **Polygon**：Phase 0 已停用释放资源。
- [ ] **套利基差「入场二评」样本积累**（[perp-arb-rs](perp-arb-rs/)）：
  - 出场已切实盘 `exit_live`（`basis_convergence_tp`）；入场二评待积累满 `>=14 天` 且 `unique_position_cycles >= 100` 后用 [basis_replay.py](perp-arb-rs/scripts/basis_replay.py) 评估是否开启。
- [ ] **刷量 Route B + C（目标 B 阶段已冻结）**：
  - `perp-vol-rs.service`、`base-edge.service` 已停用并从 Web/APK/插件导航下线；待目标 B 核心盈利槽位跑通后再评估是否重启。

---

## 三、中远期储备项（条件触发）

- [ ] **现期资费套利（Spot + Perp）**：总资金扩至 `$20k+` 时切入并并入 `perp-arb-rs` Mode A。
- [ ] **组合级风控与资金控制面（`entropy-control` / `entropy-treasury`）**：多引擎净 Delta 聚合对冲、跨池保证金均衡告警（详见 [ROADMAP.md](ROADMAP.md)）。
- [ ] **其他候选 Alpha 策略储备**：0bp 跨品种统计套利（`perp-statarb-rs`）、预测市场套利（详见 [ROADMAP.md](ROADMAP.md)）。

---

## 四、近期已完成里程碑

### 2027-01-02（线上体验修复 + 做市核心稳定性收口 + 全端升级）
- [x] **修复 `hl-mm-live` 3 个核心实盘缺陷**（29/29 单测通过，重启后 5 秒即止盈减仓，净值转正至 `$1,001.47`）：
  1. [main.rs](perp-arb-rs/bin/hl-mm/src/main.rs)：`reduce_only` 切换由 `batchModify`（HL 拒绝导致每 2 秒无限重对账空烧 `14,000+` 配额）改为先撤后挂，配额消耗 `req/$` 从 `3.32` 暴降至 `0.05 ~ 0.56`；
  2. [quoter.rs](perp-arb-rs/bin/hl-mm/src/quoter.rs)：修复 `self-ema` `±6bp` 钳位在真实台阶跌幅下需 73 分钟才追价的脱锚 Bug（持续偏离 `>15bp` 满 `20s` 自动放开钳位并加速收敛；硬止损触发时立即重置锚点）；`io-grid` 建仓改用保守锚定（`fair.min/max(mid)`）且退出锚定入场成本止盈/实时盘口，避免接飞刀与天价卖单卡死；
  3. [main.rs](perp-arb-rs/bin/hl-mm/src/main.rs)：修复重启时实盘未实现浮亏被双计（`$4.19` 虚亏）及进程基准重置问题，自动从 `equity.jsonl` 恢复初始本金与今日零点基准。
- [x] **套利今日盈亏归零 & 核心三所开仓槽位阻塞修复**：
  - [server.py](perp-arb-rs/dashboard/server.py) & [ledger_store.py](entropy-ledger/ledger_store.py)：缩窄 `< $50` 防抖过滤至永久核心池（`entropy-io` / `hl-arb`、`lighter-main`），解决 `lighter-rh` 抽资至 `$8.12` 后当日样本被全部丢弃导致 PnL 恒为 0 的问题；
  - [carry.rs](perp-arb-rs/crates/arb-engine/src/carry.rs)：新增 `count_entry_slots()`，暂停所遗留待退仓不再占用核心三所 `max_active_positions = 6` 名额（42/42 单测全过），上线后自动新开 `MET ($1,001)`、`ETHFI ($500)` 核心仓，估息由 `$4.26/d` 升至 `$7.24/d`。
- [x] **做市实盘完整并入总账本 & 门户首页**：
  - [ledger_store.py](entropy-ledger/ledger_store.py) / [server.py](entropy-ledger/server.py) / [index.html](entropy-ledger/index.html)（11/11 单测通过）：新增 `mm` 分类、`hl-mm` 资金池、每日复盘卡片、图表曲线、总表列、CSV 导出与 Telegram 日报；
  - [entropy-home-portal/index.html](entropy-home-portal/index.html)：顶部 KPI 与右下雷达由已停用的「刷量」切换为「做市实盘今日 PnL & 交易量」与「套利核心机会雷达」。
- [x] **全端导航对齐 + APK / Chrome 插件 `v1.0.4` + 站内直链下载**：
  - 9 个 Web 页面统一对齐顶部导航并下掉 `刷量`；打包发布 [entropy-console-v1.0.4.apk](entropy-android/dist/entropy-console-v1.0.4.apk)（已签名验签）与 [entropy-console-extension-v1.0.4.zip](entropy-chrome-extension/dist/entropy-console-extension-v1.0.4.zip)；
  - 新增认证保护下载路由 `/downloads/`（[entropy-downloads-location.inc](/etc/nginx/entropy-downloads-location.inc)）、门户顶部 `📱 APK v1.0.4` 一键下载按钮，并在 [build.sh](entropy-android/build.sh) 与 [make_package.py](entropy-chrome-extension/make_package.py) 接入构建自动发布与 `latest.json` 联动。
- [x] **多链 MEV 漏单取证与修复**：
  - 修复 [arbitrum.toml](hyperevm-mev-rs/config/arbitrum.toml) 旧参数（`hf_poll 600s->180s`、`hot_watch 1.06->1.12`、`hot_poll 10s->5s`），热表由 `88` 增至 `289`；
  - 修复 Base Morpho 索引缺口（[base.toml](hyperevm-mev-rs/config/base.toml) `morpho_gql 6h->1h`、[lending_sync.rs](hyperevm-mev-rs/crates/mev-scanner/src/lending_sync.rs) `HF<=1.35 -> 1.65`），3/3 单测通过并重编重启 `mev-bot`；同时链上取证确认 Base 4 笔大型 Morpho 清算系 `0x583dcfef...` 同交易原子推喂价 OEV 行为。

### 2026-12-31 ~ 2027-01-01（目标 B 架构落地与槽位上线）
- [x] **槽位 2 `hl-mm-live.service` 实盘上线** + 一级看板 `/mm/`（支持 LIVE/SHADOW 切换）与 `/cta/`（`cta-barbell-web.service` on `9106`）上线。
- [x] **目标 B Phase 0–4 全链落地**：平仓停用 HL ZEC 网格与刷量/Polygon；`perp-arb-rs` 浓缩核心三所 + 108h 软退基差底线 + Binance 25s 看门狗；`hl-mm` 多档 `io-grid` Live OMS；`hyperevm-mev-rs` Phase 3 漏单优化；完成 Phase 4.1 接针证伪与 Phase 4.2 三年牛/震荡/熊回测并上线槽位 3 `cta-barbell` 极简 HL 执行器影子运行。
- [x] **修复 `entropy-mm-watch` 内存防 OOM**（匿名堆 `259 MB -> 31.7 MB`）及 `entropy` 仓库前期分块提交推送 `origin/codex/console-v2`。
