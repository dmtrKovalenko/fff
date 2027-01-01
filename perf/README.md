# FFF core performance CI

Each measured PR compares its head against a commit pinned from `main` when
the workflow starts, including when the PR targets another branch in a stack.
The workflow runs FFF's existing Criterion benchmarks on `load`. Fuzzy file
search and grep use pinned FFF and VS Code checkouts on ext4 and Btrfs. Each
revision also runs selected query parsing, definition matching, globbing,
bigram indexing and SIMD substring search cases.

`grep_repo/first_plain_rare` times a fresh picker's first unindexed search,
including cache population. Each sample excludes the file walk and picker
destruction. The OS file cache can already be warm. The other grep cases
reuse a picker across queries.

Automatic measurements use the diff from the merge base with `main` to the
PR head. This includes changes from earlier PRs in the stack. The
`PERF_PATHS` list in `.github/workflows/performance.yml` defines which source
and dependency files trigger measurement. Other PRs get a passing
`FFF performance` status marked as skipped.

Add `perf-check` to measure the current revision regardless of its changed
files. Remove and re-add the label to rerun a measurement. While the label is
present, new revisions are measured. External contributors' workflows require
GitHub's approval before their jobs can start.

The PR workflow compiles both revisions on GitHub-hosted runners using the
benchmark sources from each revision and the release `zlob` feature. One job at a time runs
the resulting executables directly on `load` as the runner service user.
When a timing moves by more than 10%, the worker takes two more measurements
of that benchmark group and uses the median across the three runs. GitHub
Actions updates the PR with the timings and fails the head status when a
shared benchmark slows down by more than 10%. Added and removed cases show their
available timing. Give a changed workload a new benchmark ID. After the PR workflow finishes,
**Publish FFF performance** reads its comparison plan and timings, draws
the chart, and posts the result. It runs from `main` for all PRs, including forks.

The chart is drawn with [fframes](https://github.com/dmtrKovalenko/fframes)
by `perf/chart`, a package outside the main workspace. The publisher builds
the Linux renderer on an Actions cache miss. The cache key includes a version
and the Git tree hash of `perf/chart/` on `main`. On a hit, the publisher runs
the cached executable directly. It uploads the PNG to the `perf-charts`
prerelease as `pr-<number>.png`.

To draw a chart locally, run

```sh
cargo run --release --manifest-path perf/chart/Cargo.toml --example chart -- \
  base.bench head.bench chart.png
```

At 04:07 UTC **FFF performance reference** runs directly on `load` with
the saved binaries. A change of more than 10% in either direction opens
or updates the reference drift issue. A measurement failure opens or
updates a reference failure issue with a link to the run.

GitHub Actions keeps the build and measurement job logs on each run. The
`fff-measurements` artifact keeps `benchmark.log` and any collected timings
for 30 days, including when a benchmark fails.

## Prepare the worker

Use the runner service account for setup. Mount Btrfs at
`$HOME/.local/share/fff-perf/btrfs`. On `load` that mount uses a persistent
8 GiB loop image, and the benchmark processes use CPUs 8–11.

```sh
bash perf/benchmark.sh prepare
```

Then reserve the benchmark CPUs as root while the runner is idle, passing
the runner's systemd unit:

```sh
sudo bash perf/tune.sh actions.runner.dmtrKovalenko-fff.load.service
```

It keeps every other service off CPUs 8–11, takes their hyperthread siblings
offline, sets the `performance` governor and turns turbo off. The settings
persist across reboots. `benchmark.sh` refuses to measure until they hold.

To see how noisy the worker is, compare one set of binaries with itself a
few times. Every run should report all benchmarks within ±10%:

```sh
bins=$HOME/.local/share/fff-perf/core-reference-native/bins
for i in 1 2 3 4 5; do
  bash perf/benchmark.sh compare "/tmp/fff-noise/$i" "$bins" "$bins"
  bash perf/report.sh /tmp/fff-noise/$i/{base,head}.bench | head -n 1
done
```

## Connect GitHub

1. In `dmtrKovalenko/fff`, set **Settings → Actions → General → Approval
   for running fork pull request workflows from contributors** to
   **Require approval for all external contributors**. Use the PR's
   **Approve workflows to run** button for fork commits you want to benchmark.
   [GitHub fork approvals](https://docs.github.com/en/actions/how-tos/manage-workflow-runs/approve-runs-from-forks)
2. Register the Linux x64 GitHub Actions runner in
   `$HOME/.local/share/fff-perf/runner` against `dmtrKovalenko/fff`.
   Set its label to `fff-perf-load` and start its service.
   [GitHub runner setup](https://docs.github.com/en/actions/how-tos/manage-runners/self-hosted-runners/add-runners)
3. Merge the performance workflows. On a new worker, run **FFF performance**
   manually to calibrate. Calibration runs the pinned revision twice and
   stores the reference in `$HOME/.local/share/fff-perf/core-reference-native`.
4. Run **FFF performance reference** manually to verify the saved
   reference. Verify the status and comment on a PR before making
   `FFF performance` a required status.

When the fixtures, runner settings, CPU tuning or benchmark script change, archive the
old `core-reference-native` directory and run calibration again.
