# Preuves brutes des bancs

Un chiffre publié renvoie toujours à un fichier de ce répertoire, produit par
`scripts/gql-formes-bench.sh`. Rien n'est saisi à la main : ces fichiers sont les
sorties du script, à l'octet près, sauf l'identifiant de poste retiré.

| Fichier | Ce qu'il contient |
|---|---|
| `2026-11-29-chrono-f3812527.jsonl` | 90 lignes : 34 séries de chrono (`type":"chrono"`, échantillons en ns conservés), le catalogue exporté (`"procedure"`), les présences `obrain.procedures()` (`"catalogue"`), la fidélité du rappel vectoriel (`"fidelite"`) et la classe de la mesure (`"classe"`). |
| `2026-11-29-chrono-f3812527-contexte.txt` | SHA, hôte, rustc, features, familles sélectionnées, charge avant/après, classe. |
| `2026-11-29-parite-5bb19f98.log` | Passage de **parité** identifiant (arbre propre, SHA `5bb19f98`) : sortie des 14 tests, les trois rouges avec leur mesure exacte, et les sept lectures de la **sonde de cohérence CDC** (en mémoire vs après `drop` vs après `close()`). Sortie du script, codes couleur retirés, chemins et identifiant de poste remplacés par `<worktree>` / `<home>` / `<creneau>`. |

## Conditions de la mesure `f3812527`

- **SHA mesuré** : `f381252763e6d4ece9f339e9ce334f3791437352` (la série ne vaut que pour lui).
- **Hôte** : DGX aarch64, Linux 6.17, rustc 1.100.0 (identifiant de poste retiré).
- **Features** : `cdc,algos,hybrid-search`.
- **Charge 1 min** : 1,49 avant, 1,97 après.
- **Classe** : *exploratoire* — aucun seuil comparable défini, hôte non déclaré stable.
  Une série *comparable* exigerait même SHA, même hôte et passes alternées.
- **10 familles**, code de retour 0 ; `chrono` ne sélectionne **que** les familles
  indépendantes : les trois écarts moteur du passage de parité (reversals, ex æquo de
  surprise, fenêtre CDC après réouverture) sont **hors de cette série**.

## Reproduire

```bash
scripts/gql-formes-bench.sh parite   # parité + oracles, sans chrono
scripts/gql-formes-bench.sh chrono   # familles sélectionnées, écrit la classe en fin de fichier
```

Le script refuse de tourner sur un arbre sale : le SHA doit désigner ce qui a tourné.
`SEUIL_COMPARABLE` et `HOTE_STABLE` restent vides par défaut — sans eux, la mesure est
et restera *exploratoire*.

## Ce qui n'est pas mesuré ici

Mémoire (champ `"non mesuree"`), froid disque (le cache de pages de l'OS n'est pas vidé),
et toute comparaison entre hôtes ou entre SHA.
