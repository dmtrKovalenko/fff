import os
import shutil
import subprocess

from parity import FileDifference, parity

FILTER = "crates/fff-core/src/rg.rs"
PLAN = "crates/fff-rg/src/plan.rs"

MUTANTS = [
    ("invert candidates", FILTER, "(1 << (id % 8)) != 0", "(1 << (id % 8)) == 0"),
    ("reuse first bitmap word", FILTER, "self.bits[id / 8]", "self.bits[(id % 64) / 8]"),
    (
        "drop unknown inodes",
        FILTER,
        "return false;\n        };\n        let id",
        "return true;\n        };\n        let id",
    ),
    (
        "ignore change time",
        FILTER,
        "current == entries[i][..VERSION_LEN]",
        "current[..16] == entries[i][..16] && current[24..] == entries[i][24..VERSION_LEN]",
    ),
    ("require optional term", PLAN, "Repetition(rep) if rep.min > 0", "Repetition(rep)"),
    (
        "require one alternative",
        PLAN,
        "HirKind::Concat(parts)",
        "HirKind::Concat(parts) | HirKind::Alternation(parts)",
    ),
    ("ignore Unicode folds", PLAN, "folds && !self.no_unicode", "false"),
    ("prune negative matches", PLAN, "|| self.reports_misses()", ""),
    (
        "list hidden files",
        PLAN,
        "validate_fff(&self) -> anyhow::Result<()> {",
        "validate_fff(&mut self) -> anyhow::Result<()> {\n        self.hidden = true;",
    ),
]


def check_mutants(work, root, rg, seed):
    tree = work / "workspace"
    tree.mkdir()
    for file in ("Cargo.toml", "Cargo.lock"):
        shutil.copy(root / file, tree)
    shutil.copytree(root / "crates", tree / "crates", symlinks=True)
    parity(rg, build(tree), seed, 0)
    for name, file, old, new in MUTANTS:
        path = tree / file
        if not path.resolve().is_relative_to(tree.resolve()):
            raise RuntimeError(f"mutation site outside the temporary workspace: {file}")
        source = path.read_text()
        if source.count(old) != 1:
            raise RuntimeError(f"{name}: expected exactly one mutation site in {file}")
        path.write_text(source.replace(old, new))
        binary = build(tree)
        path.write_text(source)
        try:
            parity(rg, binary, seed, 0)
        except FileDifference as error:
            print(f"caught {name}: {error}", flush=True)
        else:
            raise RuntimeError(f"undetected mutant: {name}")
    print(f"{len(MUTANTS)}/{len(MUTANTS)} mutants changed the files returned")


def build(tree):
    subprocess.run(
        ["cargo", "build", "--locked", "--quiet", "-p", "fff-rg", "--target-dir", "target"],
        cwd=tree,
        check=True,
        env=dict(os.environ, CARGO_PROFILE_DEV_DEBUG="0", PCRE2_SYS_STATIC="1"),
    )
    return tree / "target/debug/fff-rg"
