//! Function and call projection for the optional syntax evaluation fixtures.
use rulite_codegraph::{ingest_dir, ingest_ts::ingest_ts_dir, NodeKind};
fn main() -> std::io::Result<()> {
    let path = std::path::Path::new("src");
    for g in [ingest_dir(path)?, ingest_ts_dir(path)?] {
        for id in 0..g.node_count() as u32 {
            if g.kind_of(id) == NodeKind::Function {
                println!("fn\t{}\t{}", g.path_of(id), g.name_of(id));
            }
        }
        for e in &g.edges {
            if g.edge_kind_dict.value(e.kind) == Some("calls") {
                println!(
                    "call\t{}\t{}\t{}\t{}",
                    g.path_of(e.src),
                    g.name_of(e.src),
                    g.path_of(e.dst),
                    g.name_of(e.dst)
                );
            }
        }
    }
    Ok(())
}
