#!/usr/bin/env bash
# llm_pr_insight.sh — PR description <-> diff consistency report by a LOCAL
# model served by Ollama on the CI runner itself. Advisory only: this script
# never fails the job because of model output, and its report never gates a
# merge. Research + design: issue #132.
#
# Required env:
#   PR_NUMBER   pull request to analyse
#   MODEL       Ollama model tag (e.g. qwen2.5-coder:3b)
#   GH_TOKEN    token for `gh` (contents:read + pull-requests:write is enough)
# Optional env:
#   OLLAMA_HOST_URL  default http://127.0.0.1:11434
#   REPORT_FILE      default llm-pr-insight.md
#   DIFF_CHAR_BUDGET default 12000 (total sampled-diff budget)
#   PER_FILE_CAP     per-file diff slice cap (default: budget / #files, min 300)
#   LOCKFILE_CAP     hard cap for Cargo.lock slices, default 400
set -uo pipefail

PR_NUMBER="${PR_NUMBER:?PR_NUMBER is required}"
MODEL="${MODEL:?MODEL is required}"
OLLAMA_HOST_URL="${OLLAMA_HOST_URL:-http://127.0.0.1:11434}"
REPORT_FILE="${REPORT_FILE:-llm-pr-insight.md}"
DIFF_CHAR_BUDGET="${DIFF_CHAR_BUDGET:-12000}"
LOCKFILE_CAP="${LOCKFILE_CAP:-400}"
MARKER="<!-- llm-pr-insight -->"

echo "Analysing PR #${PR_NUMBER} with local model ${MODEL} on this runner."

