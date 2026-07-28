#!/usr/bin/env bash
set -euo pipefail

enable_service=true
while [[ $# -gt 0 ]]; do
  case "$1" in
    --no-enable-service)
      enable_service=false
      ;;
    -h|--help)
      printf 'Usage: %s [--no-enable-service]\n' "$0"
      exit 0
      ;;
    *)
      printf 'Unknown option: %s\n' "$1" >&2
      exit 2
      ;;
  esac
  shift
done

project_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
config_home="${XDG_CONFIG_HOME:-${HOME}/.config}"

env -u LD_LIBRARY_PATH \
  cargo build --manifest-path "${project_dir}/Cargo.toml" --release --locked

if "${enable_service}"; then
  command -v systemctl >/dev/null || {
    printf 'systemctl is required; use --no-enable-service to install without starting the daemon.\n' >&2
    exit 1
  }
  systemctl --user stop niri-side-panel.service 2>/dev/null || true
  if command -v pkill >/dev/null; then
    pkill -x -u "$(id -u)" niri-side-panel 2>/dev/null || true
  fi
fi

install -Dm755 \
  "${project_dir}/target/release/niri-side-panel" \
  "${HOME}/.local/bin/niri-side-panel"

config_target="${config_home}/niri-side-panel/config.toml"
if [[ ! -e "${config_target}" ]]; then
  install -Dm644 "${project_dir}/config/config.toml" "${config_target}"
fi

service_target="${config_home}/systemd/user/niri-side-panel.service"
install -Dm644 \
  "${project_dir}/integrations/systemd/niri-side-panel.service" \
  "${service_target}"

dms_target="${config_home}/DankMaterialShell/plugins/niriSidePanel"
mkdir -p "${dms_target}"
cp -a "${project_dir}/integrations/dms/niriSidePanel/." "${dms_target}/"

if "${enable_service}"; then
  systemctl --user daemon-reload
  systemctl --user enable --now niri-side-panel.service
fi

printf 'Installed binary: %s\n' "${HOME}/.local/bin/niri-side-panel"
printf 'Config: %s\n' "${config_target}"
printf 'DMS plugin: %s\n' "${dms_target}"
if "${enable_service}"; then
  printf 'Systemd service: enabled and started\n'
else
  printf 'Systemd service: installed but not enabled\n'
fi
printf 'Next: merge integrations/niri/config.kdl into your niri config, then reload niri.\n'

niri_config="${config_home}/niri/config.kdl"
if [[ -f "${niri_config}" ]] \
  && grep -qE 'spawn-at-startup "niri-side-panel"|spawn "niri-side-panel"' "${niri_config}"; then
  printf 'Warning: legacy niri-side-panel commands were found in %s.\n' "${niri_config}" >&2
  printf 'Replace them with the current integrations/niri/config.kdl entries.\n' >&2
fi
