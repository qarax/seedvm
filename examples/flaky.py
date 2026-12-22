"""Deliberately flaky, for seedvm explore (README, scripts/workloads.sh).
In a guest, the command can carry it: python3 -c "$(cat examples/flaky.py)" lease

    python3 flaky.py counter [EVERY]
                               Two threads add to one counter without a lock
                               (once every EVERY additions, 15 by default).
                               Under some schedules, additions are lost: it
                               says how many and exits 1.
    python3 flaky.py lease     A worker must renew a 50 ms lease while it works.
                               A pause longer than that (a stall) lets the
                               lease expire: it says so and exits 1.
    python3 flaky.py shared    Two processes add to one counter in shared
                               memory without a lock, and read the clock after
                               each addition. Additions are lost only if the
                               kernel preempts a process in the middle of one:
                               it says how many and exits 1.
    python3 flaky.py narrow    The same race, but the addition is quick, and
                               nearly all of the time goes to other work. No
                               seed is likely to preempt a process in the
                               middle of one; a pause fault can.

Which schedule a run gets depends on its boot seed (through addresses, hash
seeds and so the moments the threads switch, and through the timers that fire
at a seeded point); the lease's pause comes only from a stall, which stops the
whole guest, and the narrow race's from a pause, which stops one thread.
"""

import mmap
import os
import sys
import threading
import time


def counter(every=15):
    sys.setswitchinterval(0.0002)
    n = 200_000
    total = 0

    def step():
        pass

    def add():
        nonlocal total
        for i in range(n):
            if i % every == 0:
                seen = total
                step()  # a call: the interpreter may switch threads here
                total = seen + 1
            else:
                total += 1

    threads = [threading.Thread(target=add) for _ in range(2)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    if total != 2 * n:
        print(f"lost {2 * n - total} of {2 * n} additions")
        sys.exit(1)
    print(f"all {2 * n} additions")


def lease():
    lease_s, work_s = 0.05, 0.4
    renewed = time.monotonic()
    end = renewed + work_s
    while renewed < end:
        sum(range(20_000))  # a few milliseconds of work
        now = time.monotonic()
        if now - renewed > lease_s:
            print(f"the lease expired: {1000 * (now - renewed):.0f} ms since it was renewed")
            sys.exit(1)
        renewed = now
    print("the lease held")


def shared():
    race(4_000, inside=200, outside=0)


def narrow():
    race(500, inside=0, outside=4_000)


def race(n, inside, outside):
    """Two processes make n additions each, with so many turns of an empty
    loop in the middle of each one, and so many between two."""
    total = memoryview(mmap.mmap(-1, 8)).cast("q")

    def add():
        for _ in range(n):
            seen = total[0]
            for _ in range(inside):
                pass
            total[0] = seen + 1
            for _ in range(outside):
                pass
            time.monotonic()

    child = os.fork()
    add()
    if child == 0:
        os._exit(0)
    os.waitpid(child, 0)
    if total[0] != 2 * n:
        print(f"lost {2 * n - total[0]} of {2 * n} additions")
        sys.exit(1)
    print(f"all {2 * n} additions")


{"counter": counter, "lease": lease, "shared": shared, "narrow": narrow}[sys.argv[1]](*map(int, sys.argv[2:]))
