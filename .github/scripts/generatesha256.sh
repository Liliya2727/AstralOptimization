#!/bin/env bash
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

set -e

if [ -z "$1" ]; then
  echo "Usage: $0 <directory>"
  exit 1
fi

generate_checksum() {
  local file="$1"
  local hash
  hash=$(sha256sum "$file" | awk '{print $1}')
  printf "%s" "$hash" > "${file}.sha256"
  echo "Generated checksum for: $file"
}

find "$1" -type f ! -name "*.sha256" | while IFS= read -r file; do
  generate_checksum "$file"
done
