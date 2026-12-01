"""Checks the UI translation tables.

Collects every key the app passes to `tr("...")` / `trf("...")` (plus the role permission labels
from reaper-core) and reports, per language file in src/lang/, which keys are missing and which
entries are no longer used.

    python apps/reaper-desktop/check_i18n.py            # summary
    python apps/reaper-desktop/check_i18n.py --missing  # also list the missing keys
    python apps/reaper-desktop/check_i18n.py --json out.json  # missing keys per language as JSON
Exit code 1 if any language misses a key.
"""
import json
import pathlib
import re
import sys

HERE = pathlib.Path(__file__).resolve().parent
SRC = HERE / "src"
CORE_SERVER = HERE.parent.parent / "crates" / "reaper-core" / "src" / "server.rs"

ESC = {"n": "\n", "t": "\t", "r": "\r", "0": "\0", "\\": "\\", '"': '"', "'": "'"}


def read_literal(s, i):
    """Rust string literal starting at s[i] -> (value, end index) or None."""
    if s[i] == "r":
        m = re.match(r'r(#*)"', s[i:])
        if not m:
            return None
        hashes = m.group(1)
        start = i + len(m.group(0))
        end = s.index('"' + hashes, start)
        return s[start:end], end + 1 + len(hashes)
    if s[i] != '"':
        return None
    out, j = [], i + 1
    while True:
        c = s[j]
        if c == '"':
            return "".join(out), j + 1
        if c == "\\":
            n = s[j + 1]
            if n == "u":
                k = s.index("}", j)
                out.append(chr(int(s[j + 3:k], 16)))
                j = k + 1
                continue
            if n == "x":
                out.append(chr(int(s[j + 2:j + 4], 16)))
                j += 4
                continue
            if n == "\n":  # line continuation: skip the newline and leading whitespace
                j += 2
                while s[j] in " \t\r\n":
                    j += 1
                continue
            out.append(ESC[n])
            j += 2
            continue
        out.append(c)
        j += 1


def used_keys():
    keys = {}
    for f in sorted(SRC.glob("*.rs")):
        text = f.read_text(encoding="utf-8")
        for m in re.finditer(r"(?<![\w.])trf?\(\s*", text):
            i = m.end()
            line_start = text.rfind("\n", 0, m.start()) + 1
            if "//" in text[line_start:m.start()]:
                continue  # in a comment
            lit = read_literal(text, i)
            if lit:
                keys.setdefault(lit[0], f"{f.name}:{text.count(chr(10), 0, i) + 1}")
    core = CORE_SERVER.read_text(encoding="utf-8")
    block = core[core.index("pub const LIST"):]
    block = block[:block.index("];")]
    for m in re.finditer(r'\(\w+,\s*', block):
        lit = read_literal(block, m.end())
        if lit:
            keys.setdefault(lit[0], "reaper-core server.rs perm::LIST")
    return keys


def table(path):
    text = path.read_text(encoding="utf-8")
    entries, i = {}, 0
    while True:
        m = re.compile(r'\(\s*(?=r?#*")').search(text, i)
        if not m:
            break
        k = read_literal(text, m.end())
        j = re.compile(r'\s*,\s*').match(text, k[1]).end()
        v = read_literal(text, j)
        entries[k[0]] = v[0]
        i = v[1]
    return entries


def placeholders(s):
    return sorted(set(re.findall(r"\{[a-zA-Z_0-9]+\}", s)))


def main():
    keys = used_keys()
    report, bad = {}, False
    print(f"{len(keys)} keys used by the app")
    for f in sorted((SRC / "lang").glob("*.rs")):
        if f.stem == "mod":
            continue
        t = table(f)
        missing = [k for k in keys if k not in t]
        unused = [k for k in t if k not in keys]
        ph = [k for k in t if k in keys and placeholders(k) != placeholders(t[k])]
        report[f.stem] = missing
        bad |= bool(missing)
        print(f"{f.stem:4} {len(t):5} entries  missing {len(missing):4}  unused {len(unused):4}  placeholder mismatch {len(ph)}")
        if "--missing" in sys.argv:
            for k in missing:
                print("    -", repr(k), keys[k])
            for k in ph:
                print("    ! placeholders", repr(k), "->", repr(t[k]))
    if "--json" in sys.argv:
        out = sys.argv[sys.argv.index("--json") + 1]
        pathlib.Path(out).write_text(json.dumps({"keys": list(keys), "missing": report}, ensure_ascii=False, indent=1), encoding="utf-8")
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
