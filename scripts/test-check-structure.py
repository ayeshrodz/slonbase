#!/usr/bin/env python3
"""Tests for scripts/check-structure.py, on small crates written here."""
import contextlib
import importlib.util
import io
import pathlib
import tempfile
import unittest

spec = importlib.util.spec_from_file_location(
    "check_structure", pathlib.Path(__file__).with_name("check-structure.py")
)
check = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check)
# the crates written here have only a few of the modules in LAYERS
EVERY_LAYER_NAME = {"::".join(m) for m in check.LAYER_OF}
NOT_YET_CREATED = check.PLANNED
check.PLANNED = EVERY_LAYER_NAME

# error is in the lowest layer, records in the middle, server near the top
MODULES = {
    "src/error.rs": "",
    "src/server.rs": "",
    "src/records/mod.rs": "pub mod files;\npub mod otp;\n",
    "src/records/files.rs": "",
    "src/records/otp.rs": "",
}


def found(files):
    return check.measure({**MODULES, **files})[0]


def upward(files):
    return sorted(line.removeprefix("upward ") for line in found(files) if line.startswith("upward "))


def function(name, lines, indent=""):
    """A function of exactly `lines` lines."""
    body = [f"{indent}    let x{i} = {i};" for i in range(lines - 2)]
    return "\n".join([f"{indent}fn {name}() {{", *body, f"{indent}}}"]) + "\n"


