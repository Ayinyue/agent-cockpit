"""S7c parity: 小浣熊签到日流水判定 fixture（无凭据、无网络）。"""
import importlib.util
import json
import pathlib

ROOT = pathlib.Path(__file__).resolve().parents[1]
AGENTHUB = ROOT / "src-tauri" / "vendor" / "agenthub.py"
FIXTURE = ROOT / "tests" / "fixtures" / "raccoon-checkin-parity.json"
TODAY = "2026-12-02"
BILLS = [
    {"bill_id": "d0", "points": 300, "biz_type": "daily_grant", "created_at": "2026-12-02T08:00:00", "expire_at": "2026-12-08T23:59:59"},
    {"bill_id": "d1", "points": 300, "biz_type": "daily_grant", "created_at": "2026-12-01T08:00:00", "expire_at": "2026-12-07T23:59:59"},
    {"bill_id": "d2", "points": 300, "biz_type": "daily_grant", "created_at": "2026-11-30T08:00:00", "expire_at": "2026-12-06T23:59:59"},
    {"bill_id": "c1", "points": -100, "biz_type": "desktop", "created_at": "2026-12-02T09:00:00"},
]


def main():
    spec = importlib.util.spec_from_file_location("agenthub_raccoon_checkin", AGENTHUB)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    daily = [it for it in BILLS if module._raccoon_is_daily(it, TODAY) and it["biz_type"] == "daily_grant"]
    streak = 0
    for n in range(30):
        day = (module.dt.date.fromisoformat(TODAY) - module.dt.timedelta(days=n)).isoformat()
        if any(module._raccoon_is_daily(it, day) and it["biz_type"] == "daily_grant" for it in BILLS):
            streak += 1
        else:
            break
    FIXTURE.parent.mkdir(parents=True, exist_ok=True)
    FIXTURE.write_text(json.dumps({
        "today": TODAY, "bills": BILLS,
        "expected": {"daily_count": len(daily), "expires_on": daily[0]["expire_at"], "streak": streak},
    }, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"wrote {FIXTURE} daily={len(daily)} streak={streak}")


if __name__ == "__main__":
    main()
