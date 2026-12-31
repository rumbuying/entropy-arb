#!/usr/bin/env python3
"""Read-only helper: send stdin text to Telegram using TG_BOT_TOKEN & TG_CHAT_ID from /root/code/entropy/.env.

Respects `/root/code/entropy/entropy-ledger/data/telegram_prefs.json` hot-reload switches
for MEV liquidation alerts (or any explicit `--rule <key>` caller).
"""
import json
import sys
import urllib.request
from pathlib import Path

ENV_PATH = "/root/code/entropy/.env"
PREFS_PATH = Path("/root/code/entropy/entropy-ledger/data/telegram_prefs.json")


def _detect_rule_key(text: str, explicit_rule: str | None = None) -> str | None:
    if explicit_rule:
        return explicit_rule
    if "Liquidator" in text or "HyperLiquidator" in text:
        if "清算成交" in text or "✅" in text:
            return "mev.liq_confirmed"
        if "回滚" in text or "超时" in text or "失败" in text:
            return "mev.liq_reverted"
        if "Gas" in text and ("偏低" in text or "不足" in text):
            return "mev.low_gas"
        return "mev.liq_confirmed"
    return None


def _is_rule_allowed(rule_key: str | None) -> bool:
    if not rule_key:
        return True
    try:
        if not PREFS_PATH.exists():
            return True
        prefs = json.loads(PREFS_PATH.read_text(encoding="utf-8"))
        if not isinstance(prefs, dict):
            return True
        if not prefs.get("enabled", True):
            return False
        rules = prefs.get("rules")
        if isinstance(rules, dict) and rule_key in rules:
            return bool(rules[rule_key])
    except Exception:
        return True
    return True


def load_tg_creds():
    token = ""
    chat_id = ""
    with open(ENV_PATH, "r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if not line or line.startswith("#") or "=" not in line:
                continue
            k, v = line.split("=", 1)
            k = k.strip()
            v = v.strip().strip('"').strip("'")
            if k == "TG_BOT_TOKEN":
                token = v
            elif k == "TG_CHAT_ID":
                chat_id = v
    if not token or not chat_id:
        raise RuntimeError("Missing TG_BOT_TOKEN or TG_CHAT_ID in .env")
    return token, chat_id


def send_telegram(text: str) -> dict:
    token, chat_id = load_tg_creds()
    url = f"https://api.telegram.org/bot{token}/sendMessage"
    payload = json.dumps(
        {
            "chat_id": chat_id,
            "text": text[:4000],
            "disable_web_page_preview": True,
        }
    ).encode("utf-8")
    req = urllib.request.Request(
        url,
        data=payload,
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=15) as resp:
        return json.loads(resp.read().decode("utf-8"))


def main():
    explicit_rule = None
    args = sys.argv[1:]
    if len(args) >= 2 and args[0] == "--rule":
        explicit_rule = args[1].strip()
    text = sys.stdin.read().strip()
    if not text:
        print("empty message, skipped")
        sys.exit(1)
    rule_key = _detect_rule_key(text, explicit_rule)
    if not _is_rule_allowed(rule_key):
        print(f"suppressed by telegram_prefs.json ({rule_key})")
        return
    res = send_telegram(text)
    if res.get("ok"):
        mid = (res.get("result") or {}).get("message_id")
        print(f"telegram sent ok (message_id={mid})")
    else:
        print(f"telegram error: {res.get('description')}", file=sys.stderr)
        sys.exit(1)


if __name__ == "__main__":
    main()
