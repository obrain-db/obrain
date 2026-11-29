#!/bin/bash
# Protocole de mesure des deux bancs GQL (composition + cognitive.search).
#
# À invoquer UNE seule fois via le gouverneur :
#   gate.sh exec bash scripts/mesure-gql-chrono.sh <run_dir>
# Le créneau est tenu pour TOUTE la durée : les deux profils sont sérialisés.
#
# N'exécute QUE les fonctions de mesure (mesure_composition, mesure_search) :
# aucun test de parité, aucun test de modèle. Les échantillons bruts et les
# métadonnées sont archivés dans <run_dir>.
set -euo pipefail
RUN_DIR="${1:?usage: mesure-gql-chrono.sh <run_dir>}"
mkdir -p "$RUN_DIR"

export HOME=/Users/triviere
export RUSTUP_HOME=/Users/triviere/.rustup
export CARGO_HOME=/Users/triviere/.cargo
export PATH="/Users/triviere/.cargo/bin:$PATH"

SHA="$(git rev-parse HEAD)"
TREE="$(git rev-parse HEAD^{tree})"
HOTE="$(hostname)"

{
  echo "date_lancement: $(date -u +%FT%TZ)"
  echo "sha: $SHA"
  echo "tree: $TREE"
  echo "hote: $HOTE $(uname -srm)"
  echo "rustc: $(rustc --version)"
  echo "charge_avant: $(uptime | sed -E 's/.*load averages?: //')"
  echo "--- profils / paramètres ---"
  echo "composition: features=algos graine=2026_1129 repetitions_chaud=200 repetitions_froid=20"
  echo "search: features=algos,cognitive,vector-index dim=16 n=64 repetitions=200"
} > "$RUN_DIR/contexte.txt"

# 1. Composition (profil algos) — mesure seule.
OBRAIN_MESURE_COMPOSITION="$RUN_DIR" OBRAIN_MESURE_SHA="$SHA" OBRAIN_MESURE_HOTE="$HOTE" \
  cargo test --release -p obrain-engine --features algos --test banc_composition_gql mesure_composition -- --nocapture --test-threads=1

# 2. Search (profil algos,cognitive,vector-index) — mesure seule.
OBRAIN_MESURE_SEARCH="$RUN_DIR" OBRAIN_MESURE_SHA="$SHA" OBRAIN_MESURE_HOTE="$HOTE" \
  cargo test --release -p obrain-engine --features algos,cognitive,vector-index --test banc_cognitive_search mesure_search -- --nocapture --test-threads=1

{
  echo "charge_apres: $(uptime | sed -E 's/.*load averages?: //')"
  echo "date_fin: $(date -u +%FT%TZ)"
  if command -v sccache >/dev/null 2>&1; then
    echo "--- sccache ---"
    sccache --show-stats 2>/dev/null | grep -iE "compile requests|hits|cache misses" || true
  else
    echo "cache: sccache absent, état de cache non consigné"
  fi
} >> "$RUN_DIR/contexte.txt"

echo "archivé dans $RUN_DIR :"
ls -la "$RUN_DIR"
