#!/usr/bin/env bash
# End-to-end test for M0.
#
# Builds tests/e2e/sample through corefarm with two helpers on localhost and no
# local slots (so every compile goes remote), then checks:
#   1. the program's output matches a plain local build
#   2. every compile ran remotely, dep files are correct, make is up to date
#   3. compile errors come back with the original file name and exit code
#   4. with helpers dead, the build still succeeds (fallback to local)
#   5. with corefarmd gone, the build still succeeds (stub runs locally)
#
# KEEP=1 keeps the work directory for inspection.
set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
SAMPLE=$ROOT/tests/e2e/sample
BIN=$ROOT/target/release

cargo build --release --quiet --manifest-path "$ROOT/Cargo.toml"

WORK=$(mktemp -d)
PIDS=()
cleanup() {
  for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done
  wait 2>/dev/null || true
  if [ "${KEEP:-0}" = 1 ]; then echo "work dir kept: $WORK"; else rm -rf "$WORK"; fi
}
trap cleanup EXIT

fail() {
  echo "FAIL: $*" >&2
  for f in "$WORK"/*.log; do echo "--- $f" >&2; cat "$f" >&2; done
  exit 1
}
pass() { echo "ok: $*"; }

# Prints the address a helper reports in its log once it is listening.
wait_addr() {
  local addr
  for _ in $(seq 50); do
    addr=$(sed -n 's/.*listening on \([^ ]*\) .*/\1/p' "$1")
    if [ -n "$addr" ]; then echo "$addr"; return 0; fi
    sleep 0.1
  done
  return 1
}

NSRC=$(find "$SAMPLE/src" -type f | wc -l)
STUB_MAKE=(CC="$BIN/corefarm gcc" CXX="$BIN/corefarm g++")

# --- reference: plain local build -------------------------------------------
cp -r "$SAMPLE" "$WORK/ref"
make -C "$WORK/ref" -s -j4 >/dev/null
REF_OUT=$("$WORK/ref/build/app")

# --- start two helpers and corefarmd ----------------------------------------------
mkdir -p "$WORK/h1" "$WORK/h2"
"$BIN/corefarm-helper" --listen 127.0.0.1:0 --slots 2 --workdir "$WORK/h1" 2>"$WORK/h1.log" &
H1PID=$!; PIDS+=("$H1PID")
"$BIN/corefarm-helper" --listen 127.0.0.1:0 --slots 2 --workdir "$WORK/h2" 2>"$WORK/h2.log" &
H2PID=$!; PIDS+=("$H2PID")
H1=$(wait_addr "$WORK/h1.log") || fail "helper 1 did not start"
H2=$(wait_addr "$WORK/h2.log") || fail "helper 2 did not start"

export COREFARM_SOCKET=$WORK/corefarmd.sock
"$BIN/corefarmd" --socket "$COREFARM_SOCKET" --local-slots 0 --helper "$H1=2" --helper "$H2=2" 2>"$WORK/corefarmd.log" &
DPID=$!; PIDS+=("$DPID")
for _ in $(seq 50); do [ -S "$COREFARM_SOCKET" ] && break; sleep 0.1; done
[ -S "$COREFARM_SOCKET" ] || fail "corefarmd did not start"

# --- 1+2: distributed build ----------------------------------------------------
cp -r "$SAMPLE" "$WORK/dist"
make -C "$WORK/dist" -s -j8 "${STUB_MAKE[@]}" || fail "distributed build failed"
OUT=$("$WORK/dist/build/app")
[ "$OUT" = "$REF_OUT" ] || fail "output differs: got '$OUT', want '$REF_OUT'"
pass "distributed build output matches local build"

NREMOTE=$(grep -c '\] remote ' "$WORK/corefarmd.log" || true)
[ "$NREMOTE" -eq "$NSRC" ] || fail "expected $NSRC remote compiles, got $NREMOTE"
pass "all $NSRC compiles ran on helpers ($(grep -c exit=0 "$WORK/h1.log" || true) on h1, $(grep -c exit=0 "$WORK/h2.log" || true) on h2)"

grep -q '^build/main.o:' "$WORK/dist/build/main.d" || fail "main.d has wrong target"
grep -q 'include/util.h' "$WORK/dist/build/main.d" || fail "main.d misses include/util.h"
make -C "$WORK/dist" -q "${STUB_MAKE[@]}" || fail "make not up to date after build"
pass "dep files correct, make is up to date"

# --- 3: compile errors ------------------------------------------------------------
printf 'int ok;\nint broken = ;\n' >"$WORK/bad.c"
set +e
(cd "$WORK" && "$BIN/corefarm" gcc -c bad.c -o bad.o 2>"$WORK/bad.err")
rc=$?
set -e
[ "$rc" -ne 0 ] || fail "broken file compiled with exit 0"
grep -q 'bad.c:2' "$WORK/bad.err" || fail "error message lacks bad.c:2: $(cat "$WORK/bad.err")"
grep -q '\] remote .* bad.c' "$WORK/corefarmd.log" || fail "bad.c was not compiled remotely"
[ ! -e "$WORK/bad.o" ] || fail "bad.o written despite error"
pass "remote compile error reported as bad.c:2, exit $rc"

# --- 4: helpers dead -> fallback to local ---------------------------------------
kill "$H1PID" "$H2PID"; wait "$H1PID" "$H2PID" 2>/dev/null || true
make -C "$WORK/dist" -s clean
make -C "$WORK/dist" -s -j8 "${STUB_MAKE[@]}" || fail "build with dead helpers failed"
[ "$("$WORK/dist/build/app")" = "$REF_OUT" ] || fail "output differs after fallback build"
grep -q '\] fallback ' "$WORK/corefarmd.log" || fail "no fallback logged"
pass "helpers down: build fell back to local and succeeded"

# --- 5: no daemon -> stub compiles locally ----------------------------------------
kill "$DPID"; wait "$DPID" 2>/dev/null || true
make -C "$WORK/dist" -s clean
make -C "$WORK/dist" -s -j8 "${STUB_MAKE[@]}" || fail "build without corefarmd failed"
[ "$("$WORK/dist/build/app")" = "$REF_OUT" ] || fail "output differs without corefarmd"
pass "corefarmd down: stub compiled locally"

echo "all e2e checks passed"
