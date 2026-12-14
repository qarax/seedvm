#!/usr/bin/python3
"""Runs in the guest, from cluster.sh, against qarax's control plane on
127.0.0.1:8000 and its two nodes, whose Cloud Hypervisor is
fake-cloud-hypervisor.

It registers the nodes as hosts and adds a local storage pool for snapshots,
then takes VMS VMs at once through their lifecycle: create, start, pause,
resume, snapshot, stop, start, a live migration to the other host for some,
force stop, delete (snapshot first). After each step it checks that the API
reports what the step did, and that the VMMs agree: the VM's VMM, on its
host's node, in the state the API's status means, and no VMM for it on the
other node. Once every VM is deleted, nothing may be left of them: no files
but logs in the nodes' runtime directories, none in the snapshot pool, and no
VMM processes. A failed migration is reported and the VM checked where it
was; any other failure stops that VM's lifecycle. Exits 1 if anything failed,
after a "FAILED" line for each failure.
"""

import http.client
import json
import os
import socket
import sys
import threading
import time
import urllib.error
import urllib.request
from typing import Any

API = "http://127.0.0.1:8000/v1"
# Name, address (the one its certificate names), gRPC port, runtime directory:
# as cluster.sh starts them.
NODES = [
    ("node1", "127.0.0.1", 50051, "/var/lib/qarax/node1/vms"),
    ("node2", "127.0.0.2", 50052, "/var/lib/qarax/node2/vms"),
]
SNAPSHOT_POOL = "/var/lib/qarax/snapshots"
VMS = 4
# How many of them migrate.
MIGRATING = 2
MIB = 1024 * 1024
# Seconds (of the guest's time) a step may take.
STEP_TIMEOUT = 90
STARTUP_TIMEOUT = 300

# The states of the VM's VMM each API status allows: the fake reports
# Created, Running or Paused, "no VM" when it serves none, and None stands for
# no VMM at all (or only the socket of one that exited).
VMM_STATES = {
    "created": {None},
    "running": {"Running"},
    "paused": {"Paused"},
    "shutdown": {None, "Created"},
}


class Failed(Exception):
    pass


class NotYet(Exception):
    """Raised by a check wait_until retries, saying why it is not done yet."""


def request(method, path, body=None) -> tuple[int, Any]:
    """The HTTP status of an API request and its decoded body: JSON, a
    plain-text id, or None for an empty one."""
    data = None if body is None else json.dumps(body).encode()
    headers = {"Content-Type": "application/json"} if data is not None else {}
    req = urllib.request.Request(API + path, data=data, method=method, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=STEP_TIMEOUT) as response:
            status, text = response.status, response.read().decode()
    except urllib.error.HTTPError as e:
        status, text = e.code, e.read().decode()
    if not text:
        return status, None
    try:
        return status, json.loads(text)
    except json.JSONDecodeError:
        return status, text


def call(method, path, body=None, expect=(200,)) -> Any:
    """The decoded body of an API request that must answer one of expect."""
    status, reply = request(method, path, body)
    if status not in expect:
        raise Failed(f"{method} {path}: HTTP {status}: {reply}")
    return reply


def wait_until(what, check, timeout=STEP_TIMEOUT):
    """check()'s first true value, trying again while it is false or raises
    NotYet."""
    deadline = time.monotonic() + timeout
    last = None
    while True:
        try:
            result = check()
            if result:
                return result
        except NotYet as e:
            last = e
        if time.monotonic() > deadline:
            raise Failed(f"{what}: not after {timeout}s" + (f" ({last})" if last else ""))
        time.sleep(0.5)


def retrying(method, path, expect=(200,)):
    """A check for wait_until that makes the request until it answers one of
    expect: for a service still starting."""

    def check():
        try:
            return call(method, path, expect=expect) or True
        except (Failed, OSError) as e:
            raise NotYet(e) from None

    return check


