#!/usr/bin/env bash
# check-all.sh — Unified local pre-flight check for signal-fish-client.
#
# Reproduces ALL major CI checks locally in a single command so developers
# can catch failures before pushing. Checks run fastest-first.
#
# Usage:
#   bash scripts/check-all.sh          # run all phases
#   bash scripts/check-all.sh --quick  # run only phases 1-4 (fmt, ffi, clippy, test)
#
# Phases:
#   1. cargo fmt            (required)
#   2. FFI safety           (delegates to scripts/check-ffi-safety.sh)
#   3. cargo clippy          (required)
#   4. cargo test            (required)
#   5. cargo doc             (required)
#   6. cargo deny            (optional — skip if not installed)
#   7. cargo audit           (optional — skip if not installed)
#   8. Panic-free policy     (delegates to scripts/check-no-panics.sh)
#   9. Docs validation       (markdownlint, lychee, typos — each optional)
#  10. Unused deps           (cargo-machete — optional)
#  11. Workflow lint          (delegates to scripts/check-workflows.sh)
#  12. Publish dry-run        (optional — cargo publish --dry-run -p signal-fish-client)
#  13. Examples validation    (doc tests, examples build, snippet check)
#  14. Semver checks        (optional — cargo-semver-checks)
#  15. Miri                  (optional — requires nightly + miri component)
#  16. Fuzz smoke tests      (optional — requires nightly + cargo-fuzz)
#  17. Mutation testing      (optional — requires cargo-mutants)
#  18. Code coverage          (optional — requires cargo-llvm-cov)
#  19. Shell portability      (delegates to scripts/test_shell_portability.sh)
#  20. Rust test I/O unwrap   (delegates to scripts/check-test-io-unwrap.sh)
#  21. Devcontainer compat    (delegates to check + fixture test scripts)
#  22. Devcontainer Dockerfile (optional — docker buildx build --check)
#  23. Stateful hostility campaign (canaries + reduced deterministic run)
#  24. Perf-lab enforcement   (perf-smoke ledgers + perf-allocations debug ceilings)
#
# Notes:
#   - MSRV (1.87.0) verification is CI-only (requires rustup toolchain override)
#   - --quick runs only the mandatory baseline (phases 1-4)
#
# Exit codes:
#   0 — all phases passed (or skipped)
#   1 — one or more phases failed

set -euo pipefail

# ── Resolve paths relative to this script ────────────────────────────
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_ROOT"

# ── Color constants ──────────────────────────────────────────────────
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[0;33m'
BOLD='\033[1m'
NC='\033[0m' # No Color

# ── Parse arguments ──────────────────────────────────────────────────
QUICK=false
for arg in "$@"; do
    case "$arg" in
        --quick) QUICK=true ;;
        *)
            echo -e "${RED}Unknown argument: $arg${NC}" >&2
            echo "Usage: $0 [--quick]" >&2
            exit 1
            ;;
    esac
done

# ── Phase tracking ───────────────────────────────────────────────────
TOTAL_PHASES=24
if [ "$QUICK" = true ]; then
    TOTAL_PHASES=4
fi

declare -a PHASE_NAMES
declare -a PHASE_RESULTS

PHASE_NAMES[1]="cargo fmt"
PHASE_NAMES[2]="FFI safety"
PHASE_NAMES[3]="cargo clippy"
PHASE_NAMES[4]="cargo test"
PHASE_NAMES[5]="cargo doc"
PHASE_NAMES[6]="cargo deny"
PHASE_NAMES[7]="cargo audit"
PHASE_NAMES[8]="Panic-free policy"
PHASE_NAMES[9]="Docs validation"
PHASE_NAMES[10]="Unused deps (cargo-machete)"
PHASE_NAMES[11]="Workflow lint"
PHASE_NAMES[12]="Publish dry-run"
PHASE_NAMES[13]="Examples validation"
PHASE_NAMES[14]="Semver API compatibility"
PHASE_NAMES[15]="Miri (UB detection)"
PHASE_NAMES[16]="Fuzz smoke tests"
PHASE_NAMES[17]="Mutation testing"
PHASE_NAMES[18]="Code coverage"
PHASE_NAMES[19]="Shell portability"
PHASE_NAMES[20]="Rust test I/O unwrap"
PHASE_NAMES[21]="Devcontainer compatibility"
PHASE_NAMES[22]="Devcontainer Dockerfile"
PHASE_NAMES[23]="Stateful hostility campaign"
PHASE_NAMES[24]="Perf-lab enforcement"

for i in $(seq 1 "$TOTAL_PHASES"); do
    PHASE_RESULTS[i]="SKIP"
done

FAILURES=0

# Mark a phase as failed and increment FAILURES only once per phase.
mark_phase_fail() {
    local phase="$1"
    if [ "${PHASE_RESULTS[phase]}" != "FAIL" ]; then
        FAILURES=$((FAILURES + 1))
    fi
    PHASE_RESULTS[phase]="FAIL"
}

