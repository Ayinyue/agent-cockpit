"""S6a parity: CodeArts SDK-HMAC 签名与签到行（无凭据、无网络）。"""
import datetime
import importlib.util
import json
import pathlib

ROOT = pathlib.Path(__file__).resolve().parents[1]
AGENTHUB = ROOT / "src-tauri" / "vendor" / "agenthub.py"
FIXTURE = ROOT / "tests" / "fixtures" / "codearts-sign-parity.json"
STATUS_FIXTURE = ROOT / "tests" / "fixtures" / "codearts-checkin-parity.json"

SESSION = {
    "accessKey": "synthetic-ak",
    "secretKey": "synthetic-sk",
    "securityToken": "synthetic-token",
    "userName": "CodeArts 测试号",
    "userId": "u-codearts",
    "expiresAt": 1900000000000,
}
ITEM = {
    "type": "USER_LOGIN",
    "campaignId": "campaign-1",
    "status": "ELIGIBLE",
    "claimable": True,
    "benefitAmount": 100,
    "benefitUnit": "CREDIT",
    "title": "每日签到",
    "extra": {"startTime": "2026-12-01T00:00:00Z", "endTime": "2026-12-31T23:59:59Z"},
}


def main():
    spec = importlib.util.spec_from_file_location("agenthub_codearts_parity", AGENTHUB)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)

    class FixedDatetime(datetime.datetime):
        @classmethod
        def now(cls, tz=None):
            return datetime.datetime(2026, 12, 2, 0, 0, 0, tzinfo=tz)

    headers = {
        "x-security-token": "synthetic-token",
        "agent-type": "PromptCenter",
        "content-type": "application/json",
        "x-language": "zh-cn",
        "x-snap-traceid": "0123456789abcdef0123456789abcdef",
    }
    old = module.dt.datetime
    module.dt.datetime = FixedDatetime
    try:
        signed = module._codearts_sign(
            "GET", module.CODEARTS_POLICY_CENTER + "/v1/ops/delivery?channel=DESKTOP",
            headers, "", "synthetic-ak", "synthetic-sk",
        )
    finally:
        module.dt.datetime = old

    module.CODEARTS_DIR = pathlib.Path("synthetic")
    module._codearts_session = lambda: SESSION
    module._codearts_daily_campaign = lambda _s: ITEM
    expected = module.ci_codearts(claim=False)
    if "error" in expected:
        raise SystemExit(f"Python ci_codearts failed: {expected['error']}")

    FIXTURE.parent.mkdir(parents=True, exist_ok=True)
    FIXTURE.write_text(json.dumps({
        "method": "GET",
        "url": module.CODEARTS_POLICY_CENTER + "/v1/ops/delivery?channel=DESKTOP",
        "ak": "synthetic-ak",
        "sk": "synthetic-sk",
        "date": "20261202T000000Z",
        "body": "",
        "authorization": signed["Authorization"],
    }, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    STATUS_FIXTURE.write_text(json.dumps({
        "session": SESSION, "item": ITEM, "expected": expected,
    }, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"wrote {FIXTURE} and {STATUS_FIXTURE}")


if __name__ == "__main__":
    main()
