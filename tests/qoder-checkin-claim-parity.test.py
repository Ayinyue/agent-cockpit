"""S2 claim parity: 捕获 Python `ci_qoder(claim=True)` 的 POST 与响应解析。

不联网、不真实领取：`_ci_req` 打桩，GET 返回合成活动，POST 返回合成 claim 结果。
生成 `tests/fixtures/qoder-checkin-claim-parity.json`。
"""
import importlib.util
import json
import pathlib
from urllib.parse import urlsplit

ROOT = pathlib.Path(__file__).resolve().parents[1]
AGENTHUB = ROOT / "src-tauri" / "vendor" / "agenthub.py"
FIXTURE = ROOT / "tests" / "fixtures" / "qoder-checkin-claim-parity.json"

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
CLAIM_RESPONSE = {"data": {"claimStatus": "CLAIMED", "amount": 100}}


def main():
    spec = importlib.util.spec_from_file_location("agenthub_claim_parity", AGENTHUB)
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
    module._qoder_cosy_headers = lambda *_a, **_k: {"Authorization": "Bearer synthetic-token"}
    calls = []

    def fake_req(url, headers, body=None, **_kw):
        calls.append({"url": url, "body": body, "headers": headers})
        if body is None:
            return RAW, None
        return CLAIM_RESPONSE, None

    module._ci_req = fake_req
    outcome = module.ci_qoder("qoder-cn", claim=True, profile="synthetic")
    posts = [c for c in calls if c["body"] is not None]
    if len(posts) != 1:
        raise SystemExit(f"expected one claim POST, got {len(posts)}")
    post = posts[0]
    path = urlsplit(post["url"]).path
    expected_plan = {
        "dry_run": True,
        "method": "POST",
        "path": path,
        "url": post["url"],
        "body": json.dumps(post["body"]),
        "campaign_id": "c1",
        "reward": 100,
        "device_token": False,
    }
    expected_outcome = {
        key: outcome.get(key) for key in ("claimed", "already", "message", "credit")
    }
    FIXTURE.parent.mkdir(parents=True, exist_ok=True)
    FIXTURE.write_text(
        json.dumps(
            {
                "raw": RAW,
                "claim_response": CLAIM_RESPONSE,
                "expected_plan": expected_plan,
                "expected_outcome": expected_outcome,
            },
            ensure_ascii=False,
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )
    print(f"wrote {FIXTURE} post={path} outcome={expected_outcome}")


if __name__ == "__main__":
    main()
