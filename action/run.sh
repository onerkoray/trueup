#!/usr/bin/env bash
# trueup GitHub Action: download (or use) trueup, run the diff, write the job
# summary, keep one sticky pull-request comment up to date, and set outputs.
#
# Connection strings arrive only through TRUEUP_SOURCE / TRUEUP_TARGET, which
# trueup reads itself; they are never placed on a command line or printed.
set -euo pipefail

log() { echo "trueup-action: $*" >&2; }
out() { echo "$1=$2" >>"$GITHUB_OUTPUT"; }

: "${TRUEUP_SOURCE:?source is required}"
: "${TRUEUP_TARGET:?target is required}"
echo "::add-mask::$TRUEUP_SOURCE"
echo "::add-mask::$TRUEUP_TARGET"

work="${RUNNER_TEMP:-/tmp}/trueup-action-${GITHUB_RUN_ID:-local}-${GITHUB_ACTION:-run}"
mkdir -p "$work"

# ── 1. The binary ────────────────────────────────────────────────────────
resolve_binary() {
  if [[ -n "${INPUT_BINARY:-}" ]]; then
    [[ -x "$INPUT_BINARY" ]] || { log "binary $INPUT_BINARY is not executable"; return 2; }
    echo "$INPUT_BINARY"
    return
  fi
  local version="${INPUT_VERSION:-}"
  if [[ -z "$version" ]]; then
    if [[ "${ACTION_REF:-}" =~ ^v[0-9]+\.[0-9]+\.[0-9]+ ]]; then version="$ACTION_REF"; else version="latest"; fi
  fi
  local target ext exe=""
  case "${RUNNER_OS:-$(uname -s)}-${RUNNER_ARCH:-$(uname -m)}" in
    Linux-X64 | Linux-x86_64) target=x86_64-unknown-linux-gnu ext=tar.gz ;;
    macOS-ARM64 | Darwin-arm64) target=aarch64-apple-darwin ext=tar.gz ;;
    macOS-X64 | Darwin-x86_64) target=x86_64-apple-darwin ext=tar.gz ;;
    Windows-X64) target=x86_64-pc-windows-msvc ext=zip exe=.exe ;;
    *) log "no prebuilt trueup for ${RUNNER_OS:-?}-${RUNNER_ARCH:-?}; pass 'binary'"; return 2 ;;
  esac
  local asset="trueup-$target.$ext" dir="$work/dl"
  mkdir -p "$dir"
  log "downloading $asset (${version})"
  local tag=()
  [[ "$version" != latest ]] && tag=("$version")
  # Empty arrays and `set -u` break bash 3.2 (macOS), hence the ${x+…} form.
  # Errors are checked explicitly: `set -e` does not reach into $( ).
  gh release download ${tag[@]+"${tag[@]}"} --repo onerkoray/trueup --pattern "$asset" --pattern "$asset.sha256" \
    --dir "$dir" --clobber >&2 || { log "could not download $asset ($version)"; return 2; }
  # Compare hashes directly: older Windows .sha256 files end in CRLF, which
  # `sha256sum -c` rejects. Hash from stdin: with a path containing `\`,
  # GNU sha256sum escapes its output line with a leading backslash.
  local expected actual
  expected="$(tr -d '\r' <"$dir/$asset.sha256" | awk 'NR == 1 { print tolower($1) }')"
  if command -v sha256sum >/dev/null; then
    actual="$(sha256sum <"$dir/$asset" | awk '{ print tolower($1) }')"
  else
    actual="$(shasum -a 256 <"$dir/$asset" | awk '{ print tolower($1) }')"
  fi
  if [[ -z "$expected" || "$expected" != "$actual" ]]; then
    log "checksum mismatch for $asset (expected ${expected:-nothing}, got $actual)"
    return 2
  fi
  if [[ "$ext" == zip ]]; then
    # Windows runners include PowerShell even when Git Bash lacks unzip.
    # Pass paths as data so spaces and shell metacharacters are safe.
    if command -v pwsh >/dev/null; then
      TRUEUP_ZIP="$dir/$asset" TRUEUP_DEST="$dir" pwsh -NoProfile -NonInteractive -Command \
        'Expand-Archive -LiteralPath $env:TRUEUP_ZIP -DestinationPath $env:TRUEUP_DEST -Force -ErrorAction Stop' >&2
    else
      unzip -oq "$dir/$asset" -d "$dir"
    fi
  else
    tar -xzf "$dir/$asset" -C "$dir"
  fi || { log "could not unpack $asset"; return 2; }
  local bin="$dir/trueup-$target/trueup$exe"
  chmod +x "$bin" 2>/dev/null || true
  echo "$bin"
}

