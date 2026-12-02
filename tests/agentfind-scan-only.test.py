"""scan-only 生命周期回归：停止事件、扫描锁幂等。"""
import importlib.util
import pathlib
import sys
import tempfile
import threading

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
        first = m._scan_lock()
        second = m._scan_lock()
        assert first is not None and second is None
        first.close()
        third = m._scan_lock()
        assert third is not None
        third.close()
    print("scan-only lifecycle: ok")


if __name__ == "__main__":
    main()
