# Entropy Rust Trading Platform — 能力沉淀与演进路线图 (ROADMAP)

> **文档定位**：沉淀基于现有 Rust 交易体系（套利 + 网格 + 刷量）可扩展的下一阶段候选能力，作为后续立项评审与架构决策参考。当前阶段以稳定运行和实盘数据观察为主，暂不急于开发。
>
> **最后更新**：2026-12-15

---

## 一、现有生产底座盘点

截至目前，平台已建成 **3 套物理隔离的 Rust 生产引擎** + **统一实盘总控门户**：

| 引擎 | 路径 | 服务与入口 | 核心能力 |
| --- | --- | --- | --- |
| **Rust 套利** | `perp-arb-rs/` | `perp-arb-rs.service` · `/arb/` | 24/7 跨所资金费率 + 基差 Carry + 美股常规盘 20ms Maker-Taker 狙击 |
| **Rust 网格** | `perp-grid-rs/` | `perp-grid-rs.service` · `/grid/` | 五所统一自愈永续网格、选币雷达、14 天回测、组合 TWE 风控、原生止损 |
| **Rust 刷量** | `perp-vol-rs/` | `perp-vol-rs.service` · `/vol/` | 三轨低磨损刷量与 OI（Bulk↔Arcus 互刷 / Bulk↔Lighter 0bp / Arcus 美股指数↔Lighter-RH 0bp）、M2 追单逃生、共享账号防冲突、CPM 归因熔断 |
| **总控门户** | `/var/www/entropy-home-portal/` | `/` | 6 资金池去重总权益、三引擎实时卡片、全所资金矩阵、最优可刷标的雷达 |

### 已有可复用核心资产
- **低延迟喂价**：东京节点 `Binance-F` 5.6ms `bookTicker` 只读领跑流 + 5 家 Perp DEX 实盘 L2 WS（`Bulk`, `Arcus`, `Lighter`, `Lighter-RH`, `Hyperliquid / hl:io`, `Ondo`）。
- **双品类覆盖**：24/7 Crypto 永续 + 24/7 美股/指数 RWA 永续（`SPY`, `QQQ`, `NVDA`, `AAPL`, `META`, `TSLA`, `MSFT`, `AMZN` 等，其中 Arcus RWA 与 Bulk 全档位均为 **0.00 bp Maker**）。
- **实盘微结构组件**：`ToxicGuard` 250ms 毒流急撤、`DualEwmaBasis` 双速基差、`UsdgFxTracker` USDG/USDC 中位数汇率剥离、1s `MarkoutTracker`、CAS 原子 OMS、单腿防爆仓逃生阀、共享账号冲突守卫。

---

## 二、候选新能力清单（按 ROI × 复用度排序）

### 1. 组合级风控与跨引擎资金调度官（`entropy-treasury-rs` + Bot 遥控台）

- **优先级**：P0（多引擎并跑后的核心基础设施倍增器）
- **核心价值**：将风控与资金管理从“单策略视角”升级为“全账户组合视角”，降低多引擎叠加风险并提升资金周转率。
- **核心设计**：
  - **全平台净 Delta 聚合与动态对冲**：实时汇总套利、网格、刷量在所有交易所的合计净敞口（例如网格在 Bulk 持多 `BTC/HYPE` 产生的方向性 Delta，可自动向刷量引擎注入反向偏斜权重加以对冲）。
  - **跨资金池保证金均衡告警**：监控 6 个资金池的 `free_margin_ratio`，当单所保证金吃紧（`< 30%`）而另一所闲置（`> 90%`）时自动给出最优划转建议。
  - **统一 Telegram / 飞书指令遥控**：支持手机端发送 `/status`、`/pnl`、`/pause all`、`/pause vol`、`/flatten <task>`，配合告警去重与异常熔断通知。
- **启动触发条件**：三套引擎长期并发运行且资金规模扩大到 `$5,000+` 或拆分为多组子账户时。

---

### 2. 极端插针接针引擎（`perp-wick-rs`，流动性收割）

- **优先级**：P1（最贴合新兴 Perp DEX 浅盘微结构的高赔率 Alpha）
- **核心价值**：新兴 Perp DEX（Bulk、Arcus、Ondo、Lighter）相比 Binance 盘口深度薄，大户强平或大额市价单常造成瞬间 **25 ~ 150 bp** 孤立插针并在数秒至数十秒内回弹。
- **核心设计**：
  - **外围阶梯 `PostOnly` 接针单**：围绕 `Binance Fair Price + Basis` 上下外围（如 `±25 bp / ±50 bp / ±90 bp`）常驻极低频挂单，不消耗限频、平时几乎零磨损。
  - **真假跌破过滤器（关键防穿仓）**：仅当“目标 DEX 自己砸穿、而 Binance-F 价格未同步下跌”的孤立流动性事件时保留挂单；若 Binance-F 250ms 同步暴跌/暴拉，立即触发 `ToxicGuard` 急撤。
  - **接针后双路径止盈**：成交后立即评估——若对冲所（Lighter / HL）价差已锁定正利润则直接对冲锁利，否则挂短时回归限价单吃流动性溢价 + 严格时间止损。
- **启动触发条件**：通过录波观察到目标 DEX 每日存在稳定频次的 `> 25 bp` 孤立插针样本。

---

### 3. 跨品种统计套利 / 配对均值回归引擎（`perp-statarb-rs`）