# ── Helper: require a command or abort ───────────────────────────────
require_cmd() {
    local cmd="$1"
    local hint="$2"
    if ! command -v "$cmd" &>/dev/null; then
        echo -e "${RED}ERROR: Required tool '$cmd' is not installed.${NC}" >&2
        echo "  Install: $hint" >&2
        exit 1
    fi
}

# ── Preflight: verify required tools ────────────────────────────────
echo -e "${BOLD}${YELLOW}=== signal-fish-client: pre-flight checks ===${NC}"
if [ "$QUICK" = true ]; then
    echo -e "${YELLOW}Mode: --quick (phases 1-4 only)${NC}"
fi
echo ""

require_cmd cargo "https://rustup.rs"
require_cmd rustfmt "rustup component add rustfmt"
# Clippy is a cargo subcommand; verify via cargo-clippy binary
require_cmd cargo-clippy "rustup component add clippy"

echo -e "${YELLOW}Preflight: Checking fuzz seeds for forbidden '\"data\":null'...${NC}"
# Fail closed when a seed directory is missing: a silently absent corpus
# must not disable the scan (grep would otherwise report "nothing found").
for seed_dir in fuzz/seeds/fuzz_client_message fuzz/seeds/fuzz_server_message; do
    if [ ! -d "$seed_dir" ]; then
        echo -e "${RED}ERROR: fuzz seed directory missing: $seed_dir${NC}" >&2
        exit 1
    fi
done
if grep -R -n -E '"data"[[:space:]]*:[[:space:]]*null' \
    fuzz/seeds/fuzz_client_message \
    fuzz/seeds/fuzz_server_message; then
    echo -e "${RED}ERROR: Found forbidden '\"data\":null' in fuzz seed files.${NC}" >&2
    echo "  Unit variants must serialize without a data field (e.g., {\"type\":\"Ping\"})." >&2
    exit 1
fi
echo -e "${GREEN}Preflight: PASS${NC}"
echo ""

# ── Phase 1: cargo fmt ──────────────────────────────────────────────
echo -e "${YELLOW}Phase 1/$TOTAL_PHASES: Checking formatting (cargo fmt)...${NC}"
if cargo fmt --all -- --check 2>&1; then
    echo -e "${GREEN}Phase 1: PASS${NC}"
    PHASE_RESULTS[1]="PASS"
else
    echo -e "${RED}Phase 1: FAIL${NC}"
    mark_phase_fail 1
fi
echo ""

# ── Phase 2: FFI safety ─────────────────────────────────────────────
echo -e "${YELLOW}Phase 2/$TOTAL_PHASES: FFI safety check (scripts/check-ffi-safety.sh)...${NC}"
if [ -f "$SCRIPT_DIR/check-ffi-safety.sh" ]; then
    if bash "$SCRIPT_DIR/check-ffi-safety.sh" 2>&1; then
        echo -e "${GREEN}Phase 2: PASS${NC}"
        PHASE_RESULTS[2]="PASS"
    else
        echo -e "${RED}Phase 2: FAIL${NC}"
        mark_phase_fail 2
    fi
else
    echo -e "${YELLOW}SKIP: scripts/check-ffi-safety.sh not found.${NC}"
    PHASE_RESULTS[2]="SKIP"
fi
echo ""

# ── Phase 3: cargo clippy ──────────────────────────────────────────
echo -e "${YELLOW}Phase 3/$TOTAL_PHASES: Running Clippy (cargo clippy — 3 feature combos)...${NC}"
PHASE3_FAIL=false
for feature_flags in "" "--all-features" "--no-default-features"; do
    label="${feature_flags:-default features}"
    if cargo clippy --workspace --all-targets $feature_flags -- -D warnings 2>&1; then
        echo -e "${GREEN}  clippy ($label): PASS${NC}"
    else
        echo -e "${RED}  clippy ($label): FAIL${NC}"
        PHASE3_FAIL=true
    fi
done
if [ "$PHASE3_FAIL" = true ]; then
    echo -e "${RED}Phase 3: FAIL${NC}"
    mark_phase_fail 3
else
    echo -e "${GREEN}Phase 3: PASS${NC}"
    PHASE_RESULTS[3]="PASS"
fi
echo ""

# ── Phase 4: cargo test ────────────────────────────────────────────
echo -e "${YELLOW}Phase 4/$TOTAL_PHASES: Running tests (cargo test — 3 feature combos)...${NC}"
PHASE4_FAIL=false
for feature_flags in "" "--all-features" "--no-default-features"; do
    label="${feature_flags:-default features}"
    if cargo test --workspace $feature_flags 2>&1; then
        echo -e "${GREEN}  test ($label): PASS${NC}"
    else
        echo -e "${RED}  test ($label): FAIL${NC}"
        PHASE4_FAIL=true
    fi
