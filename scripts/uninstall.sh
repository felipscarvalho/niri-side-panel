#!/usr/bin/env bash
set -euo pipefail

purge_config=false
while [[ $# -gt 0 ]]; do
  case "$1" in
    --purge)
      purge_config=true
      ;;
    -h|--help)
      printf 'Usage: %s [--purge]\n' "$0"
      printf '  --purge  Also remove the user configuration.\n'
      exit 0
      ;;
    *)
      printf 'Unknown option: %s\n' "$1" >&2
      exit 2
      ;;
  esac
  shift
done

if [[ -z "${HOME:-}" || "${HOME}" == "/" || "${HOME}" != /* ]]; then
  printf 'Refusing to uninstall because HOME is not a safe absolute path.\n' >&2
  exit 1
fi

config_home="${XDG_CONFIG_HOME:-${HOME}/.config}"
if [[ "${config_home}" != /* ]]; then
  printf 'Refusing to uninstall because XDG_CONFIG_HOME is not an absolute path.\n' >&2
  exit 1
fi

binary_target="${HOME}/.local/bin/niri-side-panel"
config_target="${config_home}/niri-side-panel"
service_target="${config_home}/systemd/user/niri-side-panel.service"
dms_target="${config_home}/DankMaterialShell/plugins/niriSidePanel"
runtime_socket="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/niri-side-panel.sock"

if command -v systemctl >/dev/null; then
  systemctl --user disable --now niri-side-panel.service 2>/dev/null || true
fi

if command -v pkill >/dev/null; then
  pkill -x -u "$(id -u)" niri-side-panel 2>/dev/null || true
fi

if [[ -S "${runtime_socket}" ]]; then
  rm -f -- "${runtime_socket}"
fi

rm -f -- "${binary_target}"
rm -f -- "${service_target}"

case "${dms_target}" in
  "${config_home}/DankMaterialShell/plugins/niriSidePanel")
    rm -rf -- "${dms_target}"
    ;;
  *)
    printf 'Refusing to remove an unexpected DMS plugin path: %s\n' "${dms_target}" >&2
    exit 1
    ;;
esac

if "${purge_config}"; then
  case "${config_target}" in
    "${config_home}/niri-side-panel")
      rm -rf -- "${config_target}"
      ;;
    *)
      printf 'Refusing to remove an unexpected configuration path: %s\n' "${config_target}" >&2
      exit 1
      ;;
  esac
fi

if command -v systemctl >/dev/null; then
  systemctl --user daemon-reload 2>/dev/null || true
  systemctl --user reset-failed niri-side-panel.service 2>/dev/null || true
fi

rmdir -- "${config_home}/systemd/user" 2>/dev/null || true
rmdir -- "${config_home}/DankMaterialShell/plugins" 2>/dev/null || true

printf 'Removed binary: %s\n' "${binary_target}"
printf 'Removed systemd service: %s\n' "${service_target}"
printf 'Removed DMS plugin: %s\n' "${dms_target}"
if "${purge_config}"; then
  printf 'Removed configuration: %s\n' "${config_target}"
else
  printf 'Preserved configuration: %s\n' "${config_target}"
fi

niri_config="${config_home}/niri/config.kdl"
if [[ -f "${niri_config}" ]] && grep -qE 'niri-side-panel|__sidepanel' "${niri_config}"; then
  printf 'Warning: niri-side-panel entries remain in %s. Remove them manually and reload niri.\n' "${niri_config}" >&2
fi

printf 'Restart DMS after removing the niri configuration entries: dms restart\n'
