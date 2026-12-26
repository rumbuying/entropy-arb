# perp-arb-rs 生产运行、维护与资金扩容手册（OPERATIONS.md）

> **用途说明**：本文档是 `perp-arb-rs` 实盘系统的权威交接与运维手册。后续无论是日常巡检、排查异常，还是**追加/撤出资金、扩大仓位规模**，直接让 AI 阅读本文档即可获得完整的系统上下文与标准操作流程（SOP）。
>
> **最后更新**：2026-12-14 10:30 CST（Git 基线：`origin/codex/console-v2`）

---

## 1. 系统速查与红线边界

### 1.1 运行环境与服务
| 项目 | 详情 |
|---|---|
| 服务器 | 东京 VPS（`2 vCPU` / `7.5 GiB RAM` / Linux），至 Binance / HL / Arcus / Lighter 延迟极低 |
| 项目目录 | `/root/code/entropy/perp-arb-rs` |
| 主交易服务 | `perp-arb-rs.service`（单进程 Rust release 二进制，~22 MB 内存） |
| 监控看板服务 | `perp-arb-web.service`（Python 3.11 零依赖只读服务，`127.0.0.1:9101`） |
| 公网监控看板 | `https://taoli.coinfetcher.xyz/arb/`（Nginx Basic Auth 保护，严格只读） |
| 环境变量文件 | `/root/code/entropy/.env`（含 4 所 API Key/私钥，**严禁提交进 Git**） |
| 核心配置文件 | `/root/code/entropy/perp-arb-rs/config/strategy.toml` |
| 持久化状态文件 | `logs/carry_state.json`（Mode A 持仓）、`logs/entry_basis.json`（Mode B 成本基差）、`logs/daily_baselines.json`（跨重启日初基准）、`logs/daily_risk_basis.json`（风控日初余额与净入金）、`logs/equity.jsonl`（15s 净值快照）、`logs/trades.jsonl`（成交记录）、`logs/run-24h.log`（运行日志） |

### 1.2 绝对隔离红线（给 AI 的强制约束）
1. **绝不修改 `/root/code/entropy/entropy_arb/`** 及仓库根目录下的历史 Python 代码与配置；也不要碰宿主机上不相关的 `entropy-grid*` 等服务。
2. **Git 推送规范**：本地分支 `codex/console-v2` 与远端可能存在历史分叉（`entropy_arb/` 侧有独立提交），向 `origin/codex/console-v2` 推送 `perp-arb-rs/` 改动时，**必须先在本地提交，再通过隔离临时 worktree（`git worktree add --detach /tmp/perp-arb-push origin/codex/console-v2`）cherry-pick 后推送**，确保绝不污染 `perp-arb-rs/` 之外的任何文件。
3. **禁止对实盘资产做猜测性平仓**：任何热重启都必须保留 `logs/carry_state.json` 和 `logs/daily_baselines.json`，避免无故换仓损耗手续费。
4. **旧 Python 套利进程说明**：`PID 1096`（`console.py`）下的 `w1 (near-arcus-lighter)` 与 `w2 (sndk-rh)` 已于 `2026-12-14` 彻底停止并平仓，**禁止重新启动**（否则会与 `perp-arb-rs` 争抢 Arcus 与 Lighter 主网保证金并污染净值）。

---

## 2. 当前运行状态快照（2026-12-14 10:30 CST）

### 2.1 四所资金池与费率结构
| 资金池 | 程序 VenueId | 结算币种 | 角色与费率特征 | 当前净值（参考） |
|---|---|---|---|---|
| **Hyperliquid 统一账户** (`hl-main` + `hl:io`) | `hl-main` / `entropy-io` | USDC | 主力加密费率腿（Taker ~4.5bp）+ 美股对冲腿 `hl:io`（Taker 0.90bp，~20ms） | `~$744.27` |
| **Arcus** | `arcus` | USDC | 加密费率腿（Taker ~3.5bp）+ 美股 Maker 腿（**0.00 bp Maker**） | `~$664.92` |
| **Lighter-RH** (`chain=466324`, `acc=27904`) | `lighter-rh` | USDG | **0.00 bp Taker**，支持 `market_id >= 4095` 扩展标的（AAVE/XMR/SNDK 等）与美股兜底 | `~$425.85` |
| **Lighter 主网** (`chain=304`, `acc=761752`) | `lighter-main` | USDC | **0.00 bp Taker**，218+ 活跃加密永续，主力低成本资金费率套利池（已接入 29 流动性标的） | `~$347.38` |
| **四所合计** | — | — | 全部 5 个私/公流在线，统一由单进程管理 | **`~$2,182.42`** |

