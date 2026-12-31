#!/bin/sh
set -eu
bin="${1:?missing binary path}"
identity="${KAYA_DEV_CODESIGN_IDENTITY:-}"
if [ -n "$identity" ]; then
  identifier="${KAYA_DEV_CODESIGN_IDENTIFIER:-com.kaya.dev.local}"
  keychain="${KAYA_DEV_CODESIGN_KEYCHAIN:-}"
  need_sign=1
  if [ "${KAYA_DEV_CODESIGN_FORCE:-0}" != "1" ] && /usr/bin/codesign --verify --strict "$bin" 2>/dev/null; then
    sig_info="$(/usr/bin/codesign -dvv "$bin" 2>&1 || true)"
    case "$sig_info" in
      *"Identifier=${identifier}"*)
        case "$sig_info" in
          *"Signature=adhoc"*) ;;
          *) need_sign=0 ;;
        esac
        ;;
    esac
  fi
  if [ "$need_sign" = "1" ]; then
    if [ -n "$keychain" ]; then
      /usr/bin/codesign --force --sign "$identity" --identifier "$identifier" --keychain "$keychain" "$bin"
    else
      /usr/bin/codesign --force --sign "$identity" --identifier "$identifier" "$bin"
    fi
  fi
fi
exec "$@"
