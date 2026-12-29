import contextlib
import json
import os
import random
import re
import select
import shlex
import subprocess
import sys
import tempfile
import time
from collections import Counter
from pathlib import Path


class FileDifference(Exception):
    pass


class Run:
    def __init__(self, rg, fff, root, work):
        self.rg = rg
        self.fff = fff
        self.root = root
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("FFF_")}
        self.env.pop("RIPGREP_CONFIG_PATH", None)
        self.env.update(HOME=str(work), XDG_CONFIG_HOME=str(work), FFF_RG_DIR=str(work / "s"))
        self.checked = 0
        self.stage = "initial tree"

    @contextlib.contextmanager
    def host(self):
        start = time.perf_counter()
        with subprocess.Popen(
            [self.fff, "--fff-serve", "."], cwd=self.root, env=self.env, stderr=subprocess.PIPE
        ) as host:
            try:
                if not select.select([host.stderr], [], [], 60)[0]:
                    raise RuntimeError("timed out waiting for index")
                ready = host.stderr.readline()
                if not ready.startswith(b"Sharing "):
                    raise RuntimeError(f"index failed to start: {ready!r}")
                (socket,) = Path(self.env["FFF_RG_DIR"]).iterdir()
                self.env["FFF_RG_SOCKET"] = str(socket)
                yield time.perf_counter() - start
                if host.poll() is not None:
                    raise RuntimeError("picker exited during test")
            finally:
                host.terminate()
                try:
                    host.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    host.kill()

    def invoke(self, mode, args):
        exe = self.rg if mode == "rg" else self.fff
        flags = ["--fff-no-index"] if mode == "on-demand" else []
        start = time.perf_counter_ns()
        out = subprocess.run(
            [exe, "--no-config", *flags, *args],
            stdin=subprocess.DEVNULL,
            cwd=self.root,
            env=self.env,
            capture_output=True,
            timeout=30,
            check=False,
        )
        ms = (time.perf_counter_ns() - start) / 1_000_000
        if out.returncode not in {0, 1, 2}:
            raise RuntimeError(f"{exe} crashed ({out.returncode}): {out.stderr[:300]!r}")
        return out, ms

    def check(self, args):
        expected, _ = self.invoke("rg", args)
        for mode in ("indexed", "on-demand"):
            actual, _ = self.invoke(mode, args)
            self.compare(args, mode, expected, actual)
            self.checked += 1
        return expected

    def compare(self, args, mode, expected, actual, *, trace=False):
        context = f"{self.stage}, {mode}, rg {shlex.join(args)}"
        if not trace and expected.stderr != actual.stderr:
            raise RuntimeError(
                f"{context}\nstderr: rg={expected.stderr[:300]!r} fff={actual.stderr[:300]!r}"
            )
        if "-0" in args:
            wanted, got = paths(expected.stdout), paths(actual.stdout)
            if wanted != got:
                if 2 in (expected.returncode, actual.returncode):
                    raise RuntimeError(f"{context}\nfile discrepancy after a search error")
                missing = sorted((wanted - got).items())[:4]
                extra = sorted((got - wanted).items())[:4]
                raise FileDifference(f"{context}\nmissing={missing!r} extra={extra!r}")
        elif "--json" in args:
            if records(expected.stdout) != records(actual.stdout):
                raise RuntimeError(f"{context}\ndifferent JSON records")
        elif expected.stdout != actual.stdout:
            raise RuntimeError(
                f"{context}\nstdout: rg={expected.stdout[:300]!r} fff={actual.stdout[:300]!r}"
            )
        if expected.returncode != actual.returncode:
            raise RuntimeError(f"{context}\nexit: rg={expected.returncode} fff={actual.returncode}")

    def skipped(self, args, mode="indexed", expected=None):
        traced = ["--trace", *args]
        out, _ = self.invoke(mode, traced)
        if expected is not None:
            self.compare(traced, mode, expected, out, trace=True)
        return out.stderr.count(b"FFF index skipped ")

    def check_files(self, args, *, only_if_pruning=False):
        expected = self.check(args)
        if expected.returncode == 2:
            raise RuntimeError(f"rg {shlex.join(args)}: {expected.stderr[:300]!r}")
        if only_if_pruning and not self.skipped(args, expected=expected):
            return set()
        return set(paths(expected.stdout))

    def require_pruning(self, args):
        deadline = time.monotonic() + 3
        while time.monotonic() < deadline:
            skipped = self.skipped(args)
            if skipped:
                return skipped
            time.sleep(0.02)
        raise RuntimeError(f"{self.stage}: index did not prune any files")


