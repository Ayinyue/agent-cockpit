"""S3 parity: Python `ci_workbuddy` 与 Rust `signin_status_from` 同一签到响应。"""
import importlib.util
import json
import pathlib

ROOT = pathlib.Path(__file__).resolve().parents[1]
AGENTHUB = ROOT / "src-tauri" / "vendor" / "agenthub.py"
FIXTURE = ROOT / "tests" / "fixtures" / "workbuddy-signin-parity.json"

RAW = {
    "active": True,
    "today_checked_in": False,
    "streak_days": 3,
    "daily_credit": 100,
    "today_credit": 0,
    "total_credits": 300,
    "checkin_dates": ["2026-11-30", "2026-12-01", "2026-12-02"],
    "end_time": "2026-12-31 23:59",
}
LOGIN = {
    "token": "synthetic-workbuddy-token",
    "uid": "uid-1",
    "nickname": "WorkBuddy 账号",
    "domain": "www.codebuddy.cn",
}


def main():
    spec = importlib.util.spec_from_file_location("agenthub_wb_signin", AGENTHUB)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    module._wb_read_login = lambda *_a, **_k: (LOGIN, None)
    module._ci_req = lambda *_a, **_k: ({"code": 0, "data": RAW}, None)
    expected = module.ci_workbuddy(intl=False, claim=False)
    if "error" in expected:
        raise SystemExit(f"Python ci_workbuddy failed: {expected['error']}")
    FIXTURE.parent.mkdir(parents=True, exist_ok=True)
    FIXTURE.write_text(
        json.dumps({"raw": RAW, "expected": expected}, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )
    print(f"wrote {FIXTURE} keys={sorted(expected)}")


if __name__ == "__main__":
    main()
