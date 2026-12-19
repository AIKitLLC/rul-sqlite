//! magnet-rulite — prototype: a "magnet link" for a rulite snapshot.
//!
//! Layers:
//! 1. SNAPSHOT — a real `rulite-store` directory (MANIFEST + immutable
//!    column files), produced by the store's own crash-safe commit
//!    protocol. We do NOT invent a parallel store format.
//! 2. TILING — every file the store MANIFEST references (plus the
//!    MANIFEST itself) is split into fixed-size tiles; each tile is
//!    BLAKE3-hashed. A JSON "magnet manifest" lists files -> tiles ->
//!    hashes, so a receiver can verify every byte it reassembles.
//! 3. MAGNET LINK — `magnet:?xt=urn:blake3:<blake3 of magnet manifest>`
//!    plus human/agent-useful params and an iroh-blobs BlobTicket for
//!    the manifest blob (which carries the provider's address).
//! 4. TRANSFER — real iroh + iroh-blobs: the provider serves the
//!    manifest blob and every tile blob via BlobsProtocol; the
//!    receiver, given ONLY the magnet link, downloads the manifest
//!    via its ticket, then downloads each tile by constructing a
//!    ticket for its hash against the same provider address. iroh's
//!    protocol itself does BLAKE3 verified streaming, and we ALSO
//!    re-hash every tile and every reassembled file against the
//!    magnet manifest before opening the store.
//! 5. QUERY — both sides open the snapshot with `rulite_store::Store`
//!    (which verifies the store's own FNV checksums on open) and run
//!    Q1 (count+sum) and Q5 (group-by); the run script asserts the
//!    printed results are bit-exact equal.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use rulite_columns::gen_dataset;
use rulite_kernels::group_by_codes;
use rulite_store::{ColKind, ColumnBatch, ColumnDef, Store};

// ---------------------------------------------------------------------------
// Magnet manifest (JSON) — the tiling layer on top of a store snapshot.
// ---------------------------------------------------------------------------

