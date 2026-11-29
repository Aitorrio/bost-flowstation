#!/usr/bin/env bash
# Allowlisted privileged helper for the FlowStation / bost-flowstation Setup wizard.
# Invoked only as: sudo -n /usr/local/sbin/bost-setup-helper.sh <action> [args]
# Never accept free-form shell from the dashboard.
set -euo pipefail

ACTION="${1:-}"
shift || true

SERVICE_UNIT="${BOST_SERVICE_UNIT:-bluestation-bs.service}"
SRC_ROOT="${BOST_SRC:-/opt/bost-flowstation}"
# Official SXceiver software tree (SoapySX lives in sxxcvr/SoapySX).
SOAPY_SX_GIT="${BOST_SOAPY_SX_GIT:-https://github.com/tejeez/sxxcvr.git}"
SOAPY_SX_DIR="${BOST_SOAPY_SX_DIR:-/opt/sxxcvr}"
# µCell BB: SoapyMuCell + device-tree overlay (not the SXceiver module).
MUCELL_GIT="${BOST_MUCELL_GIT:-https://github.com/Jankyneering/mu-cell-bb-drivers.git}"
MUCELL_DIR="${BOST_MUCELL_DIR:-/opt/mu-cell-bb-drivers}"
# ADALM-Pluto / Pluto+: SoapyPlutoSDR with timestamped streaming (pgreenland fork).
PLUTO_GIT="${BOST_PLUTO_GIT:-https://github.com/pgreenland/SoapyPlutoSDR.git}"
PLUTO_BRANCH="${BOST_PLUTO_BRANCH:-sdr_gadget_timestamping}"
PLUTO_DIR="${BOST_PLUTO_DIR:-/opt/SoapyPlutoSDR}"

log() { echo "[bost-setup-helper] $*"; }

die() { echo "[bost-setup-helper] ERROR: $*" >&2; exit 1; }

require_root() {
  if [[ "$(id -u)" -ne 0 ]]; then
    die "must run as root (via sudoers drop-in)"
  fi
}

ensure_soapysdr_util() {
  if command -v SoapySDRUtil >/dev/null 2>&1 || [[ -x /usr/bin/SoapySDRUtil || -x /usr/local/bin/SoapySDRUtil ]]; then
    return 0
  fi
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq
  apt-get install -y soapysdr-tools \
    || apt-get install -y soapysdr0.8-tools \
    || apt-get install -y soapysdr0.7-tools \
    || die "could not install soapysdr-tools (SoapySDRUtil missing)"
}

run_soapysdr_util() {
  if command -v SoapySDRUtil >/dev/null 2>&1; then
    command SoapySDRUtil "$@"
  elif [[ -x /usr/bin/SoapySDRUtil ]]; then
    /usr/bin/SoapySDRUtil "$@"
  else
    /usr/local/bin/SoapySDRUtil "$@"
  fi
}

soapy_factory_present() {
  local driver="$1" module="$2" info module_count
  # Query the active ABI's search paths and registered factories without
  # opening the radio. A filename on disk is not proof of a loaded factory.
  info="$(run_soapysdr_util --info 2>&1)" || die "could not inspect SoapySDR modules: $info"
  module_count="$(grep -cE "^Module found: .*/${module}\.so([[:space:]]|$)" <<< "$info" || true)"
  if (( module_count > 1 )); then
    grep -E "^Module found: .*/${module}\.so([[:space:]]|$)" <<< "$info" >&2
    die "multiple SoapySDR modules for driver=$driver in the active search paths"
  fi
  if sed -n 's/^Available factories\.\.\. //p' <<< "$info" \
      | grep -E "(^|,[[:space:]]*)${driver}([[:space:]]*,|[[:space:]]*$)" >/dev/null; then
    return 0
  fi
  if (( module_count == 1 )); then
    printf '%s\n' "$info" >&2
    die "$module was found but did not register driver=$driver; check ABI and library dependencies"
  fi
  return 1
}

# Resolve a directory that contains SoapySX/CMakeLists.txt (or is SoapySX itself).
resolve_soapysx_src() {
  local root="$1"
  if [[ -f "$root/SoapySX/CMakeLists.txt" ]]; then
    echo "$root/SoapySX"
    return 0
  fi
  if [[ -f "$root/CMakeLists.txt" ]]; then
    echo "$root"
    return 0
  fi
  return 1
}

