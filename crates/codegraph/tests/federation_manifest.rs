//! JSON `\u` escape handling in the federation manifest parser
//! (`rulite-codegraph.json`), exercised through `parse_manifest`.

use rulite_codegraph::federate::{parse_manifest, FederationManifest};

fn parse_workspace(workspace: &str) -> Result<FederationManifest, String> {
    parse_manifest(&format!(
        r#"{{"version": 1, "workspace": "{workspace}", "repos": [{{"name": "core", "root": "."}}]}}"#
    ))
}

#[test]
fn unicode_escape_decodes_surrogate_pairs() {
    for (escaped, expected) in [
        (r"a\ud83d\ude00b", "a😀b"),
        (r"\uD800\uDC00\uDBFF\uDFFF", "\u{10000}\u{10FFFF}"),
        (r"\u0041\ud7ff\ue000", "A\u{D7FF}\u{E000}"),
    ] {
        let manifest = parse_workspace(escaped).unwrap_or_else(|e| panic!("{escaped}: {e}"));
        assert_eq!(manifest.workspace, expected, "{escaped}");
    }
}

#[test]
fn unicode_escape_requires_four_hex_digits() {
    for bad in [
        r"\u+041",
        r"\u-041",
        r"\u 041",
        r"\u004g",
        r"\u041",
        r"\ud83d\u+e00",
    ] {
        assert!(parse_workspace(bad).is_err(), "{bad} must be rejected");
    }
}

#[test]
fn unicode_escape_rejects_lone_surrogates() {
    for bad in [
        r"\ud83d",
        r"\ude00",
        r"\ud83dx",
        r"\ud83d\n",
        r"\ud83d\u0041",
        r"\ud83d\ud83d",
        r"\ude00\ud83d",
    ] {
        assert!(parse_workspace(bad).is_err(), "{bad} must be rejected");
    }
}
