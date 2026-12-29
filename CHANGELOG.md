# Obrain Changelog

All notable changes to Obrain will be documented in this file.

This project was forked from [GrafeoDB/grafeo](https://github.com/GrafeoDB/grafeo) and rebranded as **Obrain** ([obrain.dev](https://obrain.dev)). The upstream Grafeo changelog is preserved in `CHANGELOG-grafeo.md` for historical reference.

## [0.0.1] — en préparation (branche de release, 2026-11)

### Vider le journal ne relit plus les degrés

- **Performance** : à chaque vidage complet, le CRC de chaque colonne de degrés touchée se refaisait
  sur toute la colonne : 52 Mo par type de relation sur une base de 6,5 millions de nœuds. Il se
  compose maintenant de celui de chaque mébioctet, et seuls ceux qui ont changé sont relus.

### Le passage que l'on se rappelle vient en premier

- **Changé** : `ObrainDB::text_search_words` départage deux nœuds qui ont autant de la question par la
  place de ses mots, avec BM25 : s'ils se suivent, et s'ils viennent tôt. Les 64 mieux placés sont
  relus pour cela. Sur 500 notes réelles parmi 36 000, cherchées par le début d'une phrase, la bonne
  est la première 90 fois sur 100 au lieu de 78, et 82 au lieu de 68 quand le dernier mot n'est pas
  fini. Une question prend 2 ms au lieu de 0,5.
- **Changé** : `InvertedIndex::search_words` devient `word_candidates`, dont `ranked` rend les
  meilleurs. `WordHit` dit la place des mots (`closeness`) et ce qui départage (`tie_break`).
- **Ajouté** : `Tokenizer::visit` montre les termes d'un texte sans les garder.

### Lire une entité entière coûte un tiers de moins

- **Performance** : `get_node` et `get_edge` dressaient quatre cartes par entité pour trier ses
  propriétés. Une liste suffit : un nœud de vingt propriétés se lit en 3,0 µs au lieu de 4,5, une
  relation de sept en 1,1 µs au lieu de 1,5.

### Un compte ne contredit plus le balayage de la même requête (#759)

- **Corrigé** : dans une transaction, `count(b)` disait aussi les nœuds validés par une autre session
  depuis le début, que `MATCH (b)` ne rendait pas. Le raccourci ne sert plus qu'à une requête qui lit
  le présent. Hors transaction, l'époque d'une requête se relève après son instant : relevée avant,
  une lecture sur 30 000 comptait un nœud de trop face à deux écrivains sans relâche.

### Une colonne presque vide ne coûte plus rien sur un Mac

- **Corrigé** : sur macOS, chaque lecture d'un nœud demandait au système où étaient les trous de
  chaque colonne, en rouvrant son fichier (0,1 ms à chaque fois), pour apprendre qu'il n'y en avait
  pas. Une base réelle de 6,5 millions de nœuds et 59 colonnes mettait 9 minutes à être relue. Les
  trous se relèvent maintenant une fois par colonne, avec un appel qui les dit vraiment
  (`F_LOG2PHYS_EXT`).
- **Disque** : APFS donne de la place à tout ce qui est entre deux pages écrites ; ces 59 colonnes
  prenaient 3,7 Go pour 0,3 Go d'entrées. Une colonne qui a pris plus de 32 Mio pendant qu'une base
  était ouverte rend ses zéros quand la base se ferme.

### Une requête voit un seul instant (#750)

- **Corrigé** : une requête qui ne fait que lire voit la base telle qu'elle était à son début. Si une
  autre session validait pendant ce temps, elle pouvait lire une partie de cette transaction et l'état
  d'avant du reste : avec deux écrivains sans relâche, 39 lectures sur 1 000 étaient fausses entre
  fils, 47 entre processus. Aucune maintenant, sur 70 000, en lecture seule aussi. Deux requêtes d'une
  même transaction peuvent encore différer.

### Chercher comme on écrit (#756)

- **Ajouté** : `ObrainDB::text_search_words`. Un nœud qui a tous les mots de la question passe devant
  celui qui en répète un, et chaque mot compte selon sa rareté. Le dernier mot peut être en train de
  s'écrire, une faute se rattrape, et `web socket` trouve `websocket`. Un filtre est interrogé par la
  recherche elle-même : il ne coûte aucun résultat. `text_search` classe toujours par BM25.
- **Changé** : un mot s'indexe sans sa casse ni ses accents, et un nom d'une seule pièce aussi par ses
  parties (`getNodeProperty` se trouve par `node`). Plus aucun mot n'est écarté : ceux de la liste
  anglaise sont aussi des noms, comme `this`. Un index gardé sur le disque est refait à sa première
  ouverture. `SimpleTokenizer` garde l'ancien découpage, pour `InvertedIndex::with_tokenizer`.
- **Performance** : l'index texte prend trois fois moins de mémoire : 68 Mo au lieu de 202 pour
  100 000 textes (258 Mo), avec plus de mots dedans.

### Mémoire, vitesse et concurrence sur une base réelle (#752, #753, #754)

Mesuré sur une base d'un million de nœuds à soixante-trois colonnes, faite comme celle du Project
Orchestrator : presque aucun nœud n'a de valeur dans plus d'une ou deux.

- **Performance** : lire un nœud n'interroge plus que les colonnes qui ont une valeur près de lui.
  `get_node` passe de 21 µs à 2,4 µs.
- **Performance** : deux fils qui lisent vont deux fois plus vite qu'un seul. Ils allaient au même
  rythme, ou deux fois moins vite sur les relations. Deux fils qui écrivent tiennent 0,9 fois le
  débit d'un seul, au lieu de 0,3.
- **Corrigé** : récrire une propriété ne fait plus grandir la base. Une unité pleine est récrite
  sans les valeurs que d'autres ont remplacées : 4,8 M de réécritures laissent `substrate.props.v2`
  à 571 Mo, contre 1,35 Go avant, et une écriture garde le même coût. Une base ouverte en écriture
  partagée grandit encore : un autre processus peut lire l'unité au même moment.
- **Corrigé** : sous Linux, une valeur isolée dans une colonne creuse prenait 2 Mio de disque et de
  mémoire. La base de mesure passe de 2,9 Go à 801 Mo, et la mémoire résidente après lecture de
  4,6 Go à 1,2 Go. Les colonnes pleines gardent les grandes pages.
- **Performance** : un checkpoint ne relit plus l'index entier de chaque colonne de valeurs longues.
- **Performance** : le journal des changements (`cdc`) garde ses fichiers ouverts. Il les ouvrait et
  les projetait à chaque événement, soit dix fois le temps de l'écriture racontée.
- **Changé** : les valeurs remplacées ne restent plus dans la chaîne d'un nœud.
  `resoudre_effet_historique` et la résolution des tentatives répondent alors `Indetermine`, comme
  leur documentation le prévoit pour une histoire compactée.

### Tué à n'importe quel pas de l'écriture, un processus ne laisse rien à moitié (#749)

Chaque écriture sur disque est maintenant un pas où un test tue le processus, l'un après l'autre.

- **Corrigé** : un lecteur ouvert après une coupure de courant, sur une base écrite à plusieurs,
  abandonnait à sa première lecture ce qu'il venait de rejouer. Ce que seul le WAL portait manquait.
- **Corrigé** : un écrivain partagé tué pendant un `ROLLBACK` pouvait laisser voir à un lecteur un
  nœud sans sa relation, ou une relation supprimée à côté de celle qui la remplaçait.
- **Corrigé** : une étiquette, une clé ou un type donnés par un processus tué aussitôt n'entraient
  jamais au WAL. Un lecteur déjà ouvert ne les voyait pas, et une coupure de courant avant le
  checkpoint suivant les perdait. Le premier qui s'en sert les journalise.
- **Corrigé** : une transaction validée par un processus tué avant de l'annoncer retenait ses
  entités : chaque écriture y rendait un conflit. Un lecteur neuf la disait ouverte, ou validée,
  selon ce qu'il lisait.
- **Corrigé** : un lecteur pouvait s'arrêter net (`SIGSEGV`) en défaisant la suppression d'un
  écrivain exclusif tué, ou servir une transaction à moitié défaite quand celui qui la défaisait
  était tué à son tour.

### Un écrivain exclusif tué ne laisse plus rien à moitié (#745)

- **Corrigé** : tué au milieu d'une transaction, ou d'une requête seule, un écrivain exclusif
  laissait supprimés les nœuds et les relations qu'il venait de supprimer, et changées les
  étiquettes. Ils reviennent à l'ouverture suivante, en lecture seule aussi. C'était déjà le cas des
  propriétés, et de tout en écriture partagée.
- **Corrigé** : après un écrivain partagé puis un écrivain exclusif tué, un lecteur s'arrêtait au
  milieu du WAL et cachait une partie de ce qui était validé.
- **Corrigé** : la colonne de degrés de tous les types confondus est contrôlée exactement, et refaite
  quand elle est fausse. Un écart d'un ou deux était toléré ; au-delà, elle n'était plus lue jusqu'à
  un `obrain repair-degrees`.
- **Performance** : une colonne de degrés absente ou fausse se refait seule, en un balayage
  parallèle, quand on la demande. Une seule qui manquait faisait refaire celles de tous les types :
  18,6 s sur 11,3 M relations, à la première requête qui suivait une écriture partagée.

### Des degrés faux ne restent plus dans une base écrite à plusieurs (#746)

- **Corrigé** : plusieurs écrivains partagés comptaient leurs relations dans les mêmes colonnes de
  degrés, l'un pouvait les remettre à zéro sous l'autre, et un écrivain tué ne comptait pas sa
  dernière relation. La base rouverte croyait la colonne, et un motif comme `(a)-[:R]->()` ou
  `NOT ()-[:R]->(b)` perdait ou gagnait des nœuds.
- **Modifié** : un écrivain partagé retire les colonnes de degrés du disque à sa première relation
  écrite, et compte les degrés en parcourant. L'ouverture suivante en écriture exclusive les refait.
- **Corrigé** : une colonne n'est crue que si elle compte exactement les relations de la base. Une
  base déjà abîmée se répare en s'ouvrant en écriture exclusive.

### Une étiquette se cherche dans son index quand d'autres processus écrivent (#742)

- **Performance** : chaque `MATCH (n:Etiquette)` relisait la zone entière des nœuds dès que la base
  était ouverte par `open_shared_write` ou `open_read_only`. L'index des étiquettes, jusque-là
  réservé à un écrivain seul, suit maintenant ce que les autres processus écrivent.
- **Retiré** : `DiagnosticIndexLabels::actif`, qui serait toujours vrai.

### Un écrivain tué en supprimant une relation n'en fait plus disparaître (#744)

- **Corrigé** : un écrivain partagé tué pendant qu'il supprimait une relation la laissait hors de la
  chaîne de son origine. Annoncée vivante, elle n'était plus trouvée depuis ce nœud, même après une
  réouverture. Qui défait la transaction la remet en place.
- **Corrigé** : le processus qui rétablissait une relation juste après s'être ouvert perdait les
  autres relations entrantes de son nœud d'arrivée, jusqu'à sa fermeture.
- **Corrigé** : une relation rétablie, par un `ROLLBACK` aussi, garde son poids, sa courbure et son
  empreinte d'engramme, remis à zéro jusque-là.
- Une base déjà abîmée se répare avec `SubstrateStore::repair_outgoing_chains`.

### Une grande base ne se relit plus pour commencer, traverser ou fermer (#741)

- **Performance** : `begin_transaction` comptait tous les nœuds et toutes les relations. À côté
  d'un autre écrivain, sur 6,3 M nœuds et 11,3 M relations, il y passait des secondes.
- **Performance** : la première traversée par type lisait la colonne de degrés de tous les types ;
  elle n'ouvre que celle qu'elle demande.
- **Performance** : un flush, une fermeture et un checkpoint recalculaient le CRC de tous les
  vecteurs. Une colonne où rien n'a été écrit n'est plus touchée, et celle qu'on écrit n'est plus
  relue : son en-tête dit que le CRC n'est pas tenu.
- **Modifié** : `CommitInfo::{nodes_written, edges_written}` comptent ce que la transaction crée,
  sans ce que les autres valident pendant ce temps.

### Autour d'un agrégat, le schéma sur disque, et un checkpoint qui en est un (#737, #738, #739)

- **Corrigé** : à côté d'un agrégat, une clé du groupe rendait NULL. `RETURN n.a, n.a + count(*)`
  en Cypher, `WITH n.a AS a, n.a + count(*) AS s` en Cypher et en GQL, et `length(p)` après un
  agrégat groupé par le chemin `p`.
- **Modifié** : ce qui n'est pas une clé du groupe y est refusé, comme dans Neo4j 5 :
  `RETURN n.a + count(*)` rendait NULL sans erreur.
- **Ajouté** : une sous-requête ou une compréhension de motif dans un agrégat, dans une clé, ou
  autour d'un agrégat : `RETURN size([(n)--(m) | m]) AS degre, count(*)`. En GQL, un agrégat dans
  une liste, une carte, une compréhension ou un `reduce`.
- **Corrigé** : graph types, schémas, types écrits dans un graph type et lien d'un graphe à son
  type se perdaient à la réouverture. `DROP GRAPH` oublie le lien. `SHOW … TYPES` rend toujours le
  même ordre.
- **Corrigé** : `wal_checkpoint()` ne faisait rien sur une base ; il vide le WAL, ou dit pourquoi
  il ne le peut pas.
- **Performance** : une transaction explicite qui n'a fait que lire n'écrit plus dans le WAL et
  n'attend plus le disque.

### Plusieurs processus qui écrivent la même base tiennent les mêmes promesses qu'un seul (#735)

Quatre processus écrivent au hasard, l'un meurt en plein trafic, un autre le remplace, le WAL est
vidé sans cesse. Chaque défaut ci-dessous y a été trouvé, mesuré, puis corrigé.

- **Corrigé** : `UNIQUE`, `NODE KEY` et `MERGE` ne valaient qu'à l'intérieur d'un processus. Avec
  quatre écrivains, 300 clés uniques donnaient 352 à 377 nœuds, et 200 `MERGE`, 206 à 355.
- **Corrigé** : une contrainte, un type ou une procédure déclarés par un processus restaient
  inconnus des autres jusqu'à leur réouverture. Une contrainte créée pendant que d'autres écrivent
  tient si elle est acceptée.
- **Corrigé** : un `kill -9` en plein trafic pouvait laisser aux autres processus des vues
  différentes de la même base, et des mises à jour validées perdues : le WAL se ré-ancrait sous les
  écrivains vivants. Écrire au WAL se fait maintenant chacun son tour. Un processus dont le fil
  principal est fini, mais où un autre écrit encore, n'est plus pris pour mort.
- **Corrigé** : deux relations créées en même temps depuis le même nœud, par deux processus : l'une
  devenait introuvable. Une relation créée pendant que son nœud est supprimé lui survivait.
- **Corrigé** : après un checkpoint fait par un autre processus, `DETACH DELETE` oubliait des
  relations, et un compte de relations restait faux. Le checkpoint pouvait aussi vider le WAL avant
  que ce qu'un autre venait de valider soit sur le disque.
- **Corrigé** : la position où le rejeu commence pouvait dater d'un WAL vidé depuis. La
  réouverture le croyait abîmé, en coupait la fin, et défaisait une transaction validée.
- **Corrigé** : `get_edge` rendait une relation du nœud 0 pour un emplacement réservé par un
  processus et jamais écrit, et `delete_edge` la supprimait en faussant le compte.
- **Corrigé** : tant que plusieurs processus écrivaient sans relâche, aucun checkpoint n'aboutissait
  et le WAL grossissait sans fin.
- **Corrigé** : `ALTER NODE TYPE` et `ALTER EDGE TYPE` se perdaient à la réouverture, même avec un
  seul processus.
- **Corrigé** : un lecteur paniquait à la première zone à rejouer quand elle dépasse la mémoire de
  la machine (Linux).
- **Modifié** : valider une transaction commencée avant une nouvelle contrainte rend un conflit.
  `CREATE CONSTRAINT` attend jusqu'à une seconde les transactions qui ont écrit, puis rend un
  conflit.
- **Modifié** : `open_shared_write` est refusé hors d'Unix, faute de pouvoir prouver la mort d'un
  processus.
- **Retiré** : `WalWriter::{publications_devancees, attentes_sur_pair_vivant,
  reprises_de_reservation, fin_de_chaine_connue, forcer_delai_tete_bloquee}` et
  `DELAI_TETE_BLOQUEE`, qui décrivaient la chaîne de réservations.

### Un index gardé sur disque se complète au lieu de se rebâtir (#731)

- **Performance** : une seule écriture, même sans rapport, faisait jeter l'index texte, et
  l'index vectoriel si la session n'y avait pas cherché ; un checkpoint, tous les 8 Mio de WAL,
  faisait jeter l'index de `CONTAINS`. La recherche suivante relisait toute la base. L'index gardé
  relit maintenant les seuls nœuds écrits depuis lui, même après un arrêt brutal. Première
  recherche d'une session qui suit une écriture : 6 000 → 16 ms sur 40 000 vecteurs de 768
  dimensions, 2 286 → 458 ms sur 60 000 textes de 100 mots, 16 → 0,8 ms pour `CONTAINS`.
- **Performance** : la fermeture ne réécrit plus un index que rien n'a changé (379 → 3 ms pour
  94 Mio). Un index texte se lit à la première recherche et non à l'ouverture (395 → 2 ms).
- **Corrigé** : en écriture partagée, l'index texte lu à l'ouverture ignorait ce qu'un autre
  processus écrivait avant la première recherche.
- **Corrigé** : une écriture faite par un autre fil pendant qu'un index vectoriel se lisait du
  disque n'y entrait pas.
- **Corrigé** : après `repermuter_par_hilbert`, qui change les identifiants, une recherche
  rendait d'autres nœuds jusqu'à la réouverture.
- **Corrigé** : `CALL obrain.hybrid_search` refusait l'index texte d'une base rouverte après une
  écriture, tant qu'un appel à `text_search` ne l'avait pas chargé.
- **Ajouté** : `SubstrateStore::noeuds_ecrits_depuis`, et le fichier `substrate.noeuds_ecrits`,
  8 octets par nœud écrit, 8 Mio au plus, tant que la base garde un index.
- **Retiré** : `SubstrateStore::ajouts_des_pairs`.

### `CONTAINS` trouve les textes de plus de 256 octets écrits après l'index

- **Corrigé** : un tel texte a sa propre colonne, et l'index de `CONTAINS`, `STARTS WITH` et
  `ENDS WITH` ne le voyait pas passer. Écrit après la construction de l'index, il manquait aux
  résultats, sans erreur, jusqu'à ce que l'index se rebâtisse.

### L'index de `CONTAINS` se bâtit à côté

- **Performance** : comme celui d'une recherche par égalité (#703), l'index de `CONTAINS`,
  `STARTS WITH` et `ENDS WITH` d'une grande base se bâtit sur un autre fil. La requête qui passait
  le seuil l'attendait : 56 s, sur 3,9 millions de nœuds et un disque lent. Les écritures ne
  l'attendent plus non plus.
- **Corrigé** : une écriture survenue pendant la construction faisait renoncer à l'index jusqu'à la
  fermeture. Il les prend maintenant, celles d'un autre processus comprises.
- **Corrigé** : une propriété de plus de 2 millions de textes était relue en entier à chaque
  recherche, pour renoncer à l'indexer.
- **Modifié** : `confier_les_index` et `batir_index_confie` prennent un `IndexConfie`.

### Les points s'écrivent aussi comme dans Neo4j

- **Ajouté** : `point({longitude: …, latitude: …})`, `point({x: …, y: …, srid: 4326})` et
  `point.distance(a, b)`, servis par l'index spatial comme `point(lon, lat)` et `distance`. Un
  point du plan ou à trois dimensions est refusé, en disant pourquoi.
- **Ajouté** : `p.longitude`, `p.latitude`, `p.x` et `p.y` sur un point. Ils rendaient NULL sur une
  variable, et une erreur sur une propriété.

### Suivre une relation coûte moins de la moitié

- **Performance** : un saut relisait chaque relation trois fois après l'avoir lue, pour son type,
  sa visibilité et celle du nœud d'arrivée, et retenait chacune pour repérer un cycle. Tout se
  décide maintenant au passage. Un saut compté passe de 282 à 111 ns par relation, deux sauts de
  449 à 192, un saut groupé et trié de 660 à 505 (420 000 relations, 2 cœurs).
- **Ajouté** : `GraphStore::relations_retenues` et `TypesDemandes`. Un magasin qui ne les
  redéfinit pas se comporte comme avant.

### Une base ne prend plus de disque pour ses zéros

- **Corrigé** : une colonne a une place par nœud, et peu de nœuds en remplissent la plupart. La
  création d'une colonne de degrés et la permutation de Hilbert y écrivaient des zéros, que le
  disque gardait : 5,3 Gio sur une base de 4 millions de nœuds et 80 types de relation, où les
  colonnes de degrés portaient 241 Mio utiles sur 2 461.
- **Modifié** : `retasser` rend cette place à une base qui en a déjà.

### `search_by_role` trouve des nœuds de même rôle (#296)

- **Modifié** : le rôle d'un nœud se lit dans ses degrés et ceux de son voisinage, à deux sauts,
  au lieu du noyau de chaleur à trois échelles. Sur un graphe de 3,8 millions de nœuds reliés,
  81 % des dix plus proches portent la même étiquette, contre 15 %. Le sens des relations et
  l'échelle du degré comptent : un centre de 8 feuilles n'a plus le rôle d'un centre de 200. Les
  distances ne se comparent pas à celles d'avant ; 0 reste « même rôle », sans bruit.
- **Performance** : sur ce même graphe, le premier appel passe de 51 s à 2,1 s, les suivants de
  0,37 s à 0,13 s.
- **Retiré** : le fichier `substrate.hks_cache`, effacé au premier appel.
- **Ajouté** : `obrain_substrate::roles`, et l'exemple `mesure_roles BASE`, qui juge les rôles par
  les étiquettes d'une base.

### Longues chaînes de filtres au-dessus d'un saut

- **Corrigé, moteur** : une chaîne de `has()` Gremlin posée après un saut se préparait en un
  temps qui croissait comme le cube de sa longueur. 1 000 `has()` : 6,5 s → 32 ms ; 2 000 :
  52 s → 0,11 s (machine à 2 cœurs). Les tests de #640 passent de 6 min à 2 s.

### Un import en lot tué garde ses vecteurs et ses textes longs (#714)

- **Corrigé** : `bulk_import_node_props` écrit vecteurs et valeurs de plus de 256 octets
  directement dans leurs colonnes, que la base ne déclarait qu'au checkpoint suivant. Le processus
  tué avant, les fichiers étaient pleins et toutes ces valeurs se lisaient absentes ; les
  ouvertures suivantes n'en disaient rien. La reprise relit maintenant dans chaque colonne écrite
  tout ce que son fichier porte. Une valeur de plus de 32 Mio, que le journal ne porte pas, survit
  de même au `kill -9`.
- **Ajouté** : pour une base déjà dans cet état, `SubstrateStore::colonnes_incompletes` et
  `completer_les_colonnes`, et l'exemple `completer_colonnes BASE [--ecrire]`
  (`docs/MIGRATION.md`). Une ouverture qui trouve une telle colonne l'écrit dans le journal
  d'événements.

### Deux processus ne perdent plus de mise à jour (#721)

- **Corrigé** : en écriture partagée, deux processus qui incrémentaient le même compteur en
  perdaient de 20 à 40 %, sans erreur. Une transaction tient maintenant chaque entité avant de
  l'écrire, face aux autres processus, et apprend s'ils l'ont validée depuis qu'elle lit : elle
  reçoit alors un conflit, comme entre deux sessions. Une requête seule se rejoue d'elle-même.
- **Ajouté** : la trame de journal `TxPairTient`, qu'un écrivain partagé écrit seul. Un binaire
  antérieur refuse ce journal en la nommant.
- **Modifié** : `GraphStoreMut::tenir_noeud`, `tenir_arete` et `position_des_pairs` remplacent
  `noeud_tenu_ailleurs` et `arete_tenue_ailleurs`.
- **Performance** : une microseconde de plus par entité modifiée, en écriture partagée seulement.

### Deux sessions concurrentes ne perdent plus de mise à jour (#720)

- **Corrigé** : une transaction qui commençait entre la validation d'une autre et le moment où ses
  écritures se voient lisait l'ancienne valeur, sans que leur conflit soit vu. Sur un compteur que
  quatre fils incrémentent, 2 à 4 % des incréments validés étaient perdus par des transactions
  explicites, un sur mille par des requêtes seules. Le conflit est maintenant rendu, et une requête
  seule se rejoue d'elle-même.

### Une recherche vectorielle trouve plus de vrais voisins, en moins de temps (#347)

- **Performance** : `vector_search` sur 60 000 vecteurs de 768 dimensions passe de 6,4 ms à 1,5,
  et la construction de l'index de 15 s à 8,5. Le temps était dans des sommes que le compilateur
  ne vectorisait pas, un décodage f16 refait à chaque candidat, et des vecteurs natifs copiés un
  par un, là où 200 lus dans la colonne donnent le même rappel.
- **Modifié** : les largeurs de la cascade suivent la taille de l'index au lieu de rester à
  4 000 et 400. Sur 127 000 plongements réels, le rappel@10 passe de 0,951 à 0,995, et celui des
  5 % de requêtes les moins bien servies de 0,70 à 1,00. `definir_largeurs` et `ef` les fixent
  toujours.
- **Corrigé** : les distances de `obrain_core::index::vector` lisaient au-delà du second vecteur
  quand il était plus court que le premier. Elles s'arrêtent à la partie commune.
- **Ajouté** : `SubstrateStore::visiter_vecteurs`, `SourceNative::visiter`,
  `LargeursCascade::pour`.

### L'écriture partagée refuse les arêtes vers une autre base (#716)

- **Corrigé** : une arête vers une autre base créée en écriture partagée se perdait au checkpoint
  d'un autre processus, et deux processus pouvaient donner le même numéro. Une base qui en porte
  était déjà refusée dans ce mode ; la création l'est maintenant aussi, avec un message qui le
  dit, de même que l'ouverture quand seul le journal en porte.
- **Corrigé** : leur fichier n'était pas synchronisé avant que le checkpoint tronque le journal.
  Une coupure de courant pouvait les perdre.
- **Performance** : il n'est plus réécrit à chaque flush, seulement quand elles changent.

### Un processus en retard ne retire plus les colonnes de ses pairs (#715)

- **Corrigé** : en écriture partagée, le processus qui publiait le dictionnaire n'y déclarait que
  les colonnes de vecteurs et de textes longs qu'il connaissait. Celles qu'un pair venait de créer
  en sortaient, et tout ce qu'elles portaient se lisait absent à la réouverture. Les colonnes déjà
  déclarées le restent.

### Une recherche par index ne montre que le validé (#712)

- **Corrigé** : `CALL obrain.hybrid_search`, `CALL db.index.vector.queryNodes`,
  `CALL obrain.cognitive.search` et les recherches spatiales répondaient d'après l'état courant.
  Un nœud qu'une autre transaction réécrivait ou supprimait disparaissait des résultats avant sa
  validation, et ce qu'elle écrivait y paraissait. Ils répondent maintenant comme `MATCH` : le
  validé, et ses propres écritures. L'API directe (`text_search`, `vector_search`…) lit toujours
  l'état courant, comme `store()`.
- **Ajouté** : `GraphStore::read_current`, `InvertedIndex::score`.

### Un index déjà chargé voit ce qu'un autre processus écrit (#708)

- **Corrigé** : en écriture partagée, ou depuis un lecteur, une recherche dans un index texte,
  vectoriel ou spatial ne trouvait que ce que son propre processus avait écrit depuis son
  ouverture. L'ancien texte d'un nœud restait trouvable, un nouveau ne l'était pas. Chaque
  recherche apprend d'abord ce que les autres ont validé : 50 µs après une écriture, 10 ms après
  2 000, rien quand personne d'autre n'écrit.
- **Ajouté** : `StoreMutationObserver::node_changed_by_peer` et `any_node_changed_by_peer`,
  `SubstrateStore::informer_les_index`, `InvertedIndex::insert_if_changed`,
  `SubstrateTieredIndex::mettre_a_jour`.
- **Performance** : réécrire un nœud avec le même texte ou le même vecteur ne le réindexe plus.

### Deux ouvertures d'une base publient sans se gêner (#709)

- **Corrigé** : les fichiers réécrits en entier (index de propriétés, catalogues, index texte)
  passaient par un temporaire dont le nom ne distinguait pas deux ouvertures. L'une tronquait le
  fichier que l'autre venait de projeter, et le processus mourait en `SIGBUS`. Chaque écriture a
  maintenant le sien ; ceux d'un processus tué partent à l'ouverture suivante.
- **Corrigé** : deux `CREATE INDEX`, `CREATE PROCEDURE` ou `CREATE CONSTRAINT` simultanés
  pouvaient se perdre l'un l'autre. Une déclaration se lit et se réécrit sous un verrou, d'un
  processus à l'autre aussi. Un catalogue illisible n'est plus réécrit.
- **Corrigé** : une fermeture ou un checkpoint échouait en `UnexpectedEof` quand un autre
  processus tronquait le WAL au même instant.

### Une base écrite à une page par nœud se retasse (#181)

- **Ajouté** : `obrain_substrate::retassage::retasser`, et l'exemple `retasser SOURCE DESTINATION`.
  Il recopie une base fermée, sa zone de propriétés au plus serré, et relit chaque nœud et chaque
  relation contre la source, qu'il ne modifie pas. Un million de nœuds à six propriétés :
  4 100 Mio de propriétés deviennent 558, en 13 s, et lire une propriété de tous passe de 2 s à
  0,5 s à froid.
- **Changé** : l'import en lot des nœuds range lui aussi sept nœuds courts par page. Il ne le
  faisait qu'avec `OBRAIN_PROPS_SLOTS_512=1`, alors que les écritures unitaires le font depuis
  #265. Le même million s'importe en 2,5 s au lieu de 4,7, dans 850 Mo au lieu de 4,3 Go. La
  valeur `0` retrouve une page par nœud.

### Un index que l'usage réclame se bâtit à côté (#703)

- **Performance** : la requête qui avait assez relu pour qu'un index vaille son prix le
  bâtissait elle-même. Sur une base de 3,9 millions de nœuds elle attendait 20 s, une fois par
  propriété. Un fil le bâtit maintenant à côté, à partir de 50 000 nœuds ; les requêtes balaient
  jusqu'à ce qu'il soit prêt. `close` arrête la construction en cours.

### `apoc.coll.toSet` et `apoc.coll.sort` (#704)

- **Ajouté** : les éléments distincts d'une liste, et une liste triée comme `ORDER BY`. Project
  Orchestrator les emploie, et recevait « fonction inconnue ».

### Une lecture ne relit pas un nœud qui revient (#189)

- **Performance** : une requête qui n'écrit pas garde, d'une ligne à l'autre, les propriétés et
  les types de relation qu'elle a lus. Des millions de chemins passent par quelques milliers de
  nœuds, et chaque ligne les relisait. Un million de chemins filtrés puis notés, à la forme des
  notes propagées de Project Orchestrator, passent de 3,7 s à 2,1 s.

### Un index vectoriel suit toutes les écritures (#697)

- **Corrigé, résultats faux** : `SET n:Doc` et `REMOVE n:Doc` n'atteignaient pas un index vectoriel
  de `:Doc`. L'annulation d'une transaction non plus : un nœud supprimé puis rendu ne se trouvait
  plus par `vector_search`.
- **Corrigé, résultats faux** : ce qui s'écrivait pendant la construction d'un index vectoriel
  était perdu. Une écriture n'attend pas la fin de la construction.
- **Performance** : `set_node_property` d'un vecteur indexé l'insérait deux fois. Sur des vecteurs
  de 384, une écriture passe de 360 à 180 µs.

### Un vecteur se remplace, se retire et s'annule comme une autre valeur (#696)

- **Corrigé, perte de données** : un vecteur d'une autre dimension que le premier de sa propriété
  était perdu sans erreur. Il se garde maintenant comme une valeur longue.
- **Corrigé, résultats faux** : `REMOVE n.v` et `SET n.v = null` rendaient un succès et le vecteur
  se relisait. Un nombre ou un texte écrit à sa place restait masqué.
- **Corrigé, résultats faux** : une transaction annulée laissait le vecteur qu'elle avait posé
  sur un nœud qui n'en avait pas.
- **Corrigé, résultats faux** : `WHERE n.v = $vecteur` ne rendait rien une fois un index de `v` bâti.
- **Changé** : un vecteur écrit tout à zéro est une valeur, il ne se lit plus absent. Ceux
  qu'une version antérieure a écrits restent absents.

### Un index de texte suit les écritures des requêtes (#685)

- **Corrigé, résultats faux** : `SET`, `CREATE`, `MERGE`, `REMOVE` et `DELETE` n'atteignaient pas
  un index de texte. Un texte neuf était introuvable, et l'ancien se trouvait toujours, jusqu'à la
  réouverture. L'annulation d'une transaction l'atteint aussi.
- **Corrigé, résultats faux** : ce qui s'écrivait pendant la construction d'un index de texte
  était perdu. Une écriture n'attend pas la fin de la construction.
- **Corrigé, résultats faux** : `REMOVE n.pos` laissait le nœud à son ancienne place dans
  l'index spatial.
- **Performance** : mettre à jour un document ne parcourt plus tout l'index.

### Une base sur disque garde sa configuration (#695)

- **Corrigé** : `ObrainDB::with_config` sur un chemin ne gardait que le chemin et le mode d'accès.
  Le délai des requêtes (`with_query_timeout`), la limite de mémoire, l'exécution factorisée et
  l'intervalle de ramassage étaient perdus sans un mot : aucune requête n'était limitée.

### Un index se bâtit quand il vaut son prix (#693)

- **Performance** : l'index d'une propriété se bâtissait à sa deuxième demande, en lisant toute
  la base, dans la requête. Chercher une alerte parmi quelques milliers prend 30 ms par
  balayage ; la deuxième recherche en attendait 20 s sur une base de 3,9 millions de nœuds. Il se
  bâtit maintenant quand ce qu'il a fait relire vaut deux fois la base, et l'index de
  sous-chaînes seize fois. Rien ne change jusqu'à 50 000 nœuds.
- **Performance** : une clé que la ligne donne (`MATCH (a) MATCH (b {id: a.b_id})`, `EXISTS { … }`,
  `UNWIND`) et qui n'a pas d'index se cherche dans une table de l'étiquette, dressée une fois par
  requête, au lieu de relire l'étiquette à chaque ligne.
- **Performance** : entre une valeur écrite que tout un projet partage et une clé que la ligne
  donne, la recherche prend la plus sélective. `EXISTS { MATCH (f:File {project_id: $p}) WHERE
  f.path = x.file_path }` relisait tous les fichiers du projet pour chaque `x` : 800 fichiers
  et 11 200 fonctions passent de 8,7 s à 57 ms.
