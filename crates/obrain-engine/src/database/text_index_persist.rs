//! ── L'INDEX TEXTE SURVIT AU PROCESSUS ───────────────────────────────────────
//!
//! Défaut mesuré le 2026-09-16 : `create_text_index` construisait l'index
//! inverti **en RAM par processus** (`substrate_text_indexes`), par un balayage
//! complet du label ; à chaque ouverture d'une base, il fallait donc le
//! reconstruire. Le prix était payé par CHAQUE lecteur (mesuré ~1,6 s sur les
//! bases runtime) — et payé pour redécouvrir ce qu'on avait déjà calculé. La
//! conséquence structurelle était pire que le coût : le BM25 était de fait
//! interdit dans un chemin chaud (une injection par tour ne peut pas se payer
//! 1,6 s de reconstruction).
//!
//! ── CE QUI EST PERSISTÉ, ET CE QUI DÉCIDE DE LA VALIDITÉ ───────────────────
//! Les PUBLICATIONS de l'index (`terme → (nœud, fréquence, longueur)`), dans un
//! fichier `substrate.textidx.<label>.<propriété>`, écrit atomiquement (tmp +
//! rename), comme les catalogues déclaratifs du substrat.
//!
//! Le fichier porte une **empreinte** : l'état du store qu'il décrit (fin du journal + nombre
//! de nœuds vivants). Toute écriture l'en éloigne, et un index périmé rendrait des résultats
//! FAUX : un document ajouté serait introuvable, un document supprimé resterait trouvable. Les
//! nœuds écrits depuis sont donc relus, un par un (`SubstrateStore::noeuds_ecrits_depuis`) ; si
//! on ne les connaît pas tous, l'index est refusé.
//!
//! Le fichier se lit à la première recherche, pas à l'ouverture : une session qui n'en fait pas
//! payait 400 ms pour 94 Mio.
//!
//! En mémoire, l'index suit toutes les écritures, celles d'un autre processus comprises. À la
//! fermeture il est à jour, et son fichier est redaté, laissé tel quel ou réécrit selon ce qui
//! a changé (obrain#731).
//!
//! Reconstruire reste toujours possible et correct (c'est le filet) : un fichier
//! absent, illisible, d'une autre version ou d'une autre empreinte fait
//! simplement reconstruire.

use std::io::{BufReader, BufWriter, Read, Seek, Write};
use std::path::PathBuf;

use obrain_core::index::text::{BM25Config, InvertedIndex, SimpleTokenizer};
use obrain_substrate::SubstrateStore;
use obrain_substrate::file::zone::{PREFIXE_INDEX_TEXTE, nom_d_index, retirer_ancien_index};

use super::index_gardes::{Empreinte, ce_qui_manque, journal_sur_le_disque, peu_de_choses};
use super::text_index_vivant::relire;

/// Signature du fichier — un format qui se reconnaît, et qui se refuse.
const MAGIC: &[u8; 8] = b"OBTIDX01";

/// Ce que porte le fichier d'un index.
#[derive(Clone, Copy)]
pub(super) struct FichierTexte {
    /// [`InvertedIndex::revision`] de ce qu'il contient.
    revision: u64,
    empreinte: Empreinte,
}

impl FichierTexte {
    /// Les 24 premiers octets du fichier.
    fn entete((fin, noeuds): Empreinte) -> [u8; 24] {
        let mut octets = [0; 24];
        octets[..8].copy_from_slice(MAGIC);
        octets[8..16].copy_from_slice(&fin.to_le_bytes());
        octets[16..].copy_from_slice(&noeuds.to_le_bytes());
        octets
    }
}

/// Le dossier d'une base sur disque.
fn dossier(store: &SubstrateStore) -> Option<PathBuf> {
    store.avec_substrate(|s| (!s.is_memory()).then(|| s.path().to_path_buf()))
}

