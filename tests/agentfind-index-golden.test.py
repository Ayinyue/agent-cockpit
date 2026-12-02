"""AF-1 golden：五类 AgentFind 来源 → Python Parsed 期望 + Rust 合成源 fixture。"""
import base64
import importlib.util
import json
import pathlib
import sqlite3
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[1]
AGENTFIND = ROOT / "src-tauri" / "scripts" / "agentfind.py"
FIXTURE = ROOT / "tests" / "fixtures" / "agentfind-index-golden.json"


def parsed_dict(p):
    return {
        "sid": p.sid, "source": p.source, "label": p.label, "src_file": "",
        "project": p.project, "title": p.title,
        "started": p.started, "ended": p.ended, "branch": p.branch,
        "models": sorted(p.models), "messages": [
            {"ts": ts, "role": role, "text": text} for ts, role, text in p.messages],
        "artifacts": sorted(p.artifacts), "auto": p.auto,
        "signal": None if not p.signal else {
            "ts": p.signal[0], "kind": p.signal[1],
            "summary": p.signal[2], "call_id": p.signal[3]},
    }


def main():
    spec = importlib.util.spec_from_file_location("agentfind_golden", AGENTFIND)
    m = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = m
    spec.loader.exec_module(m)
    with tempfile.TemporaryDirectory() as tmp:
        root = pathlib.Path(tmp)
        sources = []

        claude = root / "claude" / "transcript.jsonl"
        claude.parent.mkdir(parents=True)
        claude.write_text("\n".join([
            json.dumps({"sessionId": "s-claude", "timestamp": "2026-01-02T03:04:05Z",
                        "cwd": "C:\\proj", "message": {"role": "user", "content": [
                            {"type": "text", "text": "如何优化索引？"}]}}, ensure_ascii=False),
            json.dumps({"sessionId": "s-claude", "timestamp": "2026-01-02T03:05:05Z",
                        "model": "claude-x", "message": {"role": "assistant", "content": [
                            {"type": "text", "text": "先建 FTS5 索引。"}]}}, ensure_ascii=False),
        ]), encoding="utf-8")
        py = m.parse_transcript_file(claude, "claude", "Claude Code")
        sources.append({"kind": "claude_jsonl", "path": "claude/transcript.jsonl",
                        "source": "claude", "label": "Claude Code",
                        "b64": base64.b64encode(claude.read_bytes()).decode(),
                        "expected": [parsed_dict(p) for p in py]})

        codex = root / "codex" / "transcript.jsonl"
        codex.parent.mkdir(parents=True)
        codex.write_text("\n".join([
            json.dumps({"type": "session_meta", "payload": {"id": "s-codex", "cwd": "C:\\codex"}}),
            json.dumps({"type": "response_item", "timestamp": "2026-01-02T04:00:00Z",
                        "payload": {"type": "message", "role": "user", "content": [
                            {"type": "input_text", "text": "修一下 Rust"}]}}),
            json.dumps({"type": "response_item", "timestamp": "2026-01-02T04:01:00Z",
                        "payload": {"type": "message", "role": "assistant", "content": [
                            {"type": "output_text", "text": "已补 schema。"}]}}),
        ]), encoding="utf-8")
        py = m.parse_transcript_file(codex, "codex", "Codex CLI")
        sources.append({"kind": "codex_jsonl", "path": "codex/transcript.jsonl",
                        "source": "codex", "label": "Codex CLI",
                        "b64": base64.b64encode(codex.read_bytes()).decode(),
                        "expected": [parsed_dict(p) for p in py]})

        opencode = root / "opencode" / "opencode.db"
        opencode.parent.mkdir(parents=True)
        con = sqlite3.connect(opencode)
        con.executescript("""
        create table session(id text, title text, directory text, time_created real, time_updated real);
        create table message(id text, session_id text, time_created real, data text);
        create table part(message_id text, data text);
        """)
        con.execute("insert into session values(?,?,?,?,?)", ("s-open", "OpenCode 会话", "C:\\open", 1767323045, 1767323100))
        con.execute("insert into message values(?,?,?,?)", ("m1", "s-open", 1767323045,
                    json.dumps({"role": "user", "modelID": "oc-1"})))
        con.execute("insert into message values(?,?,?,?)", ("m2", "s-open", 1767323100,
                    json.dumps({"role": "assistant", "modelID": "oc-1"})))
        con.execute("insert into part values(?,?)", ("m1", json.dumps({"type": "text", "text": "帮我查会话"})))
        con.execute("insert into part values(?,?)", ("m2", json.dumps({"type": "text", "text": "已建索引"})))
        con.commit(); con.close()
        py = m.parse_opencode_db(opencode)
        sources.append({"kind": "opencode_db", "path": "opencode/opencode.db",
                        "source": "opencode", "label": "opencode",
                        "b64": base64.b64encode(opencode.read_bytes()).decode(),
                        "expected": [parsed_dict(p) for p in py]})

        trae = root / "memory" / "projects" / "proj" / "20260102" / "session_memory_a.jsonl"
        trae.parent.mkdir(parents=True)
        trae.write_text(json.dumps({
            "intent": "梳理索引迁移", "message_summary_time": "2026-01-02T05:00:00Z",
            "message_id": "msg-t1", "actions": ["拆 schema", "写扫描器"],
            "outcome": "golden 通过", "learned": ["fixture 要同源"],
        }, ensure_ascii=False) + "\n", encoding="utf-8")
        py = m.parse_trae_memory(trae)
        sources.append({"kind": "trae_memory", "path": "memory/projects/proj/20260102/session_memory_a.jsonl",
                        "source": "trae-cn", "label": "TraeWork CN",
                        "b64": base64.b64encode(trae.read_bytes()).decode(),
                        "expected": [parsed_dict(p) for p in py]})

        copilot = root / "copilot" / "session-store.db"
        copilot.parent.mkdir(parents=True)
        con = sqlite3.connect(copilot)
        con.executescript("""
        create table sessions(id text, cwd text, summary text, created_at real, updated_at real);
        create table turns(session_id text, turn_index integer, user_message text, assistant_response text, timestamp real);
        """)
        con.execute("insert into sessions values(?,?,?,?,?)", ("s-cop", "C:\\cop", "Copilot 会话", 1767323045, 1767323100))
        con.execute("insert into turns values(?,?,?,?,?)", ("s-cop", 0, "解释 schema", "已解释", 1767323050))
        con.commit(); con.close()
        py = m.parse_copilot_db(copilot)
        sources.append({"kind": "copilot_db", "path": "copilot/session-store.db",
                        "source": "vscode-copilot", "label": "VS Code Copilot",
                        "b64": base64.b64encode(copilot.read_bytes()).decode(),
                        "expected": [parsed_dict(p) for p in py]})

    refresh = {
        "first": [5, 0, 0],
        "second": [0, 0, 5],
        "changed": [0, 1, 4],
        "rebuild": [5, 0, 0],
    }
    FIXTURE.parent.mkdir(parents=True, exist_ok=True)
    FIXTURE.write_text(json.dumps({"sources": sources, "refresh": refresh},
                                  ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"wrote {FIXTURE} sources={len(sources)}")


if __name__ == "__main__":
    main()
