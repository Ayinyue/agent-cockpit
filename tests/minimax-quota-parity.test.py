"""S7b parity: MiniMax credit/details → groups fixture（无凭据、无网络）。"""
import importlib.util
import json
import pathlib

ROOT = pathlib.Path(__file__).resolve().parents[1]
AGENTHUB = ROOT / "src-tauri" / "vendor" / "agenthub.py"
FIXTURE = ROOT / "tests" / "fixtures" / "minimax-quota-parity.json"

DETAILS = [
    {"granted_amount": 400, "consumed_amount": 100, "remaining_amount": 300,
     "credit_type": 2, "expire_at_ms": 1893456000000, "granted_at_ms": 1794000000000},
    {"granted_amount": 1000, "consumed_amount": 0, "remaining_amount": 1000,
     "credit_type": 1, "expire_at_ms": 0, "granted_at_ms": 1794000000000},
]


class Resp:
    def __init__(self, obj): self.obj = obj
    def __enter__(self): return self
    def __exit__(self, *a): return False
    def read(self): return json.dumps(self.obj).encode()


def main():
    spec = importlib.util.spec_from_file_location("agenthub_minimax_parity", AGENTHUB)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    module._minimax_auth_files = lambda profile=None: [(pathlib.Path("synthetic-auth.json"), pathlib.Path("synthetic-state.json"))]
    module._minimax_access = lambda profile=None, live=True: ("synthetic-token", "synthetic-auth.json", False)
    module._minimax_user_id = lambda: "u-minimax"
    module.direct_open = lambda req, timeout=12: Resp({
        "base_resp": {"status_code": 0},
        "details": DETAILS,
        "total_count": len(DETAILS),
    })
    out = module.minimax_credit()
    if "error" in out:
        raise SystemExit(f"Python minimax_credit failed: {out['error']}")
    data = out["data"]
    packs = [{
        "name": "签到" if t["credit_type"] == 2 else "购买" if t["credit_type"] == 1 else "积分",
        "total": t["granted_amount"], "used": t["consumed_amount"],
        "remaining": t["remaining_amount"], "expiresAt": t["expire_at_ms"],
        "grantedAtMs": t["granted_at_ms"],
    } for t in DETAILS]
    FIXTURE.parent.mkdir(parents=True, exist_ok=True)
    FIXTURE.write_text(json.dumps({
        "packs": packs, "expected_groups": data["vendorGroups"],
    }, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"wrote {FIXTURE} groups={len(data['vendorGroups'])}")


if __name__ == "__main__":
    main()
