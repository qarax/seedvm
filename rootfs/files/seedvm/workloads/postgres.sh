# PostgreSQL 18 with pgbench: initdb, start the server (unix socket only),
# initialize pgbench's tables and run its TPC-B-like transactions from four
# clients on two threads, every commit fsynced to the ext4 root. pgbench's
# random seed comes from /dev/urandom (--random-seed=rand), so the boot seed
# changes which accounts the transactions touch.
set -eu
bin=/usr/libexec/postgresql18
data=/var/lib/postgresql/data
socket=/run/postgresql
mkdir -p /var/lib/postgresql "$socket"
chown postgres:postgres /var/lib/postgresql "$socket"
as_postgres() {
	su -s /bin/sh postgres -c "$*"
}
as_postgres "$bin/initdb -D $data -A trust -E UTF8 --locale=C" >/dev/null
as_postgres "$bin/pg_ctl -D $data -l /var/lib/postgresql/server.log -w -o \"-c listen_addresses='' -c unix_socket_directories=$socket\" start" >/dev/null
as_postgres "$bin/pgbench -h $socket -i -s 1 -q postgres" 2>&1 | grep -v '^[0-9]* of [0-9]* tuples' || true
as_postgres "$bin/pgbench -h $socket -c 4 -j 2 -t 100 --random-seed=rand postgres" 2>&1
as_postgres "$bin/psql -h $socket -At -c \"SELECT 'postgres accounts=' || count(*) || ' total=' || sum(abalance) || ' weighted=' || sum(abalance::bigint * aid) FROM pgbench_accounts\" postgres"
as_postgres "$bin/psql -h $socket -At -c \"SELECT 'postgres history=' || count(*) || ' delta=' || sum(delta) FROM pgbench_history\" postgres"
as_postgres "$bin/pg_ctl -D $data -m fast -w stop" >/dev/null
echo "postgres server log: $(wc -l </var/lib/postgresql/server.log) lines"
