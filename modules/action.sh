#!/system/bin/sh
#
# Copyright (C) 2026 Zexshia
#
# This program is free software: you can redistribute it and/or modify
# it under the terms of the GNU General Public License as published by
# the Free Software Foundation, version 3.
#
# This program is distributed in the hope that it will be useful,
# but WITHOUT ANY WARRANTY; without even the implied warranty of
# MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
# GNU General Public License for more details.
#
# You should have received a copy of the GNU General Public License
# along with this program.  If not, see <https://www.gnu.org/licenses/>.
#

readonly MODDIR="${0%/*}"
BIN="$MODDIR/system/bin/AstralOpt"
if [ ! -x "$BIN" ]; then
    BIN="$(command -v AstralOpt 2>/dev/null || true)"
fi

if [ -z "$BIN" ] || [ ! -x "$BIN" ]; then
    echo "! AstralOpt binary not found"
    exit 1
fi

echo "- Restarting AstralOpt daemon..."
"$BIN" --restart

# Give the detached restart helper a moment to stop the old daemon and start the new one.
tries=0
while [ "$tries" -lt 15 ]; do
    sleep 1
    if "$BIN" --status >/dev/null 2>&1; then
        break
    fi
    tries=$((tries + 1))
done

"$BIN" --status
