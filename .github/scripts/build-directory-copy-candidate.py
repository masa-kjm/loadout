#!/usr/bin/env python3
"""Build the managed-schema-8 candidate in a caller-provided disposable directory."""

import os
from pathlib import Path
import shutil
import subprocess
import sys


def build_candidate(destination):
    source = Path(__file__).resolve().parents[2]
    destination.mkdir()
    for relative in ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml"):
        shutil.copyfile(source / relative, destination / relative)
    shutil.copytree(source / ".cargo", destination / ".cargo")
    shutil.copytree(source / "src", destination / "src")

    generation = destination / "src" / "schema_generation.rs"
    contents = generation.read_text(encoding="utf-8")
    previous = "const CURRENT_MANAGED_GENERATION: u32 = 7;"
    candidate = "const CURRENT_MANAGED_GENERATION: u32 = 8;"
    if contents.count(previous) == 1 and candidate not in contents:
        generation.write_text(contents.replace(previous, candidate), encoding="utf-8")
    elif contents.count(candidate) != 1 or previous in contents:
        raise RuntimeError("unexpected managed generation in schema_generation.rs")

    target = destination / "target"
    subprocess.run(
        ["cargo", "build", "--locked", "--bin", "loadout", "--target-dir", str(target)],
        cwd=destination,
        stdout=sys.stderr,
        check=True,
    )
    executable = "loadout.exe" if os.name == "nt" else "loadout"
    binary = target / "debug" / executable
    if not binary.is_file():
        raise RuntimeError(f"candidate binary was not generated at {binary}")
    print(binary)


if __name__ == "__main__":
    build_candidate(Path(sys.argv[1]).resolve())
