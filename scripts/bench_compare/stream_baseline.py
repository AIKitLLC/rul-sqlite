"""Emit the old API equivalent of the stream example into an isolated baseline tree."""
import sys
from pathlib import Path

src = Path('crates/engine/examples/stream.rs').read_text()
for old, new in [('let mut cursor = db.cursor();', ''),
                 ('let r = cursor.current();', 'let r = db.reader();'),
                 ('cursor.wait_for_change(', 'thread::sleep('),
                 ('r.table_ref(1)', 'r.table(1)')]:
    if src.count(old) != 1:
        raise RuntimeError('unexpected source')
    src = src.replace(old, new)
with (Path(sys.argv[1]) / 'crates/engine/examples/stream.rs').open('x') as f:
    f.write(src)
