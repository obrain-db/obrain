//! #181 — le lot de nœuds construit des carriers packés EN LOT, sans WAL par
//! propriété, et laisse aux pages du lot ce qui ne tient pas dans un slot.
//!
//! Un seul appel `bulk_import_node_props` sur une base neuve, six profils de
//! `NB_PAR_PROFIL` nœuds, entrelacés (le nœud `i` a le profil `i % 6`) :
//!
//! | profil   | entrées en zone             | taille en slot | attendu (mode 1) |
//! |----------|-----------------------------|----------------|------------------|
//! | Court    | 6 (chaînes et entier)       | 168 o          | slot             |
//! | Riche    | 61 chaînes                  | 1 708 o        | page 4 Kio       |
//! | Longue   | 3 + un blob de 700 o (col.) | 84 o           | slot             |
//! | Types    | entier, bool, flot., "", nul | 153 o         | slot             |
//! | Bord17   | 17 entiers                  | 476 o ≤ 488    | slot             |
//! | Bord18   | 18 entiers                  | 504 o > 488    | page 4 Kio       |
//!
//! (une entrée estampillée = 4 o d'en-tête + valeur + 16 o d'estampille ;
//! chaîne courte = référence de tas de 8 o.) `Riche` et `Bord18` sont les
//! VRAIES retombées : des nœuds neufs, hors slot, qui doivent rester au lot
//! de pages — pas partir à l'unitaire.
//!
//! Ce que le témoin exige :
//! 1. CONSERVATION : égalité d'ensembles `(nœud, clé, valeur typée)` avant
//!    fermeture, après réouverture en écriture (rejeu), après une écriture
//!    unitaire postérieure (frontière), après checkpoint et réouverture RO.
//! 2. DISPOSITION, par profil et exacte : genre de la tête (`slot512` ou
//!    `page4K`) pour les 6 × `NB_PAR_PROFIL` nœuds, têtes MIXTES dans le même
//!    lot ; un slot et aucune page par nœud court ; aucune unité de slot pour
//!    une retombée ; nombre de carriers = ceil(nœuds courts / 7) sur ce SEUL
//!    lot contrôlé ; aucune page vide sous la frontière écrite.
//! 3. WAL, compteurs EXACTS par genre (relus après `flush`, avant tout
//!    checkpoint, qui tronque le WAL) : l'histogramme du lot en mode packé
//!    est ÉGAL à celui du lot en mode désactivé, et ne contient ni `PropSet`
//!    ni `NodePropHeadUpdate`. Le chemin unitaire sert de contrôle de
//!    sensibilité du compteur (il doit, lui, en contenir), pas de preuve.
//! 4. Mode désactivé : la disposition du lot est celle de l'unitaire (non-
//!    régression, mesurée à 95a3c729 sur quatre profils).
//!
//! Le témoin n'exige PAS que la disposition du lot packé soit celle de
//! l'unitaire packé : l'ordre de remplissage des carriers diffère.
//!
//! La zone est lue en octets bruts (magics), sans passer par le store.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Mutex;

use obrain_common::types::{NodeId, PropertyKey, Value};
use obrain_core::graph::traits::{GraphStore, GraphStoreMut};
use obrain_substrate::SubstrateStore;
use obrain_substrate::unite::{UniteAddr, decode_unite};
use obrain_substrate::wal_io::WalReader;

const PAGE: usize = 4096;
const UNITE: usize = 512;
const MAGIC_NOEUD: u32 = 0xF507_5FA6;
const MAGIC_CARRIER: u32 = 0xC5A2_50C8;
const NB_PAR_PROFIL: usize = 70;
const PROFILS: [Profil; 6] = [
    Profil::Court,
    Profil::Riche,
    Profil::Longue,
    Profil::Types,
    Profil::Bord17,
    Profil::Bord18,
];
const NB_NOEUDS: usize = NB_PAR_PROFIL * PROFILS.len();

/// Les variables d'environnement sont globales au processus.
static ENV: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord)]
enum Profil {
    Court,
    Riche,
    Longue,
    Types,
    Bord17,
    Bord18,
}