> **关键会计不变式（Hyperliquid Unified Account）**：Hyperliquid 统一账户模式下，`SPOT.total` 已实时包含所有 `hl-main` 与 `hl:io` 永续的未实现盈亏（uPnL）、资金费和手续费。因此代码中仅由主适配器 `entropy-io` 上报 `equity = SPOT.total`，`hl-main` 上报 `equity = 0.0`，两者可用保证金均为 `(SPOT.total - SPOT.hold).max(0.0)`。**切勿把 `MAIN.accountValue` 再加回去，否则会双倍计算 uPnL！**

### 2.2 当前实盘策略配置与持仓
- **Mode A（7×24 跨所资金费率 + 基差套利，主力引擎）**：
  - 当前配置：`max_active_positions = 5`、`position_notional_usd = 180.0`（上限 `$900/边`，双边 `$1,800`，约 0.82x 总净值）。
  - 当前持仓（**5/5 满仓，严格 Delta 中性 `net = 0.0000`**）：
    1. `AAVE`：`SHORT arcus / LONG lighter-rh`（`$179.9/腿`）
    2. `STRK`：`SHORT hl-main / LONG arcus`（`$180.1/腿`，距强平 `~336%`）
    3. `ONDO`：`SHORT hl-main / LONG arcus`（`$180.0/腿`，距强平 `~367%`）
    4. `TRUMP`：`SHORT lighter-main / LONG hl-main`（`$179.9/腿`，距强平 `~168%`）
    5. `ADA`：`SHORT lighter-main / LONG hl-main`（`$179.9/腿`，距强平 `~170%`）
  - 实时组合加权年化：`+49.5%`（历史均值 `+31.0%`），预估日化资费收入 **`+$1.22/天`**。
- **Mode B（美股正盘 20ms 低延迟狙击，工作日增强引擎）**：
  - 标的与 Mode A **100% 互斥**：`NVDA / AAPL / GOOGL / SNDK / MU`（`Arcus 0bp Maker -> Entropy hl:io 0.90bp Taker`）。
  - 仅在 **美东周一至周五 `09:30–15:50 ET`（北京时间冬令时 `22:30–04:50` / 夏令时 `21:30–03:50`）** 主动开仓；盘前/盘后/休市与收盘前 10 分钟 MOC 集合竞价窗口（`15:50–16:00 ET`）自动切换 `reduce_only`。
  - 当前单笔报价 `$35`，单票持仓上限 `$70`。

---

## 3. 核心策略理念与实战铁律

### 3.1 为什么采用 Dual-Mode（资金费率为主 + 美股正盘为辅）
经过早期 48+ 小时实盘迭代，我们得出以下不可逆的微观结构结论：
1. **纯高频加密 Maker-Taker 在小体量下打不过毒流**：在 Arcus 对主流加密币做 0bp Maker、去 HL/Lighter 对冲时，订单簿常被延迟 `<5ms` 的跨所高频吃单者（Toxic Flow）逆向收割，即便加上 Binance 5.6ms 领先指标，净 Markout 仍偏负。
2. **跨所资金费率套利（Mode A）具备结构性正期望**：不同 DEX（Hyperliquid / Lighter 主网 / Lighter-RH / Arcus）的散户持仓结构差异极大，导致同一中小市值永续合约长期存在 **20%–100%+ 年化的持续资金费率差**。只要用 24h/72h 历史费率滤掉 1 小时假尖峰、严控进场基差和手续费回本周期（`<= 48h`），就能稳定赚取时间价值，且不与 5ms 高频拼微秒速度。
3. **0 费率 Lighter（主网 + RH）是收益放大器**：Lighter 双链 Taker 费用均为 `0.00 bp`，把来回双边手续费成本压低一半以上，让 `20%–35% APR` 的平稳机会在几小时内即可回本。
4. **美股正盘（Mode B）作为工作日低相关性补充**：仅保留盘口最深、同为 USDC 结算（无 USDG 折价噪音）的 5 只美股，在流动性最充沛的正盘时段靠 `Arcus 0bp -> hl:io 0.90bp` 吃基差回归，且配合 `Entry-Basis` 铁底杜绝亏损平仓。