# --- Gather PR facts ---------------------------------------------------------
TITLE="$(gh pr view "$PR_NUMBER" --json title --jq .title)"
BODY="$(gh pr view "$PR_NUMBER" --json body --jq .body)"
FILES="$(gh pr view "$PR_NUMBER" --json files --jq '.files[].path')"
DIFF_FULL="$(gh pr diff "$PR_NUMBER")"
DIFF_TOTAL=${#DIFF_FULL}

# Per-file sampling: walk the diff file-by-file and give each file a bounded
# slice, so every changed file is represented. Previously the prompt used only
# the first DIFF_CHAR_BUDGET chars of the whole diff, so one huge file —
# typically Cargo.lock — crowded out everything after it; #132 measured this
# as the main driver of false "not mentioned" findings on large PRs.
NFILES="$(printf '%s\n' "$FILES" | grep -c . || true)"
if [ -z "${PER_FILE_CAP:-}" ]; then
  PER_FILE_CAP=$(( DIFF_CHAR_BUDGET / (NFILES < 1 ? 1 : NFILES) ))
  if [ "$PER_FILE_CAP" -lt 300 ]; then PER_FILE_CAP=300; fi
fi
DIFF=""
CURRENT_TAKE=$PER_FILE_CAP
while IFS= read -r dline; do
  case "$dline" in
    "diff --git "*)
      fname="${dline#diff --git a/}"
      fname="${fname%% b/*}"
      if [ "${fname##*/}" = "Cargo.lock" ]; then
        CURRENT_TAKE=$LOCKFILE_CAP
      else
        CURRENT_TAKE=$PER_FILE_CAP
      fi
      ;;
  esac
  if [ "$CURRENT_TAKE" -gt 0 ]; then
    DIFF+="$dline"$'\n'
    CURRENT_TAKE=$((CURRENT_TAKE - ${#dline} - 1))
  fi
done <<< "$DIFF_FULL"
if [ "${#DIFF}" -gt "$DIFF_CHAR_BUDGET" ]; then
  DIFF="${DIFF:0:$DIFF_CHAR_BUDGET}"
fi
DIFF_SAMPLED=${#DIFF}
TRUNCATED="no"
if [ "$DIFF_SAMPLED" -lt "$DIFF_TOTAL" ]; then TRUNCATED="yes"; fi

# Mechanical risk flag: source changed but no test file changed.
SRC_CHANGED="no"; TEST_CHANGED="no"
while IFS= read -r f; do
  case "$f" in
    *.rs) SRC_CHANGED="yes" ;;
  esac
  case "$f" in
    *test*|*bench*) TEST_CHANGED="yes" ;;
  esac
done <<< "$FILES"

# --- Build the prompt --------------------------------------------------------
PROMPT_FILE="$(mktemp)"
{
  cat <<'EOF'
You are checking a pull request for consistency between its description and
its actual diff. Be strict, concrete, and brief. Do not invent changes that
are not in the diff. If the description matches the diff, say so plainly.

Output EXACTLY these three markdown sections, nothing else:

## What the diff actually does
- (up to 3 bullets, based only on the diff)

## Consistency findings
- (one bullet per problem: a claim in the description that the diff does not
  support, or a change in the diff the description never mentions.
  EVERY finding bullet MUST use exactly this format:
  - Body says: "<a sentence copied word-for-word from the PR description>" — Diff shows: "<lines copied from the diff, or the changed-file list>" — <one short sentence explaining the mismatch>
  A finding without BOTH quoted parts is invalid and will be discarded.
  If you cannot copy an exact sentence from the description that the diff
  contradicts, do not report the finding at all.
  If there are no problems, write exactly: - None found.)

## Notes
- (at most 2 bullets: anything else a reviewer should double-check)

EOF
  echo "PR title: $TITLE"
  echo
  echo "Changed files:"
  echo "$FILES"
  echo
  echo "Diff (per-file sample: $DIFF_SAMPLED of $DIFF_TOTAL chars):"
  echo "$DIFF"
  echo
  echo "PR description:"
  echo "${BODY:-<empty>}"
} > "$PROMPT_FILE"

# --- Call the local model ----------------------------------------------------
RESP_FILE="$(mktemp)"
jq -n --arg model "$MODEL" --rawfile prompt "$PROMPT_FILE" \
  '{model: $model, prompt: $prompt, stream: false,
    options: {temperature: 0.2, num_ctx: 32768}}' \
  | curl -sS --max-time 1200 "$OLLAMA_HOST_URL/api/generate" -d @- > "$RESP_FILE"

MODEL_TEXT="$(jq -r '.response // empty' "$RESP_FILE")"
if [ -z "$MODEL_TEXT" ]; then
  echo "Model call failed; raw response follows:" >&2
  cat "$RESP_FILE" >&2 || true
  MODEL_TEXT="## Model unavailable
The local model call returned no text. This report is a fail-open placeholder:
no consistency findings were generated for this run."
fi

# --- Post-process the model output -------------------------------------------
# Mechanical corrections for failure modes measured in #132:
#  (1) Summary cap: the prompt asks for at most 3 bullets but the model does
#      not reliably obey (9 bullets on PR #147) — enforce the cap here.
#  (2) Mention check: the dominant false-positive class was bullets claiming
#      the description "does not mention X" when X is plainly in the body.
#      The pattern set covers the phrasings actually recorded in #132 —
#      the original four ("does not mention", "fails to mention",
#      "no mention of", "never mentions") plus the variant that escaped
#      round 2 ("do not mention", PR #128 Notes) and the rest of the
#      negation+mention family ("not mentioned", "nowhere in the
#      description", "without mentioning", ...). Detection is therefore
#      structural — a mention word plus a negation cue — not a phrase list.
#      Any such bullet in Consistency findings or Notes whose X actually
#      appears in the PR body is dropped.
#  (3) Diff-claim check: round 2 recorded a new FP class — bullets claiming
#      something about the diff itself ("the diff does not include changes
#      to Cargo.lock / main.rs") when the named file IS in the diff. Any
#      such bullet naming a file that is in the changed-file list is
#      dropped.
#  (4) Evidence check: the prompt now requires every Consistency finding to
#      quote the exact body sentence it contradicts. A finding bullet with
#      no double-quoted span that appears verbatim in the PR body is
#      dropped — a finding that cannot quote its evidence is not posted.
#  All drop counts are reported in the report header.
PROCESSED_FILE="$(mktemp)"
SECTION_FILE="$(mktemp)"
MENTION_DROPS=0
DIFF_DROPS=0
QUOTE_DROPS=0
SECTION=""
SECTION_HAS_BULLET="no"
SUMMARY_BULLETS=0
BODY_NORM="$(printf '%s' "$BODY" | tr '[:upper:]' '[:lower:]' | tr -s '[:space:]' ' ')"

flush_section() {
  if [ "$SECTION" = "## Consistency findings" ] && [ "$SECTION_HAS_BULLET" = "no" ]; then
    echo "- None found." >> "$SECTION_FILE"
  fi
  cat "$SECTION_FILE" >> "$PROCESSED_FILE"
  : > "$SECTION_FILE"
  SECTION_HAS_BULLET="no"
  SUMMARY_BULLETS=0
}

mention_in_body() {
  # $1 = phrase the model claims is missing. Returns 0 (claim is false) when
  # every significant token of the phrase appears in the PR body.
  local phrase="$1" tok ntok=0 missing=0
  phrase="$(printf '%s' "$phrase" | tr -c 'A-Za-z0-9_./#+-' ' ')"
  for tok in $phrase; do
    # Trim punctuation glued to the token edges ("--rows" -> "rows",
    # "flag." -> "flag") while keeping internal dots ("Cargo.lock").
    while [[ "$tok" == -* || "$tok" == .* ]]; do tok="${tok:1}"; done
    while [[ "$tok" == *. || "$tok" == *, || "$tok" == *\; || "$tok" == *: ]]; do
      tok="${tok%?}"
    done
    case "${tok,,}" in
      the|a|an|any|new|its|it|this|that|these|those|pr|pull|request|\
      description|body|mention|mentions|mentioned|of|in|on|for|to|and|or|\
      with|without|at|all|whatsoever) continue ;;
    esac
    if [ "${#tok}" -lt 3 ]; then continue; fi
    ntok=$((ntok + 1))
    if ! printf '%s' "$BODY" | grep -qiF -- "$tok"; then missing=1; fi
  done
  [ "$ntok" -gt 0 ] && [ "$missing" -eq 0 ]
}

