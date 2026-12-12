"""Opt-in function-level sidecar. Syntactic candidates never imply type resolution."""

import hashlib, json, collections
from tree_sitter import Language, Parser
import tree_sitter_rust as rust
import tree_sitter_typescript as ts

LANG = {".rs": rust.language, ".ts": ts.language_typescript, ".tsx": ts.language_tsx}


def field(node, name):
    child = node.child_by_field_name(name)
    return child.text.decode() if child else ""


def dump(s):
    return json.dumps(s, sort_keys=True, separators=(",", ":"))


def snapshot(repo, revision, files):
    nodes = []
    calls = []
    errors = []
    for path, source in sorted(files.items()):
        lang = "." + path.rsplit(".", 1)[-1]
        root = Parser(Language(LANG[lang]())).parse(source.encode()).root_node
        if root.has_error:
            errors.append(path)
            continue

        def visit(n, scope, caller):
            name = field(n, "name")
            if n.type == "impl_item":
                scope = scope + ["impl", field(n, "trait"), field(n, "type")]
            if n.type in (
                "mod_item",
                "class_declaration",
                "trait_item",
                "internal_module",
            ):
                scope = scope + [n.type, name]
            if n.type == "macro_invocation":
                return
            arrow = (
                n.type == "variable_declarator"
                and n.child_by_field_name("value")
                and n.child_by_field_name("value").type
                in ("arrow_function", "function_expression")
            )
            if name and (
                n.type in ("function_item", "function_declaration", "method_definition")
                or arrow
            ):
                body = n.child_by_field_name("value" if arrow else "body")
                if body is None:
                    return
                key = [lang, path, scope, "function", name]
                caller = len(nodes)
                nodes.append(
                    dict(
                        key=key,
                        span=[n.start_byte, n.end_byte],
                        body=hashlib.sha256(body.text).hexdigest(),
                    )
                )
                scope = scope + ["fn", name]
            if caller is not None and n.type == "call_expression":
                f = n.child_by_field_name("function")
                if f.type == "generic_function":
                    f = f.child_by_field_name("function")
                if f is not None:
                    calls.append(
                        (caller, f.text.decode(), f.type == "identifier", n.start_byte)
                    )
            for c in n.named_children:
                visit(c, scope, caller)

        visit(root, [], None)
    counts = collections.Counter(dump(n["key"]) for n in nodes)
    for n in nodes:
        n["collision"] = counts[dump(n["key"])] > 1
    edges = []
    index = collections.defaultdict(list)
    for i, n in enumerate(nodes):
        lang, path, scope, kind, name = n["key"]
        index[lang, name].append(i)
    for src, text, bare, at in calls:
        lang = nodes[src]["key"][0]
        candidates = index[lang, text] if bare else []
        status = (
            "ambiguous"
            if len(candidates) > 1
            else "candidate" if candidates else "unresolved"
        )
        edges.append(
            dict(
                src=src,
                kind="calls",
                at=at,
                text=text,
                status=status,
                targets=candidates,
            )
        )
    return dict(
        version=1,
        repo=repo,
        revision=revision,
        nodes=nodes,
        edges=edges,
        parse_errors=errors,
    )


def lineage(old, new):
    """Adjacent snapshots only. Body equality can propose a match, never certify one."""
    if old["repo"] != new["repo"] or old["version"] != new["version"]:
        raise ValueError("incompatible snapshots")
    if old["parse_errors"] or new["parse_errors"]:
        raise ValueError("partial snapshot")

    def keys(s):
        return {dump(n["key"]): n for n in s["nodes"] if not n["collision"]}

    a, b = keys(old), keys(new)
    events = []
    for s in (old, new):
        for n in s["nodes"]:
            if n["collision"]:
                events.append(["ambiguous", s["revision"], n["key"], n["span"]])
    for k in sorted(a.keys() - b.keys()):
        events.append(["removed", a[k]["key"]])
    for k in sorted(b.keys() - a.keys()):
        n = b[k]
        same = lambda m: m["key"][0] == n["key"][0] and m["body"] == n["body"]
        candidates = [m for m in old["nodes"] if same(m)]
        status = "added"
        if candidates:
            status = "ambiguous"
            if (
                len(candidates) == 1
                and not candidates[0]["collision"]
                and sum(same(m) and dump(m["key"]) not in a for m in new["nodes"]) == 1
            ):
                status = (
                    "possible-copy"
                    if dump(candidates[0]["key"]) in b
                    else "possible-move-or-rename"
                )
        events.append([status, n["key"], [m["key"] for m in candidates]])
    return events
