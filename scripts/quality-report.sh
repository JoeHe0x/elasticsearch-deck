#!/usr/bin/env bash
# On-demand code quality report. Run by hand; nothing in CI or git hooks calls it.
#
# Usage: scripts/quality-report.sh [--coverage] [--mutants] [--help]
#   (default)    line counts, large files, clippy complexity/size/unwrap lints, hotspots,
#                dependency count, plus cargo-machete / cargo-deny when they are installed
#   --coverage   also run cargo-llvm-cov (runs the whole test suite)
#   --mutants    also run cargo-mutants on es-dsl-core only (slow)
#
# Output goes to target/quality-report/<timestamp>.md (git-ignored). The script never installs
# tools and never edits tracked files. A section whose tool is missing is marked SKIPPED, not
# passed, so an empty section can never be read as a clean result.
set -u

want_coverage=0
want_mutants=0
for arg in "$@"; do
  case "$arg" in
    --coverage) want_coverage=1 ;;
    --mutants) want_mutants=1 ;;
    -h | --help)
      sed -n '2,12p' "$0"
      exit 0
      ;;
    *)
      echo "unknown option: $arg" >&2
      exit 2
      ;;
  esac
done

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root" || exit 1

out_dir="target/quality-report"
mkdir -p "$out_dir"
stamp="$(date +%Y%m%d-%H%M%S)"
report="$out_dir/$stamp.md"
raw="$out_dir/$stamp.clippy.txt"

have_cargo_sub() { cargo --list 2>/dev/null | grep -qE "^[[:space:]]+$1([[:space:]]|$)"; }

{
  echo "# Quality report $stamp"
  echo
  echo "- commit: \`$(git rev-parse --short HEAD 2>/dev/null || echo unknown)\`"
  echo "- working tree: $(git status --porcelain 2>/dev/null | wc -l | tr -d ' ') changed paths (uncommitted changes are included in every number below)"
  echo "- rustc: $(rustc --version 2>/dev/null)"
  echo "- counts are heuristics for trend-watching, not pass/fail gates"
  echo
} >"$report"

