# qarax under seedvm

`consumers/` holds harnesses that run another project's tests under seedvm,
so that a test that fails only now and then fails under particular seeds, and
under those every time. The first is for qarax, a control plane in Rust on
PostgreSQL that runs VMs on its nodes with Cloud Hypervisor:

    consumers/qarax/build.sh ../qarax             # its tests and its programs, built there, over the root image -> out/qarax/qarax.ext4
    consumers/qarax/explore.sh 1..24 3            # the whole suite once per seed, three runs at a time
    consumers/qarax/explore-cluster.sh 1..100 3   # a control plane and two nodes, once per seed

`build.sh` builds the checkout's tests, `qarax-server` and `qarax-node` as
static musl binaries and puts them over the root image with the tools they run
(`consumers/qarax/packages`, pinned in its lock by
`python3 -I rootfs/resolve.py consumers/qarax`), the files in
`consumers/qarax/guest/`, and the checkout's own files, at the checkout's
path: the tests find files by the paths they were built at. So the checkout
cannot be under /tmp or /run, which the guest mounts afresh. In the guest,
`tests.sh` starts PostgreSQL and runs each test binary, four tests at a time,
so the seed decides how they interleave. `explore.sh` reports each test that
failed and the seeds it failed under, and how to rerun one. It skips the tests
`consumers/qarax/skip` lists, each for something the guest does not have.

`cluster.sh` starts the control plane and two nodes, on 127.0.0.1 and
127.0.0.2, and runs `scenario.py`, which registers the nodes through the API
and takes four VMs at once through their lives: created, started, paused and
resumed, snapshotted, stopped and started again, two of them migrated to the
other node, and deleted. It checks each step against both the API and the VMM
on the node, and at the end that nothing is left: no VM, VMM, socket or
snapshot. The nodes run `fake-cloud-hypervisor` in place of Cloud Hypervisor,
which needs KVM, and the guest has none: a Python program that serves the
same API on the same socket, with the VM states, events, snapshot files and
migration stream qarax-node uses, and no guest. `explore-cluster.sh` reports
each way the scenario failed, with the seeds it failed that way under.
