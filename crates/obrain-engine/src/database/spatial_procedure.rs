//! Index spatiaux vus par la SESSION — DDL, procédures `CALL`, planificateur.
//!
//! ── POURQUOI UNE POIGNÉE, ET PAS UN ACCÈS À `ObrainDB` ─────────────────────
//!
//! Le DDL GQL, les procédures `CALL` et le planificateur vivent dans `Session`,
//! qui ne détient pas d'`Arc<ObrainDB>` — et ne doit pas en détenir : la base
//! tient le store, la session tient le store, une poignée forte vers la base
//! fermerait le cycle et empêcherait la libération. La poignée porte donc les
//! CLONES `Arc` dont elle a besoin, exactement comme `PoigneeRechercheHybride`
//! et `PoigneeIndexVectoriels`.
//!
//! ── CE QU'ELLE EXPOSE, ET CE QU'ELLE N'EXPOSE PAS ──────────────────────────
//!
//! Six opérations, pas l'API entière : créer, supprimer, rayon, kNN, lister,
//! résoudre. Une poignée qui exposerait `ObrainDB` entière rendrait la
//! frontière décorative — et la frontière EST le sujet : la session ne peut
//! toucher que ce qu'un index spatial sait faire.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use obrain_common::types::{NodeId, PropertyKey, Value};
use obrain_common::utils::error::{Error, Result};
use parking_lot::RwLock;

use crate::query::plan::LogicalExpression;
use obrain_core::graph::GraphStore;
use obrain_core::index::geo::point_lon_lat;
use obrain_core::index::spatial::SpatialIndex;

/// Le registre partagé entre la base, l'observateur et les poignées.
///
/// ── POURQUOI UN CACHE DE NOMS ──────────────────────────────────────────────
///
/// Le catalogue durable est un FICHIER : `SubstrateStore::noms_index()` appelle
/// `lire_catalogue()`, qui fait un `std::fs::read_to_string` et reparse toutes
/// les déclarations. Résoudre un nom d'index par cette voie à chaque requête
/// coûterait une lecture disque — l'exact contraire de la cible
/// (microsecondes). Le cache ne vit que tant que rien ne change : il est
/// invalidé à chaque création, renommage et suppression.
#[derive(Default)]
pub(crate) struct RegistreSpatial {
    index: RwLock<HashMap<String, Arc<RwLock<SpatialIndex>>>>,
    noms: RwLock<Option<Vec<(String, String, String)>>>,
    /// Couples `(label, propriété)` SUIVIS : chargés, ou en cours de
    /// construction. L'observateur le consulte AVANT le verrou `index` : une
    /// écriture qui ne concerne aucun couple suivi n'attend jamais une
    /// construction (revue de #282 : sans lui, toute écriture de propriété de
    /// la base attendait, en tenant son verrou de nœud). Un couple entre ici
    /// AVANT le balayage, ce qui garde la construction exacte (voir
    /// [`Self::sous_verrou`]).
    ///
    /// ── INVARIANT (revue de #282, 21/11 nuit) ─────────────────────────────
    ///
    /// Quand `index` n'est pas tenu en écriture, `suivis` contient EXACTEMENT
    /// les couples des index chargés. Pour cela, tout ajout et tout retrait de
    /// couple se fait SOUS le verrou d'écriture de `index` (ordre `index` puis
    /// `suivis`, jamais l'inverse) : construction, publication, échec de
    /// construction, retrait. Hors de ces sites, `suivis` n'est tenu qu'en
    /// lecture, en feuille, et relâché avant de prendre `index`.
    ///
    /// AVANT : `retirer` retirait l'index, relâchait le verrou, puis retirait le
    /// couple ; une construction pouvait publier entre les deux, et le retrait
    /// effaçait alors le couple d'un index chargé (vu rouge, par barrière
    /// déterministe : `drop_concurrent_dune_reconstruction_garde_lindex_suivi`).
    /// Un échec de construction laissait de même un couple sans index.
    suivis: RwLock<HashSet<(String, String)>>,
}

/// Le verrou d'écriture du registre pendant une construction, et le nettoyage
/// du couple si elle n'a rien publié.
///
/// `Drop::drop` s'exécute AVANT la libération de `index` : le nettoyage se fait
/// donc sous `R`, comme tout retrait de couple (invariant de
/// [`RegistreSpatial::suivis`]). Il couvre le retour anticipé (un index existe
/// déjà : on garde son couple), la réussite (l'index vient d'être publié : on
/// le garde) et l'échec par panique (rien de publié : le couple posé pour la
/// construction partirait sinon orphelin, et toute écriture de la propriété
/// attendrait pour rien).
struct SousVerrou<'a> {
    index: parking_lot::RwLockWriteGuard<'a, HashMap<String, Arc<RwLock<SpatialIndex>>>>,
    suivis: &'a RwLock<HashSet<(String, String)>>,
    cle: &'a str,
    couple: Option<(String, String)>,
}

impl Drop for SousVerrou<'_> {
    fn drop(&mut self) {
        if let Some(c) = &self.couple
            && !self.index.contains_key(self.cle)
        {
            self.suivis.write().remove(c);
        }
    }
}

/// Le couple DÉCLARÉ que désigne un identifiant `label:propriété` écrit par l'utilisateur, où
/// le label peut lui-même porter un `:`.
pub(super) fn couple_declare(
    store: Option<&obrain_substrate::SubstrateStore>,
    identifiant: &str,
) -> Option<(String, String)> {
    (identifiant.match_indices(':'))
        .map(|(i, _)| (&identifiant[..i], &identifiant[i + 1..]))
        .find(|(l, p)| declaration_spatiale(store, l, p))
        .map(|(l, p)| (l.to_string(), p.to_string()))
}

/// La clé d'un index → `(label, propriété)`.
fn couple(cle: &str) -> Option<(String, String)> {
    super::cle_index::lire_cle(cle).map(|(l, p)| (l.into_owned(), p.to_string()))
}

impl RegistreSpatial {
    pub(crate) fn nouveau() -> Self {
        Self::default()
    }

    /// L'index d'une clé `label:propriété`, s'il est chargé.
    pub(crate) fn get(&self, cle: &str) -> Option<Arc<RwLock<SpatialIndex>>> {
        self.index.read().get(cle).cloned()
    }

    /// L'index d'une clé, construit par `construire` s'il n'est pas chargé.
    /// Voir [`Self::sous_verrou`].
    pub(crate) fn construire_sous_verrou(
        &self,
        cle: &str,
        construire: impl FnOnce() -> SpatialIndex,
    ) -> Arc<RwLock<SpatialIndex>> {
        self.sous_verrou(cle, false, construire)
    }

    /// Construit par `construire` et REMPLACE l'index d'une clé (un
    /// `CREATE INDEX` explicite rebâtit). Voir [`Self::sous_verrou`].
    pub(crate) fn rebatir_sous_verrou(
        &self,
        cle: &str,
        construire: impl FnOnce() -> SpatialIndex,
    ) -> Arc<RwLock<SpatialIndex>> {
        self.sous_verrou(cle, true, construire)
    }

    /// Construction et publication SOUS LE VERROU D'ÉCRITURE du registre, du
    /// balayage à la publication.
    ///
    /// ── POURQUOI SOUS VERROU (revue de #282, 21/11/2026) ──────────────────
    ///
    /// Construire hors verrou, puis publier, laisse une fenêtre : une mutation
    /// dont le balayage a lu l'ANCIENNE valeur, et dont la notification arrive
    /// AVANT la publication, ne trouve aucun index à mettre à jour. L'index
    /// publié porte alors l'ancienne valeur, jusqu'au prochain rebâti (vu
    /// rouge : `une_mutation_pendant_la_construction_nest_pas_perdue`).
    ///
    /// ── ORDRE DES VERROUS (relu dans le code le 21/11, pas prouvé) ────────
    ///
    /// | Verrou | Où |
    /// |---|---|
    /// | `V(n)` | `verrou_ecriture_noeud` du substrat, `Mutex`, 256 tranches ; tenu par `set_node_property` (scalaire, blob), `remove_node_property` et l'import en lot (blob) PENDANT leurs notifications |
    /// | `S` | `suivis` ci-dessus ; écrit seulement sous `R` (invariant ci-dessus) |
    /// | `R` | `index` ci-dessus (ce verrou) |
    /// | `I(k)` | le verrou de CHAQUE index |
    /// | `Z` | les verrous internes de LECTURE du substrat (`get_node_property`, `node_has_label`, `nodes_by_label`), pris et rendus dans l'appel |
    ///
    /// Chemins, dans l'ordre où chacun prend ses verrous :
    /// - écrivain de propriété : `V(n)` → `S` (lecture, rendu) → `R` (lecture,
    ///   rendu) → `I(k)` (écriture) → `Z` ;
    /// - écrivain de label, suppression, résurrection : pas de `V` ; `S` → `R`
    ///   → `I(k)` → `Z` ;
    /// - construction (ici) : `R` (écriture, TENU) → `S` (écriture, bref,
    ///   imbriqué) → `Z` ; jamais `V`, jamais `I` ;
    /// - retrait (`retirer`) : `R` (écriture, TENU) → `S` (écriture, bref,
    ///   imbriqué) ;
    /// - requête : `R` (lecture, rendu) → `I(k)` (lecture, rendu) → `Z`.
    ///
    /// Aucun chemin ne prend `V` après un autre verrou, ni `R` en tenant un
    /// `I`, ni `R` en tenant `S` : `S` est une feuille, `R` puis `S` est le
    /// seul ordre imbriqué. La relecture n'a pas trouvé de cycle. C'est une DÉDUCTION sur
    /// les gardes relues (motif `let … = ….lock()/write()/read()`), pas une
    /// preuve — d'où les tests bornés `aucun_interblocage_pendant_*`,
    /// qui fait tourner chaque chemin pendant qu'une construction tient `R`.
    ///
    /// Coût : pendant une construction (648 ms à 10⁶ points au banc), les
    /// requêtes spatiales et les écritures qui concernent un couple SUIVI
    /// attendent — chaque écrivain de propriété en tenant son `V(n)`, donc
    /// aussi les écritures sur les autres nœuds de sa tranche. Les écritures
    /// sans rapport ne prennent jamais `R` (grâce à `S`).
    fn sous_verrou(
        &self,
        cle: &str,
        remplacer: bool,
        construire: impl FnOnce() -> SpatialIndex,
    ) -> Arc<RwLock<SpatialIndex>> {
        // `R` d'abord : tout ajout et tout retrait de couple se fait sous lui
        // (invariant de `suivis`). Le couple est posé AVANT le balayage : une
        // écriture dont la notification a vu le couple non suivi a eu lieu
        // avant cette pose, donc avant le balayage, qui la voit ; une écriture
        // postérieure voit le couple, et sa notification attend la
        // publication. Personne ne peut le retirer tant que `R` est tenu.
        let mut etat = SousVerrou {
            index: self.index.write(),
            suivis: &self.suivis,
            cle,
            couple: couple(cle),
        };
        if !remplacer && let Some(existant) = etat.index.get(cle) {
            // Un autre constructeur a pu passer pendant qu'on attendait : son
            // index est chargé, donc son couple l'est aussi.
            return Arc::clone(existant);
        }
        if let Some(c) = &etat.couple {
            self.suivis.write().insert(c.clone());
        }
        #[cfg(test)]
        declencher(&CROCHET_AVANT_BALAYAGE, cle);
        let construit = Arc::new(RwLock::new(construire()));
        #[cfg(test)]
        declencher(&CROCHET_AVANT_PUBLICATION, cle);
        etat.index.insert(cle.to_string(), Arc::clone(&construit));
        drop(etat);
        self.invalider_noms();
        construit
    }

