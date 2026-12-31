#!/usr/bin/env bash
# A release is created as a draft with its crate, and published by release-cli
# only once every tool is attached (rust-fs-core#674, #675).
#
# release-cli's attach job is the last writer: it expects a caller that attaches
# its .crate to create the release with `gh release create --draft` and pass
# `crate: true`, so the release stays a draft until core has verified every
# asset and only then becomes public/latest. A caller that publishes its own
# release re-opens the window this change closes.
#
# The publish job's own step is run against a stand-in `gh`, not only scanned:
# it must create a draft when no release exists, reuse the release on a re-run,
# and upload the packaged crate.
#
#   bash tests/scripts/test-release-is-created-as-a-draft.sh
set -uo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
WORKFLOW="$REPO/.github/workflows/release.yml"

fails=0
ok()   { echo "ok $*"; }
fail() { echo "not ok $*" >&2; fails=$(( fails + 1 )); }

command -v python3 >/dev/null 2>&1 || fail "python3 is required; run 'chore tools'"
python3 -c 'import yaml' 2>/dev/null ||
    fail "the python3 yaml module is required (pip install pyyaml)"

SANDBOX="$(mktemp -d)"
trap 'rm -rf "$SANDBOX"' EXIT HUP INT TERM
mkdir -p "$SANDBOX/bin" "$SANDBOX/target/package"
: > "$SANDBOX/target/package/rust-img-vhd-1.2.3.crate"

cat > "$SANDBOX/bin/gh" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$GH_LOG"
case "$1 $2" in
    "release view") exit "${GH_VIEW_STATUS:-0}" ;;
    "release edit"|"release create"|"release upload") exit 0 ;;
    *) echo "stand-in gh: unknown command: $*" >&2; exit 1 ;;
esac
EOF
chmod +x "$SANDBOX/bin/gh"

python3 - "$WORKFLOW" "$SANDBOX" <<'PY' > "$SANDBOX/scan.log"
import os, re, sys, yaml

workflow, out = sys.argv[1:]
source = open(workflow).read()
doc = yaml.safe_load(source) or {}
jobs = doc.get("jobs") or {}
bad = False

def need(condition, ok_message, message):
    global bad
    if condition:
        print("ok " + ok_message)
    else:
        bad = True
        print("not ok " + message)

cli = jobs.get("cli") or {}
with_inputs = cli.get("with") or {}
need(with_inputs.get("crate") is True,
     "release-cli is called with crate: true so it publishes the release last",
     "release jobs.cli must pass `crate: true`: release-cli must refuse to publish without the .crate")

needs = cli.get("needs") or []
if isinstance(needs, str):
    needs = [needs]
need("publish" in needs,
     "cli waits for publish, so the crate is attached before release-cli publishes",
     "release jobs.cli must wait for `publish` so the .crate exists before release-cli publishes")

pin = re.search(
    r"uses:\s*antimatter-studios/rust-fs-core/\.github/workflows/release-cli\.yml"
    r"@([0-9a-f]{40})\s+#\s*v(\d+)\.(\d+)\.(\d+)", source)
need(pin is not None,
     "release-cli is pinned by a full commit SHA with its core release tag",
     "release jobs.cli must pin release-cli by a full commit SHA with its `# vX.Y.Z` core release tag")
if pin is not None:
    version = tuple(int(part) for part in pin.groups()[1:])
    need(version >= (0, 8, 0),
         f"release-cli pin v{'.'.join(map(str, version))} carries the crate input (v0.8.0 or newer)",
         f"release jobs.cli pins release-cli v{'.'.join(map(str, version))}, older than v0.8.0 that carries the `crate` input")

publish = jobs.get("publish") or {}
perms = publish.get("permissions") or {}
need(perms.get("contents") == "write",
     "publish holds contents: write to create the draft and upload the .crate",
     "release jobs.publish must hold `contents: write` to create the draft and upload the .crate")

steps = publish.get("steps") or []
attest = [i for i, s in enumerate(steps)
          if str(s.get("uses", "")).startswith("actions/attest-build-provenance@")]
