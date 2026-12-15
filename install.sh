#!/bin/sh
# Install from a release archive or from a checkout with a release build.
set -eu
umask 077
here=$(CDPATH='' cd -- "$(dirname "$0")" && pwd -P)
mode=${1:-install}
case "$mode" in
    install|--uninstall|--cli-only) ;;
    *) echo 'Usage: ./install.sh [--cli-only | --uninstall]' >&2; exit 2 ;;
esac
[ "$#" -le 1 ] || exit 2
[ "$(id -u)" != 0 ] || { echo 'Install as a regular user, without sudo.' >&2; exit 1; }
case "$HOME" in /*) ;; *) echo 'An absolute HOME is required.' >&2; exit 1 ;; esac
bin="$HOME/.local/bin/buildslot"
state="$HOME/.buildslot"
run="$state/run"
label=io.github.joyleiyc.buildslot
system=$(uname -s)
user=$(id -u)
case "$system" in
    Darwin) agent="$HOME/Library/LaunchAgents/$label.plist"; domain="gui/$user" ;;
    Linux) units="$HOME/.config/systemd/user" ;;
    *) echo 'Buildslot requires macOS or Linux.' >&2; exit 1 ;;
esac
if [ -e "$bin" ] && { [ -L "$bin" ] || [ ! -f "$bin" ] || [ ! -f "$state/.installed" ]; }; then
    echo "Refusing to replace an unmanaged $bin" >&2; exit 1
fi
if [ -e "$state" ]; then
    [ ! -L "$state" ] && [ -d "$state" ] || { echo 'Invalid Buildslot home.' >&2; exit 1; }
fi
if [ -e "$run/active/work" ]; then
    echo 'Finish or cancel active builds before changing the installation.' >&2; exit 1
fi
if [ "$mode" = --uninstall ]; then
    [ -f "$state/.installed" ] || { echo 'No managed installation found.' >&2; exit 1; }
    if [ "$system" = Darwin ] && [ -f "$agent" ]; then
        if launchctl print "$domain/$label" >/dev/null 2>&1; then launchctl bootout "$domain/$label"; fi
        rm -f -- "$agent"
    elif [ "$system" = Linux ] && [ -f "$units/buildslot.socket" ]; then
        systemctl --user disable --now buildslot.socket
        systemctl --user stop buildslot.service
        rm -f -- "$units/buildslot.socket" "$units/buildslot.service"
        systemctl --user daemon-reload
    fi
    rm -f -- "$bin" "$state/.installed"
    echo "Uninstalled Buildslot. Settings and queue history remain in $state."
    exit 0
fi
src="$here/buildslot"
if [ ! -f "$src" ]; then src="${CARGO_TARGET_DIR:-$here/target}/release/buildslot"; fi
[ -x "$src" ] || { echo 'Run cargo build --release --locked first or download a binary archive.' >&2; exit 1; }
"$src" --version
if [ "$mode" = install ]; then
    [ -z "${BUILDSLOT_HOME:-}" ] || { echo 'Unset BUILDSLOT_HOME before installing the default user service.' >&2; exit 1; }
    [ "$(printf %s "$run/queue.sock" | wc -c)" -lt 104 ] || { echo 'Socket path too long. Use --cli-only and a shorter BUILDSLOT_HOME.' >&2; exit 1; }
    if [ "$system" = Darwin ]; then
        launchctl print "$domain" >/dev/null
        if [ -f "$agent" ] && [ "$(plutil -extract ProgramArguments.0 raw -o - "$agent")" != "$bin" ]; then
            echo 'LaunchAgent path is already in use.' >&2; exit 1
        fi
    else
        systemctl --user show-environment >/dev/null || { echo 'No user bus. Use --cli-only and buildslot serve --foreground.' >&2; exit 1; }
        for unit in "$units/buildslot.socket" "$units/buildslot.service"; do
            if [ -e "$unit" ] && ! grep -qx '# Managed by Buildslot' "$unit"; then echo "Unmanaged unit $unit" >&2; exit 1; fi
        done
    fi
fi
mkdir -p "$(dirname "$bin")"
for dir in "$state" "$run" "$run/active"; do
    [ ! -L "$dir" ] || { echo "Refusing symlink $dir" >&2; exit 1; }
    if [ ! -d "$dir" ]; then mkdir -m 700 "$dir"; fi
done
tmp=$(mktemp "$state/install.XXXXXX")
trap 'rm -f -- "$tmp"' EXIT
install -m 755 "$src" "$tmp"
"$tmp" config path >/dev/null
mv -f -- "$tmp" "$bin"
"$bin" --version > "$state/.installed"
if [ "$mode" = --cli-only ]; then
    echo "Installed $bin. Start the scheduler with buildslot serve --foreground."
    exit 0
fi
if [ "$system" = Darwin ]; then
    mkdir -p "$(dirname "$agent")"
    plutil -create xml1 "$tmp"
    plutil -insert Label -string "$label" "$tmp"
    plutil -insert ProgramArguments -array "$tmp"
    plutil -insert ProgramArguments.0 -string "$bin" "$tmp"
    plutil -insert ProgramArguments.1 -string serve "$tmp"
    plutil -insert EnvironmentVariables -dictionary "$tmp"
    plutil -insert EnvironmentVariables.BUILDSLOT_HOME -string "$state" "$tmp"
    plutil -insert Sockets -dictionary "$tmp"
    plutil -insert Sockets.BuildQueue -dictionary "$tmp"
    plutil -insert Sockets.BuildQueue.SockPathName -string "$run/queue.sock" "$tmp"
    plutil -insert Sockets.BuildQueue.SockPathMode -integer 384 "$tmp"
    plutil -insert QueueDirectories -array "$tmp"
    plutil -insert QueueDirectories.0 -string "$run/active" "$tmp"
    plutil -insert StandardErrorPath -string "$run/service.log" "$tmp"
    plutil -insert ThrottleInterval -integer 2 "$tmp"
    plutil -insert Umask -integer 63 "$tmp"
    plutil -lint "$tmp"
    if launchctl print "$domain/$label" >/dev/null 2>&1; then
        [ -f "$agent" ] || { echo 'This service label is already registered.' >&2; exit 1; }
        launchctl bootout "$domain/$label"
    fi
    install -m 600 "$tmp" "$agent"
    launchctl enable "$domain/$label"
    launchctl bootstrap "$domain" "$agent"
else
    mkdir -p "$units"
    if [ -f "$units/buildslot.socket" ]; then systemctl --user stop buildslot.socket buildslot.service; fi
    cat > "$tmp" <<'SOCKET'
# Managed by Buildslot
[Unit]
Description=Buildslot admission socket

[Socket]
ListenStream=%h/.buildslot/run/queue.sock
SocketMode=0600
DirectoryMode=0700
RemoveOnStop=yes

[Install]
WantedBy=sockets.target
SOCKET
    install -m 600 "$tmp" "$units/buildslot.socket"
    cat > "$tmp" <<'SERVICE'
# Managed by Buildslot
[Unit]
Description=Buildslot per-user build scheduler
Requires=buildslot.socket
After=buildslot.socket

[Service]
ExecStart=%h/.local/bin/buildslot serve
Environment=BUILDSLOT_HOME=%h/.buildslot
UMask=0077
Restart=on-failure
RestartSec=2
SERVICE
    install -m 600 "$tmp" "$units/buildslot.service"
    systemctl --user daemon-reload
    systemctl --user enable --now buildslot.socket
fi
"$bin" config >/dev/null
printf 'Installed %s\nConfiguration: %s\n' "$bin" "$("$bin" config path)"
