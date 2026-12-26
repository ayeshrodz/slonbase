#!/usr/bin/env python3
"""Checks the shape of the Rust code in src/ (docs/plans/2.9.0.md, item 1.1):

  upward imports   a module uses one from a layer listed below its own (LAYERS)
  long functions   more than 100 lines, without comments, blank lines and unit tests
  long files       more than 1,200 lines, everything included

What breaks these rules today is listed in .github/structure-baseline. The check fails on
something that isn't listed, and on a listed line that is no longer needed, so the list only
gets shorter.

  scripts/check-structure.py            check against the baseline
  scripts/check-structure.py --report   the figures, and what is over the limits
  scripts/check-structure.py --write    write the baseline again from the code as it is
"""
import argparse
import collections
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
BASELINE = ".github/structure-baseline"
MAX_FUNCTION_LINES = 100
MAX_FILE_LINES = 1200
CRATE = "slonbase"

# The layers, lowest first: a module may use its own layer and the ones before it. A module is
# named by its path (`records::otp`); one that isn't named belongs where its parent does. A
# top-level module that isn't here fails the check, so that a new one is given a layer.
LAYERS = [
    ("base", "base error ids datetime ip fsutil geo cron paging validation templating service_status"),
    ("sql", "sql"),
    ("db", "db connections tls"),
    ("config, settings", "config secrets passwords settings"),
    ("schema", "schema collections migrations"),
    ("filter", "filter picker excerpt"),
    ("core", "core cluster ledger count_cache detach nest origin"),
    ("records", "records assets topics"),
    ("auth", "auth records::auth_api records::auth_hooks records::otp records::oauth2_api oauth2 "
             "roles superusers policy"),
    ("outbound", "http mail services s3 storage"),
    ("jobs", "queue jobs scheduler cron_jobs automations templates events matviews"),
    ("ops", "ops backups backup_crypt import_pb projects status storage_info fleet logs metrics "
            "warnings sql_console"),
    ("realtime, hooks, js", "realtime hooks js extensions"),
    ("http", "server http_policy guard extract request_body ui setup"),
    ("app, cli", "app cli lib main"),
]

LAYER_OF = {tuple(m.split("::")): i for i, (_, names) in enumerate(LAYERS) for m in names.split()}

TOKEN = re.compile(
    r"""
    (?P<space>\s+)
  | (?P<line_comment>//[^\n]*)
  | (?P<block_comment>/\*)
  | (?P<raw_str>[bc]?r(?P<hashes>\#*)"(?:.|\n)*?"(?P=hashes))
  | (?P<str>[bc]?"(?:\\(?:.|\n)|[^"\\])*")
  | (?P<char>b?'(?:\\[^\n]+?|[^'\\\n])')
  | (?P<lifetime>'\w+)
  | (?P<ident>(?:r\#)?[^\W\d]\w*)
  | (?P<num>\d\w*)
  | (?P<punct>::|\.\.|.)
    """,
    re.VERBOSE,
)


class Token(str):
    """A token's text, with its kind and the lines it starts and ends on."""

    def __new__(cls, text, kind, line):
        token = super().__new__(cls, text)
        token.kind = kind
        token.line = line
        token.end = line + text.count("\n")
        return token


def tokenize(source):
    """The tokens of Rust source, without comments."""
    tokens, position, line = [], 0, 1
    while position < len(source):
        match = TOKEN.match(source, position)
        kind, end = match.lastgroup, match.end()
        if kind == "block_comment":
            # block comments nest
            depth = 1
            for mark in re.compile(r"/\*|\*/").finditer(source, end):
                depth += 1 if mark.group() == "/*" else -1
                if depth == 0:
                    end = mark.end()
                    break
            else:
                end = len(source)
        elif kind not in ("space", "line_comment"):
            text = match.group()
            if kind == "ident":
                text = text.removeprefix("r#")
            tokens.append(Token(text, kind, line))
        line += source.count("\n", position, end)
        position = end
    return tokens


OPENING = {"(": ")", "[": "]", "{": "}"}
CLOSING = set(OPENING.values())


