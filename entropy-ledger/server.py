#!/usr/bin/env python3
"""Unified Portfolio & Multi-Category Ledger HTTP Server (127.0.0.1:9102).

Zero external dependencies (Python 3.11 stdlib + SQLite WAL).
Polls local perp-arb-rs (9101), perp-vol-rs (8795), and perp-grid-rs (8789) every 60s,
backfills historical daily PnL, and serves Daily / Monthly / Yearly portfolio & per-category
PnL analytics + Deposit/Withdrawal/Adjustment management + CSV export.
"""
from __future__ import annotations

import json
import os
import signal
import sys
import threading
import time
import urllib.request
from datetime import datetime, timedelta
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlparse

from ledger_store import CST_TZ, LedgerStore, today_cst
from tg_bot import TelegramQueryBot

HERE = Path(__file__).resolve().parent
ENTROPY_ENV_PATH = Path(os.environ.get("ENTROPY_ENV_PATH", "/root/code/entropy/.env"))
DB_PATH = Path(os.environ.get("LEDGER_DB_PATH", str(HERE / "data" / "ledger.sqlite3")))
TG_STATE_PATH = Path(os.environ.get("LEDGER_TG_STATE_PATH", str(HERE / "data" / "tg_digest_state.json")))
TG_PREFS_PATH = Path(os.environ.get("ENTROPY_TG_PREFS_PATH", str(HERE / "data" / "telegram_prefs.json")))
HTML_PATH = HERE / "index.html"
NOTIFICATIONS_HTML_PATH = HERE / "notifications.html"
BIND_HOST = os.environ.get("LEDGER_HOST", "127.0.0.1")
BIND_PORT = int(os.environ.get("LEDGER_PORT", "9102"))
SAMPLE_INTERVAL_SEC = int(os.environ.get("LEDGER_SAMPLE_SEC", "60"))
DIGEST_HOUR_CST = int(os.environ.get("LEDGER_TG_DIGEST_HOUR", "8"))
DIGEST_MIN_CST = int(os.environ.get("LEDGER_TG_DIGEST_MIN", "5"))
LEDGER_PUBLIC_URL = os.environ.get("LEDGER_PUBLIC_URL", "https://taoli.coinfetcher.xyz/ledger/")

TG_PREFS_LOCK = threading.Lock()
SAMPLER_LOCK = threading.Lock()