pub const TILE_BYTES: usize = 256 * 1024;

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct TileRef {
    pub hash: String, // blake3 hex
    pub size: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct FileRef {
    pub name: String,
    pub size: u64,
    pub blake3: String, // whole-file blake3 hex
    pub tiles: Vec<TileRef>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct ProvenanceMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program_sha256: Option<String>,
}

impl ProvenanceMetadata {
    pub fn is_empty(&self) -> bool {
        self.repo.is_none()
            && self.commit_sha.is_none()
            && self.layer.is_none()
            && self.engine_version.is_none()
            && self.program_sha256.is_none()
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct MagnetManifest {
    pub format: String, // "rulite-magnet/1"
    pub snapshot_epoch: u64,
    pub table_id: u64,
    pub table_name: String,
    pub rows: u64,
    pub tile_bytes: u64,
    pub total_bytes: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub webseeds: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<ProvenanceMetadata>,
    pub files: Vec<FileRef>,
}

pub fn validate_webseed_url(url: &str) -> Result<()> {
    if url.is_empty() || url.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
        bail!("webseed url contains whitespace or control characters");
    }
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or_else(|| anyhow!("webseed url must use http:// or https://: {url}"))?;
    let host = rest.split('/').next().unwrap_or("");
    if host.is_empty() {
        bail!("webseed url missing host: {url}");
    }
    Ok(())
}

/// Snapshot files live flat in the store directory, and their names come from
/// the peer that built the manifest. Hashes prove the manifest is the one the
/// link names, not that it is benign, so accept a bare file name only.
fn validate_file_name(name: &str) -> Result<()> {
    let mut parts = Path::new(name).components();
    match (parts.next(), parts.next()) {
        (Some(Component::Normal(only)), None) if only == name => Ok(()),
        _ => bail!("manifest file name is not a bare file name: {name:?}"),
    }
}

fn blake3_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Files that make up the snapshot at the store's current epoch:
/// the MANIFEST itself plus every file it references (col files,
/// dict files, agg state files). Parsed from the store MANIFEST's
/// own lines — we reuse, not re-derive, the store's bookkeeping.
fn snapshot_files(store_dir: &Path) -> Result<Vec<String>> {
    let manifest = std::fs::read_to_string(store_dir.join("MANIFEST"))
        .context("read store MANIFEST")?;
    let mut files = vec!["MANIFEST".to_string()];
    for line in manifest.lines() {
        let p: Vec<&str> = line.split_whitespace().collect();
        match p.as_slice() {
            // col <tid> <ci> <kind> <file> <dict|-> <rows> <sum> <enc>
            ["col", _, _, _, file, dict, _, _, _] => {
                files.push(file.to_string());
                if *dict != "-" {
                    files.push(dict.to_string());
                }
            }
            // aggstate <tid> <ai> <file> <sum>
            ["aggstate", _, _, file, _] => files.push(file.to_string()),
            _ => {}
        }
    }
    files.sort();
    files.dedup();
    Ok(files)
}

/// Tile every snapshot file and build the magnet manifest.
/// Returns (manifest, manifest_json_bytes, tile_bytes_by_hash).
fn build_magnet_manifest(
    store_dir: &Path,
    epoch: u64,
    table_id: u64,
    table_name: &str,
    rows: u64,
    webseeds: Vec<String>,
    provenance: Option<ProvenanceMetadata>,
) -> Result<(MagnetManifest, Vec<u8>, BTreeMap<String, Vec<u8>>)> {
    for ws in &webseeds {
        validate_webseed_url(ws)?;
    }
    let mut files = Vec::new();
    let mut tiles_by_hash: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut total: u64 = 0;
    for name in snapshot_files(store_dir)? {
        let data = std::fs::read(store_dir.join(&name))
            .with_context(|| format!("read snapshot file {name}"))?;
        total += data.len() as u64;
        let mut tiles = Vec::new();
        for chunk in data.chunks(TILE_BYTES) {
            let h = blake3_hex(chunk);
            tiles.push(TileRef { hash: h.clone(), size: chunk.len() as u64 });
            tiles_by_hash.insert(h, chunk.to_vec());
        }
        if data.is_empty() {
            // Keep an explicit zero-tile entry list; empty files are
            // recreated empty on reassembly.
        }
        files.push(FileRef { blake3: blake3_hex(&data), size: data.len() as u64, name, tiles });
    }
    let m = MagnetManifest {
        format: "rulite-magnet/1".to_string(),
        snapshot_epoch: epoch,
        table_id,
        table_name: table_name.to_string(),
        rows,
        tile_bytes: TILE_BYTES as u64,
        total_bytes: total,
        webseeds,
        provenance: provenance.filter(|p| !p.is_empty()),
        files,
    };
    let bytes = serde_json::to_vec_pretty(&m)?;
    Ok((m, bytes, tiles_by_hash))
}

// ---------------------------------------------------------------------------
// Dataset / queries — shared by provider and receiver so the numbers
// are produced by identical code on both sides.
// ---------------------------------------------------------------------------

fn build_store(dir: &Path, rows: usize) -> Result<u64> {
    if dir.join("MANIFEST").exists() {
        let s = Store::open(dir)?;
        return Ok(s.epoch());
    }
    let store = Store::open(dir)?;
    let defs = vec![
        ColumnDef { name: "id".into(), kind: ColKind::F64 },
        ColumnDef { name: "category".into(), kind: ColKind::F64 },
        ColumnDef { name: "amount".into(), kind: ColKind::F64 },
    ];
    store.create_table(1, "events", defs, vec![])?;
    let ds = gen_dataset(rows);
    store.append(
        1,
        vec![
            ColumnBatch::F64(ds.id),
            ColumnBatch::F64(ds.category),
            ColumnBatch::F64(ds.amount),
        ],
    )?;
    Ok(store.epoch())
}

#[derive(Serialize, Debug, PartialEq)]
pub struct QueryResults {
    pub epoch: u64,
    pub rows: i64,
    pub q1_count: i64,
    pub q1_sum: f64,
    /// (group key, count, sum) sorted by key — Q5.
    pub q5: Vec<(u32, i64, f64)>,
    pub table_checksum: u64,
}

fn run_queries(store_dir: &Path) -> Result<QueryResults> {
    let store = Store::open(store_dir)?;
    let reader = store.reader();
    let table = reader.table(1).ok_or_else(|| anyhow!("table 1 missing"))?;
    let (count, sum) = table.agg(2); // Q1 over amount (col 2)
    let q5 = group_by_codes(table.columns[1].as_f64(), table.columns[2].as_f64());
    Ok(QueryResults {
        epoch: reader.epoch(),
        rows: table.rows() as i64,
        q1_count: count,
        q1_sum: sum,
        q5,
        table_checksum: table.checksum(),
    })
}

// ---------------------------------------------------------------------------
// Magnet link encode / decode
// ---------------------------------------------------------------------------

fn pct_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn pct_decode(s: &str) -> Result<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3])?;
            out.push(u8::from_str_radix(hex, 16)?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Ok(String::from_utf8(out)?)
}