impl Profil {
    fn en_slot(self) -> bool {
        !matches!(self, Profil::Riche | Profil::Bord18)
    }
}

fn profil(i: usize) -> Profil {
    PROFILS[i % PROFILS.len()]
}

fn proprietes(i: usize) -> Vec<(String, Value)> {
    let s = |v: String| Value::String(v.into());
    let entiers = |n: usize| {
        (0..n)
            .map(|k| (format!("n_{k:02}"), Value::Int64((i * 100 + k) as i64)))
            .collect()
    };
    match profil(i) {
        Profil::Court => vec![
            ("id".into(), s(format!("e{i:06}"))),
            ("session_id".into(), s(format!("s{}", i % 7))),
            ("seq".into(), Value::Int64(i as i64)),
            ("event_type".into(), s("message".into())),
            (
                "created_at".into(),
                s(format!("2026-11-28T10:{:02}:00Z", i % 60)),
            ),
            ("data".into(), s("{}".into())),
        ],
        Profil::Riche => (0..61)
            .map(|k| (format!("champ_{k:02}"), s(format!("v{i}_{k}"))))
            .collect(),
        Profil::Longue => vec![
            ("id".into(), s(format!("n{i:06}"))),
            ("kind".into(), s("note".into())),
            ("rang".into(), Value::Int64(i as i64)),
            ("corps".into(), s(format!("{i}-{}", "x".repeat(700)))),
        ],
        Profil::Types => vec![
            ("neg".into(), Value::Int64(-(i as i64) - 1)),
            ("flag".into(), Value::Bool(i.is_multiple_of(3))),
            ("ratio".into(), Value::Float64(i as f64 / 7.0)),
            ("vide".into(), s(String::new())),
            ("accent".into(), s(format!("é{i}ü"))),
            // `Value::Null` est une valeur PRÉSENTE, pas une absence ni une
            // pierre tombale : l'oracle l'exige relue telle quelle par les six
            // cellules — unitaire, lot sans activation (pages), lot packé.
            ("nul".into(), Value::Null),
        ],
        Profil::Bord17 => entiers(17),
        Profil::Bord18 => entiers(18),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Chemin {
    Lot,
    Unitaire,
}

/// Une cellule : mode packé, chemin d'écriture, et pour le lot, le
/// constructeur de pages (parallèle par défaut, ou séquentiel).
#[derive(Clone, Copy, Debug)]
struct Cellule {
    chemin: Chemin,
    slots_512: &'static str,
    sequentiel: bool,
}

fn poser_env(c: Cellule) {
    // SAFETY : appelé sous le verrou `ENV`, tenu pendant toute la cellule ;
    // aucun autre fil de ce binaire ne lit ces variables hors du verrou.
    unsafe {
        std::env::set_var("OBRAIN_PROPS_SLOTS_512", c.slots_512);
        std::env::set_var(
            "OBRAIN_LOT_SEQUENTIEL",
            if c.sequentiel { "1" } else { "0" },
        );
    }
}

/// Écrit le jeu, vérifie, `flush`, ferme SANS checkpoint (le WAL reste
/// intact pour le comptage).
fn ecrire(dir: &Path, chemin: Chemin) -> Vec<NodeId> {
    let s = SubstrateStore::create(dir).expect("création");
    let ids: Vec<NodeId> = (0..NB_NOEUDS).map(|_| s.create_node(&["N"])).collect();
    match chemin {
        Chemin::Unitaire => {
            for (i, id) in ids.iter().enumerate() {
                for (k, v) in proprietes(i) {
                    s.set_node_property(*id, &k, v);
                }
            }
        }
        Chemin::Lot => {
            let tout: Vec<Vec<(String, Value)>> = (0..NB_NOEUDS).map(proprietes).collect();
            let paquet: Vec<Vec<(&str, Value)>> = tout
                .iter()
                .map(|l| l.iter().map(|(k, v)| (k.as_str(), v.clone())).collect())
                .collect();
            // Les slots de nœuds sont consécutifs : le lot commence au premier.
            s.bulk_import_node_props(ids[0].0 as u32, &paquet)
                .expect("bulk_import_node_props");
        }
    }
    verifier(&s, &ids, "avant fermeture");
    s.flush().expect("flush");
    ids
}

/// Égalité d'ENSEMBLES `(nœud, clé, valeur typée)` contre l'oracle, par la
/// voie en lot et par la voie scalaire.
fn verifier(s: &SubstrateStore, ids: &[NodeId], quand: &str) {
    let lots = s.get_nodes_properties_batch(ids);
    assert_eq!(lots.len(), ids.len(), "{quand} : un lot par nœud");
    let mut ecarts = Vec::new();
    for (i, (id, lu)) in ids.iter().zip(lots.iter()).enumerate() {
        let attendu: BTreeMap<String, String> = proprietes(i)
            .into_iter()
            .map(|(k, v)| (k, format!("{v:?}")))
            .collect();
        let relu: BTreeMap<String, String> = lu
            .iter()
            .map(|(k, v)| (k.as_str().to_string(), format!("{v:?}")))
            .collect();
        if attendu != relu {
            ecarts.push(format!(
                "nœud {i} ({:?}, id {}) : attendu {} clés, relu {}",
                profil(i),
                id.0,
                attendu.len(),
                relu.len()
            ));
        }
        for (k, v) in proprietes(i) {
            let scalaire = s.get_node_property(*id, &PropertyKey::new(k.as_str()));
            if scalaire.as_ref().map(|x| format!("{x:?}")) != Some(format!("{v:?}")) {
                ecarts.push(format!("nœud {i} clé {k} : lecture scalaire {scalaire:?}"));
            }
        }
    }
    assert!(
        ecarts.is_empty(),
        "{quand} : {} écart(s) de conservation, premiers : {:?}",
        ecarts.len(),
        &ecarts[..ecarts.len().min(5)]
    );
}

/// Histogramme EXACT des trames du WAL, par genre (`WalPayload::kind`).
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

#[derive(Default, Debug, Clone, Copy)]
struct Proprietaire {
    pages_legacy: u32,
    slots: u32,
}

struct Zone {
    /// Dernière page vivante + 1.
    frontiere_ecrite: u64,
    /// Pages sans magic sous la frontière (hors page 0, sentinelle).
    trous: Vec<u64>,
    carriers: u64,
    par_proprietaire: BTreeMap<u32, Proprietaire>,
    empreinte: u64,
}

fn u32_le(b: &[u8]) -> u32 {
    u32::from_le_bytes(b[..4].try_into().expect("4 octets"))
}

fn lire_zone(dir: &Path) -> Zone {
    let octets = std::fs::read(dir.join("substrate.props.v2")).expect("props.v2");
    let mut z = Zone {
        frontiere_ecrite: 0,
        trous: Vec::new(),
        carriers: 0,
        par_proprietaire: BTreeMap::new(),
        empreinte: 0,
    };
    let mut vides = Vec::new();
    let mut traces: Vec<(u32, u8, u16)> = Vec::new();
    for (idx, page) in octets.as_chunks::<PAGE>().0.iter().enumerate() {
        let magic = u32_le(page);
        if magic == 0 {
            if idx > 0 {
                vides.push(idx as u64);
            }
            continue;
        }
        z.frontiere_ecrite = idx as u64 + 1;
        if magic == MAGIC_NOEUD {
            let owner = u32_le(&page[4..]);
            let free = u16::from_le_bytes([page[20], page[21]]);
            z.par_proprietaire.entry(owner).or_default().pages_legacy += 1;
            traces.push((owner, 0, free));
        } else if magic == MAGIC_CARRIER {
            z.carriers += 1;
            for u in 1..8 {
                let slot = &page[u * UNITE..(u + 1) * UNITE];
                if u32_le(slot) == MAGIC_NOEUD {
                    let owner = u32_le(&slot[4..]);
                    let free = u16::from_le_bytes([slot[20], slot[21]]);
                    z.par_proprietaire.entry(owner).or_default().slots += 1;
                    traces.push((owner, 1, free));
                }
            }
        }
    }
    z.trous = vides
        .into_iter()
        .filter(|i| *i < z.frontiere_ecrite)
        .collect();
    traces.sort_unstable();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    traces.hash(&mut h);
    z.empreinte = h.finish();
    z
}

/// (profil, genre de tête) → nombre de nœuds, lu par le store en RO.
fn genres_de_tete(dir: &Path, ids: &[NodeId]) -> BTreeMap<(Profil, &'static str), usize> {
    let s = SubstrateStore::open_read_only(dir).expect("réouverture RO");
    let mut t = BTreeMap::new();
    for (i, id) in ids.iter().enumerate() {
        let tete = s
            .writer()
            .read_node(id.0 as u32)
            .ok()
            .flatten()
            .map(|r| r.first_prop_off.to_u64())
            .unwrap_or(0);
        let genre = match decode_unite(tete) {
            UniteAddr::Aucune => "aucune",
            UniteAddr::Legacy(_) => "page4K",
            UniteAddr::Slot { .. } => "slot512",
        };
        *t.entry((profil(i), genre)).or_default() += 1;
    }
    t
}

struct Releve {
    ids: Vec<NodeId>,
    wal: BTreeMap<String, usize>,
    zone: Zone,
    tetes: BTreeMap<(Profil, &'static str), usize>,
}

/// Joue une cellule de bout en bout et rend son relevé.
fn jouer(c: Cellule) -> Releve {
    poser_env(c);
    let td = tempfile::tempdir().expect("tempdir");
    let dir = td.path();
    let ids = ecrire(dir, c.chemin);
    let wal = trames_par_genre(dir);
    // Réouverture EN ÉCRITURE (rejeu du WAL), puis une écriture unitaire
    // postérieure : si la frontière rouverte tombait sous un carrier du lot,
    // le nœud neuf l'écraserait et la vérification suivante le verrait.
    {
        let s = SubstrateStore::open(dir).expect("réouverture en écriture");
        verifier(&s, &ids, "après réouverture en écriture");
        let neuf = s.create_node(&["N"]);
        for (k, v) in proprietes(0) {
            s.set_node_property(neuf, &k, v);
        }
        verifier(&s, &ids, "après une écriture unitaire postérieure");
        s.checkpoint().expect("checkpoint");
    }
    {
        let s = SubstrateStore::open_read_only(dir).expect("réouverture RO");
        verifier(&s, &ids, "après checkpoint et réouverture RO");
    }
    let zone = lire_zone(dir);
    let tetes = genres_de_tete(dir, &ids);
    eprintln!(
        "── {c:?} : frontière {} pages, carriers {}, trous {:?}, empreinte {:016x}\n   têtes {tetes:?}\n   WAL {wal:?}",
        zone.frontiere_ecrite, zone.carriers, zone.trous, zone.empreinte
    );
    drop(td);
    Releve {
        ids,
        wal,
        zone,
        tetes,
    }
}

fn membres(ids: &[NodeId], p: Profil) -> Vec<u32> {
    (0..NB_NOEUDS)
        .filter(|i| profil(*i) == p)
        .map(|i| ids[i].0 as u32)
        .collect()
}

/// Disposition exacte du lot en mode packé, quel que soit le constructeur de
/// pages (parallèle ou séquentiel).
fn exiger_disposition_packee(r: &Releve, quoi: &str) {
    for p in PROFILS {
        let (attendu, autre) = if p.en_slot() {
            ("slot512", "page4K")
        } else {
            ("page4K", "slot512")
        };
        assert_eq!(
            r.tetes.get(&(p, attendu)).copied().unwrap_or(0),
            NB_PAR_PROFIL,
            "{quoi} : {p:?} doit avoir {NB_PAR_PROFIL} têtes {attendu} ({:?})",
            r.tetes
        );
        assert_eq!(
            r.tetes.get(&(p, autre)).copied().unwrap_or(0),
            0,
            "{quoi} : {p:?} ne doit avoir aucune tête {autre}"
        );
        for m in membres(&r.ids, p) {
            let x = r.zone.par_proprietaire.get(&m).copied().unwrap_or_default();
            if p.en_slot() {
                assert_eq!(
                    (x.slots, x.pages_legacy),
                    (1, 0),
                    "{quoi} : nœud court {m} ({p:?}) = un slot, aucune page"
                );
            } else {
                assert_eq!(
                    x.slots, 0,
                    "{quoi} : retombée {m} ({p:?}) sans slot (pages du lot)"
                );
                assert_eq!(
                    x.pages_legacy, 1,
                    "{quoi} : retombée {m} ({p:?}) en une page 4 Kio du lot"
                );
            }
        }
    }
    let courts = PROFILS.iter().filter(|p| p.en_slot()).count() * NB_PAR_PROFIL;
    assert_eq!(
        r.zone.carriers as usize,
        courts.div_ceil(7) + 1,
        "{quoi} : ceil({courts}/7) carriers du lot + 1 carrier de l'écriture \
         unitaire postérieure (nœud neuf de profil Court)"
    );
    assert!(
        r.zone.trous.is_empty(),
        "{quoi} : pages vides sous la frontière écrite {:?}",
        r.zone.trous
    );
}

#[test]
fn le_lot_packe_construit_les_carriers_sans_wal_par_propriete() {
    let _verrou = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let u0 = jouer(Cellule {
        chemin: Chemin::Unitaire,
        slots_512: "0",
        sequentiel: false,
    });
    let u1 = jouer(Cellule {
        chemin: Chemin::Unitaire,
        slots_512: "1",
        sequentiel: false,
    });
    let l0 = jouer(Cellule {
        chemin: Chemin::Lot,
        slots_512: "0",
        sequentiel: false,
    });
    let l1 = jouer(Cellule {
        chemin: Chemin::Lot,
        slots_512: "1",
        sequentiel: false,
    });
    let l0s = jouer(Cellule {
        chemin: Chemin::Lot,
        slots_512: "0",
        sequentiel: true,
    });
    let l1s = jouer(Cellule {
        chemin: Chemin::Lot,
        slots_512: "1",
        sequentiel: true,
    });

    // ── 4. Mode désactivé : rien ne change.
    assert_eq!(
        l0.zone.empreinte, u0.zone.empreinte,
        "mode 0 : la disposition du lot reste celle de l'unitaire"
    );
    let slots_l0: usize = l0
        .tetes
        .iter()
        .filter(|((_, g), _)| *g == "slot512")
        .map(|(_, n)| n)
        .sum();
    assert_eq!(slots_l0, 0, "mode 0 : aucun slot posé par le lot");

    // ── 2. Disposition exacte, têtes mixtes, vraies retombées.
    exiger_disposition_packee(&l1, "lot parallèle, mode 1");
    exiger_disposition_packee(&l1s, "lot séquentiel, mode 1");

    // ── 3. WAL : compteurs exacts par genre.
    assert_eq!(
        l1.wal, l0.wal,
        "le lot packé émet EXACTEMENT les trames du lot legacy, genre par genre"
    );
    assert_eq!(
        l1s.wal, l0s.wal,
        "idem avec le constructeur de pages séquentiel"
    );
    for genre in ["PropSet", "NodePropHeadUpdate"] {
        assert_eq!(
            l1.wal.get(genre).copied().unwrap_or(0),
            0,
            "lot packé : aucune trame {genre}"
        );
    }
    // Contrôle de SENSIBILITÉ du compteur, pas une preuve : le chemin
    // unitaire packé journalise bien par propriété, donc un compteur qui
    // rendrait 0 partout serait vu ici.
    assert!(
        u1.wal.get("NodePropHeadUpdate").copied().unwrap_or(0) > 0,
        "contrôle : l'unitaire packé émet des NodePropHeadUpdate ({:?})",
        u1.wal
    );
    // Sans présumer du NOM des genres par propriété : tout genre que
    // l'unitaire émet et que le lot legacy n'émet pas est absent du lot packé.
    let par_propriete: Vec<&String> = u1.wal.keys().filter(|g| !l0.wal.contains_key(*g)).collect();
    assert!(
        !par_propriete.is_empty(),
        "contrôle : l'unitaire émet des genres absents du lot ({:?} / {:?})",
        u1.wal,
        l0.wal
    );
    for g in par_propriete {
        assert!(
            !l1.wal.contains_key(g) && !l1s.wal.contains_key(g),
            "lot packé : aucune trame {g}"
        );
    }
}
