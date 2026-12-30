#!/usr/bin/env bash
# Every job that runs a tier keeps its logs through rust-fs-core's waiting
# upload action, and no workflow calls a direct actions/upload-artifact.
#
# A tier writes its whole run to tmp/logs/<tier>.log; on a CI runner that log
# disappears with the runner unless a step uploads it. The upload must run on
# `if: always()` so the log survives the failure it explains, and it must go
# through `antimatter-studios/rust-fs-core/.github/actions/upload-artifact@latest`,
# which waits boundedly for the artifact service before uploading once. A
# direct `actions/upload-artifact` does not wait and fails a job whose tests
# passed.
#
# The check refuses a job that runs a tier and keeps no logs, a direct upload,
# an upload through anything but the newest core ref, an upload that runs only
# on success, the wrong path, and an upload that is allowed to fail; and it
# accepts the waiting action on `if: always()`.
set -uo pipefail
cd "$(dirname "$0")/../.."
fails=0
ok() { echo "ok: $1"; }
fail() { echo "FAIL: $1"; fails=$((fails + 1)); }

command -v python3 >/dev/null || { echo "FAIL: python3 is required"; exit 1; }
python3 -c 'import yaml' 2>/dev/null || { echo "FAIL: python3's yaml module is required"; exit 1; }

work="$(mktemp -d "${TMPDIR:-/tmp}/tier-logs-kept.XXXXXX")"
trap 'rm -rf "$work"' EXIT

CORE="antimatter-studios/rust-fs-core/.github/actions/upload-artifact@"

# check WORKFLOW... -> prints "tier_jobs N" then one line per violation;
# exits 1 when there is any. A workflow with a direct actions/upload-artifact
# is refused even when its tier logs are also kept.
check() {
    python3 - "$@" <<'PY'
import re, sys, yaml

CORE = "antimatter-studios/rust-fs-core/.github/actions/upload-artifact@"
LATEST = CORE + "latest"
DIRECT = "actions/upload-artifact@"

def truthy(value):
    if isinstance(value, bool):
        return value
    if isinstance(value, str):
        return value.replace("${{", "").replace("}}", "").strip().lower() == "true"
    return bool(value)

def keeps_logs(path):
    for part in path.split():
        clean = part.rstrip("/")
        if clean == "tmp/logs" or clean.endswith("/tmp/logs"):
            return True
    return False

tier_jobs = 0
errors = []
for path in sys.argv[1:]:
    with open(path) as handle:
        doc = yaml.safe_load(handle) or {}
    jobs = doc.get("jobs") or {}
    for name, job in jobs.items():
        steps = [s for s in ((job or {}).get("steps") or []) if isinstance(s, dict)]
        for step in steps:
            uses = str(step.get("uses", "")).strip()
            if uses.startswith(DIRECT):
                errors.append(f"{path}: job {name}: uses direct {uses}")
            elif uses.startswith(CORE) and uses != LATEST:
                errors.append(f"{path}: job {name}: uses {uses} instead of {LATEST}")
            if uses.startswith(DIRECT) or uses.startswith(CORE):
                if truthy(step.get("continue-on-error", False)):
                    errors.append(
                        f"{path}: job {name}: {uses} may continue on error"
                    )
        if not any("tier.sh" in str(step.get("run", "")) for step in steps):
            continue
        tier_jobs += 1
        kept = False
        for step in steps:
            uses = str(step.get("uses", "")).strip()
            if uses != LATEST:
                continue
            cond = str(step.get("if", "")).replace("${{", "").replace("}}", "").strip()
            with_ = step.get("with") or {}
            if (cond == "always()" and keeps_logs(str(with_.get("path", "")))
                    and not truthy(step.get("continue-on-error", False))):
                kept = True
        if not kept:
            errors.append(
                f"{path}: job {name}: runs a tier but keeps no tmp/logs/ upload "
                f"with if: always() through {LATEST}"
            )
print(f"tier_jobs {tier_jobs}")
for error in errors:
    print(error)
sys.exit(1 if errors else 0)
PY
}