    /// Écarts entre les index chargés et les couples suivis. Vide = cohérent.
    /// Ordre des verrous : registre, puis couples.
    #[cfg(test)]
    pub(crate) fn incoherences(&self) -> Vec<String> {
        let index = self.index.read();
        let suivis = self.suivis.read();
        let mut ecarts = Vec::new();
        for cle in index.keys() {
            if let Some(c) = couple(cle)
                && !suivis.contains(&c)
            {
                ecarts.push(format!("index chargé mais non suivi : {cle}"));
            }
        }
        for (l, p) in suivis.iter() {
            if !index.contains_key(&crate::database::cle_index::cle_index(l, p)) {
                ecarts.push(format!("couple suivi sans index : {l}:{p}"));
            }
        }
        ecarts
    }

    /// Une propriété fait-elle partie d'un couple suivi ?
    pub(crate) fn suit_propriete(&self, propriete: &str) -> bool {
        self.suivis.read().iter().any(|(_, p)| p == propriete)
    }

    /// Un label fait-il partie d'un couple suivi ?
    pub(crate) fn suit_label(&self, label: &str) -> bool {
        self.suivis.read().iter().any(|(l, _)| l == label)
    }

    /// Au moins un couple est-il suivi ?
    pub(crate) fn suit_quelque_chose(&self) -> bool {
        !self.suivis.read().is_empty()
    }

    /// Retire l'index d'une clé. Rend `true` s'il était chargé.
    pub(crate) fn retirer(&self, cle: &str) -> bool {
        // L'index ET son couple partent sous le MÊME verrou d'écriture : une
        // construction ne peut pas publier entre les deux.
        let mut index = self.index.write();
        let retire = index.remove(cle).is_some();
        if let Some(c) = couple(cle) {
            #[cfg(test)]
            declencher(&CROCHET_RETIRER, cle);
            self.suivis.write().remove(&c);
        }
        drop(index);
        self.invalider_noms();
        retire
    }

    /// Les index dont la clé commence par `prefixe` (typiquement `label:`),
    /// avec leur clé. Copie des `Arc` : l'appelant travaille hors du verrou.
    pub(crate) fn pour_label(&self, prefixe: &str) -> Vec<(String, Arc<RwLock<SpatialIndex>>)> {
        self.index
            .read()
            .iter()
            .filter(|(cle, _)| cle.starts_with(prefixe))
            .map(|(cle, i)| (cle.clone(), Arc::clone(i)))
            .collect()
    }

    /// Tous les index chargés, avec leur clé (copie des `Arc`).
    pub(crate) fn tous_avec_cle(&self) -> Vec<(String, Arc<RwLock<SpatialIndex>>)> {
        self.index
            .read()
            .iter()
            .map(|(cle, i)| (cle.clone(), Arc::clone(i)))
            .collect()
    }

    /// Les noms d'index spatiaux, `(nom, label, propriété)`, triés.
    ///
    /// Le PREMIER appel lit le catalogue (fichier) ; les suivants lisent le
    /// cache, jusqu'à la prochaine création, renommage ou suppression.
    pub(crate) fn noms(
        &self,
        sub: Option<&obrain_substrate::SubstrateStore>,
    ) -> Vec<(String, String, String)> {
        if let Some(cache) = self.noms.read().as_ref() {
            return cache.clone();
        }
        let Some(sub) = sub else {
            return Vec::new();
        };
        let mut noms: Vec<(String, String, String)> = sub
            .noms_index()
            .into_iter()
            .filter(|(_, d)| d.genre == "spatial")
            .map(|(n, d)| (n, d.label, d.propriete))
            .collect();
        noms.sort();
        *self.noms.write() = Some(noms.clone());
        noms
    }

    /// Oublie le cache de noms (appelé à chaque changement du catalogue).
    pub(crate) fn invalider_noms(&self) {
        *self.noms.write() = None;
    }
}

/// Ce que la session peut faire d'un index spatial.
///
/// Tout est en MICROSECONDES côté index (1,8 µs mesurés à 10⁶ points) ; ce qui
/// peut coûter cher est le premier appel après une ouverture, qui reconstruit
/// l'arbre (648 ms à 10⁶) — une fois, paresseusement.
pub trait IndexSpatiaux: Send + Sync {
    /// Construit l'index `:label(propriété)` et le nomme. Rend le nombre de
    /// points indexés.
    ///
    /// # Errors
    ///
    /// Nom déjà porté par un autre index spatial, ou catalogue illisible.
    fn creer(&self, nom: &str, label: &str, propriete: &str) -> Result<usize>;

    /// Retire un index (par son nom ou `label:propriété`).
    ///
    /// # Errors
    ///
    /// Nom inconnu — une erreur qui le nomme, jamais un `false` muet.
    fn supprimer(&self, nom_ou_ident: &str) -> Result<bool>;

    /// Les nœuds à moins de `rayon_m` mètres, par distance croissante. `vue` : le store tel
    /// que l'appelant a le droit de le lire.
    ///
    /// # Errors
    ///
    /// Index inconnu.
    fn rayon(
        &self,
        vue: &dyn GraphStore,
        nom_ou_ident: &str,
        lon: f64,
        lat: f64,
        rayon_m: f64,
    ) -> Result<Vec<(NodeId, f64)>>;

    /// Les `k` nœuds les plus proches, par distance croissante. `vue` : voir [`Self::rayon`].
    ///
    /// # Errors
    ///
    /// Index inconnu.
    fn plus_proches(
        &self,
        vue: &dyn GraphStore,
        nom_ou_ident: &str,
        lon: f64,
        lat: f64,
        k: usize,
    ) -> Result<Vec<(NodeId, f64)>>;

    /// Nombre de nœuds du label dont la propriété porte une valeur non nulle
    /// qui N'EST PAS un point. Tant qu'il n'est pas nul, le balayage GQL
    /// refuserait `distance()` : le planificateur doit se replier sur lui.
    ///
    /// # Errors
    ///
    /// Index inconnu.
    fn non_points(&self, nom_ou_ident: &str) -> Result<usize>;

    /// Les index nommés, `(nom, label, propriété)`, triés par nom.
    fn noms(&self) -> Vec<(String, String, String)>;

    /// `(label, propriété)` d'un nom ou d'un identifiant `label:propriété`.
    ///
    /// # Errors
    ///
    /// Ni un nom connu ni l'identifiant d'un index déclaré.
    fn resoudre(&self, nom_ou_ident: &str) -> Result<(String, String)>;
}

/// Ce qu'un balayage du label trouve sur la propriété : les points, et les
/// identifiants dont la valeur n'est PAS un point.
pub(crate) struct Collecte {
    pub(crate) points: Vec<(u32, f64, f64)>,
    /// Valeur NON NULLE qui n'est pas un point (`"oops"`, trois nombres…).
    /// Le balayage GQL refuse `distance()` dessus ; l'index doit le savoir.
    pub(crate) non_points: Vec<u32>,
}

/// Balaie un label sur une propriété.
///
/// UNE seule définition, utilisée par la base ET par la poignée : deux scans
/// divergeraient sur ce qu'est un point indexable, et l'index contiendrait
/// alors autre chose que ce que la requête interroge. `Null` et l'absence ne
/// sont ni un point ni une faute (le balayage les écarte en silence) ; toute
/// autre valeur non point est une faute que le balayage REFUSE.
pub(crate) fn collecter_points(
    store: &dyn obrain_core::graph::GraphStoreMut,
    label: &str,
    property: &str,
) -> Collecte {
    let pk = PropertyKey::new(property);
    let mut points: Vec<(u32, f64, f64)> = Vec::new();
    let mut non_points: Vec<u32> = Vec::new();
    for &node_id in &store.nodes_by_label(label) {
        let Some(v) = store.get_node_property(node_id, &pk) else {
            continue;
        };
        if matches!(v, Value::Null) {
            continue;
        }
        match point_lon_lat(&v) {
            Some((lon, lat)) => points.push((node_id.0 as u32, lon, lat)),
            None => non_points.push(node_id.0 as u32),
        }
    }
    Collecte { points, non_points }
}

