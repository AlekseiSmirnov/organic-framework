"""Regression tests for bin/of-dispatch native of-rs CLI routing."""
import importlib.machinery
import importlib.util
import os
import sys
import tempfile
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
DISPATCH_PATH = os.path.join(HERE, "..", "bin", "of-dispatch")


def _load_dispatch():
    loader = importlib.machinery.SourceFileLoader("of_dispatch_mod", DISPATCH_PATH)
    mod = importlib.util.module_from_spec(importlib.util.spec_from_loader("of_dispatch_mod", loader))
    loader.exec_module(mod)
    return mod


class TestOfDispatchNativeRouting(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.dispatch = _load_dispatch()

    def test_native_cli_ok_who_json_and_status_task_flags(self):
        ok = self.dispatch._native_cli_ok
        # `of who` with --org and --json routes natively to of-rs cli
        self.assertTrue(ok(["who"]))
        self.assertTrue(ok(["who", "--org", "demo"]))
        self.assertTrue(ok(["who", "--org", "demo", "--json"]))
        self.assertTrue(ok(["who", "--org=demo", "--json"]))
        self.assertTrue(ok(["who", "--json"]))
        self.assertFalse(ok(["who", "--help"]))
        self.assertFalse(ok(["who", "--unknown-flag"]))

        # `of status` with --done-task / --reopen-task routes natively to of-rs cli
        self.assertTrue(ok(["status", "working", "--done-task", "AS-42"]))
        self.assertTrue(ok(["status", "working", "--done-task=AS-42"]))
        self.assertTrue(ok(["status", "working", "--reopen-task", "AS-42", "--note", "still failing"]))
        self.assertTrue(ok(["status", "working", "--note", "- bullet item", "--done-task", "AS-42"]))
        self.assertTrue(ok(["status", "waiting", "--on", "founder", "--org", "demo"]))
        self.assertFalse(ok(["status", "working", "--help"]))
        self.assertFalse(ok(["status", "working", "--json"]))
        self.assertFalse(ok(["status", "working", "--work", "w1"]))

        # `of asks reassign` stays on Python compatibility path
        self.assertFalse(ok(["asks", "reassign", "AS-1", "--to", "demo_new"]))

    def test_main_execs_of_rs_for_who_json_and_status_done_task(self):
        with tempfile.TemporaryDirectory() as tmp:
            org_dir = os.path.join(tmp, "demo-org")
            os.makedirs(org_dir)
            with open(os.path.join(org_dir, "Benchfile.lock"), "w") as fh:
                fh.write("{}\n")
            fake_rs = os.path.join(tmp, "of-rs")
            with open(fake_rs, "w") as fh:
                fh.write("#!/bin/sh\n")
            os.chmod(fake_rs, 0o755)

            for argv in (
                ["of-dispatch", "of", "who", "--org", "demo", "--json"],
                ["of-dispatch", "of", "status", "working", "--done-task", "AS-42"],
            ):
                exec_calls = []

                def fake_execve(exe, cmd, env):
                    exec_calls.append((exe, cmd, env))
                    raise SystemExit(0)

                with mock.patch.object(sys, "argv", argv), \
                        mock.patch.dict(os.environ, {"OF_USE_PYTHON": ""}, clear=False), \
                        mock.patch.object(self.dispatch.of_impl, "resolve", return_value={
                            "name": "v2", "bench": True, "org": "demo", "executable": "/unused/of",
                        }), \
                        mock.patch.object(self.dispatch.of_impl, "find_org", return_value={"name": "demo", "path": org_dir}), \
                        mock.patch.object(self.dispatch.shutil, "which", return_value=fake_rs), \
                        mock.patch.object(os, "execve", side_effect=fake_execve):
                    with self.assertRaises(SystemExit):
                        self.dispatch.main()
                self.assertEqual(len(exec_calls), 1, argv)
                self.assertEqual(exec_calls[0][0], fake_rs)
                self.assertEqual(exec_calls[0][1], [fake_rs, "cli", *argv[2:]])


if __name__ == "__main__":
    unittest.main()