class UpwardImports(unittest.TestCase):
    def test_a_use_and_a_fully_qualified_path(self):
        self.assertEqual(upward({"src/error.rs": "use crate::server::Router;\n"}), ["src/error.rs -> server"])
        self.assertEqual(
            upward({"src/error.rs": "fn f() { crate::server::run(); }\n"}), ["src/error.rs -> server"]
        )

    def test_downward_and_same_layer_are_allowed(self):
        self.assertEqual(upward({"src/server.rs": "use crate::error::ApiError;\n"}), [])
        self.assertEqual(upward({"src/records/files.rs": "use super::store;\nuse crate::records::X;\n"}), [])

    def test_use_groups(self):
        source = "use crate::{\n    error,\n    records::{self, files::{A, B as C}},\n    server::*,\n};\n"
        self.assertEqual(
            upward({"src/error.rs": source}), ["src/error.rs -> records", "src/error.rs -> server"]
        )

    def test_a_submodule_with_a_layer_of_its_own(self):
        for source in [
            "use super::otp;\n",
            "use super::super::records::otp::Code;\n",
            "use crate::records::{self, files};\nfn f() { records::otp::send(); }\n",
            "use crate::records as r;\nfn f() { r::otp::send(); }\n",
        ]:
            self.assertEqual(
                upward({"src/records/files.rs": source}), ["src/records/files.rs -> records::otp"], source
            )

    def test_a_child_named_without_crate(self):
        source = "pub mod files;\npub mod otp;\npub fn f() { otp::send(); }\n"
        self.assertEqual(upward({"src/records/mod.rs": source}), ["src/records/mod.rs -> records::otp"])

    def test_super_at_the_top_is_the_crate(self):
        self.assertEqual(upward({"src/error.rs": "use super::server;\n"}), ["src/error.rs -> server"])

    def test_super_in_an_inline_module_is_the_file(self):
        source = "use crate::server;\nmod inner {\n    use super::*;\n}\n"
        self.assertEqual(upward({"src/records/files.rs": source}), ["src/records/files.rs -> server"])

    def test_comments_and_strings_are_not_code(self):
        source = (
            "// crate::server::run()\n"
            "/// [`crate::server`]\n"
            "/* use crate::server; /* nested */ crate::server::x() */\n"
            'const A: &str = "crate::server::x \\" // ";\n'
            'const B: &str = r#"use crate::server; " "#;\n'
            "const C: char = '\"';\n"
            "const D: &[u8] = b\"crate::server::x\";\n"
            "fn f<'a>(x: &'a str) -> char { '\\'' }\n"
        )
        self.assertEqual(upward({"src/error.rs": source}), [])

    def test_code_after_a_string_with_a_comment_mark_is_read(self):
        source = 'fn f() { let url = "http://x"; crate::server::run(url); }\n'
        self.assertEqual(upward({"src/error.rs": source}), ["src/error.rs -> server"])

    def test_unit_tests_are_left_out(self):
        for source in [
            "#[cfg(test)]\nmod tests {\n    use crate::server;\n}\n",
            "#[cfg(all(test, unix))]\nmod unix_tests {\n    use crate::server;\n}\n",
            "#[cfg(test)]\nuse crate::server::{a, b};\n",
            "#[cfg(test)]\n#[allow(dead_code)]\nfn helper() { crate::server::run(); }\n",
            "#[tokio::test]\nasync fn t() { crate::server::run(); }\n",
            "struct S {\n    #[cfg(test)]\n    hook: crate::server::Hook,\n    a: u8,\n}\n",
            "fn f() {\n    #[cfg(test)]\n    crate::server::pause();\n}\n",
        ]:
            self.assertEqual(upward({"src/error.rs": source}), [], source)

    def test_code_after_a_test_item_is_read(self):
        for source in [
            "#[cfg(test)]\nmod tests { fn f() {} }\nuse crate::server;\n",
            "#[cfg(test)]\nconst A: [u8; 2] = [1, 2];\nuse crate::server;\n",
            "struct S {\n    #[cfg(test)]\n    hook: u8,\n    a: crate::server::A,\n}\n",
            "#[cfg(not(test))]\nuse crate::server;\n",
            "#[cfg(any(test, unix))]\nuse crate::server;\n",
        ]:
            self.assertEqual(upward({"src/error.rs": source}), ["src/error.rs -> server"], source)

    def test_a_file_declared_for_tests_is_left_out(self):
        files = {
            "src/records/mod.rs": "pub mod files;\npub mod otp;\n#[cfg(test)]\nmod support;\n",
            "src/records/support.rs": "use crate::server;\n",
        }
        self.assertEqual(upward(files), [])

    def test_an_inner_test_attribute_skips_only_its_block(self):
        source = "use crate::server;\nmod t {\n    #![cfg(test)]\n    use crate::records;\n}\nfn f() {}\n"
        self.assertEqual(upward({"src/error.rs": source}), ["src/error.rs -> server"])
        self.assertEqual(upward({"src/error.rs": "#![cfg(test)]\nuse crate::server;\n"}), [])

    def test_names_that_come_with_a_glob(self):
        source = "use crate::records::*;\nfn f() { otp::send(); }\n"
        self.assertEqual(
            upward({"src/error.rs": source}), ["src/error.rs -> records", "src/error.rs -> records::otp"]
        )
        files = {
            "src/records/mod.rs": "pub mod files;\npub mod otp;\nuse crate::server;\n",
            "src/records/files.rs": "use super::*;\nfn f() { server::run(); otp::send(); }\n",
        }
        self.assertEqual(upward(files), [
            "src/records/files.rs -> records::otp",
            "src/records/files.rs -> server",
            "src/records/mod.rs -> server",
        ])

    def test_self_then_super(self):
        source = "use self::super::otp;\n"
        self.assertEqual(upward({"src/records/files.rs": source}), ["src/records/files.rs -> records::otp"])
        source = "fn f() { self::super::super::server::run(); }\n"
        self.assertEqual(upward({"src/records/files.rs": source}), ["src/records/files.rs -> server"])

    def test_paths_in_serde_attributes(self):
        for key in ["default", "with", "serialize_with", "skip_serializing_if"]:
            source = f'struct S {{\n    #[serde(rename = "a", {key} = "crate::server::d")]\n    a: u8,\n}}\n'
            self.assertEqual(upward({"src/error.rs": source}), ["src/error.rs -> server"], key)

    def test_the_whole_of_a_test_item_is_skipped(self):
        for source in [
            "fn f(a: bool) {\n    #[cfg(test)]\n    if a { one() } else if !a { two() } else { crate::server::x() }\n}\n",
            "struct S {\n    #[cfg(test)]\n    hook: HashMap<String, crate::server::Hook>,\n    a: u8,\n}\n",
            "struct S {\n    #[cfg(test)]\n    hook: Arc<dyn Fn(u8) -> Result<u8, crate::server::E>>,\n}\n",
        ]:
            self.assertEqual(upward({"src/error.rs": source}), [], source)

    def test_a_comparison_in_a_test_field_doesnt_swallow_the_next(self):
        source = "const S: T = T {\n    #[cfg(test)]\n    a: x < y,\n    b: crate::server::B,\n};\n"
        self.assertEqual(upward({"src/error.rs": source}), ["src/error.rs -> server"])

    def test_a_test_file_named_by_path(self):
        for attributes in ['#[cfg(test)]\n#[path = "x.rs"]', '#[path = "x.rs"]\n#[cfg(test)]']:
            files = {"src/error.rs": f"{attributes}\nmod tests;\n", "src/x.rs": "use crate::server;\n"}
            self.assertEqual(upward(files), [], attributes)

    def test_a_test_module_inside_another_doesnt_hide_one_beside_it(self):
        self.assertEqual(
            upward({
                "src/error.rs": "mod inner { #[cfg(test)] mod support; }\nmod support;\n",
                "src/error/support.rs": "use crate::server;\n",
                "src/error/inner/support.rs": "use crate::records;\n",
            }),
            ["src/error/support.rs -> server"],
        )

    def test_a_module_imported_under_another_name(self):
        source = "use crate::records as r;\nuse r as s;\nfn f() { s::otp::send(); }\n"
        self.assertEqual(upward({"src/records/files.rs": source}), ["src/records/files.rs -> records::otp"])

    def test_a_module_that_another_exports(self):
        self.assertEqual(
            upward({
                "src/ids.rs": "pub use crate::server as router;\n",
                "src/error.rs": "use crate::ids::router::Router;\n",
            }),
            ["src/error.rs -> server", "src/ids.rs -> server"],
        )

    def test_a_module_that_only_exports_the_next_counts_too(self):
        exports = {"src/server.rs": "pub use crate::ids;\n", "src/ids.rs": ""}
        for source in ("use crate::server::ids::Id;\n", "fn f() { crate::server::ids::new(); }\n"):
            self.assertEqual(upward({**exports, "src/error.rs": source}), ["src/error.rs -> server"])

    def test_a_comparison_before_a_test_block_doesnt_hide_what_follows(self):
        source = "fn f() {\n    #[cfg(test)]\n    if Level::Debug < l { a(); }\n    crate::server::x();\n}\n"
        self.assertEqual(upward({"src/error.rs": source}), ["src/error.rs -> server"])

    def test_raw_strings_in_attributes(self):
        source = '#[serde(default = r"crate::server::d")]\nstruct A;\n'
        self.assertEqual(upward({"src/error.rs": source}), ["src/error.rs -> server"])
        source = '#[cfg(test)]\n#[path = r#"error_checks.rs"#]\nmod checks;\n'
        files = {"src/error.rs": source, "src/error_checks.rs": "use crate::server;\n"}
        self.assertEqual(upward(files), [])

    def test_visibility_is_not_an_import(self):
        self.assertEqual(upward({"src/error.rs": "pub(in crate::server) fn f() {}\n"}), [])

    def test_a_module_without_a_layer_fails(self):
        with self.assertRaisesRegex(SystemExit, "no layer for shiny"):
            found({"src/shiny.rs": ""})


