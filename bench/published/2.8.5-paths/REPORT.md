# The baseline of 2.8.5 for `paths.mjs`

Medians of 5 runs on the machine in [machine.txt](machine.txt); ± is half the spread between the runs.
"Again" is a second set of 5 runs right after, to show how far the figures move on their own.

| Scenario | Unit | Baseline | Again |
|---|---|--:|--:|
| update one field of a wide record (1 client) | req/s | 488 ±2% | 528 (1.08×) |
| update one field of a wide record (1 client), p99 | ms | 3.1 ±13% | 2.9 (0.94×) |
| create without a hook | req/s | 4,934 ±10% | 5,089 (1.03×) |
| create without a hook, p99 | ms | 10.9 ±10% | 10.9 (1.00×) |
| create with a hook | req/s | 2,917 ±8% | 2,961 (1.02×) |
| create with a hook, p99 | ms | 17.1 ±4% | 17.0 (0.99×) |
| list 30, expand three relations | req/s | 2,665 ±8% | 2,628 (0.99×) |
| list 30, expand three relations, p99 | ms | 23.2 ±6% | 23.9 (1.03×) |
| list 30 with an enrich hook | req/s | 197 ±8% | 208 (1.06×) |
| list 30 with an enrich hook, p99 | ms | 216 ±15% | 194 (0.90×) |
| delete a record 100 others refer to | ms | 6.9 ±16% | 7.0 (1.01×) |
| 30 thumbnails, made | ms | 337 ±5% | 333 (0.99×) |
| 30 thumbnails, served again | ms | 13.3 ±11% | 11.7 (0.88×) |
| automation over 1,000 rows | s | 5.9 ±5% | 5.5 (0.94×) |

This virtual machine doesn't show a difference of a few percent: a median can move by 10% between
two sets of runs of the same binary. To judge a change, run 2.8.5 and the change one after the other
and repeat both.
