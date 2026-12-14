# Sourced by the guest's scripts, tests.sh and cluster.sh: starts PostgreSQL on
# 127.0.0.1:5432 with the role and the database qarax's configuration/base.yaml
# names.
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
