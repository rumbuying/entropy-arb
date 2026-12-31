# Entropy Platform · 全局待办与运维追踪清单 (TODO)

> **最后更新**：2026-12-31 19:16 CST  
> **定位**：跨会话汇总当前仍需人工介入/拍板的阻塞项、正在自动跑数据的观察项、以及已沉淀的远期规划，便于随时回顾与推进。

---

## 一、卡在人工操作 / 拍板项（高优先级）

### 1. [ ] Base 清算热钱包补充 ETH Gas（解锁 `60 gwei` 大户竞价）
- **背景**：[hyperevm-mev-rs/crates/mev-scanner/src/executor.rs](hyperevm-mev-rs/crates/mev-scanner/src/executor.rs) 已上线余额自动限幅保护，避免余额不足报 `insufficient funds`。
- **现状**：Base 热钱包 `0x5ba92fbcF76cD31B0eC03490dBc497b0A881186d` 当前余额仅 `0.009762 ETH (~$15.93)`，受限幅保护 Aave 单最高仅能出 `~10 gwei`（Morpho `~18 gwei`）。
- **动作**：向该地址在 **Base 主网** 补充至 **`0.08 ~ 0.10 ETH`**。到账后**无需重启**，下次触发自动解锁完整 `60 gwei` 竞价。

### 2. [ ] 刷量 Route B + C 配置 3 家独立子账户并切换上线
- **背景**：[perp-vol-rs](perp-vol-rs/) 已完成 Route B（Lighter + Bulk 0bp 单所纯做市 M5）+ Route C（PopDEX 1bp ↔ Lighter 0bp 正边缘高速刷量）离线 1s 回放标定、代码实现、50 项测试与独立 DRY-RUN 验证；预置配置在 [perp-vol-rs/config/vol-dedicated.toml](perp-vol-rs/config/vol-dedicated.toml)（4 条互斥任务默认全部 `PAUSED`）。
- **动作**：
  1. 复制 [perp-vol-rs/.env.example](perp-vol-rs/.env.example) 为 `/root/code/entropy/perp-vol-rs/.env`，填入 3 家独立子账户密钥并入金：
     - **Lighter**（必须确认为 **Standard 0/0bp 档位**，独立 API Key Index）：`VOL_LIGHTER_*`，建议初期 `$600 ~ $1,000`
     - **Bulk**（新建独立钱包，注意根 `.env` 里旧的 `VOL_BULK_OWNER` 与套利/网格主账号相同）：`VOL_BULK_*`，建议初期 `$300 ~ $500`
     - **PopDEX**（独立钱包 + Agent Key）：`VOL_POPDEX_*`，建议初期 `$300 ~ $500`
  2. 先做一次 DRY-RUN 验证权益与 0bp 档位，再将 `perp-vol-rs.service` 指向 `config/vol-dedicated.toml`（且 `--env-file /root/code/entropy/perp-vol-rs/.env` 排在根 `.env` 之前）。
  3. 灰度放量：先启动 `lighter-mm-0bp`（`$200` clip）观察 6~24h（目标实盘磨损 `< 0.5bp`），再依次启 `bulk-mm-0bp` 与 `popdex-lighter-c1/c2`，稳定后将 clip 放大至 `$350 ~ $500`。

### 3. [ ] 网格越界保护「方案一 Live」拍板开启
- **背景**：[perp-grid-rs](perp-grid-rs/) 跨所动态合约保护（方案一 Live）代码修复、回测验证与上线已完成，当前 3 个网格仍保守保持关闭/影子模式：
  - `g-66da71e2`（HL ZEC，`HOLDING_ONLY`）：`overlay_mode = off`
  - `bulk-hype-long`（Bulk HYPE，`HOLDING_ONLY`）：`overlay_mode = off`
  - `bulk-btc-long`（Bulk BTC，`RUNNING`）：`overlay_mode = shadow`
- **动作**：拍板先为哪个网格切 `Live`、设置隔离保证金预算（若同时给 Bulk 的 BTC/HYPE 在 HL 端开启对冲，需先检查/补充 HL 独立网格钱包可用保证金）。