def parity(rg, fff, seed, steps):
    rng = random.Random(seed)
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
        root = Path(tmp) / "tree"
        populate(root, rng)
        run = Run(rg, fff, root, Path(tmp))
        with run.host():
            listed = ["--files", "-0", "."]
            hits = ["-l", "-0", "-j4", "needle", "."]
            run.check(listed)
            run.check(hits)
            skipped = run.require_pruning(hits)
            if run.skipped(hits, "on-demand"):
                raise RuntimeError("--fff-no-index still used the picker")

            run.stage = "same-size rewrite with original mtime"
            stale = root / "src" / "stale.rs"
            before = stale.stat()
            stale.write_bytes(b"needle\n")
            os.utime(stale, ns=(before.st_atime_ns, before.st_mtime_ns))
            after = stale.stat()
            if before.st_mtime_ns != after.st_mtime_ns or before.st_ctime_ns == after.st_ctime_ns:
                raise RuntimeError(
                    "stale-file check needs distinct change times and identical mtimes"
                )
            run.check(hits)
            run.stage = "new file"
            (root / "src" / "added.rs").write_bytes(b"needle\n")
            run.check(hits)

            run.stage = "edge cases"
            for args in edge_cases():
                run.check(args)

            # Ignore-file edits may replace the socket. Exercise discovery as well as pinning.
            del run.env["FFF_RG_SOCKET"]
            for step in range(steps):
                run.stage = f"step {step}, {mutate(root, step, rng)}"
                run.check(listed)
                run.check(hits)
                run.check(random_query(rng))

            run.require_pruning(hits)
        return run.checked, skipped


def check_corpus(run):
    run.stage = "read-only corpus"
    with run.host():
        listed = run.check_files(["--files", "-0", "."])
        if not listed:
            raise RuntimeError("no files listed in corpus")
        nonempty = {p for p in listed if (run.root / os.fsdecode(p)).stat().st_size}
        found = run.check_files(["-l", "-0", "-a", "-U", "--encoding=none", r"\A(?s-u:.)", "."])
        if found != nonempty:
            raise RuntimeError(
                f"first-byte matches disagree with file sizes: {sorted(found ^ nonempty)[:4]!r}"
            )

        covered = set()
        tried = set()
        for name in sorted(nonempty):
            if name in covered:
                continue
            with (run.root / os.fsdecode(name)).open("rb") as file:
                prefix = file.read(512)
            if b"\0" in prefix:
                continue
            pairs = re.findall(rb"[\x20-\x7e]{2}", prefix)
            pair = next((p for p in pairs if p not in tried), None)
            if pair is None:
                continue
            tried.add(pair)
            args = ["-l", "-0", "-F", "-e", pair.decode("ascii"), "."]
            covered.update(run.check_files(args, only_if_pruning=True))
            if len(tried) == 64:
                break
        if not covered <= nonempty:
            raise RuntimeError(f"unexpected content matches: {sorted(covered - nonempty)[:4]!r}")
        print(
            f"Corpus: {len(listed)} listed, {len(listed - nonempty)} empty, "
            f"{len(found)} found by content. {len(covered)} found while skipping other files "
            f"({len(tried)} literal queries).",
            flush=True,
        )


def populate(root, rng):
    for subdir in ("src", "generated", ".git", "nested"):
        (root / subdir).mkdir(parents=True)
    files = {
        ".gitignore": b"generated/\n",
        ".rgignore": b"ignored.rs\n",
        ".hidden.rs": b"needle\n",
        "ignored.rs": b"needle\n",
        "generated/data.rs": b"needle\n",
        "nested/file.txt": b"needle\n",
        "src/hit.rs": b"needle\noptionalWord\n",
        "src/stale.rs": b"unused\n",
        "src/short.rs": b"bear\n",
        "src/fold.rs": "ſKip\n".encode(),
        "src/a space\nand newline": b"needle\r\nend\n",
        "src/--dash": b"needle\xff\n",
        "src/binary": b"\0needle\n",
        "src/utf16": "needle\n".encode("utf-16"),
        "src/latin1": "café\n".encode("latin1"),
        "src/late-null": b"x" * 8192 + b"\x00needle\n",
        "src/large": b"x" * (2 * 1024 * 1024) + b"\nneedle\n",
        "src/empty": b"",
    }
    if sys.platform == "linux":
        files[os.fsdecode(b"src/bad-\xff")] = b"needle\n"
    for name, data in files.items():
        (root / name).write_bytes(data)
    (root / "link").symlink_to("src/hit.rs")
    os.link(root / "src" / "hit.rs", root / "hardlink")
    for i in range(131):
        (root / "src" / f"item{i}.rs").write_bytes(content(rng))


