"""build.sh against a small git repo, with cargo and rustup replaced: what is built, what is reused."""
import hashlib
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

PERF = Path(__file__).resolve().parents[1]
PLANT = """--- a/nym-vpn-core/marker.txt
+++ b/nym-vpn-core/marker.txt
@@ -1 +1 @@
-clean
+planted
"""
# Stands in for the build: the "binary" is the source it was built from, and every call is counted.
CARGO = """#!/bin/sh
set -e
echo cargo >> "$CALLS"
mkdir -p "$CARGO_TARGET_DIR/release"
cp marker.txt "$CARGO_TARGET_DIR/release/nym-vpnd"
cp marker.txt "$CARGO_TARGET_DIR/release/nym-vpnc"
chmod +x "$CARGO_TARGET_DIR/release/nym-vpnd" "$CARGO_TARGET_DIR/release/nym-vpnc"
"""


def git(repo, *args):
    return subprocess.run(["git", "-C", str(repo), *args], check=True, capture_output=True, text=True).stdout.strip()


class BuildTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.harness = self.tmp / "harness"
        (self.harness / "plants").mkdir(parents=True)
        shutil.copy(PERF / "build.sh", self.harness / "build.sh")
        (self.harness / "plants" / "slow.patch").write_text(PLANT)
        stubs = self.tmp / "stubs"
        stubs.mkdir()
        for name, body in (("cargo", CARGO), ("rustup", "#!/bin/sh\n")):
            (stubs / name).write_text(body)
            (stubs / name).chmod(0o755)

        self.repo = self.tmp / "repo"
        (self.repo / "nym-vpn-core").mkdir(parents=True)
        (self.repo / "wireguard").mkdir()
        (self.repo / "nym-vpn-core" / "marker.txt").write_text("clean\n")
        (self.repo / "wireguard" / "build-wireguard-go.sh").write_text("#!/bin/sh\n")
        (self.repo / "wireguard" / "build-wireguard-go.sh").chmod(0o755)
        (self.repo / ".env").write_text("RUST_VERSION=1.99.1\n")
        git(self.repo, "init", "-q", "-b", "main")
        git(self.repo, "add", "-A")
        self.commit("first")
        self.env = {
            **os.environ, "PATH": f"{stubs}:{os.environ['PATH']}", "CALLS": str(self.tmp / "calls"),
            "NYM_PERF_TARGET_DIR": str(self.tmp / "target"), "NYM_PERF_BIN_CACHE": str(self.tmp / "cache"),
        }
        self.env.pop("RUSTFLAGS", None)

    def commit(self, message):
        git(self.repo, "-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "-am", message)

    def build(self, ref, out, plant="", **env):
        return subprocess.run(
            [str(self.harness / "build.sh"), str(self.repo), ref, str(self.tmp / out), plant],
            capture_output=True, text=True, env={**self.env, **env},
        )

    def builds(self):
        calls = self.tmp / "calls"
        return len(calls.read_text().splitlines()) if calls.exists() else 0

    def test_builds_once_per_commit_and_reuses(self):
        first = self.build("main", "a")
        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertEqual((self.tmp / "a" / "nym-vpnd").read_text(), "clean\n")
        self.assertEqual((self.tmp / "a" / "COMMIT").read_text().strip(), git(self.repo, "rev-parse", "main"))
        self.assertEqual((self.tmp / "a" / "PLANT").read_text().strip(), "")

        again = self.build("main", "b")
        self.assertEqual(again.returncode, 0, again.stderr)
        self.assertIn("reusing", again.stdout)
        self.assertEqual(self.builds(), 1)
        self.assertEqual(sorted(p.name for p in (self.tmp / "b").iterdir()), ["COMMIT", "PLANT", "nym-vpnc", "nym-vpnd"])
        self.assertTrue(os.access(self.tmp / "b" / "nym-vpnd", os.X_OK))
        self.assertEqual(git(self.repo, "worktree", "list").count("\n"), 0)  # the build's worktree is gone

    def test_new_commit_builds_again(self):
        self.build("main", "a")
        (self.repo / "nym-vpn-core" / "marker.txt").write_text("changed\n")
        self.commit("second")
        self.build("main", "b")
        self.assertEqual(self.builds(), 2)
        self.assertEqual((self.tmp / "b" / "nym-vpnd").read_text(), "changed\n")

    def test_plant_is_applied_and_kept_apart_from_clean(self):
        self.build("main", "clean")
        planted = self.build("main", "planted", "slow")
        self.assertEqual(planted.returncode, 0, planted.stderr)
        self.assertEqual((self.tmp / "planted" / "nym-vpnd").read_text(), "planted\n")
        self.assertEqual((self.tmp / "planted" / "PLANT").read_text().strip(), "slow")
        self.build("main", "clean-again")
        self.build("main", "planted-again", "slow")
        self.assertEqual(self.builds(), 2)
        self.assertEqual((self.tmp / "clean-again" / "nym-vpnd").read_text(), "clean\n")
        self.assertEqual((self.tmp / "planted-again" / "nym-vpnd").read_text(), "planted\n")
        self.assertEqual(git(self.repo, "status", "--porcelain", "-uno"), "")  # the plant never reaches the repo

    def test_changed_patch_or_settings_build_again(self):
        self.build("main", "a", "slow")
        patch = self.harness / "plants" / "slow.patch"
        patch.write_text(patch.read_text().replace("+planted", "+planted more"))
        self.build("main", "b", "slow")
        self.assertEqual(self.builds(), 2)
        self.assertEqual((self.tmp / "b" / "nym-vpnd").read_text(), "planted more\n")
        self.build("main", "c", "slow", RUSTFLAGS="-C target-cpu=native")
        self.assertEqual(self.builds(), 3)
        self.build("main", "d", "slow", CARGO_PROFILE_RELEASE_LTO="off")
        self.assertEqual(self.builds(), 4)

    def test_half_an_entry_is_not_reused(self):
        self.build("main", "a")
        entry = next(p for p in (self.tmp / "cache").iterdir())
        (entry / "nym-vpnc.zst").unlink()
        self.build("main", "b")
        self.assertEqual(self.builds(), 2)
        self.assertTrue((entry / "nym-vpnc.zst").exists())

    def test_entries_are_compressed_and_a_corrupt_one_is_rebuilt(self):
        self.build("main", "a")
        entry = next(p for p in (self.tmp / "cache").iterdir())
        self.assertEqual(sorted(p.name for p in entry.iterdir()), ["COMMIT", "PLANT", "nym-vpnc.zst", "nym-vpnd.zst"])
        (entry / "nym-vpnd.zst").write_bytes(b"not zstd")
        again = self.build("main", "b")
        self.assertEqual(again.returncode, 0, again.stderr)
        self.assertIn("does not decompress", again.stderr)
        self.assertEqual(self.builds(), 2)
        self.assertEqual((self.tmp / "b" / "nym-vpnd").read_text(), "clean\n")
        self.assertTrue(os.access(self.tmp / "b" / "nym-vpnd", os.X_OK))
        self.build("main", "c")  # the rebuilt entry is whole again
        self.assertEqual(self.builds(), 2)

    def test_old_entries_are_dropped_and_used_ones_kept(self):
        self.build("main", "a")
        used = next(p for p in (self.tmp / "cache").iterdir())
        stale = self.tmp / "cache" / f"{'0' * 40}-clean-old-x86_64"
        interrupted = self.tmp / "cache" / ".tmp.abc123"
        not_ours = self.tmp / "cache" / "someone-elses-folder"
        long_ago = 1_600_000_000
        for folder in (stale, interrupted, not_ours):
            folder.mkdir()
            os.utime(folder, (long_ago, long_ago))
        os.utime(used, (long_ago, long_ago))
        self.build("main", "b")  # reused: its age starts again
        self.assertFalse(stale.exists())  # a reuse prunes, and so does a build
        self.assertFalse(interrupted.exists())
        self.assertTrue(not_ours.exists())
        self.assertTrue(used.exists())

    def test_cache_that_cannot_be_written_costs_the_reuse_only(self):
        (self.tmp / "cache").write_text("a file where the folder should be")
        built = self.build("main", "a")
        self.assertEqual(built.returncode, 0, built.stderr)
        self.assertIn("could not keep", built.stderr)
        self.assertEqual((self.tmp / "a" / "nym-vpnd").read_text(), "clean\n")

    def test_failures_are_loud(self):
        self.assertEqual(self.build("no-such-ref", "a").returncode, 2)
        self.assertEqual(self.build("main", "a", "no-such-plant").returncode, 2)
        (self.repo / "nym-vpn-core" / "marker.txt").write_text("something else\n")
        self.commit("the plant's line is gone")
        stale = self.build("main", "a", "slow")
        self.assertEqual(stale.returncode, 2)
        self.assertIn("does not apply", stale.stderr)
        self.assertEqual(self.builds(), 0)
        self.assertFalse((self.tmp / "cache").exists() and any((self.tmp / "cache").iterdir()))

    def test_failed_build_leaves_no_entry(self):
        failed = self.build("main", "a", CALLS="/nonexistent/dir/calls")  # the stand-in cargo fails
        self.assertNotEqual(failed.returncode, 0)
        self.assertFalse((self.tmp / "cache").exists() and any((self.tmp / "cache").iterdir()))

    def go_release(self, checksum_ok=True):
        """A ref that asks for Go 9.9.9, served from a local folder laid out as dl.google.com/go is."""
        dist = self.tmp / "go-dist"
        (dist / "go" / "bin").mkdir(parents=True)
        (dist / "go" / "bin" / "go").write_text('#!/bin/sh\necho "go version go9.9.9"\n')
        (dist / "go" / "bin" / "go").chmod(0o755)
        arch = {"x86_64": "amd64", "aarch64": "arm64"}.get(os.uname().machine, os.uname().machine)
        tarball = dist / f"go9.9.9.linux-{arch}.tar.gz"
        subprocess.run(["tar", "-czf", str(tarball), "-C", str(dist), "go"], check=True)
        digest = hashlib.sha256(tarball.read_bytes()).hexdigest() if checksum_ok else "0" * 64
        Path(f"{tarball}.sha256").write_text(digest)
        (self.repo / ".env").write_text("RUST_VERSION=1.99.1\nGOLANG_VERSION=9.9.9\n")
        # The libwg build records which go it would run.
        (self.repo / "wireguard" / "build-wireguard-go.sh").write_text('#!/bin/sh\ncommand -v go > "$CALLS.go"\n')
        self.commit("go 9.9.9")
        return {"NYM_PERF_GO_URL": f"file://{dist}", "NYM_PERF_GO_CACHE": str(self.tmp / "go-cache")}

    def test_go_is_downloaded_checked_and_used(self):
        built = self.build("main", "a", **self.go_release())
        self.assertEqual(built.returncode, 0, built.stderr)
        goroot = self.tmp / "go-cache" / "go9.9.9"
        self.assertEqual(Path(f"{self.tmp / 'calls'}.go").read_text().strip(), str(goroot / "bin" / "go"))
        self.assertEqual(sorted(p.name for p in (self.tmp / "go-cache").iterdir()), ["go9.9.9"])  # nothing left aside

    def test_go_that_fails_its_checksum_is_not_kept_or_used(self):
        failed = self.build("main", "a", **self.go_release(checksum_ok=False))
        self.assertEqual(failed.returncode, 2)
        self.assertIn("checksum", failed.stderr)
        self.assertEqual(list((self.tmp / "go-cache").iterdir()), [])
        self.assertEqual(self.builds(), 0)


if __name__ == "__main__":
    unittest.main()
