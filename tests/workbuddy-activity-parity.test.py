"""S3 parity: Python `ci_workbuddy_activity` 与 Rust `activity_status_from` 同一 heatmap。"""
import importlib.util
import json
import pathlib
from types import SimpleNamespace

ROOT = pathlib.Path(__file__).resolve().parents[1]
AGENTHUB = ROOT / "src-tauri" / "vendor" / "agenthub.py"
FIXTURE = ROOT / "tests" / "fixtures" / "workbuddy-activity-parity.json"

RAW = {
    "cells": [
        {"date": "2099-01-01", "score": 2},
        {"date": "2098-12-31", "score": 1},
        {"date": "2098-12-30", "score": 0},
    ]
}


class FakeDate:
    @classmethod
    def today(cls):
        return cls()

    def isoformat(self):
        return "2099-01-01"


def main():
    spec = importlib.util.spec_from_file_location("agenthub_wb_activity", AGENTHUB)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    module.dt = SimpleNamespace(date=FakeDate)
    module._wb_cn_api = lambda *_a, **_k: (RAW, "")
    expected = module.ci_workbuddy_activity(claim=False)
    if "error" in expected:
        raise SystemExit(f"Python ci_workbuddy_activity failed: {expected['error']}")
    FIXTURE.parent.mkdir(parents=True, exist_ok=True)
    FIXTURE.write_text(
        json.dumps({"raw": RAW, "expected": expected}, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )
    print(f"wrote {FIXTURE} keys={sorted(expected)}")


if __name__ == "__main__":
    main()
