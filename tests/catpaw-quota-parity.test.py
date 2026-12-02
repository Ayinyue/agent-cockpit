"""S5a parity: CatPaw 额度 raw → cmd_quota entry 的聚合余额/分组（无凭据、无网络）。"""
import importlib.util
import json
import pathlib

ROOT = pathlib.Path(__file__).resolve().parents[1]
AGENTHUB = ROOT / "src-tauri" / "vendor" / "agenthub.py"
FIXTURE = ROOT / "tests" / "fixtures" / "catpaw-quota-parity.json"

DATA = {
    "userId": "u-catpaw",
    "userType": "妙手账号",
    "subscriptionPackageName": "体验版",
    "expiresAt": 0,
    "isQuotaExceeded": False,
    "totalUsagePercentage": 0,
    "vendorGroups": [{
        "name": "积分包",
        "unit": "积分",
        "total": None,
        "used": None,
        "remaining": 200.0,
        "expiresAt": 0,
        "scope": "妙手内置模型通用（按模型倍率扣减）；当前免费：auto",
        "note": "体验版积分按模型倍率扣减；2027-01-01 00:00 刷新；"
                "接口只给聚合余额，不拆每包剩余",
        "items": [{
            "label": "体验版（套餐包）",
            "total": 200,
            "used": None,
            "left": None,
            "unit": "积分",
            "expires_on": "2027-01-01 00:00",
            "spec": True,
            "detail": "每期发放 200 Credits · 长期有效 · 2027-01-01 00:00 刷新",
        }],
    }],
    "raw": {"balance": {}, "user": {}, "models": []},
}
RAW = {
    "data": DATA,
    "who": {"name": "妙手测试号", "userId": "u-catpaw", "mobile": "", "plan": "体验版"},
    "source": "server",
    "auth_from": "synthetic",
    "auth_kind": "明文 accessToken（auth.json）",
}


def main():
    spec = importlib.util.spec_from_file_location("agenthub_catpaw_parity", AGENTHUB)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    buckets = module.credit_buckets(DATA)
    groups = module.credit_groups(buckets)
    lefts = [g["left"] for g in groups if g.get("left") is not None]
    totals = [g["total"] for g in groups if g.get("total") is not None]
    expected = {
        "product": "catpaw",
        "account": "妙手测试号",
        "userId": "u-catpaw",
        "userType": "妙手账号",
        "left": round(sum(lefts), 8) if lefts else None,
        "total": round(sum(totals), 8) if totals else None,
        "expires": module.exp_text(DATA["expiresAt"]),
        "exceeded": DATA["isQuotaExceeded"],
        "source": "server",
        "liveError": "",
        "authFrom": "synthetic",
        "authKind": "明文 accessToken（auth.json）",
        "plan": "体验版",
        "buckets": buckets,
        "groups": groups,
    }
    FIXTURE.parent.mkdir(parents=True, exist_ok=True)
    FIXTURE.write_text(
        json.dumps({"raw": RAW, "expected": expected}, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )
    print(f"wrote {FIXTURE} left={expected['left']} buckets={len(buckets)} groups={len(groups)}")


if __name__ == "__main__":
    main()
