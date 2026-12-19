// Node test for docs/magnet/deeplink.mjs — the same parsing the player
// page uses on load. Run: node docs/magnet/test-deeplink.mjs
// Exits non-zero on the first failed case.

import { resolveDeepLink, isValidMagnetLink, parseMagnet } from "./deeplink.mjs";

const EVENTS_LINK =
  "magnet:?xt=urn:blake3:57c3ad1d80a7cd59603164605fd5cebb7dab837034bd2738f8d229b4a61e9d42&dn=rulite-events-e2&epoch=2&rows=100000&bytes=2400293&ticket=blobaa55gvbe7w7ekia3m2wadp5xokqc3vvwliszylzveryja3nmfljwwaiwnb2hi4b2f4xtcmrxfyyc4mboge5dgmzugaxqcaggcmaafvwramafpq5ndwakptkzmaywiyc72xhlw7nlqnydjpjhhd4neknuuypj2qq";
const FLYWIRE_LINK =
  "magnet:?xt=urn:blake3:c6365baba79047a52570263da4dd159845d92df227dc2bf45124a2030f8d74b8&dn=rulite-flywire-e3&epoch=3&rows=139255&bytes=13726267";

let failures = 0;
function check(name, cond, extra = "") {
  if (cond) {
    console.log(`PASS ${name}`);
  } else {
    failures++;
    console.log(`FAIL ${name}${extra ? " — " + extra : ""}`);
  }
}
function eq(name, got, want) {
  check(name, JSON.stringify(got) === JSON.stringify(want),
    `got ${JSON.stringify(got)}, want ${JSON.stringify(want)}`);
}

const enc = encodeURIComponent;

// 1. valid dataset param: selects + auto-loads
eq("dataset=flywire",
  resolveDeepLink("?dataset=flywire"),
  { dataset: "flywire", magnet: null, autoload: true, warnings: [] });
eq("dataset=events",
  resolveDeepLink("?dataset=events"),
  { dataset: "events", magnet: null, autoload: true, warnings: [] });

// 2. valid magnet param: prefills, selects matching dataset, no auto-load
eq("magnet=flywire (no dataset param)",
  resolveDeepLink(`?magnet=${enc(FLYWIRE_LINK)}`),
  { dataset: "flywire", magnet: FLYWIRE_LINK, autoload: false, warnings: [] });
eq("magnet=events (no dataset param)",
  resolveDeepLink(`?magnet=${enc(EVENTS_LINK)}`),
  { dataset: "events", magnet: EVENTS_LINK, autoload: false, warnings: [] });

// 3. dataset + magnet together: dataset wins, magnet prefills, auto-loads
eq("dataset=flywire + magnet=events",
  resolveDeepLink(`?dataset=flywire&magnet=${enc(EVENTS_LINK)}`),
  { dataset: "flywire", magnet: EVENTS_LINK, autoload: true, warnings: [] });

// 4. unknown dataset: falls back to events, no auto-load, visible warning
{
  const r = resolveDeepLink("?dataset=banana");
  check("unknown dataset falls back to events", r.dataset === "events" && r.autoload === false && r.magnet === null);
  check("unknown dataset warns", r.warnings.length === 1 && r.warnings[0].includes("banana"));
}

// 5. malformed magnet: ignored, falls back to dataset default, warns
{
  const r = resolveDeepLink(`?dataset=flywire&magnet=${enc("magnet:?dn=no-xt-here")}`);
  check("malformed magnet ignored", r.magnet === null && r.dataset === "flywire" && r.autoload === true);
  check("malformed magnet warns", r.warnings.length === 1 && r.warnings[0].includes("malformed"));
}
{
  const r = resolveDeepLink(`?magnet=${enc("not-a-magnet-link")}`);
  check("non-magnet ?magnet= ignored", r.magnet === null && r.dataset === "events" && r.autoload === false);
  check("non-magnet ?magnet= warns", r.warnings.length === 1);
}
{
  const r = resolveDeepLink("?magnet=magnet%3A%3Fxt%3Durn%3Ablake3%3Azzzz");
  check("short/non-hex xt rejected", r.magnet === null && r.warnings.length === 1);
}
{
  // Malformed %-escape must not throw — resolveDeepLink never throws.
  let threw = false;
  let r = null;
  try { r = resolveDeepLink("?dataset=%E0%A4%A&magnet=%zz"); } catch { threw = true; }
  check("malformed %-escapes do not throw", !threw && r !== null);
  check("malformed %-escapes fall back to events", r && r.dataset === "events" && r.magnet === null);
}

// 6. empty / absent query: plain events demo, no auto-load, no warnings
eq("empty query",
  resolveDeepLink(""),
  { dataset: "events", magnet: null, autoload: false, warnings: [] });

// 7. '+' inside a magnet value survives (URLSearchParams would eat it)
{
  const linkWithPlus = "magnet:?xt=urn:blake3:c6365baba79047a52570263da4dd159845d92df227dc2bf45124a2030f8d74b8&dn=fly+wire";
  const r = resolveDeepLink(`?magnet=${encodeURIComponent(linkWithPlus).replace(/%2B/g, "+")}`);
  check("'+' in magnet dn preserved", r.magnet === linkWithPlus, `got ${r.magnet}`);
}

// 8. validator unit checks
check("isValidMagnetLink accepts flywire link", isValidMagnetLink(FLYWIRE_LINK));
check("isValidMagnetLink rejects missing xt", !isValidMagnetLink("magnet:?dn=x"));
check("isValidMagnetLink rejects non-magnet", !isValidMagnetLink("https://example.com"));

// 9. the page opens the link with parseMagnet, so it must agree with the
// validator on every link.
{
  const bad = "urn:blake3:not-a-hash";
  const xt = FLYWIRE_LINK.match(/xt=([^&]+)/)[1];
  const hash = xt.slice("urn:blake3:".length);
  for (const key of ["xt", "%78t"]) {
    const link = `magnet:?xt=${xt}&${key}=${enc(bad)}`;
    eq(`first xt wins (second as ${key})`, parseMagnet(link).hash, hash);
  }
  for (const link of [`magnet:?xt=${enc(bad)}`, `magnet:?xt=${enc(bad)}&xt=${xt}`, "magnet:?dn=x", "", null]) {
    let threw = false;
    try { parseMagnet(link); } catch { threw = true; }
    check(`parseMagnet and validator both reject ${link}`, threw && !isValidMagnetLink(link));
  }
  const p = parseMagnet(EVENTS_LINK);
  eq("parseMagnet fields", [p.dn, p.epoch, p.rows, p.bytes, p.ticket.slice(0, 5)],
    ["rulite-events-e2", "2", "100000", "2400293", "blob"+"a"]);
}

if (failures) {
  console.log(`\n${failures} check(s) FAILED`);
  process.exit(1);
}
console.log("\nAll deep-link checks PASS");
