import tempfile
import unittest
from pathlib import Path

from check_rust_exceptions import PICKER, check


class RustExceptions(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)
        self.path = self.root / "src/native/desktop_json.rs"
        self.path.parent.mkdir(parents=True)

    def test_suppressions_even_in_inactive_source(self):
        for lint in ("allow", "expect"):
            for gap in ("\n", " // reason\n", " /* outer /* nested */ end */ ", " /* // */ // ]\n"):
                item = f"{lint}{gap}(dead_code)"
                for attr in (
                    f"#[{item}]",
                    f"#![cfg_attr(any(), {item})]",
                    f'# /* gap */ ! // gap\n [cfg_attr // predicate\n (all(), doc = r#"]"#, {item})]',
                    f'#[cfg_attr(feature = "]", inline, cfg_attr(any(), {item}))]',
                    f"#[cfg(any())]\n# // comment\n [r#{item}]",
                ):
                    with self.subTest(attr=attr):
                        self.path.write_text(attr + "\nfn hidden() {}")
                        with self.assertRaisesRegex(SystemExit, "unexpected lint suppression"):
                            check(self.root, False)

    def test_comments_and_literals_do_not_create_or_mask_attributes(self):
        for source in (
            "// #[allow(unused)]",
            "/* outer /* nested */ #[expect(unused)] */",
            r'const S: &str = "\" // #[allow(unused)] /*";',
            'const B: &[u8] = b"#[expect(unused)]";',
            'const R: &str = r###""## #[allow(unused)] /*"###;',
            'const B: &[u8] = br#"#[allow(unused)]"#;',
            'const C: &CStr = cr#"#[allow(unused)]"#;',
            """fn f<'a>(_: &'a str) { let _ = '"'; let _ = b'"'; }""",
            '#[doc = "see #[allow(unused)]"]',
            '#[other(expect(value))]',
            '#[cfg_attr(any(), other(allow(value)), doc = "expect(value)")]',
        ):
            with self.subTest(source=source):
                self.path.write_text(source)
                check(self.root, False)
                self.path.write_text(source + '\n#[allow // reason\n(unused)] fn f() {}\n// */')
                with self.assertRaisesRegex(SystemExit, "unexpected lint suppression"):
                    check(self.root, False)

    def test_literal_cannot_consume_picker_exception(self):
        self.path.write_text('const TEXT: &str = r#"\n' + PICKER + '\n"#;')
        with self.assertRaisesRegex(SystemExit, "stale"):
            check(self.root, True)


if __name__ == "__main__":
    unittest.main()
