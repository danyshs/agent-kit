#!/usr/bin/env bash
# Lint gate for every language in the kit; any finding fails. Each check prints its file count,
# and a check that finds no files fails, since it proved nothing. Run from anywhere: ./lint.sh.
set -uo pipefail
cd "$(dirname "$0")" || exit 1
# deliberately bad code the evals grade reviewers on: not ours to lint
EXCLUDE='^tools/evals/(skills|planted|runs|hidden|value|steering)/'
failed=0

# tracked files matching the globs, minus EXCLUDE, one per line
# new files too: a file not yet added to git must not pass by being unseen
files() { git ls-files --cached --others --exclude-standard -- "$@" | grep -Ev "$EXCLUDE" || true; }

# check NAME COUNT CMD...: runs CMD, shows its tail on failure
check() {
  local name=$1 count=$2 out status
  shift 2
  if [ "$count" -eq 0 ]; then
    echo "lint: $name: FAIL, no files (did the scope shrink?)"
    failed=1
    return
  fi
  out=$("$@" 2>&1)
  status=$?
  if [ "$status" -ne 0 ]; then
    printf '%s\n' "$out" | tail -n 40
    echo "lint: $name: FAIL ($count files)"
    failed=1
  else
    echo "lint: $name: ok ($count files)"
  fi
}

for tool in ruff pyright shellcheck uvx cargo; do
  command -v "$tool" >/dev/null 2>&1 || { echo "lint: missing $tool"; exit 1; }
done

py=()
while IFS= read -r f; do py+=("$f"); done < <(files '*.py')
check ruff "${#py[@]}" ruff check "${py[@]}"
check "ruff format" "${#py[@]}" ruff format --check "${py[@]}"
check "pyright plugins" "$(files 'plugins/*.py' | wc -l | tr -d ' ')" pyright --warnings
check "pyright trajectory" "$(files 'tools/trajectory/*.py' | wc -l | tr -d ' ')" \
  pyright --warnings -p tools/trajectory
check "pyright evals" "$(files 'tools/evals/*.py' | wc -l | tr -d ' ')" \
  pyright --warnings -p tools/evals

rs=()
while IFS= read -r f; do rs+=("$f"); done < <(files 'personal/session-ctl/src/*.rs')
check "rustfmt session-ctl" "${#rs[@]}" \
  cargo fmt --manifest-path personal/session-ctl/Cargo.toml --check
check "clippy session-ctl" "${#rs[@]}" \
  cargo clippy --locked --manifest-path personal/session-ctl/Cargo.toml --all-targets -- -D warnings

# shell scripts have no extension or .sh; find them by their #! line
sh=()
while IFS= read -r f; do
  grep -Eq '^#!(/bin/sh|/usr/bin/env (ba)?sh)' <<< "$(head -n 1 "$f")" && sh+=("$f")
done < <(files)
check shellcheck "${#sh[@]}" shellcheck -S style "${sh[@]}"

# macOS /bin/sh is bash 3.2, which misparses things shellcheck passes (a case ) inside $( ))
# shellcheck disable=SC2329  # called by name through check below
sh_parse() {
  local f bad=0
  for f in "$@"; do
    if grep -q bash <<< "$(head -n 1 "$f")"; then /bin/bash -n "$f" || bad=1; else /bin/sh -n "$f" || bad=1; fi
  done
  return "$bad"
}
check "sh parse" "${#sh[@]}" sh_parse "${sh[@]}"

# guard.py, agy_guard.py, and prices.json ship in three places; shared/guards is the source of truth
copies=(guard.py agy_guard.py prices.json)
# shellcheck disable=SC2329  # called by name through check below
copies_match() {
  local name bad=0
  for name in "${copies[@]}"; do
    cmp "shared/guards/$name" "plugins/guards/scripts/$name" || bad=1
    cmp "shared/guards/$name" "plugins/rhino-owl/scripts/$name" || bad=1
  done
  return "$bad"
}
check "copies match" 3 copies_match

