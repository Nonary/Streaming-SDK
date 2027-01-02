#!/bin/sh
# Start a real unprivileged X session on a disposable runner. The host
# must still verify logind's own display, session and runtime records.
set -eu
test "${GITHUB_ACTIONS:-}" = true
test "${RUNNER_ENVIRONMENT:-}" = github-hosted
test "$(id -u)" != 0
test "$(id -un)" = runner
sudo apt-get install -y xvfb xauth x11-utils libpam-systemd
# Launch outside the job's own session. su opens the distro PAM session
# for runner. Only runner starts Xvfb, with a private cookie and no TCP.
unit=streaming-ci-desktop
sudo systemd-run --unit="$unit" --collect --setenv=DISPLAY=:97 \
    --setenv=XDG_SESSION_TYPE=x11 --setenv=XDG_SESSION_CLASS=user \
    /usr/bin/su -s /bin/sh runner -c \
    'exec /usr/bin/xvfb-run -n 97 /bin/sh -ec "/usr/bin/xdpyinfo >/dev/null && echo X display ready && exec /usr/bin/sleep 6h"'
for attempt in $(seq 1 30); do
    if sudo journalctl -u "$unit" -o cat --no-pager | grep -qx 'X display ready'; then
        session=$(loginctl show-user runner -p Display --value)
        if test -n "$session"; then
            loginctl show-session "$session" -p User -p Type -p Active -p Class
            test "$(loginctl show-session "$session" -p Type --value)" = x11
            test "$(loginctl show-session "$session" -p Active --value)" = yes
            test "$(loginctl show-session "$session" -p User --value)" = "$(id -u)"
            exit 0
        fi
    fi
    sleep 1
done
sudo journalctl -u "$unit" --no-pager
loginctl list-sessions
exit 1
