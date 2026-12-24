#!/usr/bin/env bash
# Install or uninstall fail-closed PATH hardware wrappers (adb, scrcpy, frida, android) in ~/.zshenv.
set -euo pipefail

SHIM_DIR="${SESSION_CTL_SHIM_DIR:-$HOME/.local/share/session-ctl/shims}"
ZSHENV="${SESSION_CTL_ZSHENV:-$HOME/.zshenv}"
PLUGIN_BIN="${SESSION_CTL_BIN:-\$HOME/.gemini/config/plugins/session-ctl/bin/session-ctl}"
MARKER="# session-ctl hardware shims"

uninstall() {
  for tool in adb scrcpy frida android; do
    rm -f "$SHIM_DIR/$tool"
  done
  if [ -f "$ZSHENV" ] && grep -Fq "$MARKER" "$ZSHENV"; then
    tmp=$(mktemp "${ZSHENV}.XXXXXX")
    grep -Fv "$MARKER" "$ZSHENV" > "$tmp" || true
    mv "$tmp" "$ZSHENV"
  fi
  echo "session-ctl shims uninstalled."
}

install_shims() {
  mkdir -p "$SHIM_DIR"
  for tool in adb scrcpy frida android; do
    wrapper="$SHIM_DIR/$tool"
    cat > "$wrapper" <<EOF
#!/bin/sh
exec "$PLUGIN_BIN" shim "$tool" "\$@"
EOF
    chmod 0755 "$wrapper"
  done

  line="export PATH=\"$SHIM_DIR:\$PATH\" $MARKER"
  touch "$ZSHENV"
  if ! grep -Fq "$MARKER" "$ZSHENV"; then
    printf '\n%s\n' "$line" >> "$ZSHENV"
  fi
  echo "session-ctl shims installed in $SHIM_DIR and wired in $ZSHENV."
}

case "${1:-}" in
  --uninstall) uninstall ;;
  "") install_shims ;;
  *)
    echo "Usage: $0 [--uninstall]" >&2
    exit 2
    ;;
esac