/// Construit l'index d'un label sur une propriété, non-points compris.
pub(crate) fn construire_index(
    store: &dyn obrain_core::graph::GraphStoreMut,
    label: &str,
    property: &str,
) -> SpatialIndex {
    let Collecte { points, non_points } = collecter_points(store, label, property);
    let mut index = SpatialIndex::build(points);
    for id in non_points {
        index.marquer_non_point(id);
    }
    index
}

/// Applique la valeur VIVANTE d'une propriété à un index : point → inséré ;
/// absent ou `Null` → retiré (le balayage l'écarte en silence) ; toute autre
/// valeur → marquée non-point (le balayage la REFUSE, l'index doit le savoir).
fn appliquer_valeur(index: &mut SpatialIndex, id: u32, valeur: Option<&Value>) {
    match valeur {
        None | Some(Value::Null) => {
            index.retirer(id);
        }
        Some(v) => match point_lon_lat(v) {
            Some((lon, lat)) => {
                index.inserer(id, lon, lat);
            }
            None => index.marquer_non_point(id),
        },
    }
}

/// Crochets de test de `RegistreSpatial::sous_verrou`, verrou du registre
/// TENU : avant le balayage, et entre la construction et la publication. Un
/// test en pose un pour UNE clé ; les autres clés ne le déclenchent pas (les
/// tests tournent en parallèle dans le même binaire).
///
/// Une LISTE par clé, pas un emplacement unique : avec `Option`, deux tests
/// qui posaient chacun leur crochet en parallèle s'écrasaient, et le crochet
/// perdu ne tournait jamais (mesuré le 22/11 : 9 rouges sur 40 passages de
/// `spatial_procedure::tests`, alternativement sur les deux tests qui posent
/// `CROCHET_AVANT_PUBLICATION`).
#[cfg(test)]
#[allow(clippy::type_complexity)]
type Crochet = parking_lot::Mutex<Vec<(String, Box<dyn FnOnce() + Send>)>>;

#[cfg(test)]
static CROCHET_AVANT_BALAYAGE: Crochet = parking_lot::Mutex::new(Vec::new());

#[cfg(test)]
static CROCHET_AVANT_PUBLICATION: Crochet = parking_lot::Mutex::new(Vec::new());

/// Entre le retrait de l'index et le retrait de son couple, dans `retirer`.
#[cfg(test)]
static CROCHET_RETIRER: Crochet = parking_lot::Mutex::new(Vec::new());

/// Injection d'échec du retrait DURABLE d'une déclaration, pour une clé.
#[cfg(test)]
static ECHEC_RETRAIT_DECLARATION: parking_lot::Mutex<Option<String>> =
    parking_lot::Mutex::new(None);

#[cfg(test)]
fn declencher(crochet: &Crochet, cle: &str) {
    let pris = {
        let mut poses = crochet.lock();
        poses
            .iter()
            .position(|(c, _)| c == cle)
            .map(|i| poses.swap_remove(i))
    };
    if let Some((_, f)) = pris {
        f();
    }
}

/// Le couple `:label(propriété)` porte-t-il une DÉCLARATION spatiale durable ?
///
/// C'est la source de vérité de l'existence d'un index : la réouverture rebâtit
/// depuis elle, et un identifiant `label:propriété` n'est résolu que si elle
/// existe. Un NOM est facultatif : `ObrainDB::create_spatial_index` déclare
/// sans nommer, et l'index qu'il crée doit rester interrogeable (avant le
/// 22/11, les résolveurs ne regardaient que les index nommés, et un index créé
/// par l'API Rust n'était atteignable ni par `spatial_search` ni par le
/// planificateur, qui se repliait en silence sur le balayage).
pub(crate) fn declaration_spatiale(
    sub: Option<&obrain_substrate::SubstrateStore>,
    label: &str,
    propriete: &str,
) -> bool {
    sub.is_some_and(|s| {
        s.declarations_index()
            .iter()
            .any(|d| d.genre == "spatial" && d.label == label && d.propriete == propriete)
    })
}

/// Retire un index spatial : la DÉCLARATION DURABLE d'abord, la mémoire
/// ensuite (revue de #282, 21/11 soir).
///
/// AVANT : la mémoire partait d'abord, et un échec du retrait durable n'était
/// que journalisé, avec un succès annoncé — l'index disparaissait de la
/// session et revenait à la réouverture. Maintenant un échec durable est une
/// ERREUR, et rien n'a changé : ni la mémoire, ni le catalogue. Le retrait
/// mémoire, lui, ne peut pas échouer.
///
/// Un index déclaré mais non chargé (base rouverte) se retire aussi ; un
/// couple ni déclaré ni chargé rend `Ok(false)`.
pub(crate) fn supprimer_index(
    registre: &RegistreSpatial,
    sub: Option<&obrain_substrate::SubstrateStore>,
    label: &str,
    propriete: &str,
) -> Result<bool> {
    let cle = crate::database::cle_index::cle_index(label, propriete);
    let declare = declaration_spatiale(sub, label, propriete);
    let charge = registre.get(&cle).is_some();
    if !declare && !charge {
        return Ok(false);
    }
    if let Some(sub) = sub
        && declare
    {
        #[cfg(test)]
        if ECHEC_RETRAIT_DECLARATION.lock().as_deref() == Some(cle.as_str()) {
            return Err(Error::Internal(format!(
                "DROP INDEX :{label}({propriete}) : la déclaration durable n'a pas pu être \
                 retirée (échec injecté) — rien n'a été modifié"
            )));
        }
        sub.retirer_declaration_index("spatial", label, propriete)
            .map_err(|e| {
                Error::Internal(format!(
                    "DROP INDEX :{label}({propriete}) : la déclaration durable n'a pas pu être \
                     retirée ({e}) — rien n'a été modifié"
                ))
            })?;
    }
    registre.retirer(&cle);
    Ok(true)
}

/// La poignée elle-même : les `Arc` de la base, sans la base.
pub(crate) struct PoigneeIndexSpatiaux {
    substrate_store: Option<Arc<obrain_substrate::SubstrateStore>>,
    store: Arc<dyn obrain_core::graph::GraphStoreMut>,
    spatiaux: Arc<RegistreSpatial>,
}

impl PoigneeIndexSpatiaux {
    pub(crate) fn nouvelle(
        substrate_store: Option<Arc<obrain_substrate::SubstrateStore>>,
        store: Arc<dyn obrain_core::graph::GraphStoreMut>,
        spatiaux: Arc<RegistreSpatial>,
    ) -> Self {
        Self {
            substrate_store,
            store,
            spatiaux,
        }
    }

    /// Voir [`obrain_substrate::SubstrateStore::informer_les_index`].
    fn informer(&self) {
        if let Some(store) = &self.substrate_store {
            store.informer_les_index();
        }
    }

    /// L'index d'un nom, chargé ou reconstruit À LA DEMANDE.
    fn index(&self, nom_ou_ident: &str) -> Result<Arc<RwLock<SpatialIndex>>> {
        self.informer();
        let (label, propriete) = self.resoudre(nom_ou_ident)?;
        let cle = crate::database::cle_index::cle_index(&label, &propriete);
        if let Some(idx) = self.spatiaux.get(&cle) {
            return Ok(idx);
        }
        Ok(self
            .spatiaux
            .construire_sous_verrou(&cle, || construire_index(&*self.store, &label, &propriete)))
    }
}

fn en_noeuds(trouves: Vec<(u32, f64)>) -> Vec<(NodeId, f64)> {
    (trouves.into_iter())
        .map(|(id, d)| (NodeId(u64::from(id)), d))
        .collect()
}

/// La distance de `(lon, lat)` au point que `vue` lit sur ce nœud, s'il y porte le label.
fn distance_pour(
    vue: &dyn GraphStore,
    id: NodeId,
    (label, propriete): (&str, &str),
    (lon, lat): (f64, f64),
) -> Option<f64> {
    let valeur = super::recherche_validee::valeur(vue, id, label, propriete)?;
    let (x, y) = obrain_core::index::geo::point_lon_lat(&valeur)?;
    let distance = obrain_core::index::geo::haversine_m(lon, lat, x, y);
    distance.is_finite().then_some(distance)
}