done
if [ "$PHASE4_FAIL" = true ]; then
    echo -e "${RED}Phase 4: FAIL${NC}"
    mark_phase_fail 4
else
    echo -e "${GREEN}Phase 4: PASS${NC}"
    PHASE_RESULTS[4]="PASS"
fi
echo ""

# ── Quick mode: stop here ───────────────────────────────────────────
if [ "$QUICK" = true ]; then
    # Jump to summary
    echo -e "${BOLD}${YELLOW}=== Summary (--quick) ===${NC}"
    for i in $(seq 1 "$TOTAL_PHASES"); do
        case "${PHASE_RESULTS[i]}" in
            PASS) color="$GREEN" ;;
            FAIL) color="$RED" ;;
            SKIP) color="$YELLOW" ;;
            *)    color="$NC" ;;
        esac
        printf "  Phase %2d: ${color}%-4s${NC}  %s\n" "$i" "${PHASE_RESULTS[i]}" "${PHASE_NAMES[i]}"
    done
    echo ""

    if [ "$FAILURES" -gt 0 ]; then
        echo -e "${RED}FAILED: $FAILURES phase(s) failed.${NC}"
        exit 1
    else
        echo -e "${GREEN}PASSED: All quick checks passed.${NC}"
        exit 0
    fi
fi

# ── Phase 5: cargo doc ─────────────────────────────────────────────
echo -e "${YELLOW}Phase 5/$TOTAL_PHASES: Building documentation (cargo doc)...${NC}"
if RUSTDOCFLAGS="-D warnings" cargo doc --all-features --no-deps 2>&1; then
    echo -e "${GREEN}Phase 5: PASS${NC}"
    PHASE_RESULTS[5]="PASS"
else
    echo -e "${RED}Phase 5: FAIL${NC}"
    mark_phase_fail 5
fi

if command -v rustup &>/dev/null && rustup run nightly cargo --version &>/dev/null; then
    echo -e "${YELLOW}  docs.rs simulation: running scripts/check-docsrs.sh${NC}"
    if bash "$SCRIPT_DIR/check-docsrs.sh" 2>&1; then
        echo -e "${GREEN}  docs.rs simulation: PASS${NC}"
    else
        echo -e "${RED}  docs.rs simulation: FAIL${NC}"
        mark_phase_fail 5
    fi
else
    echo -e "${YELLOW}  docs.rs simulation: SKIP (nightly toolchain not installed)${NC}"
    echo "    Install: rustup toolchain install nightly --profile minimal"
fi
echo ""

# ── Phase 6: cargo deny ────────────────────────────────────────────
echo -e "${YELLOW}Phase 6/$TOTAL_PHASES: Checking dependency policy (cargo deny)...${NC}"
if ! command -v cargo-deny &>/dev/null; then
    echo -e "${YELLOW}SKIP: cargo-deny is not installed.${NC}"
    echo "  Install: cargo install cargo-deny"
    PHASE_RESULTS[6]="SKIP"
else
    if cargo deny check 2>&1; then
        echo -e "${GREEN}Phase 6: PASS${NC}"
        PHASE_RESULTS[6]="PASS"
    else
        echo -e "${RED}Phase 6: FAIL${NC}"
        mark_phase_fail 6
    fi
fi
echo ""

# ── Phase 7: cargo audit ───────────────────────────────────────────
echo -e "${YELLOW}Phase 7/$TOTAL_PHASES: Running security audit (cargo audit)...${NC}"
if ! command -v cargo-audit &>/dev/null; then
    echo -e "${YELLOW}SKIP: cargo-audit is not installed.${NC}"
    echo "  Install: cargo install cargo-audit"
    PHASE_RESULTS[7]="SKIP"
else
    # Fail closed on a missing or stale tracked lock: regenerating here
    # would silently move the local audit onto an unpinned dependency graph.
    if ! "$SCRIPT_DIR/cargo-retry.sh" metadata --locked > /dev/null 2>&1; then
        echo -e "${RED}Phase 7: FAIL (tracked Cargo.lock missing or stale; run cargo metadata to reconcile)${NC}"
        mark_phase_fail 7
        LOCKFILE_READY=false
    else
        LOCKFILE_READY=true
    fi
    if [ "$LOCKFILE_READY" = true ] && cargo audit 2>&1; then
        echo -e "${GREEN}Phase 7: PASS${NC}"
        PHASE_RESULTS[7]="PASS"
    elif [ "$LOCKFILE_READY" = true ]; then
        echo -e "${RED}Phase 7: FAIL${NC}"
        mark_phase_fail 7
    fi
fi
echo ""

