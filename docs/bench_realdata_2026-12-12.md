# NYC Green Taxi · January 2024 · 56,551 rows

One [NYC TLC release](https://www.nyc.gov/site/tlc/about/tlc-trip-record-data.page)
on one Apple M1 (16 GiB, macOS 26.7.3). The results apply only to this
two-column projection and its skew. Python 3.12.16, PyArrow 26.0.1,
DuckDB 2.0.1, SQLite 3.54.1, rustc 1.100.1, release with
target-cpu=native. The shared machine also ran a paced reader test.

The [file](https://d37ci6vzurychx.cloudfront.net/trip-data/green_tripdata_2024-01.parquet) has SHA-256
`1512a953bed564ac68dcb622827424dfb4f68ad93c2a4572e50ef6ab0b09c1ad`.
There are 2,225 distinct fares, no null fares, and a range of −7,000 to
142,260 cents. Payment has five observed codes and 3,415 missing values
(6.04%). The largest bucket has 36,660 rows.
The [driver](../scripts/bench_compare/tlc.py) converts decimal fares to integer
cents, rejects fractional cents and reserves code 0 for missing payments after
checking for collisions. F7 uses the resulting non-null Parquet file
(95,737 bytes). SQLite inserts the same integers. DuckDB
reads the original file with rounding and coalescing in a view.

## BEFORE/AFTER

For all rows, two complete preflight rounds against the Python integer oracle
must pass before recording times. Every later output must still match,
including each group key, count and sum. All five queries run in a fixed
order per fresh store. The table gives column medians over 16 rounds,
rotating and reversing engine order. [Raw samples in ns](checks/tlc.json).
The five queries count and sum all fares, count and sum above 7,000 cents
(431 rows, 0.76%), find min and max, count and sum positive fares, and
aggregate all six payment buckets.

| Path | Bytes | Load ms | Prepare ms | Sum ms | High ms | Min/max ms | Positive ms | Group ms |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| F7 buffered (before) | 905,043 | 78.23185 | 0.37029 | 0.05965 | 0.06094 | 0.10600 | 0.05583 | 0.26542 |
| F7 file (after) | 905,027 | 51.06190 | 0.40271 | 0.04027 | 0.06196 | 0.08981 | 0.05542 | 0.26042 |
| SQLite RAM | 634,880 | 43.42323 | included | 2.87410 | 2.25369 | 4.38513 | 4.32533 | 13.43587 |
| DuckDB Parquet t1 | 1,362,284 | 22.93348 | included | 3.14879 | 3.20446 | 3.03729 | 3.79921 | 5.12696 |

The median shared normalization step was 82.702 ms
for extracting columns and writing the projected file. It is separate
from load. SQLite only needs the extracted arrays. DuckDB skips this step
and its load just opens a connection and defines views. F7 load includes
opening and publishing a store. Prepare includes converting the payment
column and preparing the Rul and filter operations. SQLite and DuckDB
plan inside their timed Python SQL calls. The [native example](../crates/bench/examples/tlc.rs)
times prepared engine operations in process, excluding process launch.
Bytes are store files, SQLite logical pages or the original DuckDB input,
respectively. They measure different representations and exclude peak RSS.
These timings cannot establish a general engine ranking.

File load changed by -34.73% versus the buffered reader in this run.
The opt-in file reader avoids copying the entire encoded input to a Vec
and uses batches of up to 65,536 rows. Both still materialize decoded data.
The new API also validates and publishes the schema and rows in one
durable epoch. The original buffered API commits creation and append
separately. The import rejects nulls before publication so they cannot
silently read as zero or empty strings.
The [initial pilot](checks/tlc-pilot.json) with default batches was slower
(53.30 to 55.16 ms). A [second pilot](checks/tlc-batch.json) tested the
larger batch size. Both pilots have nine measured rounds in rotating order.
The [16-round counterbalanced pilot](checks/tlc-balanced.json) with
large batches and two commits still took 54.88 ms versus 52.60 ms.
This motivated combining the two commits. Shared load and filesystem sync cost vary. Keep the original Read API and
treat variation after loading as noise since the query code is identical.

## Reproduce

```sh
python3 -m pip install duckdb==2.0.1 pyarrow==26.0.1
curl -fSL https://d37ci6vzurychx.cloudfront.net/trip-data/green_tripdata_2024-01.parquet -o /tmp/green.parquet
RUSTFLAGS='-C target-cpu=native' cargo build --locked --release --example tlc
python3 scripts/bench_compare/tlc.py /tmp/green.parquet > /tmp/results.json
```

The path-scoped TLC reference job checks the source digest and every answer
on Linux and uploads the measurements. No fixed CI timing target applies.
