"""Run in an empty scratch directory. Only read source blobs, never execute target code."""

import json, subprocess, pathlib, concurrent.futures

P = pathlib.Path


def cmd(*args):
    return subprocess.check_output(args)


def fetch(job):
    repo, pair = job
    n = pair["number"]
    merge = pair["merge"]
    d = P(repo.split("/")[-1] + "-" + str(n))
    d.mkdir(exist_ok=True)
    title = titles[merge]
    git = ["git", "--git-dir", repo.split("/")[-1] + ".git"]
    parent = cmd(*git, "rev-parse", merge + "^1").decode().strip()
    paths = (
        cmd(*git, "diff", "--no-renames", "--name-only", "-z", parent, merge)
        .decode()
        .split("\0")
    )
    import tarfile, io

    raw = cmd(*git, "archive", parent, "--", "*.rs")
    with tarfile.open(fileobj=io.BytesIO(raw)) as tar:
        for m in tar:
            if not m.isfile():
                continue
            p = P(m.name)
            if (
                p.is_absolute()
                or ".." in p.parts
                or any(c in m.name for c in "\t\n\r\\")
            ):
                raise ValueError(m.name)
            dst = d / "crates" / p
            dst.parent.mkdir(parents=True, exist_ok=True)
            dst.write_bytes(tar.extractfile(m).read())
    (d / "meta.json").write_text(
        json.dumps(
            dict(
                repo=repo,
                number=n,
                title=title,
                merge=merge,
                parent=parent,
                changed=paths,
            )
        )
    )
    print(d, flush=True)


titles = json.loads(P(__file__).with_name("titles.json").read_text())
pins = json.loads(P(__file__).with_name("holdout.json").read_text())
for project in pins:
    repo = project["repo"]
    dst = repo.split("/")[-1] + ".git"
    if not P(dst).exists():
        cmd(
            "git",
            "clone",
            "--bare",
            "--quiet",
            "https://github.com/" + repo + ".git",
            dst,
        )
    with concurrent.futures.ThreadPoolExecutor(3) as pool:
        list(pool.map(fetch, [(repo, pair) for pair in project["pairs"]]))
