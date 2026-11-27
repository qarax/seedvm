# Python 3: threads contending on a lock and sleeping, the random module,
# hash randomization (the order of a set of strings), and the sqlite3
# module committing with fsync. Python seeds both from /dev/urandom, so the
# boot seed changes them.
set -eu
mkdir -p /var/lib/seedvm
python3 - <<'EOF'
import hashlib, random, sqlite3, threading, time

start = time.monotonic()
lock = threading.Lock()
log = []

def worker(n):
    for i in range(20):
        with lock:
            log.append((n, i, random.randrange(1000)))
        time.sleep(0.001 * (n + 1))

threads = [threading.Thread(target=worker, args=(n,)) for n in range(4)]
for t in threads:
    t.start()
for t in threads:
    t.join()
print("python interleaving", hashlib.sha256(repr(log).encode()).hexdigest()[:16])
print("python set order", list({"alpha", "beta", "gamma", "delta", "epsilon"}))
print("python random", random.getrandbits(64))

db = sqlite3.connect("/var/lib/seedvm/python.db")
db.execute("PRAGMA synchronous=FULL")
db.execute("CREATE TABLE IF NOT EXISTS t(k INTEGER PRIMARY KEY, v TEXT)")
for i in range(50):
    db.execute("INSERT INTO t(v) VALUES (?)", (hashlib.md5(str(random.random()).encode()).hexdigest(),))
    db.commit()
print("python rows", db.execute("SELECT count(*), max(v) FROM t").fetchone())
print("python took", round(time.monotonic() - start, 6), "virtual seconds")
EOF
