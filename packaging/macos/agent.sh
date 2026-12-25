#!/bin/bash
# Installs the RemoteKVM agent as a launchd job of the logged-in user.
# docs/agent/macos-launchd.md explains the steps and the permissions.
set -euo pipefail

usage() {
  cat <<'USAGE'
Usage:
  packaging/macos/agent.sh install --server-url wss://HOST/agent [--binary PATH]
  packaging/macos/agent.sh restart
  packaging/macos/agent.sh status
  packaging/macos/agent.sh uninstall

install reads the registration token from RKVM_REGISTRATION_TOKEN or asks for
it. Running it again replaces the program and the settings, and keeps the token
when no new one is given and the server is the same.
USAGE
}

fail() {
  echo "agent.sh: $*" >&2
  exit 1
}

here=$(cd "$(dirname "$0")" && pwd)
# RKVM_LABEL lets a test install beside a real one.
label=${RKVM_LABEL:-io.remotekvm.agent}
[[ $label =~ ^[A-Za-z0-9.-]+$ ]] || fail "RKVM_LABEL may hold letters, digits, dots and dashes"
domain="gui/$(id -u)"
support="$HOME/Library/Application Support/$label"
agent="$support/remotekvm-agent"
token_file="$support/registration-token"
plist="$HOME/Library/LaunchAgents/$label.plist"
log="$HOME/Library/Logs/$label.log"

loaded() {
  launchctl print "$domain/$label" >/dev/null 2>&1
}

stop() {
  loaded || return 0
  launchctl bootout "$domain/$label" 2>/dev/null || true
  # bootout returns before the job is gone, and loading it again fails until then.
  for _ in {1..50}; do
    loaded || return 0
    sleep 0.2
  done
  fail "launchd did not stop $label"
}

# plutil -replace inserts into a list instead of replacing an entry.
set_argument() {
  plutil -remove "ProgramArguments.$1" "$plist.new"
  plutil -insert "ProgramArguments.$1" -string "$2" "$plist.new"
}

install_agent() {
  local server_url="" binary="$here/../../target/release/remotekvm-agent"
  while (($#)); do
    case $1 in
      --server-url) server_url=${2:?--server-url needs a value}; shift 2 ;;
      --binary) binary=${2:?--binary needs a value}; shift 2 ;;
      *) usage >&2; exit 2 ;;
    esac
  done
  [[ $server_url == ws://* || $server_url == wss://* ]] ||
    fail "--server-url must start with wss:// (or ws:// for a local server)"
  [[ -x $binary ]] || fail "no agent at $binary; build it first or pass --binary"

  # A token belongs to one server and must not reach another one.
  local token=${RKVM_REGISTRATION_TOKEN:-} current_url=""
  if [[ -s $token_file && -f $plist ]]; then
    current_url=$(plutil -extract ProgramArguments.2 raw -o - "$plist" 2>/dev/null) || current_url=""
  fi
  if [[ -z $token && $current_url != "$server_url" ]]; then
    [[ -t 0 ]] || fail "set RKVM_REGISTRATION_TOKEN to the machine's registration token on $server_url"
    read -rsp "Registration token: " token
    echo
    [[ -n $token ]] || fail "no registration token given"
  fi

  mkdir -p "$support" "$(dirname "$plist")" "$(dirname "$log")"
  chmod 700 "$support"
  # Everything is made ready before the running agent stops, so that a failure
  # here leaves it running.
  trap 'rm -f "$agent.new" "$token_file.new" "$plist.new"' EXIT
  # A new file, because macOS remembers the signature of the one it ran.
  install -m 755 "$binary" "$agent.new"
  if [[ -n $token ]]; then
    rm -f "$token_file.new"
    (umask 077 && printf '%s\n' "$token" >"$token_file.new")
  fi
  (umask 077 && : >>"$log")

  cp "$here/io.remotekvm.agent.plist.template" "$plist.new"
  plutil -replace Label -string "$label" "$plist.new"
  set_argument 0 "$agent"
  set_argument 2 "$server_url"
  set_argument 4 "$token_file"
  plutil -replace StandardOutPath -string "$log" "$plist.new"
  plutil -replace StandardErrorPath -string "$log" "$plist.new"
  if grep -q '<string>__' "$plist.new"; then
    fail "the template has a placeholder this script does not fill in"
  fi

  stop
  if [[ -n $token ]]; then
    # Without a job file, an interruption cannot pair the new token with the old server.
    rm -f "$plist"
    mv -f "$token_file.new" "$token_file"
  fi
  mv -f "$agent.new" "$agent"
  mv -f "$plist.new" "$plist"

  launchctl enable "$domain/$label"
  launchctl bootstrap "$domain" "$plist"
  echo "Installed and started $label. Log: $log"
  echo "Allow remotekvm-agent under Screen & System Audio Recording and Accessibility in"
  echo "System Settings > Privacy & Security, then run: packaging/macos/agent.sh restart"
}

status() {
  if ! loaded; then
    echo "$label is not running."
    exit 1
  fi
  launchctl print "$domain/$label" | grep -E '^[[:space:]](state|pid|runs|last exit code) = '
  echo "Log: $log"
}

restart() {
  [[ -f $plist ]] || fail "$label is not installed"
  stop
  launchctl bootstrap "$domain" "$plist"
  echo "Restarted $label."
}

uninstall_agent() {
  stop
  rm -f "$plist" "$agent" "$token_file" "$log"
  rmdir "$support" 2>/dev/null || true
  echo "Removed $label. macOS keeps its entries in Privacy & Security until you remove them."
}

command=${1:-}
(($#)) && shift
case $command in
  install) install_agent "$@" ;;
  restart) restart ;;
  status) status ;;
  uninstall) uninstall_agent ;;
  -h | --help | help) usage ;;
  *) usage >&2; exit 2 ;;
esac
