# Copyright 2026 The gVisor Authors.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     https://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

"""Summarizes raw.csv (round,shim,metric,value) into a Markdown table.

For each metric: n, median, p10, p90 per shim; and the change of the last
shim against each earlier one (normally go, then rust-base, then rust) as a
ratio of medians with a bootstrap 95% confidence interval. An interval that
contains 1.00x means no difference was shown.

Usage: python3 -I stats.py raw.csv > summary.md
"""

import csv
import random
import statistics
import sys
from collections import OrderedDict, defaultdict

UNITS = {"_ms": "ms", "_kb": "KiB"}


def pct(xs, p):
    xs = sorted(xs)
    if not xs:
        return float("nan")
    k = (len(xs) - 1) * p
    lo, hi = int(k), min(int(k) + 1, len(xs) - 1)
    return xs[lo] + (xs[hi] - xs[lo]) * (k - lo)


def boot_ratio(a, b, iters=5000, seed=1):
    rnd = random.Random(seed)
    rs = []
    for _ in range(iters):
        ma = statistics.median(rnd.choices(a, k=len(a)))
        mb = statistics.median(rnd.choices(b, k=len(b)))
        if ma:
            rs.append(mb / ma)
    return pct(rs, 0.025), pct(rs, 0.975)


def main():
    data = defaultdict(lambda: defaultdict(list))
    shims = OrderedDict()
    with open(sys.argv[1]) as f:
        for row in csv.DictReader(f):
            if row["value"] in ("", "None"):
                continue
            shims[row["shim"]] = True
            data[row["metric"]][row["shim"]].append(float(row["value"]))
    shims = list(shims)
    hdr = ["metric"] + ["%s median (p10-p90), n" % s for s in shims]
    pairs = [(base, shims[-1]) for base in shims[:-1]]
    hdr += ["%s vs %s (95%% CI)" % (b, a) for a, b in pairs]
    print("| " + " | ".join(hdr) + " |")
    print("|" + "---|" * len(hdr))
    for metric in data:
        unit = next((u for k, u in UNITS.items() if metric.endswith(k)), "")
        cells = [metric + (" (%s)" % unit if unit else "")]
        for s in shims:
            xs = data[metric].get(s, [])
            if xs:
                cells.append("%.1f (%.1f-%.1f), %d" % (statistics.median(xs), pct(xs, 0.1), pct(xs, 0.9), len(xs)))
            else:
                cells.append("-")
        for sa, sb in pairs:
            a, b = data[metric].get(sa, []), data[metric].get(sb, [])
            if len(a) >= 3 and len(b) >= 3 and statistics.median(a):
                lo, hi = boot_ratio(a, b)
                cells.append("%.2fx (%.2f-%.2f)" % (statistics.median(b) / statistics.median(a), lo, hi))
            else:
                cells.append("-")
        print("| " + " | ".join(cells) + " |")


if __name__ == "__main__":
    main()
