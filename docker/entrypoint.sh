#!/usr/bin/env bash
set -euo pipefail

RESOLUTION="${KANSO_LAB_RESOLUTION:-1280x800}"
WIDTH="${RESOLUTION%x*}"
HEIGHT="${RESOLUTION#*x}"
RUNTIME_DIR="/tmp/kanso-runtime"
ENV_FILE="${RUNTIME_DIR}/session.env"
LOGS_DIR="${RUNTIME_DIR}/logs"

mkdir -p "${RUNTIME_DIR}" "${LOGS_DIR}" "${HOME}/.config/sway" "${HOME}/.config/kanso" \
         "${HOME}/.local/state/kanso" "${HOME}/.local/share/icons/hicolor/scalable/status" \
         "${HOME}/.local/share/icons/hicolor/scalable/apps"
chmod 700 "${RUNTIME_DIR}"

export XDG_RUNTIME_DIR="${RUNTIME_DIR}"
export XDG_CONFIG_HOME="${HOME}/.config"
export XDG_CACHE_HOME="${HOME}/.cache"
export XDG_DATA_HOME="${HOME}/.local/share"
export XDG_STATE_HOME="${HOME}/.local/state"
export XDG_SESSION_TYPE="wayland"
export XDG_CURRENT_DESKTOP="sway"
export GDK_BACKEND="wayland"
export GSK_RENDERER="cairo"
export GTK_A11Y="atspi"
export NO_AT_BRIDGE="0"
export GTK_USE_PORTAL="0"
export GDK_DEBUG="no-portals"
export PYTHONDONTWRITEBYTECODE="1"
export QT_QPA_PLATFORM="wayland"
export WLR_BACKENDS="headless"
export WLR_RENDERER="pixman"
export WLR_LIBINPUT_NO_DEVICES="1"
export WLR_NO_HARDWARE_CURSORS="1"
export KANSO_PACKAGED="1"

# Start a private D-Bus session bus for GTK4 / GApplication / AT-SPI2 / Kanso services.
eval "$(dbus-launch --sh-syntax)"
export DBUS_SESSION_BUS_ADDRESS

# Start AT-SPI2 accessibility bus so `kanso-ui-tree` can inspect live GTK4 widgets.
if [[ -x /usr/lib/at-spi-bus-launcher ]]; then
  /usr/lib/at-spi-bus-launcher --launch-immediately > "${RUNTIME_DIR}/atspi.log" 2>&1 &
fi

cat > "${HOME}/.config/sway/config" <<EOF
output HEADLESS-1 mode ${WIDTH}x${HEIGHT}@60Hz bg #11161b solid_color
default_border none
default_floating_border none
focus_follows_mouse yes
EOF

# Launch headless wlroots compositor (sway) in the background.
sway -c "${HOME}/.config/sway/config" > "${RUNTIME_DIR}/compositor.log" 2>&1 &
COMP_PID=$!

# Wait for Wayland display socket and Sway IPC socket (fast 25ms polling).
WD=""
SS=""
for _ in $(seq 1 400); do
  if ! kill -0 "${COMP_PID}" 2>/dev/null; then
    echo "Headless compositor exited prematurely. Log:" >&2
    cat "${RUNTIME_DIR}/compositor.log" >&2 || true
    exit 1
  fi
  if [[ -z "${WD}" ]]; then
    for sock in "${RUNTIME_DIR}"/wayland-*; do
      if [[ -S "${sock}" ]]; then
        WD="$(basename "${sock}")"
        break
      fi
    done
  fi
  if [[ -z "${SS}" ]]; then
    for sock in "${RUNTIME_DIR}"/sway-ipc.*.sock; do
      if [[ -S "${sock}" ]]; then
        SS="${sock}"
        break
      fi
    done
  fi
  if [[ -n "${WD}" && -n "${SS}" ]]; then
    break
  fi
  sleep 0.025
done

if [[ -z "${WD}" || -z "${SS}" ]]; then
  echo "Timed out waiting for headless Wayland session. Log:" >&2
  cat "${RUNTIME_DIR}/compositor.log" >&2 || true
  exit 1
fi

export WAYLAND_DISPLAY="${WD}"
export SWAYSOCK="${SS}"

cat > "${ENV_FILE}" <<EOF
export XDG_RUNTIME_DIR='${XDG_RUNTIME_DIR}'
export XDG_CONFIG_HOME='${XDG_CONFIG_HOME}'
export XDG_CACHE_HOME='${XDG_CACHE_HOME}'
export XDG_DATA_HOME='${XDG_DATA_HOME}'
export XDG_STATE_HOME='${XDG_STATE_HOME}'
export XDG_SESSION_TYPE='wayland'
export XDG_CURRENT_DESKTOP='sway'
export WAYLAND_DISPLAY='${WAYLAND_DISPLAY}'
export SWAYSOCK='${SWAYSOCK}'
export DBUS_SESSION_BUS_ADDRESS='${DBUS_SESSION_BUS_ADDRESS}'
export GDK_BACKEND='wayland'
export GSK_RENDERER='cairo'
export GTK_A11Y='atspi'
export NO_AT_BRIDGE='0'
export GTK_USE_PORTAL='0'
export GDK_DEBUG='no-portals'
export PYTHONDONTWRITEBYTECODE='1'
export QT_QPA_PLATFORM='wayland'
export KANSO_PACKAGED='1'
export KANSO_LAB_WIDTH='${WIDTH}'
export KANSO_LAB_HEIGHT='${HEIGHT}'
export KANSO_LAB_RESOLUTION='${RESOLUTION}'
EOF

date +%s > "${RUNTIME_DIR}/last_used"
touch "${RUNTIME_DIR}/ready"
wait "${COMP_PID}"
