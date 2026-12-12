import unittest

from run_bench_compare import check_native_gates, fmt_ms


class FrameTest(unittest.TestCase):
    def test_named_gates(self):
        lines = [q + " PASS exact" for q in "Q1 Q2 Q2c Q3 Q3-v2 Q4 Q4-v2 Q5 Q5-v3".split()]
        self.assertEqual(check_native_gates("\n".join(lines)), 9)
        for i in range(len(lines)):
            with self.assertRaises(SystemExit):
                check_native_gates("\n".join(lines[:i] + lines[i+1:] + ["Q26 PASS"] * 30))
        with self.assertRaises(SystemExit):
            check_native_gates("\n".join(lines + ["Q5 FAIL"]))

    def test_resolution(self):
        self.assertEqual(fmt_ms(0), "unresolved")
        self.assertEqual(fmt_ms(-1), "unresolved")


if __name__ == "__main__":
    unittest.main()
