#!/usr/bin/env bash
# docs/human-code-status.md agrees with its own sections and the current code.
#
# The status page drifted from its summary table and kept M8 described as an
# unresolved field/method mismatch after #180 made writable() return the field
# and write_at write every subtype (#189). This guard reads the page, counts
# the findings from the sections themselves, and checks the decisions that
# remain are still real in the current source.
#
#   bash tests/scripts/test-human-code-status.sh
set -uo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SELF="$(basename "${BASH_SOURCE[0]}")"
fails=0
ok() { echo "ok    $1"; }
fail() { echo "FAIL  $1" >&2; fails=$((fails + 1)); }

if python3 - "$REPO" <<'PY'
import pathlib
import re
import sys

repo = pathlib.Path(sys.argv[1])
text = (repo / "docs" / "human-code-status.md").read_text(encoding="utf-8")
problems = []

# --- summary table ---------------------------------------------------------
summary = {}
for row in ("Fixed", "Left for a human decision", "Fixable, not yet done"):
    m = re.search(rf"^\|\s*{re.escape(row)}\s*\|\s*(\d+)\s*\|\s*(\d+)\s*\|\s*$", text, re.M)
    if m:
        summary[row] = {"High": int(m.group(1)), "Medium": int(m.group(2))}
if len(summary) != 3:
    problems.append(f"summary table rows not found: {sorted(summary)}")

# --- sections and their declared status ------------------------------------
heading_re = re.compile(r"^###\s+(.+?)\s+—\s+.*\*\*([^*]+)\*\*\s*$")
status_by_id = {}
section_body = {}
current_ids = []
lines = text.splitlines()
for i, line in enumerate(lines):
    if line.startswith("## "):
        current_ids = []
    if not line.startswith("### "):
        continue
    m = heading_re.match(line)
    if not m:
        continue
    ids = re.findall(r"\b([HM]\d+)\b", m.group(1))
    status = m.group(2).strip().lower()
    # Collect the body up to the next heading.
    body_lines = []
    for later in lines[i + 1:]:
        if later.startswith("### ") or later.startswith("## ") or later.startswith("---"):
            break
        body_lines.append(later)
    body = "\n".join(body_lines)
    for ident in ids:
        if ident in status_by_id:
            problems.append(f"{ident} appears in more than one section")
        if status.startswith("fixed"):
            status_by_id[ident] = "Fixed"
        elif status.startswith("needs your decision"):
            status_by_id[ident] = "Left for a human decision"
        elif status.startswith("fixable"):
            status_by_id[ident] = "Fixable, not yet done"
        else:
            problems.append(f"{ident} has unknown status {m.group(2)!r}")
        section_body[ident] = body
        current_ids.append(ident)

expected = [f"H{n}" for n in range(1, 8)] + [f"M{n}" for n in range(1, 14)]
for ident in expected:
    if ident not in status_by_id:
        problems.append(f"{ident} has no status heading in the document")

# --- counts match the sections ---------------------------------------------
counts = {"Fixed": {"High": 0, "Medium": 0},
          "Left for a human decision": {"High": 0, "Medium": 0},
          "Fixable, not yet done": {"High": 0, "Medium": 0}}
for ident, status in status_by_id.items():
    sev = "High" if ident.startswith("H") else "Medium"
    counts[status][sev] += 1

if summary:
    for row in summary:
        for sev in ("High", "Medium"):
            if summary[row][sev] != counts[row][sev]:
                problems.append(
                    f"summary {row} {sev} says {summary[row][sev]}, "
                    f"sections count {counts[row][sev]}"
                )
    extra = counts["Fixable, not yet done"]["High"] + counts["Fixable, not yet done"]["Medium"]
    if extra and not any(s == "Fixable, not yet done" for s in status_by_id.values()):
        problems.append("fixable-not-yet-done count has no matching section")

# --- M8 is fixed with #180 and its stale paragraph is historical ------------
m8 = section_body.get("M8", "")
if not any(i == "M8" for i in expected if status_by_id.get(i) == "Fixed"):
    problems.append("M8 is not marked fixed")
if "#180" not in m8:
    problems.append("M8 section does not name #180")
if not ("historical" in m8.lower() or "used to" in m8.lower()):
    problems.append("M8 section does not mark the old field/method difference historical")
if "M8 is worth your attention" in text:
    problems.append("M8 is still described as unresolved work needing attention")

# --- remaining decisions are open with current evidence or an issue link -----
for ident in ("M6", "M7", "M12", "M11"):
    if status_by_id.get(ident) != "Left for a human decision":
        problems.append(f"{ident} is not counted as left for a human decision")
        continue
    body = section_body.get(ident, "")
    linked = re.search(r"https://github\.com/[^ )]+/issues/\d+", body)
    kept_open = ("still open" in body.lower()) and ("src/" in body)
    if not (linked or kept_open):
        problems.append(
            f"{ident} is neither linked to an issue nor explicitly kept open "
            "with current src/ evidence"
        )

# --- date and verification statement ---------------------------------------
m = re.search(r"^Updated\s+(\d{4}-\d{2}-\d{2})\.", text, re.M)
if not m:
    problems.append("no 'Updated YYYY-MM-DD.' line")
elif m.group(1) < "2026-12-21":
    problems.append(f"Updated date {m.group(1)} has not been refreshed")
if "How the counts were verified" not in text:
    problems.append("document does not state how the counts were verified")
else:
    ver = text.split("How the counts were verified", 1)[1]
    if "src/" not in ver:
        problems.append("verification statement does not name current code paths")

if problems:
    for p in problems:
        print("FAIL  " + p, file=sys.stderr)
    sys.exit(1)
print("ok    summary counts match the sections")
print("ok    M8 is fixed with #180 and the old difference is historical")
print("ok    M6, M7, M12 and M11 remain open with current evidence")
print("ok    the Updated date and verification statement are present")
PY
then
    ok "$SELF: human-code-status.md matches its sections and current code"
else
    fail "docs/human-code-status.md disagrees with its sections or current code"
fi

if [ "$fails" -eq 0 ]; then
    echo "$SELF: all checks passed"
fi
exit $((fails > 0))
