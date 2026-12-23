import tempfile
import unittest
from pathlib import Path

import release_packages as release


class Packages(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        for name in release.INSTALLERS:
            (self.root / name).write_text("installer")

    def stage(self, target):
        directory = self.root / "packages" / f"desktop-{target}"
        directory.mkdir(parents=True)
        for name in release.packages(target):
            (directory / name).write_text(name)
        (directory / "SHA256SUMS").write_text(
            release.manifest(directory, release.packages(target))
        )
        return directory

    def test_independent_targets(self):
        for target in release.RUNNERS:
            with self.subTest(target=target):
                jobs = release.matrix(release.selected(target))
                self.assertEqual(len(jobs["native"] + jobs["static"]), 1)
        for invalid in ["", "unknown", "x86_64-apple-darwin,x86_64-apple-darwin"]:
            with self.assertRaises(ValueError):
                release.selected(invalid)

    def test_stable_selection_and_publication(self):
        source = Path(__file__).with_name("release-targets.txt").read_text()
        targets = release.selected(source)
        for target in targets:
            self.stage(target)
        release.assemble(self.root, targets)
        dest = self.root / "dist"
        release.verify_dist(dest, targets)
        (dest / "unexpected").touch()
        with self.assertRaises(ValueError):
            release.verify_dist(dest, targets)

    def test_missing_or_tampered_packages_fail(self):
        target = "x86_64-apple-darwin"
        folder = self.stage(target)
        app = folder / "Robotou-x86_64.app.zip"
        app.write_text("changed")
        with self.assertRaises(ValueError):
            release.verify(folder, release.packages(target))
        app.unlink()
        with self.assertRaises(ValueError):
            release.assemble(self.root, [target])


if __name__ == "__main__":
    unittest.main()