impl IndexSpatiaux for PoigneeIndexSpatiaux {
    fn creer(&self, nom: &str, label: &str, propriete: &str) -> Result<usize> {
        if let Some((l, p)) = self
            .noms()
            .into_iter()
            .find(|(n, _, _)| n == nom)
            .map(|(_, l, p)| (l, p))
            && !(l == label && p == propriete)
        {
            return Err(Error::Internal(format!(
                "CREATE INDEX '{nom}' : ce nom désigne déjà l'index spatial :{l}({p})"
            )));
        }
        // Refuser AVANT de poser quoi que ce soit en mémoire : un refus qui
        // laisse un index chargé n'est pas un refus.
        let Some(ref sub) = self.substrate_store else {
            return Err(Error::Internal(
                "CREATE INDEX ... SPATIAL : un index n'existe que sur une base substrat \
                 (une base externe n'a pas de catalogue durable)."
                    .to_string(),
            ));
        };
        self.informer();
        let idx = self.spatiaux.rebatir_sous_verrou(
            &crate::database::cle_index::cle_index(label, propriete),
            || construire_index(&*self.store, label, propriete),
        );
        let n = idx.read().len();
        // Déclaration DURABLE, puis NOM : l'ordre compte — `nommer_index` refuse
        // un nom sur une déclaration absente, et c'est ce qu'on veut (un nom ne
        // désigne jamais un index qui n'existe pas).
        sub.declarer_index(obrain_substrate::DeclarationIndex {
            genre: "spatial".to_string(),
            label: label.to_string(),
            propriete: propriete.to_string(),
            dimension: Some(2),
            metrique: Some("haversine".to_string()),
        })
        .map_err(|e| {
            Error::Internal(format!("CREATE INDEX '{nom}' : déclaration refusée : {e}"))
        })?;
        sub.nommer_index("spatial", label, propriete, nom)
            .map_err(|e| Error::Internal(format!("CREATE INDEX '{nom}' : nom refusé : {e}")))?;
        Ok(n)
    }

    fn supprimer(&self, nom_ou_ident: &str) -> Result<bool> {
        let (label, propriete) = self.resoudre(nom_ou_ident)?;
        supprimer_index(
            &self.spatiaux,
            self.substrate_store.as_deref(),
            &label,
            &propriete,
        )
    }

    fn rayon(
        &self,
        vue: &dyn GraphStore,
        nom_ou_ident: &str,
        lon: f64,
        lat: f64,
        rayon_m: f64,
    ) -> Result<Vec<(NodeId, f64)>> {
        let ((label, propriete), idx) = (self.resoudre(nom_ou_ident)?, self.index(nom_ou_ident)?);
        super::recherche_validee::les_premiers(
            vue,
            usize::MAX,
            |_| Ok(en_noeuds(idx.read().dans_rayon(lon, lat, rayon_m))),
            |id| distance_pour(vue, id, (&label, &propriete), (lon, lat)).filter(|d| *d <= rayon_m),
            f64::total_cmp,
        )
    }

    fn plus_proches(
        &self,
        vue: &dyn GraphStore,
        nom_ou_ident: &str,
        lon: f64,
        lat: f64,
        k: usize,
    ) -> Result<Vec<(NodeId, f64)>> {
        let ((label, propriete), idx) = (self.resoudre(nom_ou_ident)?, self.index(nom_ou_ident)?);
        super::recherche_validee::les_premiers(
            vue,
            k,
            |n| Ok(en_noeuds(idx.read().plus_proches(lon, lat, n))),
            |id| distance_pour(vue, id, (&label, &propriete), (lon, lat)),
            f64::total_cmp,
        )
    }

    fn non_points(&self, nom_ou_ident: &str) -> Result<usize> {
        Ok(self.index(nom_ou_ident)?.read().nombre_non_points())
    }

    fn noms(&self) -> Vec<(String, String, String)> {
        self.spatiaux.noms(self.substrate_store.as_deref())
    }

    fn resoudre(&self, nom_ou_ident: &str) -> Result<(String, String)> {
        if let Some((_, l, p)) = self.noms().into_iter().find(|(n, _, _)| n == nom_ou_ident) {
            return Ok((l, p));
        }
        // ── UN IDENTIFIANT N'EST ACCEPTÉ QUE S'IL EST DÉCLARÉ (2026-11-21) ──
        //
        // AVANT : tout `label:propriété` lisible était accepté, et `index()`
        // bâtissait alors un index en mémoire, silencieusement, au premier
        // appel. Le planificateur interroge par identifiant : un simple
        // `WHERE distance(n.pos, point(..)) <= r` sur une base SANS
        // `CREATE INDEX` bâtissait donc un index implicite (136 ms mesurés à
        // 10⁵ nœuds), non durable, invisible de `SHOW INDEXES`, et faussait
        // toute mesure « sans index » (30 µs au lieu de 28 ms). Un index
        // existe parce qu'un DDL l'a déclaré, jamais parce qu'une lecture
        // l'a frôlé. La construction paresseuse reste légitime pour UN cas :
        // un index déclaré mais pas encore chargé (réouverture).
        if let Some(paire) = couple_declare(self.substrate_store.as_deref(), nom_ou_ident) {
            return Ok(paire);
        }
        Err(Error::Internal(format!(
            "index spatial inconnu : '{nom_ou_ident}' — index déclarés : [{}]",
            self.noms()
                .into_iter()
                .map(|(n, l, p)| format!("{n} = :{l}({p})"))
                .collect::<Vec<_>>()
                .join(", ")
        )))
    }
}

/// ── L'OBSERVATEUR D'INDEX SPATIAUX ─────────────────────────────────────────
///
/// Installé sur le store à l'ouverture, comme celui du vectoriel, et pour la
/// même raison : le store prévient depuis ses points UNIQUES d'écriture, donc
/// TOUS les chemins — API Rust, GQL `SET`/`CREATE`/`MERGE` — entretiennent
/// l'index, sans crochet dans les opérateurs.
///
/// Il ne détient qu'un `Weak` du store : le store le détient déjà, et un `Arc`
/// ferait un cycle qui empêcherait la libération (la même leçon que
/// `ObservateurIndexVectoriel`).
///
/// Une ÉCRITURE QUI N'EST PLUS UN POINT retire le nœud de l'index. Sans cela,
/// il resterait à son ancienne position : il répondrait à une requête sur un
/// lieu où il n'est plus, ce qui est pire que de l'oublier.
pub(crate) struct ObservateurIndexSpatial {
    registre: Arc<RegistreSpatial>,
    store: std::sync::Weak<obrain_substrate::SubstrateStore>,
}

impl ObservateurIndexSpatial {
    /// Construit l'observateur (le store est pris en `Weak`).
    #[must_use]
    pub(crate) fn nouveau(
        registre: Arc<RegistreSpatial>,
        store: &Arc<obrain_substrate::SubstrateStore>,
    ) -> Self {
        Self {
            registre,
            store: Arc::downgrade(store),
        }
    }

    /// Les index concernés par la propriété `key` : `(label, index)`. Ne
    /// touche pas le verrou du registre si aucun couple suivi ne porte `key`.
    fn concernes_par_propriete(&self, key: &str) -> Vec<(String, Arc<RwLock<SpatialIndex>>)> {
        if !self.registre.suit_propriete(key) {
            return Vec::new();
        }
        (self.registre.tous_avec_cle().into_iter())
            .filter_map(|(cle, idx)| {
                let (label, propriete) = couple(&cle)?;
                (propriete == key).then_some((label, idx))
            })
            .collect()
    }

    /// Une propriété a changé (posée ou retirée) : resynchronise ses index.
    fn rafraichir(&self, id: obrain_common::types::NodeId, key: &str) {
        let concernes = self.concernes_par_propriete(key);
        if concernes.is_empty() {
            return;
        }
        let Some(store) = self.store.upgrade() else {
            return;
        };
        for (label, idx) in concernes {
            resynchroniser(&store, &idx, id, &label, key);
        }
    }

    /// Resynchronise `id` dans TOUS les index chargés (suppression,
    /// résurrection : tous les labels du nœud peuvent avoir changé).
    fn rafraichir_partout(&self, id: obrain_common::types::NodeId) {
        if !self.registre.suit_quelque_chose() {
            return;
        }
        let Some(store) = self.store.upgrade() else {
            return;
        };
        for (cle, idx) in self.registre.tous_avec_cle() {
            if let Some((label, propriete)) = couple(&cle) {
                resynchroniser(&store, &idx, id, &label, &propriete);
            }
        }
    }

    /// Un label a changé (ajouté ou retiré) : resynchronise ses index.
    fn rafraichir_label(&self, id: obrain_common::types::NodeId, label: &str) {
        if !self.registre.suit_label(label) {
            return;
        }
        let Some(store) = self.store.upgrade() else {
            return;
        };
        for (cle, idx) in self
            .registre
            .pour_label(&crate::database::cle_index::cle_index(label, ""))
        {
            if let Some((_, propriete)) = couple(&cle) {
                resynchroniser(&store, &idx, id, label, &propriete);
            }
        }
    }
}

/// Remet l'entrée de `id` dans un index au niveau de l'état FAISANT AUTORITÉ :
/// le nœud porte-t-il le label, et quelle valeur porte-t-il sur la propriété.
///
/// ── UNE NOTIFICATION EST UN SIGNAL, PAS UN ORDRE (revue de #282) ───────────
///
/// L'observateur obéissait au TYPE de l'événement : « label retiré » →
/// retirer, « label ajouté » → insérer. Les écritures de label ne tiennent
/// aucun verrou commun, leurs notifications peuvent donc arriver dans le
/// désordre : un retrait notifié APRÈS un ajout ultérieur effaçait un point
/// dont le label est présent ; l'inverse réinsérait un point sans label (vu
/// rouge, émulé). Chaque notification dit maintenant seulement « `id` a pu
/// changer » ; on relit l'état et on l'applique.
///
/// La relecture se fait SOUS le verrou d'écriture de l'index : les
/// appliquants sont sérialisés, et chacun lit l'état au moment où il
/// applique. Le dernier à appliquer lit donc un état postérieur à toutes les
/// écritures dont la notification l'a précédé, et toute écriture plus tardive
/// sera suivie de sa propre notification. À l'arrêt des écritures, l'index
/// est au niveau du store. Entre-temps, une requête peut lire un état en
/// retard d'une notification, comme pour tout index maintenu après écriture.
fn resynchroniser(
    store: &obrain_substrate::SubstrateStore,
    idx: &RwLock<SpatialIndex>,
    id: obrain_common::types::NodeId,
    label: &str,
    propriete: &str,
) {
    let mut garde = idx.write();
    if store.node_has_label(id, label).unwrap_or(false) {
        let valeur = store.get_node_property(id, &PropertyKey::new(propriete));
        appliquer_valeur(&mut garde, id.0 as u32, valeur.as_ref());
    } else {
        garde.retirer(id.0 as u32);
    }
}

