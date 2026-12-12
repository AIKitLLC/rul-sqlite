import random
import unittest
from check_size import check, RAW_LIMIT, GZIP_LIMIT

HEADER = b"\0asm\x01\0\0\0"


class BudgetTest(unittest.TestCase):
    def test_raw_boundary(self):
        check(HEADER.ljust(RAW_LIMIT, b"\0"))
        with self.assertRaisesRegex(ValueError, "raw exceeds budget by 1 byte"):
            check(HEADER.ljust(RAW_LIMIT + 1, b"\0"))

    def test_compressed_limit_independent_of_raw(self):
        with self.assertRaisesRegex(ValueError, "gzip exceeds budget"):
            check(HEADER + random.Random(81).randbytes(GZIP_LIMIT + 1024))

    def test_wrong_artifact(self):
        with self.assertRaisesRegex(ValueError, "WebAssembly"):
            check(b"build failed")


if __name__ == "__main__":
    unittest.main()
