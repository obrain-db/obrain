//! #181 — bords du lot packé, dans un binaire À PART (les variables
//! d'environnement sont globales au processus ; ici, un verrou les tient).
//!
//! 1. Le vidage INTERMÉDIAIRE des pages legacy (`BLOC_ECRITURE` = 64 Mo,
//!    `props_zone.rs:154`, seul consommateur : `poser_page_remplie`, l. 774)
//!    n'est atteint que par le constructeur SÉQUENTIEL. Le constructeur
//!    parallèle, chemin par défaut, écrit par `ecrire_blocs_en_lot`, sans
//!    seuil. `ingestion_props_en_lot.rs::le_vidage_par_blocs_des_pages_ne_perd_rien`
//!    ne le prouvait donc déjà pas en mode par défaut, avant #181 ; en mode
//!    packé, ses 20 000 nœuds vont désormais tous en carriers (≈ 11,7 Mo).
//!    La preuve est rendue explicite ici : mode packé DÉSACTIVÉ et lot
//!    SÉQUENTIEL forcés, 20 000 pages de 4 Kio (≈ 78 Mo > 64 Mo) comptées
//!    une à une dans la zone.
//! 2. Lot ENTIÈREMENT en carriers (aucune page), avec un DERNIER CARRIER
//!    PARTIEL : n = 10 (7 + 3) et n = 20 000 (2 857 × 7 + 1).
//! 3. Valeur COMPOSITE différée (liste courte, ni blob ni vecteur) sur une
//!    tête de SLOT posée par le lot : le chemin unitaire la chaîne sur cette
//!    tête — dans le slot s'il reste de la place, sinon dans une page legacy
//!    chaînée sur le slot.
//!
//! Oracles : égalité typée `(nœud, clé, valeur)` avant fermeture, après
//! réouverture en écriture (rejeu), après checkpoint et réouverture RO ;
//! histogramme EXACT des trames WAL par genre, relu après `flush` et avant
//! tout checkpoint (qui tronque le WAL).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

use obrain_common::types::{NodeId, PropertyKey, Value};
use obrain_core::graph::traits::GraphStore;
use obrain_substrate::SubstrateStore;
use obrain_substrate::unite::{UniteAddr, decode_unite};
use obrain_substrate::wal_io::WalReader;

const PAGE: usize = 4096;
const UNITE: usize = 512;
const MAGIC_NOEUD: u32 = 0xF507_5FA6;
const MAGIC_CARRIER: u32 = 0xC5A2_50C8;
/// `props_zone.rs:154` (`BLOC_ECRITURE`), privé : recopié ici. S'il change,
/// l'assertion de franchissement ci-dessous doit suivre.
const BLOC_ECRITURE: usize = 64 << 20;

static ENV: Mutex<()> = Mutex::new(());

fn poser_env(slots_512: &str, sequentiel: bool) {
    // SAFETY : appelé sous le verrou `ENV`, tenu par chaque test de ce
    // binaire pendant toute sa durée ; aucun fil ne lit ces variables hors
    // du verrou.
    unsafe {
        std::env::set_var("OBRAIN_PROPS_SLOTS_512", slots_512);
        std::env::set_var("OBRAIN_LOT_SEQUENTIEL", if sequentiel { "1" } else { "0" });
    }
}

type Jeu = Vec<Vec<(String, Value)>>;

/// Base neuve, nœuds 1..=n par `bulk_import_labels_edges`, propriétés par UN
/// appel `bulk_import_node_props`, vérification, `flush`, fermeture sans
/// checkpoint. Puis : WAL relu, réouverture en écriture vérifiée,
/// checkpoint, réouverture RO vérifiée. Rend l'histogramme WAL.
fn jouer(dir: &Path, jeu: &Jeu) -> BTreeMap<String, usize> {
    let n = jeu.len();
    {
        let s = SubstrateStore::create(dir).expect("création");
        let labels: Vec<&str> = (0..n).map(|_| "N").collect();
        s.bulk_import_labels_edges(&labels, &[])
            .expect("bulk_import_labels_edges");
        let paquet: Vec<Vec<(&str, Value)>> = jeu
            .iter()
            .map(|l| l.iter().map(|(k, v)| (k.as_str(), v.clone())).collect())
            .collect();
        s.bulk_import_node_props(1, &paquet)
            .expect("bulk_import_node_props");
        verifier(&s, jeu, "avant fermeture");
        s.flush().expect("flush");
    }
    let wal = trames_par_genre(dir);
    {
        let s = SubstrateStore::open(dir).expect("réouverture en écriture");
        verifier(&s, jeu, "après réouverture en écriture");
        s.checkpoint().expect("checkpoint");
    }
    let s = SubstrateStore::open_read_only(dir).expect("réouverture RO");
    verifier(&s, jeu, "après checkpoint et réouverture RO");
    wal
}

