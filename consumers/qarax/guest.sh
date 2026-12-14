#!/bin/sh
# Runs in the guest, as /qarax/guest.sh (consumers/qarax/build.sh puts it
# there): starts PostgreSQL on 127.0.0.1:5432 with the role and database
# qarax's configuration/base.yaml names, then runs each test binary in
# /qarax/tests with the arguments given (libtest's), one after another.
# Exits 0 only if every binary passed.
#
#   sh /qarax/guest.sh [LIBTEST ARGS...]
set -eu
bin=/usr/libexec/postgresql18
data=/var/lib/postgresql/data
mkdir -p /var/lib/postgresql /run/postgresql
chown postgres:postgres /var/lib/postgresql /run/postgresql
as_postgres() { su -s /bin/sh postgres -c "$1"; }
as_postgres "$bin/initdb -D $data -A trust -E UTF8 --locale=C" >/dev/null
as_postgres "$bin/pg_ctl -D $data -l /var/lib/postgresql/server.log -w \
	-o '-c listen_addresses=127.0.0.1 -c unix_socket_directories=/run/postgresql' start" >/dev/null
as_postgres "$bin/psql -h /run/postgresql -q -c \"CREATE ROLE qarax LOGIN SUPERUSER PASSWORD 'qarax'\" postgres"
as_postgres "$bin/psql -h /run/postgresql -q -c 'CREATE DATABASE qarax OWNER qarax' postgres"

export RUST_BACKTRACE=1
status=0
for test in /qarax/tests/*; do
	echo "guest.sh: ${test##*/}"
	"$test" "$@" || status=1
done
echo "guest.sh: done, status $status"
exit $status