# ── Phase 8: Panic-free policy ──────────────────────────────────────
echo -e "${YELLOW}Phase 8/$TOTAL_PHASES: Panic-free policy check...${NC}"
if [ -f "$SCRIPT_DIR/check-no-panics.sh" ]; then
    if bash "$SCRIPT_DIR/check-no-panics.sh" 2>&1; then
        echo -e "${GREEN}Phase 8: PASS${NC}"
        PHASE_RESULTS[8]="PASS"
    else
        echo -e "${RED}Phase 8: FAIL${NC}"
        mark_phase_fail 8
    fi
else
    echo -e "${YELLOW}SKIP: scripts/check-no-panics.sh not found.${NC}"
    PHASE_RESULTS[8]="SKIP"
fi
echo ""

# ── Phase 9: Docs validation ───────────────────────────────────────
echo -e "${YELLOW}Phase 9/$TOTAL_PHASES: Docs validation (markdownlint, lychee, typos)...${NC}"
PHASE9_FAILURES=0
PHASE9_RAN=0

# 9a: markdownlint
# Only markdownlint-cli2 is supported: it honors .markdownlint-cli2.jsonc
# "ignores" and keeps generated target trees out of the scan. The legacy v1
# CLI ignores that config, so using it would walk gigabytes of build output.
if ! command -v markdownlint-cli2 &>/dev/null; then
    echo -e "${YELLOW}  SKIP: markdownlint-cli2 is not installed.${NC}"
    echo "    Install: npm install -g markdownlint-cli2"
else
    PHASE9_RAN=$((PHASE9_RAN + 1))
    if markdownlint-cli2 "**/*.md" 2>&1; then
        echo -e "${GREEN}  markdownlint: PASS${NC}"
    else
        echo -e "${RED}  markdownlint: FAIL${NC}"
        PHASE9_FAILURES=$((PHASE9_FAILURES + 1))
    fi
fi

# 9b: lychee
if ! command -v lychee &>/dev/null; then
    echo -e "${YELLOW}  SKIP: lychee is not installed.${NC}"
    echo "    Install: cargo install lychee"
else
    PHASE9_RAN=$((PHASE9_RAN + 1))
    if lychee --config .lychee.toml "**/*.md" 2>&1; then
        echo -e "${GREEN}  lychee: PASS${NC}"
    else
        echo -e "${RED}  lychee: FAIL${NC}"
        PHASE9_FAILURES=$((PHASE9_FAILURES + 1))
    fi
fi

# 9c: typos
if ! command -v typos &>/dev/null; then
    echo -e "${YELLOW}  SKIP: typos is not installed.${NC}"
    echo "    Install: cargo install typos-cli"
else
    PHASE9_RAN=$((PHASE9_RAN + 1))
    if typos --config .typos.toml 2>&1; then
        echo -e "${GREEN}  typos: PASS${NC}"
    else
        echo -e "${RED}  typos: FAIL${NC}"
        PHASE9_FAILURES=$((PHASE9_FAILURES + 1))
    fi
fi

if [ "$PHASE9_FAILURES" -gt 0 ]; then
    echo -e "${RED}Phase 9: FAIL ($PHASE9_FAILURES sub-check(s) failed)${NC}"
    mark_phase_fail 9
elif [ "$PHASE9_RAN" -eq 0 ]; then
    echo -e "${YELLOW}Phase 9: SKIP (no docs validation tools installed)${NC}"
    PHASE_RESULTS[9]="SKIP"
else
    echo -e "${GREEN}Phase 9: PASS${NC}"
    PHASE_RESULTS[9]="PASS"
fi
echo ""

# ── Phase 10: Unused deps (cargo-machete) ───────────────────────────
echo -e "${YELLOW}Phase 10/$TOTAL_PHASES: Checking for unused dependencies (cargo-machete)...${NC}"
if ! command -v cargo-machete &>/dev/null; then
    echo -e "${YELLOW}SKIP: cargo-machete is not installed.${NC}"
    echo "  Install: cargo install cargo-machete"
    PHASE_RESULTS[10]="SKIP"
else
    if cargo machete 2>&1; then
        echo -e "${GREEN}Phase 10: PASS${NC}"
        PHASE_RESULTS[10]="PASS"
    else
        echo -e "${RED}Phase 10: FAIL${NC}"
        mark_phase_fail 10
    fi
fi
echo ""

# ── Phase 11: Workflow lint ─────────────────────────────────────────
echo -e "${YELLOW}Phase 11/$TOTAL_PHASES: Workflow lint (actionlint, yamllint, shellcheck)...${NC}"
if [ -f "$SCRIPT_DIR/check-workflows.sh" ]; then
    if bash "$SCRIPT_DIR/check-workflows.sh" 2>&1; then
        echo -e "${GREEN}Phase 11: PASS${NC}"
        PHASE_RESULTS[11]="PASS"
    else
        echo -e "${RED}Phase 11: FAIL${NC}"
        mark_phase_fail 11
    fi
