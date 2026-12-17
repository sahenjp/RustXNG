# Staged routing across releases

Requiring an explicit intent signal before promoting a specialty cuts the cost
of misleading signals from nine extra engine calls to three, and keeps every
gain on matching signals. Across the equally weighted fixture, engine calls
fell from 162 in `v0.40.x` to 153 in `v0.41.0` and 147 now. First-place hits
rose from 72 to 78 to 82 out of 108 searches. The aggregate depends on the mix
of queries.

Each cell shows `v0.40.0` (`d77aa82`) and `v0.40.1` (`a7968c9`), which produce
identical counts, then `v0.41.0` (`170d74f`), then the revision containing this
document. Each group contains 18 searches per condition.

| Intent signal | Sparse calls | Sparse hits@1 | Dense calls | Dense hits@1 |
| --- | ---: | ---: | ---: | ---: |
| Neutral | 36 → 36 → 36 | 18 → 18 → 18 | 18 → 18 → 18 | 6 → 6 → 6 |
| Matching | 36 → 18 → 18 | 18 → 18 → 18 | 18 → 18 → 18 | 6 → 18 → 18 |
| Misleading | 36 → 45 → 39 | 18 → 18 → 18 | 18 → 18 → 18 | 6 → 0 → 4 |
| Total | 108 → 99 → 93 | 54 → 54 → 54 | 54 → 54 → 54 | 18 → 24 → 28 |

Two of the three misleading queries now behave like neutral ones. "Latest rust
release" carries only a recency word, which is too weak to promote news
sources. "遺伝コード" (genetic code) no longer counts as a programming term.
The third, "이번 선거 결과는 뭐야" (what are the results of this election), is an
explicit question, so it still promotes science sources over the news source
that holds the answer. It accounts for the whole remaining gap to `v0.40.x`:
three sparse calls and two dense hits.

## Method

The [integration test](../../../tests/routing_efficiency.rs) calls
`Searcher::search` with `SearchStrategy::Staged`, tier size 1 and target 1.
Each trial starts with a fresh searcher, empty health history and three
offline engines. All three are eligible for general search. Each also has one
specialty (code, news or science). Local indexes, official-site lookup and
site-scoped retries are disabled.

Each group has three fixed queries (one each in English, Japanese and Korean)
and one gold URL per specialty. The gold source is assigned by the fixture.
For example, the Rust release query has its answer on the code source even
though “latest” signals news. Every query runs in all six registry orders
under both conditions, giving 108 searches per revision.

- **Sparse**. Only the gold engine returns an item. The other two return
  empty lists, so a poor first choice costs extra calls.
- **Dense**. Every engine returns one item. An incorrect first choice can
  stop search before the gold URL is seen.

Requests count actual calls to `search_offline`. A hit means the first URL
in the final response equals the assigned gold URL. The fixture tests
source selection with synthetic coverage. It cannot estimate real query
frequencies, warm-engine behavior, network latency or live relevance.

## Reproduce

Run from the repository root with locked dependencies cached locally.
Use a fresh temporary directory per archived revision (`v0.40.0`, `v0.40.1`,
`v0.41.0`, and `HEAD` for the revision containing this document) with the same
test file. The test prints every group and then compares the counts with the
current revision, so it reports a failure on the older ones.

```sh
set -eu
export CARGO_NET_OFFLINE=true
for rev in v0.40.0 v0.40.1 v0.41.0 HEAD; do
    dir=$(mktemp -d)
    git archive "$rev" | tar -x -C "$dir"
    cp tests/routing_efficiency.rs "$dir/tests/"
    (cd "$dir" && CARGO_PROFILE_TEST_DEBUG=0 cargo test --locked -j2 --test routing_efficiency -- --nocapture) || [ "$rev" != HEAD ]
    rm -rf "$dir"
done
```
