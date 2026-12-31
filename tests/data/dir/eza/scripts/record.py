# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
"""Records the `dir-eza` oracle: eza's long listings of fixture directories and the metadata of their
entries, which `golden dir-eza` formats and compares byte for byte.

Usage: python3 -I record.py SCRATCH OUT [EZA]. Each case is a directory built under SCRATCH (names,
sizes, modes, a pipe and a socket, links, dates) with fixed modification times; OUT/<case>.json holds
the time eza ran, the zone and every entry's lstat (and, for links, whether the target is a directory
or missing). EZA (default `eza`) lists each case four times, with TZ=JST-9 and LC_ALL=en_US.UTF-8
(eza groups digits as macOS and Windows always do: `1,000k`):
OUT/<case>.eza is `eza -aalg --group-directories-first` (`dir.dot_entries` on), OUT/<case>.A.eza the
same with `-a` (off, the default), OUT/<case>.date.eza and OUT/<case>.A.date.eza `--sort=age` without
the grouping (dired's `s`: newest first, directories among the files). Every entry's time is its own:
eza keeps the directory's order for equal times and names, which ned replaces by byte order.
"""

import calendar
import grp
import json
import os
import pwd
import socket
import stat
import subprocess
import sys
import time

TZ = "JST-9"
OFFSET = 9 * 3600
BASE = ["--color=never", "--no-quotes", "--long", "--group"]
RUNS = {
    "eza": ["-aa", "--group-directories-first"],
    "A.eza": ["-a", "--group-directories-first"],
    "date.eza": ["-aa", "--sort=age"],
    "A.date.eza": ["-a", "--sort=age"],
}


def at(year, month, day, hour=0, minute=0, second=0):
    """Nanoseconds since the epoch of a local time in TZ."""
    return (calendar.timegm((year, month, day, hour, minute, second)) - OFFSET) * 10**9


def touch(path, ns):
    os.utime(path, ns=(ns, ns), follow_symlinks=False)


def file(root, name, size=0, mode=0o644):
    path = os.path.join(root, name)
    with open(path, "wb") as f:
        f.truncate(size)
    os.chmod(path, mode)


def build(case, root, year):
    if case == "sample":
        for d in [".hidden", "sub2", "sub10"]:
            os.mkdir(os.path.join(root, d))
        file(root, "a.o")
        file(root, "file2.txt")
        file(root, "file10.txt", mode=0o755)
        file(root, "with space.md", 12)
        os.symlink("missing", os.path.join(root, "broken-link"))
        os.symlink("file2.txt", os.path.join(root, "link-to-file2"))
        os.symlink("sub2", os.path.join(root, "link-to-sub2"))
    elif case == "names":
        # No two names equal in eza's order (case ignored, spaces skipped): eza would keep them in the
        # directory's order.
        names = ["a", "a~", "a1", "a01", "a2", "a10", "a1.10", "a1.9", "A20", "B", "big", "a 3",
                 "foo.tar.gz", "foo.tar", "foo-1.0.tar.gz", "foo-0.9.tar.gz", "foo", "x_y", "x-y",
                 "xY", "Zebra", "apple", ".dotfile", "..dotdot", "_under", "#auto#", "~tilde", "-dash",
                 "0", "00", "007", "1.0", "1.0.0", "1.001", "1.02", "é-accent", "日本", "v1.2.3-rc1",
                 "v1.2.3", "v1.10.0", "file.1", "file.10", "file.2"]
        for i, n in enumerate(names):
            file(root, n, i)
        for d in ["dirA", "dir10", "dir9", "Dir2", "-d"]:
            os.mkdir(os.path.join(root, d))
    elif case == "sizes":
        sizes = [0, 1, 999, 1000, 1001, 1049, 1050, 1949, 1950, 9949, 9950, 9999, 10000, 10499,
                 10500, 99999, 999499, 999500, 999999, 1000000, 1049999, 1050000, 9999999, 10000000,
                 123456789, 999999999, 1000000000, 5368709120]
        for s in sizes:
            file(root, f"size-{s}", s)
        many = os.path.join(root, "many")
        os.mkdir(many)
        for i in range(12):
            os.mkdir(os.path.join(many, f"sub{i}"))
    elif case == "modes":
        for name, mode in [("m000", 0o000), ("m644", 0o644), ("m755", 0o755), ("suid", 0o4755),
                           ("suid-noexec", 0o4644), ("sgid", 0o2755), ("sgid-noexec", 0o2644),
                           ("all", 0o777), ("m600", 0o600)]:
            file(root, name, 7, mode)
        for name, mode in [("sticky", 0o1777), ("sticky-noexec", 0o1770), ("closed", 0o700)]:
            os.mkdir(os.path.join(root, name))
            os.chmod(os.path.join(root, name), mode)
        os.mkfifo(os.path.join(root, "pipe"))
        # A socket path is limited to 104 bytes: bind it relative to its directory.
        here = os.getcwd()
        os.chdir(root)
        sock = socket.socket(socket.AF_UNIX)
        sock.bind("sock")
        sock.close()
        os.chdir(here)
    elif case == "dates":
        cases = {
            "this-january": at(year, 1, 2, 3, 4),
            "this-new-year": at(year, 1, 1, 0, 0),
            "this-december": at(year, 12, 31, 23, 59),
            "last-new-years-eve": at(year - 1, 12, 31, 23, 59),
            "next-year": at(year + 1, 1, 1, 0, 0),
            "y2001": at(2001, 1, 1, 9, 0),
            "y1999": at(1999, 12, 31, 23, 59, 59),
            "y2040": at(2040, 2, 29, 12, 0),
            "epoch": 0,
            "nanos": at(year, 3, 4, 5, 6, 7) + 999999999,
        }
        for name, ns in cases.items():
            file(root, name, 3)
            touch(os.path.join(root, name), ns)
    else:
        raise SystemExit(f"unknown case {case}")


