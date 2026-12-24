#!/bin/sh
# Syncs shared/guards/ -> the plugin copies, and rules/*.md -> plugins/<name>/rules/*.1.json.
# shared/guards/ is the authoring source of truth; lint.sh fails when a copy drifts.

set -eu
cd "$(dirname "$0")/.."

cp shared/guards/guard.py plugins/guards/scripts/guard.py
cp shared/guards/guard.py plugins/rhino-owl/scripts/guard.py
cp shared/guards/agy_guard.py plugins/guards/scripts/agy_guard.py
cp shared/guards/agy_guard.py plugins/rhino-owl/scripts/agy_guard.py
cp shared/guards/prices.json plugins/guards/scripts/prices.json
cp shared/guards/prices.json plugins/rhino-owl/scripts/prices.json

python3 - <<'EOF'
import json
from pathlib import Path

for rule in sorted(Path("rules").glob("*.md")):
    name = rule.stem
    plugin_rule = Path("plugins") / name / "rules" / f"{name}.1.json"
    if not plugin_rule.is_file():
        continue
    text = rule.read_text().rstrip("\n")
    plugin_rule.write_text(
        json.dumps(
            {"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": text}},
            separators=(",", ":"),
        )
    )
    print(f"synced rules/{name}.md -> {plugin_rule}")
EOF

echo "sync-shared: done"
