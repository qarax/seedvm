# SQLite: 300 transactions, each moving money between two random accounts
# and logging it, with the write-ahead log fsynced at every commit.
# The SQL random() draws on /dev/urandom, so the boot seed changes which
# accounts move; the total never changes.
set -eu
dir=/var/lib/seedvm
mkdir -p "$dir"
db=$dir/bank.db
sqlite3 -batch -list -noheader "$db" <<'EOF'
PRAGMA journal_mode=WAL;
CREATE TABLE accounts(id INTEGER PRIMARY KEY, balance INTEGER NOT NULL);
CREATE TABLE transfers(id INTEGER PRIMARY KEY, src INTEGER, dst INTEGER, amount INTEGER);
WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000)
INSERT INTO accounts SELECT i, 1000 FROM n;
EOF
{
	echo "PRAGMA synchronous=FULL;"
	i=0
	while [ "$i" -lt 300 ]; do
		echo "BEGIN;"
		echo "INSERT INTO transfers(src, dst, amount) VALUES (abs(random()) % 1000 + 1, abs(random()) % 1000 + 1, abs(random()) % 50 + 1);"
		echo "UPDATE accounts SET balance = balance - (SELECT amount FROM transfers ORDER BY id DESC LIMIT 1) WHERE id = (SELECT src FROM transfers ORDER BY id DESC LIMIT 1);"
		echo "UPDATE accounts SET balance = balance + (SELECT amount FROM transfers ORDER BY id DESC LIMIT 1) WHERE id = (SELECT dst FROM transfers ORDER BY id DESC LIMIT 1);"
		echo "COMMIT;"
		i=$((i + 1))
	done
} | sqlite3 -batch -list -noheader "$db"
sqlite3 -batch -list -noheader "$db" <<'EOF'
SELECT 'sqlite transfers=' || count(*) || ' moved=' || sum(amount) FROM transfers;
SELECT 'sqlite accounts=' || count(*) || ' total=' || sum(balance) || ' weighted=' || sum(balance * id) FROM accounts;
SELECT 'sqlite integrity=' || integrity_check FROM pragma_integrity_check;
PRAGMA wal_checkpoint(TRUNCATE);
EOF
