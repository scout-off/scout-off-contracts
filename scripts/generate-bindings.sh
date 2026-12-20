#!/usr/bin/env bash
# ScoutChain — generate TypeScript bindings for all contracts
# Usage: ./scripts/generate-bindings.sh [testnet|mainnet|local]
# Requires .env.contracts to exist (written by deploy.sh)
set -euo pipefail

# shellcheck disable=SC1091
source "$(dirname "$0")/network.sh" "${1:-}"
# Reference stellar-cli version the generated bindings were last validated
# against. Single source of truth: ci/stellar-cli-version (also read by
# scripts/install-stellar-cli.sh, which CI uses to install a checksum-verified
# release binary).
#
# A different locally installed CLI version only warns — set
# STRICT_STELLAR_CLI_VERSION=1 to make it fatal. The "Verify ABI function
# coverage in generated bindings" CI step structurally checks the output.
# shellcheck disable=SC1091
source "$(dirname "${BASH_SOURCE[0]}")/lib/check-stellar-cli.sh"
REFERENCE_STELLAR_CLI_VERSION="$PINNED_STELLAR_CLI_VERSION"

actual_version=$(stellar --version 2>/dev/null | grep -oE '[0-9]+\.[0-9]+\.[0-9]+' | head -1 || true)
if [[ "$actual_version" != "$REFERENCE_STELLAR_CLI_VERSION" ]]; then
  echo "WARNING: stellar-cli version differs from the reference used to validate bindings."
  echo "         Reference: $REFERENCE_STELLAR_CLI_VERSION"
  echo "         Found:     ${actual_version:-<not installed>}"
  if [[ "${STRICT_STELLAR_CLI_VERSION:-0}" == "1" ]]; then
    echo "ERROR: STRICT_STELLAR_CLI_VERSION=1 — aborting on version mismatch." >&2
    exit 1
  fi
  echo "         Continuing; re-validate the generated bindings if this looks wrong."
fi

NETWORK="${1:-testnet}"
# shellcheck disable=SC1091
source .env.contracts

