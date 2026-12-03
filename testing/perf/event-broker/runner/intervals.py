"""Sets of integers kept as sorted, disjoint, inclusive `[lo, hi]` ranges.

A run can ack millions of seqs, so the verification compares the loadgen's ranges directly
and never expands them into values.
"""


def normalize(pairs: list[list[int]]) -> list[list[int]]:
    """Sorts `pairs` and merges the ranges that overlap or touch."""
    merged: list[list[int]] = []
    for lo, hi in sorted(pairs):
        if merged and lo <= merged[-1][1] + 1:
            merged[-1][1] = max(merged[-1][1], hi)
        else:
            merged.append([lo, hi])
    return merged


def union(a: list[list[int]], b: list[list[int]]) -> list[list[int]]:
    return normalize(a + b)


def difference(a: list[list[int]], b: list[list[int]]) -> list[list[int]]:
    """The values of `a` that are not in `b`; both must be normalized."""
    result: list[list[int]] = []
    start = 0
    for lo, hi in a:
        while start < len(b) and b[start][1] < lo:
            start += 1
        cut = start
        while cut < len(b) and b[cut][0] <= hi:
            if b[cut][0] > lo:
                result.append([lo, b[cut][0] - 1])
            lo = max(lo, b[cut][1] + 1)
            cut += 1
        if lo <= hi:
            result.append([lo, hi])
    return result


def count(a: list[list[int]]) -> int:
    return sum(hi - lo + 1 for lo, hi in a)
