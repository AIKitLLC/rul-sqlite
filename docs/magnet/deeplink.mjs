// Deep-link parsing for the magnet player — pure logic, no DOM.
// Shared by docs/magnet/index.html (browser) and docs/magnet/test-deeplink.mjs (Node).
//
// Supported query params on the player URL:
//   ?dataset=flywire|events   select the dataset; a *valid* value also auto-loads it
//   ?magnet=<url-encoded magnet link>  prefill the magnet box (never auto-loads on its own)
//
// Anything unrecognised or malformed is reported in `warnings` and the
// caller falls back to the events demo — this function never throws.

export const KNOWN_DATASETS = ["events", "flywire"];

// The same two datasets the player page knows (xt hashes are the identity).
export const DATASET_BY_XT = {
  "57c3ad1d80a7cd59603164605fd5cebb7dab837034bd2738f8d229b4a61e9d42": "events",
  "c6365baba79047a52570263da4dd159845d92df227dc2bf45124a2030f8d74b8": "flywire",
};

function parseQuery(search) {
  // Manual parse (not URLSearchParams): a magnet link's dn/ticket can
  // legitimately contain '+', which URLSearchParams would turn into a space.
  const out = {};
  const q = String(search || "").replace(/^\?/, "");
  if (!q) return out;
  for (const pair of q.split("&")) {
    const i = pair.indexOf("=");
    if (i < 0) continue;
    let k, v;
    try {
      k = decodeURIComponent(pair.slice(0, i));
      v = decodeURIComponent(pair.slice(i + 1));
    } catch {
      // Malformed %-escape: keep the raw value so the caller can reject it
      // as malformed instead of crashing.
      k = pair.slice(0, i);
      v = pair.slice(i + 1);
    }
    if (!(k in out)) out[k] = v;
  }
  return out;
}

// The one magnet-link parser: the page opens exactly what this accepts, so
// what was validated and what is used cannot differ. The first xt wins and
// must be urn:blake3:<64 hex>; anything else throws.
export function parseMagnet(link) {
  const s = String(link).trim();
  const p = s.startsWith("magnet:?") ? parseQuery(s.slice("magnet:?".length)) : {};
  const m = /^urn:blake3:([0-9a-f]{64})$/.exec(p.xt || "");
  if (!m) throw new Error("not a magnet link with xt=urn:blake3:<64 hex>");
  return { hash: m[1], dn: p.dn || "", epoch: p.epoch || "?",
           rows: p.rows || "?", bytes: p.bytes || "?", ticket: p.ticket || null };
}

export function magnetXt(link) {
  try { return parseMagnet(link).hash; } catch { return null; }
}

export function isValidMagnetLink(link) {
  return magnetXt(link) !== null;
}

// Resolve a player URL query string into what the page should do on load.
// Returns { dataset, magnet, autoload, warnings }:
//   dataset  — "events" | "flywire" (fallback: "events")
//   magnet   — magnet link to prefill the box, or null to use the dataset default
//   autoload — true only when a *valid* dataset param was present
//   warnings — human-readable notes for anything ignored (shown on the page)
export function resolveDeepLink(search) {
  const q = parseQuery(search);
  const warnings = [];
  let dataset = "events";
  let magnet = null;
  let autoload = false;

  if (q.dataset !== undefined) {
    if (KNOWN_DATASETS.includes(q.dataset)) {
      dataset = q.dataset;
      autoload = true;
    } else {
      warnings.push(
        `Unknown dataset "?dataset=${q.dataset}" — valid values are "events" and "flywire". Falling back to the events demo.`
      );
    }
  }

  if (q.magnet !== undefined) {
    if (isValidMagnetLink(q.magnet)) {
      magnet = q.magnet.trim();
      // A magnet link whose xt matches a known dataset selects that
      // dataset (unless an explicit dataset param already chose one).
      if (q.dataset === undefined) {
        const xt = magnetXt(magnet);
        if (xt && DATASET_BY_XT[xt]) dataset = DATASET_BY_XT[xt];
      }
    } else {
      warnings.push(
        "The ?magnet= link is malformed (expected magnet:?xt=urn:blake3:<64 hex>…). Ignoring it and using the dataset's default link."
      );
    }
  }

  return { dataset, magnet, autoload, warnings };
}
