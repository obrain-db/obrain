//! Ce que partagent les index texte et vectoriels gardés sur disque : leur date, ce qui leur
//! manque quand on les reprend, et ce qu'on en fait à la fermeture.

use obrain_common::types::NodeId;
use obrain_core::graph::GraphStore as _;
use obrain_substrate::SubstrateStore;

/// L'état du store qu'un index contient : `(fin du journal, nœuds vivants)`. Pas la position
/// dans le fichier du WAL, qu'un checkpoint tronque : elle repasse par les mêmes valeurs, et un
/// index d'avant répondait à la place du bon (obrain#684).
pub(super) type Empreinte = (u64, u64);

pub(super) fn empreinte(store: &SubstrateStore) -> Empreinte {
    (store.fin_du_journal(), noeuds_vivants(store))
}

fn noeuds_vivants(store: &SubstrateStore) -> u64 {
    store.node_ids().len() as u64
}

/// L'empreinte à donner à ce qu'on va lire, les index tenus en mémoire mis à jour. `None` : ce
/// n'est pas à garder (voir [`SubstrateStore::dater_les_index`]).
pub(super) fn dater(store: &SubstrateStore) -> Option<Empreinte> {
    let date = store.dater_les_index()?;
    Some((date, noeuds_vivants(store)))
}

/// [`dater`], avant de bâtir un index sur `propriete`.
pub(super) fn dater_pour(store: &SubstrateStore, propriete: &str) -> Option<Empreinte> {
    if !store.avec_substrate(|s| s.is_memory()) {
        store.annoncer_les_ecritures_de(propriete);
    }
    dater(store)
}

/// Les nœuds à relire pour mettre à jour un index de `:label` gardé à l'empreinte `porte`.
/// `None` : il est à rebâtir, faute de les connaître ou parce qu'il y en a trop.
pub(super) fn ce_qui_manque(
    store: &SubstrateStore,
    label: &str,
    porte: Empreinte,
) -> Option<Vec<NodeId>> {
    let presente = empreinte(store);
    if porte == presente {
        return Some(Vec::new());
    }
    if porte.0 == presente.0 {
        return None; // ce n'est pas l'index de cette base
    }
    let noeuds = store.noeuds_ecrits_depuis(porte.0)?;
    // Un nœud relu coûte à peu près ce qu'il coûterait dans une construction.
    let documents = store.nodes_by_label(label).len();
    (noeuds.len() <= documents.max(1_000)).then_some(noeuds)
}

/// Un index gardé sur disque qui a changé en mémoire peut-il rester tel quel ? Oui si la
/// prochaine ouverture le complète pour presque rien : relire quelques nœuds coûte bien moins
/// que de réécrire tout l'index à chaque fermeture (300 à 400 ms pour 94 Mio).
///
/// Les deux états sont `(empreinte, révision)`. À la même révision, il est à redater.
pub(super) fn peu_de_choses(garde: (Empreinte, u64), present: (Empreinte, u64)) -> bool {
    const CHANGEMENTS: u64 = 1_000;
    const OCTETS_DU_WAL: u64 = 1 << 20;
    let changements = present.1.wrapping_sub(garde.1);
    let ecrits = present.0.0.wrapping_sub(garde.0.0);
    (1..=CHANGEMENTS).contains(&changements) && ecrits <= OCTETS_DU_WAL
}

/// Porte le WAL au disque avant d'y écrire un index daté de sa fin. Une coupure de courant en
/// jetterait sinon la queue, et d'autres écritures reprendraient sa numérotation sous un index
/// qui, lui, est resté.
pub(super) fn journal_sur_le_disque(store: &SubstrateStore) {
    if let Err(e) = store.writer().fsync_wal() {
        tracing::warn!(erreur = %e, "WAL non synchronisé avant d'écrire un index");
    }
}

impl super::ObrainDB {
    /// À la fermeture, APRÈS le flush : garde sur disque les index tenus en mémoire, à la date
    /// où la base s'arrête.
    ///
    /// L'empreinte bouge à chaque écriture, et pendant la fermeture elle-même : un fichier
    /// écrit plus tôt ne correspondrait plus à la réouverture, même si rien ne l'a concerné.
    /// L'index, lui, a tout suivi (obrain#731).
    pub(super) fn repersister_les_index(&self) {
        let Some(store) = &self.substrate_store else {
            return;
        };
        if self.config.path.is_none() || self.read_only {
            return;
        }
        #[cfg(feature = "text-index")]
        let textes = self.index_texte.ouverts();
        #[cfg(not(feature = "text-index"))]
        let textes: [(); 0] = [];
        #[cfg(feature = "vector-index")]
        let aucun_vecteur = self.substrate_vector_indexes.read().is_empty();
        #[cfg(not(feature = "vector-index"))]
        let aucun_vecteur = true;
        if textes.is_empty() && aucun_vecteur {
            return;
        }
        let Some(empreinte) = dater(store) else {
            tracing::info!("index non gardés à la fermeture : une transaction est encore ouverte");
            return;
        };
        journal_sur_le_disque(store);
        #[cfg(feature = "text-index")]
        for index in textes {
            index.garder(&self.index_texte, store, empreinte);
        }
        #[cfg(feature = "vector-index")]
        self.repersister_index_vectoriels(empreinte);
    }
}
