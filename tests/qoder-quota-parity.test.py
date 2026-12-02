"""S2 parity fixture: Python `_qoder_fetch_usage` 与 Rust `fetch_quota_raw` 吃同一份响应。

不联网、不读真实账号：本地 HTTP server 返回合成 payload，双方都用同一个 synthetic token。
生成 `tests/fixtures/qoder-quota-parity.json`；Rust 测试读同一文件的 raw，逐字段比对 data。
"""
import importlib.util
import json
import pathlib
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = pathlib.Path(__file__).resolve().parents[1]
AGENTHUB = ROOT / "src-tauri" / "vendor" / "agenthub.py"
FIXTURE = ROOT / "tests" / "fixtures" / "qoder-quota-parity.json"

RAW = {
    "userId": "u-quota",
    "userQuota": {"total": 100, "used": 40, "remaining": 60},
    "addOnQuota": {"total": 20, "used": 5, "remaining": 15},
    "dedicated_resource_packages": [
        {"id": "pack-1", "name": "赠送包", "total": 10, "used": 2, "remaining": 8,
         "expiresAt": 1893456000000},
    ],
    "expiresAt": 1893456000000,
    "subscriptionPackageName": "Pro",
    "totalUsagePercentage": 0.4,
}


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path != "/api/v2/quota/usage":
            self.send_error(404)
            return
        body = json.dumps(RAW, ensure_ascii=False).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_args):
        pass


def load_agenthub():
    spec = importlib.util.spec_from_file_location("agenthub_parity", AGENTHUB)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def main():
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        base = f"http://127.0.0.1:{server.server_address[1]}"
        module = load_agenthub()
        module.QODER_API["qoder-cn"] = base
        data, error = module._qoder_fetch_usage("qoder-cn", "quota-token")
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
    if error is not None:
        raise SystemExit(f"Python fetch failed: {error}")

    def f(v):
        try:
            return float(v)
        except (TypeError, ValueError):
            return 0.0

    buckets = module.credit_buckets(data)
    groups = module.credit_groups(buckets)
    gl = [g.get("left") for g in groups if g.get("left") is not None]
    gt = [g.get("total") for g in groups if g.get("total") is not None]
    left = round(sum(f(v) for v in gl), 8) if gl else None
    total = round(sum(f(v) for v in gt), 8) if gt else None
    entry = {
        "product": "qoder-cn",
        "account": "额度账号",
        "userId": data.get("userId"),
        "userType": data.get("userType"),
        "left": left,
        "total": total,
        "expires": module.exp_text(data.get("expiresAt")),
        "exceeded": data.get("isQuotaExceeded"),
        "source": "server",
        "liveError": "",
        "authFrom": "synthetic",
        "authKind": "auth.v1.dat",
        "plan": data.get("subscriptionPackageName") or "",
        "buckets": buckets,
        "groups": groups,
    }

    FIXTURE.parent.mkdir(parents=True, exist_ok=True)
    FIXTURE.write_text(
        json.dumps(
            {"raw": RAW, "expected": data, "expected_entry": entry},
            ensure_ascii=False,
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )
    print(f"wrote {FIXTURE} keys={sorted(data)} groups={len(groups)}")


if __name__ == "__main__":
    main()
