"""T16 冒烟：驾驶舱 `--agentcrypt` 子命令与 agenthub.py 的 AESGCM 适配层。

全部使用合成密钥/明文，不读取任何真实登录态。

用法：
    python tests/agentcrypt-helper.test.py
    AGENTCOCKPIT_EXE=<exe> python tests/agentcrypt-helper.test.py

没有已构建的 exe 或当前 python 缺 cryptography 时跳过（exit 0）：
Rust 侧原语与协议已由 `cargo test agentcrypt` 覆盖，本脚本只验证跨语言接线。
"""
import base64
import importlib.util
import json
import os
import pathlib
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
EXE = pathlib.Path(
    os.environ.get("AGENTCOCKPIT_EXE")
    or (ROOT / "src-tauri" / "target-agent" / "debug" / "agent-cockpit.exe")
)
AGENTHUB = ROOT / "src-tauri" / "vendor" / "agenthub.py"


def skip(message):
    print(f"SKIP: {message}")
    sys.exit(0)


if not EXE.is_file():
    skip(f"未找到 {EXE}")
try:
    from cryptography.hazmat.primitives import padding
    from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes
    from cryptography.hazmat.primitives.ciphers.aead import AESGCM as RealAESGCM
except ImportError:
    skip("当前 python 没有 cryptography")


def b64(raw):
    return base64.b64encode(raw).decode("ascii")


def call_once(request):
    run = subprocess.run(
        [str(EXE), "--agentcrypt"],
        input=json.dumps(request) + "\n",
        capture_output=True,
        text=True,
        encoding="utf-8",
        timeout=30,
    )
    if run.returncode != 0:
        raise AssertionError(f"一次性子命令退出码 {run.returncode}: {run.stderr[:300]}")
    return json.loads(run.stdout.strip())


def main():
    key = bytes(range(32))
    nonce = bytes(range(12))
    plain = b"t16-helper-e2e"
    ct = RealAESGCM(key).encrypt(nonce, plain, None)

    # 1) 一次性子命令
    reply = call_once({"op": "gcm", "key": b64(key), "nonce": b64(nonce), "ciphertext": b64(ct)})
    assert reply["ok"] is True, reply
    assert base64.b64decode(reply["plaintext"]) == plain

    # 2) 常驻 server：同一进程连续处理 GCM 与 CBC-128
    key16, iv = bytes(range(16)), bytes(range(16, 32))
    padder = padding.PKCS7(128).padder()
    cbc_plain = b"t16-trae-cbc"
    enc = Cipher(algorithms.AES(key16), modes.CBC(iv)).encryptor()
    cbc_ct = enc.update(padder.update(cbc_plain) + padder.finalize()) + enc.finalize()

    proc = subprocess.Popen(
        [str(EXE), "--agentcrypt-server"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
        encoding="utf-8",
        bufsize=1,
    )
    try:
        for request, expected in [
            ({"op": "gcm", "key": b64(key), "nonce": b64(nonce), "ciphertext": b64(ct)}, plain),
            ({"op": "cbc", "key": b64(key16), "iv": b64(iv), "ciphertext": b64(cbc_ct)}, cbc_plain),
        ]:
            proc.stdin.write(json.dumps(request) + "\n")
            proc.stdin.flush()
            reply = json.loads(proc.stdout.readline())
            assert reply["ok"] is True, reply
            assert base64.b64decode(reply["plaintext"]) == expected
    finally:
        proc.stdin.close()
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.terminate()
            proc.wait(timeout=10)

    # 3) agenthub.py 适配层：优先走 Rust，且 helper 缺失时仍能回退
    os.environ["AGENTCOCKPIT_HELPER"] = str(EXE)
    spec = importlib.util.spec_from_file_location("agenthub_t16", AGENTHUB)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    assert module.AESGCM(key).decrypt(nonce, ct, None) == plain, "Rust 适配层结果不一致"
    assert module._agentcrypt("cbc", key=key16, iv=iv, ciphertext=cbc_ct) == cbc_plain, "CBC 适配层结果不一致"

    module._AGENTCRYPT_PROC = None
    os.environ.pop("AGENTCOCKPIT_HELPER", None)
    assert module.AESGCM(key).decrypt(nonce, ct, None) == plain, "cryptography 回退结果不一致"

    print("T16 helper e2e: 4/4 通过（一次性 / 常驻 / Rust 适配 / cryptography 回退）")


if __name__ == "__main__":
    main()