# every plugin's rule loads in every session at once; detail belongs in a skill.
# 400 for the 8 always-on rules; raise only with a new rule, and trim first
RULE_WORDS_MAX=400
rules=()
while IFS= read -r f; do rules+=("$f"); done < <(files 'rules/*.md')
words=0
[ "${#rules[@]}" -gt 0 ] && words=$(cat "${rules[@]}" | wc -w | tr -d ' ')
check "rule words, $words of $RULE_WORDS_MAX" "${#rules[@]}" test "$words" -le "$RULE_WORDS_MAX"

# router rules stay thin (<=30 words); compact rules cap at 100. Every rule in rules/
# must be classified as either a router or a compact (fail closed on unclassified rules).
# The plain copy in rules/ must equal the plugin JSON byte-for-byte: run scripts/sync-shared.sh
# shellcheck disable=SC2329  # called by name through check below
rules_sync() {
  ROUTERS="single-evidence-ledger antagonist-protagonist egm-helper debugging-discipline meaning-before-mechanism rhino-owl" \
  COMPACTS="guards when-to-ask" \
  python3 - <<'EOF'
import json
import os
import sys
from pathlib import Path

routers = set(os.environ["ROUTERS"].split())
compacts = set(os.environ["COMPACTS"].split())
bad = []
for rule in sorted(Path("rules").glob("*.md")):
    name = rule.stem
    text = rule.read_text().rstrip("\n")
    words = len(text.split())
    if name in routers:
        if words > 30:
            bad.append(f"router rule {name} is {words} words (max 30)")
    elif name in compacts:
        if words > 100:
            bad.append(f"compact rule {name} is {words} words (max 100)")
    else:
        bad.append(f"rule {name} is not classified in ROUTERS or COMPACTS")
    copied = Path("plugins") / name / "rules" / f"{name}.1.json"
    if not copied.is_file():
        bad.append(f"{name}.md has no plugin copy at {copied}")
        continue
    context = json.loads(copied.read_text())["hookSpecificOutput"]["additionalContext"]
    if context != text:
        bad.append(f"{name}: rules/{name}.md and the plugin JSON differ; run scripts/sync-shared.sh")
for line in bad:
    print(line)
sys.exit(1 if bad else 0)
EOF
}
check "rules sync and caps" "${#rules[@]}" rules_sync

# every shipped skill puts its description in the session catalog; cap both total and per-skill
# baseline was 383 words across 8 skills (2026-12-20); raise only when adding an approved skill
SKILL_DESC_WORDS_MAX=520
SKILL_DESC_PER_MAX=100
SKILL_DESC_CHARS_MAX=708
# shellcheck disable=SC2329  # called by name through check below
skill_catalog() {
  SKILL_DESC_WORDS_MAX="$SKILL_DESC_WORDS_MAX" \
  SKILL_DESC_PER_MAX="$SKILL_DESC_PER_MAX" \
  SKILL_DESC_CHARS_MAX="$SKILL_DESC_CHARS_MAX" \
  python3 - "$@" <<'EOF'
import os
import re
import sys
from pathlib import Path

max_total = int(os.environ["SKILL_DESC_WORDS_MAX"])
max_per = int(os.environ["SKILL_DESC_PER_MAX"])
max_chars = int(os.environ["SKILL_DESC_CHARS_MAX"])
total_words = 0
bad = []
for arg in sys.argv[1:]:
    path = Path(arg)
    text = path.read_text()
    match = re.search(r"^description:\s*(.+)$", text, re.MULTILINE)
    if match is None:
        bad.append(f"{path}: frontmatter has no single-line description:")
        continue
    desc = match.group(1).strip().strip('"').strip("'")
    words = len(desc.split())
    chars = len(desc)
    total_words += words
    if words == 0:
        bad.append(f"{path}: description is empty")
    if words > max_per:
        bad.append(f"{path}: description is {words} words (max {max_per})")
    if chars > max_chars:
        bad.append(f"{path}: description is {chars} chars (max {max_chars})")
if total_words > max_total:
    bad.append(f"skill catalog descriptions total {total_words} words (max {max_total})")
for line in bad:
    print(line)
sys.exit(1 if bad else 0)
EOF
}

