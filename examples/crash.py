"""A program that keeps its state in a file, and the check of what a power cut
leaves of it (seedvm powercut; README, "Cutting the power").

    crash.py inplace    writes each state over the last one, then fsyncs it
    crash.py early      writes it to a new file renamed over the old, and does
                        not wait for either to be on the disk
    crash.py rename     the same, and waits for both
    crash.py check      fails unless the state is whole and no older than the
                        last one the program said was saved (standard input)

Only rename keeps its promise.
"""

import os
import sys

DIR = "/var/lib/crash"
STATE = DIR + "/state"
BLOCK = 4096
BLOCKS = 3


def contents(n):
    return (b"%d\n" % n * BLOCK)[:BLOCK] * BLOCKS


def sync(path):
    fd = os.open(path, os.O_RDONLY)
    os.fsync(fd)
    os.close(fd)


def write(path, n, flags):
    fd = os.open(path, os.O_WRONLY | flags, 0o644)
    os.write(fd, contents(n))
    return fd


def inplace(n):
    fd = write(STATE, n, 0)
    os.fsync(fd)
    os.close(fd)


def early(n):
    os.close(write(STATE + ".new", n, os.O_CREAT | os.O_TRUNC))
    os.rename(STATE + ".new", STATE)


def rename(n):
    fd = write(STATE + ".new", n, os.O_CREAT | os.O_TRUNC)
    os.fsync(fd)
    os.close(fd)
    os.rename(STATE + ".new", STATE)
    sync(DIR)


def run(save):
    os.mkdir(DIR)
    os.close(write(STATE, 0, os.O_CREAT))
    os.sync()
    print("saved 0", flush=True)
    for n in range(1, 31):
        save(n)
        print("saved", n, flush=True)


def check():
    saved = [int(line.split()[1]) for line in sys.stdin]
    if not saved:
        return
    with open(STATE, "rb") as f:
        state = f.read()
    blocks = [state[i : i + BLOCK].split(b"\n")[0].decode() for i in range(0, len(state), BLOCK)]
    if len(state) != BLOCK * BLOCKS or len(set(blocks)) != 1:
        sys.exit(f"torn: {len(state)} bytes, blocks of states {blocks}, after saved {saved[-1]}")
    if int(blocks[0]) < saved[-1]:
        sys.exit(f"lost: state {blocks[0]}, after saved {saved[-1]}")
    print(f"state {blocks[0]}, after saved {saved[-1]}")


if sys.argv[1] == "check":
    check()
else:
    run({"inplace": inplace, "early": early, "rename": rename}[sys.argv[1]])
