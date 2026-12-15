#!/bin/sh
# Verify the shipping binary with a real private service and two unrelated projects.
set -eu
case "${1:-}" in /*) bin=$1 ;; ?*) bin="$PWD/$1" ;; *) echo 'Expected path to buildslot' >&2; exit 2 ;; esac
root=$(mktemp -d /tmp/buildslot-test.XXXXXXXX)
export BUILDSLOT_HOME="$root/home"
export BUILDSLOT_OWNER=first
unset BUILDSLOT_TMP
server= active=
cleanup() {
    if [ -n "$active" ]; then kill "$active" 2>/dev/null || true; fi
    if [ -n "$server" ]; then kill "$server" 2>/dev/null || true; wait "$server" 2>/dev/null || true; fi
    rm -rf -- "$root"
}
trap cleanup EXIT
mkdir "$root/one" "$root/two"
"$bin" serve --foreground > "$root/server.log" 2>&1 &
server=$!
"$bin" config set max_jobs=1 reserve_mib=64 warning_reserve_mib=128 disk_low_mib=4 disk_resume_mib=8 >/dev/null || { cat "$root/server.log"; exit 1; }
[ "$("$bin" config path)" = "$(cd "$BUILDSLOT_HOME" && pwd -P)/config.toml" ]
# The supervisor registers the process group after spawning the child.
# Wait for its receipt, even when the child starts first.
mkfifo "$root/receipts"
(cd "$root/one" && exec "$bin" run --mib 32 --wait 10 --exec-timeout 15 -- sleep 13) 2>"$root/receipts" &
active=$!
exec 3<"$root/receipts"
phase=
while read -r phase ticket rest <&3; do
    if [ "$phase" = Running ]; then break; fi
    printf '%s %s %s\n' "$phase" "$ticket" "$rest" >&2
done
[ "$phase" = Running ] && [ -n "$ticket" ] || exit 1
if BUILDSLOT_OWNER=other "$bin" cancel "$ticket" 2>/dev/null; then exit 1; fi
rc=0
(cd "$root/two" && BUILDSLOT_OWNER=other "$bin" run --wait 1 --mib 32 -- touch unexpected) || rc=$?
[ "$rc" -eq 124 ] && [ ! -e "$root/two/unexpected" ] || exit 1
"$bin" cancel "$ticket"
rc=0
wait "$active" || rc=$?
exec 3<&-
active=
[ "$rc" -eq 130 ]
(cd "$root/two" && "$bin" run --wait 10 --mib 32 -- sh -ec 'test -n "$BUILDSLOT_THREADS"; test -d "$BUILDSLOT_TMP"; printf "%s" "$BUILDSLOT_TMP" > path')
[ ! -d "$(cat "$root/two/path")" ]
"$bin" off >/dev/null
rc=0
"$bin" run -- sh -c 'exit 17' || rc=$?
[ "$rc" -eq 17 ]
"$bin" on >/dev/null
printf 'Buildslot smoke passed\n'
