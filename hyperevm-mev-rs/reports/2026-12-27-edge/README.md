# Entropy 链上机会验证 · 2026-12-27

**先保留东京节点和现有资金安排。** 本次新增两个只读 Rust 程序，沿用 9edab76 的清算出价函数和风险门槛。新增程序不读取签名密钥，不发交易，不启动或重启线上服务。区块、日志和盘口均来自公开接口。时间以北京时间为准。

## 生产记录

10:35 前后，生产仓库与本地同步基线均为 9edab76。生产机做市与交易所适配目录存在未提交改动，未覆盖。四个清算服务运行中，本轮进程均未重启。Base、HyperEVM 打开实盘开关，看板各显示 0 次成交。Arbitrum、Polygon 为模拟。Base 对账文件共 16 条，10 条缺少定价，4 条在白名单外，2 条债务较小。HyperEVM 有 1 条小额，Arbitrum 有 2 条部分还款较小，Polygon 仅见游标。各自起始时间不同，不能由此推算全市场机会数或漏单率。生产明细保存在本地忽略目录，未将账户和借款人信息写入报告。

## Base 事件报价

[Base 逐块结果](cbbtc.csv) · [USDS 逐块结果](usds.csv) · [东京计时](tokyo.csv) · [金库预览](vault.json)

从 [397 条清算样本](../2026-12-26-base-liquidation/samples.csv) 提取全部 214 条 cbBTC/USDC 记录，按区块去重得 175 个 B。每块双向询价 100、500、2500 USDC。先按 B 的情景净额选一个方向和金额，再在 B+1 和 B+5 对原路径复核。共 3,150 条独立路径报价，包含重复涉及同一历史状态的观测。相邻清算可能属于同一波行情，不能把候选相加推算收益。

| 样本 | B 达标区块 | 原路径 B+1 达标 | 原路径 B+5 达标 |
| --- | ---: | ---: | ---: |
| cbBTC，175 块 | 11 | 3 | 0 |
| USDS，33 块 | 0 | 未取样 | 无初始候选 |

