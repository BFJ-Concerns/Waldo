# Run in a scope separate from the controller's service and from the desktop processes.
# The controller owns the only writer of stdin. EOF means either an
# explicit close or that the controller has died.
set -u
directory=$1
scope=$2
shift 2

umask 077
mkdir -- "$directory" || exit 1
if ! printf 'ready\n' || ! read -r start; then
    rm -rf -- "$directory"
    exit $?
fi

# The inner shell writes its marker only after systemd has registered the
# scope. If the controller dies during startup, wait for the marker or
# for systemd-run to fail before stopping the scope.
(
    systemd-run --user --scope --quiet --property=Delegate=yes \
        --property=TimeoutStopSec=5s --unit "$scope" \
        sh -c 'marker=$1; shift; : > "$marker" || exit 1; exec "$@"' \
        _ "$directory/scope-ready" "$@" \
        </dev/null >"$directory/scope-output" 2>"$directory/scope.log"
    echo "$?" >"$directory/scope-exit"
) </dev/null &
scope_process=$!
while [ ! -f "$directory/scope-ready" ] && [ ! -f "$directory/scope-exit" ]; do
    sleep 0.025
done

# The controller sends no more messages after startup. Its pipe closes
# both when it ends this desktop and when the controller process exits.
while read -r ignored; do :; done
stop_error=$(systemctl --user stop "$scope" 2>&1)
status=$?
# An empty scope may already have been unloaded after a failed start.
if [ "$status" -ne 0 ] && [ "$status" -ne 5 ]; then
    printf '%s\n' "$stop_error" >&2
    exit "$status"
fi
wait "$scope_process" 2>/dev/null
rm -rf -- "$directory"
