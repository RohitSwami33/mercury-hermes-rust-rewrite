#!/usr/bin/env python3
"""Check desktop Chinese translations and literal Rust calls, including tests."""
import itertools
import json
from pathlib import Path
import re
import sys

CATALOG = Path("crates/desktop/assets/zh.json")
STRING = r'"(?:[^"\\]|\\.)*"'
# Skip comments and strings containing examples of calls.
CALLS = re.compile(
    r'//[^\n]*|/\*.*?\*/|\br(?P<h>#*)".*?"(?P=h)|' + STRING
    + r"""|'(?:[^'\\\n]|\\.)'|(?P<tr>\btr\s*\()|(?P<fmt>\btr_format!\s*[\[({])""", re.S
)
DIRECT = re.compile(r'\s*(' + STRING + r')\s*,?\s*\)', re.S)
FORMAT = re.compile(r'\s*' + r'\s*,\s*'.join(['(' + STRING + ')'] * 3), re.S)


def decode(literal):
    """Decode Rust string escapes, including Unicode and line continuations."""
    def escape(match):
        code = match[1]
        if code.startswith("u{"):
            return chr(int(code[2:-1], 16))
        if code.startswith("x"):
            return chr(int(code[1:], 16))
        if code.startswith("\n"):
            return ""
        return {"n": "\n", "r": "\r", "t": "\t", "0": "\0"}.get(code, code)
    return re.sub(r'\\(u\{[\da-fA-F_]+\}|x[\da-fA-F]{2}|\n\s*|.)', escape, literal[1:-1])


def fields(text):
    # Rust permits reordering {} arguments as {1}, {0}. Plurals are English-only.
    positions = itertools.count()
    return sorted(
        (field[1] or str(next(positions)), field[2] or "")
        for field in re.finditer(r"{{|}}|{([^{}:]*)(:[^{}]*)?}", text)
        if field[1] not in (None, "plural")
    )


def main():
    rows = json.loads(CATALOG.read_text(encoding="utf-8"))
    if not isinstance(rows, list) or not rows:
        sys.exit(f"{CATALOG}: expected a nonempty array of translations")
    catalog = {}
    previous = ""
    for i, row in enumerate(rows, 1):
        if not isinstance(row, list) or len(row) != 3 or not all(
            isinstance(s, str) and s.strip() for s in row
        ):
            sys.exit(f"{CATALOG}: row {i} must contain three nonempty strings")
        key, simplified, traditional = row
        if key <= previous:
            sys.exit(f"{CATALOG}: duplicate or out-of-order key at row {i}: {key!r}")
        catalog[key] = (simplified, traditional)
        previous = key
    if catalog.get("Settings") != ("设置", "設定"):
        sys.exit(f"{CATALOG}: expected Settings in Simplified then Traditional Chinese")

    errors = []
    direct = formats = 0
    for path in sorted(Path("crates").rglob("*.rs")):
        source = path.read_text(encoding="utf-8")
        for call in CALLS.finditer(source):
            if call["tr"]:
                match = DIRECT.match(source, call.end())
                if not match:  # Dynamic keys are covered by application tests.
                    continue
                direct += 1
                key = decode(match[1])
                if key in catalog:
                    continue
                error = f"missing Chinese catalog key {key!r}"
            elif call["fmt"]:
                formats += 1
                match = FORMAT.match(source, call.end())
                if not match:
                    error = "expected three tr_format! literal strings"
                else:
                    en, cn, tw = map(decode, match.groups())
                    if all(s.strip() for s in (en, cn, tw)) and (
                        fields(en) == fields(cn) == fields(tw)
                    ):
                        continue
                    error = f"empty translation or mismatched format fields for {en!r}"
            else:
                continue
            line = source.count("\n", 0, call.start()) + 1
            errors.append(f"{path}:{line}: {error}")
    if errors:
        sys.exit("\n".join(errors))
    if not direct or not formats:
        sys.exit("No tr or tr_format! calls found. Run from the repository root.")
    print(f"Chinese catalog: {len(catalog)} keys, {direct} literal calls, {formats} format calls checked.")


if __name__ == "__main__":
    main()