mention_claim_rest() {
  # $1 = lowercased bullet. If the bullet claims the description fails to
  # mention something (mention word + negation cue, any recorded phrasing),
  # print the claimed-missing phrase X; otherwise print nothing.
  local low="$1" rest=""
  case "$low" in
    *mention*) ;;
    *) return 0 ;;
  esac
  case "$low" in
    *" not "*|*" no "*|*"n't"*|*never*|*fails*|*without*|*nowhere*|*lack*|*omit*|*missing*) ;;
    *) return 0 ;;
  esac
  # X normally follows the mention word ("does not mention X",
  # "no mention of X", "never mentions X", "without mentioning X").
  rest="$(printf '%s' "$low" | sed -n 's/.*mention[a-z]* *//p')"
  rest="${rest#of }"
  # "X is not mentioned" puts X first; fall back to the text before the
  # mention word when nothing usable follows it.
  if [ -z "$rest" ] || [ "${#rest}" -lt 3 ]; then
    rest="$(printf '%s' "$low" | sed 's/mention.*//')"
    rest="${rest##*description }"
    rest="${rest##*body }"
  fi
  printf '%s' "$rest"
}

diff_claim_contradicted() {
  # $1 = lowercased bullet. Returns 0 when the bullet claims the diff lacks
  # a change to a file that IS in the changed-file list (the FP class
  # recorded on PR #147 Notes in #132).
  local low="$1" tok base f
  case "$low" in
    *"diff does not include"*|*"diff doesn't include"*|*"diff does not contain"*|\
    *"diff has no"*|*"does not include changes"*|*"does not include any changes"*|\
    *"no changes to"*|*"no change to"*|*"no modifications to"*|\
    *"not included in the diff"*|*"does not modify"*|*"does not change"*|\
    *"does not touch"*) ;;
    *) return 1 ;;
  esac
  # Candidate file tokens: anything containing "/" or a filename-like dot.
  # The bullet is already lowercased; FILES is matched case-insensitively
  # and token edges are trimmed ("Cargo.lock." -> "cargo.lock").
  for tok in $(printf '%s' "$low" | tr -c 'A-Za-z0-9_./-' ' '); do
    case "$tok" in
      */*|*.*) ;;
      *) continue ;;
    esac
    case "$tok" in
      *.*.*.*) continue ;;  # version numbers, not files
    esac
    while [[ "$tok" == *. ]]; do tok="${tok%?}"; done
    base="${tok##*/}"
    while IFS= read -r f; do
      f="$(printf '%s' "$f" | tr '[:upper:]' '[:lower:]')"
      if [ "$f" = "$tok" ] || [ "${f##*/}" = "$base" ]; then return 0; fi
    done <<< "$FILES"
  done
  return 1
}

