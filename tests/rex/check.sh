#!/bin/sh
set -eu

bin=${1:?usage: sh tests/rex/check.sh /path/to/rexipe}
case "$bin" in
	/*) ;;
	*) bin=$PWD/$bin ;;
esac
if [ ! -x "$bin" ]; then
	echo "rexipe executable not found: $bin" >&2
	exit 1
fi
if ! command -v rex >/dev/null 2>&1; then
	echo 'Rex compatibility checks require rex on PATH' >&2
	exit 1
fi

here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
rex version
sh "$here/examples.sh" "$bin"
sh "$here/../lua/runtime.sh" "$bin" rex
python3 -u "$here/manager_block.py" "$bin"
python3 -u "$here/runtime_status.py" "$bin"