# skills carry a semver; a body edit on top of origin/main without a version bump fails
skills=()
while IFS= read -r f; do skills+=("$f"); done < <(files 'plugins/*/skills/*/SKILL.md')
# shellcheck disable=SC2329  # called by name through check below
skill_semver() {
  python3 - "${skills[@]}" <<'EOF'
import re
import subprocess
import sys
from pathlib import Path

bad = []
for arg in sys.argv[1:]:
    path = Path(arg)
    text = path.read_text()
    match = re.search(r"^version:\s*\"?(\d+\.\d+\.\d)\"?\s*$", text, re.MULTILINE)
    if match is None:
        bad.append(f"{path}: frontmatter has no version: \"X.Y.Z\"")
        continue
    ref = "origin/main"
    try:
        old = subprocess.run(
            ["git", "show", f"{ref}:{path}"], capture_output=True, check=True
        ).stdout.decode()
    except subprocess.CalledProcessError:
        continue  # new file, nothing to diff against: the semver itself is the gate
    if old.strip() != text.strip() and old.strip():
        previous = re.search(r"^version:\s*\"?(\d+\.\d+\.\d)\"?\s*$", old, re.MULTILINE)
        if previous is not None and previous.group(1) == match.group(1):
            bad.append(f"{path}: body changed but version stayed {match.group(1)}")
for line in bad:
    print(line)
sys.exit(1 if bad else 0)
EOF
}
check "skill semver" "${#skills[@]}" skill_semver
check "skill catalog" "${#skills[@]}" skill_catalog "${skills[@]}"

# kit-router's route map must match every shipped skill directory (excluding kit-router/kit-help)
# shellcheck disable=SC2329  # called by name through check below
kit_router_coverage() {
  python3 - "$@" <<'EOF'
import re
import sys
from pathlib import Path

router = Path("plugins/kit-router/skills/kit-router/SKILL.md")
if not router.is_file():
    print(f"missing {router}")
    sys.exit(1)

expected = {Path(arg).parent.name for arg in sys.argv[1:]} - {"kit-router", "kit-help"}
if not expected:
    print("kit-router coverage: no target skills discovered")
    sys.exit(1)

text = router.read_text()
start_tag, end_tag = "<!-- route-map:start -->", "<!-- route-map:end -->"
start, end = text.find(start_tag), text.find(end_tag)
if start < 0 or end < 0 or end <= start:
    print(f"{router}: missing or inverted {start_tag} / {end_tag} markers")
    sys.exit(1)

block = text[start + len(start_tag) : end]
rows = [line.strip() for line in block.splitlines() if line.strip().startswith("|")]
if len(rows) < 3:
    print(f"{router}: route map has no data rows")
    sys.exit(1)

bad: list[str] = []
mapped: set[str] = set()
token_re = re.compile(r"^`([a-z0-9-]+)`$")
for row in rows[2:]:
    cells = [cell.strip() for cell in row.strip("|").split("|")]
    if len(cells) < 2:
        bad.append(f"{router}: malformed route-map row: {row}")
        continue
    match = token_re.fullmatch(cells[1])
    if match is None:
        bad.append(f"{router}: column 2 must be a bare backticked skill name, got {cells[1]!r}")
        continue
    skill = match.group(1)
    if skill in mapped:
        bad.append(f"{router}: duplicate skill {skill!r} in route map")
    mapped.add(skill)

missing = sorted(expected - mapped)
extra = sorted(mapped - expected)
if missing:
    bad.append(f"{router}: shipped skill(s) missing from route map: {', '.join(missing)}")
if extra:
    bad.append(f"{router}: unknown/removed skill(s) in route map: {', '.join(extra)}")

for line in bad:
    print(line)
sys.exit(1 if bad else 0)
EOF
}
check "kit-router coverage" "${#skills[@]}" kit_router_coverage "${skills[@]}"

# workflow files: actionlint also runs shellcheck on each run: block
wf=()
while IFS= read -r f; do wf+=("$f"); done < <(files '.github/workflows/*.yml')
check actionlint "${#wf[@]}" uvx --from actionlint-py==1.7.12.25 actionlint -color=false "${wf[@]}"

[ "$failed" -eq 0 ] && echo "lint: clean"
exit "$failed"
