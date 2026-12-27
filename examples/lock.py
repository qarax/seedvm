"""A lock that a partition of the network breaks, for seedvm run --nodes 3
--partitions (docs/finding-bugs.md, "Partitioning the network").
In a guest, the command can carry it: python3 -c "$(cat examples/lock.py)" hopeful

    lock.py hopeful    A worker that has the lock works until it is done.
    lock.py careful    It gives the work up when it has not been told for a
                       while that the lock is still its own.

A server on node 1 lends the lock for 50 ms at a time. Workers on nodes 2 and
3 each add to one counter several times: with the lock, a worker reads the
counter, works for longer than the lock is lent for, asking to keep it as it
goes, and writes the counter back one higher. (The counter is a file all of
them see: nodes share everything but the network. It stands for whatever a
lock guards.)

A worker the network cuts off from the server is not answered, and the server
lends the lock to the other one. The hopeful worker goes on, and writes over
what the other added: it says how many additions are lost and exits 1.
"""

import itertools
import os
import signal
import socket
import sys
import time

COUNTER = "/tmp/counter"
ADDITIONS = 8  # by each worker
LENT, MARGIN = 0.05, 0.02
STEP, STEPS = 0.01, 12  # the work of one addition
PATIENCE = 0.01  # how long a worker waits for an answer
numbers = itertools.count()


def address(node):
    return (f"10.0.0.{node}", 7000)


def socket_of(node):
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.bind(address(node))
    return sock


def serve():
    sock = socket_of(1)
    holder, until = None, 0.0
    while True:
        request, worker = sock.recvfrom(64)
        now = time.monotonic()
        if request == b"unlock":
            if worker == holder:
                until = now
        elif worker == holder or now >= until:
            holder, until = worker, now + LENT
            sock.sendto(request, worker)  # yes; a worker that hears nothing asks again


def ask(sock):
    """Asks for the lock, or to keep it. When it asked, if the answer is yes."""
    request = b"lock %d" % next(numbers)
    asked = time.monotonic()
    sock.sendto(request, address(1))
    try:
        while sock.recv(64) != request:  # an answer that came too late for its request
            pass
    except TimeoutError:
        return None
    return asked


def add(sock, careful):
    while (mine := ask(sock)) is None:
        pass
    counter = os.open(COUNTER, os.O_RDWR)
    seen = int.from_bytes(os.pread(counter, 8, 0))
    for _ in range(STEPS):
        time.sleep(STEP)
        mine = ask(sock) or mine
        if careful and time.monotonic() > mine + LENT - MARGIN:
            os.close(counter)
            return False  # the lock may be the other's by now
    os.pwrite(counter, (seen + 1).to_bytes(8), 0)
    os.close(counter)
    sock.sendto(b"unlock", address(1))
    return True


def work(node, careful):
    sock = socket_of(node)
    sock.settimeout(PATIENCE)
    for _ in range(ADDITIONS):
        while not add(sock, careful):
            pass
        time.sleep(2 * PATIENCE)  # the other's turn


def start(node, run, *args):
    """A process in a node's network namespace."""
    pid = os.fork()
    if pid == 0:
        os.setns(os.open(f"/run/netns/node{node}", os.O_RDONLY), os.CLONE_NEWNET)
        run(*args)
        os._exit(0)
    return pid


def main(mode):
    careful = {"hopeful": False, "careful": True}[mode]
    with open(COUNTER, "wb") as counter:
        counter.write((0).to_bytes(8))
    server = start(1, serve)
    workers = [start(node, work, node, careful) for node in (2, 3)]
    if any(os.waitpid(worker, 0)[1] for worker in workers):
        sys.exit("a worker failed")
    os.kill(server, signal.SIGKILL)
    with open(COUNTER, "rb") as counter:
        total = int.from_bytes(counter.read())
    if total != 2 * ADDITIONS:
        print(f"lost {2 * ADDITIONS - total} of {2 * ADDITIONS} additions")
        sys.exit(1)
    print(f"all {2 * ADDITIONS} additions")


main(*sys.argv[1:])