- **Performance** : Cypher, Gremlin, GraphQL et SQL/PGQ retiennent d'une ligne à l'autre ce
  qu'une lecture peut retenir. Seul GQL le faisait.
- **Corrigé, résultats faux** : quand une clé cherchée par index ne s'évaluait pas (division par
  zéro, propriété d'un entier), la requête rendait zéro ligne au lieu de le dire.

### Une colonne de degrés fausse n'est plus lue (#691)

- **Corrigé, résultats faux** : quand la colonne des degrés tous types confondus ne disait pas
  le graphe, elle était reconnue fausse, puis lue quand même. Dans une base réelle elle
  n'avait qu'un emplacement : `out_degree` y rendait 0 partout. Les colonnes par type, qui
  sont vérifiées, répondent maintenant à sa place.
- **Performance** : le planificateur s'y fiait pour choisir d'où part un motif. Sur cette base
  il croisait 9 353 fichiers avec eux-mêmes.
- **Performance** : un nœud relié à tout ne se relit plus à chaque ligne qui y passe. Chercher
  le fichier d'une fonction appelée 41 218 fois lisait 41 218 relations à chacun des appels.
  Avec la correction du plan, les appels internes d'un projet de 132 554 fonctions sortent en
  2,9 s ; ils n'avaient pas fini après 170 s.
- **Performance** : le planificateur sait combien de relations d'un type arrivent à une
  étiquette. Il croyait qu'un trait est contenu par 157 fichiers, et partait du mauvais bout.
- **Corrigé** : une expansion qui lit beaucoup sans rien rendre s'arrête au délai demandé.
- **Corrigé** : `repair-degrees` comptait pour des relations du nœud 0 les emplacements
  réservés et jamais écrits.

### Compter pendant qu'un autre processus écrit (#689)

- **Corrigé, blocage** : en écriture partagée, `count(…)` pouvait ne jamais revenir si un
  autre processus écrivait au même instant, et retenir toutes les écritures du sien.
- **Corrigé, résultats faux** : `MATCH ()-[r:T]->() RETURN count(r)` pouvait compter les
  écritures d'une transaction qu'un autre processus n'avait pas validée.
- **Corrigé, résultats faux** : un compte demandé pendant qu'un autre fil recomptait après
  l'écriture d'un pair pouvait lire des compteurs à moitié refaits, zéro compris.

### Plus de 64 étiquettes de nœud (#594)

- **Nouveau** : une base porte jusqu'à 65 535 étiquettes et combinaisons d'étiquettes, au
  lieu de 64 étiquettes. Rien à déclarer : les 64 premières gardent leur bit, les suivantes
  se lisent, se filtrent, s'indexent et se contraignent de la même façon. Un nœud porte au
  plus 1 365 étiquettes au-delà des 64 premières de la base.
- **Format** : une base de 64 étiquettes ou moins s'écrit à l'octet près comme avant. À la
  65ᵉ, son dictionnaire passe en version 10 et son WAL peut porter les trames 0x66 et 0x67 :
  un binaire antérieur refuse alors de l'ouvrir.
- **Limite** : une passe simpliciale persistée ne se configure que sur les 64 premières
  étiquettes. Les autres sont refusées avec un message.

### Un nom long ou de trop ne se perd plus (#680)

- **Corrigé, perte de données** : une propriété dont la clé fait 64 octets ou plus, ou qui
  était la 8 192e de la base, se lisait pendant la session et valait `null` à la
  réouverture. Un type de relation dans le même cas arrêtait le processus. Une base porte
  maintenant 65 534 clés et 65 533 types, de 4 096 octets au plus.
- Au-delà, la requête est refusée avec un message, et n'écrit rien.
- **Corrigé, perte de données** : en écriture partagée, un processus qui se fermait pendant
  qu'un autre ouvrait la base pouvait faire effacer tout le WAL, ou donner à un nom la place
  d'un autre. Mesuré : 13 % des séries de vingt ouvertures simultanées.
- **Corrigé** : chaque type de relation tenait un fichier ouvert, chaque clé à vecteurs ou à
  longues valeurs un ou deux. Une base de 250 types épuisait la limite de macOS. Il en reste
  dix-sept, quel que soit leur nombre.
- **Performance** : ouvrir une petite base passe de 6,7 à 1,5 ms, et de 8,6 à 2,5 ms après
  un arrêt brutal. La table partagée des noms ne s'efface plus octet par octet.
- **Format** : `substrate.noms` change de forme et se refait seul à la première ouverture.
  Un processus d'une version antérieure qui tient la base ouverte en écriture partagée fait
  refuser cette ouverture. Un nom de plus de 255 octets fait passer `substrate.dict` en
  version 9, qu'un binaire antérieur refuse ; les autres bases gardent leur version.

### Un index persisté d'un autre état n'est plus servi (#684)

- **Corrigé, résultats faux** : après un checkpoint automatique puis un arrêt brutal, la
  base rouverte pouvait reprendre l'index texte ou vectoriel de la fermeture précédente :
  50 documents trouvés sur un mot disparu, aucun sur le nouveau.
- **Corrigé, résultats faux** : `search_by_role` pouvait rendre les rôles d'une autre base
  ouverte plus tôt dans le même processus, ne voyait pas les relations supprimées, et
  classait des nœuds supprimés ou jamais créés. Il n'écrit plus rien en lecture seule.
- **Corrigé** : une étiquette qui porte un `:` (`schema:Personne`) avait des index spatiaux
  que les écritures n'atteignaient pas, et partageait parfois un index avec un autre couple.
- **Performance** : les rôles ne se recalculent plus quand un nœud sans relation s'ajoute.
  Leurs valeurs ne dépendent plus des places réservées, donc elles changent une fois.
- **Format** : les index texte et vectoriels dont l'étiquette n'est pas en minuscules
  changent de nom de fichier (`Doc` et `doc` partageaient le leur sur macOS). Chacun est
  refait une fois, à sa première recherche, et l'ancien fichier retiré.

### Deux noms différents n'ont plus le même fichier (#681)

- **Corrigé, résultats faux puis arrêt du processus** : les types de relation `É` et `È`,
  ou `A B` et `A_B`, se partageaient un fichier de degrés. Un parcours rendait des lignes
  en moins, et rouvrir la base pouvait tuer le processus. Même cause pour les propriétés
  `x-y` et `x_y` sous `CONTAINS`.
- **Corrigé** : repermuter les nœuds d'une base juste ouverte doublait ses degrés par type.
- **Format** : un nom usuel (`HAS_FILE`, `qualified_name`) garde le nom de son fichier de
  degrés ; tout autre reçoit un haché du nom entier. Rien à faire : la base refait ces
  fichiers une fois, avec tous les index de sous-chaînes. Un binaire antérieur refait les
  siens.

### « Les k nœuds les plus reliés » rend le bon compte (#679)

- **Corrigé, résultats faux** : `OPTIONAL MATCH … WITH f, count(DISTINCT x) AS n RETURN …
  ORDER BY n DESC LIMIT k` comptait les relations, non les voisins distincts ; se trompait
  d'étiquette après un arrêt brutal ou un changement d'étiquette ; ignorait la longueur
  d'un chemin ; et rendait ses propres colonnes, sans l'ordre, les alias ni les expressions
  de `RETURN`.
- **Performance** : le raccourci sert désormais quelle que soit l'étiquette du voisin. Sur
  50 000 fichiers et 300 000 relations dont quelques-unes partent d'ailleurs, une branche
  étiquetée passe de 518 à 12 ms, deux branches de 2 515 à 23 ms.
- **Performance** : un second `OPTIONAL MATCH` part lui aussi des lignes, quand elles sont
  peu nombreuses. Dix nœuds, deux branches, sur le même graphe : de 406 à 0,5 ms.
- **API** : `TypedDegreeTopKOperator` et `TypedDegreeDirection` sont retirés
  d'`obrain-core`.

### Une coupure de courant ne perd plus ce qui a été validé (#674)

- **Corrigé, perte de données** : une propriété de 256 octets ou moins n'était pas dans le
  WAL. Après une coupure de courant, elle revenait à `null` ou à son ancienne valeur, sans
  erreur, si elle datait d'après le dernier checkpoint. Un `kill -9` n'était pas concerné.
- **Corrigé, perte de données** : une relation créée depuis le dernier checkpoint n'était
  plus atteinte depuis ses extrémités après une coupure.
- **Corrigé, perte de données** : après un arrêt brutal qui coupe la dernière trame du
  WAL, ce qui était écrit ensuite se posait derrière elle, et une seconde reprise s'y
  arrêtait. L'ouverture repart maintenant de la dernière trame entière. Des octets faux
  sont gardés à côté, dans `substrate.wal.abime`.
- **Corrigé** : en écriture partagée, une trame coupée par la mort de son écrivain cachait
  à la reprise tout ce que les autres avaient écrit après. Elle est sautée.
- **Corrigé** : la table partagée des noms, abîmée par une coupure, donnait deux noms au
  même identifiant ou faisait refuser l'ouverture. La reprise la refait.
- **Format** : trois trames neuves dans le WAL. Faites un checkpoint avec cette version
  avant de revenir à un binaire antérieur, qui refuse sinon d'ouvrir la base en le disant.

### Les contraintes tiennent aussi quand on modifie (#673)

- **Corrigé, contraintes ignorées** : sur un nœud ou une relation qui existait déjà,
  `SET` et `REMOVE` ne vérifiaient que l'unicité. `SET n.nom = null` passait sur un
  `NOT NULL` ou un `NODE KEY`, et `SET n.age = 'texte'` sur un `INT64`. L'instruction est
  maintenant refusée et ne laisse rien, `SET n:T` et `MERGE … ON MATCH SET` compris.
- L'état jugé est celui de la fin de l'instruction : `SET n:P, n.nom = 'b'` passe dans les
  deux ordres. Une entité déjà en défaut se modifie encore, tant que l'instruction ne
  touche pas la propriété en cause.
- **Corrigé** : une propriété déclarée `MAP` refusait toute map.

### Un fichier altéré rend une erreur, pas une panique

- **Corrigé, robustesse** : une longueur absurde dans une trame du WAL, une valeur, une
  colonne longue ou un fichier de relations externes faisait paniquer le lecteur
  (« capacity overflow »). Le CRC du WAL arrêtait déjà une corruption ordinaire ; les
  autres fichiers n'en ont pas. Une longueur est maintenant bornée avant d'être réservée.
- Le WAL est essayé avec des milliers d'octets altérés à chaque passage des tests.

### La documentation dit ce que fait le moteur

- **Documentation** : la recherche hybride en GQL, l'écriture partagée, la lecture seule
  et les bindings étaient décrits comme avant leurs dernières versions. Un test vérifie
  maintenant que les fichiers, les procédures et les crates cités existent, et que les
  deux README s'appuient sur les mêmes verrous.
