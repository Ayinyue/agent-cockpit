"""S7a parity: AStudio FEFO 摊派 fixture（无凭据、无网络）。"""
import importlib.util
import json
import pathlib

ROOT = pathlib.Path(__file__).resolve().parents[1]
AGENTHUB = ROOT / "src-tauri" / "vendor" / "agenthub.py"
FIXTURE = ROOT / "tests" / "fixtures" / "astudio-quota-parity.json"

GRANTS = [
    {"asset": "GENERAL_POINTS", "total": 100.0, "_exp_ms": 1000, "_grant_ms": 0, "label": "早到期"},
    {"asset": "GENERAL_POINTS", "total": 100.0, "_exp_ms": 2000, "_grant_ms": 0, "label": "晚到期"},
    {"asset": "SPARK_POINTS", "total": 50.0, "_exp_ms": 3000, "_grant_ms": 0, "label": "星火"},
]
DEBITS = [
    {"assetCode": "GENERAL_POINTS", "amount": 50.0, "_use_ms": 500},
    {"assetCode": "GENERAL_POINTS", "amount": 80.0, "_use_ms": 1500},
]


def main():
    spec = importlib.util.spec_from_file_location("agenthub_astudio_parity", AGENTHUB)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    alloc = module._astudio_allocate(GRANTS, DEBITS, 0)
    if alloc is None:
        raise SystemExit("python _astudio_allocate returned None")
    FIXTURE.parent.mkdir(parents=True, exist_ok=True)
    FIXTURE.write_text(json.dumps({
        "grants": GRANTS,
        "debits": DEBITS,
        "expected": {
            "left": [alloc["left"][i] for i in range(len(GRANTS))],
            "used": [alloc["used"][i] for i in range(len(GRANTS))],
        },
    }, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"wrote {FIXTURE} left={alloc['left']}")


if __name__ == "__main__":
    main()
