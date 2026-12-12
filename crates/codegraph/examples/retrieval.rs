//! Offline benchmark adapter. Run inside a fixture directory with a crates/ subtree.
use rulite_codegraph::{ingest_dir_with_policy, DecodePolicy};
fn main() -> std::io::Result<()> {
    let r = ingest_dir_with_policy(
        std::path::Path::new("crates"),
        DecodePolicy::SkipInvalidUtf8,
    )?;
    for bad in r.skipped {
        eprintln!("{}", bad.path.display());
    }
    let g = r.graph;
    for e in &g.edges {
        if g.edge_kind_dict.value(e.kind) == Some("calls") {
            println!(
                "{}\t{}\t{}\t{}",
                g.path_of(e.src),
                g.name_of(e.src),
                g.path_of(e.dst),
                g.name_of(e.dst)
            );
        }
    }
    Ok(())
}
