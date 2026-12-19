#!/usr/bin/env bash
# One clean container per distribution. Keep missing packages distinct from
# action failures and finish collecting the other cells after either.
set -euo pipefail
# shellcheck source=/dev/null
. /etc/os-release
echo "$PRETTY_NAME"
export DEBIAN_FRONTEND=noninteractive
case $ID in
  ubuntu|debian)
    apt-get update -qq
    install=(apt-get install -y --no-install-recommends)
    base=(xvfb dbus-x11 at-spi2-core python3-gi python3-gi-cairo gir1.2-gtk-3.0
      x11-utils x11-xkb-utils xdotool procps fonts-dejavu-core libxres1 libxtst6
      libnss3 libgbm1 libasound2 libxss1 libcups2 libgl1-mesa-dri)
    if [[ $ID == ubuntu && $VERSION_ID == 24.04 ]]; then
      base=("${base[@]/libasound2/libasound2t64}")
    fi
    extras=(openbox xfwm4 gir1.2-gtk-4.0 python3-pyqt6 kwin-x11 mutter) ;;
  fedora)
    install=(dnf -y --setopt=install_weak_deps=False install)
    base=(xorg-x11-server-Xvfb dbus-daemon dbus-tools at-spi2-core python3-gobject
      gtk3 xdpyinfo xprop setxkbmap xdotool procps-ng dejavu-sans-fonts libXres
      libXtst nss mesa-libgbm alsa-lib cups-libs mesa-dri-drivers)
    extras=(openbox xfwm4 gtk4 python3-qt6 kwin-x11 mutter) ;;
  arch)
    pacman -Syu --noconfirm
    install=(pacman -S --needed --noconfirm)
    base=(xorg-server-xvfb dbus at-spi2-core python-gobject python-cairo gtk3 xorg-xdpyinfo
      xorg-xprop xorg-setxkbmap xdotool procps-ng ttf-dejavu libxres libxtst nss mesa alsa-lib libcups)
    extras=(openbox xfwm4 gtk4 python-pyqt6 kwin-x11 mutter) ;;
  opensuse-tumbleweed)
    install=(zypper --non-interactive install --no-recommends)
    base=(xorg-x11-server-Xvfb dbus-1 dbus-1-x11 at-spi2-core python3-gobject
      python3-gobject-cairo typelib-1_0-Gtk-3_0 xdpyinfo xprop setxkbmap xdotool
      procps dejavu-fonts libXres1 libXtst6 mozilla-nss libgbm1 libasound2 libcups2 Mesa-dri)
    extras=(openbox xfwm4 typelib-1_0-Gtk-4_0 python3-qt6 kwin6-x11 mutter) ;;
  *) exit 2 ;;
esac
"${install[@]}" "${base[@]}" > /tmp/packages || { tail -50 /tmp/packages; exit 1; }
for package in "${extras[@]}"; do
  "${install[@]}" "$package" >/tmp/packages || { echo "Unavailable: $package"; tail /tmp/packages; }
done
dbus-uuidgen --ensure
export XDG_RUNTIME_DIR=/tmp/runtime COMPUTAH_BIN="$PWD/target/release/computah" CI=true
mkdir -m 700 "$XDG_RUNTIME_DIR"
getconf GNU_LIBC_VERSION
node --version
sha256sum "$COMPUTAH_BIN"
status=0
check() {
  local name=$1
  shift
  echo "::group::$name"
  if "$@"; then echo "RESULT $name PASS"; else echo "RESULT $name FAIL"; status=1; fi
  echo "::endgroup::"
}
for wm in openbox xfwm4 kwin_x11 mutter; do
  check "$wm" timeout 130 dbus-run-session -- tests/linux-compat/session.sh "$wm"
done
check scenarios timeout 420 scripts/linux-scenarios.sh run
check trust timeout 300 scripts/linux-trust.sh --suite
check reliability timeout 300 reliability/scripts/linux-trust.sh --mode reliability --runs 1
exit "$status"