else
    echo -e "${YELLOW}SKIP: scripts/check-workflows.sh not found.${NC}"
    PHASE_RESULTS[11]="SKIP"
fi
echo ""

# ── Phase 12: Publish dry-run ─────────────────────────────────────
echo -e "${YELLOW}Phase 12/$TOTAL_PHASES: Publish dry-run (cargo publish --dry-run -p signal-fish-client)...${NC}"
if cargo publish --dry-run -p signal-fish-client 2>&1; then
    echo -e "${GREEN}Phase 12: PASS${NC}"
    PHASE_RESULTS[12]="PASS"
else
    # cargo publish --dry-run -p signal-fish-client can fail for non-registry crates or incomplete
    # metadata — treat as a soft/optional failure.
    echo -e "${YELLOW}Phase 12: SKIP (cargo publish --dry-run -p signal-fish-client failed — this is optional)${NC}"
    PHASE_RESULTS[12]="SKIP"
fi
echo ""

# ── Phase 13: Examples validation ──────────────────────────────────
# Note: Phase 4 already runs `cargo test --workspace --all-features` which includes doc-tests
# and examples. Phase 13 re-validates them as explicit categories for defense-in-depth
# and clearer diagnostics when doc-tests or examples specifically fail.
echo -e "${YELLOW}Phase 13/$TOTAL_PHASES: Examples validation (doc tests, examples, snippets)...${NC}"
PHASE13_FAILURES=0
PHASE13_RAN=0

# 13a: cargo test --doc
PHASE13_RAN=$((PHASE13_RAN + 1))
if cargo test --doc --all-features 2>&1; then
    echo -e "${GREEN}  doc tests: PASS${NC}"
else
    echo -e "${RED}  doc tests: FAIL${NC}"
    PHASE13_FAILURES=$((PHASE13_FAILURES + 1))
fi

# 13b: cargo test --examples
PHASE13_RAN=$((PHASE13_RAN + 1))
if cargo test --examples --all-features 2>&1; then
    echo -e "${GREEN}  examples build: PASS${NC}"
else
    echo -e "${RED}  examples build: FAIL${NC}"
    PHASE13_FAILURES=$((PHASE13_FAILURES + 1))
fi

# 13c: extract-rust-snippets.sh (optional — skip if script not found)
if [ -f "$SCRIPT_DIR/extract-rust-snippets.sh" ]; then
    PHASE13_RAN=$((PHASE13_RAN + 1))
    if bash "$SCRIPT_DIR/extract-rust-snippets.sh" 2>&1; then
        echo -e "${GREEN}  snippet check: PASS${NC}"
    else
        echo -e "${RED}  snippet check: FAIL${NC}"
        PHASE13_FAILURES=$((PHASE13_FAILURES + 1))
    fi
else
    echo -e "${YELLOW}  SKIP: scripts/extract-rust-snippets.sh not found.${NC}"
fi

if [ "$PHASE13_FAILURES" -gt 0 ]; then
    echo -e "${RED}Phase 13: FAIL ($PHASE13_FAILURES sub-check(s) failed)${NC}"
    mark_phase_fail 13
else
    echo -e "${GREEN}Phase 13: PASS${NC}"
    PHASE_RESULTS[13]="PASS"
fi
echo ""

# ── Phase 14: Semver API compatibility ────────────────────────────
echo -e "${YELLOW}Phase 14/$TOTAL_PHASES: Checking semver API compatibility (cargo-semver-checks)...${NC}"
if ! command -v cargo-semver-checks &>/dev/null; then
    echo -e "${YELLOW}SKIP: cargo-semver-checks is not installed.${NC}"
    echo "  Install: cargo install cargo-semver-checks"
    PHASE_RESULTS[14]="SKIP"
else
    # Compare against origin/main if available; skip if no baseline exists
    BASELINE_REV=""
    if git rev-parse --verify origin/main &>/dev/null; then
        BASELINE_REV="origin/main"
    elif git rev-parse --verify main &>/dev/null; then
        BASELINE_REV="main"
    fi

    if [ -n "$BASELINE_REV" ]; then
        # Verify the baseline has the crate source
        if git show "${BASELINE_REV}:Cargo.toml" &>/dev/null; then
            if cargo semver-checks check-release --baseline-rev "$BASELINE_REV" 2>&1; then
                echo -e "${GREEN}Phase 14: PASS${NC}"
                PHASE_RESULTS[14]="PASS"
            else
                echo -e "${RED}Phase 14: FAIL${NC}"
                mark_phase_fail 14
            fi
        else
            echo -e "${YELLOW}SKIP: Baseline revision does not contain crate source.${NC}"
            PHASE_RESULTS[14]="SKIP"
        fi
    else
        echo -e "${YELLOW}SKIP: No baseline branch found (origin/main or main).${NC}"
        PHASE_RESULTS[14]="SKIP"
    fi
fi
echo ""

