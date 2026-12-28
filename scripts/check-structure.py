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

How pairs are counted: a pair is (module, module it uses), by top-level module, except that a
submodule with a layer of its own (`records::otp`) counts separately.

Limit: an item that arrives through a glob (`use super::*`) counts where it is imported by
name, not where it is used; a module that arrives that way is followed. A function that has the
name of a module imported beside it is taken for that module.
"""
import argparse
import collections
import fnmatch
import itertools
import pathlib
import posixpath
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

# modules LAYERS names that the 2.9.0 plan has yet to create; every other name in it must exist
PLANNED = {"base", "sql", "schema", "ops"}
# submodules of these names don't take their parent's layer: each one needs its own entry
OWN_ENTRY = ["records::auth_*"]
# attribute keys of serde whose string is the path of a function or module
SERDE_PATHS = ("default", "with", "serialize_with", "deserialize_with", "skip_serializing_if")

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


def string_value(token):
    """What a string literal holds, or None for another token (escapes stay as written)."""
    if token.kind not in ("str", "raw_str"):
        return None
    return token[token.index('"') + 1 : token.rindex('"')]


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


def is_type_name(token):
    """`Vec`, `HashMap` or `T`, but not a variable or a `CONSTANT`."""
    return token[:1].isupper() and (len(token) == 1 or any(c.islower() for c in token))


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
    compares = keyword in ("if", "while", "for", "match")  # `<` is no generic argument there
    only_semicolon = keyword in ("let", "const", "static", "use", "type")
    block_item = keyword in ("fn", "mod", "impl", "trait", "struct", "enum", "union", "macro_rules", "{")
    angles = 0  # generic arguments open, so that a comma inside them doesn't end a field
    while i < len(tokens):
        token = tokens[i]
        if token == "<" and not compares and (tokens[i - 1] == "::" or is_type_name(tokens[i - 1])):
            angles += 1
        elif token == ">" and angles and tokens[i - 1] not in ("-", "="):
            angles -= 1
        if token in OPENING:
            end = closing(tokens, i)
            # the block of an `if` with an `else`, or a pattern or receiver, isn't the end
            goes_on = tokens[end + 1 : end + 2] in (["="], ["else"], ["."], ["?"])
            # (nor is the one of a constant generic argument: `A<{ N + 1 }>`)
            if token == "{" and not only_semicolon and not goes_on and not angles:
                return end + 2 if tokens[end + 1 : end + 2] in ([";"], [","]) else end + 1
            i = end + 1
            continue
        if token in CLOSING:
            return i
        if token == ";" or (token == "," and not (only_semicolon or block_item or angles)):
            return i + 1
        i += 1
    return i


def path_attribute(tokens):
    """The file a `#[path = "x.rs"]` among these tokens names."""
    for i in range(len(tokens) - 2):
        if tokens[i] == "path" and tokens[i + 1] == "=":
            return string_value(tokens[i + 2])
    return None


def attributes_at_end(tokens):
    """The tokens of the attributes that `tokens` ends with."""
    end = len(tokens)
    while end and tokens[end - 1] == "]":
        depth, i = 0, end - 1
        while i >= 0:
            depth += (tokens[i] in CLOSING) - (tokens[i] in OPENING)
            if depth == 0:
                break
            i -= 1
        if i < 1 or tokens[i - 1] != "#":
            break
        end = i - 1
    return tokens[end:]


def end_of_block(tokens, start):
    """The index of the `}` that closes the block `start` is in, or the length at the top."""
    i = start
    while i < len(tokens) and tokens[i] not in CLOSING:
        i = closing(tokens, i) + 1 if tokens[i] in OPENING else i + 1
    return i


def inline_modules(tokens):
    """The inline modules that are open at the end of `tokens`, outermost first."""
    stack = []
    for i, token in enumerate(tokens):
        if token == "{":
            stack.append(str(tokens[i - 1]) if tokens[max(i - 2, 0) : i - 1] == ["mod"] else None)
        elif token == "}" and stack:
            stack.pop()
    return tuple(name for name in stack if name)


def without_tests(tokens):
    """The tokens outside unit tests, the paths in the file of the modules declared only for
    them (`#[cfg(test)] mod name;`, whose file is a test too) and the files such a declaration
    names with `#[path]`."""
    kept, test_modules, test_paths, i = [], [], [], 0
    while i < len(tokens):
        inner = tokens[i : i + 2] == ["#", "!"]
        bracket = i + 2 if inner else i + 1
        if tokens[i] == "#" and tokens[bracket : bracket + 1] == ["["]:
            end = closing(tokens, bracket)
            if is_test_attribute(tokens[bracket + 1 : end]):
                if inner:
                    # the rest of the block it is in, which at the top is the whole file
                    i = end_of_block(tokens, end + 1)
                    if i >= len(tokens):
                        return [], test_modules, test_paths
                    continue
                after = item_end(tokens, end + 1)
                item = tokens[end + 1 : after]
                if "mod" in item and item[-1:] == [";"]:
                    path = path_attribute(attributes_at_end(kept) + item)
                    if path:
                        test_paths.append(path)
                    else:
                        name = str(item[item.index("mod") + 1])
                        test_modules.append((*inline_modules(kept), name))
                i = after
                continue
            kept.extend(tokens[i : end + 1])
            i = end + 1
            continue
        kept.append(tokens[i])
        i += 1
    return kept, test_modules, test_paths


def joined(tokens):
    text = ""
    for token in tokens:
        if text and (text[-1] == "," or (text[-1].isalnum() and token[0].isalnum())):
            text += " "
        text += token
    return text


def impl_name(header):
    """What the functions of an `impl` block are named under, from the tokens between `impl`
    and its brace: `Type`, or `<Type as Trait>`."""
    depth, names, start, trait = 0, [], 0, None
    for i, token in enumerate(header):
        if token == "<":
            depth += 1
        elif token == ">" and header[i - 1] != "-":
            depth -= 1
            if depth == 0 and header[0] == "<" and not start:
                start = i + 1  # past the generics of the block itself
        elif depth == 0:
            if token == "for":
                trait, names = joined(header[start:i]), []
            elif token == "where":
                break
            elif token.kind == "ident" and token not in ("dyn", "mut"):
                names.append(str(token))
    name = names[-1] if names else "impl"
    return f"<{name} as {trait}>" if trait else name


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
        self.tokens, self.test_modules, self.test_paths = without_tests(tokenize(source))
        written = source.split("\n")
        self.modules = {self.module}
        self.scope_of = []  # the module of each token
        self.functions = []  # (qualified name, lines)
        self._walk(written)
        self._number_functions()

    def _number_functions(self):
        """Functions with one name (`cfg` variants) get `#2`, `#3` in the order written."""
        seen = collections.Counter()
        functions = []
        for _, name, lines in sorted(self.functions):
            seen[name] += 1
            functions.append((name if seen[name] == 1 else f"{name}#{seen[name]}", lines))
        self.functions = functions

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
            elif token == "fn" and following == "$" and i + 2 < len(tokens):
                # in a macro_rules!: the name is what the macro is given
                self._scope(opening, i, ("fn", f"${tokens[i + 2]}", token.line))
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
                    self.functions.append((start, name, count))
            self.scope_of.append(module)

    def _first_token_on(self, line, end):
        while end and self.tokens[end - 1].line >= line:
            end -= 1
        return end

    def _body(self, start):
        """The `{` that opens the body of the item at `start`, if it has one."""
        i, angles = start + 1, 0
        while i < len(self.tokens):
            token = self.tokens[i]
            if token == "<":
                angles += 1
            elif token == ">" and self.tokens[i - 1] not in ("-", "="):
                angles -= 1
            # (in generic arguments it is a constant: `A<{ N + 1 }>`)
            if token == "{" and angles <= 0:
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
        tests = {f.module + path for f in files for path in f.test_modules}
        test_files = {
            posixpath.normpath(posixpath.join(posixpath.dirname(f.path), path))
            for f in files for path in f.test_paths
        }
        self.files = [
            f for f in files
            if f.path not in test_files and not any(f.module[: len(t)] == t for t in tests)
        ]
        self.lines = {f.path: f.lines for f in files}
        self.modules = {()}
        for f in self.files:
            for module in f.modules:
                self.modules.update(module[:n] for n in range(1, len(module) + 1))
        self.children = collections.defaultdict(set)
        for module in self.modules:
            if module:
                self.children[module[:-1]].add(module[-1])
        self._read_imports()

    def _read_imports(self):
        """What each module imports: names of modules, and globs."""
        self.imported = collections.defaultdict(dict)  # module -> name -> module
        self.globs = collections.defaultdict(set)  # module -> modules it takes `*` from
        self.uses = []  # (file, module, its leaves, the indexes of its tokens)
        for f in self.files:
            for i, token in enumerate(f.tokens):
                if token == "use" and token.kind == "ident" and f.tokens[i + 1 : i + 2] != ["<"]:
                    leaves = []
                    end = use_tree(f.tokens, i + 1, [], leaves)
                    self.uses.append((f, f.scope_of[i], leaves, range(i, end)))
        # an import may go through another one, in any order
        for _ in range(3):
            for _, module, leaves, _ in self.uses:
                for path, name in leaves:
                    # (only a path that ends at a module, not at an item in one)
                    target, whole, _ = self.follow(path, module) if path else (None, False, [])
                    if whole and name is None:
                        self.globs[module].add(target)
                    elif whole and target:
                        self.imported[module][name] = target

    def lookup(self, name, module, seen=()):
        """The module that `name` means in `module`, if it means one."""
        if name in self.children.get(module, ()):
            return module + (name,)
        if name in self.imported.get(module, {}):
            return self.imported[module][name]
        for glob in self.globs.get(module, ()):
            if glob not in seen:
                found = self.lookup(name, glob, (*seen, module))
                if found is not None:
                    return found
        return None

    def resolve(self, path, module):
        """The module a path written in `module` leads into, or None for another crate."""
        return self.follow(path, module)[0]

    def follow(self, path, module):
        """The same, whether all of the path is that module, not an item in it, and the modules it
        goes through that only import the next part (`crate::ids::router` goes through `ids`)."""
        through = []
        first, rest = path[0], path[1:]
        if first in ("crate", CRATE):
            target = ()
        elif first in ("self", "super"):
            target = module
            rest = path[1:] if first == "self" else path
            while rest and rest[0] == "super":
                target, rest = target[:-1], rest[1:]
        else:
            target = self.lookup(first, module)
            if target is None:
                return None, False, through
        for segment in rest:
            # (a child, or a module it imports: `pub use crate::server as router`)
            inside = self.lookup(segment, target)
            if inside is None:
                return target, False, through
            if inside != target + (segment,):
                through.append(target)
            target = inside
        return target, True, through

    def used_by(self, path, module):
        """The modules a path written in `module` uses, one for each part that LAYERS names."""
        target, _, through = self.follow(path, module)
        if target is None:
            return []
        used = {unit(m): m for m in through}
        used[unit(target)] = target
        return list(used.values())

    def references(self):
        """Yields (file, module it uses): once per `use` declaration and module, and once for
        each other path that leads into one."""
        in_use = collections.defaultdict(set)
        for f, module, leaves, indexes in self.uses:
            in_use[f.path].update(indexes)
            for target in {m for path, _ in leaves if path for m in self.used_by(path, module)}:
                yield f, target
        for f in self.files:
            for path, module in itertools.chain(code_paths(f, in_use[f.path]), serde_paths(f)):
                first = path[0]
                counted = None
                if first in self.imported.get(module, {}) and first not in self.children.get(module, ()):
                    # the import was counted, unless the path goes on into another layer
                    counted = unit(self.imported[module][first])
                for target in self.used_by(path, module):
                    if unit(target) != counted:
                        yield f, target


def code_paths(f, in_use):
    """Every (path, module it is written in) outside `use` declarations."""
    tokens = f.tokens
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
        yield path, f.scope_of[i]


def serde_paths(f):
    """The same for the paths serde attributes give as strings."""
    tokens = f.tokens
    for i, token in enumerate(tokens):
        if token != "#" or tokens[i + 1 : i + 2] != ["["]:
            continue
        body = tokens[i + 2 : closing(tokens, i + 1)]
        if "serde" not in body:
            continue
        for key, equals, value in zip(body, body[1:], body[2:]):
            path = string_value(value) if key in SERDE_PATHS and equals == "=" else None
            if path and "::" in path:
                yield path.split("::"), f.scope_of[i]


def unit(module):
    """The part of a module path that LAYERS names: what an import counts against."""
    for n in range(len(module), 0, -1):
        if module[:n] in LAYER_OF:
            return module[:n]
    return ("lib",) if not module else module[:1]


def measure(sources, planned=None):
    """What breaks the rules, as baseline lines, and the figures."""
    crate = Crate(sources)
    planned = PLANNED if planned is None else planned
    names = {"::".join(m) for m in crate.modules if m}
    missing = sorted({"::".join(m) for m in LAYER_OF} - names - planned - {"lib", "main"})
    if missing:
        raise SystemExit(
            f"LAYERS names {', '.join(missing)}, which src/ doesn't have: if it moved, change "
            "LAYERS in scripts/check-structure.py"
        )
    unknown = {m[0] for m in crate.modules if m and unit(m) not in LAYER_OF}
    unknown |= {
        name for name in names
        if tuple(name.split("::")) not in LAYER_OF
        # (at the family's depth: what is inside one of them takes its layer)
        and any(
            name.count("::") == family.count("::") and fnmatch.fnmatchcase(name, family)
            for family in OWN_ENTRY
        )
    }
    unknown = sorted(unknown)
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
