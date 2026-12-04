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

if [ -f /data/adb/modules/AstralOpt/disable ]; then
  cat /data/adb/modules/AstralOpt/module.prop.orig > /data/adb/modules/AstralOpt/module.prop
  rm /data/adb/service.d/.astral_cleanup.sh
fi
