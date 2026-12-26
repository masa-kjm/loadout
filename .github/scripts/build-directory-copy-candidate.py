#!/usr/bin/env python3
"""Build a specified managed schema in a caller-provided disposable directory."""

import argparse
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys


def build_candidate(destination, managed_generation):
    source = Path(__file__).resolve().parents[2]
    destination.mkdir()
    for relative in ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml"):
        shutil.copyfile(source / relative, destination / relative)
    shutil.copytree(source / ".cargo", destination / ".cargo")
    shutil.copytree(source / "src", destination / "src")

    generation = destination / "src" / "schema_generation.rs"
    contents = generation.read_text(encoding="utf-8")
    updated, count = re.subn(
        r"const CURRENT_MANAGED_GENERATION: u32 = (?:[789]|10);",
        f"const CURRENT_MANAGED_GENERATION: u32 = {managed_generation};",
        contents,
    )
    if count != 1:
        raise RuntimeError("unexpected managed generation in schema_generation.rs")
    generation.write_text(updated, encoding="utf-8")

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
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("destination", type=Path)
    parser.add_argument("--generation", type=int, choices=(7, 8, 9, 10), default=10)
    args = parser.parse_args()
    build_candidate(args.destination.resolve(), args.generation)
