#!/usr/bin/env bash
set -euo pipefail

# One-command Arbitrum One HyperLiquidator deployment & live-arming script.
# Prerequisites:
#   - Owner wallet 0x5ba92fbcF76cD31B0eC03490dBc497b0A881186d funded with >= 0.003 ETH on Arbitrum One
#   - ARB_RPC_URL and LIQUIDATOR_PRIVATE_KEY present in /root/code/entropy/hyperevm-mev-rs/.env

REPO="/root/code/entropy/hyperevm-mev-rs"
set -a
source "$REPO/.env"
set +a

OWNER="0x5ba92fbcF76cD31B0eC03490dBc497b0A881186d"
MORPHO_ARB="0x6c247b1F6182318877311737BaC0844bAa518F5e"
AAVE_ARB="0x794a61358D6845594F94dc1DB02A252b5b4814aD"

if [[ -z "${ARB_RPC_URL:-}" || -z "${LIQUIDATOR_PRIVATE_KEY:-}" ]]; then
  echo "ERROR: ARB_RPC_URL and LIQUIDATOR_PRIVATE_KEY must be set in $REPO/.env" >&2
  exit 1
fi

BAL_WEI=$(cast balance "$OWNER" --rpc-url "$ARB_RPC_URL")
echo "Owner $OWNER Arbitrum balance: $(cast from-wei "$BAL_WEI") ETH"
MIN_WEI="2000000000000000" # 0.002 ETH
if python3 -c "import sys; sys.exit(0 if int('$BAL_WEI') >= int('$MIN_WEI') else 1)"; then
  echo "Balance check passed."
else
  echo "BLOCKED: Fund $OWNER with at least 0.003-0.01 ETH on Arbitrum One, then re-run this script." >&2
  exit 2
fi

cd "$REPO/contracts"
echo "Running Arbitrum fork test before deploy..."
forge test --match-path test/HyperLiquidatorArb.t.sol --fork-url "$ARB_RPC_URL" -vv

echo "Deploying HyperLiquidator to Arbitrum One (Chain ID 42161)..."
DEPLOY_OUT=$(forge create src/HyperLiquidator.sol:HyperLiquidator \
  --rpc-url "$ARB_RPC_URL" \
  --private-key "$LIQUIDATOR_PRIVATE_KEY" \
  --priority-gas-price 0.001gwei \
  --broadcast \
  --constructor-args "$OWNER" "$MORPHO_ARB" "$AAVE_ARB")
echo "$DEPLOY_OUT"

ADDR=$(echo "$DEPLOY_OUT" | awk '/Deployed to:/ {print $3}')
if [[ -z "$ADDR" ]]; then
  echo "ERROR: Could not parse deployed address" >&2
  exit 1
fi

ONCHAIN_OWNER=$(cast call "$ADDR" "owner()(address)" --rpc-url "$ARB_RPC_URL")
echo "Verified deployed HyperLiquidator at $ADDR with owner() = $ONCHAIN_OWNER"

python3 - "$REPO/config/arbitrum.toml" "$ADDR" <<'PY'
import sys, re
path, addr = sys.argv[1], sys.argv[2]
txt = open(path).read()
txt = re.sub(r'(?m)^enabled = false$', 'enabled = true', txt, count=1)
txt = re.sub(r'(?m)^dry_run = true$', 'dry_run = false', txt, count=1)
txt = re.sub(r'(?m)^liquidator_contract = ".*"$', f'liquidator_contract = "{addr}"', txt, count=1)
open(path, "w").write(txt)
print(f"Updated {path} with liquidator_contract={addr} (enabled=true, dry_run=false)")
PY

# Switch systemd service from --shadow to --live and restart
SVC="/etc/systemd/system/arbitrum-mev-shadow.service"
sed -i 's/--shadow/--live/' "$SVC"
systemctl daemon-reload
systemctl restart arbitrum-mev-shadow.service
sleep 3
systemctl status arbitrum-mev-shadow.service --no-pager | head -n 20
echo "Arbitrum One live liquidator armed at $ADDR!"