/// Égalité d'ENSEMBLES typés, nœud par nœud (lot), puis clé par clé
/// (scalaire). Le nœud `i` du jeu est `NodeId(i + 1)`.
fn verifier(s: &SubstrateStore, jeu: &Jeu, quand: &str) {
    let ids: Vec<NodeId> = (1..=jeu.len() as u64).map(NodeId).collect();
    let lots = s.get_nodes_properties_batch(&ids);
    assert_eq!(lots.len(), ids.len(), "{quand} : un lot par nœud");
    let mut ecarts = Vec::new();
    for (i, (id, lu)) in ids.iter().zip(lots.iter()).enumerate() {
        let attendu: BTreeMap<String, String> = jeu[i]
            .iter()
            .map(|(k, v)| (k.clone(), format!("{v:?}")))
            .collect();
        let relu: BTreeMap<String, String> = lu
            .iter()
            .map(|(k, v)| (k.as_str().to_string(), format!("{v:?}")))
            .collect();
        if attendu != relu {
            ecarts.push(format!("nœud {i} : attendu {attendu:?}, relu {relu:?}"));
        }
        for (k, v) in &jeu[i] {
            let scalaire = s.get_node_property(*id, &PropertyKey::new(k.as_str()));
            if scalaire.as_ref() != Some(v) {
                ecarts.push(format!("nœud {i} clé {k} : lecture scalaire {scalaire:?}"));
            }
        }
    }
    assert!(
        ecarts.is_empty(),
        "{quand} : {} écart(s), premiers : {:?}",
        ecarts.len(),
        &ecarts[..ecarts.len().min(3)]
    );
}

fn trames_par_genre(dir: &Path) -> BTreeMap<String, usize> {
    let mut h = BTreeMap::new();
    for (rec, _, _) in WalReader::open(dir.join("substrate.wal"))
        .expect("relire le WAL")
        .iter_from(0)
        .filter_map(Result::ok)
    {
        *h.entry(format!("{:?}", rec.payload.kind())).or_default() += 1;
    }
    h
}

fn u32_le(b: &[u8]) -> u32 {
    u32::from_le_bytes(b[..4].try_into().expect("4 octets"))
}

#[derive(Default)]
struct Zone {
    /// Propriétaire → (pages legacy, slots).
    par_proprietaire: BTreeMap<u32, (u32, u32)>,
    /// Pages legacy de nœud, toutes.
    pages_noeud: usize,
    /// Carriers, dans l'ordre des index : `nb_unites_utilisees` et nombre de
    /// slots portant le magic nœud.
    carriers: Vec<(u8, usize)>,
    /// Unités au-delà de `nb_unites_utilisees` qui ne sont pas à zéro.
    unites_hors_compte: usize,
    /// Pages sans magic sous la dernière page vivante (hors page 0).
    trous: Vec<usize>,
}

fn lire_zone(dir: &Path) -> Zone {
    let octets = std::fs::read(dir.join("substrate.props.v2")).expect("props.v2");
    let mut z = Zone::default();
    let (mut vides, mut derniere) = (Vec::new(), 0usize);
    for (idx, page) in octets.as_chunks::<PAGE>().0.iter().enumerate() {
        let magic = u32_le(page);
        if magic == 0 {
            if idx > 0 {
                vides.push(idx);
            }
            continue;
        }
        derniere = idx;
        if magic == MAGIC_NOEUD {
            z.pages_noeud += 1;
            z.par_proprietaire.entry(u32_le(&page[4..])).or_default().0 += 1;
        } else if magic == MAGIC_CARRIER {
            // `CarrierControl` : magic (4 o), puis `nb_unites_utilisees` (1 o).
            let nb = page[4];
            let mut slots = 0;
            for u in 1..8 {
                let unite = &page[u * UNITE..(u + 1) * UNITE];
                if u32_le(unite) == MAGIC_NOEUD {
                    slots += 1;
                    z.par_proprietaire.entry(u32_le(&unite[4..])).or_default().1 += 1;
                }
                if u >= usize::from(nb) && unite.iter().any(|b| *b != 0) {
                    z.unites_hors_compte += 1;
                }
            }
            z.carriers.push((nb, slots));
        }
    }
    z.trous = vides.into_iter().filter(|i| *i < derniere).collect();
    z
}

