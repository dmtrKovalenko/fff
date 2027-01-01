import argparse
import os
import shutil
import subprocess
import tarfile
import tempfile
from pathlib import Path

from bench import benchmark, collect_sources
from mutants import check_mutants
from parity import Run, check_corpus, parity

CRATE = Path(__file__).resolve().parents[1]
ROOT = CRATE.parents[1]
(ARCHIVE,) = (CRATE / "vendor").glob("ripgrep-*.crate")
VERSION = ARCHIVE.stem.removeprefix("ripgrep-")


def main():
    parser = argparse.ArgumentParser()
    commands = parser.add_subparsers(dest="action", required=True)
    for action in ("parity", "mutants", "bench"):
        command = commands.add_parser(action)
        command.add_argument("--rg", help="stock rg (default: build the unmodified pinned crate)")
        command.add_argument("--fff", type=Path, default=ROOT / "target/rg-shim/rg")
        command.add_argument("--seed", type=int, default=12345)
        command.add_argument(
            "--corpus",
            nargs="?",
            const="",
            metavar="DIR",
            help="search DIR read-only, or locally cached Rust sources if DIR is omitted",
        )
        if action == "bench":
            command.add_argument("--trials", type=int, default=30)
            command.add_argument("--pattern", action="append", help="repeat to select more queries")
            command.add_argument(
                "--sample", type=int, default=0, help="sample distinct identifiers"
            )
        else:
            command.add_argument("--steps", type=int, default=64)
            command.add_argument("--seeds", type=int, default=1, help="number of consecutive seeds")
    args = parser.parse_args()
    if os.name != "posix":
        parser.error("live index checks require Unix")
    if args.action == "bench":
        if args.trials < 1 or args.sample < 0:
            parser.error("--trials must be positive and --sample must be nonnegative")
    elif args.steps < 0 or args.seeds < 1:
        parser.error("--steps must be nonnegative and --seeds must be positive")

    with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
        work = Path(tmp)
        fff = args.fff.resolve(strict=True)
        rg = reference(work, args.rg, args.action == "bench")
        validate(rg, fff)
        print(f"Reference: ripgrep {VERSION} ({args.rg or 'unmodified crate'})", flush=True)
        total = 0
        if args.action == "bench" or args.corpus is not None:
            root = (
                Path(args.corpus).resolve(strict=True)
                if args.corpus
                else collect_sources(ROOT, work)
            )
            run = Run(rg, fff, root, work)
            if args.action == "bench":
                benchmark(run, args)
                return
            check_corpus(run)
            total += run.checked
        for seed in range(args.seed, args.seed + args.seeds):
            print(f"seed={seed} steps={args.steps}", flush=True)
            checked, skipped = parity(rg, fff, seed, args.steps)
            total += checked
            print(
                f"{checked} comparisons passed, first indexed query skipped {skipped} files",
                flush=True,
            )
        print(f"Total comparisons: {total}", flush=True)
        if args.action == "mutants":
            check_mutants(work, ROOT, rg, args.seed)


def reference(work, program, release):
    if program:
        path = shutil.which(program)
        if not path:
            raise ValueError(f"cannot find {program}")
        return Path(path).resolve()
    with tarfile.open(ARCHIVE) as archive:
        archive.extractall(work, filter="data")
    source = work / ARCHIVE.stem
    profile = "release-lto" if release else "dev"
    subprocess.run(
        [
            "cargo",
            "build",
            "--quiet",
            "--locked",
            "--bin",
            "rg",
            "--features",
            "pcre2",
            "--target-dir",
            "target",
            "--profile",
            profile,
        ],
        cwd=source,
        check=True,
        env=dict(os.environ, PCRE2_SYS_STATIC="1"),
    )
    return source / "target" / (profile if release else "debug") / "rg"


def validate(rg, fff):
    env = dict(os.environ, FFF_RG="1")
    env.pop("RIPGREP_CONFIG_PATH", None)
    for exe, code in ((rg, 2), (fff, 0)):
        version = subprocess.check_output([exe, "--version"], env=env, timeout=5)
        if version.split()[:2] != [b"ripgrep", VERSION.encode()] or b"+pcre2" not in version:
            raise ValueError(f"{exe} must be ripgrep {VERSION} with PCRE2")
        probe = subprocess.run(
            [exe, "--fff-help"], capture_output=True, env=env, timeout=5, check=False
        )
        if probe.returncode != code:
            raise ValueError("expected two separate executables: stock ripgrep and FFF")


if __name__ == "__main__":
    main()
