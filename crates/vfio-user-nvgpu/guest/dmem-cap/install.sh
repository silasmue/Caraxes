#!/bin/bash
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
# Install leandro-dmem-cap in a guest (llm/research/dmem-cap-2026-09-29.md): the script, the
# user@.service drop-in (root half), the user unit, enabled for every user (user half), Sunshine
# in session.slice and the settings file (kept if present). With --remove, take all of it out
# again (the settings file stays). Run as root inside the guest: sudo ./install.sh [--remove]
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
LIBEXEC=/usr/local/libexec/leandro
DROPIN=/etc/systemd/system/user@.service.d/leandro-dmem.conf
UNIT=/etc/systemd/user/leandro-dmem-cap.service
SUNSHINE=/etc/systemd/user/app-dev.lizardbyte.app.Sunshine.service.d/leandro-session-slice.conf
CONF=/etc/leandro/dmem-cap.conf
(( EUID == 0 )) || { echo "run as root: sudo $0 $*" >&2; exit 1; }

user_managers() {  # "UID NAME" of each running user manager
    local d uid
    for d in /sys/fs/cgroup/user.slice/user-*.slice/user@*.service; do
        [[ -d $d ]] || continue
        uid=${d##*/user@}; uid=${uid%.service}
        printf '%s %s\n' "$uid" "$(id -nu "$uid" 2>/dev/null || echo "$uid")"
    done
}

if [[ ${1:-} == --remove ]]; then
    while read -r uid name; do
        systemctl --user --machine="$name@" stop leandro-dmem-cap.service 2>/dev/null || true
    done < <(user_managers)
    systemctl --global disable leandro-dmem-cap.service 2>/dev/null || true
    rm -f "$UNIT" "$DROPIN" "$SUNSHINE" "$LIBEXEC/leandro-dmem-cap"
    rmdir --ignore-fail-on-non-empty "$(dirname "$DROPIN")" "$(dirname "$SUNSHINE")" "$LIBEXEC" 2>/dev/null || true
    systemctl daemon-reload
    while read -r uid name; do
        systemctl --user --machine="$name@" daemon-reload 2>/dev/null || true
    done < <(user_managers)
    # dmem stays enabled in cgroup.subtree_control until the next boot; it limits nothing.
    echo "removed; $CONF kept"
    exit 0
fi

install -D -m 0755 "$here/leandro-dmem-cap" "$LIBEXEC/leandro-dmem-cap"
install -D -m 0644 "$here/leandro-dmem-delegate.conf" "$DROPIN"
install -D -m 0644 "$here/leandro-dmem-cap.service" "$UNIT"
install -D -m 0644 "$here/sunshine-session-slice.conf" "$SUNSHINE"
[[ -e $CONF ]] || install -D -m 0644 "$here/dmem-cap.conf" "$CONF"
systemctl daemon-reload
systemctl --global enable leandro-dmem-cap.service
# User managers that already run: the root half now, then let them see the new units. The
# user half starts with the next graphical session (or: systemctl --user start leandro-dmem-cap).
while read -r uid name; do
    "$LIBEXEC/leandro-dmem-cap" delegate "$uid"
    systemctl --user --machine="$name@" daemon-reload 2>/dev/null || true
done < <(user_managers)
echo "installed: $LIBEXEC/leandro-dmem-cap, $DROPIN, $UNIT (enabled globally), $SUNSHINE, $CONF"
"$LIBEXEC/leandro-dmem-cap" status | head -n 3 || true
