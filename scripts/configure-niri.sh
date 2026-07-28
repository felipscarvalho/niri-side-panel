#!/usr/bin/env bash
set -euo pipefail

mode="install"
reload_niri=true

while [[ $# -gt 0 ]]; do
  case "$1" in
    --remove)
      mode="remove"
      ;;
    --no-reload)
      reload_niri=false
      ;;
    -h|--help)
      printf 'Usage: %s [--remove] [--no-reload]\n' "$0"
      printf '  --remove     Remove the managed niri integration and known legacy entries.\n'
      printf '  --no-reload  Do not reload a running niri session.\n'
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
  printf 'Refusing to configure niri because HOME is not a safe absolute path.\n' >&2
  exit 1
fi

config_home="${XDG_CONFIG_HOME:-${HOME}/.config}"
if [[ "${config_home}" != /* ]]; then
  printf 'Refusing to configure niri because XDG_CONFIG_HOME is not an absolute path.\n' >&2
  exit 1
fi

project_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
niri_config="${config_home}/niri/config.kdl"
snippet_source="${project_dir}/integrations/niri/config.kdl"
snippet_target="${config_home}/niri/niri-side-panel.kdl"

if [[ "${mode}" == "install" ]]; then
  install -Dm644 "${snippet_source}" "${snippet_target}"
fi

if [[ ! -f "${niri_config}" ]]; then
  if [[ "${mode}" == "remove" ]]; then
    rm -f -- "${snippet_target}"
  else
    printf 'Warning: %s does not exist; include %s from your niri configuration manually.\n' \
      "${niri_config}" "${snippet_target}" >&2
  fi
  exit 0
fi

command -v perl >/dev/null || {
  printf 'Perl is required to migrate the niri configuration safely.\n' >&2
  exit 1
}

backup="$(mktemp -- "${niri_config}.niri-side-panel.XXXXXX.bak")"
temporary="$(mktemp)"
trap 'rm -f -- "${temporary}"' EXIT
cp -p -- "${niri_config}" "${backup}"

perl -0pe '
  s~(?:\r?\n)?[ \t]*// BEGIN niri-side-panel managed integration\r?\n.*?[ \t]*// END niri-side-panel managed integration\r?\n?~~gs;
  s~(?m)^[ \t]*// (?:BEGIN|END) niri-side-panel managed integration[ \t]*\n?~~g;
  s~(?m)^[ \t]*include\s+"niri-side-panel\.kdl"[ \t]*\n?~~g;
  s~(?m)^[ \t]*spawn-at-startup[^\n]*niri-side-panel[^\n]*\n?~~g;
  s~(?ms)^[ \t]*Mod[^\n{]*\{\s*\n(?:(?!^[ \t]*\}).)*?niri-side-panel(?:(?!^[ \t]*\}).)*?^[ \t]*\}[ \t]*\n?~~g;
  s~(?m)^[ \t]*Mod[^\n{]*\{[^\n{}]*niri-side-panel[^\n{}]*\}[ \t]*\n?~~g;
  s~(?ms)^[ \t]*window-rule\s*\{(?:(?!^[ \t]*\}).)*?open-on-workspace\s+"__sidepanel"(?:(?!^[ \t]*\}).)*?^[ \t]*\}[ \t]*\n?~~g;
  s~(?ms)^[ \t]*workspace\s+"__sidepanel"\s*\{.*?^[ \t]*\}[ \t]*\n?~~g;
  s~(?m)^[ \t]*workspace\s+"__sidepanel"[ \t]*\n?~~g;
' "${niri_config}" > "${temporary}"

if [[ "${mode}" == "install" ]]; then
  {
    printf '\n// BEGIN niri-side-panel managed integration\n'
    printf 'include "niri-side-panel.kdl"\n'
    printf '// END niri-side-panel managed integration\n'
  } >> "${temporary}"
fi

if cmp -s -- "${niri_config}" "${temporary}"; then
  rm -f -- "${backup}"
else
  cp -- "${temporary}" "${niri_config}"
  if command -v niri >/dev/null; then
    if ! env -u LD_LIBRARY_PATH niri validate; then
      cp -- "${backup}" "${niri_config}"
      printf 'The migrated niri configuration was invalid; the original was restored from %s.\n' \
        "${backup}" >&2
      exit 1
    fi
  fi
  printf 'Niri configuration backup: %s\n' "${backup}"
fi

if [[ "${mode}" == "remove" ]]; then
  rm -f -- "${snippet_target}"
  printf 'Removed niri integration: %s\n' "${snippet_target}"
else
  printf 'Installed niri integration: %s\n' "${snippet_target}"
fi

if "${reload_niri}" && [[ -n "${NIRI_SOCKET:-}" ]] && command -v niri >/dev/null; then
  if ! env -u LD_LIBRARY_PATH niri msg action load-config-file; then
    printf 'Warning: the niri configuration is valid but the running session could not be reloaded.\n' >&2
  fi
fi
