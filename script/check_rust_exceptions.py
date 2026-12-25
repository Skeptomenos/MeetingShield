"""Keep local lint overrides reviewable, including inactive cfg branches."""
from pathlib import Path
import re
import sys


APP = Path(__file__).resolve().parents[1]
# The picker deliberately returns no error payload. Remove this exception with the attribute.
PICKER = """#[allow(clippy::result_unit_err)]
#[cfg(not(test))]
pub(crate) fn pick() -> Result<Option<Vec<u8>>, ()> {
    pick_with(&Dialog)
}"""

# Keep offsets into the original source for diagnostics and the exact picker identity.
# Match characters only with a closing quote: 'a and 'static are lifetimes.
TOKEN = re.compile(
    r'(?P<space>\s+|//[^\n]*)|(?P<block>/\*)'
    r'|(?P<raw>[bc]?r(?P<hashes>#{0,255})")'
    r'|(?P<string>[bc]?"(?:[^"\\]|\\.)*")'
    r"|(?P<char>b?'(?:[^'\\\n]|\\(?:x\w\w|u\{[\w_]+\}|.))')"
    r'|(?P<ident>(?:r#)?\w+)|.',
    re.S,
)
BLOCK_EDGE = re.compile(r"/\*|\*/")


def tokens(source):
    pos = 0
    while pos < len(source):
        match = TOKEN.match(source, pos)
        pos = match.end()
        if match.lastgroup == "space":
            continue
        if match.lastgroup == "block":
            depth = 1
            for edge in BLOCK_EDGE.finditer(source, pos):
                depth += 1 if edge[0] == "/*" else -1
                if not depth:
                    pos = edge.end()
                    break
            else:
                raise SystemExit("unterminated Rust block comment")
            continue
        if match.lastgroup == "raw":
            end = '"' + match["hashes"]
            close = source.find(end, pos)
            if close < 0:
                raise SystemExit("unterminated Rust raw string")
            pos = close + len(end)
        if match.lastgroup in ("raw", "string", "char"):
            yield "literal", match.start()
        else:
            yield match[0].removeprefix("r#"), match.start()


def suppressions(source):
    # Only an attribute head or a cfg_attr argument after its predicate can
    # introduce a lint. Track delimiter depth so nested commas stay local.
    stack = []
    previous = before = None
    hash_offset = None
    head = False
    for token, offset in tokens(source):
        if token == "[" and (previous == "#" or (previous == "!" and before == "#")):
            stack.append(("attribute", hash_offset))
            head = True
        elif token in ("(", "[", "{"):
            if head and previous in ("allow", "expect"):
                yield stack[-1][1]
            if head and previous == "cfg_attr":
                stack.append(("cfg_attr", stack[-1][1]))
            else:
                stack.append(("group", None))
            head = False
        elif token in (")", "]", "}"):
            if stack:
                stack.pop()
            head = False
        elif token == ",":
            head = bool(stack and stack[-1][0] == "cfg_attr")
        else:
            head = head and token in ("allow", "expect", "cfg_attr")
        if token == "#":
            hash_offset = offset
        before, previous = previous, token


def check(root, picker_required):
    remaining = picker_required
    paths = list(root.glob("*.rs"))
    for folder in ("src", "tests", "rune-tests", "examples", "benches", "bin"):
        paths.extend((root / folder).rglob("*.rs"))
    for path in sorted(paths):
        source = path.read_text(encoding="utf-8")
        for offset in suppressions(source):
            if (remaining and path == root / "src/native/desktop_json.rs"
                    and source.startswith(PICKER, offset)):
                remaining = False
                continue
            line = source.count("\n", 0, offset) + 1
            raise SystemExit(f"{path}:{line}: unexpected lint suppression")
    if remaining:
        raise SystemExit("Remove stale picker lint exception or review changed identity")


if __name__ == "__main__":
    package = Path(sys.argv[1]).resolve().parent
    check(package, package == APP)