impl obrain_substrate::StoreMutationObserver for ObservateurIndexSpatial {
    fn node_created(&self, _id: obrain_common::types::NodeId, _epoch: u64) {}

    fn edge_created(
        &self,
        _id: obrain_common::types::EdgeId,
        _src: obrain_common::types::NodeId,
        _dst: obrain_common::types::NodeId,
        _epoch: u64,
    ) {
    }

    fn node_property_set(&self, id: obrain_common::types::NodeId, key: &str) {
        self.rafraichir(id, key);
    }

    fn node_property_removed(&self, id: obrain_common::types::NodeId, key: &str) {
        self.rafraichir(id, key);
    }

    fn node_deleted(&self, id: obrain_common::types::NodeId) {
        self.rafraichir_partout(id);
    }

    /// Rollback d'une suppression : le nœud revient avec ses labels et ses
    /// propriétés (vu rouge avant : l'index ne le réapprenait jamais).
    fn node_revived(&self, id: obrain_common::types::NodeId) {
        self.rafraichir_partout(id);
    }

    /// `SET n:Lieu` sur un nœud qui porte déjà `pos` : il entre dans
    /// `:Lieu(pos)` avec la valeur qu'il porte.
    fn node_label_added(&self, id: obrain_common::types::NodeId, label: &str) {
        self.rafraichir_label(id, label);
    }

    /// `REMOVE n:Lieu` : le nœud sort des index de ce label — sauf si l'état
    /// relu dit qu'il le porte à nouveau.
    fn node_label_removed(&self, id: obrain_common::types::NodeId, label: &str) {
        self.rafraichir_label(id, label);
    }

    fn node_changed_by_peer(&self, id: obrain_common::types::NodeId, key: Option<&str>) {
        match key {
            Some(key) => self.rafraichir(id, key),
            None => self.rafraichir_partout(id),
        }
    }

    /// L'arbre se rebâtit d'un coup : point par point, tout passerait dans sa surcouche.
    fn any_node_changed_by_peer(&self) {
        let Some(store) = self.store.upgrade() else {
            return;
        };
        for (cle, _) in self.registre.tous_avec_cle() {
            if let Some((label, propriete)) = couple(&cle) {
                (self.registre)
                    .rebatir_sous_verrou(&cle, || construire_index(&*store, &label, &propriete));
            }
        }
    }
}

// ── PROCÉDURES `CALL` ──────────────────────────────────────────────────────
//
// Deux procédures, pas une : l'index sait faire deux choses, et les cacher
// derrière un argument optionnel obligerait l'appelant à se souvenir de l'ordre
// des paramètres pour dire laquelle. `YIELD node, distance` dans les deux cas —
// `distance` est en MÈTRES, jamais un score : un utilisateur peut la vérifier
// à la règle sur une carte.

/// `CALL obrain.spatial.nearest(index, lon, lat, k) YIELD node, distance`.
pub const NOM_NEAREST: &str = "obrain.spatial.nearest";

/// `CALL obrain.spatial.within(index, lon, lat, rayon_m) YIELD node, distance`.
pub const NOM_WITHIN: &str = "obrain.spatial.within";

/// Colonnes de sortie : `node` (un nœud) et `distance` (Float64, en mètres).
pub const COLONNES: [&str; 2] = ["node", "distance"];

/// Colonnes qui portent un NŒUD (et non un scalaire) : `YIELD node AS n
/// WHERE n.status = …` doit y lire des propriétés.
pub const COLONNES_NOEUD: [&str; 1] = ["node"];

/// Ce nom désigne-t-il une de nos procédures, avec ou sans le préfixe
/// `obrain.` ? Correspondance EXACTE, comme `db.index.vector.queryNodes`.
#[must_use]
pub fn est_procedure_spatiale(resolved_name: &str) -> bool {
    resolved_name == NOM_NEAREST
        || resolved_name == NOM_WITHIN
        || resolved_name == "spatial.nearest"
        || resolved_name == "spatial.within"
}

/// Exécute `CALL obrain.spatial.{nearest,within}(...)` si le nom matche.
///
/// `Ok(None)` si le nom n'est pas une des deux.
///
/// # Errors
///
/// Poignée absente, arguments mal formés ou en mauvais nombre, index inconnu
/// (erreur qui le nomme), ou point invalide.
pub fn try_execute_spatial_procedure(
    resolved_name: &str,
    arguments: &[LogicalExpression],
    poignee: Option<&Arc<dyn IndexSpatiaux>>,
    vue: &dyn GraphStore,
) -> Result<Option<obrain_adapters::plugins::AlgorithmResult>> {
    use obrain_adapters::plugins::AlgorithmResult;

    let fenetre = resolved_name.ends_with("within");
    let nom = if fenetre { NOM_WITHIN } else { NOM_NEAREST };
    if !est_procedure_spatiale(resolved_name) {
        return Ok(None);
    }
    let Some(poignee) = poignee else {
        return Err(Error::Internal(format!(
            "{nom} : aucune base attachée à cette session (poignée d'index spatiaux absente)"
        )));
    };
    if arguments.len() != 4 {
        return Err(Error::Internal(format!(
            "{nom} attend 4 arguments : (index_name, lon, lat, {}), reçu {}",
            if fenetre { "rayon_m" } else { "k" },
            arguments.len()
        )));
    }
    let valeurs = arguments
        .iter()
        .map(|a| constante(nom, a))
        .collect::<Result<Vec<Value>>>()?;
    let index = match &valeurs[0] {
        Value::String(s) => s.to_string(),
        autre => {
            return Err(Error::Internal(format!(
                "{nom} : argument 0 (index_name) doit être une chaîne, reçu {autre:?}"
            )));
        }
    };
    let lon = nombre(nom, &valeurs[1], "lon")?;
    let lat = nombre(nom, &valeurs[2], "lat")?;
    if !obrain_core::index::geo::latitude_valide(lat) {
        return Err(Error::Internal(format!(
            "{nom} : latitude {lat} hors de [-90, 90]"
        )));
    }
    let dernier = nombre(nom, &valeurs[3], if fenetre { "rayon_m" } else { "k" })?;

    let lignes = if fenetre {
        poignee.rayon(vue, &index, lon, lat, dernier)?
    } else {
        if dernier < 0.0 || dernier.fract() != 0.0 {
            return Err(Error::Internal(format!(
                "{nom} : k doit être un entier positif, reçu {dernier}"
            )));
        }
        poignee.plus_proches(vue, &index, lon, lat, dernier as usize)?
    };

    let mut result = AlgorithmResult::new(COLONNES.iter().map(|c| (*c).to_string()).collect());
    for (id, distance) in lignes {
        result.add_row(vec![Value::Int64(id.0 as i64), Value::Float64(distance)]);
    }
    Ok(Some(result))
}

/// Les lignes de `obrain.procedures()` pour les deux procédures.
#[must_use]
pub fn lignes_procedures() -> Vec<Vec<Value>> {
    vec![
        vec![
            Value::from(NOM_NEAREST),
            Value::from(
                "Spatial kNN: the k nearest nodes of a point in the named spatial index, by \
                 great-circle distance (metres, ascending)",
            ),
            Value::from("index_name (String), lon (Float64), lat (Float64), k (Int64)"),
            Value::from("node, distance"),
        ],
        vec![
            Value::from(NOM_WITHIN),
            Value::from(
                "Spatial window: every node within radius_m metres of a point in the named \
                 spatial index (great-circle distance, metres, ascending)",
            ),
            Value::from("index_name (String), lon (Float64), lat (Float64), rayon_m (Float64)"),
            Value::from("node, distance"),
        ],
    ]
}

/// Évalue un argument constant (les paramètres `$x` sont déjà substitués).
///
/// On n'appelle PAS `eval_constant_expression` du planificateur : il est gaté
/// sur une feature absente de cette compilation, et les arguments d'une
/// procédure spatiale sont des littéraux (nom, deux coordonnées, un nombre).
/// Un argument plus exotique rend une erreur qui dit quoi écrire, pas un
/// « fonction inconnue » à trois couches de distance.
fn constante(nom: &str, expr: &LogicalExpression) -> Result<Value> {
    match expr {
        LogicalExpression::Literal(v) => Ok(v.clone()),
        LogicalExpression::Unary {
            op: crate::query::plan::UnaryOp::Neg,
            operand,
        } => match constante(nom, operand)? {
            Value::Float64(f) => Ok(Value::Float64(-f)),
            Value::Int64(i) => Ok(Value::Int64(-i)),
            autre => Err(Error::Internal(format!(
                "{nom} : un moins unaire ne s'applique pas à {autre:?}"
            ))),
        },
        LogicalExpression::Parameter(p) => Err(Error::Internal(format!(
            "{nom} : paramètre ${p} non fourni"
        ))),
        autre => Err(Error::Internal(format!(
            "{nom} : les arguments doivent être des constantes littérales \
             (index_name, lon, lat, k|rayon_m), reçu {autre:?}"
        ))),
    }
}

/// Un argument numérique, avec un message qui nomme le paramètre fautif.
fn nombre(nom: &str, v: &Value, quel: &str) -> Result<f64> {
    obrain_core::index::geo::nombre_f64(v).ok_or_else(|| {
        Error::Internal(format!(
            "{nom} : argument « {quel} » doit être un nombre, reçu {v:?}"
        ))
    })
}

