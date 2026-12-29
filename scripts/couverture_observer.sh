# Coverage-specific observer, sourced from Linux Actions steps.
# Never delete anything; capacity readings concern distinct mount points.
coverage_storage() {
  printf '=== stockage %s ===\n' "$1"
  local p
  for p in /tmp "$RUNNER_TEMP" "$GITHUB_WORKSPACE" "${CARGO_HOME:-$HOME/.cargo}"; do
    printf '%s\n' "$p"
    if [ ! -e "$p" ]; then
      printf 'absent: mesure du parent %s\n' "$(dirname -- "$p")"
      p="$(dirname -- "$p")"
    fi
    df -Pk -- "$p"
    df -Pi -- "$p"
  done
}
coverage_tool() {
  local actual version
  actual="$(command -v cargo-llvm-cov)" || return 1
  if [ "$actual" != "$COUVERTURE_LLVM_COV_PATH" ]; then
    echo "::error::cargo-llvm-cov a changé de chemin: $actual" >&2
    return 1
  fi
  sha256sum --check "$RUNNER_TEMP/couverture/outil.sha256" || return 1
  version="$(cargo llvm-cov --version)" || return 1
  printf '%s : %s\n' "$actual" "$version"
  [ "$version" = "cargo-llvm-cov 0.9.1" ]
}