class Lengths(unittest.TestCase):
    def long_functions(self, source):
        return sorted(
            line.removeprefix("long-function src/error.rs ")
            for line in found({"src/error.rs": source})
            if line.startswith("long-function ")
        )

    def test_the_limit(self):
        self.assertEqual(self.long_functions(function("a", 100) + function("b", 101)), ["b"])

    def test_comments_and_blank_lines_dont_count(self):
        source = function("a", 100).replace("{\n", "{\n\n    // one\n    /* two\n    three */\n", 1)
        self.assertEqual(self.long_functions(source), [])

    def test_the_lines_of_a_string_count(self):
        source = 'fn a() {\n    let sql = "\n' + "x\n" * 100 + '";\n}\n'
        self.assertEqual(self.long_functions(source), ["a"])

    def test_names_say_where_the_function_is(self):
        source = (
            "impl<F: Fn() -> u8> Server<F> {\n" + function("run", 101, "    ") + "}\n"
            "impl fmt::Display for Name {\n" + function("fmt", 101, "    ") + "}\n"
            "mod inner {\n" + function("run", 101, "    ") + "}\n"
        )
        self.assertEqual(self.long_functions(source), ["<Name as fmt::Display>::fmt", "Server::run", "inner::run"])

    def test_functions_with_the_same_name_have_their_own_lines(self):
        source = (
            "impl fmt::Display for Name {\n" + function("fmt", 101, "    ") + "}\n"
            "impl fmt::Debug for Name {\n" + function("fmt", 101, "    ") + "}\n"
            "impl From<u8> for Name {\n" + function("from", 101, "    ") + "}\n"
            "impl From<u16> for Name {\n" + function("from", 101, "    ") + "}\n"
            "#[cfg(unix)]\n" + function("open", 101) + "#[cfg(windows)]\n" + function("open", 101)
        )
        self.assertEqual(self.long_functions(source), [
            "<Name as From<u16>>::from",
            "<Name as From<u8>>::from",
            "<Name as fmt::Debug>::fmt",
            "<Name as fmt::Display>::fmt",
            "open",
            "open#2",
        ])

    def test_a_function_a_macro_names_is_measured(self):
        source = "macro_rules! make {\n    ($name:ident) => {\n" + function("$name", 101, "        ") + "    };\n}\n"
        self.assertEqual(self.long_functions(source), ["$name"])

    def test_a_constant_in_a_type_isnt_the_body(self):
        for returned in ("A<2>", "A<{ 1 + 1 }>", "Result<A<{ 1 + 1 }>, fn(u8) -> B<{ 2 }>>"):
            source = function("a", 101).replace("a()", f"a() -> {returned}")
            self.assertEqual(found({"src/error.rs": source}), {"long-function src/error.rs a"}, returned)
        test = "#[test]\n" + function("t", 101).replace("t()", "t() -> A<{ 1 + 1 }>")
        self.assertEqual(found({"src/error.rs": test}), set())

    def test_braces_in_strings_dont_end_a_function(self):
        source = function("a", 101).replace("let x0 = 0;", 'let x0 = ("}}", \'}\');')
        self.assertEqual(self.long_functions(source), ["a"])

    def test_long_tests_are_left_out(self):
        source = "#[cfg(test)]\nmod tests {\n" + function("a", 200, "    ") + "}\n"
        self.assertEqual(self.long_functions(source), [])

    def test_long_files_count_every_line(self):
        self.assertEqual(found({"src/error.rs": "// x\n" * 1200}), set())
        self.assertEqual(found({"src/error.rs": "// x\n" * 1201}), {"long-file src/error.rs"})