def closing(tokens, start):
    """The index of the bracket that closes the one at `start`."""
    depth = 0
    for i in range(start, len(tokens)):
        if tokens[i] in OPENING:
            depth += 1
        elif tokens[i] in CLOSING:
            depth -= 1
            if depth == 0:
                return i
    return len(tokens) - 1


def requires_test(predicate):
    """Whether a `cfg` predicate (its tokens) can only hold in a test build."""
    if predicate == ["test"]:
        return True
    if len(predicate) < 3 or predicate[0] not in ("all", "any"):
        return False
    parts, start, depth = [], 2, 0
    for i in range(2, len(predicate) - 1):
        if predicate[i] in OPENING:
            depth += 1
        elif predicate[i] in CLOSING:
            depth -= 1
        elif predicate[i] == "," and depth == 0:
            parts.append(predicate[start:i])
            start = i + 1
    parts.append(predicate[start:len(predicate) - 1])
    results = [requires_test(p) for p in parts if p]
    return any(results) if predicate[0] == "all" else bool(results) and all(results)


def is_test_attribute(body):
    if body[:2] == ["cfg", "("]:
        return requires_test(body[2:-1])
    # #[test], #[tokio::test], #[tokio::test(flavor = "multi_thread")]
    path = body[: body.index("(")] if "(" in body else body
    return bool(path) and path[-1] == "test"


def item_end(tokens, start):
    """The index after the item, statement, field or arm that begins at `start`."""
    i = start
    while i < len(tokens) and tokens[i] == "#":
        i = closing(tokens, i + 1) + 1
    # the keyword that says what it is, past the modifiers
    j = i
    while j < len(tokens):
        if tokens[j] == "pub":
            j += 1
            if j < len(tokens) and tokens[j] == "(":
                j = closing(tokens, j) + 1
        elif tokens[j] in ("async", "unsafe", "extern") or tokens[j].kind == "str":
            j += 1
        elif tokens[j] == "const" and tokens[j + 1 : j + 2] == ["fn"]:
            j += 1
        else:
            break
    keyword = tokens[j] if j < len(tokens) else ""
    only_semicolon = keyword in ("let", "const", "static", "use", "type")
    block_item = keyword in ("fn", "mod", "impl", "trait", "struct", "enum", "union", "macro_rules", "{")
    while i < len(tokens):
        token = tokens[i]
        if token in OPENING:
            end = closing(tokens, i)
            if token == "{" and not only_semicolon and tokens[end + 1 : end + 2] != ["="]:
                return end + 2 if tokens[end + 1 : end + 2] in ([";"], [","]) else end + 1
            i = end + 1
            continue
        if token in CLOSING:
            return i
        if token == ";" or (token == "," and not only_semicolon and not block_item):
            return i + 1
        i += 1
    return i


def without_tests(tokens):
    """The tokens outside unit tests, and the names of the modules declared only for them
    (`#[cfg(test)] mod name;`, whose file is a test too)."""
    kept, test_files, i = [], [], 0
    while i < len(tokens):
        inner = tokens[i : i + 2] == ["#", "!"]
        bracket = i + 2 if inner else i + 1
        if tokens[i] == "#" and tokens[bracket : bracket + 1] == ["["]:
            end = closing(tokens, bracket)
            if is_test_attribute(tokens[bracket + 1 : end]):
                if inner:
                    return [], test_files
                after = item_end(tokens, end + 1)
                item = tokens[end + 1 : after]
                if "mod" in item and item[-1:] == [";"]:
                    test_files.append(str(item[item.index("mod") + 1]))
                i = after
                continue
            kept.extend(tokens[i : end + 1])
            i = end + 1
            continue
        kept.append(tokens[i])
        i += 1
    return kept, test_files


def impl_name(header):
    """The type an `impl` block is for, from the tokens between `impl` and its brace."""
    depth, names = 0, []
    for i, token in enumerate(header):
        if token == "<":
            depth += 1
        elif token == ">" and header[i - 1] != "-":
            depth -= 1
        elif depth == 0:
            if token == "for":
                names = []
            elif token == "where":
                break
            elif token.kind == "ident" and token not in ("dyn", "mut"):
                names.append(str(token))
    return names[-1] if names else "impl"