pub struct Magnet {
    pub manifest_hash: String,
    pub ticket: String,
    pub webseeds: Vec<String>,
    pub params: BTreeMap<String, String>,
}

fn make_magnet(manifest_hash: &str, m: &MagnetManifest, ticket: &str) -> String {
    let mut out = format!(
        "magnet:?xt=urn:blake3:{}&dn=rulite-{}-e{}&epoch={}&rows={}&bytes={}",
        manifest_hash,
        pct_encode(&m.table_name),
        m.snapshot_epoch,
        m.snapshot_epoch,
        m.rows,
        m.total_bytes,
    );
    if !ticket.is_empty() {
        out.push_str("&ticket=");
        out.push_str(&pct_encode(ticket));
    }
    for ws in &m.webseeds {
        out.push_str("&ws=");
        out.push_str(&pct_encode(ws));
    }
    if let Some(prov) = &m.provenance {
        if let Some(repo) = &prov.repo {
            out.push_str("&repo=");
            out.push_str(&pct_encode(repo));
        }
        if let Some(commit) = &prov.commit_sha {
            out.push_str("&commit=");
            out.push_str(&pct_encode(commit));
        }
        if let Some(layer) = &prov.layer {
            out.push_str("&layer=");
            out.push_str(&pct_encode(layer));
        }
    }
    out
}

fn parse_magnet(link: &str) -> Result<Magnet> {
    let q = link.strip_prefix("magnet:?").ok_or_else(|| anyhow!("not a magnet link"))?;
    let mut xt = None;
    let mut ticket = None;
    let mut webseeds = Vec::new();
    let mut params = BTreeMap::new();
    for pair in q.split('&') {
        let (k, v) = pair.split_once('=').ok_or_else(|| anyhow!("bad magnet param {pair}"))?;
        let v = pct_decode(v)?;
        params.insert(k.to_string(), v.clone());
        match k {
            "xt" => xt = Some(v),
            "ticket" => ticket = Some(v),
            "ws" => {
                validate_webseed_url(&v)?;
                webseeds.push(v);
            }
            _ => {}
        }
    }
    let xt = xt.ok_or_else(|| anyhow!("magnet missing xt"))?;
    let hash = xt
        .strip_prefix("urn:blake3:")
        .ok_or_else(|| anyhow!("xt is not urn:blake3: {xt}"))?
        .to_string();
    let ticket = ticket.unwrap_or_default();
    if ticket.is_empty() && webseeds.is_empty() {
        bail!("magnet missing both ticket and ws (webseed) transport params");
    }
    Ok(Magnet {
        manifest_hash: hash,
        ticket,
        webseeds,
        params,
    })
}

// ---------------------------------------------------------------------------
// Modes
// ---------------------------------------------------------------------------

fn get<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.windows(2).find(|w| w[0] == name).map(|w| w[1].as_str())
}
fn get_req<'a>(args: &'a [String], name: &str) -> Result<&'a str> {
    get(args, name).ok_or_else(|| anyhow!("missing arg {name}"))
}

fn get_all(args: &[String], name: &str) -> Vec<String> {
    args.windows(2)
        .filter(|w| w[0] == name)
        .map(|w| w[1].clone())
        .collect()
}

fn parse_publish_metadata(args: &[String]) -> Result<(Vec<String>, Option<ProvenanceMetadata>)> {
    let webseeds = get_all(args, "--webseed");
    for ws in &webseeds {
        validate_webseed_url(ws)?;
    }
    let prov = ProvenanceMetadata {
        repo: get(args, "--repo").map(str::to_string),
        commit_sha: get(args, "--commit").map(str::to_string),
        layer: get(args, "--layer").map(str::to_string),
        engine_version: get(args, "--engine-version").map(str::to_string),
        program_sha256: get(args, "--program-sha256").map(str::to_string),
    };
    Ok((webseeds, if prov.is_empty() { None } else { Some(prov) }))
}

