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
import json
import os
import re
import subprocess
import sys
import tempfile
import unicodedata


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
                if value.isascii():
                    pattern = rf"(?<![A-Za-z0-9_]){pattern}(?![A-Za-z0-9_])"
                terms.append((level, kind, value, re.compile(pattern)))
    if not any(level == "strong" for level, *_ in terms):
        sys.exit("privacy_check: the term list has no strong values; refusing to report a clean result")
    return terms


def scan(where, body, terms, found):
    # A JSON or source file may hold a value escaped; \u text is read as well.
    decoded = re.sub(r"\\u\{?([0-9a-fA-F]{4})\}?", lambda m: chr(int(m[1], 16)), body)
    for version in {body, unicodedata.normalize("NFC", decoded)}:
        for level, kind, value, pattern in terms:
            if value in version:
                for match in pattern.finditer(version):
                    found.add((level, kind, where, version.count("\n", 0, match.start()) + 1))


def check_commits(revs, terms, cwd=None):
    found, blobs, commits = set(), set(), git("rev-list", *revs, cwd=cwd).decode().split()
    for commit in commits:
        short = commit[:9]
        scan(f"{short} (message)", text(git("log", "-1", "--format=%an%n%cn%n%B", commit, cwd=cwd)), terms, found)
        for row in git("ls-tree", "-r", "-z", commit, cwd=cwd).split(b"\0")[:-1]:
            meta, path = row.split(b"\t", 1)
            _, kind, blob = meta.decode().split()
            path = text(path)
            if kind != "blob" or (blob, path) in blobs:
                continue
            blobs.add((blob, path))
            scan(f"{short} (path)", path, terms, found)
            scan(f"{short}:{path}", text(git("cat-file", "blob", blob, cwd=cwd)), terms, found)
    return found, f"{len(commits)} commits, {len(blobs)} files"


def check_worktree(terms, cwd=None):
    found, count = set(), 0
    root = cwd or git("rev-parse", "--show-toplevel").decode().strip()
    for raw in git("ls-files", "-coz", "--exclude-standard", cwd=root).split(b"\0")[:-1]:
        path = os.path.join(root, os.fsdecode(raw))
        if os.path.isfile(path):
            count += 1
            scan("(path)", text(raw), terms, found)
            with open(path, "rb") as handle:
                scan(text(raw), text(handle.read()), terms, found)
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
    terms = load_terms(json.dumps({"strong": {"room": ["가상 모임방"]}, "weak": {"sender": ["Zed"]}}))
    with tempfile.TemporaryDirectory() as repo:
        def commit(name, body, message="step"):
            with open(os.path.join(repo, name), "w", encoding="utf-8") as handle:
                handle.write(body)
            git("add", "-A", cwd=repo)
            git("-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false",
                "-c", "core.hooksPath=/dev/null", "commit", "-qm", message, cwd=repo)
        def strong(*revs):
            return any(f[0] == "strong" for f in check_commits(revs, terms, repo)[0])
        git("init", "-q", cwd=repo)
        commit("a.txt", "clean, seen by Zed\n")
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
    print("privacy_check: self-test passed")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--terms", help="JSON term list outside the repository, or - for standard input")
    parser.add_argument("--rev", nargs="+", default=["HEAD"], help="git rev-list arguments; write exclusions as ^REV")
    parser.add_argument("--revs-file", help="read the git rev-list arguments from this file, one per line")
    parser.add_argument("--worktree", action="store_true")
    parser.add_argument("--self-test", action="store_true")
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
    if args.revs_file:
        with open(args.revs_file, encoding="utf-8") as handle:
            args.rev = handle.read().split()
    terms = load_terms(raw)
    found, scope = check_worktree(terms) if args.worktree else check_commits(args.rev, terms)
    return report(found, scope)


if __name__ == "__main__":
    sys.exit(main())
