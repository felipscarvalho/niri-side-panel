#!/usr/bin/env bash
set -euo pipefail

project_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
config_home="${XDG_CONFIG_HOME:-${HOME}/.config}"

env -u LD_LIBRARY_PATH \
  cargo build --manifest-path "${project_dir}/Cargo.toml" --release --locked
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

printf 'Installed binary: %s\n' "${HOME}/.local/bin/niri-side-panel"
printf 'Config: %s\n' "${config_target}"
printf 'DMS plugin: %s\n' "${dms_target}"
printf 'Next: merge integrations/niri/config.kdl into your niri config, then reload niri.\n'
printf 'Use either spawn-at-startup in niri OR the systemd service, not both.\n'
