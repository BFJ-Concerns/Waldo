# Run in a scope separate from the controller's service and from the desktop processes.
# The controller owns the only writer of stdin. EOF means either an
# explicit close or that the controller has died.
set -u
directory=$1
scope=$2
shift 2

umask 077
if ! printf 'ready\n' || ! read -r start; then
    rm -rf -- "$directory"
    exit $?
fi

# The inner shell writes its marker only after systemd has registered the
# scope. Give a pending registration a bounded interval to finish, and
# cancel it sooner if its runtime directory disappears.
(
    runner=
    trap 'if [ -n "$runner" ]; then
        kill -KILL "$runner" 2>/dev/null
        wait "$runner" 2>/dev/null
    fi
    exit 1' TERM
    systemd-run --user --scope --quiet --property=Delegate=yes \
        --property=TimeoutStopSec=5s --unit "$scope" \
        sh -c '
            directory=$1
            shift
            group=
            while IFS=: read -r hierarchy controllers path; do
                if [ "$hierarchy" = 0 ] && [ -z "$controllers" ]; then
                    group=$path
                    break
                fi
            done </proc/self/cgroup
            # Publish readiness only after the group record is complete.
            printf "%s\n" "$group" >"$directory/scope-group" &&
                : >"$directory/scope-ready" || exit 1
            exec "$@"
        ' \
        _ "$directory" "$@" \
        </dev/null >"$directory/scope-output" 2>"$directory/scope.log" &
    runner=$!
    wait "$runner"
    status=$?
    if [ -d "$directory" ]; then
        printf '%s\n' "$status" >"$directory/scope-exit"
    fi
) </dev/null &
scope_process=$!
startup_failed=false
tries=400
while [ ! -f "$directory/scope-ready" ] && [ ! -f "$directory/scope-exit" ]; do
    if [ "$tries" -eq 0 ] || [ ! -d "$directory" ]; then
        printf 'Desktop scope failed to register in its runtime directory.\n' >&2
        kill -TERM "$scope_process" 2>/dev/null
        startup_failed=true
        break
    fi
    tries=$((tries - 1))
    sleep 0.025
done

# After startup the controller names its compositor ("niri <pid>") before
# letting it run. Whether the controller ends this desktop or dies, at
# any point of either, what follows leaves nothing of that compositor's
# display behind.
# systemd-run substitutes environment variables written with braces in
# its arguments, so this script writes no parameter expansion that way.
compositor=
group=
if [ "$startup_failed" = false ]; then
    { read -r group <"$directory/scope-group"; } 2>/dev/null
    while read -r message value; do
        case $message in
        niri) compositor=$value ;;
        esac
    done
else
    # Reap a cancelled registration before asking the manager to stop the
    # scope. A registration that completed concurrently may have created it.
    wait "$scope_process" 2>/dev/null
fi

in_scope() {
    { while read -r line; do
        case $line in
        */"$scope" | */"$scope"/*) return 0 ;;
        esac
    done <"/proc/$1/cgroup"; } 2>/dev/null
    return 1
}

running() {
    in_scope "$1" || return 1
    { while read -r key state _; do
        if [ "$key" = State: ]; then
            [ "$state" != Z ]
            return
        fi
    done <"/proc/$1/status"; } 2>/dev/null
    return 1
}

# Niri leaves its X11 socket and lock behind when its display server goes
# first, so it is asked to stop while Xvfb still runs. A controller that
# ends the desktop has asked already, and its Niri has usually gone.
if [ -n "$compositor" ] && running "$compositor" &&
    kill -TERM "$compositor" 2>/dev/null; then
    tries=80
    while [ "$tries" -gt 0 ] && running "$compositor"; do
        tries=$((tries - 1))
        sleep 0.025
    done
fi

scope_is_empty() {
    while read -r key value; do
        if [ "$key" = populated ]; then
            [ "$value" = 0 ]
            return
        fi
    done <"$1/cgroup.events"
    return 1
}

stop_error=$(timeout --kill-after=1s 7s systemctl --user stop "$scope" 2>&1)
status=$?
# An empty scope may already have been unloaded after a failed start.
if [ "$status" -ne 0 ] && [ "$status" -ne 5 ]; then
    printf '%s\n' "$stop_error" >&2
    case $group in
        */../* | */./*) exit "$status" ;;
        /*/"$scope")
            group=/sys/fs/cgroup$group
            [ -d "$group" ] && {
                [ -e "$group/cgroup.kill" ] &&
                    printf '1' >"$group/cgroup.kill" || exit "$status"
                tries=40
                while [ -f "$group/cgroup.events" ] &&
                    ! scope_is_empty "$group" 2>/dev/null; do
                    [ "$tries" -gt 0 ] || exit "$status"
                    tries=$((tries - 1))
                    sleep 0.025
                done
            }
            ;;
        *) exit "$status" ;;
    esac
else
    wait "$scope_process" 2>/dev/null
fi

# Whether a process has ended, be it reaped or not.
exited() {
    { while read -r key state _; do
        if [ "$key" = State: ]; then
            [ "$state" = Z ] || [ "$state" = X ]
            return
        fi
    done <"/proc/$1/status"; } 2>/dev/null
    [ ! -d "/proc/$1" ]
}

is_bound() {
    while read -r _ _ _ _ _ _ _ name; do
        if [ "$name" = "$1" ] || [ "$name" = "@$1" ]; then
            return 0
        fi
    done </proc/net/unix
    return 1
}

# Remove what a Niri that could not shut down left: each lock naming its
# PID, written since it started and owned by this user, with its socket.
# The socket goes first, so no other X server can take the display before
# the lock is gone. The scope has stopped, so once Niri has exited too, a
# socket still bound is another server's: an Xvfb that picks its own
# display goes by the socket and ignores the lock. That socket stays and
# only the lock goes. A controller that ends the desktop holds its Niri
# unreaped until this script has exited, so the PID cannot have passed to
# another process; the controller then removes anything still left and
# reports why.
if [ -n "$compositor" ]; then
    for lock in /tmp/.X*-lock; do
        IFS=X- read -r _ display _ <<EOF
$lock
EOF
        case $display in
        "" | *[!0-9]*) continue ;;
        esac
        if [ -L "$lock" ] || [ ! -f "$lock" ] || [ ! -O "$lock" ] ||
            [ "$directory/niri.kdl" -nt "$lock" ]; then
            continue
        fi
        owner=
        read -r owner <"$lock"
        [ "$owner" = "$compositor" ] || continue
        socket=/tmp/.X11-unix/X$display
        if is_bound "$socket"; then
            if exited "$compositor"; then
                rm -f -- "$lock"
                continue
            fi
            printf 'kept %s: its socket is still bound\n' "$lock" >&2
            continue
        fi
        if [ -S "$socket" ] && [ ! -L "$socket" ] && [ -O "$socket" ]; then
            rm -f -- "$socket"
        elif [ -e "$socket" ] || [ -L "$socket" ]; then
            printf 'kept %s: unexpected file at %s\n' "$lock" "$socket" >&2
            continue
        fi
        rm -f -- "$lock"
    done
fi
rm -rf -- "$directory"
status=$?
if [ "$startup_failed" = true ]; then
    exit 1
fi
exit "$status"
