#!/usr/bin/env python3
"""Strip personal data from recorded CLI output before committing it as a fixture.

Keeps the JSON *shape* (what the adapter tests depend on) and replaces paths,
usernames and environment inventories (plugins, MCP servers, skills) with
generic values.  Usage: scripts/sanitize-fixture.py FILE...  (in place)
"""
import json, os, re, sys

HOME_USER = os.path.basename(os.path.expanduser("~"))
INVENTORY = {"tools": ["Bash", "Read", "Edit", "Write"], "mcp_servers": [], "slash_commands": [],
             "skills": [], "plugins": [], "agents": ["general-purpose"]}
DROP = {"memory_paths", "scratchpad_path", "messaging_socket_path", "additional_directories"}


def scrub_text(s: str) -> str:
    s = re.sub(r"/(private/)?tmp/claude-\d+/[^\"'\s]*?/scratchpad/cap", "/tmp/fixture", s)
    s = re.sub(r"/(private/)?tmp/claude-\d+/[^\"'\s]*", "/tmp/fixture", s)
    s = re.sub(r"/Users/[^/\"'\s]+", "/home/user", s)
    s = s.replace(HOME_USER, "user")
    s = re.sub(r"[\w.+-]+@[\w-]+\.[\w.]+", "user@example.com", s)
    return s


def scrub(v, key=None):
    if isinstance(v, dict):
        return {k: (INVENTORY[k] if k in INVENTORY else scrub(x, k)) for k, x in v.items() if k not in DROP}
    if isinstance(v, list):
        return [scrub(x) for x in v]
    if isinstance(v, str):
        return scrub_text(v)
    return v


for path in sys.argv[1:]:
    out = []
    for line in open(path, encoding="utf-8").read().splitlines():
        try:
            out.append(json.dumps(scrub(json.loads(line)), ensure_ascii=False, separators=(",", ":")))
        except json.JSONDecodeError:
            out.append(scrub_text(line))
    open(path, "w", encoding="utf-8").write("\n".join(out) + "\n")
