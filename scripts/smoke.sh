#!/bin/sh
# End-to-end smoke of a BUILT subrosa binary against a throwaway archive
# (never live data). Drives the real ingest pipeline, then asserts redaction,
# the encrypted-mirror + restore paths, the per-project budget override, and
# the hooks-always-exit-0 invariant. Exits 1 on the first failed check.
# Usage: scripts/smoke.sh [path-to-subrosa-binary]
set -eu

BIN="${1:-target/release/subrosa}"
[ -x "$BIN" ] || { echo "smoke: binary not found at $BIN (cargo build --release first)"; exit 1; }
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"

ROOT="$(mktemp -d)"
cleanup() {
  rm -rf "$ROOT"
}
trap cleanup EXIT
export SUBROSA_DIR="$ROOT/data"
export SUBROSA_PROJECTS_DIR="$ROOT/projects"
# The hooks below must not start the background indexer — it downloads a model.
export SUBROSA_SEMANTIC=off
# Start from a clean mirror config so a developer's own env can't skew the run.
unset SUBROSA_MIRROR SUBROSA_MIRROR_PASSPHRASE SUBROSA_DB 2>/dev/null || true
unset SUBROSA_DISTILL 2>/dev/null || true
mkdir -p "$SUBROSA_PROJECTS_DIR/-tmp-demo"
mkdir -p "$SUBROSA_DIR"

# Automatic checkpointing is opt-in. With an explicit fake command, the worker
# must still stay off when the override says off, even when the queue is non-empty.
DISTILL_MARKER="$ROOT/distill-ran"
DISTILL_FAKE="$ROOT/fake-distill"
printf '#!/bin/sh\ntouch "%s"\n' "$DISTILL_MARKER" > "$DISTILL_FAKE"
chmod 700 "$DISTILL_FAKE"
printf 'distill=%s\n' "$DISTILL_FAKE" > "$SUBROSA_DIR/config"

fail() { echo "SMOKE FAIL: $1" >&2; exit 1; }

# One user transcript record. Args: text, index.
rec() {
  printf '{"type":"user","timestamp":"2026-01-01T00:00:0%sZ","uuid":"u%s","cwd":"/tmp/demo","message":{"role":"user","content":"%s"}}\n' "$2" "$2" "$1"
}

# --- pipeline + redaction ---
# xyzzycontrol is a non-secret control that must survive. The password and the
# multi-word passphrase are secret-shaped and must be masked before storage.
T="$SUBROSA_PROJECTS_DIR/-tmp-demo/smoke.jsonl"
{
  rec "healthcheck endpoint xyzzycontrol is responding" 0
  rec "login with password=notarealpw123 then continue" 1
  rec "mirror_passphrase=zzalpha zzbravo zzcharlie zzdelta" 2
} > "$T"

"$BIN" init >/dev/null
"$BIN" ingest "$T" >/dev/null
"$BIN" checkpoint-enqueue smoke >/dev/null
SUBROSA_DISTILL=off "$BIN" distill --auto >/dev/null
[ ! -e "$DISTILL_MARKER" ] || fail "distill ran while opted out"

DUMP="$("$BIN" session smoke)"
[ -n "$DUMP" ] || fail "session dump empty — ingest or session lookup broke"
echo "$DUMP" | grep -q xyzzycontrol || fail "control word missing — turn was not ingested"
for w in notarealpw123 zzalpha zzbravo zzcharlie zzdelta; do
  if echo "$DUMP" | grep -q "$w"; then fail "secret '$w' reached the archive — redaction broke"; fi
done
echo "$DUMP" | grep -qF 'password=not***123' || fail "no redaction marker in the stored turn"
echo "smoke: pipeline + redaction ok"

# --- semantic search with no model on disk ---
# `semantic=off` (exported at the top) is a master switch: nothing reaches for
# the model, whoever asked, and the refusal names the setting instead of dying
# somewhere inside curl. Checked first, while nothing has touched the folder.
if OFF="$(SUBROSA_CURL=/nonexistent-subrosa-smoke/curl "$BIN" embed 2>&1)"; then fail "embed succeeded with indexing off"; fi
echo "$OFF" | grep -q 'semantic indexing is switched off' || fail "off did not refuse the download: $OFF"
if echo "$OFF" | grep -q 'downloading'; then fail "off still tried to download: $OFF"; fi
if [ -d "$SUBROSA_DIR/models" ]; then fail "off created the model folder"; fi
SEM="$("$BIN" search --semantic xyzzycontrol)" || fail "search --semantic exited non-zero with no index"
# Off and no model on disk: the advice has to be the one that works. Telling
# someone to run `subrosa embed` here is a dead end, since off refuses the
# download too.
echo "$SEM" | grep -q 'automatic indexing is off' || fail "unexpected --semantic output: $SEM"
echo "$SEM" | grep -q 'SUBROSA_SEMANTIC=on' || fail "--semantic did not say how to turn it back on: $SEM"
if echo "$SEM" | grep -q 'run: subrosa embed'; then fail "--semantic gave advice that cannot work: $SEM"; fi
# Switched back on, both entry points stay loud about a missing model instead of
# falling back to keyword ranking. SUBROSA_CURL points at nothing, so this can
# never start a real download on a developer's machine or in CI — curl is found
# by absolute path now, so an empty PATH would not have stopped it.
if EMB="$(SUBROSA_SEMANTIC=on SUBROSA_CURL=/nonexistent-subrosa-smoke/curl "$BIN" embed 2>&1)"; then fail "embed succeeded without a model"; fi
echo "$EMB" | grep -q 'download these into' || fail "embed did not name the manual download path: $EMB"
echo "$EMB" | grep -q 'huggingface.co/BAAI' || fail "embed did not print the model URLs: $EMB"
# A hand-download has to be told to use the .part name: dropped at the final
# path it would be trusted on size alone instead of being checksummed.
echo "$EMB" | grep -q 'model.safetensors.part' || fail "embed did not ask for .part names: $EMB"
echo "smoke: semantic no-model + master switch ok"