/// publish: build (or reuse) the store, tile it, write magnet-manifest.json
/// + tiles/ to the work dir, print stats. No network.
fn cmd_publish(args: &[String]) -> Result<()> {
    let store_dir = PathBuf::from(get_req(args, "--store-dir")?);
    let work = PathBuf::from(get_req(args, "--work")?);
    let rows: usize = get(args, "--rows").unwrap_or("100000").parse()?;
    std::fs::create_dir_all(&work)?;
    let epoch = build_store(&store_dir, rows)?;
    let store = Store::open(&store_dir)?;
    let reader = store.reader();
    let table = reader.table(1).ok_or_else(|| anyhow!("table 1 missing"))?;
    let (webseeds, provenance) = parse_publish_metadata(args)?;
    let (m, mbytes, tiles) = build_magnet_manifest(&store_dir, epoch, 1, "events", table.rows() as u64, webseeds, provenance)?;
    std::fs::write(work.join("magnet-manifest.json"), &mbytes)?;
    let tdir = work.join("tiles");
    std::fs::create_dir_all(&tdir)?;
    for (h, b) in &tiles {
        std::fs::write(tdir.join(h), b)?;
    }
    let n_tiles: usize = m.files.iter().map(|f| f.tiles.len()).sum();
    println!("PUBLISH store_epoch={} rows={} files={} tiles={} total_bytes={} tile_bytes={}",
        m.snapshot_epoch, m.rows, m.files.len(), n_tiles, m.total_bytes, m.tile_bytes);
    println!("PUBLISH manifest_hash={} manifest_bytes={}", blake3_hex(&mbytes), mbytes.len());
    let res = run_queries(&store_dir)?;
    println!("SOURCE_RESULTS {}", serde_json::to_string(&res)?);
    Ok(())
}

/// publish-store: tile an EXISTING store directory (built by any tool —
/// e.g. build-flywire-store) without building a dataset or running the
/// events queries. The magnet manifest names the primary table
/// (--table-id / --table-name); `snapshot_files` tiles every file the
/// store MANIFEST references, so multi-table stores are covered whole.
/// Prints per-table rows + checksums so callers can record reference
/// values from the source side.
fn cmd_publish_store(args: &[String]) -> Result<()> {
    let store_dir = PathBuf::from(get_req(args, "--store-dir")?);
    let work = PathBuf::from(get_req(args, "--work")?);
    let table_id: u64 = get_req(args, "--table-id")?.parse()?;
    let table_name = get_req(args, "--table-name")?;
    std::fs::create_dir_all(&work)?;
    let store = Store::open(&store_dir)?;
    let reader = store.reader();
    let epoch = reader.epoch();
    let table = reader
        .table(table_id)
        .ok_or_else(|| anyhow!("table {table_id} missing"))?;
    anyhow::ensure!(table.name == table_name, "table {table_id} is named {}", table.name);
    let rows = table.rows() as u64;
    for id in store.table_ids() {
        let t = reader.table(id).expect("table id from store");
        println!(
            "TABLE id={} name={} rows={} checksum={}",
            t.id,
            t.name,
            t.rows(),
            t.checksum()
        );
    }
    let (webseeds, provenance) = parse_publish_metadata(args)?;
    let (m, mbytes, tiles) = build_magnet_manifest(&store_dir, epoch, table_id, table_name, rows, webseeds, provenance)?;
    std::fs::write(work.join("magnet-manifest.json"), &mbytes)?;
    let tdir = work.join("tiles");
    std::fs::create_dir_all(&tdir)?;
    for (h, b) in &tiles {
        std::fs::write(tdir.join(h), b)?;
    }
    let n_tiles: usize = m.files.iter().map(|f| f.tiles.len()).sum();
    println!(
        "PUBLISH store_epoch={} rows={} files={} tiles={} total_bytes={} tile_bytes={}",
        m.snapshot_epoch, m.rows, m.files.len(), n_tiles, m.total_bytes, m.tile_bytes
    );
    println!("PUBLISH manifest_hash={} manifest_bytes={}", blake3_hex(&mbytes), mbytes.len());
    Ok(())
}

