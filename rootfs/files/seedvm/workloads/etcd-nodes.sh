# etcd (Go) as a cluster of three nodes (seedvm run --nodes 3): a member in
# each node, and their client outside the nodes, where no partition comes
# between it and a member. With --partitions the members lose each other
# again and again while 30 writes go in, each asked of a member until it
# says the write is made. Every one of them must then be there, read back
# through each of the three.
set -eu
data=/var/lib/etcd
mkdir -p "$data"
cluster=m1=http://10.0.0.1:2380,m2=http://10.0.0.2:2380,m3=http://10.0.0.3:2380
pids=""
for m in 1 2 3; do
	/run/seedvm/node "$m" etcd --name "m$m" --data-dir "$data/m$m" \
		--listen-client-urls "http://10.0.0.$m:2379" --advertise-client-urls "http://10.0.0.$m:2379" \
		--listen-peer-urls "http://10.0.0.$m:2380" --initial-advertise-peer-urls "http://10.0.0.$m:2380" \
		--initial-cluster "$cluster" --initial-cluster-state new --initial-cluster-token seedvm \
		--log-level error >"$data/m$m.log" 2>&1 &
	pids="$pids $!"
done
# ask M ARGS...: etcdctl ARGS of member M, again until it does it. A member
# that cannot reach another does not.
tries=0
ask() {
	member=$1
	shift
	until etcdctl --endpoints="http://10.0.0.$member:2379" --command-timeout=1s "$@" 2>/dev/null; do
		tries=$((tries + 1))
		if [ "$tries" -ge 500 ]; then
			cat "$data"/m*.log
			exit 1
		fi
	done
}
ask 1 endpoint health >/dev/null
echo "etcd-nodes healthy after $tries tries"
for i in $(seq 1 30); do
	value="value$i-$(od -An -N4 -tx4 /dev/urandom | tr -d ' ')"
	ask $((i % 3 + 1)) put "key$i" "$value" >/dev/null
	echo "key$i $value" >>"$data/written"
done
echo "etcd-nodes writes made: $(wc -l <"$data/written"), after $tries tries in all"
sort "$data/written" >"$data/expected"
for m in 1 2 3; do
	ask "$m" get --prefix key | paste -d' ' - - | sort >"$data/read"
	if ! cmp -s "$data/expected" "$data/read"; then
		echo "etcd-nodes: m$m does not have what was written"
		diff "$data/expected" "$data/read" || true
		exit 1
	fi
done
echo "etcd-nodes values, the same from each member: $(md5sum <"$data/expected" | cut -c1-16)"
# endpoint, ID, version, storage version, DB size, DB size in use, ...,
# is leader, is learner, raft term, raft index, raft applied index, errors
for m in 1 2 3; do
	etcdctl --endpoints="http://10.0.0.$m:2379" endpoint status | awk -F', ' '{ print "etcd-nodes member " $1 " id=" $2 " leader=" $9 " raft_term=" $11 }'
done
for p in $pids; do kill "$p"; done
for p in $pids; do wait "$p" || true; done
echo "etcd-nodes stopped"