TG_NOTIFICATION_CATALOG: list[dict] = [
    {
        "id": "arb",
        "title": "套利引擎 (perp-arb-rs)",
        "subtitle": "资金费率 Carry 交易、单腿对冲安全与全局风控",
        "badge": "ARB",
        "items": [
            {
                "key": "arb.carry_open",
                "label": "Carry 开仓通知",
                "desc": "每次双腿资金费率套利开仓成交后推送（名义、基差、实时 APR）",
                "severity": "trade",
                "sample_tag": "🟢 [套利开仓]",
                "default": True,
            },
            {
                "key": "arb.carry_close",
                "label": "Carry 平仓盈亏通知",
                "desc": "每次套利平仓后推送最终净盈亏、累计资费、基差与手续费及退出原因",
                "severity": "trade",
                "sample_tag": "✅ [套利平仓]",
                "default": True,
            },
            {
                "key": "arb.carry_safety_exit",
                "label": "Carry 紧急安全强平",
                "desc": "空腿暴涨、强平距离逼近红线或保证金告警触发强制平仓时推送",
                "severity": "risk",
                "sample_tag": "[CARRY-SAFETY-EXIT]",
                "default": True,
            },
            {
                "key": "arb.carry_delta_heal",
                "label": "Delta 自动对齐修复",
                "desc": "检测到双腿净敞口失衡（>$15）并自动执行单腿裁齐时推送",
                "severity": "risk",
                "sample_tag": "⚠️ [套利 Delta 自动对齐]",
                "default": True,
            },
            {
                "key": "arb.carry_orphan_close",
                "label": "孤立单腿直平告警",
                "desc": "关仓发现仅剩单边孤腿并执行直接市价平仓时推送",
                "severity": "risk",
                "sample_tag": "⚠️ [套利孤立单腿直平]",
                "default": True,
            },
            {
                "key": "arb.risk_breaker",
                "label": "风控暂停与全局熔断",
                "desc": "连续对冲失败触发单币冷却（Level-2）或全局日亏/敞口熔断（Level-4）",
                "severity": "risk",
                "sample_tag": "[LEVEL-2 PAUSE] / 熔断",
                "default": True,
            },
            {
                "key": "arb.startup",
                "label": "引擎重启上线通知",
                "desc": "perp-arb-rs 重启并恢复账户快照后发送启动摘要",
                "severity": "info",
                "sample_tag": "[perp-arb-rs] started",
                "default": True,
            },
        ],
    },
    {
        "id": "vol",
        "title": "刷量引擎 (perp-vol-rs)",
        "subtitle": "磨损超标与保证金/对冲异常熔断停机告警",
        "badge": "VOL",
        "items": [
            {
                "key": "vol.halt_wear",
                "label": "磨损超标熔断停机",
                "desc": "滚动窗口磨损超过阈值（HALTED_WEAR）自动暂停任务时推送",
                "severity": "risk",
                "sample_tag": "🛑 [刷量磨损熔断停机]",
                "default": True,
            },
            {
                "key": "vol.halt_margin",
                "label": "保证金告警风控停机",
                "desc": "可用保证金跌破紧急红线（emergency_free_margin）触发停机逃生",
                "severity": "risk",
                "sample_tag": "🚨 [刷量风控停机]",
                "default": True,
            },
            {
                "key": "vol.halt_orphan",
                "label": "孤儿单无法平仓停机",
                "desc": "发现无主成交且紧急平仓失败触发 HALTED_RISK 时推送",
                "severity": "risk",
                "sample_tag": "🚨 [刷量孤儿单停机]",
                "default": True,
            },
            {
                "key": "vol.halt_hedge_errors",
                "label": "连续对冲失败停机",
                "desc": "连续 5 次对冲下单失败触发逃生停机时推送",
                "severity": "risk",
                "sample_tag": "🚨 [刷量连续对冲失败停机]",
                "default": True,
            },
        ],
    },
    {
        "id": "grid",
        "title": "网格引擎 (perp-grid-rs)",
        "subtitle": "多交易所永续合约网格风控、状态变更与自动调仓告警",
        "badge": "GRID",
        "items": [
            {
                "key": "grid.stopped",
                "label": "网格停止通知",
                "desc": "任一网格因手动停止、止损或超区间平仓而进入 STOPPED 时推送",
                "severity": "risk",
                "sample_tag": "Grid STOPPED",
                "default": True,
            },
            {
                "key": "grid.degraded",
                "label": "接口降级持续异常",
                "desc": "交易所接口连续异常超过 300 秒进入 DEGRADED 状态时推送",
                "severity": "risk",
                "sample_tag": "DEGRADED > 300s",
                "default": True,
            },
            {
                "key": "grid.portfolio_risk",
                "label": "组合风控拦截",
                "desc": "触发交易所级组合保证金或回撤风控保护时推送",
                "severity": "risk",
                "sample_tag": "Portfolio Risk Guard",
                "default": True,
            },
            {
                "key": "grid.position_drift",
                "label": "仓位漂移告警",
                "desc": "检测到链上真实持仓与本地网格账本出现偏差时推送",
                "severity": "risk",
                "sample_tag": "Position Drift",
                "default": True,
            },
            {
                "key": "grid.holding_only",
                "label": "进入只平不开 (HOLDING_ONLY)",
                "desc": "价格超出区间或可用保证金偏低，暂停新开仓仅保留平仓单",
                "severity": "info",
                "sample_tag": "HOLDING_ONLY",
                "default": True,
            },
            {
                "key": "grid.self_healed",
                "label": "降级自愈恢复运行",
                "desc": "DEGRADED 异常解除后自动恢复 RUNNING 状态时推送",
                "severity": "info",
                "sample_tag": "self-healed",
                "default": True,
            },
            {
                "key": "grid.trailing_shift",
                "label": "移动网格区间平移",
                "desc": "价格突破边界触发移动网格自动上移/下移区间时推送",
                "severity": "trade",
                "sample_tag": "Trailing Shift",
                "default": True,
            },
            {
                "key": "grid.unstuck_trim",
                "label": "自动解套微调减仓",
                "desc": "浮亏单边滞留触发 Auto-Unstuck 自动微调减仓时推送",
                "severity": "trade",
                "sample_tag": "Auto-Unstuck Trim",
                "default": True,
            },
            {
                "key": "grid.overlay_signal",
                "label": "方案一机动合约信号",
                "desc": "网格联动机动合约腿（影子/实盘）触发保护对冲、突破跟单、费率底仓或跨引擎冲突拦截时推送",
                "severity": "trade",
                "sample_tag": "Overlay Signal",
                "default": True,
            },
        ],
    },
    {
        "id": "mev",
        "title": "链上清算引擎 (HyperEVM + Base)",
        "subtitle": "零本金原子闪电清算成交、竞拍回滚与热钱包 Gas 余额告警",
        "badge": "MEV",
        "items": [
            {
                "key": "mev.liq_confirmed",
                "label": "闪电清算成交入账通知",
                "desc": "HyperEVM / Base 链上原子清算交易确认成功时推送（协议、账户、实收利润、Gas 与 Tx Hash）",
                "severity": "trade",
                "sample_tag": "⚡ 清算成交",
                "default": True,
            },
            {
                "key": "mev.liq_reverted",
                "label": "清算竞拍回滚/超时告警",
                "desc": "清算交易广播后链上回滚（被抢跑）或确认超时时推送，便于观察 Gas 竞价表现",
                "severity": "risk",
                "sample_tag": "⚠️ 清算竞拍回滚",
                "default": True,
            },
            {
                "key": "mev.low_gas",
                "label": "热钱包 Gas 余额偏低告警",
                "desc": "HyperEVM (HYPE < 0.15) 或 Base (ETH < 0.0008) 热钱包 Gas 余额跌破警戒线时推送",
                "severity": "risk",
                "sample_tag": "⛽ [MEV Gas 偏低]",
                "default": True,
            },
        ],
    },
    {
        "id": "ledger",
        "title": "统一账本 (entropy-ledger)",
        "subtitle": "全账户每日复盘汇总与定时推送",
        "badge": "LEDGER",
        "items": [
            {
                "key": "ledger.daily_digest",
                "label": "每日复盘日报",
                "desc": "每日按设定时间自动汇总昨日真实净收益、四大服务明细（套利/刷量/网格/清算）、Top 3 盈亏与全资金池变动",
                "severity": "info",
                "sample_tag": "📈 Entropy 每日复盘日报",
                "default": True,
            },
        ],
    },
]

