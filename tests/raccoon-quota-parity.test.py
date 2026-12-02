"""S7c parity: 小浣熊流水重建 FEFO/到期清零 fixture（无凭据、无网络）。"""
import importlib.util
import json
import pathlib

ROOT = pathlib.Path(__file__).resolve().parents[1]
AGENTHUB = ROOT / "src-tauri" / "vendor" / "agenthub.py"
FIXTURE = ROOT / "tests" / "fixtures" / "raccoon-quota-parity.json"
BILLS = [
    {"bill_id": "g1", "points": 300, "biz_type": "daily_grant",
     "created_at": "2026-11-01T00:00:00", "expire_at": "2026-11-02T23:59:59"},
    {"bill_id": "c1", "points": -100, "biz_type": "desktop", "created_at": "2026-11-01T10:00:00"},
    {"bill_id": "e1", "points": -200, "biz_type": "daily_expire",
     "created_at": "2026-11-02T23:59:59", "expire_at": "2026-11-02T23:59:59"},
]


def main():
    spec = importlib.util.spec_from_file_location("agenthub_raccoon_parity", AGENTHUB)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    rebuilt = module._raccoon_rebuild(BILLS, 1893456000000)
    grants = [{
        "pts": pts, "exp_ms": exp, "left": left,
        "used": it.get("_used", pts - left), "voided": it.get("_voided", 0),
        "derived": bool(it.get("_derived")),
    } for pts, exp, it, left in rebuilt["grants"]]
    FIXTURE.parent.mkdir(parents=True, exist_ok=True)
    FIXTURE.write_text(json.dumps({
        "bills": BILLS,
        "expected": {"grants": grants, "consumed": rebuilt["consumed"]},
    }, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"wrote {FIXTURE} grants={len(grants)} consumed={rebuilt['consumed']}")


if __name__ == "__main__":
    main()