class File:
    """One source file: its module, its tokens, its functions and the inline module each
    token is in."""

    def __init__(self, path, source):
        self.path = path
        parts = list(pathlib.PurePosixPath(path).with_suffix("").parts[1:])
        if parts[-1] == "mod" or parts in (["lib"], ["main"]):
            parts.pop()
        self.module = tuple(parts)
        self.lines = source.count("\n") + (not source.endswith("\n") and bool(source))
        self.tokens, self.test_files = without_tests(tokenize(source))
        written = source.split("\n")
        self.modules = {self.module}
        self.scope_of = []  # the module of each token
        self.functions = []  # (qualified name, lines)
        self._walk(written)

    def _walk(self, written):
        tokens = self.tokens
        opening = {}  # index of a `{` -> (kind, name, first line)
        stack = []  # one entry per open brace: (kind, name, first line) or None
        module = self.module
        for i, token in enumerate(tokens):
            following = tokens[i + 1] if i + 1 < len(tokens) else None
            named = following is not None and following.kind == "ident"
            if token == "mod" and named and tokens[i + 2 : i + 3] == ["{"]:
                opening[i + 2] = ("mod", str(following), token.line)
            elif token == "trait" and named:
                self._scope(opening, i, ("trait", str(following), token.line))
            elif token == "impl" and (i == 0 or tokens[i - 1] in ("{", "}", ";", "]", "unsafe")):
                brace = self._body(i)
                if brace is not None:
                    opening[brace] = ("impl", impl_name(tokens[i + 1 : brace]), token.line)
            elif token == "fn" and named:
                self._scope(opening, i, ("fn", str(following), token.line))
            elif token == "{":
                scope = opening.get(i)
                stack.append(scope)
                if scope and scope[0] == "mod":
                    module += (scope[1],)
                    self.modules.add(module)
            elif token == "}" and stack:
                scope = stack.pop()
                if scope and scope[0] == "mod":
                    module = module[:-1]
                elif scope and scope[0] == "fn":
                    name = "::".join([s[1] for s in stack if s] + [scope[1]])
                    start = self._first_token_on(scope[2], i)
                    lines = set()
                    for t in tokens[start : i + 1]:
                        lines.update(range(t.line, t.end + 1))
                    count = sum(1 for n in lines if written[n - 1].strip())
                    self.functions.append((name, count))
            self.scope_of.append(module)

    def _first_token_on(self, line, end):
        while end and self.tokens[end - 1].line >= line:
            end -= 1
        return end

    def _body(self, start):
        """The `{` that opens the body of the item at `start`, if it has one."""
        i = start + 1
        while i < len(self.tokens):
            token = self.tokens[i]
            if token == "{":
                return i
            if token == ";" or token in CLOSING:
                return None
            i = closing(self.tokens, i) + 1 if token in OPENING else i + 1
        return None

    def _scope(self, opening, start, scope):
        brace = self._body(start)
        if brace is not None:
            opening[brace] = scope


def use_tree(tokens, i, prefix, leaves):
    """Reads one tree of a `use` declaration from `i` into `leaves` as (path, name it is
    imported as), and returns the index after it."""
    path = list(prefix)
    if tokens[i : i + 1] == ["::"] and not path:
        path.append("::")  # another crate
        i += 1
    while i < len(tokens):
        token = tokens[i]
        if token == "{":
            i += 1
            while i < len(tokens) and tokens[i] != "}":
                i = use_tree(tokens, i, path, leaves)
                if tokens[i : i + 1] == [","]:
                    i += 1
            return i + 1
        if token == "*":
            leaves.append((path, None))
            return i + 1
        if token == "$":
            i += 1
            continue
        if not (token == "self" and path):
            path.append(str(token))
        i += 1
        if tokens[i : i + 1] != ["::"]:
            break
        i += 1
    name = path[-1] if path else None
    if tokens[i : i + 1] == ["as"]:
        name = str(tokens[i + 1])
        i += 2
    leaves.append((path, name))
    return i