- **Documentation** : le README dit ce qu'une coupure de courant peut encore perdre
  (#674), et `LIMITES` que `schema_crc32` n'est pas calculé.
- **Paquet navigateur** : la variante `complet` d'`obrain-web` n'active plus `temporal`,
  qui ne fonctionne pas sur le substrat.

### La première lecture entrante d'une base rouverte, treize fois plus vite

- **Performance, substrat** : retrouver par où commencer pour lire les relations
  entrantes relit toutes les relations, une fois par ouverture. Sur 4 millions de
  nœuds et 5,6 millions de relations, avec deux cœurs, cela passe de 1,8 s à 0,14 s.
  Se mesure par l'exemple `bench_tetes_entrantes`.

### Choisir un plan ne recompte plus la base (#664)

- **Corrigé, performance** : pendant qu'un autre processus écrivait, préparer une
  requête chez un écrivain partagé pouvait relire toute la base pour connaître le
  nombre de nœuds. Sur 300 000 nœuds, une recherche par clé passait par moments de
  0,02 à 4 ms, et davantage sur une base plus grande. Un plan se contente maintenant
  d'un ordre de grandeur, remis à jour au plus une fois par seconde.

### Une longue lecture sous un écrivain rapide reste juste (#664)

- **Corrigé, résultats faux** : une lecture plus longue que le temps entre deux
  écritures d'un autre processus se refaisait 32 fois en entier, puis rendait ce
  qu'elle avait vu, écritures non validées comprises. Elle ne relit maintenant que
  les entités touchées pendant qu'elle se faisait.
- **Corrigé, performance** : sous un écrivain d'un autre processus, un lecteur
  pouvait recompter toute la base 200 fois pour un seul `count(n)`.
- **Corrigé** : un index de texte ou de vecteurs ouvert pendant qu'un autre processus
  écrivait pouvait être gardé à la fermeture sans ces écritures.

### Le cache d'adjacence suit les écritures des autres processus (#292)

- **Corrigé** : après un checkpoint, le WAL pouvait revenir à une taille déjà vue, et
  un lecteur ou un écrivain partagé servait aux calculs de graphe (HKS, courbure,
  géodésiques) l'adjacence d'avant les écritures d'un autre. Le cache compte
  maintenant ces écritures, au lieu de comparer des tailles de fichier.

### Les valeurs de plus de 256 octets se partagent entre processus (#665)

- **Corrigé, perte de données** : deux écrivains partagés qui posaient une valeur de
  plus de 256 octets sous la même clé écrivaient au même endroit. Un nœud rendait
  alors le texte d'un autre, sans erreur. La place se réserve maintenant sur un mot
  commun de l'en-tête de la colonne.
- **Corrigé, perte de données** : la valeur longue ou le vecteur qu'un autre écrivain
  avait posé depuis le dernier checkpoint n'était pas synchronisé au disque avant que
  son WAL soit tronqué.
- **Corrigé** : un lecteur ou un écrivain partagé déjà ouvert rendait `null` pour une
  valeur longue ou un vecteur posé par un autre sous une clé neuve ou un nœud plus
  récent.
- **Corrigé** : `ObrainDB::get_node` et les autres accès directs ne voyaient ce qu'un
  autre processus avait écrit qu'après une requête.
- **Format** : inchangé. Le mot commun occupe huit octets jusque-là nuls. N'ouvrez pas
  en écriture partagée un binaire antérieur à côté de celui-ci : il l'ignore et
  écrase encore.

### Un écrivain partagé voit ce que les autres créent (#657)

- **Corrigé** : un écrivain partagé ouvert ne voyait pas les nœuds et relations
  qu'un autre créait et validait ensuite, ni leurs étiquettes, types et clés neufs.
  Un `MERGE` pouvait donc créer un doublon. Balayages, index d'égalité et de texte,
  relations entrantes et comptes les prennent maintenant, sans rouvrir.
- **Coût** : dès qu'un autre processus a changé une relation, un écrivain partagé
  compte les relations d'un nœud en les parcourant, comme le fait déjà un lecteur,
  au lieu de lire sa colonne de degrés. Un écrivain seul n'est pas concerné.

### Ce qu'un autre processus vient de poser n'est plus tenu pour absent (#664)

- **Corrigé, résultats faux** : quand un écrivain partagé agrandissait la zone de
  propriétés, un lecteur ou un pair déjà ouvert rendait `null` pour les propriétés
  de relations posées au-delà de ce qu'il en avait projeté. Sur 6 000 relations
  modifiées, `count(r.q)` rendait 16.
- **Corrigé, perte de données** : un checkpoint pouvait jeter le début d'une
  transaction qu'un autre écrivain ouvrait pendant lui. Il est maintenant différé.
- **Corrigé, performance** : sur une base écrite en partage, puis tronquée par un
  écrivain exclusif, chaque lecture d'un lecteur seul attendait 90 ms un registre que
  plus personne ne tenait. Venait de #648.

### Un processus ne lit que ce que les autres ont validé (#648)

- **Corrigé** : une poignée en lecture seule, ou un second écrivain partagé, lisait
  les propriétés, étiquettes et suppressions qu'une transaction ouverte dans un
  autre processus n'avait pas validées.
- **Change** : écrire une entité qu'une transaction d'un autre processus tient
  rend un conflit d'écriture, comme entre deux sessions. Avant, une écriture sur un
  nœud que l'autre supprimait était acquittée puis perdue.
- **Corrigé** : la transaction d'un écrivain partagé tué est défaite entière
  (propriétés, étiquettes, suppressions, créations) par le prochain écrivain. Elle
  ne bloque plus le checkpoint.
- **Corrigé, perte de données** : ouvrir un écrivain partagé pendant qu'un autre
  avait une transaction ouverte écartait les nœuds et relations qu'elle créait,
  même validés ensuite.
- **Corrigé, perte de données** : ouvrir un écrivain partagé pendant qu'un autre
  écrivait rejouait le WAL sous lui. Des relations validées disparaissaient. Sous
  un écrivain vivant, les zones sont à jour et rien n'est plus rejoué.
- **Corrigé** : les comptes d'un écrivain partagé (`count(n)`) restaient faux après
  les écritures d'un autre sur des entités connues des deux.
- **Corrigé** : un index bâti par un lecteur ne trouvait plus un nœud validé, ou
  rendu par un `ROLLBACK`, après sa construction.
- **Format** : quatre trames de WAL (0x5B à 0x5E), écrites par un écrivain partagé
  seulement. Checkpoint avant de revenir à un binaire antérieur, qui refuse
  sinon d'ouvrir en nommant la trame.
- **Coût** : en écriture partagée, un `SET` de 20 000 nœuds passe de 95 à 124 ms.
  Créations, écritures isolées et lectures : pas d'écart mesurable. Un écrivain
  exclusif n'est pas concerné.

### Une recherche de texte voit ce qui vient d'être écrit (#662)

- **Corrigé, substrat** : dans une base rouverte dont l'index de texte est
  persisté, `CONTAINS`, `STARTS WITH` et `ENDS WITH` ne trouvaient pas les
  nœuds écrits depuis l'ouverture, jusqu'à la fermeture du processus.
- **Corrigé, substrat** : des valeurs écrites dans le désordre des nœuds, ou
  cherchées par un terme en partie très commun, pouvaient échapper à l'index.
- **Corrigé, substrat** : après un checkpoint, un index de texte périmé pouvait
  passer pour presque à jour. Il est daté par un numéro qui ne recule plus. Un
  index persisté par une version antérieure est refait au besoin.

### Une recherche par clé ne ferme plus la base à l'écriture partagée (#660)

- **Corrigé, substrat** : une base v2 où l'on avait cherché un nœud par clé, puis
  écrit une propriété, refusait ensuite `open_shared_write` (« base héritée »). Les
  écritures faites sous un index remplissaient `substrate.props`, le fichier du
  régime d'avant v2, et gardaient chaque valeur une seconde fois en mémoire.
- Une base déjà dans cet état se rouvre sans rien faire : sa migration est marquée
  achevée, ce fichier est périmé et déjà ignoré par l'ouverture normale.

### Une relation se lit depuis son arrivée, base rouverte comprise (#655)

- **Corrigé, substrat** : `(b)<-[r]-(a)` perdait des relations vivantes une fois
  la base rouverte, après un `ROLLBACK` d'une suppression de relation, quand deux
  écrivains partagés avaient relié le même nœud, ou quand une synapse avait été
  créée après elles. Les données étaient intactes : une base dans cet état se
  relit entière, sans réparation.
- **Corrigé, substrat** : une synapse pouvait se lire comme une relation, dans ce
  sens seulement.
- **Corrigé, substrat** : un lecteur qui suit un écrivain tronquait les relations
  d'un nœud qui en a plus que la base n'en comptait à son ouverture.
- **Corrigé, substrat** : `rebuild_edge_chains` chaînait les emplacements réservés
  jamais écrits, et les synapses.

### Une session ne lit que ce que les autres ont validé (#532)

- **Corrigé** : `MATCH` rendait les propriétés, étiquettes, relations et
  suppressions qu'une transaction ouverte ailleurs n'avait pas validées, même
  si elle les annulait ensuite. Une session lit désormais ce que les autres ont
  validé, et ses propres écritures.
- **Change** : `MERGE`, une contrainte d'unicité, `DELETE` ou la création d'une
  relation qui rencontre une écriture en attente reçoit un conflit d'écriture.
  Hors transaction explicite, l'instruction est rejouée pendant une seconde au
  plus ; dans une transaction explicite, l'erreur remonte aussitôt.
- **Corrigé** : une valeur unique qu'une transaction ouverte libère reste prise
  tant qu'elle n'a pas validé. La reprendre laissait un doublon si l'autre
  annulait.
- **Corrigé** : sur un graphe nommé d'une base sur disque, deux `MERGE` ou deux
  créations soumises à une contrainte ne s'excluaient pas.
- **Corrigé, substrat** : un index bâti pendant qu'une suppression était en
  attente ne retrouvait plus le nœud après son annulation.
- **Inchangé** : ce n'est pas un instantané. Une transaction ouverte lit ce qui
  est validé après son début.
- **Coût** : +0,5 % d'instructions sur 117 lectures du Project Orchestrator. Une
  écriture en attente ne ralentit que les lectures de ce qu'elle touche. Une
  écriture en masse est plus lente : +40 % environ sur un `SET` de 20 000 nœuds
  en mémoire (62 → 90 ms), environ 1 µs de plus par instruction isolée.

### Lecture seule : un nœud validé pendant l'ouverture n'est plus perdu

- **Corrigé, substrat** : une poignée en lecture seule ouverte pendant qu'un
  écrivain partagé validait une transaction pouvait ne jamais servir les
  entités de cette transaction (1 à 2 % des ouvertures sous charge). Une
  réouverture les montrait. Plus rarement, elle servait un instant une entité
  que l'écrivain venait d'annuler. Défauts arrivés avec #599.

### Écriture partagée : une ouverture simultanée ne se bloque plus

- **Corrigé, substrat** : de deux écrivains partagés qui ouvraient une base en
  même temps, le second pouvait attendre jusqu'à la fermeture du premier. Le
  créateur du registre d'append (`substrate.wal.reg`) gardait son verrou.

### Vérification des étiquettes avant une écriture ou un import (#594)

- À la limite des 64 étiquettes, `SET n:A:B` et la création par `MERGE`
  pouvaient provoquer une panique. Ils renvoient une erreur si les noms
  demandés ne tiennent pas. Un `SET` sans cible ne demande aucune place.
- Un import natif contenant trop de noms échoue avant d'en inscrire un seul.
  Le calcul des places tient compte des bits non réutilisables et des
  réservations déjà faites par les autres écrivains.
- L'exemple `verifier_etiquettes` compare en lecture seule les noms demandés
  à ceux d'une base existante. Voir le [guide de migration](docs/MIGRATION.md).

### Longs motifs SPARQL, longues chaînes Gremlin (#640)

- **Corrigé, moteur** : leur préparation croissait comme le carré de leur
  longueur, ou pire. Un motif SPARQL de 400 triplets passe de 1,1 s à 0,14 s,
  2 000 `has()` Gremlin de 1,2 s à 0,3 s (base vide, machine à 2 cœurs).

### Lecture seule : une poignée ne sert que le validé (#599)

- **Corrigé, substrat** : ouverte pendant qu'un écrivain partagé vit, une
  poignée en lecture seule rendait les nœuds et les relations d'une transaction
  ouverte, y compris ceux qu'elle annulait ensuite.
- **Corrigé, substrat** : `node_count()`, `count(n)` et `MATCH` d'une même
  poignée donnent le même nombre. Le compte restait celui de l'ouverture.
- **Corrigé, substrat** : la poignée suit l'écrivain au-delà du bloc de 256
  emplacements réservé avant son ouverture, et apprend les étiquettes, types et
  clés créés depuis.
- **Inchangé** : une poignée ouverte sur une base dont l'écrivain est mort au
  milieu d'un `SET` garde les valeurs d'avant, et ne suit pas l'écrivain
  suivant. Pour lire l'état courant à coup sûr, rouvrir.
- **Coût** : une lecture unitaire d'une poignée en lecture seule coûte environ
  10 % de plus. Rien ne change pour un écrivain.
- **Limite** : les propriétés, étiquettes et suppressions qu'une transaction
  ouverte pose sur des entités déjà validées restent visibles (#648).

### L'import natif refuse les arêtes incomplètes

- `bulk_import` et `bulk_import_refs` perdaient les dernières arêtes si les
  colonnes source, destination et type étaient de longueurs différentes.
  Le moteur refuse désormais le lot avant toute écriture.
- Une arête qui désigne le nœud zéro ou un nœud absent du lot est rejetée
  avant l'inscription des noms. On peut corriger le lot et le rejouer sur
  la même base neuve.

### Une requête très longue se prépare vite (#635)

- **Corrigé, moteur** : la préparation croissait comme le cube de la longueur.
  Un motif de 300 sauts passe de 11 s à 0,6 s, 600 `OPTIONAL MATCH` de 12,5 s à
  0,5 s, 1 000 `LET` de 17 s à 0,3 s (base vide, machine à 2 cœurs).

### GQL : `LET` en tête, et sous-requête dans un `LET` (#636)

- **Corrigé, GQL** : `LET x = 1 RETURN x` était une erreur de syntaxe. `LET`
  peut ouvrir une requête, comme `FOR`.
- **Corrigé, GQL** : la valeur d'un `LET` peut être n'importe quel
  `EXISTS { … }`, `COUNT { … }` ou `VALUE { … }`.

### `labels`, `type`, `id` d'une entité calculée (#631)

- **Corrigé, Cypher et GQL** : `labels(startNode(r))`, `id(head(l))`,
  `type(relationships(p)[0])`, `properties(m.n)` valaient NULL, et
  `WHERE startNode(r):A` ne gardait aucune ligne, sans erreur. `id`,
  `elementId`, `labels`, `type`, `keys`, `properties` et `:Etiquette` lisent
  l'entité que leur argument calcule, quand le plan prouve que c'en est une.
- **Inchangé** : `startNode(r)` et `endNode(r)` rendent un identifiant (#180).

### Cypher : `CALL (x) { }`, `COLLECT { }`, sous-requêtes dans `SET` et `CREATE` (#588)

- **Ajouté, Cypher** : `CALL (x, y) { … }`, `CALL (*) { … }` et `CALL () { … }`.
  Une variable importée ainsi reste lisible après un `WITH` du corps, sauf un
  `WITH` qui agrège : il faut alors la nommer dedans.
- **Ajouté, Cypher** : `COLLECT { MATCH … RETURN x }`, partout où s'écrit une
  expression. Les NULL y restent, à la différence de `collect()`.
- **Corrigé, Cypher et GQL** : un `SET` accepte n'importe quel `EXISTS { … }` ou
  `COUNT { … }`, et plus seulement un saut nu. En Cypher, `CREATE` aussi : ses
  sous-requêtes sont calculées avant que la clause n'écrive.
- **Corrigé, Cypher et GQL** : `WITH {a: a} AS m WITH m.a AS q MATCH (q)-->(x)`
  était refusé. Un motif part d'un nœud ou d'une relation tirés d'une carte.
- **Changement visible, GQL** : `INSERT (a)-[r]->(b)`, sans type, est refusé,
  comme `CREATE` en Cypher. Il écrivait une relation de type vide.

### La propriété d'un nombre n'est plus celle d'un nœud (#568, suite)

- **Corrigé, moteur** : `a.ref.x`, où `a.ref` vaut 2, rendait la propriété `x`
  du nœud 2, sans erreur. De même `(1 + 1).x`, `a.l[0].x`, `head(a.l).x` et
  `m.k.x` pour une carte `m`. Un `SET` ou un `CREATE` écrivait cette valeur, un
  `WHERE` filtrait dessus. #568 l'avait corrigé pour une variable (`v.x`).
- **Changement visible** : lire la propriété d'un entier est une erreur, comme
  c'en était déjà une pour un texte (« accès à la propriété 'x' d'une valeur de
  type INT64 »).
- **Corrigé, GQL** : `startNode(r).id` et `endNode(r).id` rendaient une erreur
  interne quand un nœud et une relation portaient le même identifiant.

### SPARQL : décimaux exacts, `ASK` booléen, `VALUES` final (#592)

- **Changement visible** : `ASK` rend une ligne d'une colonne, `boolean`, vraie
  ou fausse. Il rendait une ligne ou aucune : un appelant qui comptait les
  lignes doit lire la valeur.
- **Corrigé** : un `xsd:decimal` se calcule exactement. `0.1 + 0.2 = 0.3` est
  vrai, `datatype(1 / 2)` est `xsd:decimal`. Un double reste un double.
- **Corrigé** : un double divisé par zéro vaut `INF`, `-INF` ou `NaN`. Un entier
  ou un décimal divisé par zéro reste une erreur.
- **Ajouté** : `VALUES` après le motif et ses modificateurs, pour les quatre
  formes de requête et les sous-requêtes. Avec un `GROUP BY`, il se joint aux
  groupes. `obrain_adapters::query::sparql::ast::SelectQuery` a un champ
  `values`.

### GQL : agrégats dans un `CASE`, `GROUP BY` sur un nom, listes de nœuds (#589)

- **Corrigé, moteur** : un agrégat écrit dans un `CASE` (`CASE WHEN count(*) > 1
  THEN … END`) rendait « fonction inconnue : count ». Une clé du groupe écrite
  dans le même calcul qu'un agrégat (`n.g || ':' || count(*)`) se lit dans sa
  colonne.
- **Corrigé, moteur** : `HAVING count(*) > $m` rendait « Parameters not yet
  supported in filters ». Le paramètre est posé dans la condition, et dans le
  second argument d'un agrégat.
- **Corrigé, moteur** : `RETURN n.g AS g, count(*) GROUP BY g`, la forme de la
  norme, rendait « Undefined variable 'g' ».
- **Corrigé, moteur** : `RETURN sum(e.w)` sur `-[e:T*1..2]->` rendait huit
  colonnes, dont celles, internes, du chemin. Il n'en rend qu'une.
- **Corrigé, moteur** : `[x IN l | x.id]`, où `l` vient de `collect(a)`, rendait
  « l'identifiant 1 désigne à la fois un nœud et une arête ». Le plan dit à
  l'évaluateur ce que sont les éléments de la liste, pour toutes les langues.
- **Changement visible** : un agrégat pris sur une relation de longueur variable,
  écrit à côté d'une clé de groupe ou d'un autre agrégat, ou dans un `WITH`, est
  refusé par une erreur qui dit d'écrire `reduce(…)`. `RETURN sum(e.w), count(*)`
  ne rendait que le compte et `WITH c, sum(e.w) AS s` rendait NULL, sans erreur ;
  `RETURN c.id, sum(e.w)` rendait une erreur interne. Un agrégat dans un `CASE`
  du `HAVING` n'est plus refusé.

### GQL : ce que le guide écrit se joue (#590)

- **Corrigé, analyseur** : aucune contrainte ne se déclarait par GQL
  (« Expected FOR after constraint name »), `FOR` étant un mot-clé.
  `CREATE CONSTRAINT [nom] FOR (p:Person) REQUIRE p.email IS UNIQUE` se lit,
  avec `IS NODE KEY`, `IS NOT NULL` et `EXISTS`, ainsi que la forme
  `ON (p.email) UNIQUE`. `IF NOT EXISTS` s'écrit avant ou après le nom.
- **Corrigé, analyseur** : `HAVING` se lit après `GROUP BY` et avant
  `ORDER BY`. Il n'était lu qu'en fin de requête.
- **Corrigé, moteur** : `HAVING count(p) > 100` rendait « fonction inconnue :
  count », et `HAVING p.dept <> 'a'` ne rendait aucune ligne. La condition lit un
  agrégat qu'elle écrit, une clé du groupe, ou le nom que le RETURN leur donne.
- **Corrigé, moteur** : sans agrégat dans le RETURN, `GROUP BY` et `HAVING`
  étaient ignorés sans erreur, et la requête rendait une ligne par ligne lue.
- **Changement visible** : `RETURN p.dept GROUP BY p.dept` rend une ligne par
  groupe. `RETURN * GROUP BY …` et `RETURN * HAVING …` sont refusés, ainsi qu'un
  agrégat écrit dans un `CASE` du `HAVING`.
- **Ajouté, analyseur** : `//` ouvre un commentaire de ligne (GB03).
- **Guide** : après les chemins et la matrice de conformité, le reste de
  `docs/gql` ne montre plus de forme refusée (types de relation, tranche de
  liste, `LET`, `WITH` en tête de requête, index, contraintes).

### Un nœud n'est égal à aucune valeur (#584)

- **Corrigé, moteur** : `MATCH (p:A) WHERE p = 1` rendait le nœud dont
  l'identifiant interne est 1. `p IN [1, 2]`, `p = $x`, la comparaison d'un nœud
  à une relation de même numéro, et les mêmes comparaisons quand le nœud sort
  d'une expression (`coalesce(a, b) = 1`, `head(l) = 1`, `carte.n = 1`,
  `1 IN [p]`) étaient touchées. Quand le plan prouve qu'un côté
  est un nœud ou une relation et que l'autre n'en est pas un, la comparaison vaut
  faux pour `=` et `IN`, vrai pour `<>`, NULL pour un ordre, et NULL dès qu'un
  des deux est NULL.
- **Changement visible** : comparer un nœud à son identifiant ne le retrouve
  plus. Écrire `id(p) = 1`, `id(p) IN $ids`.
- **Inchangé** : `startNode(r)` et `endNode(r)` rendent l'identifiant du nœud,
  un entier (#180). `startNode(r) = a` et `startNode(r) = 12` se jouent comme
  avant, sur les identifiants.
- **Coût** : aucune recherche n'est lancée pour une comparaison que son écriture
  suffit à classer (`p.id = $id`, deux nœuds d'un motif, `p.id = ligne.id` après
  `UNWIND $lignes AS ligne`).

### Une requête longue ne déborde plus la pile (#586)

- **Corrigé, moteur** : un `OR` de 600 termes, un `CREATE` de 500 paires ou un
  motif de 60 sauts demandaient plus que les 2 Mio de pile d'un fil de travail :
  le processus s'arrêtait, sans erreur à rattraper. À l'entrée d'une requête,
  son texte donne un majorant de ce que ses chaînes demandent ; si la pile qui
  reste est plus courte, la requête se joue sur une pile neuve, rendue à la fin.
  Sur un fil de 2 Mio passent maintenant un `OR` de 10 000 termes, 30 000
  additions, 1 000 `WITH`, 150 sauts, 3 000 étapes Gremlin, et la requête de
  l'issue. Les six langages sont couverts, par leurs treize points d'entrée.
- **Corrigé, moteur** : un plan très profond gardé en cache se libère lui aussi
  sur une pile à sa mesure, quand le cache est vidé, quand une requête courte
  l'en fait sortir, et quand la base se ferme.
- **Coût** : rien pour une requête de moins de 512 octets. Au-delà, une lecture
  de son texte. Une requête qui change de pile paie 13 µs.
- **Dépendance** : `stacker`, hors wasm32.
- **Reste** : au-delà de 256 Mio de pile (environ 30 000 maillons), une requête
  déborde comme avant. Sur wasm32, rien ne change. Une écriture qui s'empile sans
  crochets et que `tests/pile_longue_586.rs` ne joue pas n'est pas comptée. La
  planification d'un long motif reste plus que linéaire (14 s pour 300 sauts).

### Un long `CREATE` se planifie plus vite (#586)

- **Plus rapide, moteur** : la barrière qui sépare une écriture de la lecture
  qu'elle pourrait modifier recalculait, pour chaque opérateur d'écriture,
  l'empreinte de tout le plan sous lui. Elle est calculée une fois par plan. Un
  `CREATE` de 2 000 nœuds et 2 000 relations écrit d'un bloc passe de 2,07 s à
  0,83 s ; à 4 000, de 9,82 s à 3,39 s.

### Cypher : `CALL` et `LOAD CSV` gardent les variables d'avant (#587)

- **Corrigé, moteur** : `MATCH (a:A) CALL db.labels() YIELD label RETURN a.id,
  label` et `UNWIND [1, 2] AS i LOAD CSV FROM '…' AS row RETURN i, row` étaient
  refusées par « Undefined variable ». La procédure est jouée pour chaque ligne
  d'avant ; les lignes du fichier sont croisées avec elles.
- **Corrigé** : `LOAD CSV FROM 'file:///tmp/f.csv'` lit `/tmp/f.csv`. L'adresse
  était prise pour un nom de fichier.

### Cache de plans : une clé qui ne confond plus deux requêtes (#581)

- **Corrigé, moteur** : deux requêtes dont le texte ne diffère que par des
  blancs à l'intérieur d'un littéral (`'a b'` et `'a  b'`), ou par le retour à
  la ligne qui ferme un commentaire, partageaient un plan : la seconde rendait
  la réponse de la première, sans erreur. GQL, Cypher et SQL/PGQ étaient
  touchés. La clé du cache garde le texte tel qu'il est écrit, aux blancs des
  deux bouts près.
- **Changement visible** : deux écritures d'une même requête, qui ne diffèrent
  que par leurs blancs hors de tout littéral, ont chacune leur entrée de cache.
- **Plus rapide** : une requête à paramètres garde sa traduction dans ce cache.
  Son texte était analysé à chaque appel. Ses valeurs sont posées après, à
  chaque appel. Les compteurs `cache_hits`, `cache_misses` et `cache_size` de
  `metrics()` comptent maintenant ces requêtes.
- **Plus rapide** : relire l'entrée la plus récente du cache ne parcourt plus
  toutes ses entrées.

### Flux de commits durables inter-processus (prototype, lecture seule)

- **Ajouté, substrat** : `obrain_substrate::flux_commits` (`FluxCommits`,
  `AbonneDurable`). Un processus qui n'écrit pas lit, dans l'ordre, les
  `TxCommit` du WAL partagé qui sont durables (`fsync` du lecteur avant toute
  publication). Curseur en LSN (jamais en octets, qui repartent à 0 à chaque
  checkpoint) avec empreinte de trame ; livraison au moins une fois, identité =
  LSN du `TxCommit`. La lecture ne saute ni trou ni queue incomplète. Un
  historique tronqué par un checkpoint rend `Lecture::Resync`, jamais un saut.
- Le chemin d'écriture, le format du WAL et le `MutationBus` local ne changent pas.
- **Non établi** : seuls les `TxCommit` sont des événements (pas les écritures
  hors transaction) ; chaque lecture relit le segment retenu ; un trou
  permanent bloque le flux ; tout checkpoint impose une `Resync` aux abonnés
  (pas de rétention) ; blobs et vecteurs multi-écrivain non qualifiés ici.

### Propriétés : une seule règle de lecture, et une écriture qui domine ce qu'elle recouvre (#500)

- **Corrigé, substrat** : une écriture ordinaire de propriété (valeur ou
  effacement, nœud ou arête) observe la plus haute estampille de la chaîne
  avant de signer. Sans cela, si l'estampille recouverte devançait l'horloge
  locale (second écrivain dans la même milliseconde, mur reculé entre deux
  sessions, base copiée vers une machine en retard), l'écriture était
  acquittée puis masquée : `get_node_property` rendait l'ancienne valeur.
- **Corrigé, substrat** : `get_node` et `get_node_property` appliquent la même
  règle. Estampillée avant non estampillée, plus haute estampille, puis ordre
  de chaîne à égalité.
- **Changement visible sur une base écrite avant les estampilles** : une clé
  réécrite, ou effacée, après le débordement de sa page se lit maintenant dans
  la page de tête. La lecture ponctuelle rendait la valeur précédente.
- **Changement visible** : l'écriture qui devrait recouvrir une estampille
  indominable (au bout de la plage représentable, donc corrompue ou forgée) est
  refusée et comptée, au lieu de passer masquée.
- Coût mesuré : +14 % sur la première écriture d'une session sur une chaîne
  existante (une relecture de la chaîne), rien de mesurable ensuite. En
  écriture partagée la chaîne est relue à chaque écriture.

### GQL : un chemin créé après une autre clause garde sa forme (#526)

- **Corrigé, GQL** : `MATCH (a) CREATE (a)-[:S]->(b)-[:T]->(c)` créait `(a)-[:T]->(c)` :
  toutes les relations partaient du premier nœud, sans erreur. Chacune part maintenant de
  l'arrivée de la précédente. `INSERT`, `WITH … CREATE` et `FOREACH (… | CREATE …)`
  avaient le même défaut ; un `CREATE` en tête de requête, non.
- **Corrigé, GQL** : `MATCH (a) CREATE (a)<-[:S]-(:V)` était refusé (« Undefined
  variable »).
- Une base déjà remplie par cette forme garde ses mauvaises relations.

### Reprise après une écriture interrompue de l'incidence des simplexes

Le rejeu reconstruit les liens entre nœuds et simplexes si le CRC d'une
page de cet index est invalide. Il vérifie d'abord les simplexes vivants,
y compris ceux d'avant le checkpoint. Une interruption de la reconstruction
laisse un témoin dans l'en-tête des postings jusqu'à la reprise suivante.
Les contrôles d'intégrité du WAL restent inchangés.

Une ouverture en lecture seule répare sa copie privée. Pour réparer le disque,
il faut une ouverture exclusive. Si les données nécessaires sont incohérentes
ou si la réparation échoue, l'ouverture renvoie `ReconstructionIncidence`.

### Incidence des simplexes : un bloc chaîné n'est plus détaché (#627)

- **Corrigé, substrat** : un arrêt brutal pouvait tomber après l'écriture d'un
  posting dans un bloc neuf, et avant celle du répertoire. Le rejeu retrouvait
  le posting et ne touchait à rien ; l'écriture suivante pour ce nœud écrasait
  le lien vers ce bloc, et le simplexe n'était plus trouvé par ce membre, sans
  erreur. Une écriture suit maintenant les liens jusqu'à la vraie queue de la
  chaîne, et y écrit : le répertoire se remet d'accord à cette écriture.
- **Changement visible** : un lien qui ne mène pas à un bloc alloué de la
  chaîne (hors de ce qui est alloué, de travers, ou en boucle) est refusé par
  une erreur, au lieu d'être écrasé.

### Import en lot des nœuds : carriers packés sur activation explicite (#181)

- **Ajouté, substrat** : avec `OBRAIN_PROPS_SLOTS_512=1`, `bulk_import_node_props`
  range les nœuds dont les propriétés tiennent en 488 o dans des carriers de
  4 Kio partagés par 7 nœuds, construits en lot, sans trame WAL par propriété.
  Les nœuds plus gros restent en pages de 4 Kio.
- Variable absente ou `0` : l'import en lot garde sa disposition actuelle.
  Les écritures unitaires et l'import des arêtes ne changent pas.
- Ni gain de place mesuré sur une base réelle, ni tenue après panne d'un
  carrier ne sont établis par ce changement.

### `OPTIONAL MATCH` : une valeur portée à travers la jointure ne ressort plus NULL

- **Corrigé, moteur** : après un `OPTIONAL MATCH`, un agrégat porté par un `WITH`
  (`WITH a, count(*) AS c`), la longueur d'un chemin nommé (`length(p)`, que le
  chemin soit lié avant la clause ou par elle) et toute expression sur une
  propriété de relation (`r.c * 2`, y compris dans un `WHERE`) rendaient NULL.
  Cypher et GQL.
- **Cause 1, `obrain-core`** : `ValueVector::push_int64`, `push_bool`,
  `push_float64` et `push_string` ignoraient la valeur quand le vecteur n'avait
  pas exactement ce stockage. La copie typée de la jointure poussait donc un
  entier dans une colonne déclarée `Any`… qui restait vide. Ces quatre pushs
  passent maintenant par `push_value` dans ce cas.
- **Cause 2, planificateur** : la jointure externe déclarait toutes ses colonnes
  `Any` ; un identifiant d'arête y devenait un entier générique, lu ensuite comme
  un identifiant de nœud (la cause de #184, corrigée alors pour `EXISTS` seul).
  Elle garde le type `Edge` de ses colonnes d'arête.
- Non couvert ici : une expression sur une propriété de relation rend encore NULL
  après `ORDER BY`, `DISTINCT`, `UNWIND`, `CALL { … }`, un produit cartésien, un
  agrégat groupé par la relation et un `EXISTS` à extrémité liée (mesuré).

### Composition native : publication explicite (`complete` ≠ publié)

- **Ajouté** : `Composition::publier(id)` (l'hôte écrit ; `ObrainDB` seulement) et
  `Composition::lire_publie(id)` (lecture pure : aucun octet, aucun `fsync`). Trois
  nouvelles variantes de `ResolveError`, avec nom stable : `NotPublished(NodeId)`,
  `NotDurable(String)`, `CommitUncertain(String)` (la table des noms stables en compte 23).
- **Changement visible** : `construct` refuse un nœud `pending` lisible
  (`IncompleteConstruction`) au lieu de le réutiliser ; `resolve` refuse un descendant
  `pending` (`NotPublished`). Un nœud legacy sans marqueur reste réutilisable ;
  `lire_publie` ne l'admet pas (diagnostic seulement).
- **Pourquoi** : `complete` était un marqueur logique de construction, lu comme un accusé
  de publication. Un append WAL de propriété refusé laissait `complete` lisible en mémoire
  sans trame ; après `flush` puis réouverture l'état revenait à `pending`.
- **Ne garantit pas** : les refus en amont (garde, validation) ne modifient ni les marqueurs ni la
  structure et ne compensent rien (le garde peut néanmoins `fsync` le WAL déjà tamponné) ;
  un `NotDurable` survenu après le début des phases tente de rétablir les marqueurs par des
  écritures ordinaires (au mieux, sans `flush` final garanti) qui peuvent ajouter des trames
  WAL — ce n'est pas un rollback durable.
  `CommitUncertain` (échec après le `fsync` du sceau) signifie « peut-être durable » : en
  props v2 le sceau peut n'exister qu'en mmap, et un `Err` n'implique pas l'absence de
  commit. `open_read_only` est une vue `MAP_SHARED`, pas une vue immuable : les écritures d'un pair
  peuvent y devenir visibles (suspendre les
  rappels et drainer les lecteurs avant toute écriture sur le même chemin).
  `relation_occurrence` n'est pas scellée ; aucun verrou ne couvre la publication, l'hôte la
  sérialise.
- **Mesuré** : 9 suites natives de composition, 40 tests, sortie 0 sur `4b90ab74`
  (`--features algos`, requis par `composition_gql`). Les scénarios C, G, H ne sont
  exécutés qu'en props v1 ; le comportement d'une panne au sceau en props v2 n'est pas
  mesuré. Contrat de l'hôte : `DESIGN-composition.md`, « Publication explicite ».

### `OPTIONAL MATCH` part de la variable déjà liée (#189)

- **Changé, planificateur** : quand une variable de nœud du motif optionnel est
  déjà liée, le motif s'étend depuis elle, une fois par ligne de gauche, au lieu
  d'être énuméré sur tout le graphe puis joint par hachage. Mesuré sur un graphe
  synthétique, résultat inchangé : `MATCH (f:Function {name: …}) OPTIONAL MATCH
  (caller:Function)-[:CALLS]->(f)` passe de 10 → 45 → 225 ms à 0,1 ms, à 2 000,
  8 000 et 32 000 fichiers.
- Le motif part de n'importe lequel de ses nœuds liés, celui d'où il lit le moins,
  chemin nommé compris.
- Le plan corrélé est pris quand la gauche a peu de lignes : partie d'un scan fixé
  par une égalité (`MATCH (f {name: $x}) … OPTIONAL MATCH …`), ou peu nombreuses
  d'après les compteurs. La jointure reste quand le motif part d'un autre nœud
  fixé, d'où il lit moins.
- `OBRAIN_OPTIONAL_CORRELE=0` coupe la réécriture, `=1` la force dès que la forme
  le permet ; `OBRAIN_DEBUG_OPTIONNEL=1` imprime le choix et la raison d'un refus.
- Sous `PROFILE`, la jointure par hachage reste en place pour l'instant.
- Non mesuré sur une base réelle. La sémantique d'un `WHERE` d'`OPTIONAL MATCH`
  ne change pas.

### Un motif part du nœud d'où il lit le moins (#189)

- **Corrigé, réponses fausses par identifiant** (Cypher et GQL) :
  - `MATCH (n:B) WHERE id(n) = 1` rendait le nœud 1 sans regarder son étiquette, et
    `DELETE n` l'effaçait. `id(n) IN [1, 2]` de même.
  - `WHERE id(n) < 1000 AND n.age > 30` rendait tout l'intervalle : ni l'âge ni
    l'étiquette n'étaient lus. De plusieurs bornes, la dernière écrite l'emportait.
  - `id(n) = 3 AND id(n) = 2` rendait un nœud, `id(n) IN [4, 4]` le même deux fois, et
    `id(n) = 4294967300` le nœud 4.
  - Un nœud créé par une transaction encore ouverte ailleurs se lisait par son
    identifiant.
- **Corrigé** : `(a)-[:R*1..1]->(b)-[:T]->(c)` ne rendait aucune ligne. Un chemin d'une
  seule relation, à côté d'une autre relation, était toujours écarté.
- **Corrigé** : dans `MATCH (a)-[*1..2]->(b)-[*1..2]->(c)`, les deux parties pouvaient passer
  par la même relation. Une clause `MATCH` ne reprend jamais une relation ; seules les
  relations simples étaient vérifiées. `MATCH REPEATABLE ELEMENTS` (GQL) le permet toujours.
- **Corrigé, Cypher** : la variable de `-[r*1..1]->` est une liste, comme celle de
  `-[r*1..2]->` : `size(r)` rendait NULL, et `UNWIND r` aucune ligne.
- **Corrigé, Cypher** : `[x IN r | x.w]`, pour un `r` de longueur variable, et
  `[t IN a + b WHERE t.etat = 'fait']`, pour deux listes de nœuds, échouaient dès qu'un
  nœud et une relation avaient le même identifiant.
- **Corrigé** : `EXISTS { MATCH (x {k: o.k})-->(o) }` était toujours faux.
- **Corrigé** : `MATCH (o)-[r]->(x) WITH o, r MATCH (o)-[:ABSENT]->(y)-->(z)` échouait
  (« Expected node ID in source column »).
- **Corrigé** : `MATCH (a)-->(b) MATCH (c {k: 1})-->(b) RETURN *` rendait `b` deux fois.
- **Corrigé, substrat** : un identifiant réservé qu'aucun nœud n'a pris passait pour un
  nœud vivant (`is_node_visible_at_epoch`, `get_node_at_epoch`).
- **Changé, planificateur** : un motif partait du premier nœud écrit. Il part de celui
  d'où il lit le moins, parmi ceux que la requête désigne : par un identifiant, par une
  propriété indexée, ou par la ligne d'avant. Leur degré se lit en temps constant ; celui
  des autres s'estime d'après les comptes par type et par étiquette. C'est vrai dans
  `MATCH`, `OPTIONAL MATCH`, `EXISTS`, `COUNT` et `CALL`, à longueur variable aussi. Un
  chemin nommé et une liste de relations gardent l'ordre écrit.
- **Changé** : les chemins séparés par des virgules forment un seul motif. Un nœud relié à
  tout se traverse en dernier, depuis ses deux côtés ; le rejoindre se lit depuis l'autre
  bout.
- **Changé** : l'étiquette d'un nœud se lit où que la requête la dise, dans le `WHERE` ou
  dans la clause d'avant : `MATCH (c:Chat) WHERE NOT EXISTS { (c)-[:VIENT_DE]->() }` lisait
  tous les nœuds du graphe. Un index ne sert que s'il désigne moins de nœuds qu'elle n'en
  porte.
- **Changé** : une sous-requête qui ne fait que lire ne se rejoue pas pour deux lignes de
  suite qui lui donnent les mêmes valeurs.
- **Changé** : une liste donnée en paramètre sert l'index (`f.path IN $chemins`,
  `id(n) IN $ids`) ; tous les nœuds étaient lus.
- **Changé** : `WHERE id(n) = $id` choisit le départ même si l'arrivée porte une
  étiquette, et `f.id = $id AND EXISTS { (f)-->() }` choisit `f` avant la sous-requête.
- **Changé** : dans `MATCH (a:L {k: 1}), (b:L {k: 2})` sans index, les `b` se filtrent une
  fois, avant le produit. Le garde du produit cartésien comptait toute l'étiquette et
  refusait à tort une requête qui rend une ligne (#482).
- Mesuré, meilleur de deux passages de chaque version : 510 lectures de Project
  Orchestrator, sur un graphe synthétique de 72 288 nœuds et 548 575 relations, passent de
  35,3 s à 6,0 s au total. 123 sont au moins deux fois plus rapides, 72 dix fois.
- Ce qui est plus lent, meilleur de trois passages sur des graphes de 60 et de 1 000
  fichiers : 17 et 16 lectures ponctuelles, d'au moins 15 % et 20 µs. Elles le sont de 15 à
  39 %, restent sous 0,54 ms et perdent au plus 0,135 ms : choisir leur départ pèse à la
  planification.
- **Plus rapide, `MERGE`** (#585) : `MERGE` d'un nœud demande l'index de sa propriété,
  comme le fait `MATCH`. Une étiquette qu'il était seul à écrire n'en avait jamais : chaque
  ligne relisait tous ses nœuds. `UNWIND range(1, N) AS i MERGE (:K {id: i})`, base en
  mémoire : 0,8 s puis 3,2 s, 17 s et 62 s pour 1 000, 2 000, 4 000 et 8 000 lignes ;
  12, 24, 49 et 101 ms maintenant. La recherche est celle d'une contrainte d'unicité :
  bornée à l'étiquette, et par la propriété qui désigne le moins de nœuds.
- **Plus rapide, lectures** : une requête qui n'écrit rien ne passe plus par l'analyse
  qui ordonne lectures et écritures (11 % des instructions d'une lecture ponctuelle), et
  trois interrupteurs de l'environnement (`OBRAIN_VERDICTS_TEXTE`, `OBRAIN_FILTRE_TRACE`,
  `OBRAIN_DISABLE_TYPED_DEGREE_PREFILTER`) sont lus une fois par processus, et non à
  chaque filtre construit et à chaque ligne de départ d'un parcours.
- **Plus rapide, `WHERE n:A OR n:B`** : une disjonction d'étiquettes sur un même nœud lit
  ce nœud une fois par ligne, et non une fois par étiquette (la table de vérité à trois
  valeurs évalue ses deux côtés, sans court-circuit). Sur une lecture de Project
  Orchestrator qui filtre 12 000 lignes sur trois étiquettes (`compute_coupling_matrix`),
  le filtre passe de 3,6 à 1,0 ms. `OBRAIN_ETIQUETTES_GROUPEES=0` garde l'évaluation
  étiquette par étiquette.
- **Plus rapide, agrégats** : des lignes qui se suivent et portent la même clé de groupe ne
  passent plus par la table des groupes. Une liste portée par un `WITH`
  (`WITH notes, collect(…)`) était hachée et comparée en entier à chaque ligne. Sur la même
  lecture, l'agrégat passe de 11,3 à 1,5 ms, et la lecture entière de 35,9 à 20,4 ms.
- **Changement visible** : ces trois interrupteurs ne se changent plus en cours de
  processus.
- **Changement visible** : les colonnes de `RETURN *` ne suivent plus le plan.
  `MATCH (a)-[r]->(b {k: 1}) RETURN *` rend `a r b`, et non `b r a`. Sans `ORDER BY`,
  l'ordre des lignes peut changer.
- **Changement visible** : `EXPLAIN` montre le départ que le plan prendra, et l'accès
  choisi entre l'index et l'étiquette.
- `OBRAIN_DEPART=0` garde le départ écrit. `OBRAIN_DEBUG_FLIP` disparaît.
- Encore linéaires : un préfixe (`STARTS WITH`) à l'autre bout du motif, et une liste
  calculée par la requête (`n.id IN collect(…)`).

### Ce qu'une sous-requête rend à la requête qui la porte (#582, #583)

- **Corrigé, Cypher et GQL** : un nœud ou une relation rendus par
  `CALL { … RETURN x }` restent un nœud et une relation pour la clause qui
  suit. Ils devenaient la carte de leurs propriétés : `MATCH (x)<-[:R]-(y)`
  échouait (« Expected node ID in source column »), `SET x.p = 1` et `DELETE r`
  aussi, `MATCH (y)-[:R]->(x)` était refusé (« Variable 'x' is not a node »).
  Sans erreur, `OPTIONAL MATCH (x)…` ne trouvait rien, `type(r)` valait NULL et
  `MATCH (s)-[r]->(t)` ne rendait aucune ligne.
- **Corrigé, Cypher et GQL** : une compréhension de motif garde un élément par
  motif trouvé, NULL compris. `[(a)-[:R]->(b) | b.id]` perdait les voisins sans
  `id`, et `WHERE size([(a)-[:R]->(b) | b.id]) = 2` ne rendait pas le nœud.
- **Changement visible** : `CALL { … RETURN x } RETURN x.p` lisait la carte du
  nœud tel qu'il était au moment du `CALL` ; il lit le nœud, donc ce qu'une
  écriture placée entre les deux y a changé.
- Le résultat d'une requête ne change pas : `RETURN x` rend toujours le nœud
  avec ses propriétés.

### GQL : `NEXT` passe ses lignes à la requête qui suit (#601)

- **Corrigé** : `gauche NEXT droite` traduisait la droite seule, puis la croisait avec la
  gauche. L'exemple du guide (`… RETURN friend NEXT MATCH (friend) WHERE friend.age > 25
  RETURN friend.name, friend.age`) rendait six lignes et trois colonnes pour un ami de plus
  de 25 ans. Une colonne de gauche lue à droite était une erreur (`RETURN x … NEXT RETURN x`).
- **Corrigé, perte de données** : `MATCH (a:A {id: 1}) RETURN a NEXT DETACH DELETE a`
  supprimait tous les nœuds de la base. Il supprime le nœud que la gauche désigne.
- La droite part maintenant des lignes que rend la gauche : ses colonnes y sont liées sous
  leur nom (valeurs, nœuds, relations), comme après un `WITH`, et le résultat est celui de
  la droite seule. `NEXT` se place devant une requête, un `INSERT` ou un `DELETE`.
- **Changements visibles** : le résultat ne porte plus les colonnes de gauche ; une
  variable que la gauche ne rend pas ne se lit plus à droite ; `NEXT` devant
  `CALL procédure()` est refusé par une erreur, il rendait un produit.
- Inchangé, refusé à la syntaxe : `NEXT` devant `SET`, `FILTER` ou `LET`, et après un
  `UNION`.

### GQL : un `DELETE` écrit seul est refusé (#602)

- **Corrigé, perte de données** : `DETACH DELETE a`, écrit seul, supprimait tous les nœuds de
  la base. Sa cible n'est liée à rien ; le traducteur posait sous son nom un balayage de
  tous les nœuds.
- **Changement visible** : un `DELETE` sans `MATCH` (ni `NEXT`) devant lui est une erreur,
  « Standalone DELETE requires a preceding MATCH clause », comme en Cypher. Rien n'est
  supprimé. Pour vider une base : `MATCH (n) DETACH DELETE n`.

### GQL — cible de `DELETE` ambiguë après `WITH` ou `NEXT`

- Si deux colonnes portent le nom de la cible, le moteur refuse la suppression
  avant toute écriture. Avec `RETURN id(b) AS x, a AS x NEXT DETACH DELETE x`,
  il pouvait prendre l'identifiant de `b` pour celui de `a` et supprimer `b`.

### Écriture partagée : la MÊME entité depuis deux processus (MP-3b)

- **Corrigé, substrat** : deux processus qui écrivaient le même nœud ou la
  même arête perdaient des propriétés. Mesuré le 24/11/2026 sur `main`
  `b8ee6f87` : `t9` perdait **47 valeurs sur 240**, presque toutes des arêtes —
  `set_edge_property` n'avait aucun verrou, pas même local, et la page de tête
  d'une chaîne était relue-modifiée-réécrite sous un verrou par processus.
  Deux corrections : un **verrou d'entité inter-processus** dans
  `substrate.alloc` (240 tranches d'un mot à l'offset 64 ; `0` = libre, sinon
  pid et empreinte du démarrage ; vol **uniquement sur preuve de mort**, jamais
  sur délai), et le **rafraîchissement de la projection** avant toute lecture de
  tête de chaîne — un pair qui alloue au-delà de notre projection rendait la
  tête « hors zone », et une tête illisible était traitée comme absente, ce qui
  rendait toute sa chaîne inatteignable (54 clés sur 60 perdues chez un
  écrivain, l'autre intact).
- **Garantie** : propriétés posées par N processus sur la MÊME entité, sans
  perte (`t9`), y compris la même clé (le dernier écrivain gagne, `t9b`) et
  après le `kill -9` d'un détenteur (son verrou est volé sur preuve de mort,
  `t9c`). Restent hors garantie : deux imports en lot concurrents sur la même
  entité, l'arène des blobs (MP-3c) et la convergence des valeurs concurrentes
  (#334).
- **Documentation** : `docs/LIMITES-v0.0.1.md` passe la ligne « même entité » en
  garantie, et **corrige une phrase fausse** : « un processus ne voit les
  écritures d'un pair qu'à sa réouverture ». Depuis que la zone v2 est en mmap
  partagé, un lecteur vivant voit les pages d'un pair, y compris au milieu d'un
  ajout.

### Une écriture vise l'entité que la requête désigne, ou échoue (#511)

- **Corrigé, planificateur** : `DELETE`, `SET` et `REMOVE` sur une relation
  sortie d'une liste ou d'une expression (`UNWIND collect(r) AS q`,
  `UNWIND relationships(p) AS q`, `FOREACH (q IN rs | …)`, `head(rs)`, `rs[0]`,
  `coalesce(r, null)`, `CASE … THEN r END`, une carte `{e: r}`) écrivaient sur
  le NŒUD de même identifiant ; `DETACH DELETE q` supprimait des nœuds. Aucune
  erreur n'était levée. Deux alias échangés (`WITH r AS b, b AS r`) visaient
  aussi la mauvaise entité.
- **Corrigé, planificateur** : `UNWIND` évalue toute expression. Pour une
  tranche, un `CASE`, une compréhension ou une concaténation, il déroulait la
  PREMIÈRE COLONNE de l'entrée. `FOREACH (x IN CASE WHEN … THEN [1] ELSE [] END
  | …)` n'écrivait donc rien.
- **Changement visible, erreurs nouvelles** : une écriture dont la cible est
  prouvée n'être pas une entité est refusée (`WITH n.x AS c DETACH DELETE c`
  supprimait le nœud n° `n.x`), de même qu'une liste, une carte, ou un nom qui
  désigne tantôt un nœud, tantôt une relation (`UNWIND [n, r] AS q`). Une
  étiquette posée sur une relation, une relation prise pour extrémité d'une
  relation à créer : refusées aussi.
- **Changement visible au `RETURN`** : un nom qui désigne une entité rend
  l'entité (`UNWIND collect(r) AS q RETURN q`, `WITH head(ns) AS n RETURN n`),
  plus son identifiant brut. `RETURN nodes(p)`, `RETURN [a, b]` et
  `RETURN coalesce(r, null)` ne changent pas.
- **Clé calculée** : `WITH {a: r} AS m, n.k AS cle WITH m[cle] AS q DELETE q`
  vise la relation. Si les champs de la carte ne sont pas tous d'une même sorte,
  l'écriture est refusée avant d'avoir commencé.
- **Comment** : `planner/lpg/genres.rs` lit dans le plan logique ce que désigne
  chaque nom : nœud, arête, valeur, chemin, liste ou carte de ceux-là. Le résultat
  d'un calcul n'est jamais tenu pour une entité. Seule la colonne d'une procédure
  (`CALL … YIELD x`) garde la convention d'avant : un nœud.

### Une propriété se lit sur SON entité, quel que soit l'opérateur traversé (#507)

- **Corrigé, moteur** : après un `WITH … ORDER BY`, `WITH DISTINCT`, `UNWIND`,
  `CALL { … }`, un produit, deux `MATCH` indépendants, un `EXISTS` à extrémité
  liée, un regroupement par la relation ou un `CREATE`, `r.p` rendait la
  propriété du NŒUD de même identifiant (ou NULL s'il n'en avait pas). Un
  `WHERE` sur une telle valeur gardait ou perdait des lignes à tort. Aucune
  erreur n'était levée.
- **Corrigé, moteur, en miroir** : une propriété ABSENTE d'un nœud rendait celle
  de l'ARÊTE de même identifiant, après les mêmes opérateurs et aussi après un
  simple `OPTIONAL MATCH`, `EXISTS` ou `NOT EXISTS`.
- **Cause, `obrain-core`** : les opérateurs recopiaient leurs lignes valeur par
  valeur ; un identifiant y devenait un entier quelconque, que l'évaluateur
  essaie ensuite comme nœud, puis comme arête. Les colonnes se recopient
  maintenant par `ValueVector::copy_row_to`, et une colonne prend la nature des
  identifiants qu'elle REÇOIT, quel que soit son type déclaré.
- **Groupes et `DISTINCT`** : un nœud et une arête de même numéro sont deux clés,
  et l'ordre des lots ne décide plus de la nature d'un groupe.
- **Changement d'API** : `ValueVector::copy_row_to` pousse exactement une valeur
  par appel (NULL pour une ligne hors de la colonne) ; `push_node_id` et
  `push_edge_id` n'abandonnent plus une valeur posée dans une colonne d'un autre
  stockage. Ajoutés : `NatureId`, `ValueVector::nature`,
  `ValueVector::push_avec_nature`, `ParameterState::set_row`.
- **Reste** : un identifiant sorti d'une LISTE (`UNWIND collect(r) AS q`,
  `rs[0]`) n'a pas de nature à ce niveau ; le planificateur seul la connaît.

### Suites de #305 : opérateur HKS et budget (#346)

- **Documenté (décision : voulu)** : le HKS utilise `L_sym = I − D^{-1/2} A D^{-1/2}`
  (spectre dans [0, 2], Tchebychev stable sans `d_max`), pas `D − A`. Conséquence
  mesurée : sur une étoile, `HKS(hub, t) = (1 + e^{-2t})/2` quel que soit le degré
  (identique à 1e-7 pour 8 et 200 feuilles) ; `search_by_role` ne sépare pas des
  hubs de degrés différents. Écrit dans `search_by_role` et `geometric.rs`, avec test.
- **Budget HKS corrigé** : l'ancien « ~89 pas, ~125 ms » décrivait l'opérateur
  d'avant. Mesuré (dgx, charge ≈ 10) : 3 échelles = 661 ms à 10⁵ nœuds, 8,35 s à
  10⁶ ; la porte « ≤ 150 ms à 10⁶ » du banc n'est pas tenue.
- **Recalcul de Ricci à la demande**. `refresh_all_ricci` exige l'écriture
  exclusive et enregistre la version de la formule après synchronisation du
  WAL. Les lectures de courbure sont indisponibles tant que la version est
  absente ou périmée. L'ouverture ne lance aucun recalcul.

### Écriture partagée : les pages de propriétés sont allouées sur une borne partagée (MP-3)

- **Corrigé, substrat** : deux processus ouverts en `open_shared_write` qui
  posaient des propriétés allouaient la MÊME page de `substrate.props.v2` (et de
  tas) : les curseurs `next_page_idx` / `next_heap_page_idx` étaient par
  processus, calculés à l'ouverture. Le second écrasait la page du premier, CRC
  valide, chaîne détachée. Mesuré le 24/11/2026 : 616 valeurs sur 1 200 relues
  comme celles d'un autre nœud. Les deux curseurs sont désormais des mots
  partagés de `substrate.alloc` (offsets 40 et 48 — nuls dans tout fichier
  existant, donc aucune migration : le curseur local est publié par `fetch_max`
  et la zone repart de là), réservés par `fetch_add` comme les slots. Toute
  allocation d'index passe par un point unique (pages legacy, carriers packés,
  écriture en lot, tas) ; en écriture partagée, la page de queue du tas n'est
  reprise que par le processus qui l'a allouée, et un lot devenu non contigu est
  vidé avant d'être écrit. Les pages réservées par un écrivain tué -9 restent
  réservées pour tous.
- **Garantie** : propriétés posées par N processus sur des entités DISTINCTES,
  sans perte ni écrasement (`mw_interprocess_phase_b::t8`, `t8b`, `t8c` : deux
  écrivains, un écrivain tué -9 en pleine pose, et un import en lot concurrent
  d'un écrivain unitaire). Reste hors garantie : la même entité écrite par deux
  processus (voir `docs/LIMITES-v0.0.1.md`).

### Lecture seule : une base saine n'est plus dite tronquée avant la croissance d'une zone (#597)

- **Corrigé, substrat** : une base saine pouvait être refusée à l'ouverture en
  lecture seule, par « fichier tronqué ou restauré partiellement… Restaurez la
  zone depuis une sauvegarde », alors qu'elle s'ouvrait en écriture avec tous
  ses nœuds. Sans écrivain vivant, après une fermeture propre. Mesuré sur
  `main` : de 52 481 à 52 632 nœuds, de 78 849 à 78 949 nœuds, de 29 185 à
  29 239 arêtes. La fenêtre précède chaque croissance du fichier de zone.
- **Cause** : la garde compare la taille de `substrate.nodes` et de
  `substrate.edges` à ce que le dictionnaire annonce. Or le dictionnaire
  annonce la borne réservée, et un écrivain réserve par blocs de 256
  emplacements. La garde n'en tolérait que 64 d'avance.
- Sans reçu à jour, la lecture seule tolère un bloc d'allocation
  (`TAILLE_BLOC_ALLOCATION`) sous la borne réservée. Cette approximation
  peut laisser passer une perte dans le dernier bloc.

### Détection des zones tronquées au dernier enregistrement écrit (#605)

- Sur une base neuve, un écrivain exclusif peut enregistrer dans
  `substrate.dict` la longueur écrite de chaque zone de nœuds et d'arêtes
  après synchronisation. Une copie qui perd un seul octet de ce minimum
  est refusée à l'ouverture, y compris en écriture. La réserve inutilisée
  peut manquer.
- En lecture seule, `etendues_verifiees_a_ouverture()` indique si la mesure
  correspond au segment et à la position du journal. Les anciens formats
  restent lisibles avec le statut non vérifié. Un écrivain partagé conserve
  le dernier minimum connu sans publier de nouvelle mesure.
- Une base restaurée depuis un instantané perd ce minimum, qui décrit un
  journal que l'image ne porte pas : elle s'ouvre avec le statut non vérifié.
- **Compatibilité** — Les lecteurs limités au dictionnaire v7 refusent la
  v8. Mettre à jour ensemble les binaires qui partagent une base. Les
  constructions directes de `DictSnapshot` en Rust doivent renseigner le
  nouveau champ `etendues` (mettre `None` si la mesure est inconnue).

### Cypher accepte les expressions d'étiquettes de nœuds (#588)

`MATCH (n:Struct|Trait|Enum)` garde une ligne par nœud, même si plusieurs étiquettes
conviennent. Dans un motif ou un `WHERE`, `!` précède `&`, qui précède `|`.
Dans une compréhension, écrire `[n IN l WHERE n:(A|B) | n.v]` pour distinguer
l'alternative du séparateur de projection. Les constructions manuelles du
`NodePattern` Cypher en Rust doivent fournir `label_expression: None` pour une
simple liste d'étiquettes.

### `shortestPath` suit son motif et rend son chemin (obrain#531)

- **Corrigé, Cypher et GQL** : les bornes du motif comptent. `shortestPath((a)-[:R*1..2]->(b))`
  rendait un chemin de trois relations, et `-[:R]->` un chemin de toute longueur.
- **Corrigé** : un `MATCH` perd la ligne sans chemin, qui sortait à NULL. `EXISTS { MATCH p =
  shortestPath(…) }` était donc toujours vrai. `OPTIONAL MATCH` la garde, à NULL.
- **Corrigé** : `p` se lit comme le chemin d'un motif ordinaire. `RETURN p` et `count(p)`
  échouaient, `nodes(p)` et `relationships(p)` valaient NULL, `p IS NULL` était vrai.
- **Corrigé, Cypher** : les étiquettes et propriétés des deux bouts sont vérifiées, même sur
  un nœud déjà lié.
- **Changement visible** : d'un nœud à lui-même, il n'y a de chemin que pour `*0..`. Il
  rendait 0 pour tout motif.
- **Changement visible** : un motif à plusieurs relations, une condition sur la relation et
  une longueur minimale de 2 ou plus sont refusés. Ils étaient ignorés, sans erreur.
- **Plus rapide** : la recherche s'arrête dès que ses deux côtés se touchent. À 20 000 nœuds
  et 80 000 relations, un chemin de 8 prend 0,5 à 0,7 ms, contre 35 à 56 ms. En GQL, deux
  bouts déjà liés ne sont plus cherchés parmi tous les nœuds.

### Cypher accepte les chemins d'un seul nœud (#588)

`MATCH p = (a:A)` lie maintenant `p` à un chemin de longueur zéro pour chaque
nœud retenu. `nodes(p)` contient ce seul nœud et `relationships(p)` est vide.
Si le motif d'un `OPTIONAL MATCH` ne trouve rien, le chemin reste nul.

### Unicité des arêtes dans les longs motifs MATCH (#586)

En Cypher et en GQL, les comparaisons entre arêtes d'un même motif sont
regroupées en arbre équilibré à la traduction et après la poussée des
filtres. Pour 160 sauts simples, les 12 720 paires sont toujours vérifiées
avec 14 niveaux de `AND` au lieu de 12 719. La profondeur du plan lui-même
dépend toujours du nombre de sauts.

### Un motif sans direction compte une boucle une fois (obrain#537)

- **Corrigé, Cypher, GQL et SQL/PGQ** : `(a)-[r]-(b)` rendait deux fois une relation d'un nœud
  vers lui-même, comme sortante puis comme entrante. `count(r)`, `COUNT { }`, `*1..n` et les
  compréhensions de motif s'en trouvaient faussés. Avec une direction, rien ne change.
- Gremlin garde les deux : `both()` suit une boucle dans ses deux sens.
- **Ajouté, `obrain-core`** : `Direction::Undirected` donne chaque relation une fois.
  `Direction::Both` ne change pas. Un `match` exhaustif sur `Direction`, hors du dépôt, doit
  traiter ce nouveau cas.
- **Corrigé, `obrain-reactive`** : supprimer les relations d'un nœud publiait deux
  `EdgeDeleted` pour une boucle.

### Un motif sans borne haute va au bout (obrain#535)

- **Corrigé, Cypher et GQL** : `-[:R*]->` s'arrêtait à onze relations (`*3..` à treize),
  sans le dire. Sur une chaîne de vingt nœuds, il en atteignait onze sur dix-neuf, et
  `EXISTS { (a)-[:R*]->(:M) }` répondait faux au-delà. Il va maintenant au bout.
- **Corrigé, SQL/PGQ** : `*` ne suivait qu'une relation et `*2..` exactement deux. Sans borne
  haute, un chemin n'y reprend pas une relation, comme en Cypher.
- **Changement visible** : une requête sans borne peut rendre plus de lignes qu'avant. Au-delà
  de cinq millions de chemins depuis un même nœud, elle échoue avec un message qui dit
  comment la borner, au lieu d'épuiser la mémoire. `OBRAIN_MAX_CHEMINS` règle cette limite,
  `0` la lève. Un motif borné n'est pas concerné.
- **Changement visible, GQL** : un chemin `SIMPLE` revenu à son départ ne se prolonge plus.
- **Plus rapide** : les chemins s'énumèrent au fil de la lecture, un `LIMIT` arrête donc la
  recherche.

### Gremlin regroupe les résultats de `group()` (#591)

`group().by('g')` rend une carte de listes et `group().by('g').by(count())` une carte
d'effectifs. Une entrée vide donne une carte vide. Les clés des cartes d'Obrain sont
textuelles. Quand deux groupes distincts ont la même clé textuelle, `group()` et
`groupCount()` signalent la collision pour éviter de perdre l'un des groupes.

### `DISTINCT` et le regroupement comparent une valeur par son contenu (obrain#542)

- **Corrigé, Cypher et GQL** : `DISTINCT`, une clé de groupe, `count(DISTINCT …)` et
  `collect(DISTINCT …)` confondaient deux chemins de même longueur, deux vecteurs de même
  première composante et de même dimension, deux suites d'octets de même début et de même
  taille, y compris dans une liste ou une carte. Des lignes se perdaient sans erreur.
- **Cause** : ces valeurs se comparaient par leur texte de débogage, qui les abrège. Elles se
  comparent maintenant par leur contenu.
- **Changement visible, `obrain-core`** : `operators::HashableValue` est désormais celui
  d'`obrain-common`. C'est un enrobage de `Value`, plus une énumération.

### Une écriture sur une variable NULL ne fait rien (obrain#536)

- **Corrigé, Cypher et GQL** : `MATCH (n) OPTIONAL MATCH (n)-[r]-() DELETE r` échouait dès
  qu'un nœud n'avait pas de relation (« expected Int64 (edge ID), found Null »). `DELETE`,
  `SET` et `REMOVE` passent maintenant la ligne dont la cible est NULL, et écrivent les
  autres.

### SQL/PGQ regroupe les lignes de `GRAPH_TABLE` (#591)

`GROUP BY` accepte les colonnes de la table, qualifiées ou non. Les agrégats de
`COLUMNS` se calculent avant le filtre du `SELECT` extérieur. Ceux du `SELECT`
se calculent après ce filtre et avant le tri, le décalage et la limite.
Les constructions manuelles de `SelectStatement` doivent renseigner le nouveau champ
`group_by` avec une liste vide en l'absence de clause. Dans l'arbre SQL/PGQ,
`COUNT(*)` n'a plus d'argument. La variable `"*"` désigne la colonne de ce nom.

### `RETURN a, count(*)` rend un nœud (obrain#543)

- **Corrigé, Cypher et GQL** : un `RETURN` qui agrège sans donner d'alias rendait
  l'identifiant interne d'un nœud ou d'une relation, seul (`RETURN a, count(*)`,
  `RETURN max(b)`) ou dans une liste (`RETURN collect(b)`). Avec un alias, il était juste.
- **Corrigé** : `RETURN a, count(*) ORDER BY a.nom` rendait la clé de tri comme une colonne de
  plus.

### La première création d'une requête écrit ses propriétés calculées (obrain#549)

- **Corrigé, Cypher et GQL** : quand un `CREATE`, un `INSERT` ou un `MERGE` ouvrait la requête,
  son premier nœud ne gardait que ses constantes. `CREATE (:T {v: 1 + 1})` perdait `v` sans
  erreur, et `MERGE (t:T {id: 1}) ON CREATE SET t.n = 1 + 1` écrivait NULL. Les valeurs déjà
  perdues sont à réécrire.
- **Changé** : une valeur qui échoue (`1 / 0`) fait échouer la requête, comme après une autre
  clause. Dans un `MERGE`, une propriété que le moteur ne sait pas calculer (`{a: 1 + 1}`) est
  une erreur ; elle devenait NULL.

### Une liste écrite en première propriété survit à la réouverture (obrain#550)

- **Corrigé, durabilité** : une liste de 59 à 126 entiers, première propriété écrite sur son
  nœud ou sa relation, se lisait jusqu'à la fermeture de la base puis disparaissait. Elle ne
  tient pas dans l'emplacement de 512 octets où commence une chaîne de propriétés : elle
  commence maintenant dans une page. Les valeurs déjà perdues ne reviennent pas.


### `SET b = a` copie les propriétés de `a` (obrain#552)

- **Corrigé, Cypher et GQL** : `SET b = a` et `SET b += a`, où `a` est un nœud ou une relation,
  n'écrivaient rien, sans erreur. Ils copient ses propriétés.
- **Ajouté** : une carte peut porter des valeurs calculées, dans `SET` et dans `CREATE`
  (`SET t += {n: t.n + 1}`, `CREATE (:T {m: {a: x}})`). Elle était refusée. Une valeur qui vaut
  NULL retire la clé, comme `+= {cle: null}`.
- **Changé** : `SET n = …` et `SET n += …` refusent ce qui n'est ni une carte ni une entité
  (`SET n = 5`). Ils n'écrivaient rien. NULL n'écrit toujours rien.

### `MERGE` joue tout son motif (obrain#556)

- **Corrigé, Cypher et GQL** : `MERGE (a)<-[:R]-(b)` écrivait la relation de `a` vers `b`, et
  en ajoutait une à l'envers quand la bonne existait. Les relations déjà écrites à l'envers
  sont à reprendre.
- **Corrigé** : d'un chemin de plusieurs relations, `MERGE` n'écrivait que la première.
  `MERGE (a)-[:R]->(b)-[:S]->(c)` vaut maintenant `MERGE (a)-[:R]->(b) MERGE (b)-[:S]->(c)`.
  `ON CREATE` et `ON MATCH` y sont refusés : le chemin n'est ni créé ni trouvé d'un bloc.
- **Corrigé** : `MERGE (a)-[:R]-(b)`, sans flèche, retrouve la relation dans les deux sens. Une
  création va de gauche à droite.
- **Corrigé** : `MERGE (a)-[r:R {k: 5}]->(b)` retrouve une relation où `k` vaut `5.0`, comme
  `MATCH`. Il en créait une seconde.
- **Ajouté** : un bout sans variable, quand une étiquette ou une propriété le décrit :
  `MERGE (a)-[:R]->(:B {id: 9})`.

### `ON CREATE SET` et `ON MATCH SET` jouent un vrai `SET` (obrain#551)

- **Corrigé, Cypher et GQL** : ces deux actions ne regardaient pas la variable écrite.
  `MATCH (u:U) MERGE (t:T {id: 1}) ON CREATE SET u.n = 5` posait `n` sur `t`. De même sur les
  deux bouts d'une relation.
- **Corrigé, Cypher** : `ON CREATE SET t:Neuf`, `t += $carte` et `t += u` n'écrivaient rien, et
  `t = {…}` gardait les autres propriétés, sans erreur.
- **Corrigé** : une valeur NULL retire la clé, comme dans `SET`. La clé restait, à NULL, et
  `keys(t)` la rendait.
- **Ajouté** : une action lit l'entité qu'elle écrit. `ON MATCH SET t.n = t.n + 1` était refusé.
- **Changé** : les éléments s'écrivent dans l'ordre, ligne par ligne.

### GQL : `SET` joue ses éléments dans l'ordre (obrain#555)

- **Corrigé** : une clause écrivait d'abord ses propriétés, puis ses cartes, puis ses
  étiquettes. `SET t = {a: 1}, t.b = 2` perdait `b`, et `SET t += {a: 5}, t.a = t.a + 1`
  laissait 5. Cypher avait déjà le bon ordre.
- **Corrigé** : `SET` et `REMOVE` retirent les accents graves d'un nom. ``SET t.`b c` = 1``
  écrivait une clé que ``t.`b c` `` ne relisait pas. Une clé déjà écrite ainsi se retire par une
  carte en paramètre, `SET t += $m`, où `m` la nomme, accents compris, et lui donne NULL.
- **Ajouté** : `ON CREATE SET` et `ON MATCH SET` acceptent les étiquettes et les cartes, comme
  `SET`.

### Cypher valide les propriétés et le type des relations de `CREATE` (#588)

La création d'une relation exige un type explicite. Une propriété qui lit le nœud ou
la relation en cours de création est refusée avant toute écriture. Une entité déjà
créée par un motif précédent reste lisible et un `MATCH` peut omettre le type.

### Un motif d'écriture s'écrit, ou il est refusé (obrain#557)

- **Corrigé, Cypher et GQL** : `CREATE`, `INSERT` et `MERGE` refusent de décrire une variable
  déjà liée. `MATCH (a) CREATE (a:B)-[:R]->(c:C)` créait un nœud `:B` relié à rien, et
  `MATCH (a) MERGE (a:B)` faisait désigner à `a` un autre nœud. Une relation déjà liée est
  refusée aussi.
- **Corrigé, GQL** : `INSERT (n IS Person)` et `MERGE (n IS Person)` écrivent l'étiquette. Elle
  se perdait, sans erreur.
- **Changé** : `-[:R|S]->`, `-[:R*2]->`, `->?` et `WHERE` sont refusés dans un motif d'écriture.
  Ils étaient ignorés.
- **Ajouté** : un nœud sans étiquette s'écrit dans un chemin (`INSERT ({id: 1})-[:R]->()`). GQL
  le refusait, et Cypher refusait `()`.

### GraphQL lit les variables de la requête (#591)

Les arguments GraphQL sur le graphe de propriétés utilisent les paramètres de l'appel.
Seule l'absence d'une valeur active la valeur par défaut. Une variable obligatoire absente
ou nulle fait échouer la requête avant toute écriture. Deux appels paramétrés ne partagent
plus un plan dont le filtre, le tri ou la pagination dépendent des valeurs fournies.

### Une requête à paramètres respecte les contraintes (obrain#559)

- **Corrigé** : `execute_with_params`, `execute_language(…, Some(params))` et leurs variantes
  Gremlin et GraphQL ignoraient toutes les contraintes de la base. `UNIQUE`, `NODE KEY` et
  `NOT NULL` laissaient tout passer, sans erreur, dès que des paramètres étaient passés. Le
  corps d'une procédure stockée était dans le même cas.
  `ObrainDB::verifier_contraintes()` nomme les violations déjà écrites.
- **Ajouté** : une procédure stockée s'appelle aussi avec des paramètres (`CALL creer($x)`).
  Elle était inconnue.
- **Corrigé** : une écriture Gremlin ou GraphQL à paramètres qui échoue ne laisse plus rien.
- **Corrigé** : GraphQL sur RDF accepte des paramètres. Il répondait « RDF store not
  configured ».

### Dans une transaction explicite, une instruction qui échoue ne laisse rien (obrain#560)

- **Corrigé** : après `begin_transaction`, une instruction qui échouait gardait ses premières
  écritures, et `COMMIT` les validait. Un `CREATE` refusé par `NOT NULL` ou `UNIQUE` laissait
  un nœud vide ; `UNWIND [1, 2, 0] AS x CREATE (:N {v: 10 / x})` en laissait deux. Seule
  l'instruction s'annule : ce que la transaction a écrit avant reste, et elle continue.

### SPARQL : un point après un bloc ne fait plus boucler l'analyseur (obrain#571)

- **Corrigé** : `OPTIONAL { … } .` faisait boucler l'analyseur sans fin. La mémoire se remplissait
  en quelques secondes, et le système tuait le processus. `FILTER(…) .`, `BIND(…) .`, `{ … } .`,
  `MINUS`, `VALUES`, `GRAPH` et `SERVICE` avaient le même effet, comme tout jeton inattendu dans un
  groupe (`{ ?x ?p ?o ) }`).
- Un point après un élément de groupe est lu, comme le veut la grammaire. Un jeton que rien ne
  commence est une erreur de syntaxe.
- **Corrigé** : une requête SPARQL qui commence par un commentaire accentué (`# ééé`) faisait
  paniquer le traducteur. De même pour un texte `"""…"""` de GraphQL, indenté par une espace
  insécable.
- **Tests** : des centaines de milliers de requêtes abîmées, dans les six langages, vérifient que
  chaque analyseur finit.

### SPARQL : une union range ses colonnes par nom, un chemin va jusqu'au bout (obrain#570)

- **Corrigé** : `UNION` rangeait les colonnes de ses branches par position. `{ ?x :p ?y } UNION
  { ?y :p ?x }` rendait deux fois les mêmes couples. Ce qu'une branche ne lie pas est NULL ;
  c'était une erreur, ou la valeur d'une autre variable.
- **Corrigé** : les chemins `p+` et `p*` rendaient le premier voisin au lieu de l'arrivée, autant
  de fois qu'il y a de longueurs, et s'arrêtaient à dix relations. Ils rendent chaque nœud
  atteint, une fois, à toute distance.
- **Ajouté** : tous les chemins de SPARQL 1.1 (`(p/q)+`, `(p|^q)*`, `!(p)?`, `a/p*`).
- **Corrigé** : `?x :p ?x` ne vérifiait pas l'égalité, et `FILTER EXISTS` répétait une solution à
  chaque correspondance.
- **À reprendre** : tout résultat calculé avec `UNION`, `+` ou `*`.

### Un filtre reste au-dessus de la clause qui lie ses variables (obrain#528)

- **Corrigé, optimiseur** : `MATCH p = … WHERE length(p) …` rendait presque toujours zéro
  ligne, en Cypher et en GQL, sans erreur. `length(p)` se lit dans une colonne que le
  déplacement des filtres ne rattachait pas au chemin `p` : le filtre descendait sous la
  clause qui la pose.
- **Corrigé, optimiseur** : un `MATCH` sur une clé posé après un `UNWIND`, un `OPTIONAL
  MATCH`, un `CALL { }` ou un `shortestPath` devient une jointure. Un `WHERE` qui compare
  les deux côtés (`WHERE d.x = u`) descendait dans le second, où la valeur du premier
  n'existe pas, et la requête ne rendait rien. Un côté ne reçoit plus un filtre que s'il
  lie toutes ses variables.
- **Changement visible** : ces requêtes rendent désormais leurs lignes.

### Après un filtre, une clause lit les lignes retenues (#515, #519)

Un filtre ne recopie pas son lot, il y attache une sélection. Cinq opérateurs et
les trois mises à jour SPARQL par motif lisaient les PREMIÈRES lignes du lot,
retenues ou non. Le nombre de lignes était juste, les valeurs non.

- **Corrigé, moteur** : `… WHERE n.x > 2 UNWIND l AS i` déroule les listes des
  lignes que le `WHERE` garde. Une écriture derrière (`SET`, `FOREACH`) touchait un
  nœud écarté.
- **Corrigé, SPARQL** : `DELETE { … } WHERE { … FILTER(…) }`, `INSERT … WHERE` et
  leur forme combinée visent les triplets que le `FILTER` garde (#519).
- **Corrigé, moteur** : la liste déroulée reste lisible après `UNWIND`. Elle valait
  NULL : `UNWIND ks AS k RETURN size(ks)` rendait NULL, et
  `UNWIND ns AS a UNWIND ns AS b` ne rendait aucune ligne.
- **Corrigé, noyau** : `LeapfrogJoinOperator` ne perd plus les lignes dont la clé est
  dans une colonne `Any` ; `CognitiveBoostOperator`, `FactorizedExpandOperator` et la
  jointure externe droite ou complète par hachage respectent la sélection. Aucune
  requête Cypher ou GQL ne passe par ces quatre chemins aujourd'hui.
- **Plus rapide** : `UNWIND` rend des lots de 2 048 lignes, et non un lot par
  élément. `UNWIND range(1, 100000)` : 45 à 53 ms avant, 6 à 7 ms après.
- **Contrat** : `crates/obrain-substrate/tests/operators_lignes_retenues.rs` joue
  chaque opérateur sur un lot filtré et sur sa copie compacte, et compare les lignes
  et le store.

### Index spatial en GQL (PR #282)

- **Nouveau, GQL** : `point(lon, lat)` et `distance(a, b)` (mètres, haversine) ;
  `CREATE INDEX nom FOR (n:Label) ON (n.prop) USING SPATIAL` ; `DROP INDEX nom` et
  `DROP INDEX IF EXISTS nom` ; `CALL obrain.spatial.within(...)` et
  `CALL obrain.spatial.nearest(...)` (feature `algos`). Le planificateur sert
  `WHERE distance(n.pos, point(lon, lat)) <= r` par l'index déclaré.
- **Nouveau, API Rust** (`ObrainDB`) : `create_spatial_index`,
  `create_named_spatial_index`, `name_spatial_index`, `rebuild_spatial_index`,
  `spatial_index_names`, `spatial_search`, `spatial_knn` et
  `drop_spatial_index(label, property) -> Result<bool>`. **Aucune n'existe dans une
  version publiée** : le changement de signature de `drop_spatial_index` pendant la
  revue (`bool` → `Result<bool>`) n'est pas une rupture d'API publiée. Elle est
  **faillible** : la déclaration durable est retirée d'abord ; si ce retrait
  échoue, l'erreur est rendue et rien n'est modifié (ni la mémoire, ni le
  catalogue). Avant, l'échec était seulement journalisé et l'index revenait à la
  réouverture. Un utilisateur d'une branche non fusionnée qui l'appelle doit
  désormais traiter un `Result`.
- **Contrat** : un index ne change ni les lignes d'une requête, ni son erreur. Un
  nœud du label dont la propriété porte une valeur qui n'est pas un point, ou un
  `point()` invalide, font refuser la requête comme sans index (le planificateur se
  replie sur le balayage). L'égalité au balayage suppose que `sin`, `cos` et
  `asin` de la libm soient exacts à 1 ulp : **vérifié sur des cas, non démontré**
  (voir `obrain-core/src/index/spatial.rs`).
- **Non accéléré** : la forme `distance(point(..), n.pos)` (point en premier) ;
  une requête dont le point est hors de [-180, 180] × [-90, 90] ; un label dont au
  moins un nœud porte une valeur non point sur la propriété. Dans tous ces cas, le
  balayage sert le résultat.
- **Coût assumé** : pendant la construction d'un index (DDL, reconstruction,
  première lecture après réouverture), les requêtes spatiales et les écritures de
  la propriété concernée attendent.
- **Notifications** : `StoreMutationObserver` gagne `node_label_added`,
  `node_label_removed` et `node_revived` (corps par défaut vides ; les observateurs
  existants n'ont rien à changer).
- **Performance** : mesures différées. Le protocole de `docs/BENCHMARKS.md` exige
  `m4max` à charge inférieure à 2 ; les chiffres obtenus sur dgx sont provisoires et
  antérieurs aux correctifs de revue.

### `FOREACH` rend chaque ligne telle quelle (#517)

`FOREACH` se comportait comme un `UNWIND` : une liste de *n* éléments répétait la
ligne *n* fois, une liste vide la faisait disparaître avec les écritures suivantes.

- **Corrigé, Cypher et GQL** : le corps est joué une fois par ligne, et la ligne
  ressort une fois, inchangée. `FOREACH (_ IN CASE WHEN … THEN [1] ELSE [] END | …)`
  ne retire plus de la requête les nœuds qui ne remplissent pas la condition, et deux
  `FOREACH` à la suite sont indépendants.
- **Changement visible** : une requête qui comptait sur les lignes répétées
  (`FOREACH (x IN [1, 2] | …) RETURN count(*)`) rend maintenant le nombre de lignes
  d'avant le `FOREACH`. La variable de boucle ne se lit plus après lui.
- **Corrigé, GQL** : dans un `FOREACH`, `SET q += {…}`, `SET q = {…}` et
  `SET q:Etiquette` étaient ignorés sans erreur.
- **Corrigé, moteur** : un sous-plan corrélé qui en contient un autre (compréhension
  de motif dans une branche d'un `CALL { … UNION … }`) ne perd plus la ligne importée.
  C'était une erreur interne.

### Correction des pertes d'écriture en Cypher, GQL et SPARQL

- En Cypher et en GQL, limiter les résultats ou terminer sans en rendre ne tronque plus les écritures. Cette correction couvre aussi les boucles `FOREACH` et les sous-requêtes corrélées (#516, #517).
- Après un import par `WITH`, un `CALL` GQL exécute les clauses de son corps dans l'ordre, y compris les écritures, le tri et les limites. L'import initial accepte les variables simples ou `*`. Les imports complexes sont refusés avant exécution (#518).
- Une écriture dont la cible ne peut pas être identifiée comme nœud ou comme relation est refusée avant exécution. Le moteur reconnaît les colonnes d'entités déclarées par les procédures prises en charge (#511).
- Quand une clause lit ce que l'autre modifie, le moteur sépare leur exécution pour éviter que les lots interfèrent. Il peut alors conserver des lignes en mémoire. Les balayages d'arêtes avec entrée restent hors de cette correction (#522).
- Une lecture par clé qui suit une écriture garde l'index tant que cette écriture ne change ni l'étiquette balayée ni les propriétés lues sur des nœuds existants (`CREATE`, `MERGE` d'un nœud d'une autre étiquette, `SET` d'une autre propriété). `SET n += {…}` et `SET n = m` comptent comme l'écriture de n'importe quelle propriété : la lecture suivante n'utilise alors pas l'index (#522, #524).
- Dans une base RDF persistante dotée d'un journal, les écritures SPARQL en validation automatique synchronisent le journal avant de modifier la mémoire. En transaction, les changements de triplets restent en attente jusqu'à la validation et sont visibles par la transaction elle-même. Le moteur signale les erreurs de journalisation (#520).
- Le moteur refuse les mises à jour SPARQL avec `WITH <g>`, `USING` ou un graphe variable dans un gabarit. Il refuse aussi `CREATE GRAPH`, `DROP` et `CLEAR ALL` en transaction explicite. Pour `COPY`, `MOVE` et `ADD`, la source et la destination doivent être sans changements en attente (#520).
- Après une erreur d'écriture ou de synchronisation, le journal abandonne les octets encore en tampon et refuse toute écriture jusqu'à la réouverture. Les octets déjà transmis au système peuvent avoir atteint le disque (#520).

### Un texte RDF accentué survit à la réouverture (obrain#574)

- **Corrigé, données** : le journal RDF et le chargeur N-Triples relisaient un littéral octet
  par octet. « été » revenait « Ã©tÃ© » après une fermeture, sans erreur, et l'écriture suivante
  le gardait ainsi. Le journal, lui, est juste : une base relue par cette version retrouve ses
  textes, sauf ceux qui ont été réécrits depuis une lecture faussée.
- **Ajouté** : les échappements `\uXXXX`, `\UXXXXXXXX`, `\b`, `\f` et `\'` de N-Triples se lisent.

### SPARQL accepte `.5`, plusieurs conditions de `HAVING` et le tri dans `DESCRIBE` (#592)

- Un nombre peut commencer par un point suivi d'un chiffre. Le point seul termine
  toujours un triplet. Un exposant sans chiffre est refusé.
- Un groupe doit remplir toutes les conditions écrites après `HAVING`.
- Dans `DESCRIBE ?s WHERE { … } ORDER BY ?s LIMIT 1`, la limite porte sur les solutions
  du motif. La description peut donc rendre plusieurs triplets pour la ressource retenue.

### SPARQL compare, trie, calcule et écrit de vrais termes (obrain#574)

- **Corrigé** : une colonne ne gardait que le texte d'un terme. Un nombre se compare et se trie
  comme un nombre, une date comme une date. `MAX`, `IN`, `LANG`, `DATATYPE` et `YEAR` répondent
  juste. `INSERT DATA`, `INSERT … WHERE` et `CONSTRUCT` gardent la langue et le type.
- **Corrigé** : une colonne calculée d'un `SELECT` sort. `BIND`, `OPTIONAL` et `MINUS` se jouent
  dans l'ordre du texte, et un `FILTER` porte sur son groupe entier. `EXISTS` et le `FILTER` d'un
  `OPTIONAL` lisent la ligne. Une variable sans valeur s'accorde avec toutes.
- **Corrigé** : `CONSTRUCT` et `DESCRIBE` rendent des triplets, en trois colonnes `subject`,
  `predicate` et `object`. `DELETE WHERE` retire tous les triplets de son motif, et pas seulement
  ceux du premier. `IRI` et `URI` appliquent le même `BASE` que les références entre
  chevrons, même quand une variable donne le texte à résoudre.
- Les comparaisons, `ORDER BY`, `MIN` et `MAX` distinguent deux `xsd:integer` voisins au-delà
  de 64 bits. Ces entiers sortent en texte. Les quatre opérations arithmétiques sur ces
  valeurs restent en double précision.
- `STRSTARTS`, `STRENDS`, `CONTAINS`, `STRBEFORE` et `STRAFTER` exigent deux chaînes.
  Si le motif porte une langue, la première chaîne doit porter la même. En cas d'erreur,
  la variable du `SELECT` reste sans valeur.
- **Changement visible, résultats** : un entier, un booléen, un double et une date sortent comme
  tels, et non plus en texte. Un décimal sort en double s'il y tient, sinon en texte. `7 / 2`
  vaut 3,5 et `SUM` d'entiers est un entier. Dans un tri, une variable sans valeur passe la
  première.
- **Dates et décalages** : deux `xsd:date` se comparent par l'instant où leur jour commence
  (`op:date-equal`). `"2026-12-23+01:00"` et `"2026-12-23+02:00"` sont donc deux jours
  différents, que la base garde, rend et trie comme tels. Sans décalage, un jour se compare
  comme s'il était en UTC, règle que suivent aussi les heures et les instants. C'est une
  convention d'Obrain : XML Schema ne donne pas d'ordre dans ces cas
  (`docs/LIMITES-v0.0.1.md`). Un jour qui écrit son décalage sort en texte, décalage compris ;
  `xsd:date(…)` garde celui de l'instant.
- **Changement visible** : `GRAPH ?g` ne lit plus le graphe par défaut, qui n'a pas de nom.
- **Changement visible, erreurs nouvelles** : ces formes rendaient une fausse réponse, ou rien.
  `FROM`, `SERVICE`, une fonction inconnue, `BNODE("x")`, un préfixe non déclaré, une variable
  qui n'est ni une clé du `GROUP BY` ni dans un agrégat, une variable dans un `… DATA`, un
  paramètre du nom d'une variable (SPARQL n'en a pas).
- **Ajouté** : une lecture SPARQL s'annule, et s'arrête à l'échéance de `with_query_timeout`, au
  milieu d'une jointure, d'un tri, d'un agrégat ou d'un chemin. Une écriture va au bout.
- **Données déjà écrites** : un littéral que `INSERT DATA` a écrit sans son type ni sa langue
  reste ainsi. Le réécrire le corrige.
- **Plus rapide** : chaque requête relisait toute la base, pour des statistiques que rien
  n'utilisait. Sur 70 000 triplets, quinze requêtes simples passent de 140 à 290 ms à 5 à 52 ms.

### Une sous-requête lit la ligne qui la joue (obrain#525)

`EXISTS { … }`, `COUNT { … }` et une compréhension de motif étaient traduits seuls. Une
variable externe que leur motif ne lie pas y valait NULL : `MATCH (a:A), (c:C) WHERE
EXISTS { MATCH (a)-[:R]->(b) WHERE b.x = c.x }` ne trouvait rien, sans erreur.

- **Corrigé, Cypher et GQL** : une sous-requête qui lit une telle variable part de la
  ligne externe, dans un `WHERE`, un `WITH` ou un `RETURN`, emboîtée ou non. Une
  compréhension dont plusieurs nœuds viennent de la ligne n'est plus refusée (#368). Un
  motif qui finit sur un nœud de la ligne (`(c)-[:R]->(a)`) en repart à rebours : il ne
  balaie pas tous les `c` à chaque ligne.
- **Corrigé, optimiseur** : un `WHERE` à sous-requête reste au-dessus de la clause qui lie
  ses variables (`MATCH (a)-[:R]->(b) WHERE EXISTS { (b)-[:S]->() }`).
- **Corrigé, planificateur** : `WHERE COUNT { … }` confondait deux lignes externes
  identiques. Une propriété de motif qui vient de la ligne (`MATCH (a)-[:R]->(b {x: c.x})`,
  `a` et `c` déjà liés) trouve ses nœuds.
- **Changement visible** : sur une variable NULL, `EXISTS { (b)-->() }` vaut faux et `COUNT`
  vaut 0, comme pour tout autre motif ; ils valaient NULL, et `NOT EXISTS` perdait la ligne.
- **Changement visible** : une compréhension de motif ne passe plus deux fois par la même
  relation, comme un `MATCH` (#182).

### Cypher déroule une compréhension de motif dans `UNWIND` (#588)

`UNWIND [(a)-[:R]->(b)-[:R]->(c) | c.id] AS x` calcule la liste sur chaque
ligne d'entrée, comme dans un `WITH`. Les valeurs répétées restent présentes
et une liste vide ne produit aucune ligne.

### Le `WHERE` d'un `OPTIONAL MATCH` ne retire plus de lignes (obrain#509)

Ce `WHERE` fait partie du motif optionnel : sans correspondance qui le satisfasse, la ligne
de gauche reste, complétée de NULL. Ce n'était vrai que s'il ne lisait que des variables
neuves du motif. `MATCH (a:A) OPTIONAL MATCH (a)-[:R]->(b) WHERE a.city = 'NYC'` perdait les
`a` d'une autre ville, sans erreur.

- **Corrigé, Cypher et GQL** : le motif et son `WHERE` se traduisent ensemble. S'ils lisent
  une variable de la ligne que le motif ne lie pas, ils sont joués pour chaque ligne.
- **Corrigé** : une propriété du motif qui vient de la ligne (`OPTIONAL MATCH
  (a)-[:R]->(b {x: c.x})`) trouve ses nœuds, et une compréhension de motif de ce `WHERE`
  peut partir d'une variable de gauche, ce qui était refusé.
- **Changement visible** : une requête qui comptait sur l'ancien filtre rend plus de lignes.
  L'écrire dans un `WITH … WHERE`, ou en GQL dans un `FILTER`, qui reste un filtre de lignes.
- **Plus rapide** : `OPTIONAL MATCH (z:Y) WHERE z.k = a.k` passe par l'index de `k`. Pour
  8 000 lignes, 33 ms au lieu de 38 s.

### `ORDER BY` accepte toute expression (obrain#540)

- **Corrigé, Cypher et GQL** : une clé calculée échouait avec une erreur interne (`ORDER BY
  i * -1`, `ORDER BY toUpper(a.nom)` après un agrégat, `WITH a ORDER BY toUpper(a.nom)`), ou
  valait NULL partout et ne triait rien. Une clé lit maintenant ce que la clause rend et, sauf
  après un `DISTINCT` ou un agrégat, ce qu'elle lit.
- **Ajouté** : une clé peut porter un agrégat que la clause ne rend pas (`RETURN a.g, count(*)
  ORDER BY max(a.x)`), ou une sous-requête (`ORDER BY COUNT { (a)-->() }`).
- **Corrigé** : une clé de tri ne sort plus comme une colonne de plus.
- **Changé** : une clé hors de portée est une erreur de la requête, qui la nomme. C'était une
  erreur interne, ou un tri qui n'ordonnait rien.
- **Performance** : sous un `LIMIT`, seules les lignes gardées se projettent.

### Une sous-requête répond la même chose partout où on l'écrit (obrain#565)

- **Corrigé, planificateur** : `WHERE a.v = 3 OR EXISTS { … }` devenait une union dédoublonnée.
  Les lignes en double se perdaient, et chaque branche rejouait ce qui précède, **écritures
  comprises** : un `CREATE` ou un `SET` placé avant s'appliquait deux fois. La sous-requête est
  maintenant calculée dans une colonne, sous un `OR`, un `XOR`, un `NOT` ou un `CASE`.
- **Corrigé** : un raccourci ne retenait d'un motif que son départ, son sens et ses types. À
  certaines places, `EXISTS { MATCH (a:Z)-->() }`, `(a)-[:R*2]->()` et `(:B)-->()` répondaient
  comme `(a)-->()`, ou NULL.
- **Corrigé** : dans `SET`, `CREATE`, `MERGE`, `FOREACH`, `UNWIND` et un agrégat, `EXISTS { MATCH
  (a)-[:R]->(b) }` ignorait que `b` est déjà lié, et répondait « `a` a-t-il une relation `:R` ? ».
  **Une propriété calculée ainsi est à reprendre.**
- **Ajouté** : une sous-requête part de l'élément d'une liste, ou y mène (`any(x IN nodes(p) WHERE
  EXISTS { MATCH (x)-->() })`). Elle répondait toujours faux, ou 0.
- **Changement visible** : à ces places, un motif plus long qu'un saut nu est une erreur, qui
  propose de le calculer dans un `WITH`.
- **API, `obrain-core`** : `FilterExpression::ExistsSubquery` et `CountSubquery` portent un
  `SubqueryHop`.

### Une clause lit après toutes les écritures qui la précèdent (obrain#522)

- **Corrigé, Cypher et GQL** : `MATCH (x)-[:S]->(b) SET b.t = x.k RETURN count(DISTINCT b.t)`
  rendait 2 au-delà de 2 048 lignes. Une projection, un filtre, un tri ou un agrégat lisait ce
  que le lot en cours avait écrit, pas la dernière valeur.
- **Corrigé** : une chaîne de deux relations ou plus lit celles que la clause d'avant crée.
- Les lignes attendent alors en mémoire. Quand chaque entité n'a qu'une ligne
  (`MATCH (n:X) SET n.t = 1 RETURN n.t`), le flux reste au fil de l'eau.
- **Mémoire** : `LOAD CSV … CREATE` ne garde plus tout le fichier en mémoire.

### `CALL { … }` : un corps sans `RETURN` garde les lignes (obrain#518)

- **Corrigé, Cypher et GQL** : `MATCH (a) CALL { WITH a MATCH (b) SET b.vu = 1 } RETURN count(a)`
  comptait une ligne par `b`, et zéro sans aucun `b`. La ligne externe ressort une fois.
- **Ajouté, Cypher** : `MERGE`, `DELETE`, `REMOVE`, `FOREACH`, `LOAD CSV` et un `CALL` emboîté
  dans un `CALL { … }`.
- **Changement visible, Cypher** : `CALL { WITH a, a.k AS k … }` est refusé. `k` était laissé de
  côté sans erreur.

### GQL : `VALUE { … }` se calcule pour sa ligne (obrain#525)

- **Corrigé** : `VALUE { MATCH (a)-[r:R]->(b) RETURN sum(r.w) }` rendait la même somme pour toutes
  les lignes, et `RETURN b.x` multipliait les lignes. Le corps part maintenant de la ligne, et rend
  NULL s'il n'a rien.
- **Changement visible** : un corps qui rend plusieurs lignes est une erreur. La choisir par
  `LIMIT 1`, ou les agréger.
- **Ajouté** : `VALUE` dans un `WHERE`, un `WITH`, un `ORDER BY` ou une expression ; un corps avec
  `WITH`, `FOR` ou sans `MATCH`.

### Une clé souvent réécrite se lit sans parcourir sa chaîne (obrain#510)

- **Corrigé, substrat** : lire une propriété d'un nœud dont une clé a été réécrite 50 000 fois
  prenait 1,3 ms, quelle que soit la clé lue. Il faut 7 µs.
- Les chaînes de plus de quatre unités ont un résumé, en mémoire, dès leur deuxième lecture en
  entier. Leur taille totale est bornée à 16 Mio. Le format sur disque ne change pas.
- Une lecture ou une écriture ordinaire coûte la même chose qu'avant.

### Un nombre n'est plus lu comme le nœud de même identifiant (obrain#568)

`UNWIND [1, 2] AS x RETURN x.n` rendait la propriété `n` des nœuds 1 et 2, que la requête ne
désigne pas, sans erreur. `labels(x)`, `keys(x)`, `properties(x)`, `type(x)` et `x:P` aussi.

- **Corrigé, Cypher et GQL** : sur une variable dont le plan prouve qu'elle est une valeur, ces
  lectures donnent NULL, comme elles le faisaient déjà sur un texte ou un nombre à virgule.
- **Changement visible** : `MATCH (p) WITH id(p) AS p RETURN p.n` rend NULL. Garder le nœud
  (`WITH p`), ou le retrouver par `MATCH (q) WHERE id(q) = p`.
- **Changement visible** : un motif qui part d'une valeur, d'une relation ou d'un chemin est
  refusé partout, comme dans un `MATCH` : `UNWIND $cles AS x MATCH (x)-->(y)`, `OPTIONAL MATCH`,
  `EXISTS`, `COUNT`, le corps d'un `CALL`.
- **Corrigé** : `properties(carte)` rend la carte, et `carte {.*}` la copie. Ils valaient NULL et
  une carte vide.
- **Corrigé** : `ORDER BY` lit après toutes les écritures qui précèdent sa clause (#522).

### GQL : `ANY`, `SHORTEST k` et leurs groupes rendent le bon nombre de chemins (obrain#569)

- **Corrigé** : `ANY` et `ANY k` rendaient tous les chemins, et `SHORTEST k`, `SHORTEST k GROUPS`
  un seul. Chacun choisit maintenant ses chemins pour chaque couple de bouts.
- **Ajouté** : `MATCH p = ANY SHORTEST (a)-[:R*]->(b)`, la forme de la norme et de la
  documentation ; un mode (`SHORTEST 2 SIMPLE`), `PATHS` et `GROUP` après un préfixe ; une longueur
  minimale (`ANY (a)-[:R*3..]->(b)`).
- **Corrigé, Cypher et GQL** : `-[r:R*]->` lie `r` aussi sous un préfixe et dans `shortestPath`.
- **Corrigé, optimiseur** : `MATCH p = shortestPath((a:P)-[*]->(b:P)) WHERE a.nom = 'x'` filtre `a`
  avant la recherche, et non après avoir relié tous les nœuds deux à deux.
- **Changement visible** : un préfixe ne vaut que pour son motif, plus pour toute la clause. `ANY`
  sur un motif à plusieurs relations est refusé, au lieu d'être laissé de côté. Sous `ANY SHORTEST`
  et `ALL SHORTEST`, un nœud est relié à lui-même par une boucle du graphe, comme sans préfixe.

### Atomicité des propriétés sous `kill -9` (obrain#164)

- Un `SET` / `REMOVE` sur un nœud ou une arête EXISTANT, fait dans une
  transaction jamais commitée, réapparaissait après un `kill -9` : valeur courte,
  valeur longue (blob), vecteur et retrait, servis avec leur valeur non commitée
  (mesuré : 20/20 par cas sur main, lecteur `open_read_only` et écrivain qui
  rouvre, base neuve ou flushée). Cause : les octets sont écrits en place dans la
  chaîne v2 et les colonnes, et survivent au processus ; le journal d'annulation
  était en mémoire seulement. Le constat de l'issue (rejeu des trames sans
  `TxCommit`) n'était pas la cause : la valeur reste servie quand on retire ces
  trames du WAL.
- **Corrigé** : trame `TxProprieteAvant` (0x59, valeur d'avant) écrite avant
  l'écriture, `TxAnnulee` (0x5A) au `rollback` ; à l'ouverture, les propriétés
  d'une transaction en vol sont restaurées (écrivain exclusif, lecteur dans ses
  zones privées). Le checkpoint ne tronque pas une telle transaction. 0/20 après.
- Coût : une trame par `SET`/`REMOVE` transactionnel d'une entité préexistante (auto-commit compris : c'est une transaction implicite), qui porte la valeur d'avant ; mesuré au WAL pour un `SET` en auto-commit : valeur courte 40 → 119 o, valeur de 585 o 682 → 1 340 o, vecteur de dimension 16 199 → 334 o. Les créations (`INSERT`) n'en écrivent pas.
- **Format** : un binaire antérieur refuse un WAL qui contient 0x59/0x5A
  (`WalOpcodeInconnu`) : checkpoint forcé avec le binaire récent avant tout
  downgrade.
- Corrigé après relecture (rouge puis vert) : une écriture hors transaction
  acquittée pendant une transaction en vol n'est plus défaite à l'ouverture
  (marqueur `TxProprieteAvant` de la transaction `SYSTEM`) ; un scellement de
  commit échoué laisse la transaction suivie ; un écrivain partagé ne déclare
  plus de valeur d'avant (il bloquait le checkpoint des pairs). Mode `Group` :
  voir `docs/LIMITES-v0.0.1.md`.
- Reste ouvert (mesuré, même famille) : labels ajoutés/retirés et suppressions
  d'entités préexistantes dans une transaction non commitée survivent au `kill -9`.

### Durabilité des vecteurs (obrain#120)

- Un vecteur acquitté puis perdu dans un `kill -9` avant flush disparaissait,
  pour le lecteur `open_read_only` comme pour l'écrivain qui rouvre (mesuré :
  0/39 sur base neuve, 100/139 sur base flushée à 100 nœuds) : le WAL ne portait
  qu'un marqueur `VecColumnWrite`, et l'en-tête de colonne comme sa spec au
  dictionnaire ne deviennent durables qu'au flush.
- **Corrigé** : trame WAL `VecColumnSet` (0x2B, vecteur compris), écrite après la
  colonne par le chemin unitaire et par `ecrire_vecteurs_en_lot`, rejouée par
  `merge_wal_inline_props` comme `BlobColumnWrite` (écrivain exclusif ; lecteur
  dans ses zones privées). Après : 39/39 et 139/139, exacts.
- Coût mesuré : 4 o × dimension + 53 o + nom de clé par écriture dans le WAL (+120 o en dimension 16, +1 592 o en 384).
- **Format** : un binaire antérieur s'arrête sur l'opcode 0x2B (refus nommé
  depuis le 07/11) : checkpoint forcé avec le binaire récent avant tout
  downgrade.

### Durabilité des valeurs longues (obrain#120)

- Une valeur de plus de 256 octets (chaîne, octets, routée en colonne blob) n'était
  pas couverte par le WAL : un commit acquitté ne la protégeait pas d'un `kill -9`
  (mesuré : 0/40 relues), et une réécriture non flushée suivie d'un ajout faisait
  relire à un nœud les octets d'un autre (mesuré : 40/40 contaminés).
- **Perte, corrigée pour l'écrivain exclusif** : deux trames WAL `BlobColumnWrite`
  (valeur comprise) et `BlobColumnClear`, rejouées à la réouverture sur la fenêtre
  post-flush par un écrivain exclusif. Un écrivain en écriture PARTAGÉE ne rejoue
  pas (l'arène est à ses pairs) : une valeur longue qu'il a acquittée se perd
  encore au `kill -9` avant flush (limite, `docs/LIMITES-v0.0.1.md`).
- **Contamination à la REPRISE après un arrêt, corrigée** : l'écrivain qui rouvre une
  colonne recalcule la fin d'arène comme le maximum de `offset + len` de l'index
  (`BlobColumnWriter::create`). Une écriture de colonne restée sans trame — kill
  entre la colonne et la trame, valeur au-delà du plafond, écriture partagée — ne
  se fait plus écraser par l'ajout suivant. Trouvé par la relecture de #123. Ne
  couvre PAS deux écrivains VIVANTS en écriture partagée, qui gardent chacun leur
  fin d'arène en cache et s'écrasent toujours (limite ouverte, `docs/LIMITES-v0.0.1.md`,
  ligne « arène des blobs »). Une entrée d'index écrite au-delà de `n_slots` sans
  sync est protégée mais pas effacée : si un slot plus haut est écrit, elle
  redevient lisible avec sa dernière valeur (testé).
- Tests : `obrain-engine/tests/blob_hors_wal_kill9.rs` (6 scénarios `kill -9` et 2
  limites verrouillées), `blob_column::tests` (arrêt sans sync puis ajout).
- Plafond : une valeur de plus de 32 Mio n'est pas journalisée, donc perdue au
  `kill -9` avant flush ; elle ne contamine plus aucun autre nœud (limite
  verrouillée).
- Compatibilité descendante, décision : **pas de bump de version** du format. Un
  binaire qui connaît le refus d'opcode inconnu (depuis be927bd5, 07/11/2026)
  REFUSE d'ouvrir une base portant des trames 0x29/0x2A en nommant l'opcode
  (`WalOpcodeInconnu`), sans rien modifier ; un binaire antérieur au 07/11
  s'arrête à la première comme sur une frontière de crash. Ne pas rétrograder
  après écriture.

### Contraintes d'unicité composites (PR #99) — changements visibles

- **`UNIQUE (a, b)` porte sur le tuple**, pas sur chaque colonne (jusqu'ici : « a unique ET b
  unique », qui refusait des lignes légitimes). `NODE KEY` idem.
- **Les contraintes sont persistées** (`substrate.typecat`) et rechargées à l'ouverture ; elles
  ne se rejouaient pas au démarrage. Nouveau champ JSON `constraint_names` (lecture compatible
  dans les deux sens, voir la description de la PR), nouveau champ `implicit` (idem).
- **`DROP CONSTRAINT <nom>` retire réellement la contrainte** (c'était un no-op) ; `SHOW
  CONSTRAINTS` liste les contraintes (nom, nature, label, propriétés) au lieu d'une table vide.
- **Redéclaration idempotente** ; sans `IF NOT EXISTS`, redéclarer une contrainte équivalente est
  maintenant une erreur : `Constraint already exists: an equivalent unique constraint '<nom>' is
  declared on :<label> (<colonnes>)` (auparavant : « Created » et une copie de plus).
  Le nom d'une contrainte déjà prise par une AUTRE : `Constraint already exists: the name '<nom>'
  designates another constraint`. `DROP CONSTRAINT` d'un nom inconnu : `Constraint not found:
  <nom>` (sauf `IF EXISTS`).
- **Nom par défaut** d'une contrainte sans nom : `<label>_<nature>_<colonnes>` (ex. `T_unique_a_b`),
  le même à la création et à la réparation d'une base ; `EXISTS` et `NOT NULL` ont la nature
  `not_null`. Si une colonne contient `_`, une empreinte des colonnes est ajoutée
  (`T_unique_a_b_3f0c1a`) pour que `UNIQUE (a, b)` et `UNIQUE (a_b)` ne partagent pas un nom.
- **`CREATE CONSTRAINT` qui ne peut pas être persistée échoue** (au lieu de « Created » puis une
  contrainte qui disparaît au redémarrage) ; le DDL est refusé en lecture seule ; un
  `substrate.typecat` illisible fait échouer la déclaration au lieu d'être réécrit.
- **`CREATE [OR REPLACE] NODE TYPE` conserve les contraintes** du type ; sur un type créé
  implicitement par `CREATE CONSTRAINT`, il le complète.
- **`CREATE CONSTRAINT` sur des données qui violent déjà la contrainte est refusé**, en nommant
  un doublon (deux nœuds et leurs valeurs) ou le membre absent ; auparavant « Created » et les
  doublons restaient. Liste complète des doublons d'une contrainte envisagée :
  `ObrainDB::verifier_contrainte_hypothetique` ; état de toutes les contraintes déclarées sur les
  données : `ObrainDB::verifier_contraintes`.
- **L'unicité reconnaît les doublons que le langage tient pour égaux** : `5` et `5.0`, deux chaînes
  date-heure du même instant dans deux fuseaux, une chaîne de plus de 256 octets (rangée en colonne
  blob, jamais dans l'index d'égalité), sur une colonne seule comme dans un tuple, dans les deux
  ordres d'insertion et de déclaration. La règle est en un seul endroit
  (`SubstrateStore::index_borne_les_porteurs`) : l'index ne borne les candidats que si la classe
  d'égalité est la clé, que la valeur est de celles que l'index reçoit, que la clé est enregistrée et
  que l'index est bâti ; sinon balayage du label (O(label) : mesuré ×800 à 100 000 nœuds pour un tuple
  tout entiers, voir `docs/LIMITES-v0.0.1.md`). L'import en lot, qui n'alimente pas les index, retire
  leurs marqueurs : ils sont rebâtis au prochain usage. Nouvelle méthode de trait
  `GraphStore::find_nodes_by_properties_for_label` (défaut : balayage du label).
- **Coût du contrôle d'un tuple indépendant de l'ordre des colonnes** : la recherche par
  propriétés résout par la condition indexée la plus sélective, plus par la première déclarée
  (`UNIQUE (a, b)` avec `a` à deux valeurs coûtait 30 fois `UNIQUE (b, a)`).
- **NON couvert par cette version** (chemins traités par la PR empilée « unicité sur tous les
  chemins ») : l'ajout de label `SET n:T` n'est pas contrôlé ; l'API directe du store et
  `bulk_import*` n'appliquent aucune contrainte ; deux `INSERT` concurrents du même tuple peuvent
  passer tous les deux. Sur une base construite par `ObrainDB::with_store` (store externe), une contrainte
  n'est pas durable (journalisé). Voir `docs/LIMITES-v0.0.1.md`.
- **Rupture d'API (crate `obrain-core`)** : le trait public `ConstraintValidator` perd
  `check_unique_node_property(labels, key, value)` au profit de
  `check_unique_node_properties(labels, properties, exclude)` (jeu de propriétés effectivement
  écrit, nœud mis à jour à exclure) ; nouvelle méthode `unique_constrained_properties(labels)`
  (défaut : aucune). Tout implémenteur externe doit s'adapter.

### Contraintes d'unicité composites (PR #99) — changements visibles

- **`UNIQUE (a, b)` porte sur le tuple**, pas sur chaque colonne (jusqu'ici : « a unique ET b
  unique », qui refusait des lignes légitimes). `NODE KEY` idem.
- **Les contraintes sont persistées** (`substrate.typecat`) et rechargées à l'ouverture ; elles
  ne se rejouaient pas au démarrage. Nouveau champ JSON `constraint_names` (lecture compatible
  dans les deux sens, voir la description de la PR), nouveau champ `implicit` (idem).
- **`DROP CONSTRAINT <nom>` retire réellement la contrainte** (c'était un no-op) ; `SHOW
  CONSTRAINTS` liste les contraintes (nom, nature, label, propriétés) au lieu d'une table vide.
- **Redéclaration idempotente** ; sans `IF NOT EXISTS`, redéclarer une contrainte équivalente est
  maintenant une erreur : `Constraint already exists: an equivalent unique constraint '<nom>' is
  declared on :<label> (<colonnes>)` (auparavant : « Created » et une copie de plus).
  Le nom d'une contrainte déjà prise par une AUTRE : `Constraint already exists: the name '<nom>'
  designates another constraint`. `DROP CONSTRAINT` d'un nom inconnu : `Constraint not found:
  <nom>` (sauf `IF EXISTS`).
- **Nom par défaut** d'une contrainte sans nom : `<label>_<nature>_<colonnes>` (ex. `T_unique_a_b`),
  le même à la création et à la réparation d'une base ; `EXISTS` et `NOT NULL` ont la nature
  `not_null`. Si une colonne contient `_`, une empreinte des colonnes est ajoutée
  (`T_unique_a_b_3f0c1a`) pour que `UNIQUE (a, b)` et `UNIQUE (a_b)` ne partagent pas un nom.
- **`CREATE CONSTRAINT` qui ne peut pas être persistée échoue** (au lieu de « Created » puis une
  contrainte qui disparaît au redémarrage) ; le DDL est refusé en lecture seule ; un
  `substrate.typecat` illisible fait échouer la déclaration au lieu d'être réécrit.
- **`CREATE [OR REPLACE] NODE TYPE` conserve les contraintes** du type ; sur un type créé
  implicitement par `CREATE CONSTRAINT`, il le complète.
- **`CREATE CONSTRAINT` sur des données qui violent déjà la contrainte est refusé**, en nommant
  un doublon (deux nœuds et leurs valeurs) ou le membre absent ; auparavant « Created » et les
  doublons restaient. Liste complète des doublons d'une contrainte envisagée :
  `ObrainDB::verifier_contrainte_hypothetique` ; état de toutes les contraintes déclarées sur les
  données : `ObrainDB::verifier_contraintes`.
- **L'unicité reconnaît les doublons que le langage tient pour égaux** : `5` et `5.0`, deux chaînes
  date-heure du même instant dans deux fuseaux, une chaîne de plus de 256 octets (rangée en colonne
  blob, jamais dans l'index d'égalité), sur une colonne seule comme dans un tuple, dans les deux
  ordres d'insertion et de déclaration. La règle est en un seul endroit
  (`SubstrateStore::index_borne_les_porteurs`) : l'index ne borne les candidats que si la classe
  d'égalité est la clé, que la valeur est de celles que l'index reçoit, que la clé est enregistrée et
  que l'index est bâti ; sinon balayage du label (O(label) : mesuré ×800 à 100 000 nœuds pour un tuple
  tout entiers, voir `docs/LIMITES-v0.0.1.md`). L'import en lot, qui n'alimente pas les index, retire
  leurs marqueurs : ils sont rebâtis au prochain usage. Nouvelle méthode de trait
  `GraphStore::find_nodes_by_properties_for_label` (défaut : balayage du label).
- **Coût du contrôle d'un tuple indépendant de l'ordre des colonnes** : la recherche par
  propriétés résout par la condition indexée la plus sélective, plus par la première déclarée
  (`UNIQUE (a, b)` avec `a` à deux valeurs coûtait 30 fois `UNIQUE (b, a)`).
- **Unicité sur tous les chemins** : l'ajout de label `SET n:T` est contrôlé ; deux `INSERT`
  concurrents du même tuple ne passent pas tous les deux ; `5` / `5.0` et deux écritures d'un
  même instant sont le même tuple (clé d'index canonique). L'API directe du store et
  `bulk_import*` restent hors contrainte par contrat (`ObrainDB::verifier_contraintes()` après
  coup). Sur une base construite par `ObrainDB::with_store` (store externe), une contrainte n'est
  pas durable (journalisé). Voir `docs/LIMITES-v0.0.1.md`.
- **Rupture d'API (crate `obrain-core`)** : le trait public `ConstraintValidator` perd
  `check_unique_node_property(labels, key, value)` au profit de
  `check_unique_node_properties(labels, properties, exclude)` (jeu de propriétés effectivement
  écrit, nœud mis à jour à exclure) ; nouvelle méthode `unique_constrained_properties(labels)`
  (défaut : aucune). Tout implémenteur externe doit s'adapter.

### Batterie exhaustive (V1-EXHAUSTIF) — ce que `--all-features` a révélé

- Interblocage déterministe de `CALL` cognitif `bootstrap` (`create_synapse_slots_batch`
  gardait le verrou du substrat que `write_edge` reprend) : corrigé.
- Un second `ObrainDB` inscriptible sur la même base dans le même processus était
  accepté : refusé désormais (lecture seule toujours permise).
- Feature `temporal` non fonctionnelle sous substrat, feature `rdf` non persistante :
  documentées dans `docs/LIMITES-v0.0.1.md`, non corrigées.
- Les tests de défauts connus passent de la feature `defauts-connus` au cfg
  `defauts_connus` (`RUSTFLAGS="--cfg defauts_connus"`), pour que `--all-features`
  ne les joue plus ; la CI joue maintenant `cargo test --workspace --all-features`.
- `detailed_stats().edge_type_count` comptait un type de plus que ceux créés (tests
  `database_api`, morts depuis que `cypher` n'est plus par défaut) : voir ci-dessous.

### Limite mesurée (V1-T2B)

- Écriture multi-processus : le LSN d'un écrivain préempté plus de 25 ms peut
  être inexact (frame posée après celle du successeur qui l'a pris pour mort) ;
  zéro perte, EOF exact. `t2b`/`t2c` ré-ignorés avec la mesure (3/172 à 25 ms,
  4/31 à 100 µs), exécutés par `mesures.yml`. Détail : `docs/LIMITES-v0.0.1.md`.

Première version destinée à être publiée. Le numéro du workspace est `0.0.1`
depuis des mois ; les tags `v0.5.x` du dépôt viennent de l'amont GrafeoDB et
l'entrée `[0.2.0]` plus bas est un héritage du fork — aucune des deux n'est une
release d'Obrain. Cette entrée est la première qui en soit une.

### Intégrité des données (mesuré, test rouge sur `main` e11bdd2a puis vert)
- **Transactions en vol au rejeu** : un processus qui disparaissait (`kill -9`)
  avec une transaction OUVERTE laissait ses nœuds et arêtes publiés à la
  réouverture (50/50 mesurés). Le WAL porte désormais des frontières de
  transaction (`TxNoeudEnAttente` 0x56, `TxAreteEnAttente` 0x57, `TxCommit`
  0x58) et le rejeu écarte ce qui n'a jamais été scellé. Test :
  `obrain-engine/tests/durabilite_commit_kill9.rs`.
- **Commit scellé et `fsync`** : `Session::commit()` pose un marqueur de commit
  et, en `SyncMode::EveryCommit` (le défaut), attend le `fsync` — un commit
  acquitté survit à une coupure de courant, pas seulement à un `kill -9`.
  `SyncMode::Group` reste opt-in et sans minuterie (doc corrigée).
- **Commit refusé** : un conflit de validation laissait les entités de la
  transaction allouées sur disque (invisibles en mémoire, de retour après
  réouverture). Le rembobinage a lieu avant le vidage des empreintes, comme
  pour `ROLLBACK`. Test : `obrain-engine/tests/echec_commit_rembobinage.rs`.
- **Sidecar de propriétés** : un `substrate.props` d'une autre version ou
  corrompu était lu comme VIDE (warn) puis écrasé au flush suivant. C'est une
  erreur d'ouverture, désormais.

### Fonctionnalités rendues vraies (mesurées par `crates/obrain/tests/readme_examples.rs`)
- Procédures nouvelles : `astar(source, target)`, `triangle_count`, `k_core` (alias de
  `kcore`), `jaccard`, `cosine_similarity`, `adamic_adar` (raccourcis de `similarity`).
- Sept algorithmes implémentés mais jamais enregistrés deviennent appelables :
  `personalized_pagerank`, `stable_communities`, `irreducible_kernel`,
  `spectral_embedding`, `heat_kernel_diffusion`, `hilbert_features`,
  `subgraph_contraction` (clé du registre normalisée sans le préfixe `obrain.`).
- Features `cognitive` / `cognitive-full` sur le crate `obrain` ; les UDF
  `obrain.energy`, `obrain.risk`, `obrain.synapses` sont enregistrées à la
  construction du moteur cognitif ; le parseur GQL accepte les noms de fonction
  qualifiés (`obrain.energy(id(n))`).

### Format on-disk
- Format du répertoire substrat figé à la version 3 ; `docs/rfc/substrate/
  format-spec.md` § 0 décrit l'état réel ; fixture de référence
  `obrain-engine/tests/golden/v3-mini` verrouillée par `format_fige_v3.rs`.
- Suppression du module orphelin (non compilé) du format mono-fichier
  `.obrain` (`obrain-adapters/src/storage/file`).

### Plateformes
- macOS : un refus de verrou nomme le processus détenteur (`lsof`), comme sur
  Linux (`/proc`).

### CI
- Actions épinglées par SHA, `permissions: contents: read`, jobs : lint
  (cliquet clippy), tests, `--all-features` (compilation), MSRV, `cargo deny`,
  `cargo package` dans l'ordre de publication, macOS (tests d'intégrité).
- Chemins Codecov, Dependabot, Makefile et `ci-local.sh` débarrassés des
  références à `lab/grafeo` et à des bindings absents.

### Documentation
- `NOTICE` (attribution GrafeoDB, Apache-2.0) ; `repository` du manifeste
  pointe vers `obrain-db/obrain`.
- `docs/LIMITES-v0.0.1.md` : chaque limite connue, avec le test qui la
  verrouille. `scripts/check-links.sh` : plus aucun lien relatif cassé.
- README : voir la PR V1-README (fonctionnalités = celles que
  `crates/obrain/tests/readme_examples.rs` exécute).

## 2026-09-15 — LE FROID D'`/api/viz/arcs` CESSE D'ÊTRE PAYÉ PAR UNE REQUÊTE

*Constat de départ : « cette requête met plus de 3 s, toutes les requêtes de ce
type devraient être instantanées ». Le chiffre était exact, mais il ne désignait
pas ce qu'on croyait. Mesures sur le service 8432, `runtime-dev` (439 688 nœuds
/ 1 324 105 arêtes).*

### Le régime chaud était déjà instantané — c'est le froid qui coûtait

| régime | mesuré |
|---|---|
| cache chaud (clé rejouée) | **0,3–1,2 ms** |
| cache vide, store déjà ouvert | **2 050 ms** |
| cache vide **et** cache disque vide | **6 240 ms** ← les « >3 s » |

Deux causes, cumulées, et aucune n'était l'agrégat :

1. **Le cache disque vit dans `/tmp/obrain-viz-cache`**, effacé à chaque reboot —
   le service servi n'arme pas `OBRAIN_VIZ_CACHE_DIR`. La première visite après
   un redémarrage recalcule donc tout. *Action d'exploitation, aucun code :*
   pointer `OBRAIN_VIZ_CACHE_DIR` vers un chemin persistant.
2. **Le calcul était DANS le gestionnaire de requête.** Sur les 2 050 ms :
   agrégat utile ~700 ms, choix du rang ~400 ms, sondes d'existence des rangs
   ~800 ms, artefacts de build ~200 ms. Les quatre cinquièmes du coût étaient des
   **sondes** ne décrivant qu'une structure immuable.

### Ce qui change

- **`arcs_corps`** : le corps est extrait de `api_viz_arcs` en une fonction
  appelable HORS requête. La route ne fait plus que le tronquer (`tronquer_arcs`).
- **`prechauffer_les_arcs`** : l'agrégat du monde par défaut se pose au démarrage,
  en tâche de fond (`OBRAIN_PRECHO_ARCS_MS`, défaut 30 s ; `0` désarme), sur la
  forme exacte que le dashboard demande (palier `limit ≤ 1024`, rang automatique).
  Écrit dans les **mêmes** caches que la route, sans quoi il ne servirait à rien.
- **Moteur — `split(s, d)[k]` ne matérialise plus la liste.** L'idiome
  d'indexation de chemin de tout le dépôt construisait la `Vec<Value>` entière
  (une chaîne allouée par token) pour n'en lire qu'une position. Décomposition sur
  `runtime-dev`, par étage :

  | étage | avant | après |
  |---|---|---|
  | balayage des arêtes CALLS, `count(r)` | 80 ms | 80 ms |
  | + `a/b.qualified_name` | 340 ms | 340 ms |
  | + `split(a.qn,'.')[4]` | 640 ms | **470 ms** |
  | + `split(b.qn,'.')[4]` | 1 000 ms | **680 ms** |
  | + `GROUP BY sa, sb, count(r)` | 1 050 ms | **710 ms** |

  Le groupement — ce qu'on croit toujours être le coût — pèse **50 ms**. Ce qui
  pesait, c'est de payer 2,6 M découpages pour 439 688 nœuds distincts.

### Vérifications

- **Première visite, cache neuf** : 0,67 ms avec préchauffage contre 2,23 s sans,
  à code identique par ailleurs (deux instances isolées, même store).
- **Charge utile identique** : md5 `c2e4b973…` pour la production, l'instance
  préchauffée et l'instance froide — l'optimisation moteur ne change pas la
  réponse, à l'octet.
- **Sémantique de `split`** : `split_indexe_suit_la_voie_generale_sur_les_cas_limites`
  (séparateur vide, séparateur doublé, index négatif, hors bornes, argument non
  textuel, index calculé, non entier) — **56/56** sur `gql_05_chaines`, **870/870**
  sur `obrain-core`.

### Ce qui reste ouvert

- Les **autres paliers** (`limit > 1024`) et les **autres mondes** ne sont pas
  préchauffés : ils se paient à la demande, une fois.
- Le **premier `/api/viz/weave`** (~3,9 s) et les agrégats `type d'arête` /
  `labels(a)/labels(b) GROUP BY` restent lents — ils exigent d'écrire dans le
  moteur ou le substrat.
- Le **cache disque en `/tmp`** reste à déplacer côté exploitation (point 1).

## 2026-09-14 — SIX RÉGLAGES ARMÉS QUE LE BINAIRE SERVI NE LIT PAS, ET UNE GARDE POUR QUE ÇA SE VOIE

*Constat établi en tentant de débloquer la construction de l'index de trigrammes
sur le store vivant, comme le laissait ouvert `0794f2ac`. Le verrou nommé là
n'était pas le bon. Détail, mesures et réserves :
`docs/ECART-DEPLOIEMENT-LIGNES-2026-09-14.md`.*

### Le binaire servi n'est pas celui de ce tronc

- `md5sum` identique, à l'octet : le binaire du harness est celui de la lignée
  `feat/principal-natif-j5` (construit 13:22:56), pas celui du tronc. Le tronc
  ne peut même pas **ouvrir** les bases servies — elles sont en v3 depuis le
  14/09 12:29, il est resté en `SUBSTRATE_FORMAT_VERSION = 1`
  (`unsupported format version 3 (expected 1)`).
- La lignée j4 (12:33) a bien **fusionné** ce tronc — v3 **et** les réglages —
  mais j5 ne descend pas de j4 (75 commits d'écart), et **aucun binaire j4 n'a
  jamais été construit**.

### Ce qui est armé n'est pas ce qui est lu

- `strings` sur le binaire servi, contre l'environnement réel du processus :
  `OBRAIN_IAM`, `OBRAIN_IAM_ACCOUNT`, `OBRAIN_IAM_STORE`,
  `OBRAIN_TRIGRAMMES_DES_LA`, `OBRAIN_TRIGRAMMES_PERSISTER`,
  `OBRAIN_PREFIXE_INTERVALLE` — **six réglages armés, six inertes**.
- Trois preuves qui ne passent pas par `strings` : `nm` ne trouve **aucun**
  symbole `obrain_iam` (la lignée j5 n'a pas de chaîne IAM — `grep -c iam` sur
  son `viz_serve.rs` : 0) ; `/api/query` répond **200 sans identité**, là où
  `verif-chaine-iam.sh` exige 401 ; et le drop-in `trigrammes.conf` a été écrit
  **11 minutes après** la construction du binaire qu'il prétend régler.
- Le comportement mesuré n'a donc rien à voir avec ces réglages : sur le store
  **vivant**, `qualified_name CONTAINS` coûte 53,9 / 63,2 ms ; sur le store
  **statique** de la même famille, 0,54 / 0,47 ms — même processus, même code,
  même forme de requête. La zone de trigrammes sert l'un, pas l'autre.
- L'acte qui donnerait ses séries au store vivant (`obrain index rebuild`)
  n'est dans **aucun** chemin de redémarrage : absent de
  `scripts/entretien-bases.sh`, et ce script pointe sur un binaire v1.

### La garde

- **`scripts/verif-env-deployees.sh`** confronte ce qui est armé (environnement
  du processus servi, ou unité et drop-ins à défaut) à ce que le binaire lit.
  Elle accuse le binaire déployé (6 inertes, sortie 1) et blanchit celui du
  tronc (sortie 0) — c'est la mesure de l'écart, et de lui seul.

### Une mesure jetée, et pourquoi elle est écrite ici

Un relevé a affiché 936 µs / 157 µs / 143 µs là où les autres donnaient
170–300 ms. Il **ne s'est pas reproduit** (trois tentatives). Consigné parce
qu'un chiffre de cet ordre aurait suffi à conclure « résolu » — même famille que
la fausse alerte du 13/09, où une régression imaginaire venait d'une requête de
mesure modifiée entre deux campagnes.

## 2026-09-13 — ADMINISTRATION IAM : LES COMPTES DEVIENNENT ADMINISTRABLES, ET « SUPPRIMER » SE MET ENFIN À RETIRER

*Chantier mesuré sur des magasins d'identités jetables (`/tmp`) et un serveur
armé sur port libre — jamais sur 8432/8433 (vérifiés intacts après coup). Portes :
`scripts/acceptation-iam.sh` (bout en bout CLI + HTTP — **tout passe**) et
`cargo test -p obrain-iam --all-features` (**139 tests**). Détail complet :
`docs/ADMINISTRATION-IAM-2026-09-13.md`.*

### Le défaut trouvé en chemin : supprimer ne retirait aucun droit

- `delete_policy` et `delete_role` marquent `iam_status = "deleted"` depuis
  toujours, mais `node_to_policy` / `node_to_role` **ne lisaient jamais ce
  champ**. Or `evaluate_access` collecte les politiques **en passant par les
  rôles** : une politique ou un rôle « supprimé » **continuait d'accorder ses
  droits**. Mesuré par un test d'administration — après un retrait d'espace, la
  session dont l'espace venait d'être fermé **passait toujours**.
- Correctif : les deux fonctions rendent `None` sur `status == "deleted"` ;
  **statut absent ⇒ actif**, sinon les identités écrites avant le correctif
  seraient toutes invalidées. Deux tests de régression le tiennent
  (`store::tests::supprimer_une_politique_retire_le_droit`,
  `supprimer_un_role_retire_le_droit`).

### Une seule surface manquait, et elle manquait entièrement

- La bibliothèque portait déjà tout le CRUD ; **rien ne l'exposait** : l'exemple
  `amorcer_iam` créait un compte sans en permettre un second, le serveur ne
  servait que `login`/`logout`/`whoami`/`refresh`/`audit`, et aucune
  sous-commande `obrain iam` n'existait. Ajouter un collègue supposait d'écrire
  un programme.
- **Un noyau, trois surfaces** : `obrain-iam::admin` (opérations + garanties),
  `obrain iam` (hors bande, sur un fichier), et des routes HTTP + une page
  `/iam` (plafonnées par les droits de l'appelant).

### Trois garanties, chacune tenue par des tests

- **Le plafond se LIT, il ne se déclare pas.** `plafonnee_par_l_acteur` déduit le
  plafond des politiques de l'acteur dans le magasin — une surface qui le
  déclarerait elle-même pourrait se décrire plus large que ses droits. Défaut
  **fermé** : un acteur sans politique n'accorde rien.
- **Aucun verrouillage possible.** Le dernier administrateur actif ne se
  désactive pas, ne se dégrade pas, ne s'efface pas, et sa politique
  d'administration ne se supprime pas — trois chemins, tous gardés, et le verrou
  se débloque en promouvant un second compte.
- **Tout geste est tracé sur l'action qu'il a faite** (`iam:user:create`,
  `iam:user:disable`, …), avec l'**acteur** en principal et le **compte visé** en
  ressource.

### Le serveur : deux barrières, et un espace NOMMÉ

- Treize routes d'administration, toutes gardées par l'action `iam:admin` **au
  point de contrôle unique** qui couvrait déjà les routes de données — une route
  ajoutée demain est gardée sans qu'on y pense — **et** plafonnées sur les droits
  réels de l'appelant dans chaque gestionnaire. La seconde barrière ne fait pas
  confiance à la première.
- **Un espace nommé, jamais un défaut** : sans `espace=`, la route rend **400**.
  La juger sur l'espace par défaut du serveur reviendrait à trancher sur un
  espace que la requête ne vise pas. Mesuré : `401` sans jeton, `400` sans espace,
  `403` hors du plafond, `200` dedans.
- **`/api/iam/moi`** exige une identité mais aucun droit : on n'y lit que soi.
  C'est ce qui permet à la page `/iam` de savoir sur quel espace se juger au lieu
  de le deviner. La page est une **coquille sans données** — `/iam` n'étant pas
  sous `/api/`, une page qui rendrait la liste côté serveur serait **publique**.
- Les mutations ne passent pas par `GET` (mesuré : `405`), et **refusent**
  d'écrire sur un magasin d'identités ouvert en lecture seule plutôt que de
  répondre « fait » sans rien changer.

### On n'administre que ce qu'on détient

Le plafond limitait ce qu'on peut ACCORDER, pas ce qu'on peut ATTEINDRE : un
administrateur du seul espace `e1` pouvait désactiver ou effacer un compte qui ne
vit que dans `e2` — il n'obtenait pas `e2`, mais il en fermait l'accès. La portée
se vérifie désormais sur la **cible**, à un seul guichet par lequel passent
toutes les opérations publiques.

### Refus explicites, parce qu'ils comptent autant que les gestes

- `emettre_jeton` et `amorcer` **refusent** sur une administration plafonnée :
  fabriquer un jeton pour autrui contournerait la connexion, et l'amorçage pose
  `iam:admin`.
- Les noms suivent une **grammaire fermée** : `a/b` est refusé (« il sépare ou
  découpe un ORN ») plutôt que de courir après une liste noire.
- L'effacement RGPD exige `--oui` et refuse sans lui ; un jeton ou un mot de
  passe ne sont jamais relisibles — les listes rendent identifiant et échéance,
  jamais la valeur.

## 2026-09-13 — Le 8432 : LE TRANSPORT EST AU GOÛT DU JOUR, LA CHAÎNE MULTI-DIMENSION ABOUTIT, LA TRAÎNE SE VOIT

*Chantier mesuré sur le service vivant (`obrain viz serve`, store `runtime-dev`
≈ 412 773 nœuds) et sur instances isolées. Portes : `scripts/protocole-check.mjs`,
`scripts/vitesse-8432.mjs`, `scripts/projection-check.mjs`,
`scripts/fratrie-check.mjs`, `scripts/acceptation-8432.sh`. Détail complet et
chiffres traçables : `docs/8432-PROTOCOLE-ET-VITESSE-2026-09-13.md`.*

### Protocole : 14 échecs sur 15 → tout passe

- **Faille fermée** : `/app/../../…` servait **n'importe quel fichier lisible**
  (`200` + contenu), hors garde IAM, parce que le chemin était joint sans être
  assaini alors que la route *vendor* voisine portait la garde complète.
  Désormais **404**.
- **Compression négociée** (`gzip`, `Vary: Accept-Encoding`, jamais sur
  `text/event-stream`) : bundle **1 307 553 → 384 463 o sur le fil (−70,6 %)**,
  JSON d'API **580 o** au lieu de 14 192.
- **Keep-alive borné** (nombre de requêtes ET fenêtre d'inactivité), avec les
  **délais de lecture/écriture** posés — sans eux, garder une connexion ouverte
  transformerait un client immobile en fil et descripteur perdus. Les 352 sockets
  TIME-WAIT relevées au départ venaient de là.
- **`HEAD`** servi sans corps, **`Date`** sur toute réponse (RFC 9110 §6.6.1),
  **`ETag`/304**, `Allow:` sur les 405, **400** au lieu d'un silence qui fait
  pendre le client, `413`/`431`/`505` nommés.
- **SSE** : `retry: 2000`, battement de cœur, `X-Accel-Buffering: no` — et la
  fermeture VOULUE du flux, seule à délimiter sa fin (surtout pas de `chunked`,
  qui ferait pendre `scripts/chat-reprise-check.mjs` jusqu'à ses 180 s).
- HTTP/2 reste **écarté** dans ce binaire (« std-only », `TcpStream` nu, sans
  TLS ; h2c n'existe pas côté navigateur). La voie, si on la veut, est un frontal
  — et ce keep-alive est ce qui le rend possible.

### Vitesses : les postes mesurés, et ce qui tombe

| poste | avant | après |
|---|---|---|
| `/api/viz/arcs`, `top` neuf | **2 523-6 667 ms** pour 3 413 o | **~3 ms** |
| `/api/viz/space`, préfixe neuf | 586-2 025 ms | ouverture de base supprimée (`cached_ro`) |
| `/api/viz/subgraph` (2,2 Mo) | clone sous verrou | `Arc<str>` |
| cache disque | **1 821 fichiers / 36 Mo**, sans élagage | **407 entrées** |
| préchauffage de trigrammes | 1 propriété | **4 propriétés par monde** (visible en `warn!`) |

`arcs` payait l'agrégat de rang **trois fois** et indexait son cache par
`(store, top, limit)` : un `top` neuf repayait tout. L'agrégat est calculé à
`engine_limit` fixe puis tronqué, donc `top` ne change pas la réponse — la clé ne
le porte plus, **et la correction est vérifiée** : `top=16`, `48`, `220` rendent
les mêmes 73 arcs, dans le même ordre.

Restent lents, et c'est dit : le **premier** `/api/viz/weave` (~3,9 s) et les
agrégats moteur `type d'arête` (1 151-1 219 ms) et `labels(a)/labels(b) GROUP BY`
— ils exigent d'écrire dans le moteur ou le substrat.

### Chaîne multi-dimension : elle était complète dans UNE seule face

- **Le maillon d'ancrage ne relançait rien** dans la face par défaut : cliquer un
  groupe de la projection émettait **zéro** requête de graphe (`StageContinu`
  avait un centre codé en dur et ne lisait ni `centersAtom` ni
  `requestTokenAtom`). Réparé, avec coalescence de rafale : **6 clics → 1 requête**.
- **`projectAxes` levait `RangeError` vers 125 000 lignes** (`Math.min(...vals)`,
  dans le rendu, sur un endpoint sans borne) et construisait 8 000 groupes pour
  en afficher 16. Un parcours unique remplace les deux passes ; la construction
  est bornée à 64 groupes, avec `total`/`groupCount`/`hidden` **exacts** pour que
  les pourcentages ne mentent pas.
- **La traîne se voit et se parcourt** : « N groupes · K affichés · M masqués »,
  « tout voir » en liste **fenêtrée** (20 lignes DOM pour 157 groupes), filtre
  texte, et un clic rend la part (rang/part/effectif) en plus d'ancrer.
- Au-delà de 20 000 lignes, la projection **ne se lance plus d'office** : elle dit
  le nombre de lignes et propose « ajouter LIMIT 20000 » ou « projeter quand même ».
- Réseau : cache de résultats de requête (20 s), `fetchSubgraph` mémoïsé,
  recherche de fonctions débouncée (**2 requêtes pour 6 frappes**), activation à
  TTL réel (sondage toujours vivant à 1,20 s).
- Défaut trouvé en chemin : `?store=<X>` posait les ancres du store par DÉFAUT du
  serveur — un symbole Rust dans un store Linux, donc un `400` et une scène vide
  sans rien dire.

### Frères et sœurs : une seule règle de parenté, et elle est réparée

- La parenté se dérivait **deux fois**, par deux règles incompatibles qui
  divergeaient sur **la totalité des 15 106 qn portant `__file__`** : la puce de
  filtre comparait donc des étiquettes qu'elle ne pouvait structurellement jamais
  allumer. Une fonction canonique remplace les deux, et la puce **allume
  réellement** ses nœuds (mesuré : 1 964 nœuds sur 11 078).
- `Math.min(...a)` sur la phase « complet » (200 000 nœuds) levait `RangeError`
  **avalée en silence** : un seul parcours désormais (10,7 ms mesurés).
- L'index de fratrie (frères de parent, sœurs de communauté, co-fichiers,
  co-modules) dérive du graphe **déjà chargé**, sans requête supplémentaire.

### Le protocole de mesure fait partie du résultat

Trois instruments de ce chantier ont rendu des chiffres FAUX avant d'être
justes, et la leçon est écrite dans les scripts : **(1)** deux réponses HTTP se
suivent sans séparateur — une regex ancrée `^HTTP/1.1` en comptait une seule, et
j'ai failli déclarer cassé un keep-alive qui marchait ; **(2)** `fetch` dégonfle
lui-même, donc mesurer la compression par la taille du corps rend « aucun gain »
là où il est de 70 % ; **(3)** un nonce de cache en espaces de fin ne force une
exécution qu'**une fois** — relancer avec le même texte relit le cache et fait
passer 1 079 ms pour 1,2 ms. Enfin : mesurer l'interface pendant qu'un agent
édite `src/` est invalide, le veilleur (re)construit le bundle et la page se
recharge sous la sonde.

## 2026-09-13 — Le chat : une coupure est REPRISE, un `tool_call` n'est pas une réponse

*Défauts refusés par l'utilisateur, mesurés sur le chat du port 8432.*

### Le flux coupé est repris au lieu d'être annoncé incomplet

- **Cause mesurée** : `viz serve` est TUÉ en pleine réponse par un déploiement
  (journal systemd : `status=9/KILL`, 1 248 redémarrages comptés). La connexion
  SSE meurt, et la vue n'avait qu'un mot à écrire — « flux interrompu avant la fin
  — ce qui précède est incomplet ». Une panne de TRANSPORT devenait une réponse
  perdue.
- **Serveur** : `demander_stream` accepte une `reprise` (le texte déjà produit) ;
  le paramètre HTTP `deja` la transporte, borné à 8 000 caractères et par la QUEUE
  (le raccord se fait en fin de texte). Le tour rejoué n'offre AUCUN outil : il
  continue une prose, il ne rouvre pas une exploration.
- **Seconde cause, silencieuse et pire** : `post_sse` rendait `Ok` sur une
  fermeture de connexion — un flux de modèle coupé passait donc pour une lecture
  réussie, sans `finish_reason`, et le texte partiel se lisait comme une réponse
  complète. Ce cas est désormais nommé `flux_coupe`.
- **Vue** : toute coupure rouvre le flux avec le texte déjà affiché (quatre
  reprises au plus, le service redémarrant en ~2 s), et la reprise SE DIT. Au-delà,
  la cause est vérifiée auprès du serveur et un bouton « reprendre la réponse »
  relance à la main. La bannière d'inachevé a disparu du fichier.
- **Le raccord est déterministe** : le modèle tantôt CONTINUE (« …17, 1 » puis
  « 8, 19, 20 »), tantôt RÉGÉNÈRE (« 1, 2, 3, … 20 »). `raccord.ts` retire le
  préfixe déjà affiché (recouvrement ≥ 12 caractères) et, si la suite repart du
  début, la réponse entière REMPLACE le texte affiché — et la vue le dit.

### Un `tool_call` écrit dans le texte n'est jamais la réponse

- **Défaut mesuré** : après huit appels d'outils, un tour a produit ZÉRO appel dans
  le canal `tool_calls` et, à la place, le markup du gabarit écrit dans son
  raisonnement. Le moteur n'y voyait que du texte : il partait à l'écran comme
  « raisonnement », aucun outil n'était appelé, et la fin annoncée était `stop`.
- **Correctif** : `engine::ExtracteurAppels` sépare prose et markup morceau par
  morceau (le flux coupe les balises, y compris en leur milieu) et
  `outils::appels_du_texte` récupère les appels — deux syntaxes, fermeture
  manquante tolérée, jamais de prose prise pour un appel. Les appels récupérés sont
  EXÉCUTÉS, et si le cas tombe sur le tour de conclusion, un tour leur est accordé
  pour conclure avec le résultat.

### Deux défauts trouvés en mesurant

- `labels(n) CONTAINS 'Class'` rendait **0 ligne en 147 ms** alors que 15 004
  nœuds portent ce label : `labels(n)` est une LISTE, `as_str()` rendait `None`,
  et la ligne était silencieusement rejetée. `CONTAINS` évalue désormais
  l'appartenance sur une liste.
- `obrain_hubs` sans `monde`, dans un chat ancré au graphe global, échouait en
  « le monde visé n'a pas pu être résolu » alors que le store lu était connu.

### Latences d'outils — état mesuré, et le piège du build de trigrammes

Mesures réelles (store `runtime-dev`, 408 832 nœuds, clés de cache neuves à chaque
mesure, service redémarré) :

| requête | avant ce chantier | après |
|---|---|---|
| égalité `qualified_name` | 0,08 ms | **0,0 ms** ✅ |
| count par label (compteur O(1)) | 0,04 ms | **0,0 ms** ✅ |
| scan de label | 0,5 ms | **0,4 ms** ✅ |
| `CONTAINS` | 13 ms | **6,7–23,6 ms** ✅ |
| préfixe (graphe entier / dans un label) | **344 / 3 027–16 315 ms** | **7–60 ms**, pointe 8 007 ms au rattrapage |
| préfixe + label en prédicat | **1 442 ms** (et 0 ligne, faux négatif) | **0–190 ms**, 15 004 lignes rendues |
| agrégation `split`+count | 109–148 ms | **60–155 ms** |

Trois causes trouvées et corrigées : (1) la réécriture de préfixe **construisait**
l'index qu'elle interrogeait (un balayage complet, 3 à 16 s, une fois par question) ;
(2) la clé de l'index ordonné était **tronquée à 11 octets** — inutilisable pour un
préfixe de chemin, et deux lectures de production figeaient la largeur d'entrée à
16 octets (elles lisaient une entrée sur trois) ; (3) sur un store VIVANT, la garde
reconstruisait la série **à chaque question** (mesuré 2 277 ms) — borné depuis à
une reconstruction par propriété et par 30 s.

**Le défaut dominant qui reste** : la construction de l'index de **trigrammes** est
adaptative (`OBRAIN_TRIGRAMMES_DES_LA`, défaut 2) et se déclenche donc à la
DEUXIÈME requête sur une propriété. Sur un serveur qui vit, elle tombe **en plein
milieu d'une question** : mesuré **8 007 ms** pour un préfixe. Mesure comparative,
instance isolée sur le même store, `OBRAIN_TRIGRAMMES=0` :

```
préfixe 1/2/3/4 : 25,8 · 7,8 · 7,0 · 12,8 ms   (aucun blocage)
CONTAINS        : 151,1 ms                     (le balayage reprend)
```

Autrement dit : le build de trigrammes coûte 8 s pour ne RIEN rendre sur un préfixe
de chemin (tous ses grammes sont communs, l'index se tait), alors qu'il sert à
`CONTAINS`. La sortie propre n'est donc pas de l'éteindre mais de **le construire
hors du chemin de la question** (au démarrage, ou par une passe d'entretien) —
c'est la cible du prochain round, avec les ~37 ms résiduels et l'agrégation à 60 ms.

### L'agrégation à forte cardinalité — mesurée sur un store QUIESCÉ

La machine est partagée (charge 22 à 33 sur 16 cœurs) et le store `runtime-dev` est
écrit en continu : la MÊME requête y rend 60, 250, 745 ou 6 804 ms selon le moment.
Une mesure unique n'y prouve donc rien — c'est ce bruit qui a fait garder puis
jeter une micro-optimisation des clés de groupe. Deux outils pour cela :
`scripts/requetes-latence-check.mjs --repetitions 5` (médiane + étendue), et un
store **quiescé** servi par une instance isolée.

Sur `/tmp/linux-full3-v2.obrain` (~1,5 M de nœuds, non écrit depuis 14:28), min de
4 essais, même binaire :

| requête | mesuré |
|---|---|
| `MATCH (n) RETURN count(n)` (compteur) | **0 ms** |
| groupe par `labels(n)` (13 groupes) | **938 ms** — coût de projection |
| groupe par `id(n)` (clé entière) | **1 401 ms** |
| groupe par `n.qualified_name` (clé **chaîne**) | **2 527 ms** |

**La clé chaîne coûte ~1,1 s de plus que la clé entière** sur 1,5 M de lignes
(~0,75 µs/ligne) : c'est la matérialisation d'une `ArcStr` par ligne. Le remède
est identifié et déjà à disposition : `Column::get_string(index) -> Option<&str>`
(`execution/vector.rs:278`) rend la chaîne EMPRUNTÉE, donc on peut sonder la table
de groupes sans allouer, et n'allouer que pour un groupe NOUVEAU.

CE QUE ÇA EXIGE, ET POURQUOI CE N'EST PAS FAIT ICI : une vue empruntée de la clé
(`GroupKeyRef<'_>`) avec `indexmap::Equivalent<GroupKey>` et un `Hash` STRICTEMENT
cohérent entre les deux représentations — une inconsistance ne casse pas la
compilation, elle crée des groupes en double, c'est-à-dire un résultat FAUX. Il
faut donc un test qui vérifie l'égalité de hachage des deux formes avant de
toucher à l'opérateur, et un A/B (médianes, store quiescé) pour prouver le gain.

### Trois optimisations REFUSÉES par la mesure (à ne pas retenter)

Ce qui suit n'est pas du travail perdu : c'est ce qu'il ne faut PAS refaire. Chaque
essai a été mesuré par A/B **en alternance**, deux binaires servis en parallèle sur
le MÊME store, au même moment — la seule méthode qui tienne sur une machine
partagée (charge 22 à 33 sur 16 cœurs, store écrit en continu par le harness).

| essai | hypothèse | A/B mesuré | verdict |
|---|---|---|---|
| clés de groupe en `SmallVec` | l'allocation par ligne coûte | sans gain (mesures alors non fiables) | retiré |
| vue EMPRUNTÉE de la clé de groupe (`get_string`, `Equivalent`, sondage sans allocation) | la matérialisation d'une `ArcStr` par ligne coûte 1,1 s sur 1,5 M de lignes | médiane **114 → 116 ms** sur la requête réelle ; **2 362 → 2 580 ms** sur le store quiescé | **retiré** |
| chemin d'index pour un préfixe SOUS AGRÉGAT (drapeau `consomme_tout` posé par `plan_aggregate`) | sous un `GROUP BY` toutes les lignes sont lues, donc rassembler les candidats ne gaspille rien | médiane **202 → 251 ms (−24 %)** | **retiré** |

Les deux dernières conclusions sont contre-intuitives et valent d'être gardées :

1. **Grouper par une clé quasi unique** (autant de groupes que de lignes) rend le
   coût INHÉRENT : ce sont les 1,5 M de clés qu'il faut stocker, pas un gaspillage
   par ligne. Aucun sondage sans allocation n'y change rien.
2. **Le balayage séquentiel avec lectures par LOT bat l'index** sur un préfixe de
   chemin, même sous agrégat : lire 408 832 chaînes en lot coûte moins cher que de
   poursuivre 30 824 candidats dispersés dans les pages, puis de les revérifier.
   L'index ne paie que sur une clé SÉLECTIVE (l'auteur mesurait ×250 sur `code`
   court) — pas sur les préfixes de chemin qui sortent des LLM.

Il reste donc À FAIRE, et sans ambiguïté : **paralléliser** le balayage/l'agrégat
(le dépôt a déjà le moteur morsel/rayon), seule voie qui divise un coût par le
nombre de cœurs au lieu de chercher un chemin plus court.

### Vérifications

`scripts/chat-reprise-check.mjs --tuer` (coupe le service pour de vrai et exige
que la réponse CONTINUE), `scripts/chat-reprise-ui-check.mjs` (vraie interface),
`packages/obrain-dashboard/src/graph/raccord.test.mjs` (les deux raccords mesurés)
et `scripts/requetes-latence-check.mjs` (latences, budget 50 ms par défaut).

## 2026-09-11 — Chat : ancrage véridique & densification honnête

*Deux défauts mesurés commandaient ce chantier. Le premier faisait produire des
réponses confiantes sur la mauvaise base ; le second faisait lire 0,5 % d'un
monde en croyant l'avoir décrit.*

### Ancrage — le chat lit le store du SUJET, pas le premier de la liste

- **Défaut reproduit** : avec le sujet `world:this-rs-this--github`, le chat
  annonçait « ancré sur this-rs/this » et lisait **runtime-dev**. La réponse
  citait `dsh-runtime`, `session-c254ac35…:msg:7`, `:step:1:1`,
  `file:/tmp/codebase-memory-mcp/README.md` — exactement les 24 premiers nœuds de
  runtime-dev — alors que `this-rs/this` contient 1 500 `Function` et 1 175 `Class`.
- **Deux causes cumulées, toutes deux côté vue** : `focus.world` porte un
  **libellé** (« Runtime dev (engrams) ») et était comparé au `qn` des mondes
  (`world:runtime-dev-engrams`) — jamais égal ; puis le repli `worlds[0].path`
  câblait la conversation sur le **premier monde**.
- **Deux règles de slug divergentes** ont été trouvées dans le même fichier :
  `viz_weave::slug` (écrase les tirets consécutifs) et une règle en ligne dans
  `api_viz_weave` (ne les écrase pas). Pour « this-rs/this (GitHub) » :
  `this-rs-this-github` contre `this-rs-this--github` — **deux qn pour un seul
  monde**. Une règle unique fait désormais foi, et la résolution compare des clés
  canoniques : un monde qui existe se résout, quelle que soit la forme du qn.
- **Nouveau module** `crates/obrain-cli/src/ancrage.rs` : la résolution vit dans
  le serveur et s'appuie sur la **base synaptique** (`World.path`), l'autorité du
  Cosmos, avec repli par slug pour un monde ajouté à chaud (donc pas encore
  tissé). Un monde inconnu **ne retombe sur aucun autre** : l'absence d'ancrage
  est une information, un ancrage inventé est un mensonge.
- Ce qui a été ouvert est **renvoyé à l'écran** (`ancrage` dans l'événement
  `contexte`) et affiché : « ancré sur this-rs/this · **lu dans
  this-rs-this.obrain** ». L'interface ne peut plus nommer autre chose que ce qui
  a été lu.

### Densification — un échantillon représentatif, et la part lue annoncée

- **Défaut mesuré** : `MATCH (n) RETURN n.qualified_name LIMIT 24`, **sans
  `ORDER BY`** — donc l'ordre de stockage. Sur `this-rs/this`, cela donnait
  **22 titres de `.github/ISSUE_TEMPLATE/`** et **aucune** fonction. Sur
  runtime-dev, **21 des 24 nœuds appartenaient à une seule session**.
- **La densification retenue est contrainte par la mesure**, pas par l'intuition :

  | axe | coût mesuré | verdict |
  |---|---|---|
  | compter nœuds/arêtes | 0,04 ms | toujours |
  | échantillon par label (`MATCH (n:Function) … LIMIT n`) | 0,3 – 12 ms | ✅ retenu |
  | arêtes réelles par type (`MATCH (a)-[r:CALLS]->(b) …`) | 5 – 70 ms | ✅ retenu |
  | histogramme des labels | 160 ms (372 k) · 675 ms (1,5 M) | ✅ mémorisé |
  | histogramme des types d'arêtes | 2,3 s (372 k) · 3,5 s (1,5 M) | ✅ mémorisé |
  | **hubs par degré** (`MATCH (n)--(m) … ORDER BY count(m) DESC`) | **14,1 s (372 k) · 14,3 s (1,5 M)** | ❌ **exclu** |

  Conséquence assumée et écrite dans le contexte : on ne prétend pas montrer le
  « cœur » du graphe, on montre un échantillon **représentatif par type** et des
  **arêtes réelles**, avec le pourcentage lu. Un plafond silencieux fait croire
  que la donnée n'existe pas.
- **Carte du store mémorisée** (`engcarte`), validée par
  `viz_serve::store_mtime` — c'est-à-dire par le **manifeste** du store
  (`substrate.meta`), qui change quand les DONNÉES changent, pas quand le journal
  d'activation écrit une ligne. **Une seule règle de fraîcheur dans tout le
  serveur.**

  La première version de cette carte la validait sur le *maximum des mtime des
  fichiers* : cela inclut le WAL et le journal d'activation, donc la carte du
  store **vivant** (`runtime-dev`, écrit en permanence) n'était jamais
  réutilisée. Deux règles pour une même chose, c'est un défaut — et ici c'était
  une régression de performance déguisée en prudence. Mesuré après alignement :
  `runtime-dev` passe de **10 899 ms** à **468 ms** à froid et **1 à 13 ms** à
  chaud.
- **Le sujet est vérifié avant d'être cherché** : un sujet ABSENT faisait payer
  **14 040 ms** (parcours complet à la recherche d'un suffixe inexistant). Les
  index d'égalité coûtent 0,6 ms — et `n.name` n'est **pas** indexé (mesuré
  4 981 ms à vide), donc il n'est tenté que sur un store assez petit, et la
  limite est **dite** dans le contexte.
- **Décomposition du temps** exposée (`decompose`), parce qu'une latence
  inexpliquée se répare mal.

### Mesures (serveur `obrain viz serve`, 12 mondes)

| cas | avant | après (à froid) | après (à chaud) |
|---|---|---|---|
| **monde `this-rs/this`** (4 685 nœuds) | **3 141 ms — et le mauvais store** | 253 ms | **0–1 ms** |
| monde tissé `linux-full3` (1,5 M) | — | 5 040 ms | mémorisé |
| **graphe global** (385 k nœuds) | ~1 855 ms | **468 ms** | **1 à 13 ms** |
| **sujet absent du store** | **16 037 ms** | 14 ms | **2 ms** |
| sujet présent, voisinage 1 saut | ~3 400 ms | 1 091 ms | — |

Le store vivant (`runtime-dev`) est **écrit en permanence** par le harness : lire
sa fraîcheur sur le manifeste — et non sur ses fichiers — est ce qui permet à sa
carte d'être réellement réutilisée. Sans cela, le chat repayait son contexte à
chaque tour.

### Vérification dans le navigateur réel

- `scripts/chat-ancrage-check.mjs` (nouveau) fait le **geste de l'utilisateur** :
  Cosmos → parcours des mondes **au clavier** (←/→) jusqu'à `this-rs/this` — un
  monde ajouté à chaud, donc absent de la base synaptique, précisément le cas qui
  échouait — puis ouverture du chat par le bouton flottant, saisie, envoi, et
  lecture de l'ancrage affiché. Un contrôle par appel d'API n'aurait pas vu le
  défaut : sa cause était dans la vue.
- Résultat (3 passes) : en-tête « ancré sur this-rs/this · lu dans
  this-rs-this.obrain », contexte « 32 / 4685 nœuds (0.7 %) · 10 relations ·
  lu en 0 ms », self `self:UTILISATEUR`, **0 erreur console**. Capture :
  `docs/perf/chat-ancrage.png`.
- La répartition par type est affichée **ouverte** par défaut : « Function — 1500
  dans la base · 4 lus ». C'est ce que veut dire « densification » : montrer ce
  qui n'a PAS été lu.

### Tests unitaires ajoutés

- `ancrage` : 7 tests, dont `les_deux_formes_de_slug_resolvent_le_meme_monde`
  (le cas exact du défaut), `monde_inconnu_ne_retombe_pas_sur_un_autre`,
  `store_absent_du_disque_ne_resout_pas`.
- `engine` : `type_interpolable` refuse tout type d'arête non identifiant (une
  donnée de la base ne doit pas pouvoir écrire du GQL), `part_lue_chiffree`,
  `part_inconnue_si_total_nul`.

### Le chat INTERROGE la base — et le référentiel de l'agent est atteignable

Le contexte était figé au temps t0 : un seul aller-retour, le modèle ne pouvait
pas demander la suite. Six outils lui sont désormais exposés, exécutés
**contre la base** et **visibles à l'écran** (chaque appel est poussé en SSE :
nom, arguments, monde, lignes, durée, erreur).

| outil | ce qu'il donne | coût mesuré |
|---|---|---|
| `obrain_query` | une requête GQL bornée (le modèle en écrit lui-même) | 0-2 ms |
| `obrain_echantillon` | n nœuds d'un TYPE | 0-2 ms |
| `obrain_voisinage` | le voisinage réel d'un nœud | — |
| `obrain_mondes` | les 12 mondes + leurs synapses **et les clés partagées** | 0 ms |
| `obrain_recettes` / `obrain_recette` | le référentiel de l'agent (29 recettes `proc:ref*`) | 1 ms |

**Garde-fous, tous nés d'une mesure** : lecture seule refusée *avant* envoi
(`CREATE`, `MERGE`, `DETACH`… détectés par mot entier) ; `LIMIT` **imposé** quand
la requête n'en porte pas (un `MATCH (n)--(m) …` coûte 14,1 s) ; résultats bornés
à 2 000 caractères et la coupe est **écrite** dans le résultat ; 4 tours maximum,
et la boucle s'arrête d'elle-même avant de franchir la fenêtre de 8 192 jetons.

**Le référentiel n'est PAS dans le graphe regardé** — mesuré : 29 recettes dans
`self-demo`, **zéro** dans runtime-dev et runtime-prod. Les outils le cherchent
donc dans les mondes du self (`obrain_mondes` fournit la carte), et **disent le
monde réellement lu**.

### Deux défauts corrigés, mesurés

1. **Le type était absent des nœuds cités.** À la question « montre-moi 20
   Method », le modèle a listé des noms RÉELS dont **trois sur six étaient un
   `Function`, un `Field` et une `Variable`** : il attribuait le type *demandé* à
   des nœuds qu'il ne pouvait pas typer. `labels(a)[0]` est maintenant lu **avec
   chaque arête** (coût nul, l'expansion tourne déjà) et écrit entre crochets.
2. **Le modèle INVENTAIT quand il ne savait pas.** À la question « quelles
   recettes d'interrogation existent, et que fait celle du tissage ? », avec
   `tool_choice: auto`, il n'a appelé aucun outil et a répondu que les recettes
   seraient « encapsulées dans `build.main` » et `InvoiceDescriptor` — pure
   invention ; le contexte ne contenait ni « recette », ni « tissage », ni
   « weave ». Un 9 B ne s'impose pas à lui-même la consigne « dis que tu ne sais
   pas » : `exige_un_outil()` la lui **impose** — un mot significatif de la
   question absent du contexte ⇒ `tool_choice: "required"` au premier tour, et
   l'écran l'annonce.

   **Vérification, même question** : le modèle a appelé `obrain_recettes` →
   **29 lignes en 1 ms, lues dans `Self-demo (engrams)`**, et la réponse cite les
   vraies familles (`F1-self`, `F2-code`, `F3-runtime`), les vrais noms
   (`self.boot`, `code.hot`, `runtime.weave`) et les vraies descriptions. Avant :
   inventé. Après : exact.

### Connexion aux autres graphes

Le chat ne connaît plus un seul store : l'**atlas** (12 mondes + 12 fibres, lu
dans la base synaptique) lui donne les mondes, leurs preuves (`entités
partagées`, `sessions vécues`, `flux`, `datées`) et un **échantillon des clés
partagées** — de quoi continuer une interrogation dans l'autre graphe au lieu de
le nommer. La jointure entre deux stores est faite **côté serveur** ; le moteur ne
sait pas joindre deux bases, et rien ne le prétend.

`scripts/chat-ancrage-check.mjs` (geste réel : Cosmos → clavier → chat) confirme
l'ensemble : ancre correcte, part lue annoncée, appels d'outils **visibles**,
**0 erreur console**. 16 tests unitaires couvrent l'ancrage, la densification,
les garde-fous des outils et l'exigence d'outil.

### Ce qui reste ouvert

- **Auto-structuration et SelfState** : la conversation n'écrit toujours rien.
  Le canal d'écriture reste à trancher (`viz_serve` ouvre en lecture seule, le
  writer unique est côté MCP) ; `self_qn` est désormais résolu par la base
  synaptique et affiché, ce qui est le préalable.
- **Unification du self** : `self:UTILISATEUR` (toile, self-demo) contre
  `self:agent` (défaut de l'ancien chemin MCP).

### La conversation STRUCTURE ce qu'elle apprend — et le Self le conserve

Dernier axe de la demande : `demander_stream` n'écrivait **que** le journal
d'activation. Une conversation ne produisait ni note, ni objectif, ni état.

**Pourquoi un journal, et pas une écriture directe** — la contrainte est dans le
substrat (`file.rs`) : une base ouverte en lecture prend un `flock` **partagé**,
une écriture exige l'**exclusif**, et le registre refuse la promotion
(« already open read-only in this process — cannot upgrade to an exclusive
(write) lock »). Le serveur tient ses bases en lecture : il ne peut pas écrire
dedans, et ce n'est pas un défaut à contourner — c'est l'invariant mono-écrivain.

D'où deux temps, **la doctrine exacte du tissage** (`scripts/weave.sh` arrête,
écrit, relance) :

1. **le chat JOURNALISE** (outils `obrain_memoriser` et `obrain_structurer`) —
   fichier append-only, un par Self, aucun verrou, **durable immédiatement** :
   l'intention survit à un arrêt, à un crash, à un redémarrage ;
2. **`scripts/memoire.sh` APPLIQUE** — arrêt propre du service, ouverture
   exclusive, écriture en `MERGE` idempotent, journal **consommé**.

Quatre gestes, chacun sur une entité qui **existe déjà** dans la base du Self
(inventer de nouvelles formes ferait diverger la mémoire du modèle de celle qui
est tissée) : `Note` (+ `HAS_NOTE`), `Goal` (+ `HAS_GOAL`), `Procedure`
(+ `MASTERS`), et `SelfState` **versionné** (+ `HAS_STATE`). Chaque nœud porte sa
**provenance** (monde + store) : une mémoire sans provenance n'est pas
vérifiable.

**Vérifié de bout en bout** : 4 notes écrites par la conversation, appliquées,
reliées au Self par `HAS_NOTE`, avec leur provenance ; journal consommé (0 en
attente) ; **idempotence mesurée** — 2 entrées identiques appliquées donnent
**1 nœud** (`MERGE` sur un `qn` dérivé du texte) ; la seule écriture non
idempotente est le `SelfState`, versionné exprès, et c'est pourquoi le journal est
consommé.

À l'écran, une écriture n'est jamais présentée comme faite : « **mémorisé**
(note) : … · journalisé, **en attente d'application** dans `self:UTILISATEUR` ».
Annoncer une écriture faite alors qu'elle attend serait le mensonge qu'on corrige
partout ailleurs dans ce chat.

### Trois défauts de budget, tous mesurés

Le passage aux outils a révélé trois erreurs de dimensionnement de la fenêtre de
8 192 jetons, chacune invisible jusqu'à ce qu'un cas réel la déclenche :

1. **le coût des définitions d'outils n'était pas réservé** — il repart à CHAQUE
   tour (~1 000 jetons) : « Context size has been exceeded » au tour suivant le
   premier appel d'outil. Les descriptions ont aussi été resserrées ;
2. **le ratio d'estimation était trop optimiste** — 3,2 caractères/jeton
   sous-estime le français accentué et le GQL ponctué. Ramené à **2,6**,
   volontairement pessimiste : trop réserver coûte un peu de contexte, trop peu
   coûte la conversation ;
3. **le contrôle de fenêtre retirait les OUTILS au lieu de rogner la SORTIE** — et
   il se déclenchait dès le premier tour avec le `max_tokens` par défaut du
   client (4 096). Conséquence mesurée : « retiens ceci dans ta mémoire »
   n'appelait aucun outil dans le navigateur, alors qu'un test en ligne de
   commande à `max_tokens=700` passait — **même code, deux tailles de sortie**.
   La sortie est un confort, les outils sont une capacité : on rogne la première.

Un quatrième garde a été **retiré** : il coupait la boucle après un tour d'outils
dès que la fenêtre devenait serrante, donc la conversation s'arrêtait sur
l'écriture **sans réponse**. Le contrôle de budget en tête de tour suffit et fait
mieux.

### Ce qui reste ouvert

- **Unification du self** : l'écriture est ancrée sur `self:UTILISATEUR` (résolu
  par la base synaptique), mais le défaut de l'ancien chemin MCP reste
  `self:agent`. Un seul Self pour un seul agent reste à faire.
- **Traversée automatique d'une synapse** : `obrain_mondes` fournit déjà les clés
  partagées ; reste à en faire un outil qui enchaîne la requête dans l'autre
  graphe sans recopier les clés.

### La fenêtre du modèle est DÉCOUVERTE, plus supposée

**Le constat** : tous les budgets du chat — taille du contexte, nombre de nœuds
cités, plafond des résultats d'outils, nombre de tours d'exploration — étaient
des **constantes calibrées pour 8 192 jetons**. Or le moteur avait changé pour un
modèle distant qui en sert **32 768**. Le chat tronquait donc sa matière d'un
facteur QUATRE, en silence, et rien ne le disait.

**Les specs, mesurées** (et non supposées) :

| question | réponse mesurée |
|---|---|
| modèle servi | `Qwen3.8-27B-Q4_K_M.gguf`, sur `IP-INTERNE:9910` (hôte distant) |
| fenêtre annoncée | `/props` → `default_generation_settings.n_ctx = 32768` · `/slots` → `n_ctx: 32768` |
| fenêtre RÉELLEMENT acceptée | **accepté** à 25 258 jetons · **refusé** à 46 205 (« request (46205 tokens) exceeds the available context size ») |
| capacité du modèle | **non lisible d'ici** : `/v1/models` expose des métadonnées vides, aucun accès SSH (publickey/password refusés), le GGUF n'est pas local |
| `--ctx-size` du service local (9 B) | 8 192 — c'est un **paramètre de lancement**, pas une limite du modèle |

Conséquence : la fenêtre servie est un réglage du **service**, pas une propriété
du logiciel ni du modèle. Pour servir 256 k, il faut relancer le `llama-server`
distant avec un `--ctx-size` plus grand ; le chat s'y adaptera **tout seul**,
puisqu'il lit désormais la valeur annoncée.

**Ce qui change dans le code** — les budgets sont dérivés de la fenêtre :

| | 8 192 (avant) | 32 768 (découvert) |
|---|---|---|
| nœuds cités | 60 | 200 |
| caractères de contexte | 12 000 | 34 078 |
| labels échantillonnés × nœuds | 8 × 4 | 14 × 8 |
| types d'arêtes × arêtes | 4 × 3 | 6 × 5 |
| tours d'outils | 4 | 6 |
| plafond d'un résultat d'outil | 2 000 car. | 8 000 car. |
| lignes par appel d'outil | 22 | 60 |

- `fenetre_jetons()` : `OBRAIN_LLM_CTX` si posé, sinon **`/props` du service**
  (mémorisé), sinon 8 192 — et **jamais en dessous** : une fenêtre surestimée
  ferait refuser la requête, une fenêtre sous-estimée ne coûte que de la place.
- La fenêtre est **affichée** dans le bandeau du contexte, **avec sa provenance**
  (« annoncée par le service … » / « défaut du logiciel » / « env ») : un plafond
  invisible se lit comme une limite du logiciel alors qu'il vient du service.
- **Défaut que j'ai introduit et corrigé** : la carte du store était mémorisée sur
  le seul mtime du store. Changer de modèle aurait donc réutilisé une carte
  MAIGRE — la densification gagnée ne serait jamais apparue, sans aucun signe. La
  fenêtre fait désormais partie de la clé de cache.

### Vérification

Trois tests unitaires nouveaux, sur des fonctions **pures** (donc sans réseau ni
variable d'environnement, les tests s'exécutant en parallèle dans un même
processus) : valeurs exactes à 8 192 et 32 768, **monotonie** sur sept fenêtres
(une fenêtre plus large ne donne jamais un budget plus petit), et bornes hautes
(200 nœuds, 8 000 caractères, 60 lignes au maximum). 25 tests passent.

`scripts/vizserve-isole.sh` (nouveau) : une seconde instance sur le port 8433
pour vérifier sans disputer le service de l'utilisateur — deux agents relancent
`scripts/vizserve.sh` en parallèle, l'un échoue en « Address already in use » et
c'est l'ANCIEN binaire qui répond. Constaté deux fois : des mesures « après
correctif » qui étaient en fait « avant ».

### Vérifié en direct, contre les deux services

La découverte est mesurée sur les DEUX moteurs, avec le même code :

| service | fenêtre découverte | provenance affichée | effet sur le contexte |
|---|---|---|---|
| 9 B local (`127.0.0.1:9901`, lancé `--ctx-size 8192`) | **8 192** | « défaut du logiciel (le service … n'a rien annoncé) » — ce service n'expose pas `n_ctx` | 60 nœuds au plafond |
| 27 B distant (`IP-INTERNE:9910`) | **32 768** | « annoncée par le service http://IP-INTERNE:9910 » | **74 nœuds · 21 arêtes · 13 types** contre 32 · 10 · 8 avant, **en 78 ms** |

Le premier cas est instructif : `llama-b9222` n'annonce pas `n_ctx` dans
`/props` — la découverte retombe alors sur 8 192, ce qui est **exactement la
valeur de son `--ctx-size`**. Elle ne se trompe donc pas, elle avoue son repli.

### Un défaut du substrat, rencontré en chemin (et contourné, pas corrigé)

Pour obtenir cette mesure il a fallu écarter deux blocages, tous deux dus à
**l'invariace mono-écrivain mal vécue par les lecteurs** : quand un autre
processus tient une base en écriture, une ouverture en lecture peut **BLOQUER**
au lieu d'échouer. Relevé des threads du serveur pendant une requête : **cinq
threads figés sur un `futex`**, pendant que `/api/query` répondait en 0,9 ms. Le
chat, `/api/viz/weave` et `/api/engine/memoire` étaient morts ; `/api/query`
vivait. La différence était les bases qu'ils ouvrent.

Contournement dans mon périmètre :

- `viz_serve::cached_ro_si_present` — rend le handle **s'il est déjà ouvert**,
  sans jamais en ouvrir un ;
- `ancrage` (self, résolution de monde, atlas) n'ouvre plus rien sur le chemin
  d'une requête : il se rabat sur ses replis, qui sont documentés et testés ;
- `prechauffer_synapse` — la base **synaptique** était la seule à ne pas être
  préchauffée : elle était donc ouverte paresseusement, à la première requête qui
  en a besoin. Elle l'est désormais en tâche de fond comme les mondes.

Le défaut de fond reste dans le **substrat** (une ouverture qui bloque au lieu
de rendre « déjà ouvert en écriture par un autre processus »). Je ne l'ai pas
corrigé : le fichier est partagé avec l'autre agent et le risque de le modifier
sans pouvoir vérifier est plus grand que le bénéfice.

### La traversée d'une synapse, enfin automatique (axe 4 achevé)

Jusqu'ici le modèle apprenait qu'un lien existait (`obrain_mondes` lui donnait les
preuves et un échantillon des clés partagées) puis devait **recopier la clé
lui-même**. Nouvel outil `obrain_traverser(cle)` : il dit dans QUELS mondes la clé
vit et **ce qu'elle Y EST**.

Source de vérité : les `Anchor` de la base synaptique et leurs `IN_WORLD` — la
vérité complète du tissage — avec repli sur les échantillons de clés portés par
les fibres, et la source utilisée est **écrite dans le résultat**.

Mesuré : `skill:codebase-memory-first` → **3 mondes en 18 ms**, source « base
synaptique, via `Anchor → IN_WORLD` », et pour chaque monde le nœud réel
(`[Skill] codebase-memory-first`) et ses arêtes sortantes. Le modèle en a fait un
tableau juste : la même clé est une `Skill` dans les trois.

### Le self du chat est unifié

`/api/engine/memoire` et le bandeau affichent `self:UTILISATEUR` — **résolu par
la base synaptique**, pas par le défaut `self:agent` de l'ancien chemin MCP. La
mémoire du chat s'ancre donc sur le même Self que celui du tissage. Vérifié en
direct.

### Deux défauts que j'ai introduits, et que la mesure a fait sortir

1. **Une carte de handles en double.** Pour éviter une ouverture bloquante,
   `cached_ro_si_present` déclarait sa PROPRE carte statique, distincte de celle
   de `cached_ro` : elle était donc toujours vide, et le chat répondait « base non
   ouverte » alors que la base ÉTAIT ouverte (vérifié : présente dans les
   descripteurs du processus). C'est le même défaut que les deux règles de slug —
   deux registres pour une même chose — sauf qu'ici il rendait le chat muet.
   Corrigé : **une seule carte**, partagée, avec repli sur le chemin canonique.

2. **Une prudence qui cassait un service qui marchait.** En exigeant un handle
   déjà présent, le chat refusait de lire au lieu d'ouvrir. Le raisonnement était
   faux : le risque de blocage est réel, mais un refus systématique est PIRE qu'un
   blocage rare. Revenu au contrat « peek d'abord, ouverture ensuite », qui est
   celui qui fonctionnait — et qui lit désormais **112 nœuds · 25 arêtes** sur
   `runtime-dev` (401 216 nœuds) en 928 ms, contre 32 · 10 avant le chantier de
   densification.

### Ce que je n'ai pas pu faire, et pourquoi

### CORRECTION — la passe d'entretien n'exclut PAS les lecteurs

J'avais écrit ici que `--enrich-ricci` « ouvre les bases en écriture » et empêchait
les lecteurs de les ouvrir, et j'avais mesuré avec `--enrich-ricci 0` à cause de
ça. **C'était faux.** La passe prend **le même handle `cached_ro`** que les
lecteurs (elle écrit *via* lui) : elle ne les exclut jamais.

Ce qui bloquait réellement, c'était **mon propre défaut** : une seconde carte de
handles, vide, dans `cached_ro_si_present` — plus, à un moment, un binaire
périmé. Vérifié depuis, entretien ACTIVÉ : `8/8 monde(s) enrichi(s)` et le chat
lit `112 nœuds · 25 arêtes` en **127 ms**, self `self:UTILISATEUR`. Les deux
coexistent.

La leçon vaut d'être écrite : j'ai attribué à l'infrastructure un symptôme qui
venait de mon code, et j'ai « prudemment » désactivé une fonctionnalité sur cette
base. Un diagnostic qu'on ne vérifie pas en désactivant le suspect coûte deux
fois — une fois en erreur, une fois en capacité perdue.

### L'ENTRETIEN EST LE RÉGIME, pas une option (pleine cognition)

Consigne de l'utilisateur : « tous les enrichissements doivent être de base, on
vise une pleine cognition ». Une base servie sans ses signaux est un graphe brut.

**Ce qui n'allait pas** : la boucle d'entretien faisait
`let Ok(db) = cached_ro(&path) else { continue }` — un `continue` **silencieux**.
Un monde qui ne s'ouvrait pas n'était **jamais** enrichi, et rien ne le disait :
la base restait brute indéfiniment en donnant l'impression que l'entretien
passait. C'est l'inverse d'un enrichissement de base.

**Ce qui change** : l'entretien persévère pour ouvrir chaque monde (peek puis
ouverture), **nomme** ce qu'il n'a pas pu enrichir et pourquoi, et **rend un
compte par passe** — une passe qui ne dit pas ce qu'elle a fait ne se distingue
pas d'une passe qui n'a rien fait. Il vérifie aussi que les registres de **degrés
par type** se matérialisent (`substrate.degrees.node.<TYPE>.u32`) en plus de la
courbure, et la désactivation devient bruyante :

```
viz serve : entretien Runtime dev (engrams) — courbure 202 arêtes mises à jour (1 241 937 visitées)
viz serve : entretien — 8/8 monde(s) enrichi(s)
```

Mesuré : **8/8 mondes enrichis**, 40 registres de degrés présents sur
`runtime-dev`, et le chat lit pendant la passe (127 ms).

**Ce qui manque encore pour la « pleine cognition »**, et que je n'ai pas fait :

- **Les degrés ne sont pas interrogeables en GQL.** Ils existent en registres par
  type, lus par l'API Rust (`substrate.out_degree`), mais `n.deg_out` reste à 0 :
  aucune surface `CALL obrain.*` ne les expose. Conséquence directe : le chat
  **ne peut pas** classer les hubs par degré (il retombe sur un parcours à
  14,1 s, qu'il refuse). C'est une addition de moteur, hors de mon périmètre.
- **La couche sémantique est absente** : d'après `docs/ETAT-COSMOS-2026-09-10.md`,
  `vector-index` n'est pas compilé et aucune propriété d'embedding n'existe
  (`n.embedding` → NULL partout). Sans elle, pas de recherche sémantique dans le
  chat — c'est le plus gros manque pour une cognition pleine.

### 14,1 s : REFUSÉ. Les hubs se lisent dans les registres — et on refuse de mentir

Consigne : « on ne doit pas accepter des temps de 14,1 s ». Le classement par
degré se faisait par un **parcours complet** :

```text
MATCH (n)--(m) RETURN n.qualified_name, count(m) AS d ORDER BY d DESC LIMIT 12
```

**14,1 s** sur `runtime-dev` (383 k nœuds, 1,2 M arêtes), **14,3 s** sur
`linux-full3`. Ce n'est pas une lenteur à optimiser : c'est un parcours pour une
réponse déjà écrite ailleurs. Le chat ne pouvait donc pas montrer le « cœur »
d'un graphe — il refusait la requête.

**Le remplacement** : les registres de degrés du substrat
(`substrate.degrees.node.<TYPE>.u32`) répondent en **O(1) par nœud**. L'entretien
calcule donc le classement pendant sa passe et le **persiste** ; le chat le
relit. Une seule passe linéaire, jamais sur le chemin d'une question.

| store | hubs produits | temps |
|---|---|---|
| `this-rs/this` (4 685 nœuds) | 40 | **1 ms** |
| `Obrain (rust)` (6 587) | 40 | **1 ms** |
| `rust-lang/log` (698) | 40 | **0 ms** |
| `this-rs/project-orchestrator` (26 633) | 40 | **2 ms** |
| `Self-demo` (52) | 40 | **0 ms** |
| `octocat/Spoon-Knife` (36) | 6 | **0 ms** |

Au passage, une correction de fond : la liste contenait **quatre fois le même
`qualified_name`** (la base admet des noms non uniques) — quatre copies d'une
identité évincaient trois vrais hubs. Un seul hub par `qn` désormais.

### Et surtout : les registres de `runtime-dev` sont FAUX — on refuse de classer

Premier essai sur `runtime-dev` : le registre annonçait **48 253 968** arêtes
sortantes pour un nœud. Vérification par comptage réel : **28 368**. Le graphe en
compte **1 243 111** au total. **Incohérent d'un facteur 1 700.**

Un classement tiré de là n'aurait pas été lent : il aurait été **faux**, et il
aurait envoyé le modèle et l'utilisateur vers les mauvais nœuds — le contraire
de ce qu'on cherche. Un contrôle évident et gratuit (un degré ne peut pas dépasser
le nombre d'arêtes) attrape ces registres, et le classement est alors **REFUSÉ**,
avec sa raison :

```
Runtime dev (engrams) — classement REFUSÉ : les registres de degrés de ce store
sont INCOHÉRENTS : 280 nœud(s) annoncent un degré supérieur au nombre d'arêtes du
graphe (pire cas 48 253 968 pour 1 243 111 arêtes au total).
```

Mesuré sur les huit mondes servis : **6 classements produits** (0-2 ms),
**2 refusés** — `runtime-dev` (280 nœuds impossibles) et `runtime-prod` (8). Le
refus est **persisté et transmis** : le chat, l'outil et l'interface le disent au
lieu d'afficher une liste vide qui se lirait comme « aucun nœud connecté ».

Réparation possible : `obrain repair-degrees <store>` — qui exige une ouverture
**exclusive**, donc le service arrêté pour ce store. C'est un geste d'exploitation,
pas une correction de code.

### Vérifié

- 29 tests unitaires (4 nouveaux sur les hubs : total, lisibilité, plafond,
  **péremption** — un classement calculé sur une autre version du store n'est pas
  servi) ;
- en direct : `this-rs/this` → 8 hubs affichés en 1 ms, noms et degrés réels ;
  `runtime-dev` → le refus est transmis dans l'événement de contexte.

### Le substrat ne sert plus une colonne de degrés FAUSSE (correctif de fond)

Le refus du classement sur `runtime-dev` n'était pas un symptôme à contourner
côté chat : il venait du substrat. **`DegreeColumn::open` valide l'INTÉGRITÉ du
fichier** — magic, version, taille, CRC — **jamais sa COHÉRENCE avec le graphe**.
Une colonne écrite avant une coupure, relue après une réparation de compteurs, est
parfaitement intacte et parfaitement fausse : elle était donc servie telle quelle,
sans un mot.

Les colonnes **typées** avaient déjà leur contrôle (`ensure_typed_degree_health`,
2026-09-05). La colonne **générique** — celle que lit `out_degree`, donc celle
dont dépendent les classements de hubs — n'en avait aucun. C'est ce trou qui est
fermé.

**Ce qui a été ajouté** (`crates/obrain-substrate/src/store.rs`) :

- `incoherence_colonne_degres` — le contrôle, avec le MÊME invariant que les
  colonnes typées : la somme des degrés vaut le nombre d'arêtes vivantes. Il
  distingue l'**impossible** (un nœud ne peut pas avoir plus d'arêtes que le
  graphe n'en contient — le cas mesuré : 48 253 968 contre 1 243 111) de
  l'**inexact** (dérive infime tolérée et journalisée, pour ne pas payer un scan
  à chaque ouverture) ;
- `verifier_coherence_degres_une_fois` — vérification **une fois par store et par
  processus** (~1 ms pour 400 k nœuds), au premier accès réel ;
- `reparer_colonne_degres_en_place` — remise à zéro puis **un seul** rescan des
  arêtes, dans le fichier existant.

**Trois pièges rencontrés en l'écrivant**, tous mesurés :

1. **Le contrôle placé dans le `get_or_init` de `degrees()` ne servait à rien** :
   à la réouverture, il tourne avant que les compteurs d'arêtes soient établis
   (`total_live_edges == 0`), la cellule se verrouille, et la colonne corrompue
   est servie pour toute la session. Le drapeau n'est donc consommé que
   **lorsqu'on peut juger** ;
2. **La reconstruction existante ne pouvait pas être réutilisée** :
   `rebuild_degrees_from_scan` **crée un fichier neuf**, or la zone de degrés est
   déjà ouverte à ce moment-là — la réparation échouait silencieusement et la
   colonne fausse restait servie. D'où la réparation **en place** ;
3. **En lecture seule, on ne répare pas** — la réparation écrit, et une base
   ouverte en lecture ne doit pas être modifiée (même discipline que
   l'auto-guérison des colonnes typées, qui désactive son pré-filtre dans ce
   mode). On le journalise avec la commande de réparation.

**Conséquence pour le dashboard** : le service ouvre les bases en **lecture
seule**, donc il ne répare pas — il continue de dire la vérité (classement refusé,
avec la raison et la commande). La réparation s'applique aux ouvertures
**inscriptibles** (CLI, pont MCP, passes d'enrichissement), et reste disponible à
la demande : `obrain repair-degrees <store>` (service arrêté pour ce store).

**Vérifié** : trois tests dans `obrain-substrate` — la détection d'une colonne
impossible, sa **réparation à la réouverture** (corruption, flush, fermeture,
réouverture, degrés justes), et le fait qu'une colonne **juste n'est PAS**
reconstruite (sinon on paierait un scan à chaque ouverture). 841 tests du
substrat passent ; **un échec ne vient pas de ce correctif** —
`des_ancres_divergentes_ne_rendent_jamais_un_resultat_ampute` porte sur l'index
ordonné, ne touche ni `out_degree` ni `degrees`, et son commentaire est daté du
2026-09-11 (chantier en cours d'un autre agent).

### Mise à niveau de TOUTES les bases — et ce que la vérification a démenti

Consigne : « répare toutes les bases, il faut que tout soit à niveau ».

**L'outil** : `scripts/repair-degrees-all.sh` (nouveau) — arrêt **propre** du
serveur, réparation de toutes les bases **sans temps mort**, relance. La séquence
atomique n'est pas un confort : une première passe à l'unité a vu ses 11 bases
reprises entre deux commandes par un serveur relancé par un autre agent, et tout a
échoué en « already open by another process ».

**11 bases réparées en 23 à 204 ms.** Les deux plus grosses (`runtime-dev`,
`runtime-prod`) étaient tenues par des **ponts MCP du harnais** — deux d'entre eux
vivants depuis 1 et 2 jours. Je n'ai rien tué : elles se sont **guéries seules**,
le correctif du substrat détectant et réparant leur colonne via une ouverture
inscriptible. Preuve croisée : le top hub de `runtime-prod` annonce désormais
**28 368** arêtes sortantes — exactement le comptage réel mesuré à la main, là où
le registre disait **48 253 968**.

**Vérification indépendante, par les FICHIERS** (l'en-tête `DEGR` est lisible :
`n_slots` puis des paires u32), et non par ce que les outils rapportent :

| base | Σ degrés | arêtes | verdict |
|---|---|---|---|
| runtime-prod · kv-linux-e1000 · engine_idx · octocat ×2 · rust-lang/log · this-rs/this · this-rs/project-orchestrator | **= arêtes** | — | **8 exactement cohérentes** |
| runtime-dev | 1 243 981 | 1 243 111 | dérive +870 (0,07 %, inoffensive) |
| self-demo | 52 | 47 | dérive +5 |
| **linux-full3** | **0** | 4 779 754 | **colonne inutilisable** |
| kv-linux-driversnet | 0 | **0** | store **VIDE** — la colonne est juste |

**Deux déments, tirés de la mesure :**

1. **`kv-linux-driversnet` n'est pas une base abîmée : elle est VIDE.** 0 nœud,
   0 arête, par compteur **et** par parcours. La toile annonçait 310 547 nœuds et
   769 685 arêtes — des chiffres **enregistrés au tissage** et plus vrais depuis.
   Un monde est donc servi sans données. Ma première passe l'avait compté comme
   « colonne incohérente » : c'était faux, et c'est la vérification par fichier
   qui l'a montré.
2. **`linux-full3` reste cassée, et sa cause est plus profonde.** Sa colonne
   générique fait **4 Ko — un seul emplacement** — pour 1 553 071 nœuds, alors que
   ses colonnes **typées** en font 12 Mo chacune. Elle a été recréée à un moment
   où le compteur de nœuds n'était pas encore chargé. Et `rebuild_degrees_from_scan`
   ne peut pas la refaire : il parcourt la zone d'arêtes **classique**, qui est
   **vide (0 octet)** sur cette base — ses enregistrements vivent dans un autre
   régime (`substrate.blobcol.*`, `substrate.tier0/1/2`), comme le montre un
   `substrate.edges` de 0 octet pour 4,78 M d'arêtes.

**Ce qui change dans le comportement, et c'est le point important** : ces deux
mondes ne produisent plus de classement **en silence**. L'entretien le DIT,
avec la cause :

```
Linux complet (v6.6)   — classement REFUSÉ : aucun degré non nul alors que le
                         graphe compte 4779754 arêtes
Linux drivers-net      — classement REFUSÉ : le graphe ne compte aucune arête :
                         il n'y a aucun nœud connecté à classer (le store est vide
                         — ce n'est pas un défaut de la colonne)
```

Deux garde-fous ajoutés : `hubs::calculer` refuse explicitement quand **aucun
degré n'est lu alors que le graphe a des arêtes** (c'était le mode de panne
silencieux), et distingue le **graphe vide**, qui n'est pas un défaut. Côté
substrat, `incoherence_colonne_degres` vérifie désormais la **taille** de la
colonne (au moins un emplacement par nœud vivant) : une colonne plus petite que
le graphe lit des zéros au-delà du premier emplacement.

**État final mesuré** : **10 mondes sur 12** produisent leur classement en
**0 à 13 ms** (40 hubs chacun, sauf les deux micro-dépôts GitHub : 2 et 6).
30 tests CLI, 3 tests substrat.

**Ce qui reste ouvert, précisément** : `rebuild_degrees_from_scan` doit
énumérer les arêtes **à travers les régimes de stockage** (zone classique, blob
columns, zones étagées) au lieu de ne lire que la zone classique ; et
`repair-degrees` doit **flusher** sa recréation avant de rendre la main (vérifié :
sur une copie valide, il supprime la colonne et ne la recrée pas). Tant que ce
n'est pas fait, `linux-full3` restera refusée — mais **en le disant**.

### Le vrai coupable : des STORES INCOMPLETS, pas des colonnes abîmées

Suite de la mise à niveau — et troisième dément de mes propres conclusions, tiré
d'une copie **fidèle** de `linux-full3` (1 553 071 nœuds, 4 779 754 arêtes
annoncés) :

```text
MATCH (n) RETURN count(n)          →  1553071     (compteur)
MATCH (n) RETURN n LIMIT 3         →  []          (AUCUN enregistrement lisible)
MATCH ()-[r]->() RETURN count(r)   →  4779754     (compteur)
MATCH (a)-[r]->(b) … LIMIT 3       →  []          (AUCUNE arête lisible)
```

**Ces deux mondes ne sont pas des colonnes de degrés abîmées : ce sont des stores
dont les ZONES DE DONNÉES SONT VIDES (0 octet) alors que les compteurs du
manifeste ont survécu.** La colonne de degrés vide était donc *correcte*, et mes
deux messages précédents accusaient la mauvaise pièce — d'abord « registres
incohérents », puis « colonne inutilisable ».

**Ce qui est corrigé — la chaîne de diagnostic distingue trois états**, chacun
avec son message et sa gravité :

| état | message | gravité |
|---|---|---|
| graphe vide (0 arête) | « le graphe est vide : il n'y a rien à classer » | aucune — ce n'est pas un défaut |
| compteur qui ment | « **AUCUN enregistrement lisible** : `MATCH (n) RETURN n LIMIT 1` ne rend rien alors que le compteur annonce N arêtes. Les zones de nœuds et d'arêtes sont VIDES — le classement est impossible parce qu'il n'y a plus de données à classer, **pas parce que la colonne serait abîmée** » | **store incomplet** |
| colonne inutilisable | « aucun degré non nul alors que des nœuds se lisent — reconstruisez par `repair-degrees` » | colonne |

La sonde qui tranche coûte **O(1)** : une lecture (`MATCH (n) RETURN n LIMIT 1`).

**Et le substrat le dit maintenant à la source.** La vérification des compteurs
ne pouvait pas le voir : elle est **sautée** quand la fenêtre WAL ne porte aucun
record structurel (optimisation P1 du 2026-09-09) — exactement le cas d'un store
vidé hors WAL. Une sonde de **lecture** bornée (8 emplacements) a donc été ajoutée
à l'ouverture : elle ne répare rien — un re-comptage par les zones classiques
rendrait 0 et **détruirait** les compteurs — mais elle le DIT :

```
WARN substrate::counters: STORE INCOMPLET : des nœuds sont annonces mais AUCUN
enregistrement n'est lisible (8 emplacements sondes) — les zones de donnees sont
vides, seuls les compteurs du manifeste ont survecu. Les comptes, les degres et
les classements qui s'appuient dessus sont FAUX.
```

Vérifié en service : la sonde se déclenche sur `linux-full3` (et se tait sur
`kv-linux-driversnet`, dont les compteurs sont à 0 — il n'y a rien à dénoncer).

**État après ce tour** : 10 mondes sur 12 produisent leur classement en 0-13 ms ;
les 2 autres sont diagnostiqués **exactement** — un store vide, un store
incomplet — au lieu d'être accusés à tort ou silencieux. 6 tests `hubs`,
3 tests substrat, 841 tests substrat au total (un échec préexistant sur l'index
ordonné, sans rapport).

**Reste ouvert** : la réparation propre de stores incomplets (ré-indexation) et
l'énumération des arêtes à travers les régimes de stockage (`blobcol`, `tier0/1/2`)
pour que `rebuild_degrees_from_scan` fonctionne sur ces bases — deux chantiers
distincts, tous deux à valider sur copie.

### Balayage COMPLET des endpoints — et deux faux positifs de l'instrument

« Vérifie que tout est bon sur tous les endpoints. » Les instruments existants
en couvraient une partie : `smoke-backend.sh` (agrégats chauds < 50 ms) et
`perf-endpoints.mjs` (coûts de 10 routes). **Dix routes n'étaient mesurées par
aucun des deux** — `/api/viz/subgraph`, `/api/viz/status`, `/api/info`,
`/api/stores`, `/api/engine/ask`, `/api/engine/chat`, `/api/engine/memoire`,
`/api/worlds/status`, `/__dev/version` et les statiques.

Nouvel instrument : **`scripts/endpoints-check.mjs`** — les 26 routes, avec des
paramètres VALIDES (un endpoint qui répond 400 faute de paramètre ne prouve rien),
à froid **puis** à chaud, et un verdict par route : `OK` · `VIDE` · `ERREUR` ·
`ABSENT` · `LENT`. Il dérive aussi les **actifs réellement référencés par la
page** et les demande : vérifier « la page répond » ne dit pas que le bundle se
sert, et une page qui pointe un fichier absent donne une application blanche avec
un 200.

**Résultat, sur les DEUX serveurs** — le dashboard de l'utilisateur (8432) et une
instance du binaire courant (8433) : **26/26 endpoints OK**.

Tout répond en **1 à 9 ms à chaud** (subgraph 1-13 ms, activation 5 ms), sauf les
deux routes qui appellent le modèle : `engine/ask` **39 à 83 s** (le temps du LLM,
pas du serveur) et `engine/chat` en flux, dont le **premier événement** arrive en
**13-15 ms** — c'est le gain du chantier d'ancrage.

**Deux faux positifs de l'instrument, trouvés et corrigés :**

1. **`/api/worlds/status` interrogé avec un identifiant inexistant** était compté
   comme une panne — alors que répondre « travail inconnu » est le comportement
   CORRECT d'une route dont le métier est de valider un paramètre. Le verdict
   accepte désormais une erreur ATTENDUE, explicitement déclarée par route.
2. **`actif js` en erreur sur les deux serveurs à la fois** : mon heuristique
   cherchait la chaîne `"error"` dans le corps — et un bundle JS en contient
   forcément (gestion d'erreurs, clés de messages). L'heuristique ne s'applique
   plus qu'aux réponses **JSON** (`^\s*[\[{]`). Sans ce garde-fou, j'aurais
   annoncé deux pannes inexistantes.

**Un point d'exploitation** : le serveur du dashboard tourne un binaire de
**20:39**, antérieur de 14 minutes à mes deux derniers correctifs (le diagnostic à
trois états des hubs et la sonde d'intégrité du substrat). Les endpoints sont tous
présents et sains, mais **ces correctifs ne sont pas actifs tant que le service
n'est pas relancé**.

### Réparer sans détruire — et la cause de la corruption à 45×

**Le défaut grave, dans l'outil de réparation lui-même.** `repair-degrees`
supprimait les fichiers de colonnes et comptait sur le chemin paresseux pour les
recréer. Or **supprimer un fichier déjà mmapé ne le recrée pas** : l'inode survit
dans le processus, les écritures de la « reconstruction » partent dedans, et le
chemin reste **vide**. Vérifié sur une copie : après la passe, la colonne
générique avait disparu ; une seconde passe ne la recréait pas ; seule une
**nouvelle ouverture** la recréait (et correctement). Un outil qui détruit ce
qu'il prétend réparer — **et qui l'annonce** (« colonnes reconstruites ») — est le
pire des deux mondes.

La reconstruction se fait désormais **en place** : remise à zéro puis un seul
rescan, sur la colonne existante, sans jamais supprimer un fichier. Vérifié de
bout en bout : `n_slots=37 · Σ=30` avant, `n_slots=37 · Σ=30` après, et le
message le dit honnêtement (« aucun fichier supprimé »).

### Puis j'ai cassé quelque chose, et je l'ai réparé

En activant la réparation **automatique** à chaque détection d'incohérence,
`runtime-dev` est passé de **Σ = 1 243 981** (juste à 0,07 %) à **Σ = 56 087 046**
— **45 fois** le nombre réel d'arêtes. J'avais validé ce chemin sur une copie de
252 Ko et je l'ai déployé sur une base de 11 Go : une faute de méthode, pas
seulement un bug.

**La cause est maintenant établie par la mesure** :

- **l'algorithme n'est pas en défaut** : trois passes successives sur une copie
  immobile donnent **exactement** le même résultat (`Σ=30` → `30` → `30`) ;
- **la concurrence l'est** : la reconstruction en place remet à zéro puis
  rescanne, et une arête créée **entre** les deux est comptée deux fois. La
  corruption est apparue sur la seule base **écrite en continu** par le harnais,
  et sur elle seule, pendant que ce chemin tournait automatiquement.

Trois décisions :

1. **Réparation automatique désactivée.** La **détection** reste, et avec elle le
   **refus** : le chat ne publie jamais un classement tiré d'une colonne
   incohérente, et il dit pourquoi. Ce filet n'écrit rien.
2. **`runtime-dev` restauré** : colonne corrompue retirée (sauvegardée), reconstruite
   par le chemin éprouvé → `Σ = 1 247 728`, max `33 155`, classement de nouveau
   servi en **14 ms**.
3. **Tolérance portée de 0,1 % à 2 %** : sur une base vivante, le compteur et le
   scan ne sont pas pris au même instant. À 0,1 %, le plus grand monde se faisait
   refuser pour une dérive **normale** de +0,37 %. La corruption reste attrapée
   (le cas mesuré était de 45×, une colonne vide en est à 100 %).

Et une garde nouvelle dans `repair-degrees` : si la base **a été écrite il y a
moins de cinq minutes**, la commande le dit — chiffre à l'appui — parce que la
reconstruction en place n'est pas atomique face à un écrivain concurrent.
Vérifié : **silencieuse** sur une base au repos (fichiers vieux de deux heures),
**bavarde** sur une base écrite à l'instant.

**État après ce tour** : 10 mondes sur 12 produisent leur classement en 0-14 ms ;
les 2 autres — `Linux complet` (store incomplet) et `Linux drivers-net` (store
vide) — sont refusés avec le **bon** diagnostic. 24/24 endpoints OK, 841 tests
substrat, 31 tests CLI, 6 tests hubs.

### Un journal qu'on ne peut pas lire ne sert à rien (6 039 lignes → 33)

Constat en vérifiant : au démarrage du service, le journal recevait **6 039
avertissements** `T17k: PropsZone v2 decode failed — skipping key` — un par nœud
et par propriété dont le décodage échoue sur une base abîmée. Ils **noyaient tout
le reste**, y compris les lignes d'entretien que je cherchais : ma première
vérification a conclu « journal vide » alors que le service fonctionnait.

Le message est désormais **agrégé sur une échelle logarithmique** : on journalise
les 1er, 2e et 3e cas (avec nœud, clé et erreur — de quoi diagnostiquer), puis
10, 20, 50, 100, 200, 500, 1 000… avec le **total** qui avance. Les paliers serrés
au début sont voulus : deux ou trois exemples disent s'il s'agit d'un défaut
systématique ou d'un cas isolé. Le message voisin (`bulk collect failed`) reçoit
le même traitement.

**Mesuré après relance : 33 lignes au lieu de 6 039.** Et l'entretien devient
enfin visible :

```
entretien Runtime dev (engrams) — courbure 7832 arêtes mises à jour (1 247 797 visitées)
entretien Runtime dev (engrams) — 40 hub(s) en 37 ms (registres)
entretien Runtime prod          — 40 hub(s) en 126 ms (registres)
entretien Linux complet (v6.6)  — classement REFUSÉ : AUCUN enregistrement lisible
entretien Linux drivers-net     — classement REFUSÉ : le graphe est vide
entretien — 12/12 monde(s) enrichi(s)
```

On y voit aussi, en production, la **sonde d'intégrité du substrat** ajoutée plus
tôt : `STORE INCOMPLET : des nœuds sont annonces mais AUCUN enregistrement n'est
lisible` — le défaut qui, sans elle, restait invisible.

**État** : 12/12 mondes enrichis ; 10 produisent leur classement de hubs en 0-126 ms,
2 sont refusés avec le bon diagnostic. 841 tests substrat (1 échec préexistant sur
l'index ordonné, sans rapport), 35 tests CLI, 24/24 endpoints.

### DEUX CARTES POUR UN MÊME REGISTRE — la cause commune de quatre pannes silencieuses

Je cherchais pourquoi la sonde de lisibilité ne se déclenchait jamais. La cause
est unique, et c'est la même famille de défaut que les deux règles de slug :

**`cached_ro` remplissait SA carte statique locale** (avec horodatage d'usage et
éviction LRU), **tandis que la lecture « sans ouvrir » interrogeait une AUTRE
carte**, au niveau du module, que **personne ne remplissait jamais**. La lecture
ne trouvait donc rien — toujours — et **quatre fonctionnalités se rabattaient en
silence sur leur repli** :

| usage | ce qui se passait |
|---|---|
| ancrage du chat | le handle n'était pas trouvé → « base non ouverte » alors que la base **était** ouverte |
| ouvreur de mondes (`db_du_monde`) | chaque outil rouvrait une base au lieu de réutiliser le handle chaud |
| handle synaptique de `obrain_traverser` | la traversée se rabattait sur les échantillons des fibres |
| sonde de lisibilité de l'atlas | jamais exécutée → « volumétrie NON VÉRIFIÉE (store non sondé) » pour **tous** les mondes |

**Corrigé : une seule carte**, au niveau du module, avec l'horodatage d'usage —
`cached_ro` et `cached_ro_si_present` lisent et écrivent la même.

**Vérifié de bout en bout**, en citant le modèle mot pour mot :

```
world:runtime-dev-engrams [self] Runtime dev (engrams) — 372019 nœuds · 1188294 arêtes
  · volumétrie VÉRIFIÉE par lecture
world:self-demo-engrams  [self] Self-demo (engrams)  — 52 nœuds · 47 arêtes
  · volumétrie VÉRIFIÉE par lecture
world:linux-complet-v6-6 [connaissance] Linux complet (v6.6) —
  ⚠ INCOMPLET — le compteur annonce 1553071 nœuds et 4779754 arêtes, mais AUCUN
    enregistrement n'est lisible : ce monde n'a plus de données.
```

Le chat **cesse enfin de présenter un store vide comme un monde plein** — c'était
le défaut signalé, et il tenait à une carte fantôme.

C'est la quatrième fois dans cette session qu'un symptôme attribué à
l'infrastructure venait d'un **registre dédoublé** : les deux règles de slug, les
deux cartes de handles, la carte du store mémorisée sans la fenêtre, et les
compteurs du manifeste face aux zones vides. Le motif est constant — **deux
sources pour une même vérité, et c'est la plus faible qui gagne en silence**.

### L'ENTRETIEN EST DÉLÉGUÉ AU REDÉMARRAGE — il n'a plus à être demandé

Demande de l'utilisateur : « tu peux déléguer ça au processus de redémarrage ? »
C'est la bonne architecture, et pour une raison de fond : **les réparations
exigent une ouverture EXCLUSIVE, donc que plus personne ne tienne les bases. Le
seul moment où c'est vrai sans geste humain, c'est entre l'arrêt et le lancement
du service.**

`scripts/vizserve.sh` arrête, appelle **`scripts/entretien-bases.sh`**, puis
relance. L'entretien fait, **base par base dans une même fenêtre** :

1. **colonnes de degrés** — reconstruction EN PLACE, idempotente, 21 à 192 ms ;
2. **enregistrements corrompus** (`obrain repair`) — **diagnostic** par défaut,
   application seulement si `OBRAIN_REPAIR_APPLY=1` (elle ÉCRIT dans les bases).

Rien n'est obligatoire pour servir : tout échec est rapporté et le service
démarre quand même — un entretien qui empêcherait le démarrage serait pire que
pas d'entretien. `OBRAIN_SANS_ENTRETIEN=1` contourne le tout.

**Deux défauts de ma première version, mesurés et corrigés :**

1. **Les deux passes étaient séparées** (« toutes les colonnes », puis « tous les
   diagnostics »). Entre les deux, un autre serveur reprenait les bases et le
   diagnostic répondait « TENUE » pour 11 bases sur 12 : la fenêtre libre était
   gaspillée. On traite désormais chaque base d'un seul tenant — vérifier qu'elle
   est libre, reconstruire, diagnostiquer, pendant qu'elle l'est encore.
2. **L'arrêt n'attendait qu'une seconde.** L'entretien trouvait encore 8 bases
   « tenues » par le serveur PRÉCÉDENT, en train de mourir — un processus qui
   rend douze bases mmapées met plus d'une seconde. Le redémarrage attend
   maintenant la libération **effective** : port rendu ET plus aucun processus
   (avec le crochet dans le motif `pgrep`, le piège documenté du dépôt).

**Vérifié** : un `bash scripts/vizserve.sh` ordinaire affiche désormais

```
entretien · self-demo.obrain                    enregistrements : saine
entretien · linux-full3.obrain                  enregistrements : saine
entretien · runtime-dev.obrain                  TENUE · …/obrain bridge
entretien · 5 base(s) traitée(s), 8 tenue(s) par un autre processus
viz serve lancé (pid …) — racine: 200
```

**Ce qui reste hors d'atteinte, et pourquoi** : `runtime-dev` et `runtime-prod`
sont tenus par les **ponts MCP du harnais**, en permanence. Tant qu'ils tournent,
leur réparation d'enregistrements est impossible — l'entretien le **dit** à chaque
redémarrage au lieu d'échouer en silence. Les autres bases sont traitées dès
qu'un redémarrage les trouve libres ; un autre agent relançant le même service sur
le même port, la fenêtre est contestée, et c'est assumé : ce qui n'est pas fait
cette fois sera fait à la suivante.

### LES DEMANDES EN VOL SONT ATTACHÉES — plus aucune réparation ne se perd

Demande de l'utilisateur : « tu devrais avoir un protocole qui te permettrait
d'attacher des demandes en vol pendant que la base tourne ». C'était le chaînon
manquant, et il manquait **précisément là où ça compte**.

**Le défaut** : une base qu'on ne pouvait pas réparer (tenue par le service, par
les ponts MCP, par un autre agent) était **abandonnée** à ce passage. Le compte
rendu disait « TENUE » et **l'information mourait là** — au redémarrage suivant,
il fallait que quelqu'un se souvienne qu'elle était à réparer. Personne ne s'en
souvient.

**Le protocole** (`crates/obrain-cli/src/entretien.rs`) est le même que celui de
la mémoire du chat, pour la même raison — le substrat impose l'invariant
mono-écrivain, donc on **journalise l'intention** quand on ne peut pas agir, et on
**l'applique** quand on peut :

1. **en vol** — un producteur constate un défaut et **attache une demande** :
   la base, le genre de réparation, la raison **mesurée**, la source, l'heure.
   Fichier append-only, aucun verrou : rien ne bloque la lecture en cours ;
2. **à la fenêtre** — l'entretien de redémarrage relit la file, répare les bases
   libérées, et **accorde** ce qui a réussi. Ce qui n'a pas pu être fait **reste**,
   avec son **âge**.

**Idempotent** : attacher dix fois la même demande n'en crée qu'une (la dernière
mesure est gardée). Sans cela, un défaut constaté à chaque requête remplirait le
journal — le défaut des 6 039 lignes, transposé. **Un test l'ancre.**

**Premier producteur branché** : le calcul des hubs, quand il refuse pour un motif
**réparable** (colonne de degrés inutilisable). Il constate le défaut en pleine
lecture, ne peut pas le corriger — l'exclusivité est impossible pendant qu'on
lit — et l'attache.

**Vérifié de bout en bout**, sur les deux cas :

```
entretien · 2 demande(s) attachée(s) en vol, la plus ancienne il y a 9 s
entretien ·   dû : runtime-dev.obrain
entretien ·   dû : self-demo.obrain
entretien · runtime-dev.obrain   TENUE · …/obrain bridge       ← demande CONSERVÉE
entretien · self-demo.obrain     degrés : EN PLACE (…rescan…)  ← réparée ET ACQUITTÉE
```

```
état de la file après : 1 en attente · âge max 158 s
  · runtime-dev.obrain / degres · « colonne corrompue (mesure : 45x le réel) »
```

Une base libre est **réparée et acquittée** ; une base tenue **garde sa demande et
son âge**. Le jour où les ponts s'arrêtent, la réparation se fait au redémarrage
suivant — sans que personne ait eu à s'en souvenir, et sans qu'aucune mesure ne
soit perdue.

**CLI** : `obrain entretien` (ce qui est dû, et depuis quand),
`--attacher <store> --genre <g> --raison <mesure>`, `--accorder <store> --genre <g>`.

### LA COLONNE DE DEGRÉS SE CORROMPT TOUTE SEULE — le chemin d'écriture est en cause

En nettoyant ce que je croyais être une demande de test, j'ai vérifié la colonne
de `runtime-dev` avant de l'acquitter. Elle était **incohérente** :

```
n_slots = 407 005 · Σ degrés = 197 476 156 · max = 5 238 490 · arêtes ≈ 1 243 111
→ 159 fois le nombre réel d'arêtes
```

**Je me trompais sur deux choses, et la mesure m'a reprise :**

1. **La demande n'était pas un test.** Je l'avais attachée avec une raison
   fabriquée (« 45x le réel ») pour éprouver le protocole — mais le producteur
   `hubs` avait entre-temps **remplacé** cette raison par une mesure réelle (mon
   attachement est idempotent : la dernière mesure gagne). En l'acquittant, j'ai
   effacé une réparation due. Elle est **ré-attachée**, avec sa vraie mesure.
2. **La corruption n'est pas de moi.** La réparation automatique est **désactivée**
   (vérifié : `let _ = raison;`), et l'outil opérateur **ne pouvait pas tourner** —
   les ponts MCP tiennent `runtime-dev` en **exclusif**, toute tentative échoue en
   « already open by another process ». Pourtant la colonne a dérivé jusqu'à 159×
   **pendant l'exploitation**.

**Le coupable est donc le chemin d'ÉCRITURE du harnais.** `runtime-dev` est la
capture vivante, écrite en continu ; `runtime-prod`, écrit bien moins, a une
colonne **exacte** (Σ = 1 118 170 = son nombre d'arêtes). La piste est nette : un
chemin d'écriture (ou de rejeu WAL à l'ouverture) **incrémente les compteurs de
degrés sans contrepartie** — la colonne monte, et rien ne la fait redescendre.

**Ce que la chaîne a fait, et c'est exactement ce pour quoi elle est faite** : le
calcul des hubs a **détecté** l'incohérence, a **refusé** de publier un classement
faux, et a **attaché** une demande mesurée. Le protocole des demandes en vol a
donc servi **le jour même de son écriture**, sur un défaut qui n'existait pas
quand je l'ai conçu.

**Restauré** (colonne retirée, reconstruite par une ouverture neuve) :
`Σ = 1 252 664 · max = 33 155` → cohérente, à 0,77 % de la dérive normale d'une
base vivante. Sauvegarde de la colonne corrompue : `/tmp/colonne-159x.bak`.

**Ce qui reste ouvert, et qui est un vrai sujet moteur** : trouver le chemin
d'écriture qui incrémente sans contrepartie. Tant qu'il existe, la colonne de
`runtime-dev` dérivera de nouveau, le classement se refusera de nouveau, et une
demande s'attachera de nouveau — le système le dit, mais il ne le répare pas.

### LA CAUSE RACINE : une reconstruction qui ADDITIONNAIT au lieu de REMPLACER

« À toi de trouver et de tisser. » C'est trouvé, et c'est le défaut le plus
coûteux de cette base — parce qu'il était **silencieux** et qu'il **empirait tout
seul**.

**Le raisonnement.** `runtime-dev` annonçait 159 fois le nombre réel de ses arêtes
en degrés. J'avais : (1) désactivé ma réparation automatique — vérifié dans le
code ; (2) constaté que l'outil opérateur **ne pouvait pas tourner** — les ponts
MCP tiennent la base en exclusif. Donc **aucun outil de réparation n'avait pu
s'exécuter**, et la colonne avait pourtant dérivé. Il fallait chercher dans le
**chemin de lecture/écriture lui-même**.

**Le coupable**, dans `crates/obrain-substrate/src/degree_column.rs` :

```rust
let mut zf = sub.open_named_zone(filename)?;   // ← open_or_create : RÉUTILISE
ensure_room(&mut zf, total_bytes, 1 << 20)?;
// Zero-init payload (the underlying `ensure_room` grow_to already
// zero-fills new pages).          ← LE COMMENTAIRE EST FAUX EN RÉUTILISATION
```

`ensure_room` ne met à zéro que les pages **neuves**. Sur un fichier **existant**,
le payload garde ses anciennes valeurs. Or quand la CRC d'une colonne est
invalidée — une écriture tronquée sur une base **vivante** suffit — la
réouverture appelle `rebuild_degrees_from_scan`, qui **crée** la colonne
(réutilise le fichier) puis **ajoute** le résultat du scan aux anciennes valeurs.
**La colonne ne se reconstruisait pas : elle s'additionnait.**

159 × ≈ **158 reconstructions accumulées** — autant d'ouvertures d'une base
écrite en continu. `runtime-prod`, ouvert bien moins souvent, avait une colonne
**exacte** : c'est ce contraste qui a désigné le chemin.

**Le correctif** — une ligne, et elle remplace une supposition par un fait :

```rust
zf.as_slice_mut()[HEADER_SIZE..HEADER_SIZE + payload_bytes].fill(0);
```

**Le test qui l'ancre** (`degree_column::tests::recreer_sur_un_fichier_existant_remet_a_zero`) :
une colonne portant 3 et 5, recréée sur le même fichier, doit rendre **0** — pas 3
et 5. Avant le correctif, ce test échoue : c'est exactement l'accumulation mesurée.

**Ce que la chaîne avait fait, en attendant** : détecter (159× > tolérance),
**refuser** de publier un classement faux, et **attacher** une demande mesurée.
Le protocole des demandes en vol — écrit quelques heures plus tôt sur ta
suggestion — a servi **le jour même**, sur un défaut qui n'existait pas quand je
l'ai conçu.

**État** : `runtime-dev` restauré et **stable** (`Σ = 1 252 664 · +0,77 %`, la
dérive normale d'une base vivante) ; la demande est **acquittée**, cause traitée à
la racine. 842 tests substrat (1 échec préexistant, index ordonné), 40 tests CLI,
24/24 endpoints.

**Le motif, une cinquième fois** : un **commentaire qui affirme une propriété
fausse** (« ensure_room zero-fills ») a tenu lieu de vérification pendant que le
code faisait autre chose. Après les deux règles de slug, les deux cartes de
handles, la carte du store sans la fenêtre et les compteurs du manifeste face aux
zones vides — c'est toujours **une source de vérité affirmée plutôt que mesurée**.

### Vérification de bout en bout du correctif — sur fichiers réels, pas en unité

Le correctif est dans le binaire servi, et la vérification a été faite **sur une
copie réelle**, pas seulement par un test unitaire :

```
AVANT                          : n_slots=37 · Σ degrés = 30   (arêtes 30)
CRC invalidée (octet de payload abîmé — l'état d'une écriture tronquée)
APRÈS ouverture (reconstruction) : n_slots=37 · Σ degrés = 30   → REMPLACE
```

Avant le correctif, la même manipulation donnait **60** (30 conservés + 30
rescanés) : c'est exactement l'accumulation qui a porté `runtime-dev` à 159 fois
son nombre d'arêtes en 158 reconstructions.

**Portée vérifiée du correctif** — les autres colonnes héritent ou sont hors de
cause :

| colonne / zone | verdict |
|---|---|
| colonne **générique** de degrés | **corrigée** — `create_by_filename` remet à zéro explicitement |
| colonnes **typées** (par type d'arête) | **hérite** : elles n'appellent `create_by_filename` que si `open` a rendu `None` |
| auto-guérison typée (`zero_type`) | déjà correcte : elle remet à zéro en place |
| `cdc_persist` | sûr : n'écrit son en-tête **que si la zone est vide** |
| `journal_zone` | sûr : il **remplace** son contenu (`shrink_to` + recopie complète) |

Aucun appelant ne comptait sur l'ancien comportement (relecture faite : les trois
seuls appelants sont la reconstruction générique, la voie typée, et les tests).

**État après déploiement** : colonne de `runtime-dev` **stable** (`Σ = 1 252 664`,
+0,77 % — la dérive d'une base vivante, **pas** une accumulation), file
d'entretien **vide** (0 en attente), **24/24 endpoints**, 856 tests substrat
(1 échec préexistant sur l'index ordonné, chantier d'un autre agent).

**Le motif, sixième occurrence** — et celle-ci est la plus instructive : ni un
registre dédoublé, ni une mesure périmée, mais **un commentaire qui affirmait une
propriété du code** (« `ensure_room` zero-fills ») et qui a tenu lieu de
vérification. Le correctif tient en une ligne ; c'est de l'avoir cru sur parole
qui a coûté 158 reconstructions silencieuses.

### LE PROTOCOLE EST VISIBLE — un troisième temps qui manquait

Le protocole des demandes en vol avait un **producteur** (il attache quand la
réparation est impossible) et un **consommateur** (l'entretien de redémarrage
applique et accorde). Il manquait le troisième temps : **l'interface**. Une
réparation due n'existait que dans la sortie d'une commande que personne ne
lance — et une attente silencieuse ne se distingue pas d'un oubli.

**Ajouté** :

- `GET /api/entretien` — les réparations dues, avec leur **âge** et la commande
  qui les applique ;
- une **pastille dans l'en-tête du chat** : `⚠ 1 réparation due · 1 min`, dont
  l'infobulle nomme la base, le genre, la raison mesurée et l'ancienneté.

**Vérifié dans le navigateur** (geste réel, CDP) :

```
pastilles de l'en-tête : ⚠ 1 réparation due · 1 min | think visible | ✕
infobulle : Réparations attachées en vol, en attente de la fenêtre d'exclusivité
            (elles s'appliquent au prochain redémarrage) :
            • kv-linux-e1000.obrain / enregistrements — controle de visibilite…
```

Le contrôle a été fait avec une demande **réelle mais bénigne** (un contrôle de
visibilité que j'ai attaché et acquitté moi-même, raison explicite) : la pastille
apparaît, l'infobulle explique, et l'acquittement la fait disparaître.

**Le retenu** : un protocole se juge à ce qu'on peut **voir**, pas à ce qu'on peut
taper. Les deux premiers temps étaient vérifiables en ligne de commande ; le
troisième ne l'était pas — et c'est celui qui décide si une dette technique se
paie ou s'oublie.

---

## 2026-09-10 — chantier « Dashboard graph : big picture tissée & instantanéité »

### Représentation (Monde)
- Cartographie auto-adaptée : projets+branches (2 sauts), tissu organique (liens denses), familles.
- Cascade multi-hop au clic (3 sauts), survol sans doublon, épinglage multi, vue du dessus, carte-mère big picture (0 requête réseau), aide clavier (H/?).
- Grammaire de contexte unifiée `↰ / ↳ / ·` ; historique de navigation réel (pushState/popstate) ; deep-links `?store=&dive=` + titres.

### Performance & backend
- Agrégats durables disque+mémoire (mtime), `< 1 ms` aux revisites, survie aux redémarrages ; warm au déploiement (`vizserve.sh`).
- `/api/viz/space` allégé (`links=0`) + clé unique ; préchauffage auto des enfants et petits-enfants (cascade serveur) ; requêtes GQL cachées.
- Monitoring `GET /api/viz/status`, pages `/sitemap.xml` générées à la volée.

### Qualité & livrables
- `docs/dashboard-viz/GRAPH.md` (base graph : décisions, matrice, backlog).
- Vérifications versionnées : `scripts/smoke-backend.sh`, `scripts/e2e-dashboard.mjs`, `scripts/check-all.sh`.
- Refactor partiel (Étape F) : primitives pures extraites dans `src/graph/monde/util.ts`.

---

All notable changes to Obrain will be documented in this file.

This project was forked from [GrafeoDB/grafeo](https://github.com/GrafeoDB/grafeo) and rebranded as **Obrain** ([obrain.dev](https://obrain.dev)). The upstream Grafeo changelog is preserved in `CHANGELOG-grafeo.md` for historical reference.

## [0.0.1-m6-zorder] - 2026-09-07

Consolidation sur `main` de la vague zorder/M6 (feat/release-m6-zorder, HEAD `adc11a68`). Détail daté et rejouable : `docs/ledger-ameliorations-2026-09-04.md`, RFCs `docs/rfc/`.

### Moteur / substrate
- Fenêtres 2D Z-order : `CALL obrain.window_2d` (C5) et `obrain.window_2d_energy` (C3, sous-graphe vivant) — scans/plages Z, lecture seule.
- BM25 ≤ 1 ms (684 µs mesuré), RAG topologique industrialisé, kernel vivant, courbure Ricci-Ollivier (Jost-Liu, par arête + `node_curvature`) et HKS 3 échelles par nœud.
- Reverse-adjacence `PART_OF` O(1) (compteur µs) + accesseurs `sessions_part_of`.
- CDC : journal zone `substrate.cdc_journal` persisté ; rechargement **paresseux** (fix régression d'ouverture CLI/bridge ~0,9 s/1 Go → 0,07 s/35 Mo).
- Auto-guérison des colonnes de degrés typées périmées (fini le `MATCH (a)-[:T]->(b)` = 0 silencieux) + `SubstrateStore::edge_endpoints_by_id`.
- Indexer M6 : indexation optimisée (colonnes mono-passage, caches top-N/compteurs, requêtes en µs), `tests_pass` indexé.

### Recherche (formes pour l'IA) — 5/5 + relief
- `obrain.search_delta` — diff CDC graphe depuis `since_ms`.
- `obrain.search_surprise` — surprise d'activité (activité vs attente ∝ degré).
- `obrain.search_by_role` — rôles structurels invariants au contenu (HKS + clustering ; cache sidecar < 1 ms).
- `obrain.search_conflicts` — dissonance temporelle d'états.
- `obrain.search_causes` / `obrain.search_effects` — spread directionnel causal.
- `obrain.relief` — projection contextuelle ; procédures toutes classées LECTURE.

### CLI / outils
- `obrain compare <A> <B>` — comparatif multi-variantes (identité (label, qn), mode structurel rapide ~80 ms/37 k, `--attrs` profond, résumés précalculés par journal d'import) ; vue N-variantes par paires.
- `obrain enrich [--ricci]` — passes additifs/idempotentes post-import ; `obrain repair-degrees`, `journal migrate`, `native-import`.
- Bridge : sessions_list/session_load optimisés (memo-cache, requêtes ancrées, 4-17 ms), support OR-EXISTS côté planner (fini les faux silencieux).


## [0.2.0] - 2026-04-22

### 🌋 Substrate cutover — topology-as-storage

Obrain's primary storage backend is now **`SubstrateStore`** — a single
mmap'd directory where the topology *is* the storage. `LpgStore` (the
legacy in-memory graph + bincode snapshots) is deprecated and will be
removed in a subsequent release.

See [RFC-SUBSTRATE](docs/rfc/substrate/format-spec.md) and the
[Migration guide](docs/MIGRATION.md).

### Breaking

- **File format**: new `substrate.obrain/` directory layout (32 B node
  records, 30 B edge records, 4 KiB property pages, string heap with
  `(offset, len)`). Existing `.obrain` files must be migrated via
  `obrain-migrate --upgrade`. A 7-day rollback window is supported
  using the `legacy-v0.1` release binary.
- **Cognitive stores** (`Energy`, `Scar`, `Utility`, `Affinity`,
  `Synapse`, `Engram`, `Coactivation`) are now thin views over
  substrate columns; direct writers that targeted the old monolithic
  stores must move to `SubstrateStore::*` column-view APIs.
- **HNSW index replaced** by the L0 (128-bit) / L1 (512-bit) / L2 (f16
  cosine) tier cascade. The public retrieval API (`vector_search`)
  keeps the same signature, but the implementation no longer builds
  an in-RAM HNSW graph.

### Added

- `obrain-substrate` crate — single mmap'd store with WAL-native
  durability, index-free adjacency, column-inline cognitive state.
- `obrain-migrate` CLI — one-shot offline migrator from `.obrain`
  legacy files to the substrate directory layout (dry-run,
  upgrade, force modes).
- **Self-maintaining Thinkers** — auto-started on `open()`:
  `Consolidator` (energy decay), `CommunityWarden` (LDleiden + Hilbert
  compaction), `Predictor` (retrieval warm-up), `Dreamer`
  (cross-community synapse proposals).
- **Geometric inference columns** — `ricci` (Ricci-Ollivier curvature
  per edge), `curvature` (per node), heat-kernel diffusion,
  geodesics over the f16 embedding manifold.
- **LDleiden incremental community detection** — online, `O(|ΔE|)`
  on edge mutations; drives `community_id` and Hilbert page
  ordering.
- `neo4j2obrain` rewrite — writes substrate directly with cognitive
  by-construction (embeddings, tiers, communities, centrality,
  Ricci, COACT edges) in one import.

### Performance (measured on 10⁶-node synthetic + megalaw)

| Metric | 0.1.x (LpgStore) | 0.2.0 (Substrate) | Gain |
|---|---|---|---|
| RSS total (10 users + 5 KBs) | ~110 GiB | ≤ 18 GiB | ÷ 6-10 |
| RSS anonymous incompressible | 5–10 GiB | ≤ 1 GiB | ÷ 10 |
| Startup (10⁶ nodes) | 5–15 s | ≤ 100 ms | ÷ 50-150 |
| Retrieval p95 (10⁶ nodes) | 30–100 ms | ≤ 1 ms | ÷ 30-100 |
| Recall@10 vs HNSW f32 baseline | 100 % | ≥ 99 % | preserved |

### Fixed (resolved by construction)

- Cognitive stores bypass-WAL gotcha — every reinforce / energy
  update / scar insert is now WAL-logged synchronously before the
  column write.
- `AssetRegistry` / `RoomStore` / `SpaceStore` / `IntegrationStore`
  direct-mutation paths — all routed through `HubWalStore` + substrate
  WAL-native columns.
- Dichotomy `ObrainDB::open` (full RAM) vs `ObrainDB::open_overlay`
  (mmap + delta LpgStore) — single `open` path.
- Cognitive state WAL vs full-snapshot inconsistency — single source
  of truth (substrate).

## [0.0.1] - 2026-03-27

### 🎉 Initial Release — Clean Break from Grafeo

This is the first release of **Obrain**, a complete rebrand of the Grafeo graph database.

### Summary

- Full rebrand: all references to "grafeo" replaced with "obrain" across 15 crates, 7 language bindings, CI/CD, and documentation
- New file extension: `.obrain` (replaces `.grafeo`)
- New npm scope: `@obrain`
- Version reset to `0.0.1` — clean break, no backward compatibility with previous Grafeo releases

### Inherited Features

- **Multi-model graph database**: LPG (Labeled Property Graph) + RDF dual-model storage
- **6 query languages**: GQL (ISO), Cypher, Gremlin, GraphQL, SPARQL, SQL/PGQ
- **ACID transactions** with MVCC epoch-based concurrency
- **Vector search**: HNSW index for approximate nearest-neighbor queries
- **Full-text search**: BM25-based text indexing
- **Temporal properties**: opt-in append-only versioning with point-in-time queries
- **7 language bindings**: Python, Node.js, C, WASM, Go, Dart, C#
- **Snapshot persistence**: binary snapshot format with WAL (Write-Ahead Log)
- **Observability**: Prometheus metrics export, structured tracing spans
- **Graph Data Science**: community detection, centrality, pathfinding algorithms
- **Read-only mode**: shared file lock for concurrent readers

### Breaking

- No backward compatibility with previous Obrain releases
- File format uses `.obrain` extension exclusively
- All crate names changed from `obrain-*` to `obrain-*`
- Python package: `obrain` (was `obrain`)
- npm package: `@obrain/obrain` (was `@obrain/obrain`)
