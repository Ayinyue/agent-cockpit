"""scan-only 生命周期回归：停止事件、扫描锁幂等。"""
import importlib.util
import json
import pathlib
import sys
import tempfile
import threading
import types
from unittest import mock

ROOT = pathlib.Path(__file__).resolve().parents[1]
AGENTFIND = ROOT / "src-tauri" / "scripts" / "agentfind.py"


def load():
    spec = importlib.util.spec_from_file_location("af_scan_test", AGENTFIND)
    m = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = m
    spec.loader.exec_module(m)
    return m


def main():
    m = load()
    stop = threading.Event()
    calls = []

    def fake_refresh(con, sources, log=None):
        calls.append(1)
        stop.set()
        return {"new": 0, "updated": 0, "skipped": 0, "secs": 0.0}

    m.refresh = fake_refresh
    m.discover_sources = lambda: []
    m.retitles = lambda con: 0
    m.scan_worker(object(), stop=stop, say=lambda *_: None)
    assert calls == [1], calls

    with tempfile.TemporaryDirectory() as tmp:
        m.APP_DIR = pathlib.Path(tmp)
        m.SCAN_LOCK = m.APP_DIR / "scan.lock"
        m.SCAN_STATUS = m.APP_DIR / "scan-status.json"
        m.STATE.update(progress="ok", ready=True, last_scan=123.0)
        m._publish_scan_status()
        assert m.SCAN_STATUS.exists()
        assert '"ready": true' in m.SCAN_STATUS.read_text(encoding="utf-8")
        assert not list(m.APP_DIR.glob('.*.tmp'))
        first = m._scan_lock()
        second = m._scan_lock()
        assert first is not None and second is None
        first.close()
        third = m._scan_lock()
        assert third is not None
        third.close()

        calls = {"n": 0}
        def flock(fd, flags):
            calls["n"] += 1
            if calls["n"] == 2:
                raise OSError("held")
        fake = types.SimpleNamespace(flock=flock, LOCK_EX=1, LOCK_NB=2)
        sys.modules["fcntl"] = fake
        try:
            with mock.patch.object(m.os, "name", "posix"):
                posix_first = m._scan_lock()
                assert posix_first is not None
                assert m.SCAN_LOCK.read_text(encoding="ascii").isdigit()
                assert m._scan_lock() is None
                posix_first.close()
        finally:
            sys.modules.pop("fcntl", None)

        killed = []
        def fake_run(argv, **kwargs):
            assert argv[:2] == ["ps", "-eo"]
            return types.SimpleNamespace(stdout="111 python agentfind.py --scan-only\n")
        with mock.patch.object(m.os, "name", "posix"), \
             mock.patch.object(m, "already_running", lambda port: False), \
             mock.patch.object(m.subprocess, "run", fake_run), \
             mock.patch.object(m.os, "kill", lambda pid, sig: killed.append((pid, sig))):
            m.cmd_stop(8790)
        assert killed == [(111, m.signal.SIGTERM)], killed

        class FakeLock:
            def close(self):
                pass
        class FakeCon:
            def close(self):
                pass
        with mock.patch.object(m, "_scan_lock", lambda: FakeLock()), \
             mock.patch.object(m, "connect", lambda: FakeCon()), \
             mock.patch.object(m, "scan_worker", lambda con, stop=None: None):
            m.scan_only()
        status = json.loads(m.SCAN_STATUS.read_text(encoding="utf-8"))
        assert status["ready"] is False
        assert status["progress"] == "扫描器已停止"
    print("scan-only lifecycle: ok")


if __name__ == "__main__":
    main()
