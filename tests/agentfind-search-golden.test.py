"""AF-3 golden：同一 AgentFind 索引上 Python search 与 Rust search 的查询结果对照。"""
import base64
import importlib.util
import json
import pathlib
import sqlite3
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[1]
AGENTFIND = ROOT / "tests" / "fixtures" / "agentfind.py"
SRC_FIXTURE = ROOT / "tests" / "fixtures" / "agentfind-index-golden.json"
OUT = ROOT / "tests" / "fixtures" / "agentfind-search-golden.json"

KEYS = ["sid", "source", "label", "title", "project", "project_name", "started",
        "ended", "day", "n_msg", "models", "branch", "src_file", "artifacts",
        "hits", "score", "auto", "open_level", "snippets"]


def scrub_path(value):
    """夹具要进仓库：把生成时的本机用户目录换成占位，避免把 personal-home-path 带进去。"""
    home = str(pathlib.Path.home())
    if not value or not home:
        return value
    return value.replace(home, "C:\\Users\\test")


def parse_source(m, kind, path, src, label):
    if kind == "opencode_db":
        return m.parse_opencode_db(path, src, label)
    if kind == "copilot_db":
        return m.parse_copilot_db(path, src, label)
    if kind == "trae_memory":
        return m.parse_trae_memory(path)
    return m.parse_transcript_file(path, src, label)


def main():
    spec = importlib.util.spec_from_file_location("agentfind_search_golden", AGENTFIND)
    m = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = m
    spec.loader.exec_module(m)

    fixture = json.loads(SRC_FIXTURE.read_text(encoding="utf-8"))
    with tempfile.TemporaryDirectory() as tmp:
        root = pathlib.Path(tmp)
        index = root / "index.sqlite"
        con = sqlite3.connect(index)
        con.row_factory = sqlite3.Row
        con.executescript(m.SCHEMA)
        for src in fixture["sources"]:
            p = root / src["path"]
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_bytes(base64.b64decode(src["b64"]))
            for parsed in parse_source(m, src["kind"], p, src["source"], src["label"]):
                parsed.src_file = scrub_path(parsed.src_file)
                m.store_session(con, parsed)
        con.execute("update session set auto=1 where sid='opencode|s-open'")
        old = m.Parsed(sid="s-day2", source="codex", label="Codex CLI", src_file="")
        old.title = "旧会话"
        old.started = old.ended = 1767139200.0
        old.auto = 1
        old.messages = [(1767139200.0, "user", "旧记录")]
        m.store_session(con, old)
        con.commit()

        queries = [
            {"q": "Rust", "limit": 10},
            {"q": "Rust schema", "limit": 10},
            {"q": "FTS5", "limit": 10},
            {"q": "OpenCode", "limit": 10},
            {"q": "schema", "sources": ["codex"], "limit": 10},
            {"q": "schema", "sort": "time", "limit": 10},
            {"q": "schema", "sort": "time_asc", "limit": 10},
            {"q": "OpenCode", "hide_auto": True, "limit": 10},
            {"q": "绝对不存在的词", "limit": 10},
        ]
        out = []
        for q in queries:
            res = m.search(con, q["q"], sources=q.get("sources"), limit=q.get("limit", 60),
                           sort=q.get("sort", "relevance"), hide_auto=q.get("hide_auto", False),
                           project=q.get("project"), project_query=q.get("project_query"))
            out.append({**q, "expected": [{k: r.get(k) for k in KEYS} for r in res]})
        browse_rows, browse_total = m.recent_sessions(con, limit=60)
        browse = {"expected": [{k: r.get(k) for k in KEYS} for r in browse_rows],
                  "total": browse_total}
        project_rows, project_total = m.recent_sessions(con, limit=60, project_query="open")
        browse_project = {"expected": [{k: r.get(k) for k in KEYS} for r in project_rows],
                          "total": project_total}
        sessions = [{k: r.get(k) for k in KEYS} for r in m.session_index(con)]
        browse_days = m.browse(con)
        detail = m.session_detail(con, "codex|s-codex")
        con.close()
        index_b64 = base64.b64encode(index.read_bytes()).decode()

    OUT.write_text(json.dumps({"index_b64": index_b64, "queries": out, "browse": browse,
                              "browse_project": browse_project,
                              "sessions": sessions, "browse_days": browse_days,
                              "detail": detail}, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"wrote {OUT} queries={len(out)}")


if __name__ == "__main__":
    main()