# Derive the contract/workspace version from Cargo.toml — the build-time source
# of truth (see docs/VERSIONING.md). The generated bindings packages are
# versioned in lockstep with it so consumers can match a bindings release to
# the contract code that produced it.
WORKSPACE_VERSION="$(awk '
  /^\[workspace\.package\]/ { in_ws = 1; next }
  /^\[/                   { in_ws = 0 }
  in_ws && /^version[[:space:]]*=/ {
    match($0, /"[^"]+"/)
    print substr($0, RSTART + 1, RLENGTH - 2)
    exit
  }
' Cargo.toml)"

if [[ -z "$WORKSPACE_VERSION" ]]; then
  echo "ERROR: could not derive the workspace version from Cargo.toml ([workspace.package].version)"
  exit 1
fi

echo "==> Using workspace version $WORKSPACE_VERSION for bindings packages (from Cargo.toml)"

# Canonical repository metadata for the published bindings packages.
REPO_URL="https://github.com/scout-off/scout-off-contracts"
REPO_GIT_URL="git+${REPO_URL}.git"
REPO_ISSUES_URL="${REPO_URL}/issues"

# Rewrite the "version" and repository metadata fields of a generated binding
# package.json. `stellar contract bindings typescript` wipes the output dir
# (with --overwrite) and regenerates package.json from the CLI's own template,
# which hardcodes a placeholder version and (if anything) the wrong homepage —
# so this must run after every generation. jq is preferred; python3 is a
# fallback (both are already used elsewhere in this repo's tooling).
sync_binding_metadata() {
  local name="$1"
  local pkg_json="bindings/${name}/package.json"
  local homepage="${REPO_URL}/tree/main/bindings/${name}#readme"
  local directory="bindings/${name}"

  if [[ ! -f "$pkg_json" ]]; then
    echo "    WARNING: $pkg_json not found — cannot sync metadata"
    return
  fi

  if command -v jq >/dev/null 2>&1; then
    local tmpfile
    tmpfile="$(mktemp)"
    if jq \
      --arg v "$WORKSPACE_VERSION" \
      --arg homepage "$homepage" \
      --arg giturl "$REPO_GIT_URL" \
      --arg directory "$directory" \
      --arg bugs "$REPO_ISSUES_URL" \
      '.version = $v
       | .homepage = $homepage
       | .repository = {type: "git", url: $giturl, directory: $directory}
       | .bugs = {url: $bugs}' \
      "$pkg_json" > "$tmpfile" && mv "$tmpfile" "$pkg_json"; then
      echo "    Synced version and repository metadata in $pkg_json"
    else
      echo "    WARNING: failed to sync metadata in $pkg_json"
      rm -f "$tmpfile"
    fi
  elif command -v python3 >/dev/null 2>&1; then
    if python3 - "$pkg_json" "$WORKSPACE_VERSION" "$homepage" "$REPO_GIT_URL" "$directory" "$REPO_ISSUES_URL" <<'PYEOF'
import json, sys

path, version, homepage, giturl, directory, bugs = sys.argv[1:7]
with open(path) as f:
    data = json.load(f)
data["version"] = version
data["homepage"] = homepage
data["repository"] = {"type": "git", "url": giturl, "directory": directory}
data["bugs"] = {"url": bugs}
with open(path, "w") as f:
    json.dump(data, f, indent=2)
    f.write("\n")
PYEOF
    then
      echo "    Synced version and repository metadata in $pkg_json"
    else
      echo "    WARNING: failed to sync metadata in $pkg_json"
    fi
  else
    echo "    WARNING: neither jq nor python3 available — could not sync metadata in $pkg_json"
  fi
}

# `--overwrite` regenerates the package from the CLI's template, dropping the
# scripts/devDependencies we track (check:package, test:integration, ...) and
# any tracked files such as examples/. Back the directory up first, then merge
# the tracked package.json over the generated one and restore missing files.
BINDINGS_BACKUP="$(mktemp -d)"
trap 'rm -rf "$BINDINGS_BACKUP"' EXIT

restore_tracked_binding_files() {
  local name="$1"
  local backup="${BINDINGS_BACKUP}/${name}"
  local out="bindings/${name}"
  [[ -d "$backup" ]] || return 0

  if [[ -f "$backup/package.json" && -f "$out/package.json" ]]; then
    python3 - "$out/package.json" "$backup/package.json" <<'PYEOF'
import json, sys

generated_path, tracked_path = sys.argv[1:3]
with open(generated_path) as f:
    data = json.load(f)
with open(tracked_path) as f:
    tracked = json.load(f)
DEP_KEYS = ("dependencies", "devDependencies", "peerDependencies")
generated_deps = {
    pkg for key in DEP_KEYS for pkg in (data.get(key) or {})
}
for key, value in tracked.items():
    if key in DEP_KEYS and isinstance(value, dict):
        # The generated code targets the SDK version the CLI chose: keep the
        # generator's versions and only add tracked packages it doesn't list.
        extra = {k: v for k, v in value.items() if k not in generated_deps}
        merged = {**extra, **(data.get(key) or {})}
        if merged:
            data[key] = merged
    elif isinstance(value, dict) and isinstance(data.get(key), dict):
        data[key] = {**data[key], **value}
    else:
        data[key] = value
# Consumers bring their own SDK: keep the generator's SDK version, but as a
# peer (and dev, so the package still builds) dependency, never a direct one.
SDK = "@stellar/stellar-sdk"
deps = data.get("dependencies") or {}
if SDK in deps:
    sdk_version = deps.pop(SDK)
    data.setdefault("peerDependencies", {})[SDK] = sdk_version
    data.setdefault("devDependencies", {})[SDK] = sdk_version
    if deps:
        data["dependencies"] = deps
    else:
        data.pop("dependencies", None)
with open(generated_path, "w") as f:
    json.dump(data, f, indent=2)
    f.write("\n")
PYEOF
    echo "    Merged tracked package.json fields into $out/package.json"
  fi

  # Restore tracked files the generator removed (never overwrite generated ones).
  (cd "$backup" && find . -type f ! -path './node_modules/*' ! -path './dist/*') |
    while IFS= read -r rel; do
      if [[ ! -e "$out/$rel" ]]; then
        mkdir -p "$(dirname "$out/$rel")"
        cp "$backup/$rel" "$out/$rel"
      fi
    done
}

CONTRACTS=(registration verification progress scout_access)

declare -A IDS=(
  [registration]="$REGISTRATION_CONTRACT_ID"
  [verification]="$VERIFICATION_CONTRACT_ID"
  [progress]="$PROGRESS_CONTRACT_ID"
  [scout_access]="$SCOUT_ACCESS_CONTRACT_ID"
)

for name in "${CONTRACTS[@]}"; do
  id="${IDS[$name]}"
  out="bindings/${name}"

  echo "==> Generating TypeScript bindings for $name ($id)..."
  if [[ -d "$out" ]]; then
    mkdir -p "${BINDINGS_BACKUP}/${name}"
    cp -R "$out/." "${BINDINGS_BACKUP}/${name}/"
  fi
  stellar contract bindings typescript \
    --contract-id "$id" \
    --network "$NETWORK" \
    --output-dir "$out" \
    --overwrite

  echo "    Written to $out/"
  restore_tracked_binding_files "$name"

  # The CLI regenerates package.json from its own template on every run, so
  # re-apply the workspace version and repository metadata afterwards to keep
  # bindings in lockstep with the contracts they wrap and to point npm users
  # at the correct repository.
  sync_binding_metadata "$name"
done

# Extract function lists from CONTRACT_REFERENCE.md and inject into each bindings README
echo ""
echo "==> Injecting function lists into bindings READMEs..."

extract_function_list() {
  local contract_name="$1"
  local doc_file="docs/CONTRACT_REFERENCE.md"

  # Find the contract section and extract function signatures until next ## section
  awk -v contract="$contract_name" '
    BEGIN { in_section=0; in_functions=0; }
    /^## / {
      if ($2 == contract) {
        in_section=1;
      } else if (in_section) {
        exit;
      }
    }
    in_section && /^### Functions/ {
      in_functions=1;
      next;
    }
    in_section && in_functions && /^#### `/ {
      # Extract function signature (2-arg match: portable to mawk/POSIX awk)
      match($0, /`[^`]+`/);
      sig = substr($0, RSTART + 1, RLENGTH - 2);
      getline; # skip blank line
      getline; # get description line or table start

      # Collect description until we hit a table or blank line
      desc = "";
      while (length($0) > 0 && !/^\|/) {
        if (desc != "") desc = desc " ";
        desc = desc $0;
        getline;
      }

      # If we got no description, provide a default
      if (desc == "") {
        desc = "See CONTRACT_REFERENCE.md for details";
      }

      # Print formatted entry
      print "- `" sig "` — " desc;
    }
  ' "$doc_file"
}

# Build the auto-generated section for a given contract name and function list.
# Output is written to a temp file so awk can `system("cat ...")` it without
# needing to pass a multi-line variable through shell argument quoting.
write_auto_section() {
  local name="$1"
  local function_list="$2"
  local tmpfile="$3"
  printf '%s\n' \
    "<!-- AUTO-GENERATED FUNCTION LIST BEGIN - DO NOT EDIT MANUALLY -->" \
    "" \
    "## Functions" \
    "" \
    "The following functions are available in this contract. For complete documentation including parameters, return types, authorization requirements, and examples, see [CONTRACT_REFERENCE.md](../../docs/CONTRACT_REFERENCE.md#${name})." \
    "" \
    "$function_list" \
    "" \
    "<!-- AUTO-GENERATED FUNCTION LIST END -->" > "$tmpfile"
}

for name in "${CONTRACTS[@]}"; do
  readme="bindings/${name}/README.md"

  if [[ ! -f "$readme" ]]; then
    echo "    WARNING: $readme not found, skipping function list injection"
    continue
  fi

  # Extract function list
  function_list=$(extract_function_list "$name")

  if [[ -z "$function_list" ]]; then
    echo "    WARNING: No functions extracted for $name, skipping"
    continue
  fi

  tmpfile="$(mktemp)"
  write_auto_section "$name" "$function_list" "$tmpfile"

  # Check if auto-generated section already exists
  if grep -q "<!-- AUTO-GENERATED FUNCTION LIST BEGIN" "$readme"; then
    # Replace existing section using awk (idempotent — same output every run)
    awk -v tmpfile="$tmpfile" '
      /<!-- AUTO-GENERATED FUNCTION LIST BEGIN/ {
        system("cat " tmpfile);
        in_auto=1;
        next;
      }
      /<!-- AUTO-GENERATED FUNCTION LIST END -->/ {
        in_auto=0;
        next;
      }
      !in_auto { print; }
    ' "$readme" > "${readme}.tmp"
    mv "${readme}.tmp" "$readme"
    echo "    Updated function list in $readme"
  else
    # First time: ensure the README ends with exactly one newline, then append
    # the section (no extra blank line so a second run is idempotent).
    # ensure the file ends with exactly one newline before we append
    [ -z "$(tail -c1 "$readme")" ] || printf '\n' >> "$readme"
    printf '\n' >> "$readme"    # one blank separator line
    cat "$tmpfile" >> "$readme"
    echo "    Added function list to $readme"
  fi

  rm -f "$tmpfile"
done

echo ""
echo "==> All bindings generated. Publish or link them into backend/frontend."