### 4. [ ] `/root/code/Pendle` 仓库收尾（11 commits 未 push + 重复密钥清理）
- **现状**：
  - `/root/code/Pendle` 本地 `main` 领先 `origin/main` 11 个提交（含 Market Intel 全链上线），同时工作区存在未提交的 Android 原生端 WIP（`apps/android/`、`docs/android-native.md` 等），本次未动该仓库。
  - 根目录残留 `/root/code/Pendle/LP.pem`（与 `~/.ssh/lp_deploy.pem` 重复）。
  - 策略状态：2 个 Pendle 策略 + 1 个 Boros 策略目前保持 `paused`。
- **动作**：确认 Android WIP 去留后决定是否 `git push` `Pendle`、确认删除根目录重复 `LP.pem`；按需登录 `newlp.coinfetcher.xyz` 查看 Admin 健康页、清理剩余历史 `boros_arb_snapshots.raw`、或在「数据源配置」填入免费 **Envio Token**。

---

## 二、正在自动运行观察（暂无需干预，达标后再评估）

- [ ] **套利基差「入场二评」样本积累**（[perp-arb-rs](perp-arb-rs/)）：
  - 出场逻辑已切实盘 `exit_live`（`basis_convergence_tp`），19 组活跃仓正常运行。
  - 入场二评已修复 24h 资费口径，待跑满观察周期（≥14 天且 `unique_position_cycles >= 100`）后用 [perp-arb-rs/scripts/basis_replay.py](perp-arb-rs/scripts/basis_replay.py) 评估是否实盘开启入场过滤。
- [ ] **Polygon 清算 Shadow 持续观察**（[hyperevm-mev-rs/config/polygon.toml](hyperevm-mev-rs/config/polygon.toml)）：
  - HyperEVM / Base / Arbitrum 三链均已 Live；Polygon 因同块预言机尾随较卷，保持免费只读 Shadow，累计足够样本后再评估是否部署合约。
- [ ] **Hyperliquid 做市 (`hl-mm-rs`) 持续观测**：
  - 观察 `io-maker`（美股正盘 `21:30–05:00 CST`）与 `alt-spike` 实盘表现；视 `io:SNDK` 表现决定是否将 1-tick 噪音门槛回调至 `1.0bp`。

---

## 三、已沉淀待立项 / 条件触发项（中远期）

- [ ] **现期资费套利（Spot + Perp）**：待总资金扩至 `$20k+` 或专划稳健底仓时，优先从 Backpack 统一账户或 Binance/Bybit 统一账户切入并入 `perp-arb-rs` Mode A。
- [ ] **套利资金池调拨与大资金扩容**：轻度调拨参考 `LRH -> Backpack ~$80`（非紧急）；后续大额加资/提现统一遵循 [perp-arb-rs/OPERATIONS.md](perp-arb-rs/OPERATIONS.md)。
- [ ] **组合级风控与资金控制面（`entropy-control` / `entropy-treasury`）**：多引擎净 Delta 聚合对冲、全平台保证金均衡告警、Telegram 指令遥控（详见 [ROADMAP.md](ROADMAP.md)）。
- [ ] **其他候选 Alpha 策略储备**：极端插针接针（`perp-wick-rs`）、0bp 跨品种统计套利（`perp-statarb-rs`）、预测市场套利（详见 [ROADMAP.md](ROADMAP.md) 与历史调研报告）。

---

## 四、最近已完成项（2026-12-31）

- [x] **修复 `entropy-mm-watch` 内存防 OOM**（`/opt/entropy-mm-watch/{watch,model,report,twin,test_lab}.py`）：将内存热窗收紧至 65 分钟 + 小时级聚合缓存 + SQLite 主键范围按需回溯 + `PRAGMA cache_size=-2048` + `events` 保留 24h + 定时 `gc.collect()`/`malloc_trim(0)`；实盘匿名堆从 `259 MB`（`165 MB` RSS + `94 MB` Swap，cgroup `99.4%`）降至 **`31.7 MB`**（`0 kB` Swap，cgroup `81.4 MB / 240 MB`），`test_lab.py`（10/10）、`verify.py`、`verify_route_b.py` 全过。
- [x] **完成刷量 Route B + C 标定、实现与 DRY-RUN 验证**（[perp-vol-rs](perp-vol-rs/)，50/50 单测通过）。
- [x] **完成 `entropy` 仓库多模块分块提交并推送 `origin/codex/console-v2`**（覆盖 `hyperevm-mev-rs`、`perp-arb-rs`、`entropy-ledger`、`entropy-home-portal`、`perp-grid-rs`、`perp-vol-rs` 及本 `TODO.md`）。