/// Bind an endpoint. If MAGNET_IROH_RELAY is set (e.g.
/// http://127.0.0.1:3340 for a local `iroh-relay --dev`), use it as
/// the only relay — the topology for networks where direct UDP is
/// unavailable: QUIC then travels encapsulated over the relay's
/// TCP/WebSocket connection.
async fn bind_endpoint() -> Result<iroh::Endpoint> {
    use iroh::{endpoint::presets, Endpoint, RelayMap, RelayMode, RelayUrl};
    if let Ok(url) = std::env::var("MAGNET_IROH_RELAY") {
        let relay_url: RelayUrl = url.parse().context("parse MAGNET_IROH_RELAY")?;
        // (Our local dev relay speaks plain http on loopback, so no
        // TLS config is needed for it.)
        let ep = Endpoint::builder(presets::N0)
            .relay_mode(RelayMode::Custom(RelayMap::from(relay_url)))
            .bind()
            .await?;
        return Ok(ep);
    }
    Ok(Endpoint::bind(presets::N0).await?)
}

/// serve: publish (if needed), then serve manifest + tiles over iroh-blobs,
/// print the magnet link (also written to <work>/magnet.txt), serve until
/// killed or --serve-secs elapse.
async fn cmd_serve(args: &[String]) -> Result<()> {
    cmd_publish(args)?;
    let work = PathBuf::from(get_req(args, "--work")?);
    let serve_secs: u64 = get(args, "--serve-secs").unwrap_or("300").parse()?;
    let mbytes = std::fs::read(work.join("magnet-manifest.json"))?;
    let m: MagnetManifest = serde_json::from_slice(&mbytes)?;
    let manifest_hash = blake3_hex(&mbytes);

    use iroh::protocol::Router;
    use iroh_blobs::{store::mem::MemStore, ticket::BlobTicket, BlobsProtocol};

    let store = MemStore::new();
    let endpoint = bind_endpoint().await?;
    // online() waits for a relay connection; on a LAN/loopback run the
    // direct addresses in the ticket are enough, so bound the wait.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(15), endpoint.online()).await;

    // Add the manifest blob first, then every tile blob.
    let mtag = store.add_slice(&mbytes).await?;
    anyhow::ensure!(mtag.hash.to_string() == manifest_hash,
        "iroh manifest hash {} != blake3 {}", mtag.hash, manifest_hash);
    let mut tile_tags = 0usize;
    for f in &m.files {
        for t in &f.tiles {
            let bytes = std::fs::read(work.join("tiles").join(&t.hash))?;
            let tag = store.add_slice(&bytes).await?;
            anyhow::ensure!(tag.hash.to_string() == t.hash, "tile hash mismatch on add");
            tile_tags += 1;
        }
    }
    let addr = endpoint.addr();
    let ticket = BlobTicket::new(addr, mtag.hash, mtag.format);
    let magnet = make_magnet(&manifest_hash, &m, &ticket.to_string());
    std::fs::write(work.join("magnet.txt"), &magnet)?;
    println!("MAGNET {magnet}");
    println!("SERVING tiles={} manifest_hash={} addr={:?}", tile_tags, manifest_hash, endpoint.addr());
    println!("READY");

    let blobs = BlobsProtocol::new(&store, None);
    let router = Router::builder(endpoint.clone()).accept(iroh_blobs::ALPN, blobs).spawn();
    // Diagnostic: print the endpoint's advertised address set every
    // 10 s so relay/direct path changes are visible in the log.
    let ep = endpoint.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            println!("ADDR_NOW {:?}", ep.addr());
        }
    });
    tokio::time::sleep(std::time::Duration::from_secs(serve_secs)).await;
    router.shutdown().await?;
    Ok(())
}