install_driver_lime() {
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq
  # Package names vary across Debian/RPi OS releases.
  local pkgs=()
  for p in soapysdr-module-lms7 soapysdr0.8-module-lms7 soapysdr0.7-module-lms7 limesuite; do
    if apt-cache show "$p" >/dev/null 2>&1; then
      pkgs+=("$p")
    fi
  done
  if [[ ${#pkgs[@]} -eq 0 ]]; then
    die "no LimeSDR Soapy packages found in apt"
  fi
  apt-get install -y "${pkgs[@]}"
  log "LimeSDR modules installed: ${pkgs[*]}"
  SoapySDRUtil --info 2>/dev/null | head -n 20 || true
}

install_driver_uhd() {
  # Ettus USRP B200/B210 through UHD: driver module, firmware/FPGA images, and the open
  # replacement FPGA image for the common Kintex-7 (XC7K325T) "B210" clones, which refuse
  # Ettus's image ("fx3 is in state 5"). Pass the board serial to pin the clone image to it.
  local serial="${1:-}"
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq
  local pkgs=()
  for p in uhd-host soapysdr0.8-module-uhd soapysdr-module-uhd; do
    if apt-cache show "$p" >/dev/null 2>&1; then
      pkgs+=("$p")
    fi
  done
  if [[ ${#pkgs[@]} -eq 0 ]]; then
    die "no UHD Soapy packages found in apt"
  fi
  apt-get install -y "${pkgs[@]}"
  uhd_images_downloader -t b2xx >/dev/null 2>&1 || uhd_images_downloader -t b2xx
  if [[ ! -d /usr/share/uhd/images ]]; then
    local d
    d="$(ls -d /usr/share/uhd/*/images 2>/dev/null | head -n1 || true)"
    [[ -n "$d" ]] && ln -s "$d" /usr/share/uhd/images
  fi
  curl -fsSL -o /usr/share/uhd/images/b210_k7.bin \
    https://raw.githubusercontent.com/kingjamez/B210_XC7K325T_Improvements/main/release/b210_k7.bin || true
  if [[ -n "$serial" ]]; then
    mkdir -p /etc/uhd
    printf '[serial=%s]\nfpga=/usr/share/uhd/images/b210_k7.bin\n' "$serial" > /etc/uhd/uhd.conf
    log "UHD: clone FPGA image pinned to serial $serial in /etc/uhd/uhd.conf"
  fi
  log "UHD modules installed: ${pkgs[*]}"
  SoapySDRUtil --find="driver=uhd" 2>/dev/null | head -n 20 || true
}

sx_module_present() {
  soapy_factory_present sx libSXSupport
}

install_driver_sx() {
  # Official flow from https://sxceiver.com/doc/getting-started and tejeez/sxxcvr.
  # If the module is already installed, succeed quickly — do NOT --probe while
  # bluestation-bs holds the GPIO (that looks like a failure in the wizard).
  ensure_soapysdr_util
  if sx_module_present; then
    log "SXceiver Soapy module already installed"
    run_soapysdr_util --find=driver=sx 2>/dev/null | head -n 20 || true
    echo "OK: driver=sx ready (skip rebuild; device may be busy if RF is online)"
    return 0
  fi

  local candidates=(
    "$SOAPY_SX_DIR"
    /home/bts/sxxcvr
    /opt/sxxcvr
    /usr/local/src/sxxcvr
    /usr/local/src/SoapySX
  )
  local tree=""
  for d in "${candidates[@]}"; do
    if [[ -d "$d" ]] && resolve_soapysx_src "$d" >/dev/null; then
      tree="$d"
      break
    fi
  done

  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq
  apt-get install -y --no-install-recommends \
    git make g++ cmake \
    libsoapysdr-dev libasound2-dev soapysdr-tools python3-soapysdr \
    || apt-get install -y git make g++ cmake libsoapysdr-dev libasound2-dev soapysdr-tools

  # Optional on some boards / Debian releases.
  apt-get install -y libgpiod-dev 2>/dev/null || true

  if [[ -z "$tree" ]]; then
    log "Cloning SXceiver software from $SOAPY_SX_GIT → $SOAPY_SX_DIR"
    mkdir -p "$(dirname "$SOAPY_SX_DIR")"
    rm -rf "$SOAPY_SX_DIR"
    git clone --depth 1 "$SOAPY_SX_GIT" "$SOAPY_SX_DIR"
    tree="$SOAPY_SX_DIR"
  else
    log "Using existing SXceiver tree at $tree"
    if [[ -d "$tree/.git" ]]; then
      git -C "$tree" pull --ff-only || true
    fi
  fi

  local src
  src="$(resolve_soapysx_src "$tree")" || die "SoapySX/CMakeLists.txt not found under $tree"

  log "Building SoapySX in $src"
  cmake -S "$src" -B "$src/build" -DCMAKE_BUILD_TYPE=Release
  cmake --build "$src/build" -j"$(nproc)"
  cmake --install "$src/build"
  ldconfig || true

  sx_module_present || die "SoapySX built but the sx factory was not found"

  log "SXceiver driver install finished"
  # --find is enough for the wizard; --probe fails if bluestation-bs already owns GPIO.
  run_soapysdr_util --find=driver=sx 2>/dev/null | head -n 40 || true
  echo "OK: driver=sx installed"
}

mucell_overlay_present() {
  [[ -f /boot/firmware/overlays/mu-cell-bb_raspberrypi.dtbo || -f /boot/overlays/mu-cell-bb_raspberrypi.dtbo ]]
}

mucell_module_present() {
  soapy_factory_present mucell libMuCellSupport
}

mucell_hat_present() {
  local product_file=/proc/device-tree/hat/product
  # The two HATs share the SX1255 product ID. The EEPROM product name
  # identifies the µCell BB, while the driver advertises it even without a HAT.
  [[ -r "$product_file" ]] && [[ "$(tr -d '\000' < "$product_file")" == "µCell-BB" ]]
}

install_driver_mucell() {
  ensure_soapysdr_util
  local module_loaded=false
  if mucell_module_present; then
    module_loaded=true
  fi
  # Already built, and the Pi has loaded the HAT overlay: nothing to do.
  # Do not --probe while bluestation-bs may hold the radio.
  if "$module_loaded" && mucell_overlay_present && mucell_hat_present; then
    echo "PHASE install"
    log "µCell driver and overlay already loaded"
    echo "OK: driver=mucell ready"
    return 0
  fi
  # Files are in place but the overlay is only read at boot.
  if "$module_loaded" && mucell_overlay_present; then
    echo "PHASE install"
    log "µCell driver installed; the Pi still has to reboot"
    echo "NEED_REBOOT"
    echo "OK: driver=mucell installed"
    return 0
  fi

  echo "PHASE deps"
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq
  apt-get install -y --no-install-recommends \
    git make g++ cmake device-tree-compiler \
    libsoapysdr-dev soapysdr-tools libasound2-dev python3-soapysdr \
    libssl-dev clang llvm-dev libclang-dev \
    || apt-get install -y git make g++ cmake device-tree-compiler \
      libsoapysdr-dev soapysdr-tools libasound2-dev libssl-dev

  echo "PHASE clone"
  if [[ ! -d "$MUCELL_DIR/.git" ]]; then
    log "Cloning µCell drivers from $MUCELL_GIT → $MUCELL_DIR"
    mkdir -p "$(dirname "$MUCELL_DIR")"
    rm -rf "$MUCELL_DIR"
    git clone --depth 1 "$MUCELL_GIT" "$MUCELL_DIR"
  else
    log "Using existing µCell tree at $MUCELL_DIR"
    git -C "$MUCELL_DIR" pull --ff-only || true
  fi
  [[ -d "$MUCELL_DIR/SoapyMuCell" && -d "$MUCELL_DIR/raspberry-pi-drivers/mu-cell-bb-dts" ]] \
    || die "µCell tree is missing SoapyMuCell or the device-tree overlay"

  echo "PHASE overlay"
  log "Building µCell device-tree overlay"
  make -C "$MUCELL_DIR/raspberry-pi-drivers/mu-cell-bb-dts" overlay
  make -C "$MUCELL_DIR/raspberry-pi-drivers/mu-cell-bb-dts" install
  mucell_overlay_present || die "overlay build finished but mu-cell-bb_raspberrypi.dtbo was not installed"

  if ! "$module_loaded"; then
    echo "PHASE build"
    log "Building SoapyMuCell"
    cmake -S "$MUCELL_DIR/SoapyMuCell" -B "$MUCELL_DIR/SoapyMuCell/build" -DCMAKE_BUILD_TYPE=Release
    cmake --build "$MUCELL_DIR/SoapyMuCell/build" -j"$(nproc)"
    echo "PHASE install"
    cmake --install "$MUCELL_DIR/SoapyMuCell/build"
    ldconfig || true
    mucell_module_present || die "SoapyMuCell built but the mucell factory was not found"
  fi

  # The overlay is read only at boot. https://github.com/Jankyneering/mu-cell
  echo "NEED_REBOOT"
  log "µCell driver installed; reboot the Pi before the board can be opened"
  echo "OK: driver=mucell installed"
}

pluto_module_present() {
  local mod
  shopt -s nullglob
  local found=1
  for mod in \
    /usr/local/lib/SoapySDR/modules*/libPlutoSDRSupport.so \
    /usr/local/lib/*/SoapySDR/modules*/libPlutoSDRSupport.so \
    /usr/lib/*/SoapySDR/modules*/libPlutoSDRSupport.so \
    /usr/lib/SoapySDR/modules*/libPlutoSDRSupport.so; do
    if [[ -f "$mod" ]]; then
      found=0
      break
    fi
  done
  shopt -u nullglob
  [[ "$found" -eq 0 ]] && return 0
  SoapySDRUtil --info 2>/dev/null | grep -qiE 'factories.*\bplutosdr\b' && return 0
  return 1
}

install_driver_pluto() {
  # Already built (installer or an earlier wizard run): nothing to do. An update of the
  # FlowStation leaves the module alone.
  if pluto_module_present; then
    log "Pluto SoapySDR module already installed"
    SoapySDRUtil --find="driver=plutosdr" 2>/dev/null | head -n 20 || true
    echo "OK: driver=plutosdr ready"
    return 0
  fi

  echo "PHASE deps"
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq
  apt-get install -y --no-install-recommends \
    git make g++ cmake pkg-config \
    libsoapysdr-dev soapysdr-tools libiio-dev libad9361-dev libusb-1.0-0-dev \
    || die "could not install the Pluto build dependencies (libiio-dev, libad9361-dev, libusb-1.0-0-dev)"

  echo "PHASE clone"
  if [[ -d "$PLUTO_DIR/.git" ]]; then
    log "Updating SoapyPlutoSDR in $PLUTO_DIR ($PLUTO_BRANCH)"
    git -C "$PLUTO_DIR" fetch --depth 1 origin "$PLUTO_BRANCH"
    git -C "$PLUTO_DIR" checkout -f -B "$PLUTO_BRANCH" FETCH_HEAD
  else
    log "Cloning SoapyPlutoSDR from $PLUTO_GIT ($PLUTO_BRANCH) → $PLUTO_DIR"
    mkdir -p "$(dirname "$PLUTO_DIR")"
    rm -rf "$PLUTO_DIR"
    git clone --depth 1 -b "$PLUTO_BRANCH" "$PLUTO_GIT" "$PLUTO_DIR"
  fi

  echo "PHASE build"
  cmake -S "$PLUTO_DIR" -B "$PLUTO_DIR/build" -DCMAKE_BUILD_TYPE=Release
  cmake --build "$PLUTO_DIR/build" -j"$(nproc)"
  echo "PHASE install"
  cmake --install "$PLUTO_DIR/build"
  ldconfig || true
  pluto_module_present || die "SoapyPlutoSDR built but the plutosdr factory was not found"

  log "Pluto driver installed"
  SoapySDRUtil --find="driver=plutosdr" 2>/dev/null | head -n 20 || true
  echo "OK: driver=plutosdr installed"
}

enable_service() {
  # Idempotent: never restart a live station just to flip the enable bit.
  # (`enable --now` can disrupt an already-running unit mid-wizard.)
  systemctl enable "$SERVICE_UNIT"
  local enabled active
  enabled="$(systemctl is-enabled "$SERVICE_UNIT" 2>/dev/null || true)"
  active="$(systemctl is-active "$SERVICE_UNIT" 2>/dev/null || true)"
  echo "enabled=${enabled}"
  echo "active=${active}"
  if [[ "$enabled" != "enabled" ]]; then
    die "unit $SERVICE_UNIT is not enabled (got: ${enabled:-unknown})"
  fi
  log "autostart OK for $SERVICE_UNIT (enabled=${enabled}, active=${active})"
}

restart_service() {
  systemctl restart "$SERVICE_UNIT"
  log "restarted $SERVICE_UNIT"
}

require_root

case "$ACTION" in
  install-driver)
    driver="${1:-}"
    case "$driver" in
      sx) install_driver_sx ;;
      lime) install_driver_lime ;;
      mucell) install_driver_mucell ;;
      uhd) install_driver_uhd "${2:-}" ;;
      pluto) install_driver_pluto ;;
      *) die "unknown driver '$driver' (sx|lime|mucell|uhd|pluto)" ;;
    esac
    ;;
  enable-service)
    enable_service
    ;;
  restart-service)
    restart_service
    ;;
  *)
    die "unknown action '$ACTION' (install-driver|enable-service|restart-service)"
    ;;
esac
