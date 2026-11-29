#!/bin/bash
# Recette des bancs de formes GQL (docs/GQL_FORMES_REFERENCE.md).
#
#   scripts/gql-formes-bench.sh parite   # TOUS les tests : parité, oracles, bornes — aucun chrono.
#                                        # Les verdicts rouges (écarts moteur) restent visibles.
#   scripts/gql-formes-bench.sh chrono   # chrono des familles SÉLECTIONNÉES (voir FAMILLES_CHRONO)
#
# ACCÈS AU CALCUL : exclusivement le gouverneur existant (gate.sh exec, non
# modifié). Ce script ne refuse jamais un lancement à cause de la charge.
#
# FAMILLES. Un écart moteur évalué (test rouge) ne doit pas empêcher de chronométrer
# les familles indépendantes, et ses assertions ne sont ni retirées ni affaiblies :
#   - `parite` les rejoue toutes, le rouge reste rouge ;
#   - `chrono` ne lance que FAMILLES_CHRONO (filtres de noms de tests, surchargeables).
# Familles rouges mesurées le 29/11 sur b4f086d7 (propriétaire : lot moteur CDC,
# PO a60ba9b2) : conflicts_oracle, surprise_relief_parite, cdc_reouverture_parite
# — hors de FAMILLES_CHRONO tant qu'elles ne sont pas corrigées.
#
# CLASSE DE LA MESURE (ligne "type":"classe" de brut.jsonl et contexte.txt) :
#   exploratoire : défaut. Charge 1 min relevée avant/après ; ordre de grandeur et
#                  parité Rust/GQL ; PAS comparable entre exécutions.
#   comparable   : SEULEMENT si SEUIL_COMPARABLE est défini (réglage de ce banc,
#                  aucune valeur par défaut) ET charge avant/après <= seuil ET
#                  HOTE_STABLE déclaré. Une série comparable exige en plus même
#                  SHA, même hôte et passes alternées.
# Charge : /proc/loadavg si présent (Linux), sinon sysctl vm.loadavg (macOS).
set -u

GATE="${GATE_SH:-/Users/triviere/projects/project-orchestrator/_wt/.gate/gate.sh}"
FEATURES="${FEATURES:-cdc,algos,hybrid-search}"
SEUIL_COMPARABLE="${SEUIL_COMPARABLE:-}"     # vide = jamais « comparable »
HOTE_STABLE="${HOTE_STABLE:-}"                # ex. "ffs-n2" ; vide = non déclaré
FAMILLES_CHRONO="${FAMILLES_CHRONO:-delta_parite role_parite causalite_chaine reachable_oracle_match window_parite spatial_bornes procedures_export hybride::hybrid_ablations hybride::vecteur_recall_oracle ouverture_froide_chaude}"
MODE="${1:-parite}"

cd "$(dirname "$0")/.." || exit 2
SHA="$(git rev-parse HEAD)"
SALE="$(git status --porcelain | grep -v '^??' | wc -l | tr -d ' ')"
[ "$SALE" = "0" ] || { echo "arbre sale (fichiers suivis modifiés) : le SHA ne dirait pas ce qui a tourné" >&2; exit 2; }
OUT_DIR="${OUT_DIR:-$PWD/target/gql-formes-bench/$SHA}"
mkdir -p "$OUT_DIR"

charge() {
  if [ -r /proc/loadavg ]; then awk '{print $1}' /proc/loadavg
  else LC_ALL=C sysctl -n vm.loadavg 2>/dev/null | awk '{print $2}'
  fi
}
sous() { # sous <charge> <seuil> : vrai si charge <= seuil ; faux si seuil vide
  [ -n "$2" ] || return 1
  awk -v c="$1" -v s="$2" 'BEGIN{exit !(c != "" && c+0 <= s+0)}'
}

CMD=(cargo test -p obrain-engine --features "$FEATURES" --test gql_formes_bench)
ARGS=(-- --nocapture --test-threads=1)

case "$MODE" in
  parite)
    echo "${CMD[*]} ${ARGS[*]}" > "$OUT_DIR/commande.txt"
    OBRAIN_GQL_BENCH_OUT="$OUT_DIR/brut-parite.jsonl" "$GATE" exec "${CMD[@]}" "${ARGS[@]}"
    exit $?
    ;;
  chrono)
    AVANT="$(charge)"
    BRUT="$OUT_DIR/brut.jsonl"
    : > "$BRUT"
    # shellcheck disable=SC2206
    FILTRES=($FAMILLES_CHRONO)
    echo "${CMD[*]} --release ${ARGS[*]} ${FILTRES[*]}" > "$OUT_DIR/commande.txt"
    {
      echo "date: $(date -u +%FT%TZ)"
      echo "sha: $SHA"
      echo "hote: $(hostname -s) $(uname -srm) stable=${HOTE_STABLE:-non-declare}"
      echo "rustc: $(rustc -V)"
      echo "features: $FEATURES"
      echo "familles_chrono: $FAMILLES_CHRONO"
      echo "charge_avant: $AVANT"
      "$GATE" status 2>&1
    } > "$OUT_DIR/contexte.txt"
    OBRAIN_GQL_BENCH_CHRONO=1 \
    OBRAIN_GQL_BENCH_SHA="$SHA" \
    OBRAIN_GQL_BENCH_HOTE="$(hostname -s) $(uname -srm) stable=${HOTE_STABLE:-non-declare}" \
    OBRAIN_GQL_BENCH_FEATURES="$FEATURES" \
    OBRAIN_GQL_BENCH_CHARGE_AVANT="$AVANT" \
    OBRAIN_GQL_BENCH_OUT="$BRUT" \
      "$GATE" exec "${CMD[@]}" --release "${ARGS[@]}" "${FILTRES[@]}"
    RC=$?
    APRES="$(charge)"
    CLASSE="exploratoire"
    if [ -n "$HOTE_STABLE" ] && sous "${AVANT:-}" "$SEUIL_COMPARABLE" && sous "${APRES:-}" "$SEUIL_COMPARABLE"; then
      CLASSE="comparable"
    fi
    echo "charge_apres: $APRES" >> "$OUT_DIR/contexte.txt"
    echo "classe: $CLASSE (seuil comparable: ${SEUIL_COMPARABLE:-non défini}; hôte stable: ${HOTE_STABLE:-non-declare})" >> "$OUT_DIR/contexte.txt"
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
