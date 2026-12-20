# entropy-tick-recorder

100% read-only, zero-interference multi-venue microstructure recorder and offline P2 strategy validator.

## Features
- **Zero interference**: Uses zero API keys, zero private endpoints, zero write rate-limit slots, `Nice=10`, `CPUQuota=15%`, `MemoryMax=192M`.
- **7 Public Streams**: `Binance-F` (5.6ms leader), `Hyperliquid Main`, `Hyperliquid io`, `Bulk`, `Arcus`, `Lighter-Main`, `Lighter-RH`, `PopDEX`.
- **25 Symbols**: 16 Crypto (`BTC, ETH, SOL, HYPE, XRP, AAVE, STRK, WLD, ANT, NEAR, LIT, ZEC, ONDO, SUI, DOGE, JUP`) + 9 US Equities RWA (`NVDA, AAPL, MU, SNDK, SOXL, META, TSLA, SPY, QQQ`).
- **Compact Daily Archives**: `data/ticks-YYYY-MM-DD.jsonl.gz` (30-day auto-retention, ~20–50 MB/day), with 250ms high-res event bursts for `>= 20 bp` isolated wicks and 1s snapshots during hourly funding settlement windows.

## Quick Commands
```bash
# Check live health & archive size
curl -sS http://127.0.0.1:9105/health | python3 -m json.tool

# Run the 3 quantitative P2 validation reports over collected data
python3 /root/code/entropy/tick-recorder/analyze.py
```
