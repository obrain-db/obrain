# Banc composition — série `1f197574` (exploratoire)

Sortie du banc `crates/obrain-engine/tests/banc_composition_gql.rs`, exécutée sur un
créneau DGX. **Révision mesurée : `1f19757438fbe1e997ebc42430d67b38562a0d8d`**, dont le
parent est `cf6864c3` (l'exposition de la composition). Ce n'est **pas** la future tête de
#455 : une série ne vaut que pour le SHA qu'elle nomme, et se requalifie si le code bouge —
la forme `composition.list` en particulier, dont le contrat de tri et de coût est encore en
relecture finale.

## Déroulé

| Étape | Commande | Résultat |
|---|---|---|
| parité (sans chrono) | `cargo test -p obrain-engine --features algos --test banc_composition_gql -- --nocapture --test-threads=1` | **9 passed, 0 failed** (0,85 s) — dont `mesure_composition`, qui **refuse** de chronométrer sans `OBRAIN_MESURE_COMPOSITION` (garde-fou) |
| mesure | `OBRAIN_MESURE_COMPOSITION=… cargo test --release -p obrain-engine --features algos --test banc_composition_gql mesure -- --nocapture --test-threads=1` | **1 passed** (1,86 s), deux TSV écrits |

Conditions (`contexte.txt`) : SHA ci-dessus, hôte `dgx-aarch64` (Linux 6.17, aarch64),
rustc 1.100.0, feature `algos`, charge 1 min **5,26 → 5,15**. Aucun seuil « comparable »
n'était défini : la série est **exploratoire**, sur un seul hôte, et ne se compare ni à un
autre SHA ni à un autre hôte.

## Fichiers

| Fichier | Contenu |
|---|---|
| `serie.tsv` | 8 séries : forme, mode, graine, n, p50/p95/p99 en µs, SHA, hôte. |
| `bruts.tsv` | **1 420 échantillons** (7 séries × 200 + 1 × 20) en ns, un par ligne, plus l'en-tête. |
| `contexte.txt` | SHA, hôte, rustc, feature, charge avant/après. |
| `etape1-parite.log`, `etape2-mesure.log` | sorties des deux étapes. |
| `fin.txt` | codes de retour des deux étapes. |

## Empreintes vérifiées

Contrôle indépendant (recalcul des p50/p95/p99 sur les 1 420 mesures brutes, les huit
séries concordent ; copie DGX et copie locale concordantes). Empreintes SHA-256 **des
fichiers de cette archive**, revérifiées après copie :

| Fichier | SHA-256 |
|---|---|
| `serie.tsv` (synthèse) | `b643a66ed5ff343728d19cdc427a1c4b18ddb69d1e11cab0fea23f4870898424` |
| `bruts.tsv` | `fb445a92bf752db29ed5f9efd5c2c75b7c10ef39c975ceff452ae42a80fa417a` |

La source date le lancement à **2026-11-29T01:21:02Z** et la fin à **01:22:05Z**.

**Trois** fichiers diffèrent de l'original, et par la seule normalisation décrite plus bas
(identifiant de poste et chemins) : `contexte.txt` et les **deux journaux d'étape**. Leurs
empreintes propres, sur les fichiers archivés, sont consignées ici :

| Fichier normalisé | SHA-256 |
|---|---|
| `contexte.txt` | `e1fcc58c09750634db9a76d3f8c3a008a6b409a9ba5212220112b10acf727bad` |
| `etape1-parite.log` | `d99918a0ddac62638d40194b80fb2eb06c9dce1c7b835a972db9f133b107f081` |
| `etape2-mesure.log` | `ec08398c8fa98301eb6b25212c1008617494f8fa5b7b29dba297cda6a359595b` |

Les trois autres fichiers de l'archive (`serie.tsv`, `bruts.tsv`, `fin.txt`) sont, eux,
identiques à l'original.

**Octets préservés** : `serie.tsv`, `bruts.tsv` et `fin.txt` sont copiés à l'identique.
Seule normalisation, dans `contexte.txt` et les deux journaux : l'identifiant de poste
devient `dgx-aarch64` et les chemins personnels `/home/<utilisateur>/bancs/` deviennent
`<banc>/`. Aucune valeur mesurée n'est retouchée.

## Les chiffres, sans ratio universel

p50 / p95 en µs, n = 200 sauf mention :

| Forme | p50 | p95 |
|---|---|---|
| `gql:composition.definition` | 40,048 | 44,752 |
| `rust:read_spec` | 8,416 | 8,608 |
| `gql:composition.resolve` | 18,272 | 18,752 |
| `rust:resolve` | 9,536 | 9,680 |
| `gql:composition.key` | 23,424 | 24,448 |
| `gql:composition.list` | 10,400 | 10,640 |
| `gql:plat(projection, même ensemble)` | 9,296 | 9,760 |
| `gql:composition.resolve` sur base neuve (n = 20) | 53 536,829 | 55 454,689 |

Un seul modèle a été mesuré : **trois participants** (racine, `a1`, `a2`), un diamant
(`ka` référencé deux fois), 200 répétitions. Aucun de ces écarts ne s'étend à d'autres
tailles, d'autres arités ou d'autres formes de graphe : ce serait un ratio inventé.

## Ce que ces chiffres ne disent pas — quatre limites à lire avant de les citer

1. **Chemins de requête différents.** Côté factorisé, l'appel est **paramétré**
   (`CALL obrain.composition.resolve($id) …`) ; côté plat, la projection est un `MATCH`
   **formaté** par le banc, l'identifiant étant **inliné** dans le texte de la requête
   (`… WHERE id(r) = 42 …`). L'écart plat/factorisé mêle donc deux choses : l'encodage
   (arêtes vs composition) et le chemin de requête (texte construit vs paramètre lié).
   Il ne mesure pas l'encodage seul.
2. **La base neuve inclut la construction.** La série `premier_appel` (n = 20) chronomètre
   `modele()` **puis** la résolution : création du répertoire temporaire, `open_substrate`,
   quatre nœuds, trois `construct`, puis `resolve`. Les 53,5 ms ne sont **pas** un coût de
   résolution ; c'est le coût d'aller d'un néant à une réponse.
3. **Ordre statistique des bruts.** Les échantillons sont **triés par ordre croissant**
   avant le calcul des centiles, et `bruts.tsv` conserve cet ordre : la ligne n'a pas de
   sens temporel, seule sa valeur en a.
4. **En-tête historique incomplet.** `bruts.tsv` déclare `forme  mode  echantillon_ns`
   (3 colonnes) alors que chaque ligne en porte **4** — `forme`, `mode`, **`index`**, `ns`.
   La colonne d'index manque à l'en-tête : c'est un défaut du banc au SHA mesuré, conservé
   tel quel dans cette archive pour ne pas réécrire une preuve. Correction à faire dans une
   révision ultérieure du banc, suivie d'une nouvelle mesure — pas d'un rafistolage ici.

## Ce que la paire plat/factorisé établit

Les deux encodages projettent **le même ensemble** — c'est vérifié par assertion **avant**
toute mesure (même nombre de participants, puis mêmes noms), et le test échoue au lieu de
chronométrer si l'un des deux diffère. La mesure ne compare donc pas deux résultats
différents ; ce qu'elle ajoute, c'est que sur ce modèle la projection à plat est plus rapide
que la composition (9,3 contre 18,3 µs de médiane), pour un contenu identique.