- **优先级**：P1（低相关性、Delta-Neutral 稳定 Alpha）
- **核心价值**：充分利用 **0.00 bp Maker** 费率优势（Arcus 美股/指数 + Bulk Crypto），把传统 CEX 上因 8~15 bp 双边手续费无法覆盖的中短周期配对均值回归变成正 EV。
- **核心标的池**：
  - **美股/指数同板块协整配对**：`SPY vs QQQ`、`NVDA vs AMD`、`META vs GOOGL`、`MSFT vs AMZN`。
  - **Crypto 强相关配对**：`ETH vs BTC`、`SOL vs ETH`、`AAVE vs UNI`、`ARB vs OP`。
- **核心设计**：
  - 滚动协整检验（ADF / 半衰期估计）+ Kalman Filter 动态对冲比率 $\beta_t$ + 价差 Z-Score（如 `|Z| > 2.2` 建仓，`|Z| < 0.3` 止盈，`|Z| > 4.0` 或超时止损）。
  - 进出场复用 `perp-vol-rs` 的 **M2 Maker-Maker 追单执行器**，最大化保留价差收益。
- **启动触发条件**：具备 14~30 天历史 K 线 / 盘口数据完成离线协整回测且扣费后夏普 `> 2.0`。

---

### 4. 做市返佣收割机（`perp-mm-rs`，从“低磨损刷量”演进为“正收益做市”）

- **优先级**：P2（`perp-vol-rs` 的自然演进形态）
- **核心价值**：将“刷量成本中心”直接转化为“吃半点差 + 吃负费率返佣 + 免费拿积分”的现金流引擎。
- **已验证的费率返佣红利**：
  - **Bulk**：14 天 Maker 占比 `>= 0.50%` 享 **`-0.2 bp` 返佣**，`>= 2.5%` 享 **`-1.0 bp`**（Bulk 当前全所日量 `$10M~$30M`，日均 `$100k~$150k` Maker 即可触达返佣线）。
  - **Arcus**：30 天 Maker 占比 `> 1.5%` 直达 Tier 5 **`-0.2 bp` 返佣**，`> 4.0%` 达 Tier 6 **`-0.3 bp`**。
- **核心设计**：
  - 升级为多档 **Avellaneda-Stoikov 动态库存偏斜报价**（$r = P_{\text{fair}} - \gamma \sigma^2 q + \alpha_{\text{leader}}$），融合 `1s Markout` 分边动态加宽、订单簿失衡（OFI）预测与跨所库存甩仓阀。
- **启动触发条件**：`perp-vol-rs` 实盘积累足够 Cycles 数据，筛选出 `1s Markout >= -0.3 bp` 且点差结构健康的优质币种后，在独立子账户上逐步切换。

---

### 5. 美股财报 & 24/7 RWA 跨所事件套利（`perp-rwa-event`）

- **优先级**：P2（稀缺赛道护城河）
- **核心价值**：已接通 `Arcus + Lighter-RH + Entropy hl:io` 三家 24/7 美股永续所。在美股盘前盘后、财报发布瞬间、CPI/FOMC 数据窗口，三家链上预言机与盘口定价常出现几十至上百 bp 错配。
- **核心设计**：
  - 接入外部美股盘前盘后只读行情源（如 Polygon / Databento / IBKR）作为美股版 `Binance Leader`。
  - 扩展 `perp-arb-rs` Mode B 能力，支持三所美股三角基差套利与盘前盘后事件窗口动态放宽/快进快出。
- **启动触发条件**：完成外部美股盘前盘后低延迟数据源调研与成本评估。

---

### 6. 统一微结构录波与回放实验室（`tick-recorder` + Replay Lab）

- **优先级**：P1（所有高频/微结构策略的“实验基础设施”）
- **核心价值**：不再靠真金白银实盘试参。东京节点本就 24/7 连接着 5 所 L2 + Binance-F 极速流，增加一个极轻量旁路录波进程即可积累宝贵的真实跨所微结构数据集。
- **核心设计**：
  - 独立低资源进程，按日分片压缩落盘（JSONL.zst / Parquet）：记录 `ts_us`、各所 Top-5 BBO、跨所 Basis、Funding Rate 与 Binance Leader 跳变事件（预计每天仅 30~80 MB）。
  - 配套离线回放器：把历史盘口直接灌入 `SimVenue` / `vol-engine` / `arb-engine` 做参数扫描，精确评估不同 `chase_timeout_ms`、`entry_offset_bps`、`toxic_jump_bps` 下的真实 CPM 与夏普。
- **启动触发条件**：准备做精细化参数寻优、接针回测或启动 `perp-mm-rs` / `perp-statarb-rs` 之前。

---

## 三、建议沉淀与推进节奏

```text
当前阶段（观察与沉淀）
  └─ 跑稳 perp-arb-rs + perp-grid-rs + perp-vol-rs（积累真实 CPM / Markout / 资金费与共享限频数据）
        │
        ▼
下一阶段（基础强化，按需触发）
  ├─ 能力 6：tick-recorder 轻量录波（低成本先攒数据）
  └─ 能力 1：组合风控 + Telegram/飞书遥控台（资金体量扩大或拆独立子账户时）
        │
        ▼
进阶 Alpha 扩展（数据验证后择一立项）
  ├─ 能力 2：perp-wick-rs 极端插针接针（浅盘高赔率）
  ├─ 能力 3：perp-statarb-rs 0bp 美股/Crypto 配对均值回归
  ├─ 能力 4：perp-mm-rs 返佣做市机（升级刷量为正收益现金牛）
  └─ 能力 5：24/7 RWA 财报/盘前盘后跨所事件套利
```
