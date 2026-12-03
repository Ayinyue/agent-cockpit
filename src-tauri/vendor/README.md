# Vendor payloads

S5 removed the embedded Python runtime and agenthub payloads:

- `python-embed.zip`
- `agenthub.py`
- `agenthub-libs.zip`
- `console.html`

AgentFind is served and scanned by Rust. Check-in and quota paths use Rust
readers/claims; there is no production Python fallback. `src-tauri/scripts/agentfind.py`
is retained only as a test fixture for cross-language golden generation.

If a future feature needs an external QwenWork bridge, it remains a separate
optional runtime and is not packaged here.
