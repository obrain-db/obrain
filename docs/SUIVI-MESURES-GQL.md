# Suivi des mesures GQL — branche `suivi/gql-mesures-composition-recherche`

Base : `6d70cee8` (`main`, fusion de #451 ; #455 `6c517184`, #460 `d78494ea`,
#461, #462 présents). Cette branche porte les mesures **encore absentes** de la
référence fusionnée (#451) et n'y retouche pas.

## 1. Composition (priorité 1) — rejeu sur la procédure actuelle #455

- `crates/obrain-engine/tests/banc_composition_gql.rs` : banc historique
  (`bench/composition-gql`, tête mesurée `1f197574`, parent direct `fd108a6e`,
  base d'exposition `cf6864c3`) **porté** sur `6d70cee8`.
- Ce qui est (re)vérifié : vrai diamant (identité/rôles/multiplicité), refus
  nommés et réouverture, `list`/pagination, comparaison au **plat** avec la même
  projection/oracle, **profondeur 2 et 3 participants documentés et assertés**.
- La série `1f197574` est conservée **avec son SHA** : comparable seulement pour
  `definition`/`resolve`/`key` (contrats inchangés par #455), **pas** pour
  `list` (coût et tri requalifiés par #455). Aucun ratio universel.

## 2. `obrain.cognitive.search` (priorité 2) — banc séparé

- `crates/obrain-engine/tests/banc_cognitive_search.rs` : index nommé réel,
  **vérité terrain par cosinus EXHAUSTIF** (recalculée côté test, indépendante
  de l'index), **parité d'API** avec `db.index.vector.queryNodes` (même
  `chercher_par_nom`), **ablations** (similarité seule → classement = vérité ;
  poids nul → signal brut conservé, contribution retirée du `score`), parité
  **avant** chrono. Le chrono est hors CI (`OBRAIN_MESURE_SEARCH=<dir>`).
- Signal brut vs contribution : un poids nul n'efface PAS `signal_similarity`
  (brute, `(1 - distance)` **bornée `[0,1]`**), il retire sa contribution au
  `score` (`search.rs`). Les ablations énergie/topologie/synapse exigent un
  magasin (`cognitive-engram`/`cognitive-fabric`/`synapse`) : **non permises**
  dans le profil `algos,cognitive,vector-index`, nommées comme telles.
- Tête du correctif de limites (« 54b0… ») **non relevée** : non disponible
  localement, à fournir avant toute mesure pour éviter un rechrono trompeur.

## 3. Documentation — relief, six paires This, 12 dimensions

- **Relief** : 11 dimensions dont **4 calculées** (déjà dans #451 § relief) ;
  les 7 autres sont des signaux source non calculés. Rien n'est inventé.
- **Six paires du contrat This (#404)** : la source rapportée `#404/qualification.rs`
  n'est **pas vérifiée** — obrain-db #404 est `LazyFactorizedChainOperator::reset`
  (aucun `qualification.rs`), `this-rs/this` `076866b3` n'a ni `qualification.rs`
  ni « six paires », et les `qualification.rs` d'atelier sont un banc iOS S6.
  Source **à fournir** par le propriétaire du contrat This / lot d'exposition.
- **Modèle à 12 dimensions** : **aucun implémenté** ; le « 12 » trouvé (`douze`
  domaines aletheia, index plafonné à douze) est sans rapport. Statut : non établi.

## Commandes (à exécuter quand un créneau du gouverneur se libère)

```bash
# Parité composition (14 tests, dont les 3 oracles) — aucune chrono
G=/Users/triviere/projects/project-orchestrator/_wt/.gate/gate.sh
$G exec cargo test -p obrain-engine --features algos --test banc_composition_gql -- --test-threads=1

# Parité cognitive.search
$G exec cargo test -p obrain-engine --features algos,cognitive,vector-index --test banc_cognitive_search -- --test-threads=1

# Mesures (hors CI), une fois la tête du correctif de limites relevée
OBRAIN_MESURE_COMPOSITION=/tmp/mesures OBRAIN_MESURE_SHA=<sha> OBRAIN_MESURE_HOTE=<hote> \
  $G exec cargo test --release -p obrain-engine --features algos --test banc_composition_gql mesure -- --test-threads=1
OBRAIN_MESURE_SEARCH=/tmp/mesures OBRAIN_MESURE_SHA=<sha> OBRAIN_MESURE_HOTE=<hote> \
  $G exec cargo test --release -p obrain-engine --features algos,cognitive,vector-index --test banc_cognitive_search mesure -- --test-threads=1
```
