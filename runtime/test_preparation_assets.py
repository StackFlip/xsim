"""The preparation code runs from copies of its sources, so a missing one shows only with a real image."""

from __future__ import annotations

import re
import unittest
from pathlib import Path

from runtime import preparation_assets

ROOT = Path(__file__).resolve().parent.parent


class PreparationAssetTests(unittest.TestCase):
    def test_every_compiled_source_is_shipped(self) -> None:
        shipped = {path.name for path in preparation_assets.sources(ROOT)}
        modules = [ROOT / "runtime" / name for name in preparation_assets.MODULES if name.endswith(".py")]
        named = {name for path in modules for name in re.findall(r'"([\w-]+\.[chm])"', path.read_text())}
        self.assertGreater(len(named), 10)
        self.assertLessEqual({"screen_client_sim.m", "input_client_sim.m"}, named)
        self.assertEqual(sorted(named - shipped), [])

    def test_every_imported_module_is_shipped(self) -> None:
        for name in preparation_assets.MODULES:
            if not name.endswith(".py"):
                continue
            text = (ROOT / "runtime" / name).read_text()
            imported = re.findall(r"^\s*from runtime\.(\w+) import", text, re.MULTILINE)
            for group in re.findall(r"^\s*from runtime import (?:\(([^)]*)\)|([^#\n]*))", text, re.MULTILINE):
                imported += [part.split(" as ")[0].strip() for part in "".join(group).split(",") if part.strip()]
            for module in imported:
                self.assertIn(f"{module}.py", preparation_assets.MODULES, f"{name} imports {module}")


if __name__ == "__main__":
    unittest.main()
