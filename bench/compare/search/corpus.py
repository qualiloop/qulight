"""Recreate the short-trace IDs, input and timestamps used in the December 19 AWS run."""
import sys
from pathlib import Path

ABC = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"
MASK = (1 << 64) - 1
DAY0 = 20776


def generate(count, out, checks):
    x = 4212121
    for day in range(30):
        first, last = count * day // 30, count * (day + 1) // 30
        for j in range(first, last):
            x ^= (x << 13) & MASK
            x ^= x >> 7
            x ^= (x << 17) & MASK
            tid = f"{x:016x}{j+1:016x}"
            code = bytearray()
            for _ in range(24):
                x ^= (x << 13) & MASK
                x ^= x >> 7
                x ^= (x << 17) & MASK
                code.append(ABC[x % 62])
            code = code.decode()
            start = (DAY0 + day) * 86400000 + (j - first) * 200
            if j == (first + last) // 2:
                print(tid, code[9:17], file=checks, flush=True)
            action = 'error' if j % 5 == 0 else 'response'
            prompt = f"Please check the {action} for request {code} in the latest batch of customer orders. Summarize the outcome."
            print(tid, start, prompt, file=out, sep='\t')


if __name__ == '__main__':
    count = int(sys.argv[1]) if len(sys.argv) > 1 else 10_000_000
    with Path('corpus.tsv').open('w', encoding='ascii', newline='') as out, Path('expected.txt').open('w') as checks:
        generate(count, out, checks)
