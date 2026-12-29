# The baseline of 2.8.5 for `paths.mjs`

Medians of 5 runs on the machine in [machine.txt](machine.txt); ± is half the spread between the runs.
The baseline is in [paths.json](paths.json). "Again" is a second set of 5 runs right after
([paths-again.json](paths-again.json)), to show how far the figures move on their own.

| Scenario | Unit | Baseline | Again |
|---|---|--:|--:|
| update one field of a wide record (1 client) | req/s | 521 ±9% | 472 (0.91×) |
| update one field of a wide record (1 client), p99 | ms | 2.9 ±9% | 3.1 (1.07×) |
| create without a hook | req/s | 4,884 ±13% | 4,988 (1.02×) |
| create without a hook, p99 | ms | 11.2 ±17% | 10.5 (0.94×) |
| create with a hook | req/s | 2,923 ±11% | 2,964 (1.01×) |
| create with a hook, p99 | ms | 17.5 ±19% | 16.8 (0.96×) |
| list 30, expand three relations | req/s | 2,554 ±6% | 2,567 (1.00×) |
| list 30, expand three relations, p99 | ms | 24.5 ±6% | 23.8 (0.97×) |
| list 30 with an enrich hook | req/s | 227 ±5% | 257 (1.13×) |
| list 30 with an enrich hook, p99 | ms | 179 ±10% | 159 (0.89×) |
| delete a record 100 others refer to | ms | 7.1 ±10% | 7.0 (0.98×) |
| 30 thumbnails, made | ms | 329 ±2% | 327 (0.99×) |
| 30 thumbnails, served again | ms | 12.4 ±26% | 16.0 (1.29×) |
| automation over 1,000 rows | s | 5.7 ±2% | 5.7 (1.00×) |

This virtual machine doesn't show a difference of a few percent. Between these two sets of runs of
the same binary, most medians moved by under 10%, the list with an enrich hook by 13%, and serving
thumbnails again (about 12 ms) by 29%. To judge a change, run 2.8.5 and the change one after the
other and repeat both.

The create rates also fall from round to round within a run (5,818 to 4,586 a second without a
hook), so compare runs with the same number of rounds.