### 3.2 Mode A 核心交易规则（`crates/arb-engine/src/carry.rs`）
- **选币与评分**：每 `300s` 批量拉取 4 所实时费率 + 24h/72h 历史费率，过滤条件：
  - 实时年化差 `>= 20%`（`min_entry_apr_pct`）且历史均值年化差 `>= 15%`（`min_hist_apr_pct`）；
  - 进场逆向基差 `>= -15 bp`（`max_entry_adverse_basis_bps`）；
  - 费用回本时间 `<= 48 小时`（`max_payback_hours`）；
  - 双边盘口前三档深度 `>= 1.25 × position_notional_usd`，单腿点差 `<= 15 bp`，24h 成交量 `>= $50,000`。
- **执行原子性**：开平仓一律**先执行非 Lighter 腿（HL/Arcus）**，确认成交后再以 `0.00 bp` 执行 Lighter 腿；若第二腿失败立即自动原子回滚第一腿，杜绝裸露单边敞口。顺序建仓间隔 `16s`（`entry_spacing_sec`），严格避开 HL 与 Arcus 的 10 秒滴灌限频。
- **自动退出与换仓规则**：
  - **基差止盈**：持有期间若平仓基差反赚 `>= +25 bp`（`take_profit_basis_bps`）且扣费盈利，直接锁定利润平仓并释放槽位（实盘 `XMR` 已验证此路径单笔赚 `+26.28 bp + 资费 = +$1.97`）；
  - **费率衰减退出**：持仓满 `8 小时`（`min_hold_hours`）后，若实时与历史综合 APR 均跌破 `6%`（`exit_apr_pct`），自动平仓并换入当前最高分候选；
  - **费率反转保护**：若综合 APR 跌破 `-10%`（`flip_exit_apr_pct`），无视最短持仓时间立即止损退出。
- **15 秒单腿防爆仓熔断阀（零额外 REST 开销）**：
  - 虽然组合是 Delta 中性的，但极端单边拉盘（如空腿暴涨 `+100%`）仍可能击穿单一交易所的空头保证金导致单腿强平。
  - 引擎每 `15s` 独立调度安全检查。拉取费率历史和等待开仓间隔时仍能检查，已在执行的双腿下单、对冲或撤单完成后才可执行下一次操作。检查间隔超过 20 秒会记录 `[CARRY-GUARD] delayed`。检查覆盖 4 条硬红线，任一触发立即双腿同步市价平仓并冷却该币 1 小时：
    1. 空腿较开仓价上涨 `>= 45%`（`max_adverse_move_pct`）；
    2. 多腿较开仓价下跌 `>= 45%`；
    3. 任一腿链上真实强平距离 `< 45%`（`min_liq_distance_pct`）；
    4. 任一交易所可用保证金比例 `< 22%`（`emergency_free_margin_ratio`），优先平掉该所浮亏最重的头寸释放保证金。

### 3.3 交易所限频与工程护栏
- **Hyperliquid 写配额**：每 `$1` 成交额换 1 次写额度；超额后会跌入 `1 次 / 10 秒` 滴灌模式。程序启动时自动查 `/info userRateLimit`，若配额紧张自动跳过 `updateLeverage` 写操作。
- **Arcus `account_empty` 限频**：低成交量账户限频 `1 单 / 10 秒`，适配器内置 `10.5s` 节拍器；Mode A 频率极低完全不受影响。
- **Lighter 双链并发签名**：Lighter-RH（`466324`）与 Lighter 主网（`304`）共享官方 `v1.0.16` Go `.so`（支持 `int64` `market_id >= 4095`），通过进程级 `CGO_LOCK` 串行化 FFI 调用；各自独立限频 `34/min`（其中 `12/min` 专留给紧急对冲与平仓）。

---

## 4. 日常维护与巡检方案（SOP）

