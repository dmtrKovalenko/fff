import itertools
import os
import random
import re
import shutil
import tomllib
from pathlib import Path
from statistics import median

from parity import Run, paths


def benchmark(rg, fff, work, repo, args):
    root = args.corpus.resolve(strict=True) if args.corpus else collect_sources(repo, work)
    patterns = args.pattern or []
    if not patterns and not args.sample:
        patterns = ["RegexMatcherBuilder", r"\bOnceLock\b", "RescanThrottle", "fn"]
    run = Run(rg, fff, root, work)
    rng = random.Random(args.seed)
    sampled = sample_terms(run, args.sample, rng) if args.sample else {}
    ratios = []
    with run.host() as startup:
        print(f"Picker ready in {startup * 1000:.1f} ms. Warm medians of {args.trials} runs (ms).")
        print("query\tfiles\tskipped\trg\ton-demand\tindexed\tspeedup\tindexed wins", flush=True)
        for pattern in dict.fromkeys([None, *patterns, *sampled]):
            cmd = ["--files", "-0", "."] if pattern is None else ["-l", "-0", "-e", pattern, "."]
            expected, _ = run.invoke("rg", cmd)
            if expected.returncode == 2:
                raise RuntimeError(expected.stderr[:300])
            skipped = run.skipped(cmd)
            files = paths(expected.stdout)
            if pattern in sampled and sampled[pattern] not in files:
                raise RuntimeError(f"stock rg did not return {sampled[pattern]!r} for {pattern}")
            count = sum(files.values())
            samples = {"rg": [], "on-demand": [], "indexed": []}
            for mode in samples:
                actual, _ = run.invoke(mode, cmd)
                run.compare(cmd, mode, expected, actual)
            orders = list(itertools.permutations(samples))
            for i in range(args.trials):
                if i % len(orders) == 0:
                    rng.shuffle(orders)
                for mode in orders[i % len(orders)]:
                    actual, ms = run.invoke(mode, cmd)
                    run.compare(cmd, mode, expected, actual)
                    samples[mode].append(ms)
            stock, cold, live = map(median, samples.values())
            if pattern in sampled:
                ratios.append(stock / live)
            wins = sum(a < b for a, b in zip(samples["indexed"], samples["rg"], strict=True))
            print(
                f"{pattern if pattern is not None else '--files'}\t{count}\t{skipped}\t{stock:.2f}"
                f"\t{cold:.2f}\t{live:.2f}\t{stock / live:.2f}x\t{wins}/{args.trials}",
                flush=True,
            )
    if ratios:
        wins = sum(ratio > 1 for ratio in ratios)
        print(
            f"Sample seed {args.seed}. Indexed faster on {wins}/{len(ratios)} identifiers. "
            f"Median per-query speedup {median(ratios):.2f}x."
        )


def sample_terms(run, count, rng):
    listed, _ = run.invoke("rg", ["--files", "-0", "."])
    if listed.returncode != 0:
        raise RuntimeError(f"cannot sample files: {listed.stderr[:300]!r}")
    files = sorted(paths(listed.stdout))
    rng.shuffle(files)
    chosen = {}
    for name in files:
        with (run.root / os.fsdecode(name)).open("rb") as file:
            prefix = file.read(65536)
        if b"\0" in prefix:
            continue
        terms = re.findall(rb"\b[a-zA-Z_][a-zA-Z_0-9]{2,63}\b", prefix)
        rng.shuffle(terms)
        for term in terms:
            term = term.decode("ascii")
            if term not in chosen:
                chosen[term] = name
                break
        if len(chosen) == count:
            return chosen
    raise ValueError(f"wanted {count} distinct identifiers but found only {len(chosen)}")


def collect_sources(repo, work):
    cache = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo")) / "registry" / "src"
    sources = sorted(cache.glob("*"))
    lock = tomllib.loads((repo / "Cargo.lock").read_text())
    dest = work / "corpus"
    directories = size = 0
    for pkg in lock["package"]:
        if not pkg.get("source", "").startswith("registry+"):
            continue
        name = pkg["name"] + "-" + pkg["version"]
        for source in sources:
            crate = source / name
            if not crate.is_dir():
                continue
            directories += 1
            for entry in sorted(crate.rglob("*.rs")):
                if not entry.is_file() or entry.is_symlink():
                    continue
                path = dest / entry.relative_to(source)
                path.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(entry, path)
                size += path.stat().st_size
            break
    if not size:
        raise RuntimeError("no cached Rust sources; specify --corpus DIR")
    print(
        f"Rust sources from {directories} locally cached crates in Cargo.lock ({size / 2**20:.1f} MiB)."
    )
    return dest