# --- The real workflows. ----------------------------------------------------
out="$(check .github/workflows/*.yml)"; status=$?
tier_jobs="$(printf '%s\n' "$out" | sed -n 's/^tier_jobs //p')"
if [ "$status" -eq 0 ] && [ "${tier_jobs:-0}" -ge 7 ]; then
    ok "all $tier_jobs tier jobs keep tmp/logs/ through the waiting core action, and no workflow uses a direct upload"
else
    fail "tier jobs keeping logs: ${tier_jobs:-0} (at least 7); violations: $(printf '%s\n' "$out" | sed 1d | tr '\n' ' ')"
fi

# --- The check refuses what it exists to refuse. ----------------------------
write_tier() {
    cat > "$work/tier-$1.yml" <<EOF
on: pull_request
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - run: bash ../rust-fs-core/scripts/tier.sh "test (debug)" debug 1 1 -- cargo test
$2
EOF
}

write_tier none ''
write_tier on-success "      - uses: ${CORE}latest
        with:
          path: tmp/logs/"
write_tier old-ref "      - uses: ${CORE}v0.8.0
        if: always()
        with:
          path: tmp/logs/"
write_tier expression "      - uses: ${CORE}latest
        if: \${{ success() }}
        with:
          path: tmp/logs/"
write_tier wrong-path "      - uses: ${CORE}latest
        if: always()
        with:
          path: fixtures.tar.gz"
write_tier continue-on-error "      - uses: ${CORE}latest
        if: always()
        continue-on-error: true
        with:
          path: tmp/logs/"
write_tier direct "      - uses: actions/upload-artifact@v4
        if: always()
        with:
          path: tmp/logs/"
write_tier extra-direct "      - uses: ${CORE}latest
        if: always()
        with:
          path: tmp/logs/
      - uses: actions/upload-artifact@v4
        with:
          name: extra
          path: other/"
write_tier good "      - uses: ${CORE}latest
        if: \${{ always() }}
        with:
          name: logs-\${{ github.job }}
          path: rust-img-vhd/tmp/logs/
          if-no-files-found: warn
          retention-days: 7"

for shape in none on-success old-ref expression wrong-path continue-on-error direct extra-direct; do
    if check "$work/tier-$shape.yml" >/dev/null; then
        fail "a tier job whose upload is '$shape' is refused"
    else
        ok "a tier job whose upload is '$shape' is refused"
    fi
done
if check "$work/tier-good.yml" >/dev/null; then
    ok "a tier job uploading tmp/logs/ with if: always() through the core action is accepted"
else
    fail "a tier job uploading tmp/logs/ with if: always() through the core action is accepted"
fi

write_other() {
    cat > "$work/other-$1.yml" <<EOF
on: pull_request
jobs:
  artifacts:
    runs-on: ubuntu-latest
    steps:
      - run: cargo fuzz
$2
EOF
}

write_other direct "      - uses: actions/upload-artifact@v4
        if: failure()
        with:
          path: fuzz/artifacts/
          if-no-files-found: ignore"
write_other continue-on-error "      - uses: ${CORE}latest
        if: failure()
        continue-on-error: true
        with:
          path: fuzz/artifacts/
          if-no-files-found: ignore"
write_other good "      - uses: ${CORE}latest
        if: failure()
        with:
          path: fuzz/artifacts/
          if-no-files-found: ignore
          retention-days: 90"

for shape in direct continue-on-error; do
    if check "$work/other-$shape.yml" >/dev/null; then
        fail "a non-tier upload that is '$shape' is refused"
    else
        ok "a non-tier upload that is '$shape' is refused"
    fi
done
if check "$work/other-good.yml" >/dev/null; then
    ok "a non-tier upload through the core action is accepted"
else
    fail "a non-tier upload through the core action is accepted"
fi

[ "$fails" -eq 0 ] || { echo "test-tier-logs-kept.sh: $fails check(s) failed"; exit 1; }
echo "test-tier-logs-kept.sh: all checks passed"
