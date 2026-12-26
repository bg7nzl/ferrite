#!/usr/bin/env python3
"""APRS-56.7 (ferrite#566): host tests for tools/regcheck.py: `python3 -m unittest discover -s tools/tests`.

APRS stopped decoding after hours on some radios (0.9.11 and 0.9.12): registers changed by tasks at different
priorities (ADC1's CTRL2, the APB clock enables) with a plain read-modify-write, which a preempting change could
undo. These feed the check made-up firmware sources: a plain `modify` of one fails it, `modify_shared` passes, and
the tree as it is passes.
"""
import os
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..")
CHECK = os.path.join(HERE, "regcheck.py")


def run(src, name="audio.rs"):
    with tempfile.TemporaryDirectory() as root:
        d = os.path.join(root, "firmware/src/hal")
        os.makedirs(d)
        with open(os.path.join(d, name), "w") as f:
            f.write(src)
        r = subprocess.run([sys.executable, CHECK, root], capture_output=True, text=True)
        return r.returncode, r.stdout


class RegCheck(unittest.TestCase):
    def test_plain_modify_of_a_shared_register_fails(self):
        for reg in ["ADC_CTRL2", "CRM_APB1EN", "CRM_APB2EN", "u.en_reg"]:
            code, out = run(f"pub fn capture_start() {{\n    modify({reg}, 0, 1);\n}}\n")
            self.assertEqual(code, 1, reg)
            self.assertIn("audio.rs:2", out)

    def test_modify_shared_and_other_registers_pass(self):
        src = "fn a() {\n    super::modify_shared(ADC_CTRL2, 0, 1);\n    modify(ADC_STS, 1, 0);\n    modify(c + CH_CTRL, 0, 1);\n}\n"
        self.assertEqual(run(src)[0], 0)

    def test_a_comment_is_not_code(self):
        self.assertEqual(run("// modify(ADC_CTRL2, 0, 1) was the bug\nfn a() {}\n")[0], 0)

    def test_a_new_hal_file_is_checked_too(self):
        code, out = run("pub fn setup() {\n    modify(CRM_APB1EN, 0, 1);\n}\n", name="new_hal.rs")
        self.assertEqual(code, 1)
        self.assertIn("new_hal.rs:2", out)

    def test_the_tree_passes(self):
        r = subprocess.run([sys.executable, CHECK], capture_output=True, text=True)
        self.assertEqual(r.returncode, 0, r.stdout)


if __name__ == "__main__":
    unittest.main()