### 4.1 一键体检命令（建议每天或每次改动后执行）
```bash
# 1. 服务存活与最近核心日志
systemctl is-active perp-arb-rs.service perp-arb-web.service
tail -n 120 /root/code/entropy/perp-arb-rs/logs/run-24h.log | grep -E "STATUS|CARRY|ERROR|HALT|BACKOFF|SAFETY" | tail -n 25

# 2. 接口核对 4 所净值、当日真实盈亏、5 组 Carry 持仓与强平距离
curl -sS http://127.0.0.1:9101/api/state | python3 -c "
import sys, json
d = json.load(sys.stdin)
print('EQ:', d['equity']['current_total_usd'], 'run_delta:', d['equity']['delta_usd'], 'dd:', d['equity']['max_drawdown_usd'])
print('DAILY:', d['daily']['pnl_usd'], 'bps:', d['daily']['pnl_bps'], 'dd:', d['daily']['max_drawdown_usd'])
print('VENUES:', {k: v['current'] for k, v in d['equity']['venues'].items()})
c = d['carry']
print('CARRY:', len(c['active_positions']), '/', c['max_active_positions'], 'ntl:', round(c['portfolio_notional_usd'],1), 'w_live:', round(c['weighted_live_apr_pct'],1), '% est_day: $', round(c['est_daily_usd'],2))
for p in c['active_positions']:
    print(' ', p['symbol'], p['short_venue'], 'S /', p['long_venue'], 'L | ntl=', round(p['notional_usd'],1), 'short_mv=', round(p.get('short_move_pct') or 0,1), '% liq_dist=', p.get('min_liq_dist_pct'))
"
```

### 4.2 健康判据清单
| 指标 | 正常标准 | 异常动作 |
|---|---|---|
| 服务状态 | `perp-arb-rs` 与 `perp-arb-web` 均为 `active` | 查 `journalctl -u perp-arb-rs -n 50` 或 `logs/run-24h.log` |
| 持仓 Delta | `[STATUS]` 中所有 Carry 币 `net:+0.0000` | 若单腿残余 > `$5` 持续超过 1 分钟，查最近开/平仓回滚日志并手动补齐/平掉 |
| 强平距离 | 看板 `距强平` 均 `> 80%`（或 `安全/<1x`） | 若接近 `50%` 需确认单所可用余额；`< 45%` 程序会自动平仓 |
| 资金费率收益 | 组合加权年化 `> 20%`，且每周总净值稳步抬升 | 若某所资金持续吃紧导致高息币开不出，需跨所调拨 USDC |
| 日志体积 | `logs/run-24h.log` / `equity.jsonl` 定期留意磁盘占用 | 超过 ~100MB 时归档到 `logs/archive-YYYYMMDD/`，但**保留 `carry_state.json` 与 `daily_baselines.json`** |

### 4.3 安全改配置 / 升级代码 / 热重启步骤
```bash
# 仅改 strategy.toml 时（不改 Rust 代码）：直接热重启，持仓自动无缝恢复
systemctl restart perp-arb-rs.service

# 改了 dashboard/server.py 或 index.html 时：
python3 -m py_compile /root/code/entropy/perp-arb-rs/dashboard/server.py && systemctl restart perp-arb-web.service

# 改了 Rust 代码时（务必离线测试 + release 编译，零警告后热重启）：
cd /root/code/entropy/perp-arb-rs
PATH=/root/.cargo/bin:$PATH CARGO_HOME=/root/code/entropy/perp-arb-rs/.cargo-home cargo test --offline --workspace
PATH=/root/.cargo/bin:$PATH CARGO_HOME=/root/code/entropy/perp-arb-rs/.cargo-home cargo build --offline --release --bin arb-bot
systemctl restart perp-arb-rs.service
```

### 4.4 紧急全平命令（仅极端需要退出全部仓位时使用）
```bash
systemctl stop perp-arb-rs.service
cd /root/code/entropy/perp-arb-rs
./target/release/arb-bot --flatten-legacy --config config/strategy.toml --env-file ../.env
# 注：当前 --flatten-legacy 覆盖 Arcus / Entropy / HL-Main / Lighter-RH；
# 若 Lighter 主网也有持仓，需同步检查并在平仓后核对 4 所仓位均为空。
```

---

## 5. 后续资金变动（加钱 / 撤资 / 跨所调拨）标准操作手册

