set -euo pipefail
test=$1; shift
export DISPLAY=:99 GDK_BACKEND=x11 NO_AT_BRIDGE=0 GTK_MODULES=gail:atk-bridge XDG_RUNTIME_DIR=/tmp/run LIBGL_ALWAYS_SOFTWARE=1
export WEBKIT_DISABLE_COMPOSITING_MODE=1 WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS=1
unset WAYLAND_DISPLAY
mkdir -pm 700 "$XDG_RUNTIME_DIR"
if [ "${SERVER:-xvfb}" = xorg ]; then # the real Xorg server, drawing to memory
  printf '%s\n' 'Section "Device"' 'Identifier "d"' 'Driver "dummy"' 'VideoRam 64000' EndSection \
    'Section "Monitor"' 'Identifier "m"' 'HorizSync 5-1000' 'VertRefresh 5-200' EndSection \
    'Section "Screen"' 'Identifier "s"' 'Device "d"' 'Monitor "m"' 'DefaultDepth 24' 'SubSection "Display"' 'Depth 24' \
    'Modes "1440x900"' 'Virtual 1440 900' EndSubSection EndSection >/tmp/xorg.conf
  /usr/lib/xorg/Xorg :99 -config /tmp/xorg.conf -logfile /tmp/xorg.log -noreset -ac -nolisten tcp >/tmp/x.log 2>&1 &
else
  Xvfb :99 -screen 0 1440x900x24 -ac +extension Composite +extension RANDR >/tmp/x.log 2>&1 &
fi
for _ in $(seq 50); do xdpyinfo >/dev/null 2>&1 && break; sleep .1; done
xdpyinfo >/dev/null || { cat /tmp/x.log /tmp/xorg.log 2>/dev/null | tail -30; exit 1; }
case ${WM:-openbox} in
  gnome-shell)
    # A private bus for Shell services. Dismiss the startup overview before any app opens.
    DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address)
    export DBUS_SYSTEM_BUS_ADDRESS
    gsettings set org.gnome.shell welcome-dialog-last-shown-version 48.0
    gnome-shell --x11 --sm-disable >/tmp/wm.log 2>&1 & ;;
  mutter) mutter --x11 --sm-disable >/tmp/wm.log 2>&1 & ;;
  *) ${WM:-openbox} >/tmp/wm.log 2>&1 & ;;
esac
wm_pid=$!
/usr/libexec/at-spi-bus-launcher --launch-immediately >/tmp/atspi.log 2>&1 &
if [[ $test != drag.py ]]; then sleep .5; exec python3 "/test/$test" "$@"; fi
# An absent window manager would exercise a different, also permitted, driver path.
for _ in $(seq 100); do
  check=$(xprop -root _NET_SUPPORTING_WM_CHECK | awk '{print $NF}')
  if [[ $check == 0x* ]] && xprop -id "$check" _NET_WM_NAME | grep -q ' = "'; then break; fi
  sleep .1
done
name=$(xprop -id "$check" _NET_WM_NAME)
echo "$name"
kill -0 "$wm_pid" && [[ $name == *' = "'* ]] || { cat /tmp/wm.log; exit 1; }
if [[ ${WM:-} == gnome-shell ]]; then sleep 2; xdotool key Escape; fi
sleep .5
python3 "/test/$test" "$@"
kill -0 "$wm_pid" && [[ $(xprop -id "$check" _NET_WM_NAME) == "$name" ]] || { cat /tmp/wm.log; exit 1; }