TG_ALL_RULE_DEFAULTS: dict[str, bool] = {
    item["key"]: bool(item.get("default", True))
    for group in TG_NOTIFICATION_CATALOG
    for item in group["items"]
}

STORE: LedgerStore | None = None
STOP_EVENT = threading.Event()
LAST_SAMPLE_TS = 0.0
LAST_SAMPLE_ERR = ""


def load_telegram_credentials() -> tuple[str, str] | None:
    """Read TG_BOT_TOKEN & TG_CHAT_ID from env or `/root/code/entropy/.env` (supports live reload)."""
    tok = (os.environ.get("LEDGER_TG_BOT_TOKEN") or os.environ.get("TG_BOT_TOKEN") or "").strip()
    chat = (os.environ.get("LEDGER_TG_CHAT_ID") or os.environ.get("TG_CHAT_ID") or "").strip()
    if (not tok or not chat) and ENTROPY_ENV_PATH.exists():
        try:
            env_map: dict[str, str] = {}
            for raw in ENTROPY_ENV_PATH.read_text(encoding="utf-8", errors="ignore").splitlines():
                s = raw.strip()
                if not s or s.startswith("#") or "=" not in s:
                    continue
                k, v = s.split("=", 1)
                env_map[k.strip()] = v.strip().strip('"').strip("'")
            tok = tok or env_map.get("LEDGER_TG_BOT_TOKEN") or env_map.get("TG_BOT_TOKEN") or ""
            chat = chat or env_map.get("LEDGER_TG_CHAT_ID") or env_map.get("TG_CHAT_ID") or ""
        except OSError:
            pass
    if tok and chat:
        return tok, chat
    return None


