# Base 清算后套利监控

`base-edge.service` 只读。无私钥、授权、部署或发送交易接口，独立于 `base-mev-liquidator.service`。看板入口为 `/mev/?chain=base`。初次启动回看 1,200 个区块，页面的 24 小时为滚动窗口，刚启动时只包含已覆盖的时段。

- 实时订阅 Morpho 指定市场和 Aave V3 的 cbBTC 抵押、USDC 债务清算，以及 Aerodrome 和 Uniswap 两个目标池单笔 USDC 腿至少 1,000 的换币。换币用来观察延迟和背景价差。每个区块只计一次，日志核对时清算优先。
- 首次报价固定区块哈希，100、500、2,500 USDC 双向。采用 Base 配置的出价预算和 2 美元门槛，假设 700,000 gas 和额外 0.05 USDC。报价耗时包含首次报价重试，不包含后续链头检查。到达延迟由本机时间减去区块时间戳，受时钟误差影响。
- 每 45 秒从上次游标重叠 32 块核对，最新保留 10 块等待复核。页面只统计核对过的区块。重连和补录依赖公共 RPC 保留日志与历史状态，不保证完整。检测到新区块哈希时丢弃旧结果。进程退出后自动恢复，审计游标与待复核事件同一事务提交。积压时每 5 秒追加一批，历史报价每 5 秒至多处理一个区块。
- B+1、B+5 对同方向同金额复核，候选为按 B 选择的最优情景净额。历史补录与实时分开，无法证明连续存活、原子成交或实际收益。复核前或数据缺失时幸存数是下界。状态文件每 5 秒原子替换，30 秒失效。订阅、审计和重试异常在看板和 journal 显示。SQLite 仅存摘要，保留最多 7 天或 10,000 个区块。

## 部署与回退

从 hyperevm-mev-rs 执行 `cargo build --locked --release --bin base_edge`。在 /opt/entropy-base-edge/releases/版本号 中仅安装以下文件，所有文件归 root 所有，服务只能读。

- target/release/base_edge 放在版本根目录，保留执行权限
- config/base.toml、scripts/edge_service.py、scripts/edge_report.py 保持相对路径
- 不放置 .env、钱包或其他服务的配置

令 /opt/entropy-base-edge/current 指向此版本。将 deploy/base-edge.service 安装到 /etc/systemd/system，执行 `systemctl daemon-reload` 和 `systemctl enable --now base-edge`。更新已有版本时切换链接并只重启 base-edge。看板代码有更新时单独重启 hyperevm-mev-web。

验收检查 `systemctl is-active base-edge`、`journalctl -u base-edge -n 20` 和 /var/lib/entropy-base-edge/status.json 的 ws_ts、height 和 audit_ts 是否推进。通过本机 9103 端口的 /api/state?chain=base 核对 base_edge。回退时切回上个链接并重启 base-edge，首次部署可直接 `systemctl disable --now base-edge`，保留状态库。无需重启清算程序。
