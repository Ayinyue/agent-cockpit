"""S5 release audit: no embedded Python/agenthub payload may return.

Also checks the built release executable when AGENTCOCKPIT_RELEASE_EXE is set.
The test intentionally does not scan tests/fixtures: agenthub.py is retained
there only for cross-language golden generation.
"""
import json
import os
import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]
SRC = ROOT / "src-tauri" / "src"
VENDOR = ROOT / "src-tauri" / "vendor"
PAYLOADS = ("python-embed.zip", "agenthub.py", "agenthub-libs.zip", "console.html")


def main():
    for name in PAYLOADS:
        assert not (VENDOR / name).exists(), f"production vendor payload returned: {name}"
    config = json.loads((ROOT / "src-tauri" / "tauri.conf.json").read_text(encoding="utf-8"))
    resources = config["bundle"]["resources"]
    assert resources == {
        "../LICENSE": "LICENSE",
        "../THIRD_PARTY_NOTICES.md": "THIRD_PARTY_NOTICES.md",
        "../docs/third-party/": "licenses/",
    }, resources
    source = "\n".join(p.read_text(encoding="utf-8", errors="ignore")
                       for p in SRC.glob("*.rs"))
    for needle in ('include_bytes!("../vendor/python-embed.zip")',
                   'include_str!("../vendor/agenthub.py")',
                   'bundled_python', 'bundled_agenthub', 'agenthub::command'):
        assert needle not in source, f"Rust production source still references {needle}"
    exe = os.environ.get("AGENTCOCKPIT_RELEASE_EXE")
    if exe:
        path = pathlib.Path(exe)
        assert path.is_file(), path
        raw = path.read_bytes().decode("latin1", "ignore")
        for needle in PAYLOADS:
            assert needle not in raw, f"release executable still contains {needle}"
    print("S5 payload audit: ok")


if __name__ == "__main__":
    main()
