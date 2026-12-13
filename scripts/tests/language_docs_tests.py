import re
import unittest
from urllib.parse import urlsplit

from verify_incremental import ROOT

DOCS = ROOT / "docs"
ZH = DOCS / "zh"


class LanguageDocs(unittest.TestCase):
    def test_complete_examples_match_sources(self):
        for name in ("counter", "session-service", "session-single-inflight"):
            source = (ROOT / "examples" / f"{name}.wings").read_text(encoding="utf-8")
            for directory in (DOCS, ZH):
                with self.subTest(name=name, directory=directory):
                    document = (directory / "examples" / f"{name}.md").read_text(encoding="utf-8")
                    _, example = document.split("```wings\n", maxsplit=1)
                    self.assertEqual(example.split("\n```", maxsplit=1)[0], source.rstrip("\n"))

    def test_locales_have_matching_paths_navigation_and_examples(self):
        english = {path.relative_to(DOCS) for path in DOCS.rglob("*.md") if ZH not in path.parents}
        self.assertEqual(english, {path.relative_to(ZH) for path in ZH.rglob("*.md")})
        for path in english:
            with self.subTest(path=path):
                original, translation = [(directory / path).read_text(encoding="utf-8") for directory in (DOCS, ZH)]
                self.assertEqual(original.split("\n---\n", 1)[0], translation.split("\n---\n", 1)[0])
                snippets = re.compile(r"```wings\n(.*?)\n```", re.DOTALL)
                self.assertEqual(snippets.findall(original), snippets.findall(translation))

    def test_relative_links_resolve_in_the_repository(self):
        for path in [ROOT / "README.md", ROOT / "README.zh-CN.md", *DOCS.rglob("*.md")]:
            text = re.sub(r"```.*?```", "", path.read_text(encoding="utf-8"), flags=re.DOTALL)
            for href in re.findall(r"\[[^\]]+\]\(([^)]+)\)", text):
                target = urlsplit(href)
                if not target.scheme and target.path:
                    with self.subTest(path=path, href=href):
                        self.assertTrue((path.parent / target.path).exists())
