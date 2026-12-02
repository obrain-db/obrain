# Composition native — point d'extension (audit 26/11)

## Primitive retenue
Le substrat simplicial stocke déjà : `SimplexView { kind, flags, members }` (hyperarête
typée, membres canonicalisés triés+dédup), `key_hash_members` (empreinte canonique),
incidence nœud→simplexes, tombstones, passes de compaction.

## Ce qui manque pour la composition
1. Relations typées ORIENTÉES entre membres (rôles) — le simplex est un ensemble,
   pas un graphe relationnel. → réutiliser les arêtes typées existantes (EdgeKind).
2. Référence entre connaissances (une composition référence un sous-simplexe AB)
   → nouvelle relation de composition (à versionner).
3. Identité structurelle ≠ empreinte : distinguer indexation par hash (rapide) de
   l'égalité structurelle effective (gère les collisions).

## Mapping cible
- AB  = un SimplexView (kind="structure", members={A,B}) + une arête typée orientée
       (A --calls--> B) pour la relation.
- ABC = un SimplexView (members={A,B,C}) + une RÉFÉRENCE vers AB (composition) +
       ses propres arêtes. L'identité d'ABC inclut la référence à AB.
- Contexte/état dynamique : séparé de la structure (projection ou propriétés).

## Premier test natif (à implémenter)
Stocker AB, ABC, ABD via les primitives substrate, les retrouver par incidence,
modifier un contexte sans contaminer l'autre, supprimer ABD en préservant AB,
réouvrir la base et reconstruire. Mesurer coût vs plat.

## Publication explicite : `complete` n'est pas `published`
Une connaissance composée porte un état de construction (`construction_state_of`) :
`pending` (construction non scellée), `complete` (marqueur LOGIQUE de construction),
`published` (le seul état que le rappel admet). `complete` n'a jamais été un accusé de
publication ; un nœud legacy sans marqueur reste du diagnostic.

- `construct` : un nœud `pending` lisible est une construction INTERROMPUE →
  `IncompleteConstruction` ; l'abandon reste une opération explicite
  (`abandon_incomplete`), jamais déduite d'une erreur de lecture.
- `resolve` : un descendant `pending` → `NotPublished` ; la racine `pending` reste
  résoluble (diagnostic).
- `publier(id)` (l'hôte écrit, `ObrainDB` seulement) : validations avant les phases
  (base persistante, états admis, définitions relues, résolution, aucune trame WAL perdue
  en attente) ; phase `complete` (marqueur réécrit, `fsync_wal`, `flush`) ; phase
  `published` (sceau posé, même contrôle, même persistance). Un nœud déjà `published` ne repasse
  pas par `complete` : les deux phases le laissent intact et ne concernent que les nœuds
  `complete` ou legacy (sans marqueur). La compensation d'un `NotDurable` peut en revanche
  réécrire son marqueur `published` à l'identique ; elle ne le rétrograde pas.
- `lire_publie(id)` : lecture PURE (aucun octet écrit, aucun `fsync`) ; exige le sceau
  `published` explicite sur la racine et chaque descendant, relit chaque définition.

### Ce que `publier` ne garantit pas
1. `NotDurable` : le chemin d'échec TENTE de rétablir les marqueurs antérieurs par des
   écritures ORDINAIRES (`set_node_property` / `remove_node_property`), au mieux : aucun `flush`
   final n'est garanti, et ces écritures peuvent elles-mêmes ajouter des trames au WAL. Ce n'est
   PAS un rollback durable : des effets partiels, des trames `complete` fraîches et des trames de
   compensation peuvent rester. Les refus de garde et de validation précèdent
   les phases : ils ne modifient ni les marqueurs ni la structure et ne déclenchent aucune
   compensation. Le garde `confirmer_wal()` peut toutefois poser puis `fsync` le WAL déjà
   tamponné avant de refuser un append sticky : aucune promesse de zéro E/S.
2. `CommitUncertain` : échec de la persistance APRÈS le `fsync` acquitté du sceau.
   Aucune compensation. En props v2 le sceau peut n'exister qu'en mmap (PropsZone) ;
   `fsync_wal` n'acquitte que le WAL, ce n'est pas un reçu par nœud. Un `Err` de
   `publier` n'implique donc PAS l'absence de commit : la publication peut exister ou non
   à la réouverture.
3. `open_read_only` est une vue `MAP_SHARED`, pas une vue immuable : les écritures d'un écrivain
   concurrent sur le même chemin peuvent devenir visibles sous le lecteur.
4. Un `Ok` de `publier` n'est pas un reçu lisible par le rappel ; `lire_publie` est une
   lecture conditionnelle sur une vue que l'hôte a déjà validée.
5. `relation_occurrence` n'est pas scellée : le sceau est posé sur les nœuds `structure`
   (racine et descendants `child`) ; les occurrences de relation sont contrôlées par
   `read_spec` mais ne portent pas de marqueur propre.
6. Aucun verrou ne couvre la publication dans son ensemble (les primitives sous-jacentes ont leurs
   verrous internes) : l'hôte sérialise ses publications.

### Contrat de l'hôte (rappel)
- Le rappel n'écrit jamais : il n'appelle que `lire_publie`, sur une poignée en lecture seule.
- Avant toute écriture sur le même chemin (`publier`, `flush`, réparation), l'hôte
  SUSPEND les rappels et DRAINE les lecteurs en cours.
- Après un `publier` `Ok` : rouvrir une NOUVELLE poignée en lecture seule, relire l'état
  et la définition (`lire_publie`), puis seulement promouvoir la vue.
- Après `NotDurable` ou `CommitUncertain` : rappel SUSPENDU jusqu'à réconciliation par
  relecture indépendante après réouverture ; aucune promotion ni condamnation automatique
  de la vue sur le seul `Result`. Une ancienne poignée `MAP_SHARED` du chemin écrit ne
  sert jamais de repli ; une ancienne vue ne peut continuer à servir que si son isolation
  indépendante (copie, snapshot, chemin isolé) est établie.

### Preuves et bornes
Tests d'admission A–I (`crates/obrain-engine/tests/composition_admission_native.rs`).
Les scénarios C, G et H (trame refusée, panne au sceau, échec après `fsync`) ne sont
exécutés qu'en props v1 (`OBRAIN_PROPS_V2=0`) ; D couvre le chemin nominal en v1 et v2.
Le comportement d'une panne au sceau en props v2 N'EST PAS mesuré.