> **核心须知**：当前程序采用**固定美元名义额配置**（安全优先）。**你往交易所存钱后，程序不会自动放大下单金额**，多存的钱只会作为闲置保证金自动提升安全垫；必须按下面 SOP 同步调整配置并校准盈亏基准。

### 5.1 各所入金配比建议（避免木桶短板）
因为费率套利必须**跨所一多一空**，如果只往单一交易所存大钱，对手所保证金不够会卡住开仓。建议后续入金尽量保持以下目标比例（允许 ±5% 浮动）：

| 资金池 | 建议占比 | 理由 |
|---|---|---|
| **Hyperliquid 统一账户** | **35%** | 币种最全、深度最好，同时支撑 Mode A 主力对手腿 + Mode B 美股 `hl:io` |
| **Lighter 主网** | **30%** | **0.00 bp Taker** + 218+ 加密合约，高息费率差最密集，性价比最高 |
| **Arcus** | **25%** | 与 HL/Lighter 费率分化大，同时是 Mode B 美股 0bp Maker 资金池 |
| **Lighter-RH** | **10%** | 0.00 bp Taker，专门吃 `AAVE/XMR` 等稀缺扩展标的及美股兜底（注意其计价为 USDG） |

> **跨所不平衡时的自动再平衡提醒**：长期跑单边行情后，盈利腿的交易所资金会变多、亏损腿的交易所资金会变少（总净值不变，但保证金发生单向漂移）。当任意主力所余额跌破目标占比的 **60%** 时，建议把富余所的 USDC 划转一部分过去补齐。

### 5.2 分档扩容参数参考表（按四所总净值 `E` 查表）

安全原则：
- **总单边名义仓位**控制在总净值的 **`40% ~ 55%`**（即双边总名义 `0.8x ~ 1.1x`，保证各所自由保证金常年在 `50%+`，单腿强平距离 `> 120%`）；
- **优先增加槽位数（分散币种），其次适度提高单腿金额**——因为 `carry.rs` 强制要求盘口前三档深度 `>= 1.25 × position_notional_usd`，中小币单腿过大容易滑点激增或被深度过滤器拒掉。

| 四所总资金 `E` | Mode A `max_active_positions` | Mode A `position_notional_usd` | Mode A 总单边敞口（占 `E`） | Mode B 单笔 / 单票上限 | `[risk]` 推荐同步调整 |
|---|---|---|---|---|---|
| **`$2,200`** *(当前)* | `5` | `$180` | `$900` (41%) | `$35 / $70` | `max_net=220`, `max_global=500`, `daily_loss=25` |
| **`$5,000`** | `7` | `$320` | `$2,240` (45%) | `$60 / $120` | `max_net=400`, `max_global=1000`, `daily_loss=60` |
| **`$10,000`** | `9` | `$500` | `$4,500` (45%) | `$100 / $200` | `max_net=650`, `max_global=1800`, `daily_loss=120` |
| **`$20,000`** | `12` | `$750` | `$9,000` (45%) | `$150 / $350` | `max_net=1000`, `max_global=3000`, `daily_loss=240` |
| **`$50,000+`** | `15+`（需代码升级分层） | 大币 `$2,500` / 中小币 `$800` | `~$20k–$25k` | `$250 / $600` | **见下方 5.4 大资金升级路线** |

> **注意**：`[risk].max_net_exposure_usd` 是针对**单币净敞口（未对冲残差）**的硬熔断阈值，必须略大于单腿名义额 `position_notional_usd`（建议 `>= 1.25 × position_notional_usd`），否则开仓第一腿刚成交尚未打完第二腿的瞬间就可能误触净敞口告警！`daily_loss_limit_usd` 建议维持在总资金的 **`1.0% ~ 1.5%`**。

### 5.3 入金 / 加仓标准 5 步 SOP（以后加钱直接照此执行）

当你往交易所充值后，**只需告诉我：「我往 XX 所充了 X,XXX USDC，请按 OPERATIONS.md 处理并扩容」**，AI 将严格按以下 5 步执行：

1. **到账核验**：
   通过 `/api/state` 或各所只读 REST API 确认 4 所新余额均已到账，核算出每一所精确的净入金增量 `Δ_venue`（美元，精确到 4 位小数）。
