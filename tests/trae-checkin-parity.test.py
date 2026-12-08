"""S4 parity: Trae CN 登录态解密 + 签到 status 与 Python `ci_trae` 同形。"""
import base64
import hashlib
import importlib.util
import json
import os
import pathlib
import tempfile

from cryptography.hazmat.primitives import padding
from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes

ROOT = pathlib.Path(__file__).resolve().parents[1]
AGENTHUB = ROOT / "tests" / "fixtures" / "agenthub.py"
FIXTURE = ROOT / "tests" / "fixtures" / "trae-checkin-parity.json"

LOGIN = {
    "token": "synthetic-trae-token",
    "expiredAt": "2030-01-01T00:00:00Z",
    "host": "https://api.trae.cn",
    "userId": "uid-trae",
    "account": {"username": "Trae 账号", "email": "trae@example.com"},
}
STATUS = {
    "enable": True,
    "checked_in": False,
    "did_checked_in": False,
    "consecutive_days": 4,
    "credits": 100,
    "extra_credits": 10,
}


def build_blob(trae_a):
    r = bytes(range(32))
    o = hashlib.sha512(r).digest()
    c = hashlib.sha512(o + trae_a).digest()
    n = c + trae_a
    padder = padding.PKCS7(128).padder()
    # _trae_decrypt_blob 会剥掉 64B SHA-512 校验头；fixture 必须补上这 64B。
    plain = b"\x00" * 64 + json.dumps(LOGIN, ensure_ascii=False).encode("utf-8")
    padded = padder.update(plain) + padder.finalize()
    enc = Cipher(algorithms.AES(n[:16]), modes.CBC(n[16:32])).encryptor()
    ct = enc.update(padded) + enc.finalize()
    return bytes([116, 99, 5, 16, 0, 0]) + r + ct


def main():
    spec = importlib.util.spec_from_file_location("agenthub_trae_parity", AGENTHUB)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    blob = build_blob(module.TRAE_A)
    with tempfile.TemporaryDirectory() as tmp:
        root = pathlib.Path(tmp)
        profile = root / "Trae CN"
        gs = profile / "User" / "globalStorage"
        gs.mkdir(parents=True)
        storage = {"iCubeAuthInfo://icube.cloudide:synthetic": base64.b64encode(blob).decode()}
        (gs / "storage.json").write_text(json.dumps(storage), encoding="utf-8")
        os.environ["APPDATA"] = tmp
        login, err = module._trae_read_login(profile)
        if login is None:
            raise SystemExit(f"Python _trae_read_login failed: {err}")
        response = {"code": 0, **STATUS}
        module._ci_req = lambda *_a, **_k: (response, None)
        expected = module.ci_trae(claim=False)
        if "error" in expected:
            raise SystemExit(f"Python ci_trae failed: {expected['error']}")
    FIXTURE.parent.mkdir(parents=True, exist_ok=True)
    text = json.dumps(
        {
            "blob_b64": base64.b64encode(blob).decode(),
            "expected_login": login,
            "response": response,
            "expected_status": expected,
        },
        ensure_ascii=False,
        indent=2,
    )
    # 夹具要进仓库：本机用户目录换占位，避免 personal-home-path 被隐私门拦下。
    home = str(pathlib.Path.home())
    if home:
        text = text.replace(home, "C:\\Users\\test")
    FIXTURE.write_text(text + "\n", encoding="utf-8")
    print(f"wrote {FIXTURE} keys={sorted(expected)}")


if __name__ == "__main__":
    main()
