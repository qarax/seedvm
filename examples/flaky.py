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

Which schedule a run gets depends on its boot seed (through addresses, hash
seeds and so the moments the threads switch); a pause comes only from a stall.
"""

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


{"counter": counter, "lease": lease}[sys.argv[1]](*map(int, sys.argv[2:]))
