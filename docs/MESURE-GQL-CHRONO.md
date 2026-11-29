# Protocole de mesure des bancs GQL — composition + cognitive.search

Branche `mesures/gql-chrono`, base `5b6c88d0` (#463, bornage vectoriel). Elle porte
**exactement** les deux fichiers de banc, rien d'autre (pas la PR #467, pas le suivi
doc). Les chronos n'y sont **pas exécutés** : ce document fige le protocole à lancer
une fois la révision qualifiée et le contexte stable.

## Oracles (vérité terrain, déjà qualifiée en parité)

- **Composition** : `Composition::resolve` (Rust) = projection transitive ; diamant
  profondeur 2, 3 participants, `ka` compté une fois malgré deux rôles.
- **Search** : cosinus **exhaustif** recalculé côté test (`verite_terrain`), indépendant
  de l'index ; `db.index.vector.queryNodes` n'est qu'une parité d'API (même source).

## Lancement (un seul lot, profils sérialisés)

```bash
G=/Users/triviere/projects/project-orchestrator/_wt/.gate/gate.sh
$G exec bash scripts/mesure-gql-chrono.sh <run_dir>
```

Le script tient le créneau pour les **deux** profils, dans l'ordre :
1. composition — `--features algos` — `mesure_composition` seul ;
2. search — `--features algos,cognitive,vector-index` — `mesure_search` seul.

**Aucun test de parité ni de modèle** n'est exécuté : seuls les deux `mesure_*`.

## Métadonnées consignées (dans `<run_dir>/contexte.txt`)

`sha`, `tree`, hôte (`hostname` + `uname -srm`), `rustc --version`, `charge_avant` /
`charge_apres` (load avg), date lancement/fin, profils et paramètres (graine
`2026_1129`, dim 16 / n 64, répétitions 200 chaud / 20 froid), et l'état du cache
(sccache si présent). Les échantillons bruts sont dans `composition_gql_bruts.tsv` et
`search.tsv` ; les séries p50/p95/p99 dans `composition_gql.tsv` et `search.tsv`.

## Règles

- **Aucun seuil universel** : chaque chiffre est rendu avec son SHA, son hôte, son
  profil, sa charge et ses répétitions.
- **Aucune comparaison de machines** : pas de ratio universel, pas de classement
  inter-hôtes.
- **Contexte requis** : charge mesurée et disponible, révision qualifiée, un seul
  écrivain. Si la charge ou les preuves sont insuffisantes, on ne produit pas de
  chiffre — on nomme le blocage.
- L'arbre de mesure est celui de `5b6c88d0` (moteur borné #463) : un checkout antérieur
  à `c9512422` ne prouve rien du nouveau bornage.
