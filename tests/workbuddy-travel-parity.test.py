"""S3 parity: Python `ci_workbuddy_travel` 与 Rust `travel_status_from` 同一 status/records。"""
import datetime
import importlib.util
import json
import pathlib
from types import SimpleNamespace

ROOT = pathlib.Path(__file__).resolve().parents[1]
AGENTHUB = ROOT / "src-tauri" / "vendor" / "agenthub.py"
FIXTURE = ROOT / "tests" / "fixtures" / "workbuddy-travel-parity.json"

TODAY = "2099-01-01"
ARRIVE = int(datetime.datetime(2099, 1, 1, 8, 30).timestamp())
CLAIMED = int(datetime.datetime(2099, 1, 1, 0, 10).timestamp())
STATUS = {
    "state": "arrived",
    "daily_limit_reached": False,
    "reward_credit": 10,
    "arrive_at": ARRIVE,
}
RECORDS = {"records": [{"claimed_at": CLAIMED}]}
LOGIN = {
    "token": "synthetic-workbuddy-token",
    "uid": "uid-1",
    "nickname": "WorkBuddy 账号",
    "domain": "www.codebuddy.cn",
}


class FakeDate:
    @classmethod
    def today(cls):
        return cls()

    def isoformat(self):
        return TODAY


def main():
    spec = importlib.util.spec_from_file_location("agenthub_wb_travel", AGENTHUB)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    module._wb_read_login = lambda *_a, **_k: (LOGIN, None)
    module.dt = SimpleNamespace(date=FakeDate, datetime=datetime.datetime)

    def api(path, *_a, **_k):
        if "travel/status" in path:
            return STATUS, ""
        if "travel/records" in path:
            return RECORDS, ""
        raise AssertionError(path)

    module._wb_cn_api = api
    expected = module.ci_workbuddy_travel(claim=False)
    if "error" in expected:
        raise SystemExit(f"Python ci_workbuddy_travel failed: {expected['error']}")
    FIXTURE.parent.mkdir(parents=True, exist_ok=True)
    FIXTURE.write_text(
        json.dumps(
            {"status": STATUS, "records": RECORDS, "expected": expected},
            ensure_ascii=False,
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )
    print(f"wrote {FIXTURE} keys={sorted(expected)}")


if __name__ == "__main__":
    main()
