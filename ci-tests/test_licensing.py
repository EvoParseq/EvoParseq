"""Offline licensing checks for the source tree and release inputs."""
import hashlib
import pathlib
import re
import subprocess
import tomllib
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]
FILES = subprocess.check_output(
    ["git", "ls-files", "-z"], cwd=ROOT, text=True
).split("\0")


def digest(data):
    return hashlib.sha256(data).hexdigest()


class LicenseTests(unittest.TestCase):
    def test_official_gpl_and_additional_permission(self):
        self.assertEqual(
            digest((ROOT / "LICENSE").read_bytes()),
            "3972dc9744f6499f0f9b2dbf76696f2ae7ad8af9b23dde66d6af86c9dfb36986",
        )
        permission = (ROOT / "GPU-EXCEPTION.md").read_text(encoding="utf-8")
        for term in ("section 7", "NVENC", "AMF", "oneVPL", "Vulkan", "Direct3D"):
            self.assertIn(term, permission)

    def test_only_project_packages_get_gpl_exceptions(self):
        policy = tomllib.loads((ROOT / "deny.toml").read_text())["licenses"]
        self.assertNotIn("GPL-3.0-only", policy["allow"])
        exceptions = {entry["crate"] for entry in policy["exceptions"]
                      if "GPL-3.0-only" in entry["allow"]}
        packages = set()
        manifests = {
            ROOT / path: tomllib.loads((ROOT / path).read_text(encoding="utf-8"))
            for path in FILES
            if pathlib.Path(path).name == "Cargo.toml" and "vendor" not in path.split("/")
        }
        for path, manifest in manifests.items():
            package = manifest.get("package")
            if package is None:
                self.assertIn("workspace", manifest, path)
                continue
            license_id = package.get("license")
            if license_id == {"workspace": True}:
                if "workspace" in package:
                    parent = (path.parent / package["workspace"] / "Cargo.toml").resolve()
                    workspace = manifests[parent]["workspace"]
                else:
                    workspace = next(
                        manifests[d / "Cargo.toml"]["workspace"] for d in path.parents
                        if "workspace" in manifests.get(d / "Cargo.toml", {})
                    )
                license_id = workspace.get("package", {}).get("license")
            self.assertEqual(license_id, "GPL-3.0-only", path)
            key = package["name"]
            if key == "faster-hex":
                key += "@=" + package["version"]
            packages.add(key)
        self.assertEqual(packages, exceptions)

    def test_distribution_notices_match_locked_dependencies(self):
        notices = (ROOT / "THIRD-PARTY.txt").read_text(encoding="utf-8")
        for marker in ("Copyright (c) 2026 vampywiz17", "Community Data License Agreement",
                       "Mozilla Public License", "BoringSSL", "Rubylight", "Nguyen Duy"):
            self.assertIn(marker, notices)
        sections = re.split(r"^==== ([0-9a-f]{16}) ====\n", notices, flags=re.M)
        index = sections[0]
        texts = dict(zip(sections[1::2], sections[2::2], strict=True))
        for key, value in texts.items():
            self.assertEqual(digest(value.rstrip("\n").encode())[:16], key)
        inventory = set()
        for line in index.splitlines():
            if " | " not in line or line.startswith("Package |"):
                continue
            fields = line.split(" | ")
            for key in fields[-1].split():
                self.assertIn(key, texts, line)
            if len(fields) == 4:
                inventory.add(tuple(fields[:2]))
            else:
                local = (ROOT / fields[0]).read_text(encoding="utf-8-sig")
                normalized = "\n".join(s.rstrip(" \t") for s in local.split("\n")).strip()
                self.assertEqual(normalized, texts[fields[-1]].strip(), line)
        for path in FILES:
            if not path.endswith("Cargo.lock"):
                continue
            for pkg in tomllib.loads((ROOT / path).read_text(encoding="utf-8"))["package"]:
                if "checksum" in pkg:
                    self.assertIn((pkg["name"] + "@" + pkg["version"], pkg["checksum"]),
                                  inventory, path)