#[cfg(test)]
mod tests {
    //! La course « balayage, puis publication » (hypothèse de la revue de
    //! #282), rendue DÉTERMINISTE par `CROCHET_AVANT_PUBLICATION`.
    use super::*;
    use crate::ObrainDB;
    use obrain_substrate::StoreMutationObserver as _;

    fn point(lon: f64, lat: f64) -> Value {
        Value::List(vec![Value::Float64(lon), Value::Float64(lat)].into())
    }

    /// Scénario : le DDL a balayé (ancienne position), tient le verrou du
    /// registre, et n'a pas encore publié. Un écrivain déplace le nœud à cet
    /// instant. Sa notification doit ATTENDRE la publication, puis
    /// s'appliquer : l'index publié rend la NOUVELLE position. Sans le verrou,
    /// la notification ne trouvait aucun index et l'ancienne position restait
    /// (vu rouge sur la variante « construire hors verrou »).
    #[test]
    fn une_mutation_pendant_la_construction_nest_pas_perdue() {
        let db = Arc::new(ObrainDB::new_in_memory());
        let id = db.create_node_with_props(&["LieuCourse"], [("pos", point(2.0, 48.0))]);
        let (tx, rx) = std::sync::mpsc::channel::<std::thread::JoinHandle<()>>();
        {
            let db = Arc::clone(&db);
            CROCHET_AVANT_PUBLICATION.lock().push((
                "LieuCourse:pos".to_string(),
                Box::new(move || {
                    // L'écrivain : il écrit (le substrat n'est pas verrouillé),
                    // puis sa notification bloque sur le registre jusqu'à la
                    // publication. On ne le JOINT pas ici : ce serait
                    // l'interblocage que le verrou rend impossible à ignorer.
                    let ecrivain = {
                        let db = Arc::clone(&db);
                        std::thread::spawn(move || {
                            db.set_node_property(id, "pos", point(3.0, 49.0));
                        })
                    };
                    // Attendre que l'ÉCRITURE soit visible dans le store : dès
                    // lors, l'écrivain est au plus tard dans sa notification,
                    // et le balayage du DDL (déjà fait) a lu l'ancienne valeur.
                    let pk = PropertyKey::new("pos");
                    for _ in 0..1_000_000 {
                        let vivante = db
                            .data_store()
                            .get_node_property(id, &pk)
                            .as_ref()
                            .and_then(point_lon_lat);
                        if vivante == Some((3.0, 49.0)) {
                            break;
                        }
                        std::thread::yield_now();
                    }
                    tx.send(ecrivain).expect("canal");
                }),
            ));
        }
        db.execute("CREATE INDEX course_pos FOR (n:LieuCourse) ON (n.pos) USING SPATIAL")
            .expect("DDL");
        let ecrivain = rx.recv().expect("le crochet a tourné");
        ecrivain.join().expect("écrivain");
        // La vérité : le balayage (point en premier n'est pas routé).
        let scan = db
            .execute("MATCH (n:LieuCourse) WHERE distance(point(3.0, 49.0), n.pos) <= 1 RETURN n")
            .expect("balayage");
        let index = db
            .execute("MATCH (n:LieuCourse) WHERE distance(n.pos, point(3.0, 49.0)) <= 1 RETURN n")
            .expect("index");
        assert_eq!(scan.rows.len(), 1);
        assert_eq!(
            index.rows.len(),
            1,
            "la position écrite pendant la construction est perdue"
        );
        let ancienne = db
            .execute("MATCH (n:LieuCourse) WHERE distance(n.pos, point(2.0, 48.0)) <= 1 RETURN n")
            .expect("index");
        assert_eq!(
            ancienne.rows.len(),
            0,
            "l'ancienne position ne doit plus être servie"
        );
    }

    // ── Ordre des notifications (revue de #282, 21/11 soir) ────────────────
    //
    // Les écritures de label ne tiennent aucun verrou commun : leurs
    // notifications peuvent arriver dans un autre ordre que les écritures.
    // On ÉMULE une notification tardive en la rejouant après coup sur
    // l'observateur, l'état du store étant l'état faisant autorité. C'est une
    // émulation de l'entrelacement, pas une course réelle : la course réelle
    // exigerait une barrière DANS le substrat, entre écriture et notification.

    fn base_tardive(
        label_initial: &str,
        cle: &str,
    ) -> (
        ObrainDB,
        NodeId,
        Arc<obrain_substrate::SubstrateStore>,
        ObservateurIndexSpatial,
    ) {
        let db = ObrainDB::new_in_memory();
        let id = db.create_node_with_props(&[label_initial], [("pos", point(2.0, 48.0))]);
        let (label, _) = cle.split_once(':').expect("clé");
        db.execute(&format!(
            "CREATE INDEX idx_{} FOR (n:{label}) ON (n.pos) USING SPATIAL",
            label.to_lowercase()
        ))
        .expect("DDL");
        let sub = db.substrate_store.clone().expect("substrat");
        let obs = ObservateurIndexSpatial::nouveau(Arc::clone(&db.substrate_spatial_indexes), &sub);
        (db, id, sub, obs)
    }

    fn servis(db: &ObrainDB, label: &str) -> usize {
        db.spatial_search(&format!("idx_{}", label.to_lowercase()), 2.0, 48.0, 1.0)
            .expect("index")
            .len()
    }

    fn a_le_label(sub: &obrain_substrate::SubstrateStore, id: NodeId, label: &str) -> bool {
        use obrain_core::graph::GraphStore as _;
        sub.node_has_label(id, label).unwrap_or(false)
    }

    #[test]
    fn retrait_de_label_notifie_en_retard_ne_defait_pas_letat() {
        use obrain_core::graph::GraphStoreMut as _;
        let (db, id, sub, obs) = base_tardive("LieuT1", "LieuT1:pos");
        assert!(sub.remove_label(id, "LieuT1"));
        assert!(sub.add_label(id, "LieuT1"));
        obs.node_label_removed(id, "LieuT1"); // la notification du retrait, en retard
        assert!(
            a_le_label(&sub, id, "LieuT1"),
            "état faisant autorité : label présent"
        );
        assert_eq!(
            servis(&db, "LieuT1"),
            1,
            "le retrait tardif a effacé un point dont le label est présent"
        );
    }

    #[test]
    fn ajout_de_label_notifie_en_retard_ne_reinsere_pas_sans_label() {
        use obrain_core::graph::GraphStoreMut as _;
        let (db, id, sub, obs) = base_tardive("AutreT2", "LieuT2:pos");
        assert!(sub.add_label(id, "LieuT2"));
        assert!(sub.remove_label(id, "LieuT2"));
        obs.node_label_added(id, "LieuT2"); // la notification de l'ajout, en retard
        assert!(
            !a_le_label(&sub, id, "LieuT2"),
            "état faisant autorité : label absent"
        );
        assert_eq!(
            servis(&db, "LieuT2"),
            0,
            "l'ajout tardif a réinséré un point sans label"
        );
    }

    #[test]
    fn suppression_notifiee_en_retard_ne_retire_pas_un_noeud_vivant() {
        let (db, id, sub, obs) = base_tardive("LieuT3", "LieuT3:pos");
        obs.node_deleted(id); // notification d'une suppression annulée depuis
        assert!(a_le_label(&sub, id, "LieuT3"));
        assert_eq!(
            servis(&db, "LieuT3"),
            1,
            "le nœud est vivant et porte son point"
        );
    }

    #[test]
    fn retrait_de_propriete_notifie_en_retard_ne_retire_pas_une_valeur_presente() {
        let (db, id, _sub, obs) = base_tardive("LieuT4", "LieuT4:pos");
        obs.node_property_removed(id, "pos");
        assert_eq!(servis(&db, "LieuT4"), 1, "la propriété est présente");
    }

    // ── Pas d'attente globale pendant une construction ─────────────────────

    /// Pendant qu'un DDL tient le registre (construction en pause par le
    /// crochet), une écriture d'une propriété SANS RAPPORT avec l'index doit
    /// aboutir. Sinon, toute la base attend la construction (648 ms à 10⁶
    /// points), chaque écrivain tenant son verrou de nœud.
    #[test]
    fn une_ecriture_sans_rapport_nattend_pas_la_construction() {
        let db = Arc::new(ObrainDB::new_in_memory());
        db.create_node_with_props(&["LieuAttente"], [("pos", point(2.0, 48.0))]);
        let y = db.create_node_with_props(&["Autre"], [("nom", Value::from("a"))]);
        let resultat: Arc<parking_lot::Mutex<Option<bool>>> =
            Arc::new(parking_lot::Mutex::new(None));
        {
            let db = Arc::clone(&db);
            let resultat = Arc::clone(&resultat);
            CROCHET_AVANT_PUBLICATION.lock().push((
                "LieuAttente:pos".to_string(),
                Box::new(move || {
                    let (tx, rx) = std::sync::mpsc::channel::<()>();
                    let db2 = Arc::clone(&db);
                    std::thread::spawn(move || {
                        db2.set_node_property(y, "nom", Value::from("b"));
                        let _ = tx.send(());
                    });
                    let fini = rx.recv_timeout(std::time::Duration::from_secs(5)).is_ok();
                    *resultat.lock() = Some(fini);
                }),
            ));
        }
        db.execute("CREATE INDEX attente_pos FOR (n:LieuAttente) ON (n.pos) USING SPATIAL")
            .expect("DDL");
        assert_eq!(
            *resultat.lock(),
            Some(true),
            "une écriture sans rapport avec l'index a attendu la construction"
        );
    }

    // ── DROP : la déclaration durable d'abord ──────────────────────────────

