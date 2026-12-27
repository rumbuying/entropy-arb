# Base 清算后套利和小额实盘

基础单元 `base-edge.service` 默认只读，生产叠加 `pilot.conf` 后启动独立实盘钱包，原清算服务不变。看板入口为 `/mev/?chain=base`。初次启动回看 1,200 个区块，页面的 24 小时为滚动窗口，刚启动时只包含已覆盖的时段。

- 实时订阅 Morpho 指定市场和 Aave V3 的 cbBTC 抵押、USDC 债务清算，以及 Aerodrome 和 Uniswap 两个目标池单笔 USDC 腿至少 1,000 的换币。换币用来观察延迟和背景价差。每个区块只计一次，日志核对时清算优先。
- 首次报价固定区块哈希，100、500、2,500 USDC 双向。采用 Base 配置的出价预算和 2 美元门槛，假设 700,000 gas 和额外 0.05 USDC。报价耗时包含首次报价重试，不包含后续链头检查。到达延迟由本机时间减去区块时间戳，受时钟误差影响。
- 每 45 秒从上次游标重叠 32 块核对，最新保留 10 块等待复核。页面只统计核对过的区块。重连和补录依赖公共 RPC 保留日志与历史状态，不保证完整。检测到新区块哈希时丢弃旧结果。进程退出后自动恢复，审计游标与待复核事件同一事务提交。积压时每 5 秒追加一批，历史报价每 5 秒至多处理一个区块。
- B+1、B+5 对同方向同金额复核，候选为按 B 选择的最优情景净额。历史补录与实时分开，无法证明连续存活、原子成交或实际收益。复核前或数据缺失时幸存数是下界。状态文件每 5 秒原子替换，30 秒失效。订阅、审计和重试异常在看板和 journal 显示。SQLite 仅存摘要，保留最多 7 天或 10,000 个区块。

## 2026-12-27 小额实盘

- 仅接受实时 Morpho、Aave、两池大额换币的完整双向报价。历史补录无法触发签名。初始模拟净额至少 2 美元，链上结算要求至少增加 2.25 USDC（未扣 Gas）。只允许 100、500、2,500 USDC 三档。第一池先交付 cbBTC，在回调内用第二池卖出，再偿还第一池，全程没有外部 USDC 余额或授权要求。
- 发送前按最新状态模拟整笔合约并确认区块哈希，最多落后一块，信号超过 450 毫秒跳过。合约最多允许 3 块，报价变化可能产生回退费用。Gas 上限 700,000，优先费 0.02 gwei，基础费留 25% 余量。费用预检包含 L1 上界和 operator fee 双倍估算，单笔估算上限 0.000025 ETH，实际费用以回执为准。
- 独立钱包只转入过一次 0.0002 ETH，包含部署。无补款路径。原钱包承担首次转账费用，接收全部 USDC 利润。最多尝试 5 笔，等待 10 个后续区块才确认，首笔回退或回执异常会停止继续发送。交易广播前记录哈希，不重发。余额和 nonce 校验失败时停止放行。
- [链上合约](https://basescan.org/address/0x5649AbFe40521749b45D510f46f450459244E239) · [部署交易](https://basescan.org/tx/0x79b993407eecd6a0e19333236998bffc9090d683cdccfc106089590b9713f8e5) · [初始 Gas](https://basescan.org/tx/0xad5c52164ae95b736a2d1957bf51a6c581aaa8269f6b149c208023884a2d9c25)
- 需额外安装 scripts/edge_live.py，Python 环境有 requests、eth-account 0.13.7 和 eth-utils。将已核对的公开配置 pilot.json 放在版本根目录，包含 sender、contract。凭据只使用 systemd LoadCredential，严禁把原清算钱包的密钥放在此处。生产启用 /etc/systemd/system/base-edge.service.d/pilot.conf。看板上实盘交易费用不含首次转账和部署。
- 立即停用时先停止 base-edge，再移除独立的 pilot.conf，执行 daemon-reload 后启动 base-edge 恢复只读。已广播的交易仍可能执行。保留状态目录内 pilot-ledger.json，任何未确认交易先查对应哈希、nonce 和回执，禁止清空账本或手动重发。
- 验证用 Solidity 0.8.24 执行 `forge test --match-contract BaseEdgeTest`，从项目子目录 hyperevm-mev-rs 执行 `python3 scripts/check_edge_atomic.py` 和 `python3 scripts/check_edge_fork.py`。历史测试包含触发块和后续区块，共 33 次。签名测试仅使用隔离分叉和一次性测试账户。合约编译产物必须与程序固定的代码哈希一致。

## 基础监控部署与回退

从 hyperevm-mev-rs 执行 `cargo build --locked --release --bin base_edge`。在 /opt/entropy-base-edge/releases/版本号 中仅安装以下文件，所有文件归 root 所有，服务只能读。

- target/release/base_edge 放在版本根目录，保留执行权限
- config/base.toml、scripts/edge_service.py、scripts/edge_report.py 保持相对路径
- 不放置 .env、钱包或其他服务的配置

令 /opt/entropy-base-edge/current 指向此版本。将 deploy/base-edge.service 安装到 /etc/systemd/system，执行 `systemctl daemon-reload` 和 `systemctl enable --now base-edge`。更新已有版本时切换链接并只重启 base-edge。看板代码有更新时单独重启 hyperevm-mev-web。

验收检查 `systemctl is-active base-edge`、`journalctl -u base-edge -n 20` 和 /var/lib/entropy-base-edge/status.json 的 ws_ts、height 和 audit_ts 是否推进。通过本机 9103 端口的 /api/state?chain=base 核对 base_edge。回退时切回上个链接并重启 base-edge，首次部署可直接 `systemctl disable --now base-edge`，保留状态库。无需重启清算程序。
