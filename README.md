# Entropy Rust Trading Workspace

Clean Rust-only monorepo containing three strictly isolated production trading engines:

| Project | Path | Systemd Service(s) | Local Port | HTTPS URL | Secrets File |
| --- | --- | --- | :---: | --- | --- |
| **Rust 套利** (`perp-arb-rs`) | `perp-arb-rs/` | `perp-arb-rs.service`, `perp-arb-web.service` | `127.0.0.1:9101` | `https://taoli.coinfetcher.xyz/arb/` | `/root/code/entropy/.env` |
| **Rust 网格** (`perp-grid-rs`) | `perp-grid-rs/` | `perp-grid-rs.service` | `127.0.0.1:8789` | `https://taoli.coinfetcher.xyz/grid/` | `/root/code/entropy/perp-grid-rs/.env` |
| **Rust 刷量** (`perp-vol-rs`) | `perp-vol-rs/` | `perp-vol-rs.service` | `127.0.0.1:8795` | `https://taoli.coinfetcher.xyz/vol/` | `perp-grid-rs/.env` + `.env` (Phase 1 共享) |

## Operational Notes

- **Complete runtime isolation**: Each engine has its own Cargo workspace, binary, configuration, secrets file, and persistence; restarting or upgrading one never affects the other.
- **Zero-disruption restarts (`perp-grid-rs`)**: `SIGINT` shuts down cleanly without cancelling resting exchange orders or closing positions; the next startup hot-adopts all resting orders & positions in `< 2s`.
- **Legacy Python archive**: All retired Python arb & grid codebases, historical SQLite databases, encrypted vaults, logs, legacy systemd units, and Nginx configs are archived outside this workspace at `/root/archive/entropy-legacy-20261214/`.

## Quick Commands

```bash
# Check live service health
systemctl status perp-arb-rs.service perp-arb-web.service perp-grid-rs.service perp-vol-rs.service --no-pager

# Tail live logs
journalctl -u perp-vol-rs.service -f
journalctl -u perp-grid-rs.service -f
tail -f /root/code/entropy/perp-arb-rs/logs/run-24h.log
```