fn genre_de_tete(dir: &Path, n: usize) -> Vec<&'static str> {
    let s = SubstrateStore::open_read_only(dir).expect("réouverture RO");
    (1..=n as u32)
        .map(|slot| {
            let tete = s
                .writer()
                .read_node(slot)
                .ok()
                .flatten()
                .map(|r| r.first_prop_off.to_u64())
                .unwrap_or(0);
            match decode_unite(tete) {
                UniteAddr::Aucune => "aucune",
                UniteAddr::Legacy(_) => "page4K",
                UniteAddr::Slot { .. } => "slot512",
            }
        })
        .collect()
}

fn jeu_une_chaine(n: usize) -> Jeu {
    (0..n)
        .map(|i| {
            vec![(
                "qualified_name".into(),
                Value::String(format!("q{i}").into()),
            )]
        })
        .collect()
}

/// (1) La preuve du vidage intermédiaire des pages legacy, rendue explicite.
#[test]
fn le_vidage_intermediaire_des_pages_legacy_reste_prouve() {
    let _verrou = ENV.lock().unwrap_or_else(|e| e.into_inner());
    // `lot_par_projection()` (OBRAIN_LOT_MMAP=1) écrit par la projection et
    // contourne le tampon : la preuve n'aurait plus d'objet.
    assert_ne!(
        std::env::var("OBRAIN_LOT_MMAP").ok().as_deref(),
        Some("1"),
        "OBRAIN_LOT_MMAP=1 contourne le tampon de pages"
    );
    poser_env("0", true);
    let n = 20_000usize;
    assert!(
        n * PAGE > BLOC_ECRITURE,
        "le jeu doit dépasser un bloc d'écriture"
    );
    let d = tempfile::tempdir().expect("tempdir");
    let jeu = jeu_une_chaine(n);
    jouer(d.path(), &jeu);
    let z = lire_zone(d.path());
    // Une page par nœud, toutes écrites par le constructeur séquentiel, donc
    // par le tampon : n × 4 Kio > 64 Mo ⇒ au moins un vidage intermédiaire.
    assert_eq!(z.pages_noeud, n, "une page legacy par nœud");
    assert!(z.carriers.is_empty(), "mode 0 : aucun carrier");
    assert!(
        z.trous.is_empty(),
        "pages vides sous la frontière : {:?}",
        &z.trous[..z.trous.len().min(5)]
    );
    for slot in 1..=n as u32 {
        assert_eq!(
            z.par_proprietaire.get(&slot).copied(),
            Some((1, 0)),
            "nœud {slot} : une page, aucun slot"
        );
    }
}

/// (2) Lot entièrement en carriers, dernier carrier partiel ; WAL égal,
/// genre par genre, au même lot en mode désactivé.
#[test]
fn un_lot_entierement_en_carriers_finit_par_un_carrier_partiel() {
    let _verrou = ENV.lock().unwrap_or_else(|e| e.into_inner());
    for n in [10usize, 20_000] {
        let jeu = jeu_une_chaine(n);
        poser_env("0", false);
        let d0 = tempfile::tempdir().expect("tempdir");
        let wal0 = jouer(d0.path(), &jeu);
        poser_env("1", false);
        let d1 = tempfile::tempdir().expect("tempdir");
        let wal1 = jouer(d1.path(), &jeu);
        assert_eq!(
            wal1, wal0,
            "n = {n} : le lot packé émet exactement les trames du lot legacy"
        );

        let z = lire_zone(d1.path());
        assert_eq!(z.pages_noeud, 0, "n = {n} : aucune page legacy");
        assert_eq!(
            z.carriers.len(),
            n.div_ceil(7),
            "n = {n} : ceil(n/7) carriers"
        );
        let reste = n % 7;
        let (dernier, pleins) = z.carriers.split_last().expect("au moins un carrier");
        for (c, (nb, slots)) in pleins.iter().enumerate() {
            assert_eq!((*nb, *slots), (8, 7), "n = {n} : carrier {c} plein");
        }
        let attendu = if reste == 0 { 7 } else { reste };
        assert_eq!(
            *dernier,
            (attendu as u8 + 1, attendu),
            "n = {n} : dernier carrier, {attendu} slot(s) et nb_unites = {}",
            attendu + 1
        );
        assert_ne!(
            reste, 0,
            "n = {n} : le cas doit finir sur un carrier PARTIEL"
        );
        assert_eq!(z.unites_hors_compte, 0, "n = {n} : unités libres à zéro");
        assert!(
            z.trous.is_empty(),
            "n = {n} : pages vides sous la frontière"
        );
        let genres = genre_de_tete(d1.path(), n);
        assert!(
            genres.iter().all(|g| *g == "slot512"),
            "n = {n} : toutes les têtes sont des slots"
        );
        for slot in 1..=n as u32 {
            assert_eq!(
                z.par_proprietaire.get(&slot).copied(),
                Some((0, 1)),
                "n = {n} : nœud {slot}, un slot, aucune page"
            );
        }
    }
}