2. **核对日初余额和净入金**
   - 确认 `entropy-ledger` 已按实际账户、时间、类型和金额记录该笔资金变动，避免重复记账。保留 `daily_baselines.json` 的日初值和原始净值记录，手动把入金加到日初值会重复扣减。
   - `perp-arb-web` 每 5 秒检查账本和日初基准的变化，无需打开网页。核对 `logs/daily_risk_basis.json` 的上海日期、资金池和净入金。新资金池第一次快照已包含的初始入金不再扣除。
   - 等待引擎下一次账户同步，核对 `/api/state` 的 `daily.pnl_usd` 和 `health.risk_snapshot.daily_pnl_usd`。同一快照应一致到美分。日志中的本次启动以来收益仍可独立查看。
   - 账本读取失败时保留最近一次成功发布的文件。若出现 `[DAILY-BASIS]`，先核查网站进程、账本和当日基准。缺少有效文件时进程保留当日已知值，首次启动或跨日会暂用首次同步的余额，待文件恢复后自动校正。
3. **检查流动性与扩充候选池**：
   若单腿 `position_notional_usd >= $500`，先用脚本实时抽检候选币在 4 所的前三档盘口深度；必要时从 Lighter 主网 / HL / Arcus 补充更多高流动性大中市值币种到 `[[carry.candidates]]`。
4. **更新参数并热重启**：
   按 **5.2 分档表** 更新 `config/strategy.toml` 中的：
   - `carry.max_active_positions`、`carry.position_notional_usd`
   - `risk.max_net_exposure_usd`、`risk.max_global_exposure_usd`、`risk.daily_loss_limit_usd`
   - 必要时同步调整 Mode B 的 `quote_notional_usd` / `max_position_usd`
   然后执行 `systemctl restart perp-arb-rs.service`（保留 `logs/carry_state.json`，已有老仓位保持不动、不产生无谓换仓费用，新空出的槽位将按新规模自动补仓；老仓位在未来自然止盈/轮换后再按新规模重开）。
5. **60 秒实盘验收并提交 Git**：
   等待 60 秒确认新槽位按新规模建仓完成、`net = 0.0000`、强平距离 `> 100%`、看板盈亏与最大回撤正常，最后更新本文档快照并经隔离 worktree 推送至 `origin/codex/console-v2`。

### 5.4 大资金升级路线（总资金达到 `$20,000+` 时触发）
当资金规模跨过 `$20,000` 后，单纯把所有币的 `position_notional_usd` 统一拉大，会遇到中小币盘口深度瓶颈和吃单滑点放大。届时 AI 应按以下 3 项升级 `perp-arb-rs`：
1. **分档定仓（Tiered Sizing）**：在 `CarryCandidateConfig` 中增加 `max_notional_usd`（或按 24h 成交量与盘口深度自动分档），例如 `BTC/ETH/SOL/HYPE/XRP/DOGE/BNB/AAVE` 单腿给 `$2,000–$5,000`，`TRUMP/ONDO/STRK/ADA` 等中小币单腿限制在 `$600–$1,000`。
2. **拆单执行（Multi-Slice / TWAP Entry & Exit）**：大单按每笔 `$500` 分 3–6 切片、间隔 10–15 秒吃单，既避免一次性打穿薄盘口，又完美兼容 HL/Arcus 限频。
3. **动态净值定仓 + 原生出入金流水（`logs/capital_flows.jsonl`）**：让看板原生读取出入金时间戳与金额，做到随时充值/提现、真实收益率（TWR）与绝对盈亏永远自动精准对齐。

### 5.5 减资 / 提现安全规范（重要！）
如果你计划从某交易所提现大额资金，**切忌在满仓状态下直接把可用余额提光**（一旦提现把可用保证金率打到 `< 22%`，15 秒防爆仓熔断阀会立刻市价强平该所仓位！）。正确顺序：
1. 先告诉我计划从哪个所提多少钱；
2. 提前在 `config/strategy.toml` 调低 `max_active_positions`（或手动先平掉该所 1–2 个低息仓位）并确认该所提现后的剩余可用保证金率仍 `>= 35%`；
3. 完成提现后，反向执行 **5.3 的基准校准**（扣除 `-Δ_venue`）并调小风控与仓位参数。
