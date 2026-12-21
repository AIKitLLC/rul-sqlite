//! ask_arrow — "ask an Arrow IPC file anything" (issue #315).
//!
//! Thin wrapper over `rulite_interchange::ask`: ingests a local Arrow
//! IPC (file-format) file via `import_arrow_ipc` into a throwaway
//! store and answers aggregates through the frame/glue path, printing
//! the same stable lines as `ask_csv` so results diff against the
//! reference.
//!
//! Usage:
//!   ask_arrow <file.arrow> [--count] [--sum <col>] [--min <col>]
//!                          [--max <col>] [--avg <col>] [--group-by <col>]

use rulite_interchange::ask::{main_entry, BatchFormat};

fn main() {
    std::process::exit(main_entry("ask_arrow", BatchFormat::ArrowIpc));
}
