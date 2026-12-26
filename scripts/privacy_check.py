#!/usr/bin/env python3
"""Refuse commits that hold private names or messages.

    privacy_check.py --terms FILE|- [--rev REV ... | --revs-file FILE | --worktree]
    privacy_check.py --self-test

The terms are JSON, {"strong": {"kind": [values]}, "weak": {"kind": [values]}},
and must stay outside the repository. Every commit that --rev names (any
`git rev-list` argument, default HEAD) is read in full: message, author, paths
and file contents, so a value that a later commit removed is still found.
--worktree reads the tracked and unignored files on disk instead.

The output holds counts and positions only, never a matched value. A strong
match exits 1. A weak match (a short or generic value) is listed for a person
to look at and does not fail the check.
"""
import argparse
from datetime import date
import json
import os
import re
import stat
import subprocess
import sys
import tempfile
import unicodedata


CALENDAR_DATE = re.compile(r"(?<![\w-])[0-9]{4}-[0-9]{2}-[0-9]{2}(?=T[0-9]|[^\w-]|\Z)")


def git(*args, cwd=None):
    return subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True).stdout


def text(raw):
    return unicodedata.normalize("NFC", raw.decode("utf-8", "replace"))


def load_terms(raw):
    data = json.loads(raw)
    terms = []
    for level in ("strong", "weak"):
        for kind, values in data.get(level, {}).items():
            for value in values:
                value = unicodedata.normalize("NFC", value).strip()
                if not value:
                    continue
                pattern = re.escape(value)
                if level == "weak" and value.isascii():
                    pattern = rf"(?<![A-Za-z0-9_]){pattern}(?![A-Za-z0-9_])"
                terms.append((level, kind, value, re.compile(pattern)))
    if not any(level == "strong" for level, *_ in terms):
        sys.exit("privacy_check: the term list has no strong values; refusing to report a clean result")
    return terms


def inside_date(match):
    """Ignore only a proper substring of a standalone calendar date."""
    if len(match[0]) >= 10:
        return False
    # Try only starts that could contain the match. Slicing the string here
    # would lose the neighbours needed to reject dates joined to names.
    for start in range(max(0, match.end() - 10), match.start() + 1):
        day = CALENDAR_DATE.match(match.string, start)
        if day:
            try:
                date.fromisoformat(day[0])
            except ValueError:
                continue
            return True
    return False


def scan(where, body, terms, found):
    def inspect(version, source_line=None):
        for level, kind, value, pattern in terms:
            if value in version:
                for match in pattern.finditer(version):
                    if level == "strong" and inside_date(match):
                        continue
                    line = source_line or version.count("\n", 0, match.start()) + 1
                    found.add((level, kind, where, line))

    inspect(body)
    if "\\" not in body:
        return
    # Keep the source spelling check for non-JSON files. Decode complete JSON
    # strings separately, so escaped newlines never shift later source lines.
    decoded = re.sub(r"\\u\{?([0-9a-fA-F]{4})\}?", lambda m: chr(int(m[1], 16)), body)
    if decoded != body:
        inspect(unicodedata.normalize("NFC", decoded))
    for number, line in enumerate(body.split("\n"), 1):
        if "\\" not in line:
            continue
        for token in re.finditer(r'"(?:[^"\\]|\\.)*"', line):
            if "\\" not in token[0]:
                continue
            try:
                value = json.loads(token[0])
            except ValueError:
                continue
            inspect(unicodedata.normalize("NFC", value), number)


def location(prefix, raw, index, terms, found):
    path = text(raw)
    label = f"{prefix}(path {index})"
    hits = set()
    scan(label, path, terms, hits)
    found.update(hits)
    return label if hits else prefix + path


def check_commits(revs, terms, cwd=None):
    found, blobs, commits = set(), set(), git("rev-list", *revs, cwd=cwd).decode().split()
    for commit in commits:
        short = commit[:9]
        scan(f"{short} (message)", text(git("log", "-1", "--format=%an%n%ae%n%cn%n%ce%n%B", commit, cwd=cwd)), terms, found)
        rows = git("ls-tree", "--full-tree", "-r", "-z", commit, cwd=cwd).split(b"\0")[:-1]
        for index, row in enumerate(rows, 1):
            meta, path = row.split(b"\t", 1)
            _, kind, blob = meta.decode().split()
            if kind != "blob" or (blob, path) in blobs:
                continue
            blobs.add((blob, path))
            where = location(f"{short}:", path, index, terms, found)
            scan(where, text(git("cat-file", "blob", blob, cwd=cwd)), terms, found)
    return found, f"{len(commits)} commits, {len(blobs)} files"