finding_has_body_quote() {
  # $1 = bullet line (original case). Returns 0 when the bullet contains a
  # double-quoted span (>= 12 normalised chars) that appears verbatim in
  # the PR body — the evidence the prompt now requires for every finding.
  local rest="$1" span norm
  while [[ "$rest" =~ \"([^\"]{12,})\" ]]; do
    span="${BASH_REMATCH[1]}"
    norm="$(printf '%s' "$span" | tr '[:upper:]' '[:lower:]' | tr -s '[:space:]' ' ')"
    case " $BODY_NORM " in
      *"$norm"*) return 0 ;;
    esac
    rest="${rest#*"${BASH_REMATCH[0]}"}"
  done
  return 1
}

while IFS= read -r line; do
  case "$line" in
    "## "*)
      flush_section
      SECTION="$line"
      echo "$line" >> "$SECTION_FILE"
      continue
      ;;
  esac
  case "$line" in
    "- "*) ;;
    *) echo "$line" >> "$SECTION_FILE"; continue ;;
  esac
  # Bullet line.
  if [ "$SECTION" = "## What the diff actually does" ]; then
    SUMMARY_BULLETS=$((SUMMARY_BULLETS + 1))
    if [ "$SUMMARY_BULLETS" -gt 3 ]; then continue; fi
  fi
  if [ "$SECTION" = "## Consistency findings" ] || [ "$SECTION" = "## Notes" ]; then
    low="$(printf '%s' "$line" | tr '[:upper:]' '[:lower:]')"
    rest="$(mention_claim_rest "$low")"
    if [ -n "$rest" ]; then
      rest="${rest%%,*}"
      rest="${rest%%;*}"
      rest="${rest%%. *}"
      rest="${rest%% in the *}"
      rest="${rest%% anywhere*}"
      if mention_in_body "$rest"; then
        MENTION_DROPS=$((MENTION_DROPS + 1))
        echo "Post-check: dropped a 'not mentioned' claim contradicted by the PR body: $line"
        continue
      fi
    fi
    if diff_claim_contradicted "$low"; then
      DIFF_DROPS=$((DIFF_DROPS + 1))
      echo "Post-check: dropped a claim about the diff contradicted by the changed-file list: $line"
      continue
    fi
  fi
  if [ "$SECTION" = "## Consistency findings" ]; then
    case "$low" in
      *"none found"*) ;;
      *)
        if ! finding_has_body_quote "$line"; then
          QUOTE_DROPS=$((QUOTE_DROPS + 1))
          echo "Post-check: dropped a finding with no quoted body evidence: $line"
          continue
        fi
        ;;
    esac
  fi
  if [ "$SECTION" = "## Consistency findings" ]; then
    SECTION_HAS_BULLET="yes"
  fi
  echo "$line" >> "$SECTION_FILE"
done <<< "$MODEL_TEXT"
flush_section
MODEL_TEXT="$(cat "$PROCESSED_FILE")"
echo "Post-check: $MENTION_DROPS 'not mentioned' claim(s), $DIFF_DROPS diff claim(s), $QUOTE_DROPS unquoted finding(s) dropped."

# --- Assemble the report -----------------------------------------------------
{
  echo "$MARKER"
  echo "### 🤖 PR Insight — local LLM on CI (advisory, non-gating)"
  echo
  echo "_Generated by **$MODEL** running via Ollama on the GitHub-hosted runner"
  echo "itself — no code or diff left the runner. Advisory only: this report"
  echo "never blocks a merge. Design + evidence: #132._"
  echo
  echo "- PR: #$PR_NUMBER — $TITLE"
  echo "- Diff analysed: $DIFF_SAMPLED of $DIFF_TOTAL chars (per-file sampling, cap $PER_FILE_CAP/file, Cargo.lock cap $LOCKFILE_CAP; truncated: $TRUNCATED)"
  echo "- Mechanical flags: Rust source changed: $SRC_CHANGED · test/bench files changed: $TEST_CHANGED"
  echo "- Mechanical post-check: $MENTION_DROPS 'not mentioned' claim(s) dropped as contradicted by the PR description (see #132)"
  echo "- Mechanical post-check: $DIFF_DROPS claim(s) about the diff dropped as contradicted by the changed-file list; $QUOTE_DROPS finding(s) dropped for lack of a quoted body sentence (see #132)"
  echo
  echo "$MODEL_TEXT"
} > "$REPORT_FILE"

cat "$REPORT_FILE"
echo "Report written to $REPORT_FILE"