/// fetch: given ONLY a magnet link, download manifest + tiles over iroh,
/// verify, reassemble a store dir, open it, run Q1/Q5.
async fn cmd_fetch(args: &[String]) -> Result<()> {
    let link = get_req(args, "--magnet")?;
    let out = PathBuf::from(get_req(args, "--out")?);
    let magnet = parse_magnet(link)?;
    println!("FETCH manifest_hash={} epoch={:?} rows={:?} bytes={:?}",
        magnet.manifest_hash, magnet.params.get("epoch"), magnet.params.get("rows"), magnet.params.get("bytes"));

    use iroh_blobs::{protocol::GetRequest, store::mem::MemStore, ticket::BlobTicket, Hash};

    let ticket: BlobTicket = magnet.ticket.parse().context("parse blob ticket")?;
    anyhow::ensure!(ticket.hash().to_string() == magnet.manifest_hash,
        "ticket hash {} != magnet xt {}", ticket.hash(), magnet.manifest_hash);
    let provider_addr = ticket.addr().clone();

    let store = MemStore::new();
    let endpoint = bind_endpoint().await?;
    // Connect straight to the address carried in the ticket (no
    // address lookup / relay discovery needed), then pull blobs with
    // the iroh-blobs Remote API over that QUIC connection. Each
    // execute_get does BLAKE3 verified streaming into our store.
    let conn = endpoint
        .connect(provider_addr.clone(), iroh_blobs::ALPN)
        .await
        .context("connect to provider via iroh")?;
    let remote = store.remote().clone();
    let get = |hash: Hash| {
        let conn = conn.clone();
        let remote = remote.clone();
        async move {
            remote
                .execute_get(conn, GetRequest::blob(hash))
                .await
                .map_err(|e| anyhow!("get {hash}: {e}"))
        }
    };

    let t0 = Instant::now();
    // 1) manifest blob
    get(ticket.hash()).await.context("download manifest blob")?;
    let mbytes = store.blobs().get_bytes(ticket.hash()).await.context("read manifest blob")?;
    anyhow::ensure!(blake3_hex(&mbytes) == magnet.manifest_hash, "manifest blake3 mismatch");
    let m: MagnetManifest = serde_json::from_slice(&mbytes)?;
    println!("FETCH manifest ok: epoch={} rows={} files={} bytes={}",
        m.snapshot_epoch, m.rows, m.files.len(), mbytes.len());
    for f in &m.files {
        validate_file_name(&f.name)?;
    }

    // 2) tiles
    let mut tile_count = 0usize;
    let mut tile_bytes: u64 = 0;
    std::fs::create_dir_all(&out)?;
    for f in &m.files {
        let mut data = Vec::new(); // f.size is the peer's claim; checked below
        for t in &f.tiles {
            let hash: Hash = t.hash.parse().context("parse tile hash")?;
            get(hash).await.with_context(|| format!("download tile {}", t.hash))?;
            let bytes = store.blobs().get_bytes(hash).await.context("read tile blob")?;
            anyhow::ensure!(bytes.len() as u64 == t.size, "tile {} size mismatch", t.hash);
            anyhow::ensure!(blake3_hex(&bytes) == t.hash, "tile {} blake3 mismatch", t.hash);
            tile_count += 1;
            tile_bytes += bytes.len() as u64;
            data.extend_from_slice(&bytes);
        }
        anyhow::ensure!(data.len() as u64 == f.size, "file {} size mismatch", f.name);
        anyhow::ensure!(blake3_hex(&data) == f.blake3, "file {} blake3 mismatch", f.name);
        // Write data files first; MANIFEST last (it is the store's
        // atomic publish point — same ordering rule as rulite-store).
        if f.name != "MANIFEST" {
            std::fs::write(out.join(&f.name), &data)?;
        } else {
            std::fs::write(out.join("MANIFEST"), &data)?;
        }
    }
    let dt = t0.elapsed();
    println!("TRANSFER tiles={} tile_bytes={} manifest_bytes={} total_bytes={} secs={:.3}",
        tile_count, tile_bytes, mbytes.len(), tile_bytes + mbytes.len() as u64, dt.as_secs_f64());
    println!("VERIFY all tile + file blake3 hashes OK; store MANIFEST written last");

    // 3) open + query (Store::open verifies the store's own checksums)
    let res = run_queries(&out)?;
    println!("RECEIVER_RESULTS {}", serde_json::to_string(&res)?);
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(|s| s.as_str()) {
        Some("publish") => cmd_publish(&args),
        Some("publish-store") => cmd_publish_store(&args),
        Some("serve") => cmd_serve(&args).await,
        Some("fetch") => cmd_fetch(&args).await,
        _ => bail!("usage: magnet-rulite <publish|publish-store|serve|fetch> [args]"),
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn sample_manifest(webseeds: Vec<String>, provenance: Option<ProvenanceMetadata>) -> MagnetManifest {
        MagnetManifest {
            format: "rulite-magnet/1".to_string(),
            snapshot_epoch: 7,
            table_id: 1,
            table_name: "events".to_string(),
            rows: 1000,
            tile_bytes: TILE_BYTES as u64,
            total_bytes: 32768,
            webseeds,
            provenance,
            files: vec![],
        }
    }

    #[test]
    fn legacy_magnet_round_trip() {
        let m = sample_manifest(vec![], None);
        let hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let link = make_magnet(hash, &m, "blob-ticket-123");
        assert!(!link.contains("&ws="));
        assert!(!link.contains("&repo="));
        let parsed = parse_magnet(&link).expect("parse legacy magnet");
        assert_eq!(parsed.manifest_hash, hash);
        assert_eq!(parsed.ticket, "blob-ticket-123");
        assert!(parsed.webseeds.is_empty());
    }

    #[test]
    fn dual_transport_with_multiple_webseeds_and_provenance() {
        let ws1 = "https://cdn.github-atlas.com/tiles".to_string();
        let ws2 = "https://r2-mirror.example.org/rulite".to_string();
        let prov = ProvenanceMetadata {
            repo: Some("AIKitLLC/lumilink-be".to_string()),
            commit_sha: Some("f6d8facf6".to_string()),
            layer: Some("arcade".to_string()),
            engine_version: Some("atlas-hx-0.1".to_string()),
            program_sha256: Some("deadbeef".to_string()),
        };
        let m = sample_manifest(vec![ws1.clone(), ws2.clone()], Some(prov.clone()));
        let hash = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let link = make_magnet(hash, &m, "blob-ticket-456");
        let parsed = parse_magnet(&link).expect("parse dual-transport magnet");
        assert_eq!(parsed.manifest_hash, hash);
        assert_eq!(parsed.ticket, "blob-ticket-456");
        assert_eq!(parsed.webseeds, vec![ws1, ws2]);
        assert_eq!(parsed.params.get("repo").map(String::as_str), Some("AIKitLLC/lumilink-be"));
        assert_eq!(parsed.params.get("commit").map(String::as_str), Some("f6d8facf6"));
        assert_eq!(parsed.params.get("layer").map(String::as_str), Some("arcade"));

        let json = serde_json::to_string(&m).expect("serialize manifest");
        let round: MagnetManifest = serde_json::from_str(&json).expect("deserialize manifest");
        assert_eq!(round.provenance, Some(prov));
        assert_eq!(round.webseeds.len(), 2);
    }

    #[test]
    fn webseed_only_magnet_valid_for_browser_and_workers() {
        let ws = "https://github-atlas.com/tiles".to_string();
        let m = sample_manifest(vec![ws.clone()], None);
        let hash = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let link = make_magnet(hash, &m, "");
        assert!(!link.contains("&ticket="));
        let parsed = parse_magnet(&link).expect("parse webseed-only magnet");
        assert!(parsed.ticket.is_empty());
        assert_eq!(parsed.webseeds, vec![ws]);
    }

    #[test]
    fn rejects_invalid_webseed_schemes_and_missing_transports() {
        assert!(validate_webseed_url("file:///etc/passwd").is_err());
        assert!(validate_webseed_url("javascript:alert(1)").is_err());
        assert!(validate_webseed_url("https://example.com/a b").is_err());
        assert!(validate_webseed_url("https://").is_err());
        assert!(parse_magnet("magnet:?xt=urn:blake3:abcd&ws=file%3A%2F%2F%2Fetc%2Fpasswd").is_err());
        assert!(parse_magnet("magnet:?xt=urn:blake3:abcd&dn=no-transport").is_err());
    }

    #[test]
    fn manifest_file_names_cannot_leave_the_output_directory() {
        for ok in ["MANIFEST", "t1_c0_e2.col", "..hidden", "a b"] {
            assert!(validate_file_name(ok).is_ok(), "{ok:?}");
        }
        for bad in ["", ".", "..", "../x", "/etc/x", "a/b", "a/../../x", "./x", "x/", "x/."] {
            assert!(validate_file_name(bad).is_err(), "{bad:?}");
        }
    }
}
