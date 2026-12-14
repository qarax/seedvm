#!/bin/sh
# Runs in the guest, as /qarax/cluster.sh (consumers/qarax/build.sh puts it
# there): starts PostgreSQL, qarax's control plane, and two qarax-nodes whose
# Cloud Hypervisor is fake-cloud-hypervisor, then runs scenario.py against
# them. Exits with the scenario's status; when it failed, it first prints the
# logs of the control plane, the nodes and their VMMs.
#
# The nodes share the guest's network stack: one listens on port 50051 and
# is registered as 127.0.0.1, the other on 50052 as 127.0.0.2, each with a
# certificate for its address from the checkout's scripts/gen-node-tls.sh.
#
#   sh /qarax/cluster.sh
set -eu
. /qarax/postgres.sh

export RUST_BACKTRACE=1
tls=/etc/qarax/tls
sh /qarax/checkout/scripts/gen-node-tls.sh $tls 127.0.0.1 127.0.0.2 >/dev/null
logs=/var/log/qarax
mkdir -p $logs
# The scheduler keeps 10 GiB of a host's disk free by default; the guest's
# whole disk is 4 GiB, and the VMs here write nothing to it.
NODE_TLS_DIR=$tls/control-plane SCHEDULING_DISK_HEADROOM_BYTES=0 \
	/qarax/bin/qarax-server >$logs/control-plane.log 2>&1 &
for n in 1 2; do
	state=/var/lib/qarax/node$n
	/qarax/bin/qarax-node --port 5005$n --nbd-port 1080$n --tls-dir $tls/nodes/127.0.0.$n \
		--runtime-dir $state/vms --overlaybd-cache-dir $state/overlaybd --erofs-image-dir $state/erofs \
		--cloud-hypervisor-binary /qarax/fake-cloud-hypervisor >$logs/node$n.log 2>&1 &
done

status=0
python3 /qarax/scenario.py || status=$?
if [ $status -ne 0 ]; then
	for log in $logs/*.log /var/lib/qarax/node*/vms/*.log; do
		[ -e "$log" ] || continue
		echo "cluster.sh: $log"
		cat "$log"
	done
fi
echo "cluster.sh: done, status $status"
exit $status