/// Le chemin du fichier d'index texte d'un couple (label, propriété), un seul par couple.
fn chemin(store: &SubstrateStore, (label, propriete): (&str, &str)) -> Option<PathBuf> {
    Some(dossier(store)?.join(nom_d_index(PREFIXE_INDEX_TEXTE, label, propriete)))
}

/// Garde sur disque un index qui contient au moins ce que le store portait à `empreinte`.
///
/// `None` : rien n'est écrit. C'est la règle d'une base en mémoire ou en lecture seule, et un
/// échec est journalisé, jamais fatal : la reconstruction reste le filet.
pub(super) fn ecrire(
    store: &SubstrateStore,
    couple: (&str, &str),
    index: &InvertedIndex,
    empreinte: Empreinte,
) -> Option<FichierTexte> {
    let chemin = chemin(store, couple)?;
    if store.est_lecture_seule() {
        return None;
    }
    journal_sur_le_disque(store);
    let ecrire = |fichier: &mut std::fs::File| -> std::io::Result<()> {
        let mut w = BufWriter::new(fichier);
        w.write_all(&FichierTexte::entete(empreinte))?;
        // ── QUI A PRODUIT CET INDEX ? ────────────────────────────────────
        // Les termes stockés SONT la sortie d'un tokenizer : recharger ce
        // fichier avec un autre tokenizer (mots vides, longueur minimale,
        // stemmer, langue) rendrait un vocabulaire périmé SANS ERREUR. On
        // l'écrit donc, et on refuse au chargement ce qui ne correspond plus.
        let identite = index.identite();
        w.write_all(&(identite.len() as u32).to_le_bytes())?;
        w.write_all(identite.as_bytes())?;
        let postings = index.exporter_postings();
        w.write_all(&(postings.len() as u64).to_le_bytes())?;
        for (terme, pubs) in postings {
            w.write_all(&(terme.len() as u32).to_le_bytes())?;
            w.write_all(terme.as_bytes())?;
            w.write_all(&(pubs.len() as u32).to_le_bytes())?;
            for (id, tf, doc_len) in pubs {
                w.write_all(&id.to_le_bytes())?;
                w.write_all(&tf.to_le_bytes())?;
                w.write_all(&doc_len.to_le_bytes())?;
            }
        }
        w.flush()
    };
    let (label, propriete) = couple;
    if let Err(e) = obrain_substrate::publication::publier(&chemin, ecrire) {
        tracing::warn!(
            erreur = %e, label, propriete,
            "index texte NON persisté — il sera reconstruit à la prochaine ouverture"
        );
        return None;
    }
    if let Some(dossier) = chemin.parent() {
        retirer_ancien_index(dossier, PREFIXE_INDEX_TEXTE, label, propriete);
    }
    Some(FichierTexte {
        revision: index.revision(),
        empreinte,
    })
}

