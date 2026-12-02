"""S2 checkin parity: Python `ci_qoder` 与 Rust `campaigns_from` 吃同一份活动响应。

不联网、不读真实账号：直接给 Python 打桩 login/campaigns，Rust 只解析同一份 raw。
生成 `tests/fixtures/qoder-checkin-parity.json`。
"""
import importlib.util
import json
import pathlib

ROOT = pathlib.Path(__file__).resolve().parents[1]
AGENTHUB = ROOT / "src-tauri" / "vendor" / "agenthub.py"
FIXTURE = ROOT / "tests" / "fixtures" / "qoder-checkin-parity.json"

RAW = {
    "showCampaign": True,
    "claimable": True,
    "campaigns": [
        {
            "actionType": "CLAIM_BENEFIT",
            "claimStatus": "CLAIMABLE",
            "campaignKey": "daily",
            "campaignId": "c1",
            "endAt": 1893456000,
            "benefit": {"amount": 100, "kind": "credits", "validity": {"days": 30}},
        }
    ],
}
CAMPAIGN = {
    "show": True,
    "claimable": True,
    "state": "claimable",
    "campaign": "daily",
    "campaign_id": "c1",
    "reward": 100,
    "kind": "credits",
    "valid_days": 30,
    "ends_at": 1893456000,
    "all": 1,
}


def main():
    spec = importlib.util.spec_from_file_location("agenthub_checkin_parity", AGENTHUB)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    module._qoder_read_login = lambda _d: (
        {
            "token": "synthetic-token",
            "who": {"name": "额度账号"},
            "from": "synthetic",
            "kind": "auth.v1.dat",
            "cached": None,
        },
        None,
    )
    module._qoder_machine_identity = lambda *_a, **_k: None
    module._qoder_cosy_headers = lambda *_a, **_k: {}
    module._qoder_campaigns = lambda *_a, **_k: (CAMPAIGN, None)
    expected = module.ci_qoder("qoder-cn", claim=False, profile="synthetic")
    if "error" in expected:
        raise SystemExit(f"Python ci_qoder failed: {expected['error']}")
    FIXTURE.parent.mkdir(parents=True, exist_ok=True)
    FIXTURE.write_text(
        json.dumps({"raw": RAW, "expected": expected}, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )
    print(f"wrote {FIXTURE} keys={sorted(expected)}")


if __name__ == "__main__":
    main()