def check_worktree(terms, cwd=None):
    found, count = set(), 0
    root = git("rev-parse", "--show-toplevel", cwd=cwd).decode().rstrip("\n")
    paths = git("ls-files", "-coz", "--exclude-standard", cwd=root).split(b"\0")[:-1]
    for index, raw in enumerate(paths, 1):
        where = location("", raw, index, terms, found)
        # A tracked directory may itself have been replaced by a link.
        parent = os.open(root, os.O_RDONLY | os.O_DIRECTORY)
        try:
            *dirs, name = raw.split(b"/")
            for component in dirs:
                child = os.open(component, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
                os.close(parent)
                parent = child
            mode = os.stat(name, dir_fd=parent, follow_symlinks=False).st_mode
            if stat.S_ISLNK(mode):
                body = os.readlink(name, dir_fd=parent)
            elif stat.S_ISREG(mode):
                with os.fdopen(os.open(name, os.O_RDONLY | os.O_NOFOLLOW, dir_fd=parent), "rb") as handle:
                    body = handle.read()
            else:
                continue
        except FileNotFoundError:
            continue  # A tracked path deleted on disk.
        except OSError as error:
            sys.exit(f"privacy_check: cannot read {where} ({error.strerror}); check permissions and links")
        finally:
            os.close(parent)
        count += 1
        scan(where, text(body), terms, found)
    return found, f"{count} files on disk"


def report(found, scope):
    for level in ("strong", "weak"):
        rows = {}
        for _, kind, where, line in sorted(f for f in found if f[0] == level):
            rows.setdefault((where, kind), []).append(line)
        for (where, kind), lines in rows.items():
            more = "" if len(lines) <= 12 else f" and {len(lines) - 12} more"
            print(f"{level} {kind}: {where} line {', '.join(map(str, lines[:12]))}{more}")
        print(f"{level}: {sum(map(len, rows.values()))} matches in {scope}")
    return any(f[0] == "strong" for f in found)


def self_test():
    quote = '가상 "모임"\n반가워요 🌱'
    rules = json.dumps({"strong": {"room": ["가상 모임방", "TestRoom", quote], "id": ["89316"]},
                        "weak": {"sender": ["Zed"]}})
    terms = load_terms(rules)
    # A file export can join a name or ID to a counter with no separator.
    for name in ("TestRoom_notes", "prefix_TestRoom", "TestRoom7", "ArchiveTestRoom", "1893160"):
        hits = set()
        scan("(path)", name, terms, hits)
        assert {row[0] for row in hits} == {"strong"}, "embedded strong value"
    hits = set()
    scan("(path)", "Zed_notes NewZed Zed7", terms, hits)
    assert not hits, "weak ASCII values use word boundaries"

    date_terms = load_terms(json.dumps({
        "strong": {"id": ["2031-0", "2031-05-06", "2028-0", "05-07", "31-05"]},
        "weak": {"word": ["2028"]},
    }))
    dates = (
        "on 2031-05-07 ok", "2031-05-07T09:00", "2028-02-29", "2031-05-07T0",
        "2031-05-07.txt", "on (2031-05-07)", "2031-05-07/2031-05-08",
    )
    flagged = (
        "2031-0", "x 2031-0 y", "2031-05", "2031-0_notes", "2031-05-06",
        "2031-02-31", "2031-05-071", "a2031-05-07", "room-2031-05-07",
        "2031-05-07-room", "예시방2031-05-07", "2031-05-07예시방", "2031-02-29",
        "2031-05-07T", "2031-05-07_extra", "2031-05-07T예", "é2031-05-07",
        "2031-05-07é", "_2031-05-07", "2031-05-07한", "2031-05-07Té",
        "2031-05-07 2031-0", "2031-04-31", "2031-02-00", "2031-00-17",
        "2031-05-07_", "2031-05-07-", "2031-05-07t1", "2031-05-07T_",
        "2031-05-07T1 2031-05-06", "05-07", "31-05",
    )
    for sample in dates + flagged:
        hits = set()
        scan("(date)", sample, date_terms, hits)
        assert any(row[0] == "strong" for row in hits) == (sample in flagged), sample
        assert any(row[0] == "weak" for row in hits) == (sample == "2028-02-29"), sample

    with tempfile.TemporaryDirectory() as repo:
        def commit(name, body, message="step", email="t@example.com"):
            with open(os.path.join(repo, name), "w", encoding="utf-8") as handle:
                handle.write(body)
            git("add", "-A", cwd=repo)
            git("-c", "user.name=t", "-c", f"user.email={email}", "-c", "commit.gpgsign=false",
                "-c", "core.hooksPath=/dev/null", "commit", "-qm", message, cwd=repo)
        def strong(*revs):
            return any(f[0] == "strong" for f in check_commits(revs, terms, repo)[0])

        def check_cli(expected, *args):
            result = subprocess.run([sys.executable, "-I", os.path.abspath(__file__), "--terms", "-", *args],
                                    input=rules, cwd=repo, text=True, capture_output=True)
            assert result.returncode == expected, args
            assert "TestRoom" not in result.stdout + result.stderr, "raw path in report"

        git("init", "-q", cwd=repo)
        commit("a.txt", "clean, seen by Zed\n")
        clean = git("rev-parse", "HEAD", cwd=repo).decode().strip()
        assert not strong("HEAD"), "clean history"
        assert check_commits(["HEAD"], terms, repo)[0], "a weak match is listed"
        commit("a.txt", "x\n가상 모임방\n")
        assert strong("HEAD"), "leak in the tree"
        assert any(f[3] == 2 for f in check_worktree(terms, repo)[0]), "leak on disk"
        commit("a.txt", "clean again\n")
        assert strong("HEAD"), "a leak that a later commit removed"
        assert not strong("HEAD", "^HEAD~1"), "a clean range"
        commit("b.json", json.dumps({"t": "가상 모임방"}))
        assert strong("HEAD", "^HEAD~1"), "an escaped leak"
        commit("b.json", unicodedata.normalize("NFD", "가상 모임방"))
        assert strong("HEAD", "^HEAD~1"), "a decomposed leak"
        commit("b.json", "{}", "about 가상 모임방")
        assert strong("HEAD", "^HEAD~1"), "a leak in a message"
        commit("가상 모임방.txt", "")
        assert strong("HEAD", "^HEAD~1"), "a leak in a path"
        commit("escaped.json", "{\n" + json.dumps({"s": quote})[1:])
        subdir = os.path.join(repo, "sub")
        os.mkdir(subdir)
        hits, _ = check_commits(["HEAD"], terms, subdir)
        assert any(row[2].endswith(":escaped.json") and row[3] == 2 for row in hits)
        commit("plain", "test", email="TestRoom@example.invalid")
        hits, _ = check_commits(["HEAD~1..HEAD"], terms, repo)
        assert {row[3] for row in hits if row[2].endswith("(message)")} == {2, 4}
        commit("TestRoom_notes", "TestRoom")
        hits, _ = check_commits(["HEAD~1..HEAD"], terms, repo)
        assert any("(path " in row[2] and row[0] == "strong" for row in hits)
        check_cli(1, "--rev", "HEAD", "--rev", clean)
        check_cli(1, "--worktree")
        check_cli(2, "--rev", "HEAD", "--worktree")
        check_cli(2, "--rev", "HEAD", "--revs-file", "plain")

    with tempfile.TemporaryDirectory() as repo:
        git("init", "-q", cwd=repo)
        with tempfile.TemporaryDirectory() as outside:
            target = os.path.join(outside, "safe")
            with open(target, "w", encoding="utf-8") as handle:
                handle.write("TestRoom")
            os.symlink(target, os.path.join(repo, "outside"))
            assert not check_worktree(terms, repo)[0], "followed a symlink"
            os.symlink("TestRoom_missing", os.path.join(repo, "dangling"))
            os.symlink("missing", os.path.join(repo, "TestRoom_link"))
            hits, _ = check_worktree(terms, repo)
            assert len(hits) == 2 and all("TestRoom" not in hit[2] for hit in hits)
    print("privacy_check: self-test passed")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--terms", help="JSON term list outside the repository, or - for standard input")
    scope = parser.add_mutually_exclusive_group()
    scope.add_argument("--rev", nargs="+", action="extend", help="git rev-list arguments; write exclusions as ^REV")
    scope.add_argument("--revs-file", action="append", help="read git rev-list arguments, one per line")
    scope.add_argument("--worktree", action="store_true")
    scope.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    if not args.terms:
        parser.error("--terms is required")
    if args.terms == "-":
        raw = sys.stdin.read()
    else:
        with open(args.terms, encoding="utf-8") as handle:
            raw = handle.read()
    revs = args.rev or []
    for filename in args.revs_file or []:
        with open(filename, encoding="utf-8") as handle:
            revs.extend(handle.read().splitlines())
    terms = load_terms(raw)
    found, description = check_worktree(terms) if args.worktree else check_commits(revs or ["HEAD"], terms)
    return report(found, description)


if __name__ == "__main__":
    sys.exit(main())