class Crate:
    def __init__(self, sources):
        """`sources`: the text of every .rs file, by its path from the repository root."""
        files = [File(path, text) for path, text in sorted(sources.items())]
        tests = {f.module + (name,) for f in files for name in f.test_files}
        self.files = [f for f in files if not any(f.module[: len(t)] == t for t in tests)]
        self.lines = {f.path: f.lines for f in files}
        self.modules = {()}
        for f in self.files:
            for module in f.modules:
                self.modules.update(module[:n] for n in range(1, len(module) + 1))
        self.children = collections.defaultdict(set)
        for module in self.modules:
            if module:
                self.children[module[:-1]].add(module[-1])

    def resolve(self, path, module, imported):
        """The module a path written in `module` leads into, or None for another crate."""
        first, rest = path[0], path[1:]
        if first in ("crate", CRATE):
            target = ()
        elif first == "self":
            target = module
        elif first == "super":
            target = module[:-1]
            while rest and rest[0] == "super":
                target, rest = target[:-1], rest[1:]
        elif first in self.children[module]:
            target = module + (first,)
        elif first in imported.get(module, {}):
            target = imported[module][first]
        else:
            return None
        for segment in rest:
            if target + (segment,) not in self.modules:
                break
            target += (segment,)
        return target

    def references(self):
        """Every (file, module of the file, module it uses) in the code."""
        for f in self.files:
            yield from self._file_references(f)

    def _file_references(self, f):
        tokens = f.tokens
        imported = collections.defaultdict(dict)  # module -> name -> module it was imported for
        in_use = set()
        uses = []
        for i, token in enumerate(tokens):
            if token == "use" and token.kind == "ident" and tokens[i + 1 : i + 2] != ["<"]:
                leaves = []
                end = use_tree(tokens, i + 1, [], leaves)
                in_use.update(range(i, end))
                uses.append((f.scope_of[i], leaves))
        # an import may name another one, in any order
        for _ in range(2):
            for module, leaves in uses:
                for path, name in leaves:
                    target = self.resolve(path, module, imported) if path else None
                    # (a path that ends at a module, not at an item in one)
                    if target and name and target[-1] == path[-1]:
                        imported[module][name] = target
        for module, leaves in uses:
            targets = {self.resolve(path, module, imported) for path, _ in leaves if path}
            for target in targets - {None}:
                yield f, target

        for i, token in enumerate(tokens):
            if i in in_use or token.kind != "ident" or tokens[i + 1 : i + 2] != ["::"]:
                continue
            # not the middle of a path, nor a method or field
            if i and tokens[i - 1] in ("::", "."):
                continue
            # `pub(in crate::a)` says who sees an item, not what it uses
            if i and tokens[i - 1] == "in" and tokens[i - 3 : i - 1] == ["pub", "("]:
                continue
            path, j = [str(token)], i + 1
            while tokens[j : j + 1] == ["::"] and j + 1 < len(tokens) and tokens[j + 1].kind == "ident":
                path.append(str(tokens[j + 1]))
                j += 2
            module = f.scope_of[i]
            target = self.resolve(path, module, imported)
            if target is None:
                continue
            first = path[0]
            if first in imported[module] and first not in self.children[module]:
                # the import was counted, unless the path goes on into another layer
                if unit(target) == unit(imported[module][first]):
                    continue
            yield f, target


def unit(module):
    """The part of a module path that LAYERS names: what an import counts against."""
    for n in range(len(module), 0, -1):
        if module[:n] in LAYER_OF:
            return module[:n]
    return ("lib",) if not module else module[:1]


