"""Mutation input for Mercury PR #470 only. Compare Rust outside translation wrappers."""
import difflib
import json
import re
import sys
import subprocess
from pathlib import Path


# Keep literals (including escapes) whole. Preserve punctuation and every argument.
TOKEN = re.compile(r'r(#+)".*?"\1|"(?:[^"\\]|\\.)*"|//[^\n]*|\w+|::|[^\s]', re.S)


def normalized(lines):
    tokens = []
    for i, line in enumerate(lines):
        tokens.extend((m[0], i) for m in TOKEN.finditer(line))
    out = []
    close = []
    i = 0
    while i < len(tokens):
        t, row = tokens[i]
        if t == 'tr_format' and i+7 < len(tokens):
            args = [s for s, _ in tokens[i+1:i+8]]
            if args[:2] == ['!', '('] and args[3::2] == [',', ','] and all(s.startswith('"') for s in args[2::2]):
                if [s for s, _ in out[-2:]] == ['crate', '::']:
                    del out[-2:]
                out.extend([('format', row), tokens[i+1], tokens[i+2], tokens[i+3]])
                close.append(False)
                i += 8
                continue
        if t == 'tr' and i+1 < len(tokens) and tokens[i+1][0] == '(':
            if [s for s, _ in out[-4:]] == ['crate', '::', 'i18n', '::']:
                del out[-4:]
            close.append(True)
            i += 2
            continue
        if t == '(':
            close.append(False)
        if t == ')' and close and close.pop():
            i += 1
            continue
        out.append((t, row))
        i += 1
    return out


def changed(old, new):
    before, after = normalized(old), normalized(new)
    a, b = ([s for s, _ in ts] for ts in (before, after))
    # Retain ambiguous or incomplete strings, and real deletion boundaries.
    if '"' in a or '"' in b or before and not after:
        return set(range(len(new)))
    if a == b:
        return set()
    rows = set()
    for op, _, _, start, end in difflib.SequenceMatcher(None, a, b, autojunk=False).get_opcodes():
        if op == 'equal':
            continue
        if op == 'delete':
            rows.update(r for _, r in after[max(0, start-1):start+1])
        else:
            rows.update(r for _, r in after[start:end])
    return rows


def filtered(diff):
    for file in re.split(r'(?m)(?=^diff --git )', diff):
        header, *hunks = re.split(r'(?m)(?=^@@ )', file)
        keep = []
        for hunk in hunks:
            match = re.match(r'@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@', hunk)
            _, *lines = hunk.splitlines(keepends=True)
            old = [s[1:] for s in lines if s.startswith('-')]
            new = [s[1:] for s in lines if s.startswith('+')]
            if not match or not new or not old or len(lines) != len(old) + len(new):
                keep.append(hunk)
                continue
            start, target = map(int, match.groups())
            # Point cargo-mutants at exact lines in the postimage, without
            # treating every preceding line as a deletion during replacements.
            for i in sorted(changed(old, new)):
                keep.append(f'@@ -{start-1},0 +{target+i},1 @@\n+{new[i]}')
        if keep:
            yield header
            yield from keep


def shards(mutants):
    # Discovery includes cfg-disabled functions. Only native speech differs by OS.
    voice = "crates/desktop/src/voice.rs"
    system = "crates/desktop/src/voice/system.rs"
    source = Path(system).read_text(encoding="utf-8")
    windows = set()
    for block in re.finditer(r'(?ms)^([ \t]*)#\[cfg\(target_os = "windows"\)\]\n.*?^\1}', source):
        first = source.count("\n", 0, block.start()) + 1
        windows.update(range(first, first + block[0].count("\n") + 1))
    native = {"macos-15": set(), "windows-2022": set()}
    for m in mutants:
        path, line = m["file"], m["span"]["start"]["line"]
        site = f"{re.escape(path)}:{line}:"
        if path == voice and m["function"]["function_name"].startswith("mac::"):
            native["macos-15"].add(site)
        if path == system and line in windows:
            native["windows-2022"].add(site)
    if not all(native.values()):
        raise ValueError("Expected Windows and macOS speech changes")
    jobs = []
    total = 0
    for os, sites in {**native, "ubuntu-24.04": set.union(*native.values())}.items():
        shared = os == "ubuntu-24.04"
        pattern = "^(" + "|".join(sorted(sites)) + ")"
        selected = re.compile(pattern)
        count = sum(bool(selected.match(m["name"])) != shared for m in mutants)
        if not count:
            raise ValueError(f"Missing mutations on {os}")
        total += count
        n = min(24, (count + 15) // 16)
        print(f"{os}: {count} mutations in {n} jobs", file=sys.stderr)
        for i in range(n):
            jobs.append(dict(os=os, count=count, pattern=pattern, shard=f"{i}/{n}",
                             filter="--exclude-re" if shared else "--re"))
    if total != len(mutants):
        raise ValueError("Platform selection did not partition the mutation list")
    return jobs


if __name__ == "__main__":
    if sys.argv[1:] == ["--shards"]:
        print(json.dumps(shards(json.load(sys.stdin)), separators=(",", ":")))
    else:
        diff = subprocess.check_output(["git", "diff", "-U0", sys.argv[1], "HEAD", "--", "*.rs"])
        sys.stdout.buffer.write("".join(filtered(diff.decode("utf-8"))).encode("utf-8"))
