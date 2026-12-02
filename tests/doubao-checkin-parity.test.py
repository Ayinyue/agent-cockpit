"""S4d parity: Doubao 签到行与 Python `ci_doubao` 同形（无凭据、无网络）。"""
import importlib.util
import json
import pathlib

ROOT = pathlib.Path(__file__).resolve().parents[1]
AGENTHUB = ROOT / "src-tauri" / "vendor" / "agenthub.py"
FIXTURE = ROOT / "tests" / "fixtures" / "doubao-checkin-parity.json"

INFO = {"name": "豆包测试号", "mobile": "138****0000"}
DETAIL = {"progress": {"total_amount": 1200}}
CHK = {
    "checked_in_today": False,
    "continuous_days": 3,
    "reward": {"reward_amount": 200},
}


def main():
    spec = importlib.util.spec_from_file_location("agenthub_doubao_parity", AGENTHUB)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    detail = {**DETAIL, "tasks": [{"task_kind": "daily_signin", "daily_checkin": CHK}]}
    module.doubao_cookie_header = lambda profile=None, work=False: ("synthetic-cookie", "fixture")
    module._doubao_account = lambda _cookie: (INFO, None)
    module.doubao_checkin_state = lambda _cookie: (detail, detail["tasks"][0], CHK)
    expected = module.ci_doubao(claim=False)
    if "error" in expected:
        raise SystemExit(f"Python ci_doubao failed: {expected['error']}")
    FIXTURE.parent.mkdir(parents=True, exist_ok=True)
    FIXTURE.write_text(
        json.dumps(
            {"info": INFO, "detail": detail, "expected_status": expected},
            ensure_ascii=False,
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )
    print(f"wrote {FIXTURE} keys={sorted(expected)}")


if __name__ == "__main__":
    main()