# ── Phase 15: Miri (UB detection) ─────────────────────────────────
# Miri is scoped to the synchronous production protocol tests. Async/tokio
# tests are excluded because Miri does not support tokio's runtime internals;
# repository-policy tests exercise shell processes, not production memory.
echo -e "${YELLOW}Phase 15/$TOTAL_PHASES: Miri undefined behavior detection (nightly)...${NC}"
if ! rustup run nightly cargo miri --version &>/dev/null 2>&1; then
    echo -e "${YELLOW}SKIP: Miri is not available (requires nightly + rustup component add miri --toolchain nightly).${NC}"
    echo "  Install: rustup component add miri --toolchain nightly"
    PHASE_RESULTS[15]="SKIP"
else
    if MIRIFLAGS="-Zmiri-disable-isolation" cargo +nightly miri test --locked --test protocol_tests --all-features 2>&1; then
        echo -e "${GREEN}  Miri (protocol_tests): PASS${NC}"
        PHASE_RESULTS[15]="PASS"
    else
        echo -e "${RED}  Miri (protocol_tests): FAIL${NC}"
        mark_phase_fail 15
    fi
fi
echo ""

# ── Phase 16: Fuzz smoke tests ───────────────────────────────────
# Runs each fuzz target for 10 seconds locally (shorter than CI's 30s).
# Requires nightly + cargo-fuzz.
echo -e "${YELLOW}Phase 16/$TOTAL_PHASES: Fuzz smoke tests (nightly, 10s per target)...${NC}"
if ! command -v cargo-fuzz &>/dev/null; then
    echo -e "${YELLOW}SKIP: cargo-fuzz is not installed.${NC}"
    echo "  Install: cargo install cargo-fuzz"
    PHASE_RESULTS[16]="SKIP"
elif ! rustup run nightly rustc --version &>/dev/null 2>&1; then
    echo -e "${YELLOW}SKIP: Nightly toolchain is not installed (required by cargo-fuzz).${NC}"
    echo "  Install: rustup toolchain install nightly"
    PHASE_RESULTS[16]="SKIP"
else
    PHASE16_FAIL=false
    FUZZ_DIR="$REPO_ROOT/fuzz"
    if [ -d "$FUZZ_DIR" ]; then
        FUZZ_HOST=$(rustc +nightly -vV | sed -n 's/^host: //p')
        if [ -z "$FUZZ_HOST" ]; then
            echo -e "${RED}  Unable to determine the nightly Rust host target.${NC}"
            PHASE16_FAIL=true
        else
            FUZZ_CORPUS=$(mktemp -d)
            # shellcheck disable=SC2317  # trap handler invoked indirectly
            cleanup_fuzz_corpus() {
                rm -rf "$FUZZ_CORPUS"
            }
            trap cleanup_fuzz_corpus EXIT
            for target in fuzz_server_message fuzz_client_message fuzz_binary_game_data fuzz_token_binding fuzz_compact_frame fuzz_game_data_codec; do
                corpus="$FUZZ_CORPUS/$target"
                mkdir -p "$corpus"
                seed_args=()
                if [ -d "$FUZZ_DIR/seeds/$target" ]; then
                    seed_args+=("seeds/$target")
                fi
                if (cd "$FUZZ_DIR" && cargo +nightly fuzz run "$target" --target "$FUZZ_HOST" "$corpus" "${seed_args[@]}" -- -max_total_time=10) 2>&1; then
                    echo -e "${GREEN}  $target: PASS${NC}"
                else
                    echo -e "${RED}  $target: FAIL${NC}"
                    PHASE16_FAIL=true
                fi
            done
            cleanup_fuzz_corpus
            trap - EXIT
        fi
    else
        echo -e "${YELLOW}SKIP: fuzz/ directory not found.${NC}"
        PHASE_RESULTS[16]="SKIP"
    fi
    if [ "$PHASE16_FAIL" = true ]; then
        mark_phase_fail 16
    elif [ "${PHASE_RESULTS[16]}" != "SKIP" ]; then
        echo -e "${GREEN}Phase 16: PASS${NC}"
        PHASE_RESULTS[16]="PASS"
    fi
fi
echo ""

# ── Phase 17: Mutation testing ───────────────────────────────────
# Runs cargo-mutants on pure-logic modules. Mutations that survive are
# actionable gaps in test coverage and fail the phase.
echo -e "${YELLOW}Phase 17/$TOTAL_PHASES: Mutation testing (cargo-mutants)...${NC}"
if ! command -v cargo-mutants &>/dev/null; then
    echo -e "${YELLOW}SKIP: cargo-mutants is not installed.${NC}"
    echo "  Install: cargo install cargo-mutants"
    PHASE_RESULTS[17]="SKIP"
