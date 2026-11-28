#!/bin/bash
# Recette des bancs de formes GQL (docs/GQL_FORMES_REFERENCE.md).
#
#   scripts/gql-formes-bench.sh parite   # parité, oracles, bornes — aucun chrono
#   scripts/gql-formes-bench.sh chrono   # + chronométrage
#
# ACCÈS AU CALCUL : exclusivement le gouverneur existant (gate.sh exec, non
# modifié). Ce script ne refuse jamais un lancement à cause de la charge : si le
# gouverneur admet la commande, elle tourne.
#
# CLASSE DE LA MESURE (écrite dans brut.jsonl, ligne "type":"classe", et dans
# contexte.txt) — la charge ne bloque pas, elle QUALIFIE :
#   exploratoire : charge 1 min relevée avant/après, utile pour un ordre de
#                  grandeur et pour la parité Rust/GQL ; PAS comparable entre
#                  exécutions.
#   comparable   : charge avant ET après <= SEUIL_COMPARABLE (réglage de ce
#                  banc, défaut 2 ; vide ou "off" = jamais « comparable »).
#                  Une série comparable exige en plus un hôte stable : même
#                  HOTE_STABLE, même SHA, passes alternées (voir le document).
# Rien n'est jeté : les données restent, étiquetées.
set -u

GATE="${GATE_SH:-/Users/triviere/projects/project-orchestrator/_wt/.gate/gate.sh}"
FEATURES="${FEATURES:-cdc,algos,hybrid-search}"
SEUIL_COMPARABLE="${SEUIL_COMPARABLE:-2}"
HOTE_STABLE="${HOTE_STABLE:-}"      # ex. "ffs-n2" : étiquette d'un hôte dédié ; vide = non déclaré
MODE="${1:-parite}"

cd "$(dirname "$0")/.." || exit 2
SHA="$(git rev-parse HEAD)"
SALE="$(git status --porcelain | grep -v '^??' | wc -l | tr -d ' ')"
[ "$SALE" = "0" ] || { echo "arbre sale (fichiers suivis modifiés) : le SHA ne dirait pas ce qui a tourné" >&2; exit 2; }
OUT_DIR="${OUT_DIR:-$PWD/target/gql-formes-bench/$SHA}"
mkdir -p "$OUT_DIR"

charge() { LC_ALL=C sysctl -n vm.loadavg 2>/dev/null | awk '{print $2}'; }
sous() { # sous <charge> <seuil> : vrai si charge <= seuil ; faux si seuil vide/off
  case "$2" in ""|off) return 1;; esac
  awk -v c="$1" -v s="$2" 'BEGIN{exit !(c != "" && c+0 <= s+0)}'
}

CMD=(cargo test -p obrain-engine --features "$FEATURES" --test gql_formes_bench)
ARGS=(-- --nocapture --test-threads=1)

case "$MODE" in
  parite)
    echo "${CMD[*]} ${ARGS[*]}" > "$OUT_DIR/commande.txt"
    exec "$GATE" exec "${CMD[@]}" "${ARGS[@]}"
    ;;
  chrono)
    AVANT="$(charge)"
    BRUT="$OUT_DIR/brut.jsonl"
    : > "$BRUT"
    echo "${CMD[*]} --release ${ARGS[*]}" > "$OUT_DIR/commande.txt"
    {
      echo "date: $(date -u +%FT%TZ)"
      echo "sha: $SHA"
      echo "hote: $(hostname -s) $(uname -srm) stable=${HOTE_STABLE:-non-declare}"
      echo "rustc: $(rustc -V)"
      echo "features: $FEATURES"
      echo "charge_avant: $AVANT"
      "$GATE" status 2>&1
    } > "$OUT_DIR/contexte.txt"
    OBRAIN_GQL_BENCH_CHRONO=1 \
    OBRAIN_GQL_BENCH_SHA="$SHA" \
    OBRAIN_GQL_BENCH_HOTE="$(hostname -s) $(uname -srm) stable=${HOTE_STABLE:-non-declare}" \
    OBRAIN_GQL_BENCH_FEATURES="$FEATURES" \
    OBRAIN_GQL_BENCH_CHARGE_AVANT="$AVANT" \
    OBRAIN_GQL_BENCH_OUT="$BRUT" \
      "$GATE" exec "${CMD[@]}" --release "${ARGS[@]}"
    RC=$?
    APRES="$(charge)"
    CLASSE="exploratoire"
    if sous "${AVANT:-}" "$SEUIL_COMPARABLE" && sous "${APRES:-}" "$SEUIL_COMPARABLE"; then
      CLASSE="comparable"
    fi
    echo "charge_apres: $APRES" >> "$OUT_DIR/contexte.txt"
    echo "classe: $CLASSE (seuil comparable: ${SEUIL_COMPARABLE:-off}; hote stable: ${HOTE_STABLE:-non-declare})" >> "$OUT_DIR/contexte.txt"
    printf '{"type":"classe","classe":"%s","charge_avant":"%s","charge_apres":"%s","seuil_comparable":"%s","hote_stable":"%s","sha":"%s","code_retour":%s}\n' \
      "$CLASSE" "$AVANT" "$APRES" "$SEUIL_COMPARABLE" "${HOTE_STABLE:-non-declare}" "$SHA" "$RC" >> "$BRUT"
    echo "mesure classée : $CLASSE"
    exit $RC
    ;;
  *)
    echo "usage: $0 parite|chrono" >&2
    exit 2
    ;;
esac
