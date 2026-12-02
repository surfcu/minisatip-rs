"""Tests for scripts/package-release.sh and release packaging assets."""

import hashlib
import os
import subprocess
import tarfile
import tempfile
import tomllib
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts" / "package-release.sh"


def run_script(*args: str, env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
    merged = os.environ.copy()
    if env:
        merged.update(env)
    return subprocess.run(
        [str(SCRIPT), *args],
        cwd=REPO_ROOT,
        env=merged,
        text=True,
        capture_output=True,
        check=False,
    )


def workspace_version() -> str:
    data = tomllib.loads((REPO_ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    return data["workspace"]["package"]["version"]


class PackageReleaseTest(unittest.TestCase):
    def test_version_and_check_version(self) -> None:
        self.assertNotEqual(SCRIPT.stat().st_mode & 0o111, 0, "package-release.sh must be executable")
        expected = workspace_version()

        res = run_script("version")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(res.stdout.strip(), expected)

        ok = run_script("check-version", f"v{expected}")
        self.assertEqual(ok.returncode, 0, ok.stderr)
        self.assertEqual(ok.stdout.strip(), expected)

        for bad in (expected, "v99.99.99", f"v{expected}-extra"):
            fail = run_script("check-version", bad)
            self.assertNotEqual(fail.returncode, 0, f"expected failure for {bad}")

    def test_bundle_contents_permissions_and_reproducibility(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_bin = root / "minisatip"
            fake_bin.write_bytes(b"\x7fELFfake-minisatip-binary")
            out1 = root / "out1"
            out2 = root / "out2"

            env = {"SOURCE_DATE_EPOCH": "1764700000"}
            r1 = run_script(
                "bundle",
                "--version",
                "v0.1.1",
                "--target",
                "x86_64-unknown-linux-musl",
                "--variant",
                "standard",
                "--binary",
                str(fake_bin),
                "--out",
                str(out1),
                "--max-size-bytes",
                "3145728",
                env=env,
            )
            self.assertEqual(r1.returncode, 0, r1.stderr)

            r2 = run_script(
                "bundle",
                "--version",
                "v0.1.1",
                "--target",
                "x86_64-unknown-linux-musl",
                "--binary",
                str(fake_bin),
                "--out",
                str(out2),
                env=env,
            )
            self.assertEqual(r2.returncode, 0, r2.stderr)

            a1 = out1 / "minisatip-rs-v0.1.1-x86_64-unknown-linux-musl.tar.gz"
            a2 = out2 / "minisatip-rs-v0.1.1-x86_64-unknown-linux-musl.tar.gz"
            self.assertTrue(a1.is_file())
            self.assertEqual(
                hashlib.sha256(a1.read_bytes()).hexdigest(),
                hashlib.sha256(a2.read_bytes()).hexdigest(),
                "identical SOURCE_DATE_EPOCH must yield byte-identical archives",
            )

            prefix = "minisatip-rs-v0.1.1-x86_64-unknown-linux-musl"
            with tarfile.open(a1, "r:gz") as tf:
                members = {m.name: m for m in tf.getmembers()}
                self.assertIn(f"{prefix}/minisatip", members)
                self.assertIn(f"{prefix}/html/status.html", members)
                self.assertIn(f"{prefix}/packaging/minisatip-rs.service", members)
                self.assertIn(f"{prefix}/packaging/minisatip.conf.example", members)
                self.assertIn(f"{prefix}/README.md", members)
                self.assertIn(f"{prefix}/LICENSE", members)
                self.assertEqual(members[f"{prefix}/minisatip"].mode & 0o777, 0o755)
                self.assertEqual(members[f"{prefix}/html/status.html"].mode & 0o777, 0o644)
                self.assertEqual(
                    members[f"{prefix}/packaging/minisatip-rs.service"].mode & 0o777,
                    0o644,
                )
                self.assertEqual(
                    members[f"{prefix}/packaging/minisatip.conf.example"].mode & 0o777,
                    0o644,
                )
                for member in members.values():
                    self.assertEqual(member.uid, 0)
                    self.assertEqual(member.gid, 0)
                    self.assertEqual(member.mtime, 1764700000)

    def test_bundle_variant_checksums_and_error_guards(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_bin = root / "minisatip"
            fake_bin.write_bytes(b"x" * 128)
            empty_bin = root / "empty"
            empty_bin.write_bytes(b"")
            dist = root / "dist"

            # Size limit failure.
            over = run_script(
                "bundle",
                "--version",
                "v0.1.1",
                "--target",
                "x86_64-unknown-linux-musl",
                "--binary",
                str(fake_bin),
                "--out",
                str(dist),
                "--max-size-bytes",
                "64",
            )
            self.assertNotEqual(over.returncode, 0)

            # Empty binary and traversal token failures.
            self.assertNotEqual(
                run_script(
                    "bundle",
                    "--version",
                    "v0.1.1",
                    "--target",
                    "x86_64-unknown-linux-musl",
                    "--binary",
                    str(empty_bin),
                    "--out",
                    str(dist),
                ).returncode,
                0,
            )
            self.assertNotEqual(
                run_script(
                    "bundle",
                    "--version",
                    "../evil",
                    "--target",
                    "x86_64-unknown-linux-musl",
                    "--binary",
                    str(fake_bin),
                    "--out",
                    str(dist),
                ).returncode,
                0,
            )

            # Standard + ci-plus archives and SHA256SUMS.
            for variant in ("standard", "ci-plus"):
                res = run_script(
                    "bundle",
                    "--version",
                    "v0.1.1",
                    "--target",
                    "aarch64-unknown-linux-musl",
                    "--variant",
                    variant,
                    "--binary",
                    str(fake_bin),
                    "--out",
                    str(dist),
                )
                self.assertEqual(res.returncode, 0, res.stderr)

            cs = run_script("checksums", str(dist))
            self.assertEqual(cs.returncode, 0, cs.stderr)
            lines = (dist / "SHA256SUMS").read_text(encoding="utf-8").strip().splitlines()
            names = [line.split()[1] for line in lines]
            self.assertEqual(
                names,
                [
                    "minisatip-rs-v0.1.1-aarch64-unknown-linux-musl-ci-plus.tar.gz",
                    "minisatip-rs-v0.1.1-aarch64-unknown-linux-musl.tar.gz",
                ],
            )
            verify = subprocess.run(
                ["sha256sum", "-c", "SHA256SUMS"],
                cwd=dist,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(verify.returncode, 0, verify.stderr)

    def test_systemd_unit_and_release_workflow_basics(self) -> None:
        unit = (REPO_ROOT / "packaging" / "minisatip-rs.service").read_text(encoding="utf-8")
        for needle in ("[Unit]", "[Service]", "[Install]", "ExecStart=/usr/local/bin/minisatip"):
            self.assertIn(needle, unit)

        sample_conf = (REPO_ROOT / "packaging" / "minisatip.conf.example").read_text(encoding="utf-8")
        for needle in ("[minisatip]", "foreground = true", "http-port = 8080", "rtsp-port = 554"):
            self.assertIn(needle, sample_conf)

        workflow = (REPO_ROOT / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8")
        for needle in (
            "x86_64-unknown-linux-musl",
            "armv7-unknown-linux-musleabihf",
            "aarch64-unknown-linux-musl",
            "mipsel-unknown-linux-musl",
            "ci-plus-vendored,diag-log",
            "SHA256SUMS",
            "--repo \"${GITHUB_REPOSITORY}\"",
        ):
            self.assertIn(needle, workflow)


if __name__ == "__main__":
    unittest.main()
