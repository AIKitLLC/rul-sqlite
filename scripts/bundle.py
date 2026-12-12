"""Create and check the exact archive used for the MCP smoke tests."""
from pathlib import Path
import hashlib
import json
import os
import subprocess
import sys
import tempfile
import zipfile

from smoke_mcp import smoke


def sha(data):
    return hashlib.sha256(data).hexdigest()


def verify(path, digest, binary, revision):
    if sha(path.read_bytes()) != digest:
        raise ValueError("archive checksum mismatch")
    with zipfile.ZipFile(path) as z:
        if sorted(z.namelist()) != sorted([binary, "LICENSE-MIT", "build.json"]):
            raise ValueError("unexpected bundle files")
        meta = json.loads(z.read("build.json"))
        payload = z.read(binary)
        if meta["revision"] != revision or meta["binary_sha256"] != sha(payload):
            raise ValueError("wrong source revision or binary")
        return payload


def main():
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    if subprocess.run(["git", "diff", "--exit-code", "HEAD", "--quiet"]).returncode:
        raise ValueError("build from a clean revision")
    binary = "rulite-mcp.exe" if os.name == "nt" else "rulite-mcp"
    release = Path(os.environ.get("CARGO_TARGET_DIR", "target")) / "release"
    payload = (release / binary).read_bytes()
    compiler = subprocess.check_output(["rustc", "-Vv"], text=True)
    host = next(x.split()[1] for x in compiler.splitlines() if x.startswith("host:"))
    meta = dict(revision=revision, host=host, compiler=compiler,
                lock_sha256=sha(Path("Cargo.lock").read_bytes()), binary_sha256=sha(payload))
    out = Path(os.environ.get("BUNDLE_OUT", "dist"))
    out.mkdir()
    archive = out / f"rulite-mcp-{revision[:12]}-{host}.zip"
    with zipfile.ZipFile(archive, "w") as z:
        for key, data in [(binary, payload), ("LICENSE-MIT", Path("LICENSE-MIT").read_bytes()),
                          ("build.json", json.dumps(meta, indent=2).encode())]:
            info = zipfile.ZipInfo(key)
            info.create_system = 3
            info.external_attr = (0o100755 if key == binary else 0o100644) << 16
            z.writestr(info, data, compress_type=zipfile.ZIP_DEFLATED)
    digest = sha(archive.read_bytes())
    (out / "SHA256SUMS").write_text(f"{digest}  {archive.name}\n", encoding="ascii")
    for bad_hash, bad_rev in [("0" * 64, revision), (digest, "wrong")]:
        try:
            verify(archive, bad_hash, binary, bad_rev)
        except ValueError:
            continue
        raise ValueError("negative verification control passed unexpectedly")
    with tempfile.TemporaryDirectory() as tmp:
        exe = Path(tmp) / binary
        exe.write_bytes(verify(archive, digest, binary, revision))
        exe.chmod(0o755)
        smoke(exe)
        with (out / "external.json").open("wb") as report:
            subprocess.run([sys.executable, "scripts/bench_compare/pack_start.py", exe,
                            release / "examples" / binary.replace("rulite-mcp", "mime_store"),
                            "scripts/mcp_clients/node_modules/mime-db/db.json", "--reps", "20"],
                           check=True, timeout=120, stdout=report)
    print(archive, digest)


if __name__ == "__main__":
    main()