    #[test]
    fn drop_dont_le_retrait_durable_echoue_est_une_erreur_et_ne_change_rien() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let chemin = tmp.path().join("base");
        let q = "MATCH (n:LieuEchec) WHERE distance(n.pos, point(2.0, 48.0)) <= 1 RETURN n";
        {
            let db = ObrainDB::open(&chemin).expect("ouverture");
            db.create_node_with_props(&["LieuEchec"], [("pos", point(2.0, 48.0))]);
            db.execute("CREATE INDEX echec_pos FOR (n:LieuEchec) ON (n.pos) USING SPATIAL")
                .expect("DDL");
            *ECHEC_RETRAIT_DECLARATION.lock() = Some("LieuEchec:pos".to_string());
            for ddl in ["DROP INDEX echec_pos", "DROP INDEX IF EXISTS echec_pos"] {
                let e = db
                    .execute(ddl)
                    .expect_err("le retrait durable a échoué : pas de succès");
                assert!(
                    format!("{e:?}").contains("rien n'a été modifié"),
                    "{ddl} : {e:?}"
                );
            }
            let e = db
                .drop_spatial_index("LieuEchec", "pos")
                .expect_err("même règle pour l'API Rust");
            assert!(format!("{e:?}").contains("déclaration durable"), "{e:?}");
            *ECHEC_RETRAIT_DECLARATION.lock() = None;
            // Rien n'a changé : nom, index chargé, couple suivi, route.
            assert_eq!(db.spatial_index_names().len(), 1);
            assert!(db.substrate_spatial_indexes.get("LieuEchec:pos").is_some());
            assert!(db.substrate_spatial_indexes.suit_propriete("pos"));
            assert_eq!(db.execute(q).expect("requête").rows.len(), 1);
        }
        let db = ObrainDB::open(&chemin).expect("réouverture");
        assert_eq!(
            db.spatial_index_names().len(),
            1,
            "après un DROP en échec, la déclaration est toujours là — et c'est cohérent"
        );
        // Sans injection, le même DROP passe, et vaut à la réouverture.
        db.execute("DROP INDEX echec_pos").expect("DROP");
        drop(db);
        let db = ObrainDB::open(&chemin).expect("seconde réouverture");
        assert_eq!(db.spatial_index_names(), Vec::new());
    }

    // ── Non-interblocage, borné ────────────────────────────────────────────

    /// Ce que le scénario a observé : chaque fil a-t-il fini dans le délai ?
    struct Issue {
        sans_rapport_pendant_la_pause: Option<bool>,
        concernes_apres: Vec<(&'static str, bool)>,
    }

    /// Pendant qu'une construction tient le verrou du registre, en pause
    /// AVANT son balayage :
    /// - un écrivain scalaire déplace `x` ; on attend que sa valeur soit dans
    ///   le store : il est alors dans sa notification, en tenant `V(x)` —
    ///   et le balayage qui suit doit LIRE `x` ;
    /// - un écrivain blob (> 256 octets, `BLOB_COLUMN_THRESHOLD_BYTES`) écrit
    ///   une valeur non point sur `w` (chemin blob : `V(w)` tenu) ;
    /// - un ajout de label met `y` dans le label indexé ;
    /// - une écriture SANS RAPPORT sur `y` doit finir PENDANT la pause.
    ///
    /// Puis la construction reprend. Tout fil doit finir dans un délai borné
    /// (10 s) : un interblocage fait échouer le test au lieu de le pendre.
    fn construction_sous_ecritures(
        db: &Arc<ObrainDB>,
        cle: &str,
        noeud_x: NodeId,
        noeud_w: NodeId,
        noeud_y: NodeId,
        declencher_construction: impl FnOnce(),
    ) -> Issue {
        let (label, _) = cle.split_once(':').expect("clé");
        let label = label.to_string();
        let issue = Arc::new(parking_lot::Mutex::new(None::<bool>));
        let fils: Arc<parking_lot::Mutex<Vec<(&'static str, std::sync::mpsc::Receiver<()>)>>> =
            Arc::new(parking_lot::Mutex::new(Vec::new()));
        {
            let db = Arc::clone(db);
            let issue = Arc::clone(&issue);
            let fils = Arc::clone(&fils);
            CROCHET_AVANT_BALAYAGE.lock().push((
                cle.to_string(),
                Box::new(move || {
                    let lancer = |nom: &'static str, f: Box<dyn FnOnce() + Send>| {
                        let (tx, rx) = std::sync::mpsc::channel::<()>();
                        std::thread::spawn(move || {
                            f();
                            let _ = tx.send(());
                        });
                        fils.lock().push((nom, rx));
                    };
                    let d = Arc::clone(&db);
                    lancer(
                        "scalaire",
                        Box::new(move || d.set_node_property(noeud_x, "pos", point(3.0, 49.0))),
                    );
                    let pk = PropertyKey::new("pos");
                    let mut vu = false;
                    for _ in 0..500 {
                        if db
                            .data_store()
                            .get_node_property(noeud_x, &pk)
                            .as_ref()
                            .and_then(point_lon_lat)
                            == Some((3.0, 49.0))
                        {
                            vu = true;
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    assert!(vu, "l'écriture scalaire n'est pas arrivée dans le store");
                    let d = Arc::clone(&db);
                    lancer(
                        "blob",
                        Box::new(move || {
                            d.set_node_property(noeud_w, "pos", Value::from("x".repeat(300)));
                        }),
                    );
                    let sub = db.substrate_store.clone().expect("substrat");
                    let l = label.clone();
                    lancer(
                        "label",
                        Box::new(move || {
                            use obrain_core::graph::GraphStoreMut as _;
                            sub.add_label(noeud_y, &l);
                        }),
                    );
                    let (tx, rx) = std::sync::mpsc::channel::<()>();
                    let d = Arc::clone(&db);
                    std::thread::spawn(move || {
                        d.set_node_property(noeud_y, "nom", Value::from("b"));
                        let _ = tx.send(());
                    });
                    *issue.lock() =
                        Some(rx.recv_timeout(std::time::Duration::from_secs(5)).is_ok());
                }),
            ));
        }
        declencher_construction();
        let concernes_apres = fils
            .lock()
            .drain(..)
            .map(|(nom, rx)| {
                (
                    nom,
                    rx.recv_timeout(std::time::Duration::from_secs(10)).is_ok(),
                )
            })
            .collect();
        let sans_rapport = *issue.lock();
        Issue {
            sans_rapport_pendant_la_pause: sans_rapport,
            concernes_apres,
        }
    }

    fn verifier(issue: &Issue, db: &ObrainDB, nom_index: &str, cle: &str, x: NodeId) {
        assert_eq!(
            issue.sans_rapport_pendant_la_pause,
            Some(true),
            "une écriture sans rapport a attendu la construction"
        );
        assert_eq!(
            issue.concernes_apres.len(),
            3,
            "les trois écrivains concernés ont été lancés"
        );
        for (nom, fini) in &issue.concernes_apres {
            assert!(
                *fini,
                "l'écrivain « {nom} » n'a pas fini en 10 s : interblocage ?"
            );
        }
        // État final au niveau du store : x déplacé, w non point.
        let r = db.spatial_search(nom_index, 3.0, 49.0, 1.0).expect("index");
        assert_eq!(r.iter().map(|(id, _)| *id).collect::<Vec<_>>(), vec![x]);
        let idx = db.substrate_spatial_indexes.get(cle).expect("index chargé");
        assert_eq!(
            idx.read().nombre_non_points(),
            1,
            "le blob non point est compté"
        );
        assert_eq!(idx.read().anomalies(), 0);
    }

    fn noeuds(db: &ObrainDB, label: &str) -> (NodeId, NodeId, NodeId) {
        let x = db.create_node_with_props(&[label], [("pos", point(2.0, 48.0))]);
        let w = db.create_node_with_props(&[label], [("pos", point(2.5, 48.5))]);
        let y = db.create_node_with_props(&["Autre"], [("nom", Value::from("a"))]);
        (x, w, y)
    }

    #[test]
    fn aucun_interblocage_pendant_une_construction_par_ddl() {
        let db = Arc::new(ObrainDB::new_in_memory());
        let (x, w, y) = noeuds(&db, "LieuV1");
        let d = Arc::clone(&db);
        let issue = construction_sous_ecritures(&db, "LieuV1:pos", x, w, y, move || {
            d.execute("CREATE INDEX v1_pos FOR (n:LieuV1) ON (n.pos) USING SPATIAL")
                .expect("DDL");
        });
        verifier(&issue, &db, "v1_pos", "LieuV1:pos", x);
    }

    #[test]
    fn aucun_interblocage_pendant_une_reconstruction() {
        let db = Arc::new(ObrainDB::new_in_memory());
        let (x, w, y) = noeuds(&db, "LieuV2");
        db.execute("CREATE INDEX v2_pos FOR (n:LieuV2) ON (n.pos) USING SPATIAL")
            .expect("DDL");
        let d = Arc::clone(&db);
        let issue = construction_sous_ecritures(&db, "LieuV2:pos", x, w, y, move || {
            d.rebuild_spatial_index("LieuV2", "pos").expect("rebuild");
        });
        verifier(&issue, &db, "v2_pos", "LieuV2:pos", x);
    }

    #[test]
    fn aucun_interblocage_pendant_une_construction_paresseuse_apres_reouverture() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let chemin = tmp.path().join("base");
        let (x, w, y) = {
            let db = ObrainDB::open(&chemin).expect("ouverture");
            let n = noeuds(&db, "LieuV3");
            db.execute("CREATE INDEX v3_pos FOR (n:LieuV3) ON (n.pos) USING SPATIAL")
                .expect("DDL");
            n
        };
        let db = Arc::new(ObrainDB::open(&chemin).expect("réouverture"));
        assert!(
            db.substrate_spatial_indexes.get("LieuV3:pos").is_none(),
            "non chargé"
        );
        let d = Arc::clone(&db);
        let issue = construction_sous_ecritures(&db, "LieuV3:pos", x, w, y, move || {
            d.spatial_search("v3_pos", 2.0, 48.0, 1.0)
                .expect("construction paresseuse");
        });
        verifier(&issue, &db, "v3_pos", "LieuV3:pos", x);
    }

    // ── Invariant index ⇔ couple suivi (revue de #282, 21/11 nuit) ─────────

    /// DROP concurrent d'une reconstruction. Le crochet arrête `retirer` ENTRE
    /// le retrait de l'index et celui du couple ; la reconstruction est lancée
    /// à cet instant. Si elle peut publier pendant la pause, le retrait qui
    /// suit efface le couple d'un index pourtant chargé : les écritures
    /// suivantes ne le notifient plus.
    #[test]
    fn drop_concurrent_dune_reconstruction_garde_lindex_suivi() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let db = Arc::new(ObrainDB::new_in_memory());
        let id = db.create_node_with_props(&["LieuCourseDrop"], [("pos", point(2.0, 48.0))]);
        db.execute("CREATE INDEX cd_pos FOR (n:LieuCourseDrop) ON (n.pos) USING SPATIAL")
            .expect("DDL");
        let reconstruction_finie = Arc::new(AtomicBool::new(false));
        let finie_dans_la_pause = Arc::new(AtomicBool::new(false));
        {
            let db = Arc::clone(&db);
            let finie = Arc::clone(&reconstruction_finie);
            let dans_la_pause = Arc::clone(&finie_dans_la_pause);
            CROCHET_RETIRER.lock().push((
                "LieuCourseDrop:pos".to_string(),
                Box::new(move || {
                    let db2 = Arc::clone(&db);
                    let finie2 = Arc::clone(&finie);
                    std::thread::spawn(move || {
                        db2.rebuild_spatial_index("LieuCourseDrop", "pos")
                            .expect("rebuild");
                        finie2.store(true, Ordering::SeqCst);
                    });
                    // Pause bornée : le constructeur publie-t-il pendant que
                    // `retirer` est entre ses deux retraits ?
                    for _ in 0..30 {
                        if finie.load(Ordering::SeqCst) {
                            dans_la_pause.store(true, Ordering::SeqCst);
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                }),
            ));
        }
        db.substrate_spatial_indexes.retirer("LieuCourseDrop:pos");
        for _ in 0..1000 {
            if reconstruction_finie.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            reconstruction_finie.load(Ordering::SeqCst),
            "la reconstruction n'a pas fini en 10 s"
        );
        assert!(
            db.substrate_spatial_indexes
                .get("LieuCourseDrop:pos")
                .is_some(),
            "l'index a été publié"
        );
        assert_eq!(
            db.substrate_spatial_indexes.incoherences(),
            Vec::<String>::new()
        );
        assert!(
            db.substrate_spatial_indexes.suit_propriete("pos"),
            "l'index chargé n'est plus suivi : les écritures ne le notifieront plus"
        );
        db.set_node_property(id, "pos", point(3.0, 49.0));
        let rendus = db
            .spatial_search("LieuCourseDrop:pos", 3.0, 49.0, 1.0)
            .expect("index");
        assert_eq!(
            rendus.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
            vec![id],
            "l'écriture faite après la course n'est pas arrivée dans l'index"
        );
        assert!(
            !finie_dans_la_pause.load(Ordering::SeqCst),
            "la reconstruction a publié PENDANT que `retirer` était entre ses deux retraits"
        );
    }

    /// Une construction qui échoue ne laisse pas de couple orphelin.
    #[test]
    fn construction_en_echec_ne_laisse_pas_de_couple_orphelin() {
        let registre = RegistreSpatial::nouveau();
        let issue = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            registre.construire_sous_verrou("LieuEchecC:pos", || {
                panic!("échec de construction injecté")
            })
        }));
        assert!(issue.is_err());
        assert!(registre.get("LieuEchecC:pos").is_none());
        assert!(
            !registre.suit_propriete("pos"),
            "un couple suivi sans index reste : toute écriture de `pos` attendrait pour rien"
        );
        assert_eq!(registre.incoherences(), Vec::<String>::new());
        // Le registre reste utilisable (parking_lot n'empoisonne pas).
        let idx = registre.construire_sous_verrou("LieuEchecC:pos", || {
            SpatialIndex::build(vec![(1, 2.0, 48.0)])
        });
        assert_eq!(idx.read().len(), 1);
        assert!(registre.suit_propriete("pos"));
        assert_eq!(registre.incoherences(), Vec::<String>::new());
    }

    /// Une reconstruction qui échoue sur un index chargé le laisse chargé et suivi.
    #[test]
    fn reconstruction_en_echec_garde_lancien_index_suivi() {
        let registre = RegistreSpatial::nouveau();
        let ancien = registre.construire_sous_verrou("LieuEchecR:pos", || {
            SpatialIndex::build(vec![(1, 2.0, 48.0)])
        });
        let issue = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            registre.rebatir_sous_verrou("LieuEchecR:pos", || {
                panic!("échec de reconstruction injecté")
            })
        }));
        assert!(issue.is_err());
        let encore = registre
            .get("LieuEchecR:pos")
            .expect("l'ancien index reste");
        assert!(Arc::ptr_eq(&ancien, &encore));
        assert!(registre.suit_propriete("pos"));
        assert_eq!(registre.incoherences(), Vec::<String>::new());
    }

    /// Plusieurs constructeurs de la même clé : un seul construit ; tous
    /// reçoivent le même index.
    #[test]
    fn plusieurs_constructeurs_de_la_meme_cle_ne_construisent_quune_fois() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let registre = Arc::new(RegistreSpatial::nouveau());
        let constructions = Arc::new(AtomicUsize::new(0));
        let depart = Arc::new(std::sync::Barrier::new(8));
        let fils: Vec<_> = (0..8)
            .map(|_| {
                let (registre, constructions, depart) = (
                    Arc::clone(&registre),
                    Arc::clone(&constructions),
                    Arc::clone(&depart),
                );
                std::thread::spawn(move || {
                    depart.wait();
                    registre.construire_sous_verrou("LieuMulti:pos", || {
                        constructions.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        SpatialIndex::build(vec![(1, 2.0, 48.0)])
                    })
                })
            })
            .collect();
        let rendus: Vec<_> = fils
            .into_iter()
            .map(|f| f.join().expect("constructeur"))
            .collect();
        assert_eq!(
            constructions.load(Ordering::SeqCst),
            1,
            "un seul constructeur doit construire"
        );
        let publie = registre.get("LieuMulti:pos").expect("publié");
        assert!(rendus.iter().all(|r| Arc::ptr_eq(r, &publie)));
        assert_eq!(registre.incoherences(), Vec::<String>::new());
    }

    /// Entrelacement non déterministe, BORNÉ : reconstructeurs, DROP et
    /// écrivain en même temps, puis l'invariant et une notification. Ne PROUVE
    /// rien (il peut passer sur du code faux) ; il cherche.
    #[test]
    fn rafale_de_drop_reconstruction_et_ecritures_garde_linvariant() {
        let db = Arc::new(ObrainDB::new_in_memory());
        let id = db.create_node_with_props(&["LieuRafale"], [("pos", point(2.0, 48.0))]);
        db.execute("CREATE INDEX rafale_pos FOR (n:LieuRafale) ON (n.pos) USING SPATIAL")
            .expect("DDL");
        let (tx, rx) = std::sync::mpsc::channel::<&'static str>();
        let mut nombre = 0;
        for _ in 0..2 {
            let (db, tx) = (Arc::clone(&db), tx.clone());
            nombre += 1;
            std::thread::spawn(move || {
                for _ in 0..25 {
                    db.rebuild_spatial_index("LieuRafale", "pos")
                        .expect("rebuild");
                }
                let _ = tx.send("reconstructeur");
            });
        }
        for _ in 0..2 {
            let (db, tx) = (Arc::clone(&db), tx.clone());
            nombre += 1;
            std::thread::spawn(move || {
                for _ in 0..60 {
                    db.substrate_spatial_indexes.retirer("LieuRafale:pos");
                    std::thread::yield_now();
                }
                let _ = tx.send("drop");
            });
        }
        {
            let (db, tx) = (Arc::clone(&db), tx.clone());
            nombre += 1;
            std::thread::spawn(move || {
                for i in 0..200u32 {
                    db.set_node_property(id, "pos", point(2.0 + f64::from(i % 7) * 0.001, 48.0));
                }
                let _ = tx.send("écrivain");
            });
        }
        for _ in 0..nombre {
            rx.recv_timeout(std::time::Duration::from_secs(60))
                .expect("un fil n'a pas fini en 60 s : blocage ?");
        }
        let ecarts = db.substrate_spatial_indexes.incoherences();
        assert_eq!(
            ecarts,
            Vec::<String>::new(),
            "invariant index ⇔ couple suivi rompu"
        );
        // Quel que soit l'état final de la rafale, l'index doit suivre les écritures.
        db.rebuild_spatial_index("LieuRafale", "pos")
            .expect("rebuild final");
        db.set_node_property(id, "pos", point(3.0, 49.0));
        let rendus = db
            .spatial_search("LieuRafale:pos", 3.0, 49.0, 1.0)
            .expect("index");
        assert_eq!(
            rendus.len(),
            1,
            "l'écriture finale n'est pas arrivée dans l'index"
        );
    }
}