# --- encrypted mirror + restore ---
MIRROR="$ROOT/mirror"
mkdir -p "$MIRROR"
export SUBROSA_MIRROR="$MIRROR" SUBROSA_MIRROR_PASSPHRASE="smoke-test-phrase"
"$BIN" backup --force >/dev/null
[ -f "$MIRROR/subrosa-latest.db.enc" ] || fail "encrypted mirror not written"
if [ -f "$MIRROR/subrosa-latest.db" ]; then fail "plaintext mirror present next to the .enc"; fi
head -c 8 "$MIRROR/subrosa-latest.db.enc" | grep -q SUBROSA1 || fail "mirror missing the SUBROSA1 header"

OUT="$ROOT/restored.db"
"$BIN" restore "$MIRROR/subrosa-latest.db.enc" --out "$OUT" >/dev/null
head -c 15 "$OUT" | grep -q "SQLite format 3" || fail "restore did not produce a SQLite database"
if "$BIN" restore "$MIRROR/subrosa-latest.db.enc" --out "$OUT" >/dev/null 2>&1; then fail "restore overwrote an existing file"; fi
if SUBROSA_MIRROR_PASSPHRASE=wrong "$BIN" restore "$MIRROR/subrosa-latest.db.enc" --out "$ROOT/w.db" >/dev/null 2>&1; then fail "restore accepted a wrong passphrase"; fi
if [ -f "$ROOT/w.db" ]; then fail "restore wrote output on a wrong passphrase"; fi
unset SUBROSA_MIRROR SUBROSA_MIRROR_PASSPHRASE
echo "smoke: encrypted mirror + restore ok"

# --- per-project budget override, fail-closed on a bad file ---
MD="$ROOT/notes"
mkdir -p "$MD"
{ echo '---'; echo 'name: n'; echo 'description: d'; echo 'metadata:'; echo '  type: reference'; echo '---'; echo 'body text'; } > "$MD/n.md"
"$BIN" fact upsert --memdir "$MD" --leaf n.md --hook "smoke fact" >/dev/null

# --- fact doctor: a well-formed, registered leaf lints clean at exit 0 ---
DOC="$("$BIN" fact doctor --memdir "$MD")" || fail "doctor exited non-zero on a clean memdir"
echo "$DOC" | grep -q 'doctor: 1 leaf(s), 1 fact(s) — clean' || fail "doctor did not report a clean memdir: $DOC"
echo "smoke: fact doctor ok"

printf '30000\n' > "$MD/.budget"
"$BIN" generate --memdir "$MD" >/dev/null || fail "a good .budget was rejected"
SUM1="$(cksum "$MD/MEMORY.md")"
rm -f "$MD/.budget"
mkdir "$MD/.budget"  # a directory is unreadable as a budget file
if "$BIN" generate --memdir "$MD" >/dev/null 2>&1; then fail "an unreadable .budget did not fail generate"; fi
SUM2="$(cksum "$MD/MEMORY.md")"
[ "$SUM1" = "$SUM2" ] || fail "MEMORY.md was rewritten despite an unreadable .budget"
rmdir "$MD/.budget"
echo "smoke: budget override ok"

# --- hooks always exit 0 ---
printf '{"prompt":"ping xyzzycontrol","cwd":"/tmp/demo","session_id":"smoke-live"}\n' | "$BIN" hook user-prompt-submit >/dev/null || fail "user-prompt-submit hook exited non-zero"
LIVE_T="$SUBROSA_PROJECTS_DIR/-tmp-demo/smoke-live.jsonl"
cp "$T" "$LIVE_T"
printf '{"transcript_path":"%s","session_id":"smoke-live"}\n' "$LIVE_T" | "$BIN" hook stop >/dev/null || fail "stop hook exited non-zero"
printf '{"transcript_path":"%s","session_id":"smoke-live"}\n' "$LIVE_T" | "$BIN" hook session-end >/dev/null || fail "session-end hook exited non-zero"
deadline=$(($(date +%s) + 10))
while ! "$BIN" pending | grep -q smoke-live; do
  [ "$(date +%s)" -lt "$deadline" ] || fail "session-end worker did not queue smoke within 10 seconds"
  sleep 0.05
done
echo "smoke: hooks exit-0 ok"

echo "smoke: all checks passed"
