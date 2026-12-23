#!/bin/sh
# Each desktop gets its own D-Bus and display. The Python fixtures create disposable profiles.
set -eu
binary=${1:?usage: desktop-linux.sh EXECUTABLE}
tests=$(CDPATH='' cd -- "$(dirname "$0")/../crates/robotou/tests" && pwd)
unset DISPLAY WAYLAND_DISPLAY WAYLAND_SOCKET SWAYSOCK ROBOTOU_DISPLAY
# Keep GTK clipboard probes local to the test display.
export GIO_USE_VFS=local NO_AT_BRIDGE=1
/usr/bin/python3 -B "$tests/desktop_parity.py" "$binary"
dbus-run-session -- xvfb-run -a -s "-screen 0 1360x820x24 -nolisten tcp" \
    /usr/bin/python3 -B "$tests/capture.py"
for test in linux_wry desktop_capture desktop_workspace desktop_git desktop_preview desktop_review desktop_sql desktop_otp desktop_personal desktop_menus desktop_ime desktop_tray desktop_lifecycle; do
    dbus-run-session -- xvfb-run -a -s "-screen 0 1360x820x24 -nolisten tcp" \
        /usr/bin/python3 -B "$tests/$test.py" "$binary"
done
if [ -n "${ROBOTOU_MAIL_FIXTURE:-}" ]; then
    dbus-run-session -- xvfb-run -a -s "-screen 0 1360x820x24 -nolisten tcp" \
        /usr/bin/python3 -B "$tests/desktop_mail.py" "$binary" "$ROBOTOU_MAIL_FIXTURE"
fi
for test in desktop_clipboard_wayland desktop_calendar_wayland; do
    dbus-run-session -- /usr/bin/python3 -B "$tests/$test.py" "$binary"
done