else
    if cargo mutants --gitignore true --timeout 60 --no-shuffle -j 2 --file src/protocol.rs --file src/protocol/binary.rs --file src/terminal_drain.rs --file src/error_codes.rs --file src/error.rs 2>&1; then
        echo -e "${GREEN}Phase 17: PASS${NC}"
        PHASE_RESULTS[17]="PASS"
    else
        echo -e "${RED}Phase 17: FAIL (surviving mutants found)${NC}"
        mark_phase_fail 17
    fi
fi
echo ""

# ── Phase 18: Code coverage ───────────────────────────────────────
# Generates LLVM source-based coverage report using cargo-llvm-cov.
# Requires the llvm-tools-preview rustup component and cargo-llvm-cov.
echo -e "${YELLOW}Phase 18/$TOTAL_PHASES: Code coverage (cargo-llvm-cov)...${NC}"
if ! command -v cargo-llvm-cov &>/dev/null; then
    echo -e "${YELLOW}SKIP: cargo-llvm-cov is not installed.${NC}"
    echo "  Install: cargo install cargo-llvm-cov && rustup component add llvm-tools-preview"
    PHASE_RESULTS[18]="SKIP"
else
    if cargo llvm-cov --all-features --summary-only 2>&1; then
        echo -e "${GREEN}Phase 18: PASS${NC}"
        PHASE_RESULTS[18]="PASS"
    else
        # Coverage generation failures are informational — do not count as hard failures
        echo -e "${YELLOW}Phase 18: WARN (coverage generation failed — informational only)${NC}"
        PHASE_RESULTS[18]="WARN"
    fi
fi
echo ""

# ── Phase 19: Shell portability ─────────────────────────────────────
echo -e "${YELLOW}Phase 19/$TOTAL_PHASES: Shell portability (scripts/test_shell_portability.sh)...${NC}"
if [ -f "$SCRIPT_DIR/test_shell_portability.sh" ]; then
    if bash "$SCRIPT_DIR/test_shell_portability.sh" 2>&1; then
        echo -e "${GREEN}Phase 19: PASS${NC}"
        PHASE_RESULTS[19]="PASS"
    else
        echo -e "${RED}Phase 19: FAIL${NC}"
        mark_phase_fail 19
    fi
else
    echo -e "${YELLOW}SKIP: scripts/test_shell_portability.sh not found.${NC}"
    PHASE_RESULTS[19]="SKIP"
fi
echo ""

# ── Phase 20: Rust test I/O unwrap ────────────────────────────────
echo -e "${YELLOW}Phase 20/$TOTAL_PHASES: Rust test I/O unwrap (scripts/check-test-io-unwrap.sh)...${NC}"
if [ -f "$SCRIPT_DIR/check-test-io-unwrap.sh" ]; then
    if bash "$SCRIPT_DIR/check-test-io-unwrap.sh" 2>&1; then
        echo -e "${GREEN}Phase 20: PASS${NC}"
        PHASE_RESULTS[20]="PASS"
    else
        echo -e "${RED}Phase 20: FAIL${NC}"
        mark_phase_fail 20
    fi
else
    echo -e "${YELLOW}SKIP: scripts/check-test-io-unwrap.sh not found.${NC}"
    PHASE_RESULTS[20]="SKIP"
fi
echo ""

# ── Phase 21: Devcontainer compatibility ───────────────────────────
echo -e "${YELLOW}Phase 21/$TOTAL_PHASES: Devcontainer compatibility checks...${NC}"
PHASE21_FAILURES=0
PHASE21_RAN=0

if [ -f "$SCRIPT_DIR/check-devcontainer-compat.sh" ]; then
    PHASE21_RAN=$((PHASE21_RAN + 1))
    if bash "$SCRIPT_DIR/check-devcontainer-compat.sh" 2>&1; then
        echo -e "${GREEN}  policy check: PASS${NC}"
    else
        echo -e "${RED}  policy check: FAIL${NC}"
        PHASE21_FAILURES=$((PHASE21_FAILURES + 1))
    fi
else
    echo -e "${YELLOW}  policy check: SKIP (script not found)${NC}"
fi

if [ -f "$SCRIPT_DIR/test_check_devcontainer_compat.sh" ]; then
    PHASE21_RAN=$((PHASE21_RAN + 1))
    if bash "$SCRIPT_DIR/test_check_devcontainer_compat.sh" 2>&1; then
        echo -e "${GREEN}  fixture tests: PASS${NC}"
    else
        echo -e "${RED}  fixture tests: FAIL${NC}"
        PHASE21_FAILURES=$((PHASE21_FAILURES + 1))
    fi
else
    echo -e "${YELLOW}  fixture tests: SKIP (script not found)${NC}"
fi

if [ "$PHASE21_FAILURES" -gt 0 ]; then
    echo -e "${RED}Phase 21: FAIL ($PHASE21_FAILURES sub-check(s) failed)${NC}"
    mark_phase_fail 21
