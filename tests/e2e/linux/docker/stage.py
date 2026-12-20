"""Stage ordinary Linux files without following links, even during a rename."""

import hashlib
import os
import shutil
import stat
import struct
import sys
import tarfile
from pathlib import Path


def open_entry(parent, name):
    flags = os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC
    # O_PATH lets us classify the inode before opening it for data access.
    fd = os.open(name, flags | os.O_PATH, dir_fd=parent)
    try:
        mode = os.fstat(fd).st_mode
        if not (stat.S_ISDIR(mode) or stat.S_ISREG(mode)):
            raise ValueError(f"expected an ordinary file or directory: {name!r}")
        return os.open(f"/proc/self/fd/{fd}", flags & ~os.O_NOFOLLOW)
    finally:
        os.close(fd)


def open_source(path):
    parts = Path(os.getcwd(), path).parts
    if ".." in parts:
        raise ValueError(f"parent components are unsupported in input paths: {path!r}")
    fd = os.open("/", os.O_DIRECTORY)
    try:
        for part in parts[1:]:
            next_fd = open_entry(fd, part)
            os.close(fd)
            fd = next_fd
        return os.dup(fd)
    finally:
        os.close(fd)


def copy(fd, dest, ancestors=frozenset()):
    info = os.fstat(fd)
    if stat.S_ISDIR(info.st_mode):
        identity = (info.st_dev, info.st_ino)
        if identity in ancestors:
            raise ValueError(f"directory cycle at {dest}")
        dest.mkdir()
        for name in os.listdir(fd):
            child = open_entry(fd, name)
            try:
                copy(child, dest / name, ancestors | {identity})
            finally:
                os.close(child)
    else:
        with os.fdopen(os.dup(fd), "rb") as source, dest.open("xb") as target:
            shutil.copyfileobj(source, target)


def stage(source, dest, file_only=False):
    fd = open_source(source)
    try:
        if file_only and not stat.S_ISREG(os.fstat(fd).st_mode):
            raise ValueError(f"expected a regular executable: {source}")
        copy(fd, dest)
    finally:
        os.close(fd)


def check_import_roots(staging_parent, output, sources):
    writable_ancestors = set()
    for root in (Path(staging_parent), Path(output)):
        for path in (root, *root.parents):
            try:
                info = path.stat()
            except FileNotFoundError:
                continue
            writable_ancestors.add((info.st_dev, info.st_ino))
    for source in sources:
        fd = open_source(source)
        try:
            info = os.fstat(fd)
            if (info.st_dev, info.st_ino) in writable_ancestors:
                raise ValueError(f"import contains the staging or output directory: {source}")
        finally:
            os.close(fd)


def imports(root, pairs):
    destinations = []
    for source, dest in zip(pairs[::2], pairs[1::2], strict=True):
        parts = tuple(dest.split("/"))
        if any(part in ("", ".", "..") or len(os.fsencode(part)) > 255 for part in parts):
            raise ValueError(f"invalid Linux import destination: {dest!r}")
        for existing in destinations:
            common = min(len(parts), len(existing))
            if parts[:common] == existing[:common]:
                raise ValueError(f"overlapping import destination: {dest!r}")
        destinations.append(parts)
        path = root.joinpath(*parts)
        path.parent.mkdir(parents=True, exist_ok=True)
        stage(source, path)


def release(archive, member, output):
    checksum = Path(str(archive) + ".sha256").read_text().split()
    with archive.open("rb") as stream:
        actual = hashlib.file_digest(stream, "sha256").hexdigest()
    if len(checksum) != 2 or checksum[0].lower() != actual or checksum[1] != archive.name:
        raise ValueError(f"SHA-256 check failed for {archive.name}")
    with tarfile.open(archive, "r:gz") as package:
        matches = [entry for entry in package if entry.name == member]
        if len(matches) != 1 or not matches[0].isfile():
            raise ValueError(f"archive must contain exactly one regular {member}")
        with package.extractfile(matches[0]) as source, output.open("xb") as target:
            shutil.copyfileobj(source, target)


def executable(path, arch):
    with path.open("rb") as stream:
        header = stream.read(20)
    machine = {"x86_64": 62, "aarch64": 183}[arch]
    if (len(header) != 20 or header[:6] != b"\x7fELF\x02\x01"
            or struct.unpack_from("<H", header, 18)[0] != machine):
        raise ValueError(f"expected a Linux ELF executable for {arch}: {path}")
    path.chmod(0o755)


if __name__ == "__main__":
    command, *args = sys.argv[1:]
    try:
        if command == "check-import-roots":
            check_import_roots(args[0], args[1], args[2::2])
        elif command == "imports":
            imports(Path(args[0]), args[1:])
        elif command == "copy":
            stage(args[0], Path(args[1]), args[2:] == ["file"])
        elif command == "release":
            release(Path(args[0]), args[1], Path(args[2]))
        elif command == "elf":
            executable(Path(args[0]), args[1])
        else:
            raise ValueError(f"unknown staging operation: {command}")
    except (OSError, ValueError, tarfile.TarError) as error:
        sys.exit(f"Staging: {error}")
