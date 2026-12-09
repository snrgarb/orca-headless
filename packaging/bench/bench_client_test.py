#!/usr/bin/env python3
"""Unit checks for the read-only orcad probe in bench_client.py.

No live runtime is touched: a fake `/proc` tree supplies the command lines and
an injected owner lookup supplies the uids a fake tree cannot carry.
"""

import os
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import bench_client  # noqa: E402


def write_cmdline(root, pid, args):
    directory = Path(root) / str(pid)
    directory.mkdir()
    (directory / "cmdline").write_bytes(
        b"\0".join(argument.encode() for argument in args) + b"\0"
    )


class OrcadProbeTest(unittest.TestCase):
    def test_only_this_users_orcad_processes_count(self):
        with tempfile.TemporaryDirectory() as root:
            write_cmdline(
                root,
                100,
                ["node", "/opt/orca-server/orcad/orcad-server.js", "--port", "6768"],
            )
            write_cmdline(
                root,
                200,
                ["node", "/opt/orca-server/orcad/orcad-server.js", "--port", "6769"],
            )
            write_cmdline(
                root,
                300,
                [
                    "node",
                    "/opt/orca-server/orcad/out/cli/index.js",
                    "serve",
                    "--supervise",
                ],
            )
            # Not a supervisor: the same bundle without serve --supervise.
            write_cmdline(
                root,
                400,
                ["node", "/opt/orca-server/orcad/out/cli/index.js", "status"],
            )
            # Mentions the bundle path in a shell command; not an orcad process.
            write_cmdline(root, 500, ["sh", "-c", "grep orcad-server.js"])
            write_cmdline(
                root,
                600,
                ["node", "/opt/orca-server/orcad/session-scanner-service-entry.js"],
            )
            write_cmdline(
                root,
                700,
                ["node", "/opt/orca-server/orcad/daemon-entry.js", "--socket", "/tmp/x"],
            )
            uid = os.geteuid()
            uids = {
                100: uid + 1,
                200: uid,
                300: uid,
                400: uid,
                500: uid,
                600: uid,
                700: uid + 1,
            }
            found = bench_client.find_orcad_processes(
                root, uid=uid, owned_by=lambda pid: uids[pid]
            )
            self.assertEqual([row["pid"] for row in found], [200, 300, 600])
            self.assertEqual(
                {row["pid"]: row["role"] for row in found},
                {200: "orcad-server", 300: "supervisor", 600: "session-scanner"},
            )

    def test_home_paths_are_redacted_from_the_reason(self):
        text = "no readable /home/alice/.config/orca/orca-runtime.json: gone"
        self.assertEqual(
            bench_client.redact_home(text, "/home/alice"),
            "no readable ~/.config/orca/orca-runtime.json: gone",
        )

    def test_process_uid_reads_the_real_proc_stat(self):
        # The real /proc: this process's directory is owned by this uid.
        self.assertEqual(bench_client.process_uid(os.getpid()), os.getuid())
        # A pid no kernel can allocate has no /proc entry to match.
        self.assertIsNone(bench_client.process_uid(99_999_999))

    def test_a_result_file_is_never_overwritten(self):
        with tempfile.TemporaryDirectory() as root:
            path = os.path.join(root, "out.json")
            bench_client.write_new_file(path, "first")
            with self.assertRaises(SystemExit):
                bench_client.write_new_file(path, "second")
            with open(path, "r", encoding="utf-8") as handle:
                self.assertEqual(handle.read(), "first")


if __name__ == "__main__":
    unittest.main()
