#!/usr/bin/env python3
"""Reclaim disk space in target/ without deleting what is still in use.

Cargo never cleans up target/: every combination of features, profile, target
and dependency version stays there. This workspace produces many of them.

How long ago a file was used can't be read from it: macOS updates the access
time only if the file hasn't been read since it was written, so files in daily
use look old. This script turns that into a mark. It sets the access time of
Cargo's fingerprints to before their modification time, and Cargo resets it when
it uses them. What still has the mark at a cleanup some days later was not used
in between, and is deleted. So the first cleanup only sets the marks.

It does nothing while the marks are younger than 3 days, or than 1 day if a
limit below is exceeded. So it can run often, and check.sh starts with it.

It only deletes files that Cargo creates again, and skips folders in which Cargo
is building at the moment.

Usage:
  ./scripts/clean-target.py            clean up if the marks are old enough
  ./scripts/clean-target.py --days 0   delete all that is unused since the last cleanup
  ./scripts/clean-target.py --dry-run  show what would be deleted

To delete everything, use `cargo clean`.
"""

import argparse
import fcntl
import os
import shutil
import sys
import time
from pathlib import Path

TARGET = Path(__file__).resolve().parent.parent / "target"

# If a limit is exceeded, the script cleans up sooner. If that isn't enough, it
# recommends `cargo clean`. The rule in CLAUDE.md names the limits too.
MAX_TARGET_GB = 60
MIN_FREE_GB = 50

DAYS = 3
DAYS_IF_FULL = 1

DAY = 86400
# How far before the modification time a mark lies.
MARK_OFFSET_NS = 10**9


def size_of(*folders):
    """The disk space of folders. Counts hard links once, like `du`."""
    total, seen, folders = 0, set(), list(folders)
    while folders:
        try:
            entries = list(os.scandir(folders.pop()))
        except FileNotFoundError:
            continue
        for entry in entries:
            try:
                if entry.is_dir(follow_symlinks=False):
                    folders.append(entry.path)
                    continue
                stat = entry.stat(follow_symlinks=False)
            except FileNotFoundError:
                continue
            if stat.st_nlink > 1:
                if stat.st_ino in seen:
                    continue
                seen.add(stat.st_ino)
            total += stat.st_blocks * 512
    return total


def gb(size):
    return f"{size / 1e9:.1f} GB"


def exceeds_limit(target, free):
    return target > MAX_TARGET_GB * 1e9 or free < MIN_FREE_GB * 1e9


def subfolders(path):
    if not path.is_dir():
        return []
    return [p for p in path.iterdir() if p.is_dir() and not p.is_symlink()]


def profile_folders(folder, depth=3):
    """The folders Cargo builds in, such as target/debug and
    target/llvm-cov-target/debug. Cargo puts a lock file into each."""
    if (folder / ".cargo-lock").exists():
        return [folder]
    if depth == 0:
        return []
    return [found for sub in subfolders(folder) for found in profile_folders(sub, depth - 1)]


def lock(profile):
    """Takes Cargo's locks for a folder, or returns None if Cargo holds one."""
    files = []
    for path in profile.glob(".cargo*lock"):
        file = path.open("r+")
        files.append(file)
        try:
            fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            unlock(files)
            return None
    return files


def unlock(files):
    for file in files:
        file.close()


def is_marked(unit):
    """Whether no fingerprint of a unit was read since it was marked."""
    stats = [p.stat() for p in (unit / "fingerprint").iterdir() if p.is_file()]
    return bool(stats) and all(s.st_atime_ns < s.st_mtime_ns for s in stats)


def mark(unit):
    for path in (unit / "fingerprint").iterdir():
        if path.is_file():
            written = path.stat().st_mtime_ns
            os.utime(path, ns=(written - MARK_OFFSET_NS, written))


def clean(profile, days, dry_run):
    """Deletes what is unused in one folder and marks the rest. Returns the
    size of what was deleted."""
    now = time.time()
    marker = profile / ".clean-target-marked"
    marked_at = marker.stat().st_mtime if marker.exists() else None
    marks_are_old_enough = marked_at is not None and now - marked_at >= days * DAY

    # Units built since the marks were set have none, so they are kept.
    units = [
        unit
        for crate in subfolders(profile / "build")
        for unit in subfolders(crate)
        if (unit / "fingerprint").is_dir()
    ]
    unused = [unit for unit in units if is_marked(unit)] if marks_are_old_enough else []

    # rustc writes to these folders whenever it compiles the crate, and doesn't
    # need them otherwise.
    unused += [
        folder
        for folder in subfolders(profile / "incremental")
        if marks_are_old_enough and folder.stat().st_mtime < marked_at
    ]

    freed = size_of(*unused)
    if dry_run:
        return freed
    for path in unused:
        shutil.rmtree(path)
    # Marks that are too young stay as they are, or they would never get old.
    if marked_at is None or marks_are_old_enough:
        for unit in units:
            if unit.exists():
                mark(unit)
        marker.touch()
    return freed


def main():
    parser = argparse.ArgumentParser(description="Reclaim disk space in target/.")
    parser.add_argument("--days", type=float, help="how old the marks must be (default: 3, or 1 if a limit is exceeded)")
    parser.add_argument("--dry-run", action="store_true", help="delete nothing")
    args = parser.parse_args()

    # Cargo writes this file, so it shows that the folder is Cargo's.
    if not (TARGET / "CACHEDIR.TAG").exists():
        print("target/: nothing to clean up")
        return

    before = size_of(TARGET)
    free = shutil.disk_usage(TARGET).free
    print(f"target/: {gb(before)}, free on the disk: {gb(free)}")
    days = args.days
    if days is None:
        days = DAYS_IF_FULL if exceeds_limit(before, free) else DAYS

    freed = 0
    for profile in sorted(profile_folders(TARGET)):
        name = profile.relative_to(TARGET.parent)
        locks = lock(profile)
        if locks is None:
            print(f"  {name}: skipped, Cargo is using it")
            continue
        first = not (profile / ".clean-target-marked").exists()
        size = clean(profile, days, args.dry_run)
        unlock(locks)
        freed += size
        print(f"  {name}: {gb(size)}" + (", marked for the next cleanup" if first and not args.dry_run else ""))
    print(f"{'would free' if args.dry_run else 'freed'} {gb(freed)}")

    left = before - freed
    if exceeds_limit(left, free + freed):
        print(f"target/ is still too large or the disk too full. `cargo clean` deletes all {gb(left)}.")


if __name__ == "__main__":
    sys.exit(main())
