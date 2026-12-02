"""S7d parity: DSH 人民币余额整形 fixture（无凭据、无网络）。"""
import importlib.util
import json
import pathlib

ROOT = pathlib.Path(__file__).resolve().parents[1]
AGENTHUB = ROOT / "src-tauri" / "vendor" / "agenthub.py"
FIXTURE = ROOT / "tests" / "fixtures" / "dsh-quota-parity.json"

LOGIN = {"token": "synthetic", "origin": "https://platform.deepseek.com",
         "device_id": "dev-1", "from": "synthetic"}
SUMMARY = {
    "normal_wallets": [{"balance": 12.5}], "bonus_wallets": [{"balance": 3.0}],
    "total_costs": [{"amount": 4.5}],
}
PROF = {"id": "u-dsh", "currency": "CNY", "email": "dsh@example.com",
        "mobile_number": "138****0000", "id_profile": {"provider": "WECHAT", "name": "DSH 测试号"}}
BON = [{"campaign": "新人赠送", "amount": 3.0, "expires_at": "2030-01-01T00:00:00"}]


def main():
    spec = importlib.util.spec_from_file_location("agenthub_dsh_parity", AGENTHUB)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    module._dsh_login = lambda profile=None: (LOGIN, [])
    module._dsh_get = lambda origin, path, token: ({
        "/api/v0/users/get_user_summary": SUMMARY,
        "/auth-api/v0/users/current": PROF,
        "/api/v0/users/get_unnotified_bonuses": BON,
    }.get(path), None)
    out = module.dsh_credit()
    if "error" in out:
        raise SystemExit(f"Python dsh_credit failed: {out['error']}")
    FIXTURE.parent.mkdir(parents=True, exist_ok=True)
    FIXTURE.write_text(json.dumps({
        "login": LOGIN, "summary": SUMMARY, "profile": PROF, "bonus": BON,
        "expected": out,
    }, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"wrote {FIXTURE} groups={len(out['data']['vendorGroups'])}")


if __name__ == "__main__":
    main()
