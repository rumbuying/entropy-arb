#!/usr/bin/env bash
# Daily atomic backup of Entropy critical state files & SQLite ledgers (keeps 7 days).
set -euo pipefail

BACKUP_ROOT="/root/code/entropy/backups"
STAMP="$(TZ=Asia/Shanghai date +%Y-%m-%d)"
STAGE="${BACKUP_ROOT}/entropy-state-${STAMP}"
ARCHIVE="${BACKUP_ROOT}/entropy-state-${STAMP}.tar.gz"

mkdir -p "${STAGE}"

# Copy compact JSON state files (skip if absent)
for f in \
  /root/code/entropy/perp-arb-rs/logs/carry_state.json \
  /root/code/entropy/perp-arb-rs/logs/daily_baselines.json \
  /root/code/entropy/entropy-ledger/data/telegram_prefs.json \
  /root/code/entropy/entropy-ledger/data/tg_digest_state.json; do
  if [[ -f "$f" ]]; then
    cp -a "$f" "${STAGE}/$(basename "$f")"
  fi
done

# Safe online SQLite backups (WAL-consistent, zero service downtime)
python3.11 - "${STAGE}" <<'PY'
import sqlite3, sys
from pathlib import Path

stage = Path(sys.argv[1])
dbs = [
    ("ledger.sqlite3", "/root/code/entropy/entropy-ledger/data/ledger.sqlite3"),
    ("perp-grid.sqlite3", "/root/code/entropy/perp-grid-rs/data/perp-grid.sqlite3"),
    ("perp-vol.sqlite3", "/root/code/entropy/perp-vol-rs/data/perp-vol.sqlite3"),
]
for name, src in dbs:
    p = Path(src)
    if not p.exists():
        continue
    dst = stage / name
    sconn = sqlite3.connect(f"file:{p}?mode=ro", uri=True, timeout=15.0)
    dconn = sqlite3.connect(str(dst))
    try:
        sconn.backup(dconn)
    finally:
        dconn.close()
        sconn.close()
PY

tar -czf "${ARCHIVE}.tmp" -C "${BACKUP_ROOT}" "entropy-state-${STAMP}"
mv -f "${ARCHIVE}.tmp" "${ARCHIVE}"
rm -rf "${STAGE}"

# Prune backups older than 7 days
find "${BACKUP_ROOT}" -maxdepth 1 -name 'entropy-state-*.tar.gz' -mtime +7 -delete
echo "[entropy-backup] wrote ${ARCHIVE} ($(du -h "${ARCHIVE}" | cut -f1))"
