# etcd (Go): a three-member cluster on loopback in one guest. Each member
# fsyncs its write-ahead log and bbolt database; the cluster elects a
# leader (Raft's randomized election timeouts draw on the Go runtime's
# randomness, from the boot seed), takes 30 writes through one member and
# serves them back from another.
set -eu
data=/var/lib/etcd
mkdir -p "$data"
cluster=m1=http://127.0.0.1:2380,m2=http://127.0.0.1:12380,m3=http://127.0.0.1:22380
pids=""
for m in 1 2 3; do
	port=$(((m - 1) * 10000))
	etcd --name "m$m" --data-dir "$data/m$m" \
		--listen-client-urls "http://127.0.0.1:$((port + 2379))" --advertise-client-urls "http://127.0.0.1:$((port + 2379))" \
		--listen-peer-urls "http://127.0.0.1:$((port + 2380))" --initial-advertise-peer-urls "http://127.0.0.1:$((port + 2380))" \
		--initial-cluster "$cluster" --initial-cluster-state new --initial-cluster-token seedvm \
		--log-level error >"$data/m$m.log" 2>&1 &
	pids="$pids $!"
done
all=http://127.0.0.1:2379,http://127.0.0.1:12379,http://127.0.0.1:22379
tries=0
until etcdctl --endpoints="$all" endpoint health >/dev/null 2>&1; do
	tries=$((tries + 1))
	if [ "$tries" -ge 200 ]; then
		cat "$data"/m*.log
		exit 1
	fi
	sleep 0.1
done
echo "etcd healthy after $tries polls"
for i in $(seq 1 30); do
	etcdctl --endpoints=http://127.0.0.1:2379 put "key$i" "value$i-$(od -An -N4 -tx4 /dev/urandom | tr -d ' ')" >/dev/null
done
echo "etcd keys read from m3: $(etcdctl --endpoints=http://127.0.0.1:22379 get --prefix key --keys-only | grep -c key)"
echo "etcd values: $(etcdctl --endpoints=http://127.0.0.1:22379 get --prefix key --print-value-only | md5sum | cut -c1-16)"
echo "etcd lease: $(etcdctl --endpoints=http://127.0.0.1:2379 lease grant 60 | cut -d' ' -f2)"
# endpoint, ID, version, storage version, DB size, DB size in use, ...,
# is leader, is learner, raft term, raft index, raft applied index, errors
etcdctl --endpoints="$all" endpoint status | awk -F', ' '{ print "etcd member " $1 " id=" $2 " leader=" $9 " raft_term=" $11 " raft_index=" $12 }'
etcdctl --endpoints="$all" endpoint status | head -1
for p in $pids; do kill "$p"; done
for p in $pids; do wait "$p" || true; done
echo "etcd stopped"
