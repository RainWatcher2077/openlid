#!/usr/bin/env python3
"""Offline macOS tests for the embedded local installer. Run as an ordinary user."""

import hashlib
import os
from pathlib import Path
import plistlib
import re
import subprocess
import tempfile
import unittest

if 0 in (os.getuid(), os.geteuid()):
    raise SystemExit("Refusing to run installer tests as root.")

RESOURCES = Path(__file__).resolve().parents[1] / "resources" / "local-daemon"
LABEL = "io.github.rainwatcher2077.openlid.helper"

# These shell functions replace the corresponding absolute executable names.
# Keep the real file modes, plist handling and SHA-256 check. The fixture is
# inert text, never executed. Even a successful bootstrap only creates a file.
MOCKS = r"""
fake_id() { [ "$*" = "-u" ] && echo 0; }
fake_stat() {
    case "$2" in
        %u:%g:%Lp) /usr/bin/stat -f '0:0:%Lp' "$3" ;;
        %l:%Lp) /usr/bin/stat "$@" ;;
        %u) if [ "$FAIL" = owner ]; then echo 501; else echo 0; fi ;;
        *) exit 90 ;;
    esac
}
fake_install() {
    dir=
    if [ "$1" = -d ]; then dir=-d; shift; fi
    [ "$1 $2 $3 $4" = "-o root -g wheel" ] || exit 91
    shift 4
    /usr/bin/install $dir "$@"
}
fake_codesign() {
    [ "$1 $2" = "--verify --strict" ] &&
    [ "$3" = "-R=identifier \"$LABEL\"" ] &&
    [ "$4" = "$WORK/helper" ] || exit 92
    echo verify >> "$ROOT/events"
    [ "$FAIL" != signature ]
}
fake_launchctl() {
    echo "$1" >> "$ROOT/events"
    case "$1" in
        print) [ "$2" = "system/$LABEL" ] && [ -f "$ROOT/loaded" ] ;;
        bootout)
            [ "$2" = "system/$LABEL" ] || exit 93
            /bin/rm "$ROOT/loaded" ;;
        bootstrap)
            [ "$2" = system ] && [ "$3" = "$PLIST" ] &&
            [ -f "$PLIST" ] && [ -x "$HELPER" ] || exit 94
            if [ "$FAIL" = bootstrap ]; then FAIL=; return 1; fi
            /bin/cp "$HELPER" "$ROOT/loaded" ;;
        *) exit 95 ;;
    esac
}
fake_pmset() {
    if [ "$*" = -g ]; then
        echo readback >> "$ROOT/events"
        echo "  SleepDisabled   $(/bin/cat "$ROOT/sleep-disabled")"
        return
    fi
    [ "$*" = "-a disablesleep 0" ] || exit 96
    echo restore >> "$ROOT/events"
    [ "$FAIL" != restore ] || return 1
    [ "$FAIL" != unchanged ] || return 0
    echo 0 > "$ROOT/sleep-disabled"
}
"""


def isolated_installer():
    """Fail closed if a new absolute tool or target has not been reviewed."""
    shell = (RESOURCES / "manage.sh").read_text()
    shell = shell.replace("export PATH=/usr/bin:/bin:/usr/sbin:/sbin", 'export PATH="$ROOT"')
    shell = shell.replace("cd /\n", 'cd "$ROOT"\n')
    shell = shell.replace("PATH=/usr/bin:/bin /usr/bin/shasum", 'PATH="$ROOT" /usr/bin/shasum')
    shell = shell.replace("=/Library/", "=$ROOT/Library/")
    for name in ("id", "stat", "install", "codesign", "pmset", "launchctl"):
        path = ("/bin/" if name == "launchctl" else "/usr/bin/") + name
        if path not in shell:
            raise ValueError(f"Missing tool to mock: {path}")
        shell = shell.replace(path, "fake_" + name)
    allowed = {
        "/bin/cat", "/bin/chmod", "/bin/cp", "/bin/mv", "/bin/rm", "/bin/rmdir",
        "/usr/bin/mktemp", "/usr/bin/plutil", "/usr/bin/shasum", "/dev/null",
        "/usr/bin/grep", "/usr/bin/env",
    }
    absolute = set(re.findall(r"(?<![\w.])/[A-Za-z][\w./-]*", shell))
    if absolute - allowed or shell.count("=$ROOT/Library/") != 2:
        raise ValueError(f"Unmapped installer path: {absolute - allowed}")
    return MOCKS + shell


class InstallerTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="openlid-installer-")
        self.addCleanup(tmp.cleanup)
        self.root = root = Path(tmp.name).resolve()
        self.source = root / "Test helper"
        self.tools = root / "Library/PrivilegedHelperTools"
        self.helper = self.tools / LABEL
        self.marker = self.tools / "io.github.rainwatcher2077.openlid.active"
        self.job = root / "Library/LaunchDaemons" / (LABEL + ".plist")
        self.loaded = root / "loaded"
        self.sleep = root / "sleep-disabled"
        self.sleep.write_text("1\n")
        (root / "Library").mkdir()

    def invoke(self, action="install", version="a", fail="", success=True):
        self.source.write_text("Fixture " + version)
        digest = hashlib.sha256(self.source.read_bytes()).hexdigest()
        if fail == "digest":
            digest = "0" * 64
        plist = (RESOURCES / "helper.plist").read_text()
        plist = plist.replace("__UID__", "501").replace("__CDHASH__", version * 40)
        plist = plist.replace("/Library/", str(self.root / "Library") + "/")
        shell = isolated_installer().replace("__PLIST__", plist.rstrip() if action == "install" else "")
        events = self.root / "events"
        events.write_text("")
        result = subprocess.run(
            ["/bin/sh", "-s"], input=shell, text=True, capture_output=True, timeout=10,
            cwd=self.root, env={
                "ROOT": str(self.root), "HOME": str(self.root), "TMPDIR": str(self.root),
                "PATH": str(self.root), "SOURCE": str(self.source), "ACTION": action,
                "EXPECTED_SHA": digest, "FAIL": fail,
            },
        )
        self.assertEqual(result.returncode, 0 if success else 1, result.stderr)
        self.assertEqual(list(self.tools.glob(".openlid.*")), [])
        return events.read_text().splitlines()

    def check_installed(self, version):
        self.assertEqual(self.helper.read_text(), "Fixture " + version)
        self.assertEqual(self.loaded.read_bytes(), self.helper.read_bytes())
        self.assertEqual(self.helper.stat().st_mode & 0o777, 0o755)
        self.assertEqual(self.job.stat().st_mode & 0o777, 0o644)
        job = plistlib.loads(self.job.read_bytes())
        self.assertEqual(job["Label"], LABEL)
        self.assertEqual(job["ProgramArguments"], [str(self.helper), "501", version * 40])

    def check_removed(self):
        for path in (self.helper, self.job, self.marker, self.loaded):
            self.assertFalse(path.exists(), path)

    def test_install_update_and_remove_without_ownership(self):
        self.assertEqual(self.invoke(), ["verify", "print", "bootstrap"])
        self.check_installed("a")
        self.assertEqual(self.invoke(version="b"), ["verify", "print", "bootout", "bootstrap"])
        self.check_installed("b")
        self.assertEqual(self.invoke("uninstall"), ["print", "bootout"])
        self.check_removed()
        self.assertEqual(self.sleep.read_text(), "1\n")

    def test_failed_bootstrap_removes_new_files_or_reloads_old_job(self):
        self.invoke(fail="bootstrap", success=False)
        self.check_removed()
        self.invoke()
        old_job = self.job.read_bytes()
        events = self.invoke(version="b", fail="bootstrap", success=False)
        self.assertEqual(events, ["verify", "print", "bootout", "bootstrap", "bootstrap"])
        self.check_installed("a")
        self.assertEqual(self.job.read_bytes(), old_job)

    def test_verification_rejects_before_stopping_service(self):
        self.invoke()
        self.marker.touch(mode=0o600)
        for failure in ("owner", "digest", "signature"):
            with self.subTest(failure=failure):
                events = self.invoke(version="b", fail=failure, success=False)
                self.assertEqual(events, ["verify"] if failure == "signature" else [])
                self.check_installed("a")
                self.assertTrue(self.marker.exists())
                self.assertEqual(self.sleep.read_text(), "1\n")

    def test_invalid_marker_is_not_authority_to_change_sleep(self):
        self.invoke()
        self.marker.touch(mode=0o600)
        self.marker.chmod(0o644)
        for case in ("wrong mode", "multiple links"):
            with self.subTest(case=case):
                if case == "multiple links":
                    self.marker.chmod(0o600)
                    os.link(self.marker, self.root / "second-link")
                events = self.invoke("uninstall", success=False)
                self.assertNotIn("restore", events)
                self.check_installed("a")
                self.assertTrue(self.marker.exists())
                self.assertEqual(self.sleep.read_text(), "1\n")

    def test_update_releases_owned_setting_before_bootstrap(self):
        self.invoke()
        self.marker.touch(mode=0o600)
        self.assertEqual(
            self.invoke(version="b"),
            ["verify", "print", "bootout", "restore", "readback", "bootstrap"],
        )
        self.check_installed("b")
        self.assertFalse(self.marker.exists())
        self.assertEqual(self.sleep.read_text(), "0\n")

    def test_uninstall_recovers_only_owned_setting(self):
        self.invoke()
        self.marker.touch(mode=0o600)
        for failure in ("restore", "unchanged"):
            with self.subTest(failure=failure):
                events = self.invoke("uninstall", fail=failure, success=False)
                verify = ["readback"] if failure == "unchanged" else []
                self.assertEqual(events, ["print", "bootout", "restore", *verify, "bootstrap"])
                self.check_installed("a")
                self.assertTrue(self.marker.exists())
                self.assertEqual(self.sleep.read_text(), "1\n")
        self.assertEqual(self.invoke("uninstall"), ["print", "bootout", "restore", "readback"])
        self.check_removed()
        self.assertEqual(self.sleep.read_text(), "0\n")


if __name__ == "__main__":
    unittest.main(verbosity=2)