/// (3) Valeur composite différée sur une tête de slot posée par le lot.
///
/// Profil A (i pair) : 3 entrées en zone (84 o) + une liste courte → la
/// liste tient dans le slot, la tête ne change pas.
/// Profil B (i impair) : 17 entiers (476 o ≤ 488) + la même liste → le slot
/// déborde, le chemin unitaire alloue une page legacy chaînée sur le slot,
/// la tête devient cette page.
///
/// WAL, prédit depuis `store.rs` (≈ l. 14599 : `update_node_first_prop_off`
/// seulement si la tête change) : mêmes trames dans les deux modes, plus
/// EXACTEMENT une `NodePropHeadUpdate` par nœud B en mode packé.
#[test]
fn une_valeur_composite_differee_se_chaine_sur_la_tete_de_slot() {
    let _verrou = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let n = 70usize;
    let liste = |i: usize| {
        Value::List(vec![Value::Int64(i as i64), Value::Int64(-1), Value::Int64(7)].into())
    };
    let jeu: Jeu = (0..n)
        .map(|i| {
            let mut l: Vec<(String, Value)> = if i.is_multiple_of(2) {
                vec![
                    ("id".into(), Value::String(format!("a{i}").into())),
                    ("kind".into(), Value::String("note".into())),
                    ("rang".into(), Value::Int64(i as i64)),
                ]
            } else {
                (0..17)
                    .map(|k| (format!("n_{k:02}"), Value::Int64((i * 100 + k) as i64)))
                    .collect()
            };
            l.push(("liste".into(), liste(i)));
            l
        })
        .collect();
    let n_b = n / 2;

    poser_env("0", false);
    let d0 = tempfile::tempdir().expect("tempdir");
    let wal0 = jouer(d0.path(), &jeu);
    poser_env("1", false);
    let d1 = tempfile::tempdir().expect("tempdir");
    let wal1 = jouer(d1.path(), &jeu);

    let mut attendu = wal0.clone();
    *attendu.entry("NodePropHeadUpdate".into()).or_default() += n_b;
    assert_eq!(
        wal1, attendu,
        "mode 1 = mode 0 + une NodePropHeadUpdate par débordement (mode 0 : {wal0:?})"
    );

    let z0 = lire_zone(d0.path());
    let z1 = lire_zone(d1.path());
    let g0 = genre_de_tete(d0.path(), n);
    let g1 = genre_de_tete(d1.path(), n);
    for i in 0..n {
        let slot = i as u32 + 1;
        assert_eq!(
            (g0[i], z0.par_proprietaire.get(&slot).copied()),
            ("page4K", Some((1, 0))),
            "mode 0, nœud {i} : une page"
        );
        let attendu1 = if i.is_multiple_of(2) {
            ("slot512", Some((0, 1)))
        } else {
            ("page4K", Some((1, 1)))
        };
        assert_eq!(
            (g1[i], z1.par_proprietaire.get(&slot).copied()),
            attendu1,
            "mode 1, nœud {i} ({})",
            if i.is_multiple_of(2) {
                "A : dans le slot"
            } else {
                "B : page chaînée sur le slot"
            }
        );
    }
    assert!(
        z1.trous.is_empty(),
        "mode 1 : pages vides sous la frontière"
    );
}