/// Lit l'index gardé d'un couple, et relit les nœuds écrits depuis lui.
///
/// `None` — « reconstruis » — si le fichier est absent, illisible, de signature inconnue, ou si
/// on ne sait pas ce qui lui manque. Aucun de ces cas n'est une erreur : ce sont les raisons
/// d'être du filet.
pub(super) fn charger(
    store: &SubstrateStore,
    couple: (&str, &str),
) -> Option<(InvertedIndex, FichierTexte)> {
    let mut r = BufReader::new(std::fs::File::open(chemin(store, couple)?).ok()?);
    let mut magic = [0u8; 8];
    r.read_exact(&mut magic).ok()?;
    if &magic != MAGIC {
        return None;
    }
    let porte = (lire_u64(&mut r)?, lire_u64(&mut r)?);
    let a_relire = ce_qui_manque(store, couple.0, porte)?;
    let identite_fichier = lire_chaine(&mut r)?;
    // L'identité attendue est celle que produirait le code ACTUEL : on la
    // demande à un index vide plutôt que de la recomposer ici (une seule
    // source de vérité, donc pas de dérive entre les deux).
    let identite_attendue = InvertedIndex::new(BM25Config::default()).identite();
    if identite_fichier != identite_attendue {
        // REFUS EXPLICITE : le fichier a été produit par un autre vocabulaire
        // (ou une autre config BM25). Le charger rendrait des réponses que le
        // code ne saurait plus expliquer.
        tracing::info!(
            fichier = %identite_fichier, attendu = %identite_attendue,
            "index texte IGNORÉ : produit par un autre tokenizer/config — reconstruction"
        );
        return None;
    }
    let mut postings = Vec::new();
    for _ in 0..lire_u64(&mut r)? {
        let terme = lire_chaine(&mut r)?;
        let combien = lire_u32(&mut r)?;
        let mut pubs = Vec::with_capacity(combien.min(1 << 20) as usize);
        for _ in 0..combien {
            pubs.push((lire_u64(&mut r)?, lire_u32(&mut r)?, lire_u32(&mut r)?));
        }
        postings.push((terme, pubs));
    }
    let tokenizer = Box::new(SimpleTokenizer::new());
    let mut index = InvertedIndex::depuis_postings(BM25Config::default(), tokenizer, postings);
    let fichier = FichierTexte {
        revision: index.revision(),
        empreinte: porte,
    };
    for noeud in a_relire {
        relire(store, &mut index, noeud, couple);
    }
    Some((index, fichier))
}

fn lire_u64(r: &mut impl Read) -> Option<u64> {
    let mut octets = [0; 8];
    r.read_exact(&mut octets).ok()?;
    Some(u64::from_le_bytes(octets))
}

fn lire_u32(r: &mut impl Read) -> Option<u32> {
    let mut octets = [0; 4];
    r.read_exact(&mut octets).ok()?;
    Some(u32::from_le_bytes(octets))
}

fn lire_chaine(r: &mut impl Read) -> Option<String> {
    let longueur = u64::from(lire_u32(r)?);
    let mut octets = Vec::new();
    r.by_ref().take(longueur).read_to_end(&mut octets).ok()?;
    (octets.len() as u64 == longueur).then_some(())?;
    String::from_utf8(octets).ok()
}

/// Met le fichier d'un index au niveau de la base, à l'empreinte `presente` : redaté si rien n'a
/// changé, laissé si presque rien n'a changé, réécrit sinon.
///
/// Réécrit à chaque fermeture, 94 Mio coûtaient 300 à 400 ms.
pub(super) fn garder(
    store: &SubstrateStore,
    couple: (&str, &str),
    index: &InvertedIndex,
    porte: Option<FichierTexte>,
    presente: Empreinte,
) -> Garde {
    let revision = index.revision();
    if let Some(porte) = porte {
        if peu_de_choses((porte.empreinte, porte.revision), (presente, revision)) {
            return Garde::Laisse;
        }
        if porte.revision == revision && redater(store, couple, porte.empreinte, presente) {
            return Garde::Redate(FichierTexte {
                revision,
                empreinte: presente,
            });
        }
    }
    ecrire(store, couple, index, presente).map_or(Garde::Laisse, Garde::Ecrit)
}

pub(super) enum Garde {
    Laisse,
    Redate(FichierTexte),
    Ecrit(FichierTexte),
}

/// `false` : le fichier ne porte pas l'empreinte `de`. Un autre processus a pu y mettre son
/// index.
fn redater(store: &SubstrateStore, couple: (&str, &str), de: Empreinte, a: Empreinte) -> bool {
    let redater = |chemin: PathBuf| -> std::io::Result<bool> {
        let mut fichier = (std::fs::OpenOptions::new().read(true).write(true)).open(chemin)?;
        let mut entete = [0; 24];
        fichier.read_exact(&mut entete)?;
        if entete != FichierTexte::entete(de) {
            return Ok(false);
        }
        fichier.rewind()?;
        fichier.write_all(&FichierTexte::entete(a))?;
        fichier.sync_all()?;
        Ok(true)
    };
    chemin(store, couple).is_some_and(|chemin| redater(chemin).unwrap_or(false))
}
