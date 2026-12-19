# Manual dry-run verification

[Issue #171](https://github.com/ashlrai/locus/issues/171) began with an audit
where most mutating commands did not offer a preview. The flag has since
expanded. This procedure verifies representative plans in the current checkout;
see the [command matrix](dry-run-matrix-q8.md) for the full classification.
It checks the planned actions **and** unchanged state, including the failed
precondition case. It does not apply any of the planned changes.

Build `locus` from this checkout (`cargo build -p locus-cli`), then run the
following as one Bash script from the repository root. It requires Python 3 and
uses a disposable home, Locus store and project. Set `LOCUS_BIN` to the absolute
path to another binary if needed. The script runs `init --with-samples` once to
create the fixture; its standard output is suppressed because initialization creates a
control capability. No real credentials or pin are needed.

```bash
set -eu
LOCUS_BIN=${LOCUS_BIN:-"$(pwd)/target/debug/locus"}
# Windows hands this script native paths (C:\dir\locus.exe); Git Bash accepts
# them with forward slashes, so normalize before the absolute-path check.
LOCUS_BIN=$(printf '%s' "$LOCUS_BIN" | tr '\134' '/')
case "$LOCUS_BIN" in //?/[A-Za-z]:/*) LOCUS_BIN=${LOCUS_BIN#//?/} ;; esac
case "$LOCUS_BIN" in /* | [A-Za-z]:/* | [A-Za-z]:\\*) ;; *) echo "LOCUS_BIN must be absolute (got: $LOCUS_BIN)" >&2; exit 1;; esac
scratch=$(cd "$(mktemp -d)" && pwd -P)
trap 'rm -rf "$scratch"' EXIT
mkdir -p "$scratch/state/user" "$scratch/state/project"

# Keep LLVM runtime writes outside the observed tree, even after env -i.
# Resolve an inherited relative path before changing the CLI's working directory.
profile_file=$(python3 - "${LLVM_PROFILE_FILE:-$scratch/locus-%p-%m.profraw}" <<'PYPROFILE'
import os, sys
print(os.path.abspath(sys.argv[1]))
PYPROFILE
)

# Isolate the CLI from the operator's home, identity and workspace.
locus_test() {
  (cd "$scratch/state/project" && env -i PATH="$PATH" \
    ${SYSTEMROOT:+SYSTEMROOT="$SYSTEMROOT"} ${WINDIR:+WINDIR="$WINDIR"} \
    HOME="$scratch/state/user" USERPROFILE="$scratch/state/user" \
    LOCUS_HOME="$scratch/state/locus" NO_COLOR=1 LOCUS_NON_INTERACTIVE=1 \
    LLVM_PROFILE_FILE="$profile_file" \
    "$LOCUS_BIN" "$@")
}

# Snapshot persistent paths, types, permissions, file mtimes, targets and hashes.
# Directory timestamps are bookkeeping; child paths detect directory mutations.
# Access/creation/change times are deliberately outside this comparison.
# The snapshot files and plan output are outside the tree being observed.
cat > "$scratch/snapshot.py" <<'PY'
import hashlib, json, os, stat, sys
from pathlib import Path
root = Path(sys.argv[1])
entries = {}
for base, dirs, files in os.walk(root, followlinks=False):
    for name in sorted(dirs + files):
        p = Path(base) / name
        s = p.lstat()
        entry = [stat.S_IFMT(s.st_mode), stat.S_IMODE(s.st_mode)]
        if not stat.S_ISDIR(s.st_mode):
            entry.append(s.st_mtime_ns)
        if stat.S_ISLNK(s.st_mode):
            entry.append(os.readlink(p))
        elif stat.S_ISREG(s.st_mode):
            entry.append(hashlib.sha256(p.read_bytes()).hexdigest())
        entries[str(p.relative_to(root))] = entry
print(json.dumps(entries, sort_keys=True))
PY
snapshot() { python3 "$scratch/snapshot.py" "$scratch/state" > "$1"; }
unchanged() {
  snapshot "$scratch/after.json"
  if ! cmp -s "$scratch/before.json" "$scratch/after.json"; then
    echo 'FAIL: paths, contents or metadata changed during preview' >&2
    python3 - "$scratch/before.json" "$scratch/after.json" <<'PYDIFF' >&2
import json, sys
before, after = (json.load(open(p, encoding='utf-8')) for p in sys.argv[1:])
for path in sorted(before.keys() | after.keys()):
    if before.get(path) != after.get(path):
        # Report fixture paths only, never file contents or credential material.
        print('Changed path:', path)
PYDIFF
    exit 1
  fi
}

# These command forms and their options must remain discoverable in current help.
for form in 'init' 'workspace' 'binding rm' 'pin'; do
  # Intentional word splitting: each form is a fixed command path above.
  locus_test $form --help > "$scratch/help"
  grep -q -- '--dry-run' "$scratch/help"
done

# Before initialization, init must describe creation without creating the store.
snapshot "$scratch/before.json"
locus_test init --with-samples --dry-run --json > "$scratch/plan.json"
unchanged
python3 - "$scratch/plan.json" "$scratch/state/locus" <<'PY'
import json, sys
from pathlib import Path
p = json.load(open(sys.argv[1], encoding="utf-8"))
home = Path(sys.argv[2])
assert p['schema'] == 'locus.plan.v1' and p['ok'] and p['dry_run']
def _norm(value):
    # Windows targets may differ from pathlib's spelling by separator,
    # case, the verbatim prefix, or the 8.3 short name (RUNNER~1).
    import os
    text = str(value)
    if os.name == 'nt':
        prefix = os.sep * 2 + '?' + os.sep
        if text.startswith(prefix):
            text = text[len(prefix):]
        if os.path.isabs(text):
            text = os.path.realpath(text)
            if text.startswith(prefix):
                text = text[len(prefix):]
            text = os.path.normcase(text).replace(os.sep, '/')
    return text
changes = {(c['action'], _norm(c['target'])) for c in p['changes']}
assert ('create', _norm(home)) in changes
assert ('create', _norm(home / 'bindings/personal.toml')) in changes
assert ('create', _norm(home / 'bindings/acme.toml')) in changes
assert not home.exists()
PY

# Only fixture setup writes state. Capture fresh baselines for each preview.
# Keep a short-lived supervisor alive until init returns. Without the trailing
# status/exit, Bash can exec the final command in locus_test's subshell, making
# this script the broker's supervisor and keeping it alive through cleanup.
(locus_test init --with-samples > /dev/null; status=$?; exit "$status")
# Wait for retirement before baselining so broker lifecycle cannot race a
# preview window. Authority files themselves stay fully in scope.
for _ in $(seq 1 80); do
  [ -e "$scratch/state/locus/runtime/authority-retired.json" ] &&
    [ ! -e "$scratch/state/locus/runtime/authority.json" ] && break
  sleep 0.25
done
if [ ! -e "$scratch/state/locus/runtime/authority-retired.json" ] ||
   [ -e "$scratch/state/locus/runtime/authority.json" ]; then
  echo 'FAIL: fixture authority broker did not retire' >&2
  exit 1
fi
for scenario in workspace remove pin missing; do
  snapshot "$scratch/before.json"
  case "$scenario" in
    workspace) locus_test workspace --default personal --dry-run --json > "$scratch/plan.json" ;;
    remove) locus_test binding rm personal --yes --dry-run --json > "$scratch/plan.json" ;;
    pin) locus_test pin personal --dry-run --json > "$scratch/plan.json" ;;
    missing)
      if locus_test pin absent --dry-run --json > "$scratch/plan.json" 2> "$scratch/error.json"; then
        echo 'FAIL: missing binding was accepted' >&2; exit 1
      else
        code=$?
        [ "$code" -eq 1 ] || { echo 'FAIL: unexpected exit code' >&2; exit 1; }
      fi ;;
  esac
  unchanged
  if [ "$scenario" = missing ]; then
    python3 - "$scratch/error.json" <<'PYERROR'
import json, sys
error = json.load(open(sys.argv[1], encoding="utf-8"))
assert 'absent' in error['error']
PYERROR
  else
    python3 - "$scratch/plan.json" "$scenario" "$scratch/state" <<'PY'
import json, sys
from pathlib import Path
p = json.load(open(sys.argv[1], encoding="utf-8"))
scenario, root = sys.argv[2], Path(sys.argv[3])
assert p['schema'] == 'locus.plan.v1' and p['ok'] and p['dry_run']
def _norm(value):
    # Windows targets may differ from pathlib's spelling by separator,
    # case, the verbatim prefix, or the 8.3 short name (RUNNER~1).
    import os
    text = str(value)
    if os.name == 'nt':
        prefix = os.sep * 2 + '?' + os.sep
        if text.startswith(prefix):
            text = text[len(prefix):]
        if os.path.isabs(text):
            text = os.path.realpath(text)
            if text.startswith(prefix):
                text = text[len(prefix):]
            text = os.path.normcase(text).replace(os.sep, '/')
    return text
changes = {(c['action'], _norm(c['target'])) for c in p['changes']}
if scenario == 'workspace':
    assert ('create', _norm(root / 'project/.locus.toml')) in changes
elif scenario == 'remove':
    assert ('delete', _norm(root / 'locus/bindings/personal.toml')) in changes
else:
    assert ('pin', 'personal') in changes
    assert ('create', _norm(root / 'locus/sessions/active.json')) in changes
PY
  fi
done
echo 'PASS: help, planned actions, failed precondition and unchanged state'
```

A nonzero exit, failed assertion, or changed snapshot is a failure; investigate
before trusting the preview. The snapshot compares paths, file bytes (by hash),
file types, modes and non-directory modification times. Directory timestamps
and access/change/creation times are excluded: they are not persistent file
contents or permissions. New or removed directories still change the path set;
coverage output has no blanket filename exemption inside state. The snapshot
cannot detect transient writes that are completely undone, directory timestamp
changes alone, or side effects outside the isolated tree. It also
does not establish that a later real operation is authorized or will succeed.
Do not run the fixture setup in a real Locus home. Read-only commands can accept
and ignore `--dry-run` and retain normal side effects; print-only setup forms and
unsupported child/server commands have different behavior. See the
[agent contract](agent-contract.md#--dry-run) for those limits.
