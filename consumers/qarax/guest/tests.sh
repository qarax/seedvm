#!/bin/sh
# Runs in the guest, as /qarax/tests.sh (consumers/qarax/build.sh puts it
# there): starts PostgreSQL, then runs each test binary in /qarax/tests with
# the arguments given (libtest's), one after another. Exits 0 only if every
# binary passed.
#
#   sh /qarax/tests.sh [LIBTEST ARGS...]
set -eu
. /qarax/postgres.sh

export RUST_BACKTRACE=1
status=0
for test in /qarax/tests/*; do
	echo "tests.sh: ${test##*/}"
	"$test" "$@" || status=1
done
echo "tests.sh: done, status $status"
exit $status
