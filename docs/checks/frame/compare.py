"""Read five rows per block from each resident frame_check executable."""
import json
from pathlib import Path
from statistics import median
import subprocess
import sys


def main(before, after):
    samples = [[], []]
    with subprocess.Popen([before], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as a, \
            subprocess.Popen([after], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as b:
        for i in range(-8, 400):
            for j in (i % 2, 1 - i % 2):
                proc = (a, b)[j]
                proc.stdin.write("run\n")
                proc.stdin.flush()
                for _ in range(5):
                    row = list(map(int, proc.stdout.readline().split()))
                    if len(row) != 3 or min(row) <= 0:
                        raise ValueError("invalid frame timings")
                    if i >= 0:
                        samples[j].append(row)
        for proc in (a, b):
            proc.stdin.close()
            if proc.wait():
                raise RuntimeError("frame_check failed")
    Path("frame-samples.json").write_text(json.dumps(samples) + "\n")
    failed = False
    for k, name in enumerate(("Q1", "Q2", "Q5")):
        old, new = [median(row[k] for row in group) for group in samples]
        print(name, old, new, f"{new/old-1:+.2%}")
        failed |= new > old * 1.03
    return int(failed)


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:]))
