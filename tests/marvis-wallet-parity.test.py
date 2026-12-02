"""S7f parity: Marvis 日志 token.wallet 解析 fixture（无凭据、无网络）。"""
import importlib.util
import json
import pathlib
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[1]
AGENTHUB = ROOT / "src-tauri" / "vendor" / "agenthub.py"
FIXTURE = ROOT / "tests" / "fixtures" / "marvis-wallet-parity.json"
LOG = r'x \\"action\\":\\"token.wallet\\",\\"data\\":{\\"avail_tokens\\":\\"123.5\\",\\"total_tokens\\":\\"200\\",\\"total_cost\\":\\"76.5\\",\\"bad\\":\\"9'


def main():
    spec = importlib.util.spec_from_file_location("agenthub_marvis_parity", AGENTHUB)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    with tempfile.TemporaryDirectory() as tmp:
        p = pathlib.Path(tmp) / "Marvis.log"
        p.write_text(LOG, encoding="utf-8")
        module._marvis_logs = lambda: [p]
        wallet, _ = module._marvis_wallet_from_log()
    if wallet is None:
        raise SystemExit("python _marvis_wallet_from_log did not match synthetic log")
    FIXTURE.parent.mkdir(parents=True, exist_ok=True)
    FIXTURE.write_text(json.dumps({
        "log": LOG, "expected": wallet,
    }, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"wrote {FIXTURE} keys={sorted(wallet)}")


if __name__ == "__main__":
    main()
