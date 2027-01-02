# Goal B Slot 3 — Dual-Engine Momentum Barbell (`cta-barbell`)

Minimalist Hyperliquid perpetuals runner implementing the 3-year full-cycle verified **Dual-Engine Risk-Parity Momentum Barbell**:

- **Engine A (~50% risk)**: `CS_Mom_Buf` — `3d + 7d + 14d` vol-normalized cross-sectional Z-score momentum across Hyperliquid's Top-35 liquid perpetuals (`>= 30d` candle history), daily `00:00 UTC` rank hysteresis (`Enter Top-5 / Hold Top-8`), inverse-vol dollar-neutral L/S.
- **Engine B (~50% risk)**: `TS_EWMAC` — multi-horizon Carver EWMAC (`24/96h`, `72/288h`, `168/672h`) updated at `00:00` and `12:00 UTC`, causal 15d portfolio volatility targeting.
- **Netting & Execution**: Nets `W_net = 0.60 * W_cs + 0.75 * W_ts` (Safe `~21% vol` profile) before trading, skips `< 1.5%` weight / `< $15` dust, executes via passive `ALO` Maker chase -> `IOC` sweep.
- **Hard Risk Guard**: Checks peak-to-trough drawdown every `5 min`; breaching **`-$250`** immediately flattens all positions (reduce-only) and locks `halted = true`. Enforces strict wallet isolation (refuses `--live` if account collides with `hl-arb` or `hl-mm-live`).

## Quick Commands

```bash
# Run unit tests
cd /root/code/entropy/cta-barbell && python3 -m unittest -v test_bot.py

# Check live shadow status & virtual positions
systemctl status cta-barbell-dryrun.service --no-pager
cat /root/code/entropy/cta-barbell/logs/ledger_snapshot.json
tail -n 5 /root/code/entropy/cta-barbell/logs/rebalances.jsonl

# Cut over to LIVE (after preparing dedicated isolated HL wallet / subaccount with $1,500-$1,800)
cp /root/code/entropy/cta-barbell/.env.example /root/code/entropy/cta-barbell/.env.live
chmod 600 /root/code/entropy/cta-barbell/.env.live
# Edit .env.live with CTA_HL_ACCOUNT_ADDRESS + CTA_HL_PRIVATE_KEY (+ optional CTA_HL_VAULT_ADDRESS)
sudo systemctl disable --now cta-barbell-dryrun.service
rm -f /root/code/entropy/cta-barbell/logs/state.json /root/code/entropy/cta-barbell/logs/rebalances.jsonl
sudo cp /root/code/entropy/cta-barbell/deploy/cta-barbell-live.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now cta-barbell-live.service
```
