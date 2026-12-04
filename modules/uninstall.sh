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

rm -rf /data/adb/.config/AstralOpt
manager_paths="/data/adb/ap/bin /data/adb/ksu/bin"
for dir in $manager_paths; do
	[ -d "$dir" ] && {
		for bin in AstralOpt; do
			rm "$dir/$bin"
		done
	}
done
