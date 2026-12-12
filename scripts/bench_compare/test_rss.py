import unittest
from rss import BYTES_PER_ROW, SIZES, limit


class RssBudget(unittest.TestCase):
    def test_enforcement(self):
        for phase, slope in BYTES_PER_ROW.items():
            for rows in SIZES:
                bound = 16 * 1024**2 + slope * rows
                limit(phase, rows, bound)
                for invalid in (0, bound + 1):
                    with self.assertRaises(ValueError):
                        limit(phase, rows, invalid)


if __name__ == "__main__":
    unittest.main()
