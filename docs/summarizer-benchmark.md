# Summarizer benchmark: old vs new (round 9)

Synthetic data only. Old = commit 090bb63 (same summarizer as 02c576f, built in release). New = this tree.
Script: `docs/summarizer-bench.py` (paths inside it point at the QA folder; adjust before reuse).

## Method

- Data: `gen-fixture --set-scale 1`: 1,174 messages, which plan to 45 day + 13 week + 6 month = 64 jobs.
- No GPU: both binaries talk to the same mock Ollama with a latency model (estimates for `qwen3.5:4b` on an 8 GB card):
  150 ms fixed per request, prefill 12 chars/ms (~3,000 tok/s), decode 14 ms/token (~70 tok/s), 2 parallel slots
  (OLLAMA_NUM_PARALLEL=2) with each request 30% slower while both are busy.
- Every reply costs a fixed 350 output tokens, so old Markdown replies and new JSON replies decode equally long.
- Fresh database per run, same import, `summarize` in the foreground until no jobs are left. Time = wall time of that command.
- Caveat: a mock measures scheduling, call counts and concurrency, not model quality or real token speed. Treat absolute seconds as illustrative.

## Results

| run | config | model calls | time | vs old default |
|---|---|---|---|---|
| old, shipped defaults | concurrency 1, delay 3000 ms | 64 | 524.5 s | 1.0x |
| old, delay 0 | concurrency 1, delay 0 | 64 | 332.4 s | 1.6x |
| new, concurrency 1 | delay 0 | 81 | 426.8 s | 1.2x |
| new, defaults | concurrency 2, delay 0 | 81 | 274.3 s | 1.9x |
| new, same data again (cache) | wiped summaries, kept cache | 0 (81 cache hits) | 0.3 s | about 1,700x |

Honest reading:
- Out of the box the new defaults are 1.9x faster, mostly from concurrency 2 and removing the 3 s delay.
- Against the old code with the delay removed, the new code is only 1.2x faster, and at equal concurrency (1) it is
  slower (0.78x), because it makes 81 calls instead of 64: it splits a day into conversation sessions and then
  reduces them, which is what buys the structure and the citations. Quality, not speed, is the reason for that.
- The cache makes a cancelled, crashed or repeated run free for pieces already done.
- One earlier pass of the two new runs showed longer wall times (499.9 s and 450.7 s) while other heavy jobs were running
  on the box; the program's own timers said 426.8 s and 300.2 s. New-default was re-run alone: 274.3 s, which is the number above.
