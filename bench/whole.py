"""Times whole jobs in fresh processes: whole.py ROUNDS FILE..."""
import os
import statistics
import subprocess
import sys

BENCH = os.path.join(os.path.dirname(os.path.abspath(__file__)), "target/release/bench")
JOBS = os.environ.get("JOBS", """
simdjson-dom-new/serial simdjson-dom-new/parallel simdjson-dom-par/parallel
glider-1/serial glider-10/parallel glider-10-par/parallel glider-file-par
""").split()


def run(job, path):
    r, w = os.pipe()
    pid = os.posix_spawn(BENCH, [BENCH, "--whole", job, path], os.environ,
                         file_actions=[(os.POSIX_SPAWN_DUP2, w, 1)])
    os.close(w)
    out = os.fdopen(r).read().split()
    _, code, usage = os.wait4(pid, 0)
    assert code == 0, (job, code)
    peak = usage.ru_maxrss / (1e9 if sys.platform == "darwin" else 1e6)
    cpu = usage.ru_utime + usage.ru_stime
    return [float(out[0]) * 1e3, float(out[1]) * 1e3, cpu * 1e3, peak], tuple(out[2:])


for path in sys.argv[2:]:
    size = os.path.getsize(path)
    subprocess.run(["cat", path], stdout=subprocess.DEVNULL)
    times, sums = {job: [] for job in JOBS}, set()
    for i in range(int(sys.argv[1])):
        i %= len(JOBS)
        for job in JOBS[i:] + JOBS[:i]:
            result, digest = run(job, path)
            times[job].append(result)
            sums.add(digest)
    print(f"\n{os.path.basename(path)}, {size / 1e9:.2f} GB, checksums agree: {len(sums) == 1}")
    print(f"{'':27}{'to tree ms':>11}{'whole job (min-max)':>25}{'GB/s':>7}{'cpu ms':>8}{'peak GB':>9}")
    for job in JOBS:
        columns = list(zip(*times[job]))
        tree, whole, cpu, _ = map(statistics.median, columns)
        spread = f"{whole:.0f} ({min(columns[1]):.0f}-{max(columns[1]):.0f})"
        print(f"{job:27}{tree:11.0f}{spread:>25}{size / whole / 1e6:7.2f}{cpu:8.0f}{max(columns[3]):9.2f}")