elif [ "$PHASE21_RAN" -eq 0 ]; then
    echo -e "${YELLOW}Phase 21: SKIP (devcontainer scripts not found)${NC}"
    PHASE_RESULTS[21]="SKIP"
else
    echo -e "${GREEN}Phase 21: PASS${NC}"
    PHASE_RESULTS[21]="PASS"
fi
echo ""

# ── Phase 22: Devcontainer Dockerfile static check ─────────────────
echo -e "${YELLOW}Phase 22/$TOTAL_PHASES: Devcontainer Dockerfile (docker buildx build --check)...${NC}"
if ! command -v docker &>/dev/null; then
    echo -e "${YELLOW}SKIP: docker is not installed.${NC}"
    PHASE_RESULTS[22]="SKIP"
elif ! docker buildx version &>/dev/null; then
    echo -e "${YELLOW}SKIP: docker buildx is not available.${NC}"
    PHASE_RESULTS[22]="SKIP"
else
    if docker buildx build --check -f "$REPO_ROOT/.devcontainer/Dockerfile" "$REPO_ROOT" 2>&1; then
        echo -e "${GREEN}Phase 22: PASS${NC}"
        PHASE_RESULTS[22]="PASS"
    else
        echo -e "${RED}Phase 22: FAIL${NC}"
        mark_phase_fail 22
    fi
fi
echo ""

# ── Phase 23: Stateful hostility campaign (issue #219) ────────────
# Oracle canaries prove the campaign's oracle detects known-bad streams,
# then a reduced deterministic campaign runs against the polling driver.
# Pure cargo — no optional tooling, so this phase fails closed.
echo -e "${YELLOW}Phase 23/$TOTAL_PHASES: Stateful hostility campaign (canaries + reduced run)...${NC}"
if cargo run --locked --release \
    -p signal-fish-client-stateful-campaign --bin stateful-campaign \
    -- --selftest 2>&1; then
    if cargo run --locked --release \
        -p signal-fish-client-stateful-campaign --bin stateful-campaign \
        -- --seeds 24 --scripts 12 --budget-secs 240 2>&1; then
        echo -e "${GREEN}Phase 23: PASS${NC}"
        PHASE_RESULTS[23]="PASS"
    else
        echo -e "${RED}Phase 23: FAIL (campaign findings)${NC}"
        mark_phase_fail 23
    fi
else
    echo -e "${RED}Phase 23: FAIL (oracle canaries)${NC}"
    mark_phase_fail 23
fi
echo ""

# ── Phase 24: Perf-lab protocol/allocation enforcement ─────────────
# Local mirror of CI's performance-contract lane. The enforcement suite
# runs in well under a second once built; without it, allocation-ceiling
# regressions surface only after a full CI round-trip. perf-smoke pins the
# 28 protocol ledgers; perf-allocations is the only place the parent/child
# allocation machinery runs, so it is mirrored here in the debug profile
# (CI additionally enforces release ceilings and captures diagnostics-only
# timing, both of which stay CI-only locally).
echo -e "${YELLOW}Phase 24/$TOTAL_PHASES: Perf-lab enforcement (perf-smoke + perf-allocations)...${NC}"
if [ ! -f "$REPO_ROOT/tools/perf-lab/Cargo.toml" ]; then
    echo -e "${YELLOW}SKIP: tools/perf-lab not found.${NC}"
    PHASE_RESULTS[24]="SKIP"
else
    if cargo run --locked -p signal-fish-client-perf-lab --features perf --bin perf-smoke 2>&1 &&
        cargo run --locked -p signal-fish-client-perf-lab --features perf --bin perf-allocations -- --samples 10 2>&1; then
        echo -e "${GREEN}Phase 24: PASS${NC}"
        PHASE_RESULTS[24]="PASS"
    else
        echo -e "${RED}Phase 24: FAIL (perf-lab enforcement failed)${NC}"
        mark_phase_fail 24
    fi
fi
echo ""

# ── Summary ─────────────────────────────────────────────────────────
echo -e "${BOLD}${YELLOW}=== Summary ===${NC}"
for i in $(seq 1 "$TOTAL_PHASES"); do
    case "${PHASE_RESULTS[i]}" in
        PASS) color="$GREEN" ;;
        FAIL) color="$RED" ;;
        WARN) color="$YELLOW" ;;
        SKIP) color="$YELLOW" ;;
        *)    color="$NC" ;;
    esac
    printf "  Phase %2d: ${color}%-4s${NC}  %s\n" "$i" "${PHASE_RESULTS[i]}" "${PHASE_NAMES[i]}"
done
echo ""

if [ "$FAILURES" -gt 0 ]; then
    echo -e "${RED}FAILED: $FAILURES phase(s) failed.${NC}"
    echo "Fix all issues before pushing."
    exit 1
else
    echo -e "${GREEN}PASSED: All checks passed.${NC}"
    exit 0
fi