creates = [i for i, s in enumerate(steps)
           if "gh release create" in str(s.get("run", ""))]
need(len(creates) == 1,
     "publish has one step that creates the release",
     f"release jobs.publish must have one step that creates the release, found {len(creates)}")
need(bool(attest) and bool(creates) and min(attest) < creates[0],
     "publish attests the crate before attaching it to the release",
     "release jobs.publish must attest the crate before attaching it to the release")
if creates:
    run = steps[creates[0]].get("run", "")
    need("--draft" in run,
         "publish creates the GitHub release with --draft",
         "release jobs.publish must create the GitHub release with `--draft`")
    need("gh release upload" in run and "target/package/*.crate" in run,
         "publish uploads target/package/*.crate to the release",
         "release jobs.publish must upload `target/package/*.crate` to the release")
    open(os.path.join(out, "step.sh"), "w").write(run)

sys.exit(1 if bad else 0)
PY
scan_status=$?
while IFS= read -r line; do
    case "$line" in
        "ok "*) ok "${line#ok }" ;;
        "not ok "*) fail "${line#not ok }" ;;
        *) [ -n "$line" ] && printf '%s\n' "$line" ;;
    esac
done < "$SANDBOX/scan.log"
if [ "$scan_status" -ne 0 ]; then
    [ "$fails" -gt 0 ] || fail "release.yml does not create its release as a draft with its crate"
    exit 1
fi

run_step() {
    local expected="$1" log="$2"
    : > "$log"
    (
        cd "$SANDBOX" &&
        PATH="$SANDBOX/bin:$PATH" \
        GH_LOG="$log" \
        GH_VIEW_STATUS="$expected" \
        GH_TOKEN=stand-in \
        GH_REPO=antimatter-studios/rust-img-vhd \
        GITHUB_REF_NAME=v1.2.3 \
        GITHUB_REPOSITORY=antimatter-studios/rust-img-vhd \
        RUNNER_TEMP="$SANDBOX" \
        bash --noprofile --norc -eo pipefail "$SANDBOX/step.sh"
    ) > "$SANDBOX/step.log" 2>&1
    local status=$?
    [ "$status" -eq 0 ] || fail "the publish release step failed (status $status):"$'\n'"$(cat "$SANDBOX/step.log")"
    return "$status"
}

if run_step 1 "$SANDBOX/fresh.log"; then
    grep -qE '^release create v1\.2\.3 .*--draft( |$)' "$SANDBOX/fresh.log" &&
        ok "a fresh release is created with --draft" ||
        fail "a fresh release was not created with --draft:"$'\n'"$(cat "$SANDBOX/fresh.log")"
    grep -qE '^release upload v1\.2\.3 target/package/rust-img-vhd-1\.2\.3\.crate --clobber$' "$SANDBOX/fresh.log" &&
        ok "the packaged .crate is uploaded to the release" ||
        fail "the packaged .crate was not uploaded to the release:"$'\n'"$(cat "$SANDBOX/fresh.log")"
fi

if run_step 0 "$SANDBOX/existing.log"; then
    ! grep -q '^release create ' "$SANDBOX/existing.log" &&
        ok "an existing release is not created a second time" ||
        fail "an existing release was created a second time:"$'\n'"$(cat "$SANDBOX/existing.log")"
    grep -q '^release edit v1\.2\.3 ' "$SANDBOX/existing.log" &&
        ok "an existing release is updated in place" ||
        fail "an existing release was not updated in place:"$'\n'"$(cat "$SANDBOX/existing.log")"
    grep -qE '^release upload v1\.2\.3 target/package/rust-img-vhd-1\.2\.3\.crate --clobber$' "$SANDBOX/existing.log" &&
        ok "the packaged .crate is uploaded on a re-run" ||
        fail "the packaged .crate was not uploaded on a re-run:"$'\n'"$(cat "$SANDBOX/existing.log")"
fi

if [ "$fails" -gt 0 ]; then
    echo "FAIL  $fails release draft violation(s)" >&2
    exit 1
fi
echo "PASS  the release is created as a draft, the crate uploaded, and release-cli publishes it last"