def send_telegram_message(text: str) -> tuple[bool, str]:
    creds = load_telegram_credentials()
    if not creds:
        return False, "TG_BOT_TOKEN / TG_CHAT_ID not configured"
    tok, chat = creds
    url = f"https://api.telegram.org/bot{tok}/sendMessage"
    payload = json.dumps(
        {
            "chat_id": chat,
            "text": text,
            "disable_web_page_preview": True,
        }
    ).encode("utf-8")
    req = urllib.request.Request(
        url,
        data=payload,
        headers={"Content-Type": "application/json", "User-Agent": "entropy-ledger/1.0"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=10.0) as resp:
            if resp.status == 200:
                return True, "ok"
            return False, f"HTTP {resp.status}"
    except Exception as exc:
        return False, str(exc)


def format_daily_digest(report: dict) -> str:
    """Format a concise, scannable Telegram daily review summary from `get_daily_report()`."""
    d_str = report.get("date_cst") or "--"
    t = report.get("total") or {}
    sv = report.get("services") or {}
    arb = sv.get("arb") or {}
    mm = sv.get("mm") or {}
    vol = sv.get("vol") or {}
    grid = sv.get("grid") or {}
    mev = sv.get("mev") or {}

    pnl = float(t.get("pnl_usd") or 0.0)
    roi = float(t.get("roi_pct") or 0.0)
    open_eq = float(t.get("open_equity_usd") or 0.0)
    close_eq = float(t.get("close_equity_usd") or 0.0)
    raw_ch = float(t.get("raw_change_usd") or 0.0)
    dep = float(t.get("net_deposit_usd") or 0.0)
    icon = "📈" if pnl >= 0 else "📉"

    lines = [
        f"{icon} Entropy 每日复盘日报 · {d_str}",
        f"总权益: ${open_eq:,.2f} → ${close_eq:,.2f} (账面 {raw_ch:+,.2f})",
    ]
    if abs(dep) > 0.005:
        lines.append(f"当日净出入金: ${dep:+,.2f} (已从收益剔除)")
    lines.append(f"真实净收益: ${pnl:+,.2f} (ROI {roi:+.2f}%)")
    lines.append("")
    lines.append("各引擎服务明细:")
    arb_fees = float(arb.get("fees_usd") or 0.0)
    lines.append(
        f"• 套利: ${float(arb.get('pnl_usd') or 0.0):+.2f} "
        f"(已平 ${float(arb.get('closed_pnl_usd') or 0.0):+.2f} · 浮盈 ${float(arb.get('open_mtm_residual_usd') or 0.0):+.2f} · 手续费 -${arb_fees:.2f})"
    )
    mm_fees = float(mm.get("fees_usd") or 0.0)
    lines.append(
        f"• 做市: ${float(mm.get('pnl_usd') or 0.0):+.2f} "
        f"(已实现净利 ${float(mm.get('realized_net_usd') or 0.0):+.2f} · {int(mm.get('trades_count') or 0)}笔 · 量 ${float(mm.get('volume_usd') or 0.0):,.0f} · 费 -${mm_fees:.2f})"
    )
    lines.append(
        f"• 刷量: ${float(vol.get('pnl_usd') or 0.0):+.2f} "
        f"(量 ${float(vol.get('volume_usd') or 0.0):,.0f} · 磨损 {float(vol.get('wear_bps') or 0.0):.2f}bp)"
    )
    lines.append(
        f"• 网格: ${float(grid.get('pnl_usd') or 0.0):+.2f} "
        f"(已实现 ${float(grid.get('realized_delta_usd') or 0.0):+.2f} · 浮盈 ${float(grid.get('unrealized_delta_usd') or 0.0):+.2f})"
    )
    lines.append(
        f"• 清算: ${float(mev.get('pnl_usd') or 0.0):+.2f} "
        f"(实收 ${float(mev.get('liq_profit_delta_usd') or 0.0):+.2f} · {int(mev.get('trades_count') or 0)}笔 · Gas波动 ${float(mev.get('wallet_mtm_delta_usd') or 0.0):+.2f})"
    )
    gap = float(t.get("reconcile_gap_usd") or 0.0)
    if abs(gap) >= 0.05:
        lines.append(f"• 汇率与跨期残差: ${gap:+.2f} (USDT汇率浮动/资费结算时差)")

    drivers = [d for d in (report.get("top_drivers") or []) if abs(float(d.get("pnl_usd") or 0.0)) >= 0.01][:3]
    if drivers:
        lines.append("")
        lines.append("Top 3 盈亏来源:")
        for d in drivers:
            lines.append(f"• [{d.get('service_label')}] {d.get('title')}: ${float(d.get('pnl_usd') or 0.0):+.2f}")

    short_v = {
        "hl-arb": "HL-套利",
        "hl-mm": "HL-做市",
        "hl-grid": "HL-网格",
        "lighter-main": "Lighter-Main",
        "lighter-rh": "Lighter-RH",
        "bulk-arb": "Bulk-Arb",
        "bulk": "Bulk-Grid",
        "popdex": "PopDEX",
        "arcus": "Arcus",
        "backpack": "Backpack",
        "ondo": "Ondo",
        "mev-hyperevm": "HyperEVM-清算",
        "mev-base": "Base-清算",
        "mev-arbitrum": "Arbitrum-清算",
    }
    venues = report.get("venues") or []
    if venues:
        lines.append("")
        lines.append("各池变动 (日末 / 纯变动):")
        for v in venues[:12]:
            vkey = str(v.get("venue") or "")
            lbl = short_v.get(vkey, str(v.get("label") or vkey).split(" (")[0])
            dep_v = float(v.get("deposit_usd") or 0.0)
            dep_tag = f" [入金${dep_v:+.0f}]" if abs(dep_v) > 0.5 else ""
            lines.append(
                f"• {lbl}: ${float(v.get('close_usd') or 0.0):,.2f} ({float(v.get('trading_delta_usd') or 0.0):+.2f}){dep_tag}"
            )

    lines.append("")
    lines.append(f"看板详情: {LEDGER_PUBLIC_URL}?date={d_str}#daily")
    return "\n".join(lines)


def _read_last_digest_date() -> str:
    try:
        if TG_STATE_PATH.exists():
            return str(json.loads(TG_STATE_PATH.read_text(encoding="utf-8")).get("last_sent_date") or "")
    except Exception:
        pass
    return ""


def _write_last_digest_date(date_cst: str) -> None:
    try:
        TG_STATE_PATH.parent.mkdir(parents=True, exist_ok=True)
        TG_STATE_PATH.write_text(
            json.dumps({"last_sent_date": date_cst, "sent_ts": int(time.time())}, indent=2) + "\n",
            encoding="utf-8",
        )
    except OSError:
        pass


def _default_digest_time() -> str:
    return f"{DIGEST_HOUR_CST:02d}:{DIGEST_MIN_CST:02d}"


def _parse_digest_time(raw: str | None) -> tuple[int, int]:
    s = str(raw or "").strip()
    if len(s) == 5 and s[2] == ":":
        try:
            hh, mm = int(s[:2]), int(s[3:])
            if 0 <= hh <= 23 and 0 <= mm <= 59:
                return hh, mm
        except ValueError:
            pass
    return DIGEST_HOUR_CST, DIGEST_MIN_CST


def _normalize_prefs(raw: dict | None) -> dict:
    data = raw if isinstance(raw, dict) else {}
    rules_in = data.get("rules") if isinstance(data.get("rules"), dict) else {}
    rules = {k: bool(rules_in.get(k, default_v)) for k, default_v in TG_ALL_RULE_DEFAULTS.items()}
    hh, mm = _parse_digest_time(data.get("daily_digest_time"))
    return {
        "version": 1,
        "enabled": bool(data.get("enabled", True)),
        "daily_digest_time": f"{hh:02d}:{mm:02d}",
        "updated_at_cst": str(data.get("updated_at_cst") or ""),
        "rules": rules,
    }


def load_telegram_prefs() -> dict:
    with TG_PREFS_LOCK:
        try:
            if TG_PREFS_PATH.exists():
                raw = json.loads(TG_PREFS_PATH.read_text(encoding="utf-8"))
                return _normalize_prefs(raw)
        except Exception:
            pass
        return _normalize_prefs(None)


def save_telegram_prefs(patch: dict) -> dict:
    if not isinstance(patch, dict):
        raise ValueError("invalid JSON body")
    with TG_PREFS_LOCK:
        cur: dict = {}
        try:
            if TG_PREFS_PATH.exists():
                cur = json.loads(TG_PREFS_PATH.read_text(encoding="utf-8"))
        except Exception:
            cur = {}
        merged = _normalize_prefs(cur)
        if "enabled" in patch:
            merged["enabled"] = bool(patch["enabled"])
        if "daily_digest_time" in patch:
            raw_t = str(patch["daily_digest_time"] or "").strip()
            hh, mm = _parse_digest_time(raw_t)
            if raw_t != f"{hh:02d}:{mm:02d}":
                raise ValueError("daily_digest_time must be HH:MM (00:00 - 23:59)")
            merged["daily_digest_time"] = f"{hh:02d}:{mm:02d}"
        if isinstance(patch.get("rules"), dict):
            for k, v in patch["rules"].items():
                if k in TG_ALL_RULE_DEFAULTS:
                    merged["rules"][k] = bool(v)
        merged["updated_at_cst"] = datetime.now(CST_TZ).strftime("%Y-%m-%d %H:%M:%S")
        TG_PREFS_PATH.parent.mkdir(parents=True, exist_ok=True)
        tmp_path = TG_PREFS_PATH.with_suffix(".json.tmp")
        tmp_path.write_text(json.dumps(merged, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        os.replace(tmp_path, TG_PREFS_PATH)
        return merged


def is_telegram_rule_enabled(rule_key: str) -> bool:
    prefs = load_telegram_prefs()
    if not prefs.get("enabled", True):
        return False
    return bool(prefs.get("rules", {}).get(rule_key, True))


def build_telegram_prefs_response() -> dict:
    prefs = load_telegram_prefs()
    creds = load_telegram_credentials()
    chat_masked = ""
    if creds:
        chat = creds[1]
        chat_masked = ("*" * max(0, len(chat) - 4)) + chat[-4:] if len(chat) > 4 else "****"
    rules = prefs["rules"]
    enabled_count = sum(1 for v in rules.values() if v)
    return {
        "ok": True,
        "bot_configured": creds is not None,
        "chat_id_masked": chat_masked,
        "prefs": prefs,
        "catalog": TG_NOTIFICATION_CATALOG,
        "stats": {
            "enabled_count": enabled_count,
            "total_count": len(rules),
            "effective_enabled_count": enabled_count if prefs["enabled"] else 0,
        },
        "last_digest_date": _read_last_digest_date() or None,
    }


def maybe_send_morning_digest() -> None:
    """Send yesterday's daily review digest once per day within 60m after configured CST time."""
    assert STORE is not None
    if not load_telegram_credentials():
        return
    prefs = load_telegram_prefs()
    if not prefs.get("enabled", True) or not prefs.get("rules", {}).get("ledger.daily_digest", True):
        return
    hh, mm = _parse_digest_time(prefs.get("daily_digest_time"))
    now_cst = datetime.now(CST_TZ)
    now_mins = now_cst.hour * 60 + now_cst.minute
    target_mins = hh * 60 + mm
    if now_mins < target_mins or now_mins >= target_mins + 60:
        return
    yday = (now_cst - timedelta(days=1)).strftime("%Y-%m-%d")
    if _read_last_digest_date() == yday:
        return
    try:
        rep = STORE.get_daily_report(date_cst=yday)
        if not rep.get("has_data"):
            return
        ok, err = send_telegram_message(format_daily_digest(rep))
        if ok:
            _write_last_digest_date(yday)
            print(f"[entropy-ledger] sent Telegram daily review digest for {yday}", flush=True)
        else:
            print(f"[entropy-ledger] Telegram digest failed ({yday}): {err}", file=sys.stderr, flush=True)
    except Exception as exc:
        print(f"[entropy-ledger] Telegram digest error: {exc}", file=sys.stderr, flush=True)


_LOW_GAS_LAST_SENT: dict[str, float] = {}
_LOW_GAS_THRESHOLDS = {
    "hyperevm": (0.15, "HYPE"),
    "base": (0.0008, "ETH"),
    "arbitrum": (0.001, "ETH"),
}


def maybe_alert_mev_low_gas() -> None:
    """Check HyperEVM + Base + Arbitrum hot wallet gas balances and push TG alert if below threshold (6h cooldown)."""
    if not load_telegram_credentials() or not is_telegram_rule_enabled("mev.low_gas"):
        return
    try:
        req = urllib.request.Request(
            "http://127.0.0.1:9103/api/overview",
            headers={"User-Agent": "entropy-ledger/1.0"},
        )
        with urllib.request.urlopen(req, timeout=2.5) as resp:
            if resp.status != 200:
                return
            ov = json.loads(resp.read().decode("utf-8"))
    except Exception:
        return
    now_t = time.time()
    for ckey, (min_bal, sym) in _LOW_GAS_THRESHOLDS.items():
        c = ov.get(ckey) if isinstance(ov, dict) else None
        if not isinstance(c, dict) or not c.get("active") or not c.get("live_armed"):
            continue
        bal = float(c.get("wallet_native") or 0.0)
        if bal <= 0.0 or bal >= min_bal:
            continue
        last_t = _LOW_GAS_LAST_SENT.get(ckey, 0.0)
        if now_t - last_t < 6 * 3600:
            continue
        msg = (
            f"⛽ [MEV Gas 偏低] {c.get('label', ckey)} 链热钱包余额不足\n"
            f"当前余额: {bal:.5f} {sym} (${float(c.get('wallet_usd') or 0.0):.2f})\n"
            f"警戒阈值: {min_bal} {sym}\n"
            f"请及时向清算隔离热钱包补充少量 {sym} 以防错过抢单。"
        )
        ok, _ = send_telegram_message(msg)
        if ok:
            _LOW_GAS_LAST_SENT[ckey] = now_t


# A completed sample is the unit of publication. Only cache the four default
# dashboard reads. Historical queries, exports and manual actions stay live.
_PAGE_SNAPSHOT: tuple[str, float, dict[str, bytes]] | None = None


def _publish_page_snapshot() -> None:
    global _PAGE_SNAPSHOT
    assert STORE is not None
    day = today_cst()
    try:
        sections = {
            "/api/summary": STORE.get_summary(),
            "/api/periods": STORE.query_periods("day"),
            "/api/cashflows": {"cash_flows": STORE.list_cash_flows(limit=100)},
            "/api/daily-report": STORE.get_daily_report(date_cst="today"),
        }
        payloads = {key: json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode()
                    for key, value in sections.items()}
        _PAGE_SNAPSHOT = (day, time.monotonic(), payloads)
    except Exception as exc:
        # The page can always fall back to ordinary queries. A display failure
        # must never turn a successful write or sample into an apparent failure.
        _PAGE_SNAPSHOT = None
        print(f"page snapshot unavailable ({type(exc).__name__})", flush=True)


def _page_payload(path: str, qs: dict) -> bytes | None:
    snapshot = _PAGE_SNAPSHOT
    if snapshot is None or path not in snapshot[2]:
        return None
    day, ts, data = snapshot
    if today_cst() != day or time.monotonic() - ts >= SAMPLE_INTERVAL_SEC + 20:
        return None
    if path == "/api/cashflows" and qs != {"limit": ["100"]}:
        return None
    if path == "/api/periods" and qs not in ({}, {"granularity": ["day"]}):
        return None
    if path == "/api/daily-report" and qs not in ({}, {"date": ["today"]}):
        return None
    return data[path]


def _change_flow(change):
    global _PAGE_SNAPSHOT
    assert STORE is not None
    with SAMPLER_LOCK:
        result = change()
        _PAGE_SNAPSHOT = None
        STORE.rebuild_daily_ledger()
        _publish_page_snapshot()
        return result


def run_sampler_once() -> None:
    global LAST_SAMPLE_TS, LAST_SAMPLE_ERR, _PAGE_SNAPSHOT
    assert STORE is not None
    with SAMPLER_LOCK:
        try:
            STORE.sample_live()
            STORE.rebuild_daily_ledger()
            LAST_SAMPLE_TS = time.time()
            LAST_SAMPLE_ERR = ""
            _publish_page_snapshot()
            maybe_send_morning_digest()
            maybe_alert_mev_low_gas()
        except Exception as exc:
            _PAGE_SNAPSHOT = None
            LAST_SAMPLE_ERR = str(exc)
            print(f"[entropy-ledger] sample/rebuild error: {exc}", file=sys.stderr, flush=True)


def refresh_if_stale(max_age_sec: float = 20.0) -> None:
    if time.time() - LAST_SAMPLE_TS >= max_age_sec:
        run_sampler_once()


def sampler_loop() -> None:
    # main() already took the initial sample before accepting connections.
    while not STOP_EVENT.wait(timeout=SAMPLE_INTERVAL_SEC):
        run_sampler_once()


class LedgerHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt: str, *args) -> None:
        return

    def _send_bytes(self, code: int, body: bytes, content_type: str, extra_headers: dict[str, str] | None = None) -> None:
        self.send_response(code)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        if extra_headers:
            for k, v in extra_headers.items():
                self.send_header(k, v)
        self.end_headers()
        self.wfile.write(body)

    def _send_json(self, code: int, obj: object) -> None:
        payload = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        self._send_bytes(code, payload, "application/json; charset=utf-8")

    def _read_json_body(self) -> dict:
        length = int(self.headers.get("Content-Length", "0") or 0)
        if length <= 0 or length > 262_144:
            return {}
        raw = self.rfile.read(length)
        return json.loads(raw.decode("utf-8"))

    def do_GET(self) -> None:
        assert STORE is not None
        parsed = urlparse(self.path)
        path = parsed.path
        qs = parse_qs(parsed.query)

        if path in ("/", "/index.html"):
            if HTML_PATH.exists():
                self._send_bytes(200, HTML_PATH.read_bytes(), "text/html; charset=utf-8")
            else:
                self._send_bytes(404, b"index.html not found", "text/plain; charset=utf-8")
            return

        if path in ("/notifications", "/notifications/", "/settings", "/settings/", "/notifications.html"):
            if NOTIFICATIONS_HTML_PATH.exists():
                self._send_bytes(200, NOTIFICATIONS_HTML_PATH.read_bytes(), "text/html; charset=utf-8")
            else:
                self._send_bytes(404, b"notifications.html not found", "text/plain; charset=utf-8")
            return

        if path == "/api/telegram/prefs":
            self._send_json(200, build_telegram_prefs_response())
            return

        if path == "/health":
            self._send_json(
                200,
                {
                    "ok": True,
                    "service": "entropy-ledger",
                    "last_sample_ts": LAST_SAMPLE_TS,
                    "last_sample_err": LAST_SAMPLE_ERR or None,
                    "db_path": str(DB_PATH),
                },
            )
            return

        payload = _page_payload(path, qs)
        if payload is not None:
            self._send_bytes(200, payload, "application/json; charset=utf-8")
            return

        if path == "/api/summary":
            self._send_json(200, STORE.get_summary())
            return

        if path == "/api/daily-report":
            try:
                dt = (qs.get("date") or [None])[0] or None
                self._send_json(200, STORE.get_daily_report(date_cst=dt))
            except Exception as exc:
                self._send_json(400, {"ok": False, "error": str(exc)})
            return

        if path == "/api/periods":
            gran = (qs.get("granularity") or ["day"])[0]
            start = (qs.get("start") or [None])[0] or None
            end = (qs.get("end") or [None])[0] or None
            self._send_json(200, STORE.query_periods(granularity=gran, start_date=start, end_date=end))
            return

        if path == "/api/cashflows":
            limit = int((qs.get("limit") or ["200"])[0])
            self._send_json(200, {"cash_flows": STORE.list_cash_flows(limit=limit)})
            return

        if path == "/api/export.csv":
            gran = (qs.get("granularity") or ["day"])[0]
            start = (qs.get("start") or [None])[0] or None
            end = (qs.get("end") or [None])[0] or None
            csv_txt = STORE.export_csv(granularity=gran, start_date=start, end_date=end)
            fname = f"entropy-ledger-{gran}.csv"
            self._send_bytes(
                200,
                csv_txt.encode("utf-8-sig"),
                "text/csv; charset=utf-8",
                extra_headers={"Content-Disposition": f'attachment; filename="{fname}"'},
            )
            return

        self._send_json(404, {"error": "not_found", "path": path})

    def do_POST(self) -> None:
        assert STORE is not None
        parsed = urlparse(self.path)
        path = parsed.path

        if path == "/api/refresh":
            run_sampler_once()
            self._send_json(200, {"ok": True, "summary": STORE.get_summary()})
            return

        if path == "/api/telegram/prefs":
            try:
                body = self._read_json_body()
                save_telegram_prefs(body)
                self._send_json(200, build_telegram_prefs_response())
            except Exception as exc:
                self._send_json(400, {"ok": False, "error": str(exc)})
            return

        if path == "/api/telegram/test":
            try:
                body = self._read_json_body()
                mode = str(body.get("mode") or "digest").lower()
                if mode == "ping":
                    info = build_telegram_prefs_response()
                    prefs = info["prefs"]
                    st = info["stats"]
                    status_lbl = "开启" if prefs["enabled"] else "全局静音"
                    msg = (
                        f"🔔 Entropy Telegram 通知链路测试成功\n"
                        f"总开关: {status_lbl} | 已勾选 {st['enabled_count']}/{st['total_count']} 项\n"
                        f"每日复盘时间: {prefs['daily_digest_time']} CST\n"
                        f"设置页面: {LEDGER_PUBLIC_URL}notifications"
                    )
                    ok, err = send_telegram_message(msg)
                    self._send_json(200 if ok else 400, {"ok": ok, "error": None if ok else err, "mode": "ping", "preview": msg})
                else:
                    dt = str(body.get("date") or "yesterday")
                    rep = STORE.get_daily_report(date_cst=dt)
                    msg = format_daily_digest(rep)
                    ok, err = send_telegram_message(msg)
                    self._send_json(200 if ok else 400, {"ok": ok, "error": None if ok else err, "mode": "digest", "date_cst": rep.get("date_cst"), "preview": msg})
            except Exception as exc:
                self._send_json(400, {"ok": False, "error": str(exc)})
            return

        if path == "/api/cashflows":
            try:
                body = self._read_json_body()
                rec = _change_flow(lambda: STORE.add_cash_flow(
                    date_cst=str(body.get("date_cst") or ""),
                    flow_type=str(body.get("flow_type") or ""),
                    category=str(body.get("category") or "portfolio"),
                    venue=str(body.get("venue") or "other"),
                    amount_usd=float(body.get("amount_usd") or 0.0),
                    note=str(body.get("note") or ""),
                ))
                self._send_json(200, {"ok": True, "cash_flow": rec})
            except Exception as exc:
                self._send_json(400, {"ok": False, "error": str(exc)})
            return

        self._send_json(404, {"error": "not_found"})

    def do_PUT(self) -> None:
        parsed = urlparse(self.path)
        if parsed.path == "/api/telegram/prefs":
            try:
                body = self._read_json_body()
                save_telegram_prefs(body)
                self._send_json(200, build_telegram_prefs_response())
            except Exception as exc:
                self._send_json(400, {"ok": False, "error": str(exc)})
            return
        self._send_json(404, {"error": "not_found"})

    def do_DELETE(self) -> None:
        assert STORE is not None
        parsed = urlparse(self.path)
        path = parsed.path
        if path.startswith("/api/cashflows/"):
            try:
                fid = int(path.rsplit("/", 1)[-1])
                ok = _change_flow(lambda: STORE.delete_cash_flow(fid))
                self._send_json(200, {"ok": ok, "deleted_id": fid})
            except Exception as exc:
                self._send_json(400, {"ok": False, "error": str(exc)})
            return
        self._send_json(404, {"error": "not_found"})


def main() -> None:
    global STORE
    STORE = LedgerStore(DB_PATH)
    # Initial backfill + live sample before accepting requests
    run_sampler_once()
    t = threading.Thread(target=sampler_loop, name="ledger-sampler", daemon=True)
    t.start()

    tg_bot = TelegramQueryBot(
        load_credentials=load_telegram_credentials,
        get_store=lambda: STORE,
        format_daily_digest=format_daily_digest,
        refresh_if_stale=refresh_if_stale,
        get_sampler_status=lambda: (LAST_SAMPLE_TS, LAST_SAMPLE_ERR),
        public_url=LEDGER_PUBLIC_URL,
        stop_event=STOP_EVENT,
    )
    tg_thread = threading.Thread(target=tg_bot.run_forever, name="telegram-bot-poller", daemon=True)
    tg_thread.start()

    httpd = ThreadingHTTPServer((BIND_HOST, BIND_PORT), LedgerHandler)

    def _sig(_signum, _frame):
        STOP_EVENT.set()
        threading.Thread(target=httpd.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, _sig)
    signal.signal(signal.SIGINT, _sig)

    print(
        f"[entropy-ledger] listening on http://{BIND_HOST}:{BIND_PORT} (db={DB_PATH}, sample={SAMPLE_INTERVAL_SEC}s)",
        flush=True,
    )
    httpd.serve_forever()


if __name__ == "__main__":
    main()
