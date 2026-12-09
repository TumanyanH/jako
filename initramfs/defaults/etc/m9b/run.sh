# SPDX-License-Identifier: GPL-2.0-only
# Run one M9b case in its own new working directory: `bash run.sh CASE`.
# The same script runs on Jako (from /etc/m9b) and, for the reference, on
# the host (from build/m9b-reference/etc/m9b); nothing it prints may
# depend on where it runs. It never removes anything: on Jako /tmp is the
# session's scratch, and xtask recreates the host's staging directory.
root=$(cd "$(dirname "$0")/../.." && pwd)
w="$root/tmp/w-$1"
mkdir -p "$w"
cd "$w" || exit 99
. "$root/etc/m9b/$1.sh"