# ---------------------------------------------------------------- 1. size per crate
{
  echo "## 1. Size per crate (Rust lines, tests inline included)"
  echo
  echo "| crate | files | lines |"
  echo "|---|---:|---:|"
  for d in crates/*/; do
    name="$(basename "$d")"
    files="$(find "$d" -name '*.rs' -not -path '*/target/*' | wc -l | tr -d ' ')"
    lines="$(find "$d" -name '*.rs' -not -path '*/target/*' -print0 | xargs -0 cat 2>/dev/null | wc -l | tr -d ' ')"
    echo "| $name | $files | $lines |"
  done
  echo
  echo "Largest files:"
  echo
  echo "| lines | file |"
  echo "|---:|---|"
  find crates -name '*.rs' -not -path '*/target/*' -print0 |
    xargs -0 wc -l 2>/dev/null | grep -v ' total$' | sort -rn | head -10 |
    awk '{printf "| %s | `%s` |\n", $1, $2}'
  echo
} >>"$report"

# ---------------------------------------------------------------- 2. clippy
echo "running clippy (first run may compile for a while)..." >&2
cargo clippy --workspace --all-targets --message-format=short -- \
  -W clippy::cognitive_complexity -W clippy::too_many_lines -W clippy::too_many_arguments \
  -W clippy::unwrap_used -W clippy::expect_used -W clippy::await_holding_lock \
  >"$raw" 2>&1
clippy_status=$?

count() { grep -c -E "$1" "$raw" 2>/dev/null || true; }

{
  echo "## 2. Clippy (extra lints enabled for measurement only)"
  echo
  if [ "$clippy_status" -ne 0 ] && ! grep -q "warning:" "$raw"; then
    echo "**SKIPPED / FAILED**: clippy did not complete. See \`$raw\`."
  else
    echo "| lint | count |"
    echo "|---|---:|"
    echo "| cognitive complexity over threshold | $(count 'cognitive complexity of') |"
    echo "| function too long | $(count 'too many lines') |"
    echo "| too many arguments | $(count 'too many arguments') |"
    echo "| \`unwrap()\` (incl. tests) | $(count 'used `unwrap\(\)`') |"
    echo "| \`expect()\` (incl. tests) | $(count 'used `expect\(\)`') |"
    echo "| lock held across await | $(count 'await_holding|held across an await') |"
    echo "| total warnings (all lints, includes the rows above) | $(grep -c ': warning:' "$raw" || true) |"
    echo
    echo "Functions over the complexity or length threshold:"
    echo
    echo '```'
    grep -E 'cognitive complexity of|too many lines' "$raw" | head -40
    echo '```'
    echo
    echo "Raw output: \`$raw\`"
  fi
  echo
} >>"$report"

# ---------------------------------------------------------------- 3. unsafe / unwrap outside tests
{
  echo "## 3. \`unsafe\`, \`unwrap\`, \`expect\`, \`panic!\` outside test code (heuristic)"
  echo
  echo "Counting stops at the first \`#[cfg(test)]\` line of each file and skips \`tests/\` directories."
  echo
  echo "| crate | unsafe | unwrap | expect | panic! |"
  echo "|---|---:|---:|---:|---:|"
  for d in crates/*/; do
    name="$(basename "$d")"
    find "$d" -name '*.rs' -not -path '*/target/*' -not -path '*/tests/*' -print0 |
      xargs -0 awk '
        FNR == 1 { stop = 0 }
        /#\[cfg\(test\)\]/ { stop = 1 }
        !stop && /^[[:space:]]*\/\// { next }
        !stop && /unsafe[[:space:]]*(\{|fn|impl)/ { u++ }
        !stop && /\.unwrap\(\)/ { w++ }
        !stop && /\.expect\(/ { e++ }
        !stop && /panic!\(/ { p++ }
        END { printf "%d %d %d %d\n", u, w, e, p }' |
      awk -v n="$name" '{printf "| %s | %d | %d | %d | %d |\n", n, $1, $2, $3, $4}'
  done
  echo
} >>"$report"

# ---------------------------------------------------------------- 4. hotspots
{
  echo "## 4. Hotspots (commits in the last 90 days x current lines)"
  echo
  echo "Files that change often and are large are the best refactoring candidates."
  echo
  echo "| score | commits | lines | file |"
  echo "|---:|---:|---:|---|"
  git log --since=90.days --name-only --pretty=format: -- 'crates/*.rs' 'crates/**/*.rs' 2>/dev/null |
    grep -E '\.rs$' | sort | uniq -c | sort -rn | head -40 |
    while read -r commits file; do
      if [ -f "$file" ]; then
        lines="$(wc -l <"$file" | tr -d ' ')"
        echo "$((commits * lines)) $commits $lines $file"
      fi
    done | sort -rn | head -10 |
    awk '{printf "| %s | %s | %s | `%s` |\n", $1, $2, $3, $4}'
  echo
} >>"$report"

# ---------------------------------------------------------------- 5. dependencies
{
  echo "## 5. Dependencies"
  echo
  total="$(cargo tree --workspace --prefix none -e normal,build 2>/dev/null | sort -u | wc -l | tr -d ' ')"
  echo "- unique crates in the resolved graph (normal + build): $total"
  echo "- crates resolved to more than one version (name: versions):"
  echo
  echo '```'
  cargo tree --workspace --prefix none -e normal,build 2>/dev/null |
    awk '$2 ~ /^v[0-9]/ { v[$1] = v[$1] " " $2; seen[$1 " " $2] = 1 }
         END { for (k in seen) { split(k, a, " "); c[a[1]]++ }
               for (n in c) if (c[n] > 1) { vs = ""; for (k in seen) { split(k, a, " "); if (a[1] == n) vs = vs " " a[2] } print n ":" vs } }' |
    sort | head -40
  echo '```'
  echo
} >>"$report"

# ---------------------------------------------------------------- 6. optional tools
{
  echo "## 6. Optional tools"
  echo
  echo "| tool | result |"
  echo "|---|---|"
  if have_cargo_sub machete; then
    m="$(cargo machete 2>&1 | tail -15 | tr '\n' ' ')"
    echo "| cargo-machete (unused deps) | $m |"
  else
    echo "| cargo-machete (unused deps) | SKIPPED: not installed |"
  fi
  if have_cargo_sub deny; then
    deny_cfg=""
    if [ -f deny.toml ]; then
      deny_note="repo deny.toml"
    else
      # Provisional policy so the check can run before the repo has one; it is a measurement
      # aid, not a licence decision.
      deny_cfg="$out_dir/provisional-deny.toml"
      cat >"$deny_cfg" <<'TOML'
[licenses]
allow = ["MIT", "Apache-2.0", "Apache-2.0 WITH LLVM-exception", "BSD-2-Clause", "BSD-3-Clause", "ISC", "Unicode-3.0", "Zlib", "CC0-1.0", "MPL-2.0", "OpenSSL", "BSL-1.0", "0BSD", "Unlicense"]
[bans]
multiple-versions = "warn"
TOML
      deny_note="provisional policy, no repo deny.toml"
    fi
    deny_out="$out_dir/$stamp.deny.txt"
    if [ -n "$deny_cfg" ]; then
      cargo deny --config "$deny_cfg" check >"$deny_out" 2>&1
    else
      cargo deny check >"$deny_out" 2>&1
    fi
    summary="$(grep -E '(advisories|licenses|bans|sources) (ok|FAILED)' "$deny_out" | tail -1)"
    vulns="$(grep -c '^error\[vulnerability\]' "$deny_out" || true)"
    yanked="$(grep -c '^warning\[yanked\]' "$deny_out" || true)"
    echo "| cargo-deny ($deny_note) | ${summary:-no summary, see file}; vulnerabilities: $vulns; yanked: $yanked; details: \`$deny_out\` |"
  else
    echo "| cargo-deny | SKIPPED: not installed |"
  fi
  if have_cargo_sub dupes; then
    d="$(cargo dupes --exclude-tests --exclude target stats 2>&1 | grep -E 'Exact duplicates|Near duplicates|^Duplication:' | tr '\n' ';')"
    echo "| cargo-dupes (tests excluded) | ${d:-no output} |"
  else
    echo "| cargo-dupes | SKIPPED: not installed |"
  fi
  if [ "$want_coverage" -eq 1 ]; then
    if have_cargo_sub llvm-cov; then
      cov_raw="$out_dir/$stamp.coverage.txt"
      # --ignore-run-fail keeps the report when some tests fail; those are listed below so the
      # number is never read as coming from a fully green run. ES_SPEC_SCHEMA (if exported)
      # lets the schema-dependent benchmark tests run; without it they fail and the coverage of
      # es-dsl-core is understated.
      cargo llvm-cov --workspace --ignore-run-fail --summary-only >"$cov_raw" 2>&1
      total="$(grep -E '^TOTAL' "$cov_raw" | sed -E 's/ +/ /g')"
      if [ -z "$total" ]; then
        echo "| cargo-llvm-cov | **FAILED**: no coverage table produced, see \`$cov_raw\` |"
      else
        # TOTAL columns: regions, missed, cover, functions, missed, executed, lines, missed, cover
        echo "| cargo-llvm-cov | line cover $(echo "$total" | awk '{print $10}'), region cover $(echo "$total" | awk '{print $4}'), function executed $(echo "$total" | awk '{print $7}'); details: \`$cov_raw\` |"
        failed_tests="$(grep -E '^test .* \.\.\. FAILED' "$cov_raw" | sed -E 's/^test (.*) \.\.\. FAILED/\1/' | tr '\n' ',' )"
        if [ -n "$failed_tests" ]; then
          echo "| cargo-llvm-cov: failing tests during the run | **${failed_tests%,}** (coverage excludes what they would have exercised) |"
        fi
        if [ -z "${ES_SPEC_SCHEMA:-}" ]; then
          echo "| cargo-llvm-cov: ES_SPEC_SCHEMA | **not set**: completion_cases / diagnostic_cases cannot run |"
        fi
      fi
    else
      echo "| cargo-llvm-cov | SKIPPED: not installed |"
    fi
  else
    echo "| cargo-llvm-cov | not requested (use --coverage) |"
  fi
  if [ "$want_mutants" -eq 1 ]; then
    if have_cargo_sub mutants; then
      mut="$(cargo mutants -p es-dsl-core --output "$out_dir/mutants-$stamp" 2>&1 | tail -8)"
      echo "| cargo-mutants (es-dsl-core) | see below |"
      echo
      echo '```'
      echo "$mut"
      echo '```'
      echo
    else
      echo "| cargo-mutants | SKIPPED: not installed |"
    fi
  else
    echo "| cargo-mutants | not requested (use --mutants) |"
  fi
  echo
  echo "Full duplicate listing: \`cargo dupes --exclude-tests --exclude target report\`."
} >>"$report"

echo "$report"