def edge_cases():
    for opts in (
        ["-uu"],
        ["-L"],
        ["-g", "*.rs"],
        ["--max-depth=1"],
        ["-t", "rust"],
        ["--max-filesize=1K"],
        ["--hidden", "-g", "!generated/"],
    ):
        yield ["--files", "-0", *opts, "."]
    for query in (
        ["(?:optionalWord)?bear"],
        ["optionalWord|bear"],
        ["-i", "skip"],
        ["--no-unicode", "(?iu:skip)"],
        ["-v", "needle"],
        ["-w", "needle"],
        ["-x", "needle"],
        ["--crlf", "needle$"],
        ["--binary", "needle"],
        ["--null-data", "needle"],
        ["--encoding=latin1", "café"],
        ["-i", "K"],
        ["-F", "a.b"],
        ["-a", "--hidden", "needle"],
        ["-L", "-uuu", "needle"],
        ["-U", r"needle\r?\nend"],
        ["-P", "needle(?=s)"],
        ["-e", "needle", "-e", "bear"],
        ["-e", ""],
        ["noSuchMatch"],
    ):
        yield ["-l", "-0", *query, "."]
    yield ["-0", "--files-without-match", "needle", "."]
    yield ["-0", "-l", "needle", "src/hit.rs", "src/hit.rs", "ignored.rs"]
    yield ["--files", "--sort=path", "."]
    yield ["--sort=path", "-c", "--include-zero", "needle", "."]
    yield ["--sort=path", "-n", "--column", "needle", "."]
    yield ["--sort=path", "-o", "-r", "[$1]", "(needle)", "."]
    yield ["--sort=path", "-C1", "-g", "*.rs", "needle", "."]
    yield ["--sort=path", "--json", "needle", "."]
    yield ["--sort=path", "-l", "needle", "missing", "src"]
    yield ["[", "."]


def content(rng):
    words = ["needle", "NEEDLE", "ſKip", "skip", "bear", "café", "plain", "a.b", "42"]
    return (" ".join(rng.choices(words, k=rng.randrange(1, 6))) + "\n").encode()


def mutate(root, step, rng):
    src = root / "src"
    victim = rng.choice(sorted(src.glob("item*.rs")))
    created = src / f"item-new{step}.rs"
    ops = (
        "create",
        "rewrite",
        "replace",
        "rename",
        "delete",
        "hardlink",
        "append",
        "ignore",
        "symlink",
        "move-directory",
    )
    op = ops[step % len(ops)]
    if op == "create":
        created.write_bytes(content(rng))
    elif op == "rewrite":
        victim.write_bytes(content(rng))
    elif op == "replace":
        created.write_bytes(content(rng))
        created.replace(victim)
    elif op == "rename":
        victim.rename(created)
    elif op == "delete":
        victim.unlink()
    elif op == "hardlink":
        os.link(victim, created)
    elif op == "append":
        with victim.open("ab") as file:
            file.write(content(rng))
    elif op == "ignore":
        name = rng.choice([".rgignore", ".gitignore", ".ignore"])
        (root / name).write_text(rng.choice(["item1*\n", "ignored.rs\n", "generated/\n", ""]))
        return f"{op} {name}"
    elif op == "symlink":
        (root / "link").unlink()
        (root / "link").symlink_to(rng.choice(["src/stale.rs", "src/short.rs"]))
    else:
        old, new = root / "nested", root / ".nested"
        if new.exists():
            old, new = new, old
        old.rename(new)
        return f"{op} {old.name}"
    return f"{op} {victim.name}"


def random_query(rng):
    term = rng.choice(["needle", "SKIP", "bear", "a.b", "café", "42"])
    pattern = rng.choice(
        [term, f"(?:{term})?plain", f"{term}|a.b", rf"\b{term}\b", f"(?:{term})+", f"(?i:{term})"]
    )
    opts = rng.choice([["-i"], ["-S"], ["-F"], ["-g", "*.rs"], ["-uuu"], ["-L"], ["-v"]])
    paths = rng.choice([["."], ["src"], ["src", "generated"]])
    return ["-l", "-0", "-j4", *opts, "-e", pattern, *paths]


def paths(raw):
    if raw and not raw.endswith(b"\0"):
        raise RuntimeError(f"unterminated path record: {raw[-100:]!r}")
    return Counter(raw.split(b"\0")[:-1])


def records(raw):
    rows = [json.loads(line) for line in raw.splitlines()]
    for row in rows:
        data = row["data"]
        data.pop("elapsed_total", None)
        if "stats" in data:
            data["stats"].pop("elapsed", None)
    return rows
