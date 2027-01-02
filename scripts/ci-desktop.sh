#!/bin/sh
# Start a real unprivileged X session on a disposable runner. The host
# must still verify logind's own display, session and runtime records.
set -eu
test "${GITHUB_ACTIONS:-}" = true
test "${RUNNER_ENVIRONMENT:-}" = github-hosted
test "$(id -u)" != 0
test "$(id -un)" = runner
sudo apt-get install -y xvfb xauth x11-utils libpam-systemd uidmap
# Launch outside the job's own session. su opens the distro PAM session
# for runner. Only runner starts Xvfb, with a private cookie and no TCP.
unit=streaming-ci-desktop
auth=$(mktemp)
sudo systemd-run --unit="$unit" --collect --setenv=DISPLAY=:97 --setenv=CI_DISPLAY_AUTH="$auth" \
    --setenv=XDG_SESSION_TYPE=x11 --setenv=XDG_SESSION_CLASS=user \
    /usr/bin/su -s /bin/sh runner -c \
    'exec /usr/bin/xvfb-run -n 97 -f "$CI_DISPLAY_AUTH" /usr/bin/sleep 6h'
for attempt in $(seq 1 30); do
    if XAUTHORITY="$auth" /usr/bin/xdpyinfo -display :97 >/dev/null 2>&1; then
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
loginctl show-user runner -p Display -p Sessions -p State
for id in $(loginctl show-user runner -p Sessions --value); do
    loginctl show-session "$id" -p User -p Display -p Type -p Active -p Class
done
exit 1