def kind(mode):
    for test, letter in [(stat.S_ISDIR, "d"), (stat.S_ISLNK, "l"), (stat.S_ISFIFO, "p"),
                         (stat.S_ISSOCK, "s"), (stat.S_ISCHR, "c"), (stat.S_ISBLK, "b"),
                         (stat.S_ISREG, "-")]:
        if test(mode):
            return letter
    return "?"


def name_of(table, ident):
    try:
        return table(ident)[0]
    except KeyError:
        return None


def entry(root, name):
    path = os.path.join(root, name)
    st = os.lstat(path)
    link = os.readlink(path) if stat.S_ISLNK(st.st_mode) else None
    is_dir = stat.S_ISDIR(st.st_mode)
    broken = False
    if link is not None:
        try:
            is_dir = stat.S_ISDIR(os.stat(path).st_mode)
        except OSError:
            broken = True
    return {
        "name": name,
        "type": kind(st.st_mode),
        "mode": stat.S_IMODE(st.st_mode),
        "uid": st.st_uid,
        "user": name_of(pwd.getpwuid, st.st_uid),
        "gid": st.st_gid,
        "group": name_of(grp.getgrgid, st.st_gid),
        "size": st.st_size,
        "rdev": [os.major(st.st_rdev), os.minor(st.st_rdev)],
        "mtime": [st.st_mtime_ns // 10**9, st.st_mtime_ns % 10**9],
        "link": link,
        "is_dir": is_dir,
        "broken": broken,
    }


def main():
    scratch, out = sys.argv[1], sys.argv[2]
    eza = sys.argv[3] if len(sys.argv) > 3 else "eza"
    os.makedirs(out, exist_ok=True)
    env = dict(os.environ, TZ=TZ, LANG="en_US.UTF-8", LC_ALL="en_US.UTF-8")
    year = time.gmtime(time.time() + OFFSET).tm_year
    for case in ["sample", "names", "sizes", "modes", "dates"]:
        parent = os.path.join(scratch, case)
        root = os.path.join(parent, "dir")
        os.makedirs(root)
        build(case, root, year)
        if case != "dates":
            # Each entry a minute and a second apart in this year's January.
            for i, name in enumerate(sorted(os.listdir(root))):
                touch(os.path.join(root, name), at(year, 1, 2, 12) + i * 61 * 10**9 + 123456789)
        touch(root, at(year, 1, 1, 12))
        touch(parent, at(year, 1, 1, 11))
        listings = {
            suffix: subprocess.run([eza] + BASE + flags + [root], env=env, check=True,
                                   capture_output=True).stdout
            for suffix, flags in RUNS.items()
        }
        now = time.time_ns()
        names = sorted(os.listdir(root)) + [".", ".."]
        record = {"now": [now // 10**9, now % 10**9], "tz": TZ, "entries": [entry(root, n) for n in names]}
        with open(os.path.join(out, f"{case}.json"), "w", encoding="utf-8") as f:
            json.dump(record, f, ensure_ascii=False, indent=1)
            f.write("\n")
        for suffix, listing in listings.items():
            with open(os.path.join(out, f"{case}.{suffix}"), "wb") as f:
                f.write(listing)


main()