class Layers(unittest.TestCase):
    def all_modules(self):
        """A crate with every module of LAYERS that exists today."""
        sources = {}
        for name in EVERY_LAYER_NAME - NOT_YET_CREATED - {"lib", "main"}:
            sources[f"src/{name.replace('::', '/')}.rs"] = ""
        return sources

    def measure(self, sources):
        return check.measure(sources, planned=NOT_YET_CREATED)

    def test_every_module_there(self):
        self.assertEqual(self.measure(self.all_modules())[0], set())

    def test_a_module_that_moved_away_fails(self):
        for gone, moved_to in [("records/otp", "records/codes"), ("server", "setup")]:
            sources = self.all_modules()
            del sources[f"src/{gone}.rs"]
            sources[f"src/{moved_to}.rs"] = ""
            with self.assertRaisesRegex(SystemExit, f"LAYERS names {gone.replace('/', '::')},"):
                self.measure(sources)

    def test_a_new_sign_in_file_under_records_needs_a_layer(self):
        sources = self.all_modules() | {"src/records/auth_new.rs": ""}
        with self.assertRaisesRegex(SystemExit, "no layer for records::auth_new"):
            self.measure(sources)

    def test_what_is_inside_a_sign_in_file_takes_its_layer(self):
        sources = self.all_modules()
        sources["src/records/auth_api.rs"] = "mod helpers {}\n"
        sources["src/records/auth_api/h.rs"] = ""
        self.assertEqual(self.measure(sources)[0], set())


class Baseline(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = pathlib.Path(directory.name)
        (self.root / ".github").mkdir()
        (self.root / "src").mkdir()
        self.error = self.root / "src/error.rs"
        (self.root / "src/server.rs").write_text("")
        self.error.write_text("use crate::server;\n" + function("a", 101))

    def run_check(self, *arguments):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = check.main(["--root", str(self.root), *arguments])
        return code, out.getvalue()

    def test_what_is_listed_passes_and_unrelated_edits_dont_matter(self):
        self.assertEqual(self.run_check()[0], 1)
        self.assertEqual(self.run_check("--write")[0], 0)
        self.assertEqual(self.run_check()[0], 0)
        # lines move, the function grows, the import is used again
        self.error.write_text(
            "// a comment\nfn b() {}\nuse crate::server;\nfn c() { crate::server::run(); }\n" + function("a", 130)
        )
        self.assertEqual(self.run_check()[0], 0)

    def test_something_new_fails(self):
        self.run_check("--write")
        self.error.write_text(self.error.read_text() + function("b", 101))
        code, out = self.run_check()
        self.assertEqual(code, 1)
        self.assertIn("Not allowed", out)
        self.assertIn("long-function src/error.rs b\n", out)
        self.assertNotIn("No longer needed", out)

    def test_a_line_no_longer_needed_fails(self):
        self.run_check("--write")
        self.error.write_text(function("a", 101))
        code, out = self.run_check()
        self.assertEqual(code, 1)
        self.assertIn("No longer needed", out)
        self.assertIn("upward src/error.rs -> server\n", out)


if __name__ == "__main__":
    unittest.main()