def measure(sources):
    """What breaks the rules, as baseline lines, and the figures."""
    crate = Crate(sources)
    unknown = sorted({m[0] for m in crate.modules if m and unit(m) not in LAYER_OF})
    if unknown:
        raise SystemExit(
            f"no layer for {', '.join(unknown)}: add it to LAYERS in scripts/check-structure.py "
            "(docs/plans/2.9.0.md, \"Target layout\")"
        )
    found = set()
    pairs = collections.Counter()
    for f, target in crate.references():
        source, used = unit(f.module), unit(target)
        if LAYER_OF[used] > LAYER_OF[source]:
            found.add(f"upward {f.path} -> {'::'.join(used)}")
            pairs["::".join(source), "::".join(used)] += 1
    functions = []
    for f in crate.files:
        for name, lines in f.functions:
            if lines > MAX_FUNCTION_LINES:
                found.add(f"long-function {f.path} {name}")
                functions.append((lines, f.path, name))
    for path, lines in crate.lines.items():
        if lines > MAX_FILE_LINES:
            found.add(f"long-file {path}")
    largest = max(((n, p) for p, n in crate.lines.items()), default=(0, "-"))
    figures = {
        "pairs": pairs,
        "functions": sorted(functions, reverse=True),
        "files": sorted(((n, p) for p, n in crate.lines.items() if n > MAX_FILE_LINES), reverse=True),
        "largest": largest,
    }
    return found, figures


def summary(figures):
    pairs, functions = figures["pairs"], figures["functions"]
    longest = f"{functions[0][0]} lines ({functions[0][2]} in {functions[0][1]})" if functions else "-"
    return "\n".join([
        f"pairs of modules where a lower layer uses a higher one: {len(pairs)}",
        f"references behind those pairs: {sum(pairs.values())}",
        f"functions over {MAX_FUNCTION_LINES} lines: {len(functions)}",
        f"longest function over the limit: {longest}",
        f"files over {MAX_FILE_LINES} lines: {len(figures['files'])}",
        f"largest file: {figures['largest'][0]} lines ({figures['largest'][1]})",
    ])


def report(figures):
    print(summary(figures))
    print("\nupward imports (module -> module it shouldn't use: references)")
    for (source, used), count in sorted(figures["pairs"].items()):
        print(f"  {source} -> {used}: {count}")
    print("\nlong functions")
    for lines, path, name in figures["functions"]:
        print(f"  {lines:5} {path} {name}")
    print("\nlong files")
    for lines, path in figures["files"]:
        print(f"  {lines:5} {path}")


HEADER = """\
# What breaks the structure rules today (scripts/check-structure.py, docs/plans/2.9.0.md).
# CI fails on anything that isn't listed here, and on a line that is no longer needed: remove
# the line when you fix it. Don't add lines; if you must, say why in your pull request.
"""


def compare(found, baseline_text):
    """What is new, and which baseline lines are no longer needed."""
    listed = {
        line.strip() for line in baseline_text.splitlines()
        if line.strip() and not line.startswith("#")
    }
    return sorted(found - listed), sorted(listed - found)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--report", action="store_true", help="print the figures and what is over the limits")
    group.add_argument("--write", action="store_true", help="write the baseline again")
    parser.add_argument("--root", type=pathlib.Path, default=ROOT, help="the repository (default: this one)")
    args = parser.parse_args(argv)

    sources = {
        p.relative_to(args.root).as_posix(): p.read_text(encoding="utf-8")
        for p in (args.root / "src").rglob("*.rs")
    }
    if not sources:
        print(f"no Rust files under {args.root / 'src'}", file=sys.stderr)
        return 1
    found, figures = measure(sources)
    baseline = args.root / BASELINE
    if args.report:
        report(figures)
        return 0
    if args.write:
        baseline.write_text(HEADER + "".join(f"{line}\n" for line in sorted(found)), encoding="utf-8")
        print(f"wrote {BASELINE}: {len(found)} lines")
        return 0

    new, stale = compare(found, baseline.read_text(encoding="utf-8") if baseline.exists() else "")
    if new:
        print(f"Not allowed, and not in {BASELINE}:")
        print("".join(f"  {line}\n" for line in new), end="")
        print("An upward import: move what is shared to a lower layer, or pass it in from above.")
        print(f"A long function or file: split it (limits: {MAX_FUNCTION_LINES} and {MAX_FILE_LINES} lines).")
    if stale:
        print(f"No longer needed, remove from {BASELINE}:")
        print("".join(f"  {line}\n" for line in stale), end="")
    if new or stale:
        print("See CONTRIBUTING.md, \"Structure check\".")
        return 1
    print(summary(figures))
    return 0


if __name__ == "__main__":
    sys.exit(main())