class UnixConnection(http.client.HTTPConnection):
    def __init__(self, path):
        super().__init__("localhost", timeout=10)
        self.socket_path = path

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(10)
        self.sock.connect(self.socket_path)


def vmm_state(runtime_dir, vm_id):
    """What the VMM for vm_id in runtime_dir reports: its VM's state, "no VM",
    or None when there is no VMM."""
    connection = UnixConnection(f"{runtime_dir}/{vm_id}.sock")
    try:
        connection.request("GET", "/api/v1/vm.info")
        response = connection.getresponse()
        body = response.read().decode()
    except (FileNotFoundError, ConnectionRefusedError):
        return None
    finally:
        connection.close()
    if response.status != 200:
        return "no VM"
    return json.loads(body)["state"]


def log(message):
    print(f"scenario.py: {message}", flush=True)


class Cluster:
    def __init__(self):
        self.hosts = {}  # host id -> (name, runtime directory)
        # What went wrong without leaving a VM's state unknown: the scenario
        # goes on after those.
        self.failures = []

    def register(self):
        for name, address, port, runtime_dir in NODES:
            host_id = call(
                "POST",
                "/hosts",
                {"name": name, "address": address, "port": port, "host_user": "root"},
                expect=(201,),
            )
            wait_until(f"init of {name}", retrying("POST", f"/hosts/{host_id}/init"), STARTUP_TIMEOUT)
            self.hosts[host_id] = (name, runtime_dir)
        pool = call(
            "POST",
            "/storage-pools",
            {"name": "snapshots", "pool_type": "local", "config": {"path": SNAPSHOT_POOL}},
            expect=(201,),
        )
        for host_id in self.hosts:
            call("POST", f"/storage-pools/{pool}/hosts", {"host_id": host_id}, expect=(204,))
        log(f"hosts {', '.join(f'{n} {i}' for i, (n, _) in self.hosts.items())} up")

    def check(self, vm_id, status):
        """The VM, which the API must report as status, with VMMs that agree."""
        vm = call("GET", f"/vms/{vm_id}")
        if vm["status"] != status:
            raise Failed(f"VM {vm_id} is {vm['status']}, not {status}")
        for host_id, (name, runtime_dir) in self.hosts.items():
            state = vmm_state(runtime_dir, vm_id)
            allowed = VMM_STATES[status] if host_id == vm["host_id"] else {None}
            if state not in allowed:
                where = "its host" if host_id == vm["host_id"] else "the other host"
                raise Failed(f"VM {vm_id} is {status} on host {vm['host_id']}, and its VMM on {name} ({where}) reports {state}")
        return vm

    def wait_for_job(self, job_id):
        def done():
            job = call("GET", f"/jobs/{job_id}")
            if job["status"] == "failed":
                raise Failed(f"job {job_id} failed: {job.get('error')}")
            return job["status"] == "completed"

        wait_until(f"job {job_id} to complete", done)

    def act(self, method, path, body=None, expect=(200, 202, 204)):
        """An API request, then a wait for the job it started, if it did."""
        reply = call(method, path, body, expect=expect)
        if isinstance(reply, dict) and "job_id" in reply:
            self.wait_for_job(reply["job_id"])
        return reply

    def lifecycle(self, n, migrate):
        vm_id = call(
            "POST",
            "/vms",
            {"name": f"vm{n}", "hypervisor": "cloud_hv", "boot_vcpus": 1, "max_vcpus": 1, "memory_size": 128 * MIB},
            expect=(201,),
        )
        if isinstance(vm_id, dict):
            vm_id = vm_id["vm_id"]
        say = lambda step: log(f"vm{n} {vm_id}: {step}")
        self.check(vm_id, "created")
        vm_path = f"/vms/{vm_id}"
        self.act("POST", f"{vm_path}/start")
        wait_until(f"VM {vm_id} running", lambda: call("GET", vm_path)["status"] == "running")
        self.check(vm_id, "running")
        say("started")
        self.act("POST", f"{vm_path}/pause")
        self.check(vm_id, "paused")
        self.act("POST", f"{vm_path}/resume")
        self.check(vm_id, "running")
        say("paused and resumed")
        snapshot = call("POST", f"/vms/{vm_id}/snapshots", {}, expect=(201,))
        if snapshot["status"] != "ready":
            raise Failed(f"snapshot of VM {vm_id} is {snapshot['status']}, not ready")
        self.check(vm_id, "running")
        say(f"snapshot {snapshot['id']}")
        self.act("POST", f"{vm_path}/stop")
        self.check(vm_id, "shutdown")
        self.act("POST", f"{vm_path}/start")
        wait_until(f"VM {vm_id} running", lambda: call("GET", vm_path)["status"] == "running")
        vm = self.check(vm_id, "running")
        say("stopped and started")
        if migrate:
            source = vm["host_id"]
            [target] = [h for h in self.hosts if h != source]
            try:
                self.act("POST", f"{vm_path}/migrate", {"target_host_id": target}, expect=(202,))
                landed = target
            except Failed as e:
                # Reported, and the rest goes on: the VM must still run where
                # it was.
                self.failures.append(f"vm{n}: migration: {e}")
                landed = source
            vm = self.check(vm_id, "running")
            if vm["host_id"] != landed:
                raise Failed(f"VM {vm_id} is on host {vm['host_id']} after its migration from {source} to {target}, not {landed}")
            say(f"{'migrated' if landed == target else 'still'} on {self.hosts[landed][0]}")
        self.act("POST", f"{vm_path}/force-stop")
        self.check(vm_id, "shutdown")
        self.act("DELETE", f"{vm_path}/snapshots/{snapshot['id']}")
        self.act("DELETE", vm_path)
        call("GET", vm_path, expect=(404,))
        say("deleted")

    def nothing_left(self):
        vms = call("GET", "/vms")["items"]
        if vms:
            raise Failed(f"VMs left after deleting them all: {[v['id'] for v in vms]}")
        for _, (name, runtime_dir) in self.hosts.items():
            # The node keeps each VMM's log after deleting its VM.
            left = sorted(f for f in os.listdir(runtime_dir) if not f.endswith(".log"))
            if left:
                raise Failed(f"{name} has files left in {runtime_dir}: {left}")
        left = sorted(os.listdir(SNAPSHOT_POOL))
        if left:
            raise Failed(f"the snapshot pool has files left: {left}")
        for pid in filter(str.isdigit, os.listdir("/proc")):
            try:
                with open(f"/proc/{pid}/cmdline", "rb") as f:
                    args = f.read().decode().split("\0")
            except OSError:
                continue
            # python3 /qarax/fake-cloud-hypervisor --api-socket ...
            if "--api-socket" in args and any(a.endswith("/fake-cloud-hypervisor") for a in args):
                raise Failed(f"a VMM is left: {pid} {' '.join(args)}")


def main():
    cluster = Cluster()
    wait_until("the control plane to answer", retrying("GET", "/hosts"), STARTUP_TIMEOUT)
    cluster.register()
    stopped = []

    def run(n):
        try:
            cluster.lifecycle(n, migrate=n < MIGRATING)
        except Exception as e:
            stopped.append(f"vm{n}: {e}")

    workers = [threading.Thread(target=run, args=(n,)) for n in range(VMS)]
    for worker in workers:
        worker.start()
    for worker in workers:
        worker.join()
    # Whether anything is left is only a question once every VM went the
    # whole way.
    if not stopped:
        try:
            cluster.nothing_left()
        except Failed as e:
            stopped.append(str(e))
    for failure in cluster.failures + stopped:
        log(f"FAILED {failure}")
    if cluster.failures or stopped:
        return 1
    log("passed")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Failed as e:
        log(f"FAILED {e}")
        sys.exit(1)