11 个区块均在 12 月 3 日和 5 日。例子见 [区块 65502081](https://basescan.org/block/65502081)。在 Aerodrome 买 cbBTC 再卖给 Uniswap，投入 2,500 USDC 时兑换差额约 +11.39，下一块 +22.83，第五块 −12.31。后两次都是独立重报价。无法证明两个时点之间持续存在价差，或清算导致了价差。

- 每次使用区块哈希和 requireCanonical 固定两次 Multicall 的状态，检查区块号。使用对应池子的 QuoterV2，Aerodrome 参数为 tick spacing，合约使用该块实际费率。输入、输出和中间量使用代币原始单位，毛差额扣池费和流动性冲击。
- Gas 采用区块头 baseFeePerGas。同一节点的合约模拟曾返回零基础费，而区块 65502081 的区块头为 8,516,614 wei。ETH 价格取当时 WETH/USDC 池。默认假设 700,000 gas、额外费用 0.05 USDC，执行器按 35% 出价预算和 2 gwei 优先费上限计算，至少剩 2 美元。额外费用仅为情景占位，需按实际 L1 数据费、借款费和失败成本重估。尚未验证原子合约、排序、借款额度和成交。
- 在区块 75,131,166–75,563,165 的 Spark PSM3 事件里筛选 USDC 与 USDS 直接兑换且 USDC 腿至少 1,000 的 33 个区块。PSM3 与 Uniswap、Aerodrome 两个池子分别双向报价，B 和 B+5 共 792 条。B 最优毛差额仍为 −0.006713 USDC。只支持直接持有 USDC 的 PSM pocket，切换托管时拒绝计入。没有把 sUSDS 当作 USDS。
- [Spark PSM3](https://github.com/sparkdotfi/spark-psm/blob/master/src/PSM3.sol) 的预览还需核对可用库存。[ERC-4626](https://eips.ethereum.org/EIPS/eip-4626) 另设 USDC 金库预览，检查 asset，按可选 owner 读取 maxRedeem。即使有预览，仍不能据此假定可立即赎回。样本使用 [Morpho 文档示例](https://docs.morpho.org/developers/earn/tutorials/assets-flow/)。

## 延迟与下一步

东京机器经公共节点用复用的 HTTPS 连接做了 12 轮只读计时，从已知区块号开始，依次读取区块头、六次买入批量报价和六次卖出批量报价。中位数 50.88 ms，范围 40.85–70.26 ms。该测量用 JSON-RPC batch，与 Rust 程序的合约 Multicall 不同。未包含订阅抵达、签名、发送和入块。桌面真实订阅短测捕获 PSM 事件 75747926，首轮 725 ms，复查时已过去四块。测试时将触发额降至 1 USDC 以验证流程，默认仍为 10,000。不能用桌面计时代表东京服务。

下一步先积累东京相同程序的事件抵达、完成询价和当时链头数据。重点观察波动期，核对限流跳过、撤回日志与原路径存活。只有出现可复核的延迟后正净额样本，才值得继续做分叉上的整笔原子成交模拟。本轮不建议添置机器或开通实盘。

## 现货对冲、质押和利率

[公开行情快照](carry.json) 同时读取 [Hyperliquid 现货与永续深度](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/info-endpoint)、[资金费](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/funding)、[Kinetiq 铸造汇率](https://kinetiq.xyz/docs/integration) 和 [Boros 市场](https://docs.pendle.finance/boros-dev/Backend/api)。500 USDC 现货预算，空头保证金另计。两腿取共同最小精度，按同量买卖走完盘口，单边吃单费分别假设 7 和 4.5 bp。

| 标的 | 过去 168 小时累计资金费 | 进出成本折算 | 若重复该费率且基差不变 |
| --- | ---: | ---: | ---: |
| HYPE | 19.37 bp | 24.60 bp | −0.26 USDC |
| PURR | 77.59 bp | 84.91 bp | −0.37 USDC |

以上使用当前现货中间价近似资金费名义价值，未计保证金成本、价格路径、双腿成交间隔和强平。kHYPE 三个池子均折价，未计赎回排队及费用。Boros HYPE 市场返回 24 小时成交量为零。两个来源都只作观察，没有并入收益。

## 复现

从 hyperevm-mev-rs 目录执行。历史模式需要支持 EIP-1898 和历史状态的 Base RPC，默认读取 base.toml 的公共冷节点。可以单独设置 BASE_EDGE_RPC 和 BASE_EDGE_WS。无需加载交易账户环境变量。

```sh
cargo build --locked --bin base_edge --bin carry_watch
cargo test --workspace --locked -- --include-ignored
python3 -m unittest discover -s scripts
python3 -m unittest discover -s dashboard  # Python 3.11+

# 实际日志触发，按市场和区块合并。输出到标准输出，错误与计数在标准错误。
target/debug/base_edge --recent-blocks 3 --through-block 65502082 --swap-min-usdc 1000
BASE_EDGE_WS=wss://base-rpc.publicnode.com target/debug/base_edge --watch-secs 60 > watch.jsonl
target/debug/base_edge --market usds
target/debug/base_edge --vault 0x050cE30b927Da55177A4914EC73480238BAD56f0
target/debug/carry_watch --usdc 500

# 按已归档的样本集合重跑。不要跨轮追加到同一个文件。
dir=reports/2026-12-27-edge
blocks=$(tail -n +2 "$dir/cbbtc.csv" | cut -d, -f1 | paste -sd, -)
target/debug/base_edge --blocks "$blocks" > btc.jsonl
python3 scripts/edge_report.py btc.jsonl --csv btc.csv
blocks=$(tail -n +2 "$dir/usds.csv" | cut -d, -f1 | paste -sd, -)
target/debug/base_edge --market usds --blocks "$blocks" --offsets 0,5 > usd.jsonl
python3 scripts/edge_report.py usd.jsonl --csv usd.csv
```

监听为单任务、无排队模式，繁忙或间隔小于 250 ms 的不同触发写入 skipped。发生订阅断开会退出，未实现自动断线补录，缺口需用历史区间另行核对。触发源记录该市场该块第一条符合条件的事件，不能作为全量清算数据源。报告工具按区块哈希剔除撤回的触发，遇重复记录报错。跨区块的同一交易意图尚未合并。

## 验收记录

- Rust 工作区 56 项通过，含 3 项访问 Base 归档节点的测试。新增测试覆盖历史块哈希报价、PSM 事件及库存、覆盖不同池费接口的调用数据、负向交易量、盘口深度、资金费缺失和重复。
- 报表与样本 5 项测试通过。原看板对账 2 项通过。本机 Python 3.9 用 tomli 兼容 tomllib，未更改看板依赖。
- 单独与前次直接调用 Quoter 的 258 组结果对照，中间 cbBTC 数量及最终 USDC 数量按最小单位全部一致。已经从原始记录逐项核对 175 + 33 行输出。区块 65502081 的回归测试固定了三次报价的准确输出。
