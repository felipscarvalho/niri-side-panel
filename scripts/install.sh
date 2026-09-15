#!/usr/bin/env bash
set -euo pipefail

enable_service=true
configure_niri=true
while [[ $# -gt 0 ]]; do
  case "$1" in
    --no-enable-service)
      enable_service=false
      ;;
    --no-configure-niri)
      configure_niri=false
      ;;
    -h|--help)
      printf 'Usage: %s [--no-enable-service] [--no-configure-niri]\n' "$0"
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

discord_config_added=false
if ! grep -Eq '^[[:space:]]*\[panels\.discord\][[:space:]]*(#.*)?$' "${config_target}"; then
  config_backup="${config_target}.bak.pre-discord"
  config_tmp="$(mktemp "${config_target}.discord.XXXXXX")"
  cp -p -- "${config_target}" "${config_tmp}"
  printf '\n[panels.discord]\n' >> "${config_tmp}"
  printf '%s\n' \
    'flatpak_id = "com.discordapp.Discord"' \
    'app_id = "(?i)^(discord|com\\.discordapp\\.Discord)$"' \
    'terminate_on_close = true' \
    'width = 0.70' \
    'height = 1.0' \
    'margin = 4' \
    'side = "right"' \
    'close_animation_ms = 260' >> "${config_tmp}"

  if "${project_dir}/target/release/niri-side-panel" \
    --config "${config_tmp}" validate-config >/dev/null; then
    if [[ ! -e "${config_backup}" ]]; then
      cp -p -- "${config_target}" "${config_backup}"
    fi
    mv -- "${config_tmp}" "${config_target}"
    discord_config_added=true
  else
    rm -f -- "${config_tmp}"
    printf 'Could not add Discord because the migrated configuration is invalid.\n' >&2
    exit 1
  fi
fi

readest_config_added=false
if ! grep -Eq '^[[:space:]]*\[panels\.readest\][[:space:]]*(#.*)?$' "${config_target}"; then
  readest_config_backup="${config_target}.bak.pre-readest"
  readest_config_tmp="$(mktemp "${config_target}.readest.XXXXXX")"
  cp -p -- "${config_target}" "${readest_config_tmp}"
  printf '\n[panels.readest]\n' >> "${readest_config_tmp}"
  printf '%s\n' \
    'flatpak_id = "com.bilingify.readest"' \
    'app_id = "(?i)^(readest|com\\.bilingify\\.readest)$"' \
    'width = 0.70' \
    'height = 1.0' \
    'margin = 4' \
    'side = "right"' \
    'close_animation_ms = 260' >> "${readest_config_tmp}"

  if "${project_dir}/target/release/niri-side-panel" \
    --config "${readest_config_tmp}" validate-config >/dev/null; then
    if [[ ! -e "${readest_config_backup}" ]]; then
      cp -p -- "${config_target}" "${readest_config_backup}"
    fi
    mv -- "${readest_config_tmp}" "${config_target}"
    readest_config_added=true
  else
    rm -f -- "${readest_config_tmp}"
    printf 'Could not add Readest because the migrated configuration is invalid.\n' >&2
    exit 1
  fi
fi

service_target="${config_home}/systemd/user/niri-side-panel.service"
install -Dm644 \
  "${project_dir}/integrations/systemd/niri-side-panel.service" \
  "${service_target}"

dms_target="${config_home}/DankMaterialShell/plugins/niriSidePanel"
mkdir -p "${dms_target}"
cp -a "${project_dir}/integrations/dms/niriSidePanel/." "${dms_target}/"

niri_snippet_target="${config_home}/niri/niri-side-panel.kdl"
if "${configure_niri}"; then
  "${project_dir}/scripts/configure-niri.sh"
else
  install -Dm644 \
    "${project_dir}/integrations/niri/config.kdl" \
    "${niri_snippet_target}"
fi

if "${enable_service}"; then
  systemctl --user daemon-reload
  systemctl --user enable --now niri-side-panel.service
fi

printf 'Installed binary: %s\n' "${HOME}/.local/bin/niri-side-panel"
printf 'Config: %s\n' "${config_target}"
if "${discord_config_added}"; then
  printf 'Config migration: added Discord panel (backup: %s)\n' "${config_backup}"
fi
if "${readest_config_added}"; then
  printf 'Config migration: added Readest panel (backup: %s)\n' "${readest_config_backup}"
fi
printf 'DMS plugin: %s\n' "${dms_target}"
printf 'Niri integration: %s\n' "${niri_snippet_target}"
if "${enable_service}"; then
  printf 'Systemd service: enabled and started\n'
else
  printf 'Systemd service: installed but not enabled\n'
fi
if "${configure_niri}"; then
  printf 'Niri config: migrated and managed include enabled\n'
else
  printf 'Next: include "niri-side-panel.kdl" from %s and reload niri.\n' \
    "${config_home}/niri/config.kdl"
fi