bin="$(resolve_binary)" || exit 2
"$bin" --version >&2 || { log "$bin does not run"; exit 2; }

# ── 2. The diff ──────────────────────────────────────────────────────────
md="$work/report.md"
json="$work/report.json"
args=(diff --format markdown --output "$md" --report-json "$json")
[[ "${INPUT_SHOW_ROWS:-false}" == true ]] || args+=(--sample 0)
[[ -n "${INPUT_PLAN:-}" ]] && args+=(--plan "$INPUT_PLAN")
# User arguments: whitespace-split on purpose (no shell evaluation).
read -r -a extra <<<"${INPUT_ARGS:-}" || true
if [[ "${INPUT_SHOW_ROWS:-false}" != true && " ${extra[*]:-} " != *" --no-attribution "* ]]; then
  args+=(--no-attribution)
fi
args+=(${extra[@]+"${extra[@]}"})

set +e
"$bin" "${args[@]}"
code=$?
set -e
out exit-code "$code"
out report-markdown "$md"
out report-json "$json"
out differences "$([[ $code -eq 1 ]] && echo true || echo false)"

if [[ $code -ge 2 || ! -s "$md" ]]; then
  {
    echo "### trueup: ⚠️ error"
    echo
    echo "trueup exited with code $code before producing a report; see the job log."
  } >"$md"
fi

cat "$md" >>"${GITHUB_STEP_SUMMARY:-/dev/null}"

# ── 3. The sticky comment ────────────────────────────────────────────────
comment_mode="${INPUT_COMMENT:-auto}"
if [[ "$comment_mode" != never && -n "${PR_NUMBER:-}" ]]; then
  id="${INPUT_COMMENT_ID:-default}"
  id="${id//[^A-Za-z0-9_.-]/_}"
  marker="<!-- trueup-report:$id -->"
  body="$work/comment.md"
  {
    echo "$marker"
    # GitHub rejects comments over 65 536 characters.
    head -c 60000 "$md"
    [[ $(wc -c <"$md") -gt 60000 ]] && echo && echo "_Report truncated; the full report is in the job summary._"
  } >"$body"
  repo="${GITHUB_REPOSITORY:?}"
  if existing="$(gh api --paginate "repos/$repo/issues/$PR_NUMBER/comments" \
      --jq ".[] | select(.body | startswith(\"$marker\")) | .id" 2>"$work/gh.err" | head -n1)"; then
    if [[ -n "$existing" ]]; then
      url="$(gh api -X PATCH "repos/$repo/issues/comments/$existing" -F "body=@$body" --jq .html_url 2>>"$work/gh.err")" || url=""
    else
      url="$(gh api -X POST "repos/$repo/issues/$PR_NUMBER/comments" -F "body=@$body" --jq .html_url 2>>"$work/gh.err")" || url=""
    fi
  else
    url=""
  fi
  if [[ -n "$url" ]]; then
    out comment-url "$url"
    log "comment: $url"
  elif [[ "$comment_mode" == always ]]; then
    log "could not write the pull-request comment: $(cat "$work/gh.err")"
    exit 2
  else
    # Typical for pull requests from forks, whose token is read-only.
    echo "::warning title=trueup::could not comment on the pull request (read-only token?); the report is in the job summary"
  fi
fi

# ── 4. The verdict ───────────────────────────────────────────────────────
if [[ $code -ge 2 ]]; then
  echo "::error title=trueup::trueup failed with exit code $code"
  exit "$code"
fi
if [[ $code -eq 1 && "${INPUT_FAIL_ON_DIFFERENCE:-true}" == true ]]; then
  echo "::error title=trueup::the databases differ (set fail-on-difference: false to only report)"
  exit 1
fi
exit 0
