//! # Flux de commits durables inter-processus (PROTOTYPE BORNÉ)
//!
//! Donne à un processus qui n'écrit pas (un « résolveur » coopérant) la liste
//! ORDONNÉE des transactions COMMITÉES et DURABLES d'un WAL partagé, avec un
//! curseur qui survit à son propre redémarrage.
//!
//! ## Ce que ce module N'EST PAS
//!
//! * Ce n'est PAS le `MutationBus` (obrain-reactive) : celui-ci est un bus
//!   local au processus, émis à l'écriture, AVANT le commit — une transaction
//!   annulée y produit `NodeCreated` puis `NodeDeleted`, et un pair d'un autre
//!   processus n'y envoie rien. Sa sémantique n'est pas touchée.
//! * Ce n'est PAS le CDC d'audit (`obrain-engine::cdc`) : journal en mémoire,
//!   par processus.
//! * Ce n'est PAS un contenu de mutation. Un événement dit « la transaction à
//!   ce LSN est commitée et durable » ; le résolveur RELIT l'état dans la base.
//!   Les listes `noeuds` / `aretes` / `proprietes` sont des INDICES (voir
//!   [`CommitDurable`]).
//!
//! ## Autorité
//!
//! Le WAL durable EST l'autorité. Un événement est un `TxCommit` (opcode 0x58)
//! lu dans le fichier. Aucun fichier de notification, aucun signal, n'est une
//! source de vérité : le réveil (voir [`FluxCommits::attendre`]) est un simple
//! sondage de la taille du fichier, et un réveil perdu ne perd rien puisque le
//! curseur, lui, dit où reprendre.
//!
//! ## Frontière durable
//!
//! Un lecteur d'un autre processus peut voir une trame ÉCRITE mais pas encore
//! `fsync`ée (le pair l'acquittera un instant plus tard). Publier à ce moment
//! serait annoncer un commit qu'une coupure de courant pourrait reprendre. Le
//! flux fait donc, APRÈS avoir lu les octets et AVANT de rien publier, un
//! `sync_all` sur le fichier du WAL (même inode que celui des écrivains : le
//! `fsync` couvre toutes les pages sales du fichier, quel que soit le
//! descripteur qui les a écrites ; sur macOS `sync_all` est `F_FULLFSYNC`).
//! Tout ce qui est publié est donc ≤ la frontière durable. Le chemin chaud des
//! écrivains n'est pas modifié.
//!
//! ## Curseur : un LSN, jamais un offset
//!
//! `lsn = ancre + position` ; l'ancre survit à la troncature d'un checkpoint
//! (`WalWriter::truncate` : `nouvelle = base + taille`). Le LSN est donc
//! monotone d'un segment à l'autre, alors que l'OFFSET repart de 0 après chaque
//! checkpoint (un curseur en octets serait réutilisé et saute en silence).
//! Le curseur porte aussi l'EMPREINTE (CRC) de la trame qui le précède, pour
//! refuser un curseur qui viendrait d'un autre journal ou d'un journal recréé.
//!
//! ## Ordre et absence de trou
//!
//! Les événements sortent dans l'ordre des LSN. La lecture S'ARRÊTE à la
//! première anomalie (queue incomplète, trou de zéros, trame illisible) et ne
//! l'enjambe JAMAIS : un trou peut être la plage réservée d'un pair qui n'a
//! pas encore écrit — la sauter perdrait son commit. (Le rejeu du store, lui,
//! saute les trous : c'est correct à l'ouverture, faux pour un flux vivant.)
//!
//! ## Historique non retenu : resynchronisation EXPLICITE
//!
//! Un checkpoint tronque le WAL. Un curseur plus ancien que le segment retenu
//! ne peut pas dire si des commits ont disparu : [`Lecture::Resync`], jamais un
//! saut silencieux. Le résolveur se réconcilie alors sur l'état de la base,
//! en capturant [`Resync::reprise`] AVANT de relire l'état.
//!
//! ## Livraison : au moins une fois, identité = LSN du `TxCommit`
//!
//! [`AbonneDurable::confirmer`] persiste le curseur APRÈS traitement. Un crash
//! entre le traitement et la confirmation réémet : l'identité
//! [`CommitDurable::lsn`] sert de clé d'idempotence. L'identifiant `tx` n'est
//! PAS une identité (hors écriture partagée il repart à 2 à chaque démarrage).
//!
//! ## Limites connues (non testées ou hors périmètre)
//!
//! * Seuls les `TxCommit` sont des événements. Les commits d'écriture non
//!   transactionnelle (`FLAG_COMMIT` d'autres opcodes, `flush`) n'en sont pas.
//! * Chaque lecture relit le segment retenu depuis son début (≤ taille d'un
//!   checkpoint) : correct, pas optimisé.
//! * Un trou permanent (pair mort après réservation) bloque le flux sur
//!   [`Arret::TrouEnAttente`] ; il n'y a pas de saut explicite dans ce lot.
//! * Les blobs / vecteurs de l'écriture multi-écrivain ne sont pas qualifiés
//!   ici ; un événement n'en dit rien.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::wal::{WAL_HEADER_SIZE, WalPayload, WalRecord};
use crate::wal_io::lire_ancre_durable;

/// Position dans le flux logique des LSN, plus l'empreinte de la trame qui
/// la précède. `Eq` sur les deux champs : deux curseurs égaux désignent le
/// même point du MÊME journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CurseurFlux {
    /// Premier LSN pas encore consommé : tout `TxCommit` dont la trame
    /// commence avant lui a été livré.
    pub lsn: u64,
    /// CRC (champ de la trame) de la trame qui se termine exactement à `lsn`,
    /// ou 0 si on ne la connaît pas (curseur au début du segment retenu).
    pub empreinte: u32,
}

/// Un commit durable, tel que lu dans le WAL.
///
/// `lsn` et `fin` sont AUTORITAIRES. `noeuds`, `aretes` et `proprietes` sont
/// des INDICES : ce que le segment retenu montrait déclaré en attente par
/// `tx` avant ce commit. Ils peuvent être incomplets (déclaration emportée par
/// un checkpoint ; propriété écrite sans `TxProprieteAvant`) ou, si un même
/// numéro `tx` a été réutilisé après un redémarrage hors écriture partagée,
/// trop larges. Le résolveur relit l'état ; il ne s'y fie pas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitDurable {
    /// LSN de la trame `TxCommit` : l'IDENTITÉ de l'événement (clé d'idempotence).
    pub lsn: u64,
    /// LSN qui suit la trame : le curseur à confirmer après traitement.
    pub fin: u64,
    /// Numéro de transaction (informatif, pas une identité).
    pub tx: u64,
    /// Nœuds déclarés en attente puis publiés par ce commit (indice).
    pub noeuds: Vec<u32>,
    /// Arêtes déclarées en attente puis publiées par ce commit (indice).
    pub aretes: Vec<u64>,
    /// `(entity_kind, id, clé)` des propriétés dont la valeur d'avant a été
    /// journalisée par `tx` (indice).
    pub proprietes: Vec<(u8, u64, String)>,
}

/// Pourquoi une lecture s'est arrêtée avant la fin du fichier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arret {
    /// Fin propre : tout ce que le fichier contient est lu.
    AJour,
    /// Le fichier s'arrête au milieu d'une trame (écriture en vol ou crash).
    QueueIncomplete { lsn: u64 },
    /// Plage de zéros suivie de données : un pair a réservé sans avoir écrit
    /// (ou est mort). Le flux n'avance pas au-delà.
    TrouEnAttente { lsn: u64, octets: u64 },
    /// Trame entière mais illisible (CRC) : jamais enjambée.
    TrameIllisible { lsn: u64 },
}

/// Un lot de commits, dans l'ordre des LSN, tous ≤ la frontière durable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LotFlux {
    pub commits: Vec<CommitDurable>,
    /// Où reprendre : tout `TxCommit` futur commence à ou après ce LSN.
    pub suivant: CurseurFlux,
    pub arret: Arret,
}

/// Pourquoi le curseur demandé ne peut pas être honoré.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RaisonResync {
    /// Le segment retenu commence après le curseur : un checkpoint a tronqué
    /// l'historique, des commits ont pu disparaître sans trace.
    HistoriqueNonRetenu,
    /// Le curseur dépasse la fin du journal (journal recréé ou raccourci).
    CurseurAuDelaDeLaFin,
    /// Le curseur tombe au milieu d'une trame : il ne vient pas de ce journal.
    CurseurNonAligne,
    /// La trame qui précède le curseur n'est plus celle que le curseur a vue.
    CurseurPerime,
}

/// Réponse « je ne peux pas continuer sans que tu te réconcilies ».
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resync {
    pub raison: RaisonResync,
    pub demande: CurseurFlux,
    /// Premier LSN retenu par le segment courant.
    pub plus_ancien_retenu: u64,
    /// Point de reprise APRÈS réconciliation. À capturer AVANT de relire l'état
    /// de la base : un commit entre les deux est alors relu deux fois
    /// (idempotent), jamais zéro.
    pub reprise: CurseurFlux,
}

/// Résultat d'une lecture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lecture {
    Lot(LotFlux),
    Resync(Resync),
}

/// Erreurs qui ne sont PAS des conditions du flux (E/S, format).
#[derive(Debug, thiserror::Error)]
pub enum ErreurFlux {
    #[error("flux de commits : E/S sur {chemin:?} : {source}")]
    Es {
        chemin: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// Trame d'un binaire plus récent : on refuse de la deviner.
    #[error("flux de commits : opcode WAL inconnu 0x{kind:02X} au LSN {lsn}")]
    OpcodeInconnu { kind: u8, lsn: u64 },
    /// Le LSN écrit dans la trame n'est pas `base + position` : le journal ne
    /// ressemble pas à ce que le format promet.
    #[error("flux de commits : LSN incohérent (attendu {attendu}, lu {lu})")]
    LsnIncoherent { attendu: u64, lu: u64 },
    /// Journal vide ou commençant par un trou, et pas d'ancre lisible.
    #[error(
        "flux de commits : base du segment indéterminable (journal sans première trame ni ancre)"
    )]
    BaseIndeterminable,
    /// Le side-car d'ancre ou la taille du WAL ont changé pendant la lecture, à
    /// chaque essai : un saut d'ancre n'a pas pu être jugé sur un instant
    /// cohérent. Rien n'est livré, le curseur n'avance pas ; relire plus tard.
    #[error("flux de commits : observation instable après {essais} essais (écriture concurrente)")]
    ObservationInstable { essais: u32 },
    #[error("flux de commits : fichier de curseur illisible ({0})")]
    CurseurIllisible(String),
}

/// Essais d'une lecture dont l'observation (side-car, taille) bouge.
const ESSAIS_OBSERVATION: u32 = 4;

/// Lecteur du flux d'un WAL. Sans état : le curseur est dans l'appel.
#[derive(Debug, Clone)]
pub struct FluxCommits {
    wal: PathBuf,
}

fn err_es(chemin: &Path) -> impl FnOnce(std::io::Error) -> ErreurFlux + '_ {
    move |source| ErreurFlux::Es {
        chemin: chemin.to_path_buf(),
        source,
    }
}

/// En-tête entièrement nul = trou, pas une trame (le `kind` 0 n'existe pas).
fn debut_de_trou(o: &[u8]) -> bool {
    o.len() >= WAL_HEADER_SIZE && o[0..5] == [0; 5] && o[24..28] == [0; 4]
}

fn crc_de_trame(trame: &[u8]) -> u32 {
    u32::from_le_bytes([trame[24], trame[25], trame[26], trame[27]])
}

impl FluxCommits {
    /// `wal` : chemin du fichier `substrate.wal`. Ne crée rien, n'ouvre rien en
    /// écriture.
    #[must_use]
    pub fn new(wal: impl Into<PathBuf>) -> Self {
        Self { wal: wal.into() }
    }

    /// Chemin du WAL suivi.
    #[must_use]
    pub fn wal(&self) -> &Path {
        &self.wal
    }

    /// Taille actuelle du fichier (0 s'il n'existe pas). Sert au réveil.
    fn taille(&self) -> u64 {
        std::fs::metadata(&self.wal).map_or(0, |m| m.len())
    }

    /// Lit les commits durables à partir de `depuis`.
    ///
    /// `None` : premier abonné, « tout ce qui est retenu » — aucune continuité
    /// n'est revendiquée. `Some(c)` : continuité depuis `c` ; si le journal ne
    /// peut pas la garantir, [`Lecture::Resync`].
    pub fn lire(&self, depuis: Option<CurseurFlux>) -> Result<Lecture, ErreurFlux> {
        self.lire_observe(depuis, &mut |_| {})
    }

    /// `lire` avec un POINT DE SYNCHRO : `entre_octets_et_ancre(essai)` est appelé
    /// entre la lecture des octets et la relecture du side-car. Production : sans
    /// effet. Un test y fait bouger le side-car ou la taille de façon déterministe.
    fn lire_observe(
        &self,
        depuis: Option<CurseurFlux>,
        entre_octets_et_ancre: &mut dyn FnMut(u32),
    ) -> Result<Lecture, ErreurFlux> {
        // Un saut d'ancre ne se juge que sur une observation STABLE (side-car
        // identique avant et après la lecture du fichier, taille inchangée). Une
        // écriture concurrente n'est pas une incohérence : réessai borné, puis
        // réponse explicite — jamais un refus définitif ni un `AJour` trompeur.
        let mut essais = 0;
        loop {
            essais += 1;
            match self.lire_instantane(depuis, essais, entre_octets_et_ancre) {
                Err(ErreurFlux::ObservationInstable { .. }) if essais < ESSAIS_OBSERVATION => {
                    std::thread::sleep(Duration::from_millis(2 * u64::from(essais)));
                }
                Err(ErreurFlux::ObservationInstable { .. }) => {
                    return Err(ErreurFlux::ObservationInstable { essais });
                }
                autre => return autre,
            }
        }
    }

    fn lire_instantane(
        &self,
        depuis: Option<CurseurFlux>,
        essai: u32,
        entre_octets_et_ancre: &mut dyn FnMut(u32),
    ) -> Result<Lecture, ErreurFlux> {
        let ancre_avant = lire_ancre_durable(&self.wal);
        // 1. Les octets, puis 2. leur durabilité, DANS CET ORDRE : tout octet
        //    lu a été écrit avant le `sync_all`, donc est couvert par lui.
        let mut octets = Vec::new();
        match File::open(&self.wal) {
            Ok(mut f) => {
                f.read_to_end(&mut octets).map_err(err_es(&self.wal))?;
                f.sync_all().map_err(err_es(&self.wal))?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(err_es(&self.wal)(e)),
        }

        entre_octets_et_ancre(essai);
        // Le side-car du MÊME instant que les octets : relu après eux. S'il a
        // changé pendant la lecture, aucun saut n'est jugé sur cette passe.
        let ancre = lire_ancre_durable(&self.wal);
        let stable = ancre == ancre_avant;
        let mut saut_accepte = false;

        // 3. La base du segment : le LSN de la première trame (auto-décrit,
        //    sans course avec le side-car d'ancre qu'une troncature publie
        //    AVANT de tronquer) ; à défaut, l'ancre.
        let base = if octets.len() >= WAL_HEADER_SIZE && !debut_de_trou(&octets) {
            match WalRecord::decode(&octets) {
                Ok((rec, _)) => rec.lsn,
                Err(crate::SubstrateError::WalOpcodeInconnu { kind, .. }) => {
                    // Le LSN est dans l'en-tête, lisible sans décoder.
                    let lsn = u64::from_le_bytes(octets[8..16].try_into().expect("8 octets"));
                    return Err(ErreurFlux::OpcodeInconnu { kind, lsn });
                }
                Err(_) => self.base_depuis_ancre()?,
            }
        } else {
            self.base_depuis_ancre()?
        };

        // 4. Balayage séquentiel, sans jamais enjamber une anomalie.
        let mut pos: usize = 0;
        let mut commits = Vec::new();
        let mut en_attente: HashMap<u64, Hints> = HashMap::new();
        let mut arret = Arret::AJour;
        let mut crc_precedent: u32 = 0;
        // Le curseur est-il tombé sur une frontière de trame ?
        let mut frontiere_trouvee = depuis.is_none();
        let mut empreinte_vue: Option<u32> = None;
        // Saut d'ancre justifié par le side-car (voir `reancrage_justifie`) : les
        // octets restent contigus, seul le LSN estampillé repart d'une base neuve.
        let mut decalage: u64 = 0;

        loop {
            let lsn_courant = base + decalage + pos as u64;
            if let Some(c) = depuis
                && c.lsn == lsn_courant
            {
                frontiere_trouvee = true;
                empreinte_vue = Some(crc_precedent);
            }
            let reste = &octets[pos..];
            if reste.is_empty() {
                break;
            }
            if reste.len() < WAL_HEADER_SIZE {
                if reste.iter().any(|b| *b != 0) {
                    arret = Arret::QueueIncomplete { lsn: lsn_courant };
                }
                break;
            }
            if debut_de_trou(reste) {
                let zeros = reste.iter().position(|b| *b != 0);
                match zeros {
                    // Zéros jusqu'au bout : pré-allocation, fin normale.
                    None => {}
                    Some(n) => {
                        arret = Arret::TrouEnAttente {
                            lsn: lsn_courant,
                            octets: n as u64,
                        };
                    }
                }
                break;
            }
            match WalRecord::decode(reste) {
                Ok((rec, utilise)) => {
                    let lsn_courant = if rec.lsn == lsn_courant {
                        lsn_courant
                    } else if !stable {
                        return Err(ErreurFlux::ObservationInstable { essais: 1 });
                    } else if Self::reancrage_justifie(ancre, lsn_courant, pos as u64, rec.lsn) {
                        saut_accepte = true;
                        tracing::warn!(
                            attendu = lsn_courant,
                            lu = rec.lsn,
                            "flux de commits : ancre avancée sans troncature du fichier \
                             (saut de LSN justifié par le side-car, aucune trame manquante)"
                        );
                        decalage += rec.lsn - lsn_courant;
                        // Un curseur peut tomber sur la 1re trame du nouveau segment.
                        if let Some(c) = depuis
                            && c.lsn == rec.lsn
                        {
                            frontiere_trouvee = true;
                            empreinte_vue = Some(crc_precedent);
                        }
                        rec.lsn
                    } else {
                        return Err(ErreurFlux::LsnIncoherent {
                            attendu: lsn_courant,
                            lu: rec.lsn,
                        });
                    };
                    let fin = lsn_courant + utilise as u64;
                    // Un curseur strictement à l'intérieur de cette trame.
                    if let Some(c) = depuis
                        && c.lsn > lsn_courant
                        && c.lsn < fin
                    {
                        return Ok(Lecture::Resync(self.resync(
                            RaisonResync::CurseurNonAligne,
                            c,
                            base,
                            lsn_courant,
                            crc_precedent,
                        )));
                    }
                    let crc = crc_de_trame(&reste[..utilise]);
                    match rec.payload {
                        WalPayload::TxNoeudEnAttente { tx, node_id } => {
                            en_attente.entry(tx).or_default().noeuds.push(node_id);
                        }
                        WalPayload::TxAreteEnAttente { tx, edge_id } => {
                            en_attente.entry(tx).or_default().aretes.push(edge_id);
                        }
                        WalPayload::TxProprieteAvant {
                            tx,
                            entity_kind,
                            id,
                            key,
                            ..
                        } if tx != obrain_common::types::TransactionId::SYSTEM.0 => {
                            en_attente.entry(tx).or_default().proprietes.push((
                                entity_kind,
                                id,
                                key,
                            ));
                        }
                        WalPayload::NodeDelete { node_id } => {
                            for h in en_attente.values_mut() {
                                h.noeuds.retain(|n| *n != node_id);
                            }
                        }
                        WalPayload::EdgeDelete { edge_id } => {
                            for h in en_attente.values_mut() {
                                h.aretes.retain(|a| *a != edge_id);
                            }
                        }
                        WalPayload::TxAnnulee { tx } => {
                            en_attente.remove(&tx);
                        }
                        WalPayload::TxCommit { tx } => {
                            let h = en_attente.remove(&tx).unwrap_or_default();
                            // Livré seulement si la trame commence au curseur ou après.
                            if depuis.is_none_or(|c| lsn_courant >= c.lsn) {
                                commits.push(CommitDurable {
                                    lsn: lsn_courant,
                                    fin,
                                    tx,
                                    noeuds: h.noeuds,
                                    aretes: h.aretes,
                                    proprietes: h.proprietes,
                                });
                            }
                        }
                        _ => {}
                    }
                    crc_precedent = crc;
                    pos += utilise;
                }
                Err(crate::SubstrateError::WalShortRead { .. }) => {
                    arret = Arret::QueueIncomplete { lsn: lsn_courant };
                    break;
                }
                Err(crate::SubstrateError::WalOpcodeInconnu { kind, .. }) => {
                    return Err(ErreurFlux::OpcodeInconnu {
                        kind,
                        lsn: lsn_courant,
                    });
                }
                Err(_) => {
                    arret = Arret::TrameIllisible { lsn: lsn_courant };
                    break;
                }
            }
        }

        // BORNE HAUTE (#499 E5) : un writer publie `ancre = base + taille` avec la
        // taille réelle du fichier ; son side-car ne dépasse donc jamais le LSN de
        // la fin PHYSIQUE du fichier lu au même instant. Au-delà : side-car d'un
        // autre fichier (copie, restauration) — refus, pas `AJour`. Si la taille a
        // bougé depuis la lecture, ce n'est pas une preuve : on réessaie.
        if saut_accepte && let Some(a) = ancre {
            let fin_physique = base + decalage + octets.len() as u64;
            if a.ancre > fin_physique {
                if self.taille() != octets.len() as u64 {
                    return Err(ErreurFlux::ObservationInstable { essais: 1 });
                }
                return Err(ErreurFlux::LsnIncoherent {
                    attendu: fin_physique,
                    lu: a.ancre,
                });
            }
        }

        // 5. Le curseur demandé est-il honorable ?
        let fin_lue = base + decalage + pos as u64;
        if let Some(c) = depuis {
            let raison = if c.lsn < base {
                Some(RaisonResync::HistoriqueNonRetenu)
            } else if c.lsn > fin_lue {
                Some(RaisonResync::CurseurAuDelaDeLaFin)
            } else if !frontiere_trouvee {
                Some(RaisonResync::CurseurNonAligne)
            } else if c.lsn > base
                && c.empreinte != 0
                && empreinte_vue.is_some_and(|e| e != c.empreinte)
            {
                Some(RaisonResync::CurseurPerime)
            } else {
                None
            };
            if let Some(raison) = raison {
                return Ok(Lecture::Resync(self.resync(
                    raison,
                    c,
                    base,
                    fin_lue,
                    crc_precedent,
                )));
            }
        }
        Ok(Lecture::Lot(LotFlux {
            commits,
            suivant: CurseurFlux {
                lsn: fin_lue,
                empreinte: if pos == 0 { 0 } else { crc_precedent },
            },
            arret,
        }))
    }

    fn resync(
        &self,
        raison: RaisonResync,
        demande: CurseurFlux,
        base: u64,
        fin_lue: u64,
        crc_precedent: u32,
    ) -> Resync {
        Resync {
            raison,
            demande,
            plus_ancien_retenu: base,
            reprise: CurseurFlux {
                lsn: fin_lue,
                empreinte: if fin_lue == base { 0 } else { crc_precedent },
            },
        }
    }

    /// Un LSN qui ne suit pas la trame précédente est-il un RÉ-ANCRAGE SANS
    /// TRONCATURE que le side-car justifie ? (#499, E5)
    ///
    /// Une troncature publie son ancre `N = base + taille` AVANT de raccourcir le
    /// fichier ; si elle n'aboutit pas (échec, SIGKILL), les écrivains adoptent `N`
    /// et les trames suivantes portent `N + position`. Les OCTETS restent
    /// contigus : aucune trame ne manque, seul le LSN saute. Comme `N` vaut le LSN
    /// attendu à la frontière, la trame lue porte `attendu + position`. On ne
    /// l'accepte que si les DEUX tiennent : (1) la trame lue porte exactement
    /// `attendu + position` ; (2) le side-car courant vaut AU MOINS `attendu`.
    ///
    /// (2) est `>=` et non `==` : un second SIGKILL dans la même fenêtre publie
    /// `N2 > N1` alors que les trames du premier saut sont encore dans le fichier
    /// (contre-témoin `two_sigkill_windows_keep_the_first_jump_readable`). Le
    /// side-car ne descend qu'en restaurant l'ancre LUE avant la publication
    /// refusée (`restaurer_l_ancre`), qui couvre déjà tout saut présent. Deux bases
    /// qui se mélangent (133 puis 309 à la position 176, attendu 177) violent (1) :
    /// elles restent `LsnIncoherent`, comme un fichier sans side-car.
    ///
    /// `ancre` est le side-car du même instant que les octets (voir `lire`) ; sa
    /// borne HAUTE (fin physique du fichier) est vérifiée après le balayage.
    fn reancrage_justifie(
        ancre: Option<crate::wal_io::AncreDurable>,
        attendu: u64,
        position: u64,
        lu: u64,
    ) -> bool {
        attendu.checked_add(position) == Some(lu) && ancre.is_some_and(|a| a.ancre >= attendu)
    }

    fn base_depuis_ancre(&self) -> Result<u64, ErreurFlux> {
        lire_ancre_durable(&self.wal)
            .map(|a| a.ancre)
            .ok_or(ErreurFlux::BaseIndeterminable)
    }

    /// Réveil par sondage : rend la main dès que la taille du WAL change par
    /// rapport à `taille_vue`, ou après `delai`. Rend la taille observée. Un
    /// réveil n'est qu'une invitation à appeler [`FluxCommits::lire`] ; ne pas
    /// l'appeler, ou le manquer, ne perd rien.
    pub fn attendre(&self, taille_vue: u64, delai: Duration, pas: Duration) -> u64 {
        let debut = Instant::now();
        loop {
            let t = self.taille();
            if t != taille_vue || debut.elapsed() >= delai {
                return t;
            }
            std::thread::sleep(pas);
        }
    }

    /// Taille courante du WAL, à passer à [`FluxCommits::attendre`].
    #[must_use]
    pub fn taille_observee(&self) -> u64 {
        self.taille()
    }
}

#[derive(Debug, Default)]
struct Hints {
    noeuds: Vec<u32>,
    aretes: Vec<u64>,
    proprietes: Vec<(u8, u64, String)>,
}

/// Abonné PERSISTANT : le curseur confirmé vit dans un fichier, remplacé
/// atomiquement (tmp + `fsync` + `rename` + `fsync` du répertoire).
///
/// Livraison au moins une fois : `prochain` ne fait JAMAIS avancer le curseur
/// persisté ; seul [`AbonneDurable::confirmer`] le fait.
#[derive(Debug)]
pub struct AbonneDurable {
    flux: FluxCommits,
    fichier_curseur: PathBuf,
    confirme: Option<CurseurFlux>,
}

const MAGIE_CURSEUR: &str = "OBFC1";

impl AbonneDurable {
    /// Ouvre l'abonné ; relit le curseur confirmé s'il existe.
    pub fn ouvrir(
        wal: impl Into<PathBuf>,
        fichier_curseur: impl Into<PathBuf>,
    ) -> Result<Self, ErreurFlux> {
        let fichier_curseur = fichier_curseur.into();
        let confirme = match std::fs::read_to_string(&fichier_curseur) {
            Ok(s) => Some(Self::analyser(&s)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(err_es(&fichier_curseur)(e)),
        };
        Ok(Self {
            flux: FluxCommits::new(wal),
            fichier_curseur,
            confirme,
        })
    }

    fn analyser(s: &str) -> Result<CurseurFlux, ErreurFlux> {
        let mut it = s.split_whitespace();
        let ko = || ErreurFlux::CurseurIllisible(s.trim().to_string());
        if it.next() != Some(MAGIE_CURSEUR) {
            return Err(ko());
        }
        let lsn = it.next().and_then(|x| x.parse().ok()).ok_or_else(ko)?;
        let empreinte = it
            .next()
            .and_then(|x| u32::from_str_radix(x, 16).ok())
            .ok_or_else(ko)?;
        if it.next().is_some() {
            return Err(ko());
        }
        Ok(CurseurFlux { lsn, empreinte })
    }

    /// Curseur confirmé (`None` : jamais rien confirmé).
    #[must_use]
    pub fn curseur(&self) -> Option<CurseurFlux> {
        self.confirme
    }

    /// Le flux sous-jacent (réveil, taille).
    #[must_use]
    pub fn flux(&self) -> &FluxCommits {
        &self.flux
    }

    /// Lit à partir du curseur CONFIRMÉ. N'avance rien.
    pub fn prochain(&self) -> Result<Lecture, ErreurFlux> {
        self.flux.lire(self.confirme)
    }

    /// Persiste `curseur` comme confirmé (à appeler après traitement du lot, ou
    /// avec [`Resync::reprise`] après réconciliation). Le curseur ne recule pas :
    /// un curseur plus ancien que le confirmé est refusé silencieusement SANS
    /// écriture, et rendu `false`.
    pub fn confirmer(&mut self, curseur: CurseurFlux) -> Result<bool, ErreurFlux> {
        if let Some(c) = self.confirme
            && curseur.lsn < c.lsn
        {
            return Ok(false);
        }
        let tmp = self.fichier_curseur.with_extension("tmp");
        {
            let mut f = File::create(&tmp).map_err(err_es(&tmp))?;
            writeln!(
                f,
                "{MAGIE_CURSEUR} {} {:08x}",
                curseur.lsn, curseur.empreinte
            )
            .map_err(err_es(&tmp))?;
            f.sync_all().map_err(err_es(&tmp))?;
        }
        std::fs::rename(&tmp, &self.fichier_curseur).map_err(err_es(&self.fichier_curseur))?;
        if let Some(dir) = self.fichier_curseur.parent() {
            // Durabilité du rename lui-même.
            if let Ok(d) = File::open(dir) {
                let _ = d.sync_all();
            }
        }
        self.confirme = Some(curseur);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wal::WalRecord;

    fn trame(lsn: u64, payload: WalPayload) -> Vec<u8> {
        WalRecord {
            lsn,
            timestamp: 0,
            flags: WalRecord::FLAG_COMMIT,
            payload,
        }
        .encode()
        .unwrap()
    }

    /// Construit un WAL à partir de payloads, base 1, LSN = base + position.
    fn ecrire(dir: &Path, base: u64, payloads: Vec<WalPayload>) -> PathBuf {
        let wal = dir.join("substrate.wal");
        let mut tout = Vec::new();
        for p in payloads {
            tout.extend(trame(base + tout.len() as u64, p));
        }
        std::fs::write(&wal, tout).unwrap();
        wal
    }

    fn lot(l: Lecture) -> LotFlux {
        match l {
            Lecture::Lot(l) => l,
            Lecture::Resync(r) => panic!("resync inattendu : {r:?}"),
        }
    }

    #[test]
    fn commit_apres_declaration_annulation_et_inachevee() {
        let td = tempfile::tempdir().unwrap();
        let wal = ecrire(
            td.path(),
            1,
            vec![
                WalPayload::TxNoeudEnAttente { tx: 10, node_id: 1 },
                WalPayload::TxNoeudEnAttente { tx: 11, node_id: 2 },
                WalPayload::TxNoeudEnAttente { tx: 12, node_id: 3 },
                WalPayload::NodeDelete { node_id: 2 },
                WalPayload::TxCommit { tx: 10 },
                // tx 11 : annulée (jamais de TxCommit) ; tx 12 : inachevée.
                WalPayload::TxAnnulee { tx: 11 },
            ],
        );
        let l = lot(FluxCommits::new(&wal).lire(None).unwrap());
        assert_eq!(l.commits.len(), 1, "seule tx 10 est commitée");
        assert_eq!(l.commits[0].tx, 10);
        assert_eq!(l.commits[0].noeuds, vec![1]);
        assert_eq!(l.arret, Arret::AJour);
        // Suivant = fin de tout ce qui est lu ; rien de plus à livrer.
        let l2 = lot(FluxCommits::new(&wal).lire(Some(l.suivant)).unwrap());
        assert!(l2.commits.is_empty());
        assert_eq!(l2.suivant, l.suivant);
    }

    #[test]
    fn la_lecture_s_arrete_sur_un_trou_et_ne_l_enjambe_pas() {
        let td = tempfile::tempdir().unwrap();
        let wal = ecrire(td.path(), 1, vec![WalPayload::TxCommit { tx: 5 }]);
        let mut o = std::fs::read(&wal).unwrap();
        let fin_premiere = o.len() as u64;
        o.extend(std::iter::repeat_n(0u8, 128)); // trou réservé par un pair
        o.extend(trame(1 + o.len() as u64, WalPayload::TxCommit { tx: 6 }));
        std::fs::write(&wal, &o).unwrap();
        let l = lot(FluxCommits::new(&wal).lire(None).unwrap());
        assert_eq!(
            l.commits.len(),
            1,
            "le commit derrière le trou n'est PAS livré"
        );
        assert_eq!(
            l.arret,
            Arret::TrouEnAttente {
                lsn: 1 + fin_premiere,
                octets: 128
            }
        );
        assert_eq!(l.suivant.lsn, 1 + fin_premiere);
        // Le pair remplit son trou : le commit est livré, une seule fois.
        let mut o2 = std::fs::read(&wal).unwrap();
        let trou_debut = fin_premiere as usize;
        let t = trame(1 + trou_debut as u64, WalPayload::TxCommit { tx: 7 });
        assert!(t.len() <= 128);
        o2[trou_debut..trou_debut + t.len()].copy_from_slice(&t);
        // le reste du trou reste à zéro : l'ancienne trame après lui est
        // alors précédée de zéros — qui SONT un trou, toujours en attente.
        std::fs::write(&wal, &o2).unwrap();
        let l2 = lot(FluxCommits::new(&wal).lire(Some(l.suivant)).unwrap());
        assert_eq!(l2.commits.iter().map(|c| c.tx).collect::<Vec<_>>(), vec![7]);
    }

    fn txs(l: &LotFlux) -> Vec<u64> {
        l.commits.iter().map(|c| c.tx).collect()
    }

    /// Contrôle séparé : des zéros en QUEUE de fichier, sans aucune donnée
    /// derrière, sont une fin de pré-allocation normale (`AJour`), PAS un trou
    /// prouvé. Rien ne permet d'y voir une réservation en attente.
    #[test]
    fn zeros_en_queue_sont_une_fin_normale_pas_un_trou() {
        let td = tempfile::tempdir().unwrap();
        let wal = ecrire(td.path(), 1, vec![WalPayload::TxCommit { tx: 5 }]);
        let mut o = std::fs::read(&wal).unwrap();
        let fin = o.len() as u64;
        o.extend(std::iter::repeat_n(0u8, 128));
        std::fs::write(&wal, &o).unwrap();
        let l = lot(FluxCommits::new(&wal).lire(None).unwrap());
        assert_eq!(txs(&l), vec![5]);
        assert_eq!(l.arret, Arret::AJour);
        assert_eq!(l.suivant.lsn, 1 + fin);
    }

    /// Écrivain LENT : il a réservé EXACTEMENT la taille de sa future trame, et
    /// un commit aval valide (LSN calculé = base + position) suit la réserve.
    /// Trois lectures à curseur fixe rendent `TrouEnAttente` sans rien livrer
    /// derrière ; puis le pair remplit exactement sa réserve : les deux commits
    /// sont livrés dans l'ordre des LSN, une fois chacun, et la lecture
    /// suivante est `AJour` sans réémission.
    #[test]
    fn ecrivain_lent_reserve_exacte_puis_remplie_ordre_et_livraison_unique() {
        let td = tempfile::tempdir().unwrap();
        let wal = ecrire(td.path(), 1, vec![WalPayload::TxCommit { tx: 5 }]);
        let mut o = std::fs::read(&wal).unwrap();
        let debut_reserve = o.len();
        let lent = trame(1 + debut_reserve as u64, WalPayload::TxCommit { tx: 7 });
        let taille = lent.len();
        o.extend(std::iter::repeat_n(0u8, taille));
        let aval = trame(
            1 + (debut_reserve + taille) as u64,
            WalPayload::TxCommit { tx: 6 },
        );
        o.extend(&aval);
        std::fs::write(&wal, &o).unwrap();

        let flux = FluxCommits::new(&wal);
        let attendu = Arret::TrouEnAttente {
            lsn: 1 + debut_reserve as u64,
            octets: taille as u64,
        };
        let premier = lot(flux.lire(None).unwrap());
        assert_eq!(txs(&premier), vec![5]);
        assert_eq!(premier.arret, attendu);
        assert_eq!(premier.suivant.lsn, 1 + debut_reserve as u64);
        for _ in 0..3 {
            let l = lot(flux.lire(Some(premier.suivant)).unwrap());
            assert!(l.commits.is_empty(), "rien derrière la réserve n'est livré");
            assert_eq!(l.arret, attendu);
            assert_eq!(l.suivant, premier.suivant, "curseur fixe pendant l'attente");
        }

        // Le pair remplit EXACTEMENT sa réserve.
        let mut o2 = std::fs::read(&wal).unwrap();
        o2[debut_reserve..debut_reserve + taille].copy_from_slice(&lent);
        std::fs::write(&wal, &o2).unwrap();
        let l = lot(flux.lire(Some(premier.suivant)).unwrap());
        assert_eq!(txs(&l), vec![7, 6], "ordre des LSN, une livraison chacun");
        assert_eq!(l.arret, Arret::AJour);
        let l2 = lot(flux.lire(Some(l.suivant)).unwrap());
        assert!(l2.commits.is_empty(), "aucune réémission");
        assert_eq!(l2.arret, Arret::AJour);
        assert_eq!(l2.suivant, l.suivant);
    }

    /// Écrivain MORT après réservation : le trou ne se referme jamais. Le lecteur
    /// rend, à chaque appel, le MÊME arrêt, sans erreur ni délai, et ne livre
    /// jamais le commit placé derrière le trou. C'est le comportement actuel :
    /// aucun budget n'est appliqué côté lecteur (voir le rapport).
    #[test]
    fn ecrivain_mort_retour_observable_et_stable_sans_livraison_derriere() {
        let td = tempfile::tempdir().unwrap();
        let wal = ecrire(td.path(), 1, vec![WalPayload::TxCommit { tx: 5 }]);
        let mut o = std::fs::read(&wal).unwrap();
        let fin_premiere = o.len() as u64;
        o.extend(std::iter::repeat_n(0u8, 128));
        o.extend(trame(1 + o.len() as u64, WalPayload::TxCommit { tx: 6 }));
        std::fs::write(&wal, &o).unwrap();
        let flux = FluxCommits::new(&wal);
        let premier = lot(flux.lire(None).unwrap());
        for _ in 0..5 {
            let l = lot(flux.lire(Some(premier.suivant)).unwrap());
            assert_eq!(
                l.commits.iter().map(|c| c.tx).collect::<Vec<_>>(),
                Vec::<u64>::new()
            );
            assert_eq!(
                l.arret,
                Arret::TrouEnAttente {
                    lsn: 1 + fin_premiere,
                    octets: 128
                }
            );
            assert_eq!(l.suivant, premier.suivant, "curseur figé avant le trou");
        }
    }

    /// WAL dont la 2e trame suit un ré-ancrage SANS troncature : l'ancre `n` a été
    /// publiée à la fin de la 1re trame, puis une trame porte `n + position`.
    fn wal_avec_saut(
        dir: &Path,
        ancre_publiee: Option<u64>,
        lsn_lu: Option<u64>,
    ) -> (PathBuf, u64, u64) {
        let wal = ecrire(dir, 1, vec![WalPayload::TxCommit { tx: 5 }]);
        let mut o = std::fs::read(&wal).unwrap();
        let position = o.len() as u64;
        let n = 1 + position;
        let lsn_saut = lsn_lu.unwrap_or(n + position);
        o.extend(trame(lsn_saut, WalPayload::TxCommit { tx: 6 }));
        std::fs::write(&wal, &o).unwrap();
        if let Some(a) = ancre_publiee {
            crate::wal_io::publier_ancre_sur(&crate::wal_io::chemin_ancre(&wal), a, 0).unwrap();
        }
        (wal, n, lsn_saut)
    }

    /// #499 E5 : un saut de LSN que le side-car justifie (ancre = LSN attendu à la
    /// frontière, trame = ancre + position) est lu sans perte ni réémission ;
    /// un curseur sur la frontière, ou sur la 1re trame du nouveau segment, est
    /// honoré ; un curseur DANS la zone sautée est un Resync explicite.
    #[test]
    fn saut_d_ancre_justifie_par_le_side_car_est_lu_sans_perte() {
        let td = tempfile::tempdir().unwrap();
        let (wal, n, lsn_saut) = wal_avec_saut(td.path(), Some(1), None);
        // L'ancre publiée vaut le LSN attendu à la frontière, pas la base du fichier.
        crate::wal_io::publier_ancre_sur(&crate::wal_io::chemin_ancre(&wal), n, 0).unwrap();
        let flux = FluxCommits::new(&wal);
        let tout = lot(flux.lire(None).unwrap());
        assert_eq!(
            tout.commits.iter().map(|c| c.tx).collect::<Vec<_>>(),
            vec![5, 6]
        );
        assert_eq!(tout.commits[1].lsn, lsn_saut);
        assert_eq!(tout.arret, Arret::AJour);
        // Curseur sur la frontière : seule la 2e trame est livrée, une fois.
        let depuis_frontiere = lot(flux
            .lire(Some(CurseurFlux {
                lsn: n,
                empreinte: 0,
            }))
            .unwrap());
        assert_eq!(
            depuis_frontiere
                .commits
                .iter()
                .map(|c| c.tx)
                .collect::<Vec<_>>(),
            vec![6]
        );
        // Curseur sur la 1re trame du nouveau segment.
        let depuis_saut = lot(flux
            .lire(Some(CurseurFlux {
                lsn: lsn_saut,
                empreinte: 0,
            }))
            .unwrap());
        assert_eq!(
            depuis_saut.commits.iter().map(|c| c.tx).collect::<Vec<_>>(),
            vec![6]
        );
        // Rien de plus à livrer depuis la fin lue.
        let suite = lot(flux.lire(Some(tout.suivant)).unwrap());
        assert!(suite.commits.is_empty());
        // Un curseur DANS la zone sautée ne tombe sur aucune frontière : explicite.
        match flux
            .lire(Some(CurseurFlux {
                lsn: n + 7,
                empreinte: 0,
            }))
            .unwrap()
        {
            Lecture::Resync(r) => assert_eq!(r.raison, RaisonResync::CurseurNonAligne),
            autre => panic!("Resync attendu pour un curseur dans la zone sautée : {autre:?}"),
        }
    }

    /// Le même saut SANS justification reste une erreur : pas de side-car, side-car
    /// qui ne vaut pas le LSN attendu, ou trame qui ne porte pas `ancre + position`
    /// (deux bases mélangées).
    #[test]
    fn saut_de_lsn_non_justifie_reste_incoherent() {
        // Sans side-car.
        let td = tempfile::tempdir().unwrap();
        let (wal, n, lsn_saut) = wal_avec_saut(td.path(), None, None);
        let _ = std::fs::remove_file(crate::wal_io::chemin_ancre(&wal));
        match FluxCommits::new(&wal).lire(None) {
            Err(ErreurFlux::LsnIncoherent { attendu, lu }) => {
                assert_eq!((attendu, lu), (n, lsn_saut));
            }
            autre => panic!("LsnIncoherent attendu sans side-car : {autre:?}"),
        }
        // Side-car qui ne vaut pas le LSN attendu à la frontière.
        let td = tempfile::tempdir().unwrap();
        let (wal, n, _) = wal_avec_saut(td.path(), Some(1), None);
        assert_ne!(n, 1);
        assert!(matches!(
            FluxCommits::new(&wal).lire(None),
            Err(ErreurFlux::LsnIncoherent { .. })
        ));
        // Trame qui ne porte pas `ancre + position` : bases mélangées.
        let td = tempfile::tempdir().unwrap();
        let (wal, n, _) = wal_avec_saut(td.path(), None, Some(1 + 345 + 3));
        crate::wal_io::publier_ancre_sur(&crate::wal_io::chemin_ancre(&wal), n, 0).unwrap();
        assert!(matches!(
            FluxCommits::new(&wal).lire(None),
            Err(ErreurFlux::LsnIncoherent { .. })
        ));
    }

    /// Deux sauts dans le même fichier (deux SIGKILL entre ancre publiée et
    /// raccourcissement) : le side-car ne prouve plus que le DERNIER, il vaut plus
    /// que le premier attendu. Les deux sauts restent lus sans perte ; un side-car
    /// plus grand n'ouvre pas la porte à un LSN étranger.
    #[test]
    fn deux_sauts_le_side_car_du_second_couvre_le_premier() {
        let td = tempfile::tempdir().unwrap();
        let (wal, n1, lsn1) = wal_avec_saut(td.path(), None, None);
        let mut o = std::fs::read(&wal).unwrap();
        let t2 = o.len() as u64;
        // Fin attendue du 2e segment, puis la trame du second saut.
        let n2 = n1 + t2;
        o.extend(trame(n2 + t2, WalPayload::TxCommit { tx: 7 }));
        std::fs::write(&wal, &o).unwrap();
        let ancre = crate::wal_io::chemin_ancre(&wal);
        crate::wal_io::publier_ancre_sur(&ancre, n2, 0).unwrap();
        let flux = FluxCommits::new(&wal);
        let tout = lot(flux.lire(None).unwrap());
        assert_eq!(
            tout.commits.iter().map(|c| c.tx).collect::<Vec<_>>(),
            vec![5, 6, 7]
        );
        assert_eq!(tout.commits[1].lsn, lsn1);
        assert_eq!(tout.commits[2].lsn, n2 + t2);
        assert_eq!(tout.arret, Arret::AJour);
        let depuis_premier = lot(flux
            .lire(Some(CurseurFlux {
                lsn: n1,
                empreinte: 0,
            }))
            .unwrap());
        assert_eq!(
            depuis_premier
                .commits
                .iter()
                .map(|c| c.tx)
                .collect::<Vec<_>>(),
            vec![6, 7]
        );
        // Négatif : side-car très au-delà, mais la trame ne porte pas `attendu + position`.
        let td = tempfile::tempdir().unwrap();
        let (wal, n, _) = wal_avec_saut(td.path(), None, Some(1 + 345 + 3));
        crate::wal_io::publier_ancre_sur(&crate::wal_io::chemin_ancre(&wal), n + 1_000_000, 0)
            .unwrap();
        assert!(matches!(
            FluxCommits::new(&wal).lire(None),
            Err(ErreurFlux::LsnIncoherent { .. })
        ));
    }

    /// Témoin (copie jetable) : un side-car AU-DELÀ de la fin du flux, avec une
    /// trame dont le LSN vaut `attendu + position`. Le writer ne publie jamais une
    /// ancre au-delà du LSN de fin de son fichier : cet état n'est pas atteignable
    /// par un writer, seulement par une restauration ou une copie mal appariée.
    /// Attendu contractuel : refus (`LsnIncoherent`), jamais `AJour` livrant.
    #[test]
    fn side_car_au_dela_de_la_fin_n_est_pas_un_ajour() {
        let td = tempfile::tempdir().unwrap();
        let (wal, n, _lsn_saut) = wal_avec_saut(td.path(), None, None);
        let fin_attendue_approx = n + 1_000_000;
        crate::wal_io::publier_ancre_sur(
            &crate::wal_io::chemin_ancre(&wal),
            fin_attendue_approx,
            0,
        )
        .unwrap();
        let lecture = FluxCommits::new(&wal).lire(None);
        assert!(
            matches!(lecture, Err(ErreurFlux::LsnIncoherent { .. })),
            "side-car au-delà de la fin : refus attendu, obtenu {lecture:?}"
        );
    }

    /// `ObservationInstable`, DÉTERMINISTE : le point de synchro fait bouger le
    /// side-car (ou la taille) entre la lecture des octets et celle de l'ancre.
    /// 1 changement : réessai puis succès, chaque commit une fois. 4 changements :
    /// erreur explicite, rien livré, et la relecture sans perturbation depuis le
    /// MÊME curseur livre exactement la même chose (le curseur n'a pas avancé).
    #[test]
    fn observation_instable_un_changement_puis_succes_quatre_puis_erreur() {
        let td = tempfile::tempdir().unwrap();
        let (wal, n, _) = wal_avec_saut(td.path(), Some(1), None);
        let ancre = crate::wal_io::chemin_ancre(&wal);
        let depart = CurseurFlux {
            lsn: n,
            empreinte: 0,
        };
        crate::wal_io::publier_ancre_sur(&ancre, n, 0).unwrap();
        let flux = FluxCommits::new(&wal);
        let reference = lot(flux.lire(Some(depart)).unwrap());
        assert_eq!(
            reference.commits.iter().map(|c| c.tx).collect::<Vec<_>>(),
            vec![6]
        );

        // 1 changement (essai 1 seulement) : l'ancre vaut n + 1 puis reste stable.
        let mut appels = Vec::new();
        let un = flux
            .lire_observe(Some(depart), &mut |essai| {
                appels.push(essai);
                if essai == 1 {
                    crate::wal_io::publier_ancre_sur(&ancre, n + 1, 0).unwrap();
                }
            })
            .unwrap();
        assert_eq!(appels, vec![1, 2], "un échec instable, un succès");
        assert_eq!(
            lot(un),
            reference,
            "même lot, une seule livraison du commit 6"
        );

        // 4 changements : chaque essai déplace l'ancre ; erreur, rien livré.
        let mut appels = Vec::new();
        let quatre = flux.lire_observe(Some(depart), &mut |essai| {
            appels.push(essai);
            crate::wal_io::publier_ancre_sur(&ancre, n + 10 + u64::from(essai), 0).unwrap();
        });
        assert_eq!(appels, vec![1, 2, 3, 4], "exactement 4 observations");
        assert!(
            matches!(quatre, Err(ErreurFlux::ObservationInstable { essais: 4 })),
            "{quatre:?}"
        );
        // Aucune progression : même curseur, même lot, ancre rétablie.
        crate::wal_io::publier_ancre_sur(&ancre, n, 0).unwrap();
        assert_eq!(lot(flux.lire(Some(depart)).unwrap()), reference);
    }

    /// Même instabilité par la TAILLE : side-car au-delà de la fin, mais le fichier
    /// grandit pendant la lecture. Pas de refus sur une fin périmée : réessai, puis
    /// (fin stable) `LsnIncoherent` — jamais `AJour`.
    #[test]
    fn side_car_au_dela_de_la_fin_avec_fichier_qui_grandit_reessaie_puis_refuse() {
        let td = tempfile::tempdir().unwrap();
        let (wal, n, _) = wal_avec_saut(td.path(), None, None);
        crate::wal_io::publier_ancre_sur(&crate::wal_io::chemin_ancre(&wal), n + 1_000_000, 0)
            .unwrap();
        let flux = FluxCommits::new(&wal);
        let mut appels = Vec::new();
        let r = flux.lire_observe(None, &mut |essai| {
            appels.push(essai);
            if essai == 1 {
                use std::io::Write as _;
                let mut f = std::fs::OpenOptions::new().append(true).open(&wal).unwrap();
                f.write_all(&[0u8; 8]).unwrap();
            }
        });
        assert_eq!(
            appels,
            vec![1, 2],
            "la taille a bougé une fois, puis stable"
        );
        assert!(matches!(r, Err(ErreurFlux::LsnIncoherent { .. })), "{r:?}");
    }

    /// Trame entière à CRC VALIDE mais d'opcode inconnu (binaire plus récent).
    fn trame_opcode_inconnu(lsn: u64) -> Vec<u8> {
        let mut t = trame(lsn, WalPayload::TxCommit { tx: 77 });
        // 0x7E : hors de toute plage attribuée (0xF0/0xFE/0xFF sont pris), comme
        // `tests/wal_opcode_inconnu.rs`.
        t[4] = 0x7E;
        let crc = crate::wal::crc_over(&t[0..24], &t[WAL_HEADER_SIZE..]);
        t[24..28].copy_from_slice(&crc.to_le_bytes());
        t
    }

    /// Couverture ciblée (#499) : accesseurs et réveil par sondage.
    #[test]
    fn temoin_cible_acces_et_reveil() {
        let td = tempfile::tempdir().unwrap();
        let wal = td.path().join("substrate.wal");
        let flux = FluxCommits::new(&wal);
        assert_eq!(flux.wal(), wal.as_path());
        assert_eq!(flux.taille_observee(), 0, "WAL absent : taille 0");
        // Délai écoulé sans changement : rend la taille vue, après le délai.
        let debut = Instant::now();
        assert_eq!(
            flux.attendre(0, Duration::from_millis(15), Duration::from_millis(1)),
            0
        );
        assert!(debut.elapsed() >= Duration::from_millis(15));
        let wal = ecrire(td.path(), 1, vec![WalPayload::TxCommit { tx: 5 }]);
        let taille = std::fs::metadata(&wal).unwrap().len();
        assert_eq!(flux.taille_observee(), taille);
        // Taille différente de la vue : réveil immédiat.
        assert_eq!(
            flux.attendre(0, Duration::from_secs(30), Duration::from_millis(1)),
            taille
        );
        let abonne = AbonneDurable::ouvrir(&wal, td.path().join("c")).unwrap();
        assert_eq!(abonne.flux().wal(), wal.as_path());
    }

    /// Couverture ciblée : les erreurs d'E/S sont NOMMÉES (chemin compris), jamais
    /// avalées, et un `confirmer` en échec ne change pas le curseur confirmé.
    #[test]
    fn temoin_cible_erreurs_d_e_s_nommees() {
        let td = tempfile::tempdir().unwrap();
        // Le « WAL » est un répertoire : ouverture possible, lecture refusée.
        match FluxCommits::new(td.path()).lire(None) {
            Err(e @ ErreurFlux::Es { .. }) => {
                assert!(e.to_string().contains("E/S"), "{e}");
                let ErreurFlux::Es { chemin, .. } = e else {
                    unreachable!()
                };
                assert_eq!(chemin, td.path());
            }
            autre => panic!("E/S attendue : {autre:?}"),
        }
        // Fichier de curseur illisible en tant que fichier (répertoire).
        let wal = ecrire(td.path(), 1, vec![WalPayload::TxCommit { tx: 5 }]);
        let rep = td.path().join("curseur-rep");
        std::fs::create_dir(&rep).unwrap();
        assert!(matches!(
            AbonneDurable::ouvrir(&wal, &rep),
            Err(ErreurFlux::Es { .. })
        ));
        // Curseur dans un répertoire absent : `confirmer` échoue, rien ne bouge.
        let mut abonne = AbonneDurable::ouvrir(&wal, td.path().join("absent/c")).unwrap();
        let r = abonne.confirmer(CurseurFlux {
            lsn: 1,
            empreinte: 0,
        });
        assert!(matches!(r, Err(ErreurFlux::Es { .. })), "{r:?}");
        assert_eq!(abonne.curseur(), None);
    }

    /// Couverture ciblée : chaque forme de curseur persisté invalide est refusée
    /// en NOMMANT son contenu ; la forme valide est relue exactement.
    #[test]
    fn temoin_cible_curseur_illisible_dans_chaque_forme() {
        let td = tempfile::tempdir().unwrap();
        let wal = ecrire(td.path(), 1, vec![WalPayload::TxCommit { tx: 5 }]);
        let c = td.path().join("c");
        for contenu in [
            "XXXX1 12 0000000a",
            "OBFC1",
            "OBFC1 douze 0000000a",
            "OBFC1 12",
            "OBFC1 12 zz",
            "OBFC1 12 0000000a en-trop",
        ] {
            std::fs::write(&c, format!("{contenu}\n")).unwrap();
            match AbonneDurable::ouvrir(&wal, &c) {
                Err(e @ ErreurFlux::CurseurIllisible(_)) => {
                    assert!(e.to_string().contains(contenu), "{e}");
                }
                autre => panic!("{contenu:?} : CurseurIllisible attendu, {autre:?}"),
            }
        }
        std::fs::write(&c, "OBFC1 12 0000000a\n").unwrap();
        assert_eq!(
            AbonneDurable::ouvrir(&wal, &c).unwrap().curseur(),
            Some(CurseurFlux {
                lsn: 12,
                empreinte: 10
            })
        );
    }

    /// Couverture ciblée : base du segment. Ni trame ni ancre : erreur nommée.
    /// Ancre seule (WAL absent) : lot vide `AJour` à l'ancre ; un curseur au-delà
    /// reçoit une `Resync` dont la reprise, au début du segment, n'a pas d'empreinte.
    #[test]
    fn temoin_cible_base_indeterminable_ou_tiree_de_l_ancre() {
        let td = tempfile::tempdir().unwrap();
        let wal = td.path().join("substrate.wal");
        let e = FluxCommits::new(&wal).lire(None).unwrap_err();
        assert!(matches!(e, ErreurFlux::BaseIndeterminable), "{e:?}");
        assert!(e.to_string().contains("indéterminable"));
        // Un journal qui commence par un trou (pré-allocation seule), sans ancre.
        std::fs::write(&wal, [0u8; 64]).unwrap();
        assert!(matches!(
            FluxCommits::new(&wal).lire(None),
            Err(ErreurFlux::BaseIndeterminable)
        ));
        std::fs::remove_file(&wal).unwrap();
        crate::wal_io::publier_ancre_sur(&crate::wal_io::chemin_ancre(&wal), 77, 0).unwrap();
        let l = lot(FluxCommits::new(&wal).lire(None).unwrap());
        assert!(l.commits.is_empty());
        assert_eq!(l.arret, Arret::AJour);
        assert_eq!(
            l.suivant,
            CurseurFlux {
                lsn: 77,
                empreinte: 0
            }
        );
        match FluxCommits::new(&wal)
            .lire(Some(CurseurFlux {
                lsn: 90,
                empreinte: 5,
            }))
            .unwrap()
        {
            Lecture::Resync(r) => {
                assert_eq!(r.raison, RaisonResync::CurseurAuDelaDeLaFin);
                assert_eq!(
                    r.reprise,
                    CurseurFlux {
                        lsn: 77,
                        empreinte: 0
                    }
                );
            }
            autre => panic!("Resync attendue : {autre:?}"),
        }
    }

    /// Couverture ciblée : un opcode inconnu est REFUSÉ en le nommant, en tête
    /// (LSN lu dans l'en-tête) comme au milieu (LSN courant) ; jamais enjambé.
    #[test]
    fn temoin_cible_opcode_inconnu_en_tete_et_en_cours() {
        let td = tempfile::tempdir().unwrap();
        let wal = td.path().join("substrate.wal");
        std::fs::write(&wal, trame_opcode_inconnu(41)).unwrap();
        let e = FluxCommits::new(&wal).lire(None).unwrap_err();
        assert!(
            matches!(
                e,
                ErreurFlux::OpcodeInconnu {
                    kind: 0x7E,
                    lsn: 41
                }
            ),
            "{e:?}"
        );
        assert!(e.to_string().contains("0x7E"), "{e}");
        let wal = ecrire(td.path(), 1, vec![WalPayload::TxCommit { tx: 5 }]);
        let mut o = std::fs::read(&wal).unwrap();
        let lsn = 1 + o.len() as u64;
        o.extend(trame_opcode_inconnu(lsn));
        std::fs::write(&wal, &o).unwrap();
        let e = FluxCommits::new(&wal).lire(None).unwrap_err();
        assert!(
            matches!(e, ErreurFlux::OpcodeInconnu { kind: 0x7E, lsn: l } if l == lsn),
            "{e:?}"
        );
    }

    /// Couverture ciblée : une trame entière au CRC faux arrête le flux sur
    /// `TrameIllisible` — au milieu (le préfixe est livré), en tête (base tirée
    /// de l'ancre, rien livré) ; sans ancre, la base est indéterminable.
    #[test]
    fn temoin_cible_trame_illisible_au_milieu_et_en_tete() {
        let td = tempfile::tempdir().unwrap();
        let wal = ecrire(td.path(), 1, vec![WalPayload::TxCommit { tx: 5 }]);
        let mut o = std::fs::read(&wal).unwrap();
        let lsn2 = 1 + o.len() as u64;
        let mut t = trame(lsn2, WalPayload::TxCommit { tx: 6 });
        let dernier = t.len() - 1;
        t[dernier] ^= 0xFF;
        o.extend(t);
        std::fs::write(&wal, &o).unwrap();
        let l = lot(FluxCommits::new(&wal).lire(None).unwrap());
        assert_eq!(l.commits.iter().map(|c| c.tx).collect::<Vec<_>>(), vec![5]);
        assert_eq!(l.arret, Arret::TrameIllisible { lsn: lsn2 });
        assert_eq!(
            l.suivant.lsn, lsn2,
            "le curseur s'arrête AVANT la trame illisible"
        );

        let mut t = trame(1, WalPayload::TxCommit { tx: 5 });
        let dernier = t.len() - 1;
        t[dernier] ^= 0xFF;
        std::fs::write(&wal, &t).unwrap();
        let _ = std::fs::remove_file(crate::wal_io::chemin_ancre(&wal));
        assert!(matches!(
            FluxCommits::new(&wal).lire(None),
            Err(ErreurFlux::BaseIndeterminable)
        ));
        crate::wal_io::publier_ancre_sur(&crate::wal_io::chemin_ancre(&wal), 1, 0).unwrap();
        let l = lot(FluxCommits::new(&wal).lire(None).unwrap());
        assert!(l.commits.is_empty());
        assert_eq!(l.arret, Arret::TrameIllisible { lsn: 1 });
    }

    /// Couverture ciblée : moins d'un en-tête en queue. Non nul : `QueueIncomplete`
    /// (le curseur n'avance pas) ; entièrement nul : fin normale.
    #[test]
    fn temoin_cible_queue_plus_courte_qu_un_en_tete() {
        let td = tempfile::tempdir().unwrap();
        let wal = ecrire(td.path(), 1, vec![WalPayload::TxCommit { tx: 5 }]);
        let propre = std::fs::read(&wal).unwrap();
        let fin = 1 + propre.len() as u64;
        let mut o = propre.clone();
        o.extend([7u8; 5]);
        std::fs::write(&wal, &o).unwrap();
        let l = lot(FluxCommits::new(&wal).lire(None).unwrap());
        assert_eq!(l.arret, Arret::QueueIncomplete { lsn: fin });
        assert_eq!(l.suivant.lsn, fin);
        let mut o = propre;
        o.extend([0u8; 5]);
        std::fs::write(&wal, &o).unwrap();
        let l = lot(FluxCommits::new(&wal).lire(None).unwrap());
        assert_eq!(l.arret, Arret::AJour);
        assert_eq!(l.suivant.lsn, fin);
    }

    /// Couverture ciblée : indices d'arêtes et de propriétés. Une arête supprimée
    /// avant le commit n'est plus annoncée ; la propriété de la transaction
    /// SYSTÈME n'est rattachée à aucun commit utilisateur.
    #[test]
    fn temoin_cible_indices_aretes_proprietes_et_systeme() {
        let td = tempfile::tempdir().unwrap();
        let systeme = obrain_common::types::TransactionId::SYSTEM.0;
        let wal = ecrire(
            td.path(),
            1,
            vec![
                WalPayload::TxAreteEnAttente { tx: 20, edge_id: 7 },
                WalPayload::TxAreteEnAttente { tx: 20, edge_id: 8 },
                WalPayload::EdgeDelete { edge_id: 8 },
                WalPayload::TxProprieteAvant {
                    tx: 20,
                    entity_kind: 0,
                    id: 3,
                    key: "k".into(),
                    avant: None,
                },
                WalPayload::TxProprieteAvant {
                    tx: systeme,
                    entity_kind: 1,
                    id: 9,
                    key: "s".into(),
                    avant: None,
                },
                WalPayload::TxCommit { tx: 20 },
                WalPayload::TxCommit { tx: systeme },
            ],
        );
        let l = lot(FluxCommits::new(&wal).lire(None).unwrap());
        assert_eq!(l.commits.len(), 2);
        assert_eq!(l.commits[0].tx, 20);
        assert_eq!(l.commits[0].aretes, vec![7]);
        assert_eq!(l.commits[0].proprietes, vec![(0, 3, "k".to_string())]);
        assert_eq!(l.commits[1].tx, systeme);
        assert!(l.commits[1].proprietes.is_empty(), "SYSTEM : aucun indice");
    }

    /// Couverture ciblée : un chemin SOUS UN FICHIER (ENOTDIR, ni « absent » ni
    /// vide) remonte en erreur E/S nommée, jamais en « journal absent ».
    #[test]
    fn temoin_cible_chemin_sous_un_fichier_est_une_erreur_es() {
        let td = tempfile::tempdir().unwrap();
        let fichier = td.path().join("pas-un-repertoire");
        std::fs::write(&fichier, b"x").unwrap();
        let wal = fichier.join("substrate.wal");
        match FluxCommits::new(&wal).lire(None) {
            Err(ErreurFlux::Es { chemin, .. }) => assert_eq!(chemin, wal),
            autre => panic!("E/S attendue : {autre:?}"),
        }
    }

    /// Écrivain de capture pour un abonné `tracing` actif : sans abonné, les champs
    /// et le message de l'avertissement ne sont jamais évalués.
    #[derive(Clone, Default)]
    struct Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Capture {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
        type Writer = Capture;
        fn make_writer(&'a self) -> Capture {
            self.clone()
        }
    }

    /// Variable qui désigne le processus ENFANT : lui seul exécute le corps du test.
    const ENFANT: &str = "OBRAIN_FLUX_TEST_ENFANT";
    /// Ligne que l'enfant imprime une fois le corps exécuté jusqu'au bout.
    const MARQUEUR_ENFANT: &str = "FLUX_TEST_ENFANT_EXECUTE";

    /// Un abonné `tracing` posé par `with_default` ne voit l'avertissement que si le point
    /// d'appel `tracing::warn!` n'a pas été enregistré « sans intérêt » par un autre test
    /// qui, en parallèle dans le même processus, y est passé sans abonné : le cache d'intérêt
    /// des points d'appel est global au processus, l'abonné ne l'est pas. Ce test relit donc
    /// l'avertissement dans un processus où il est seul : il relance ce binaire sur ce seul test
    /// (`--exact`), et vérifie que l'enfant a réellement exécuté le corps jusqu'au bout.
    ///
    /// #499 E5 : curseur placé EXACTEMENT sur la 1re trame qui suit un réancrage
    /// justifié par le side-car. Historique précédent conservé (pas de Resync),
    /// événement livré une seule fois après reprise, mauvais CRC refusé, et
    /// l'avertissement de saut est réellement émis (abonné actif).
    #[test]
    fn curseur_sur_la_premiere_trame_apres_reancrage_est_honore_une_fois() {
        if std::env::var_os(ENFANT).is_some() {
            // Enfant : pas de relance (aucune récursion possible), le corps seul.
            curseur_apres_reancrage_corps();
            println!("{MARQUEUR_ENFANT}");
            return;
        }
        let nom = format!(
            "{}::curseur_sur_la_premiere_trame_apres_reancrage_est_honore_une_fois",
            module_path!().split_once("::").expect("chemin de module").1
        );
        let sortie = std::process::Command::new(std::env::current_exe().unwrap())
            .args([nom.as_str(), "--exact", "--nocapture", "--test-threads=1"])
            .env(ENFANT, "1")
            .output()
            .expect("relance du test dans un processus seul");
        let texte = format!(
            "{}\n{}",
            String::from_utf8_lossy(&sortie.stdout),
            String::from_utf8_lossy(&sortie.stderr)
        );
        assert!(sortie.status.success(), "l'enfant a échoué :\n{texte}");
        assert!(
            texte.contains(MARQUEUR_ENFANT),
            "l'enfant n'a pas exécuté le corps du test :\n{texte}"
        );
    }

    fn curseur_apres_reancrage_corps() {
        let td = tempfile::tempdir().unwrap();
        let (wal, n, lsn_saut) = wal_avec_saut(td.path(), Some(1), None);
        crate::wal_io::publier_ancre_sur(&crate::wal_io::chemin_ancre(&wal), n, 0).unwrap();
        let octets = std::fs::read(&wal).unwrap();
        let crc_a = crc_de_trame(&octets[..(n - 1) as usize]);
        let flux = FluxCommits::new(&wal);
        let capture = Capture::default();
        let abonne = tracing_subscriber::fmt()
            .with_writer(capture.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(abonne, || {
            // CRC exact de la trame précédente : seule la trame du nouveau segment.
            let l = lot(flux
                .lire(Some(CurseurFlux {
                    lsn: lsn_saut,
                    empreinte: crc_a,
                }))
                .unwrap());
            assert_eq!(l.commits.iter().map(|c| c.tx).collect::<Vec<_>>(), vec![6]);
            assert_eq!(l.arret, Arret::AJour);
            // Reprise depuis le curseur suivant : rien n'est rejoué.
            assert!(lot(flux.lire(Some(l.suivant)).unwrap()).commits.is_empty());
            // Mauvais CRC (non nul, différent) : refusé, historique conservé.
            match flux
                .lire(Some(CurseurFlux {
                    lsn: lsn_saut,
                    empreinte: crc_a ^ 0x5A5A_5A5A,
                }))
                .unwrap()
            {
                Lecture::Resync(r) => {
                    assert_eq!(r.raison, RaisonResync::CurseurPerime);
                    assert_eq!(r.plus_ancien_retenu, 1);
                }
                autre => panic!("mauvais CRC accepté : {autre:?}"),
            }
            // Un événement ajouté après la reprise est livré exactement une fois.
            let mut o = std::fs::read(&wal).unwrap();
            let lsn_c = n + o.len() as u64;
            o.extend(trame(lsn_c, WalPayload::TxCommit { tx: 7 }));
            std::fs::write(&wal, &o).unwrap();
            let suivant = lot(flux
                .lire(Some(CurseurFlux {
                    lsn: lsn_saut,
                    empreinte: crc_a,
                }))
                .unwrap());
            assert_eq!(
                suivant.commits.iter().map(|c| c.tx).collect::<Vec<_>>(),
                vec![6, 7]
            );
        });
        let sortie = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(
            sortie.contains("ancre avancée sans troncature")
                && sortie.contains("attendu")
                && sortie.contains("lu"),
            "avertissement de saut non émis : {sortie}"
        );
    }

    #[test]
    fn queue_incomplete_n_avance_pas() {
        let td = tempfile::tempdir().unwrap();
        let wal = ecrire(td.path(), 1, vec![WalPayload::TxCommit { tx: 5 }]);
        let mut o = std::fs::read(&wal).unwrap();
        let t = trame(1 + o.len() as u64, WalPayload::TxCommit { tx: 6 });
        o.extend_from_slice(&t[..t.len() - 3]);
        std::fs::write(&wal, &o).unwrap();
        let l = lot(FluxCommits::new(&wal).lire(None).unwrap());
        assert_eq!(l.commits.len(), 1);
        assert!(matches!(l.arret, Arret::QueueIncomplete { .. }));
    }

    #[test]
    fn historique_tronque_est_une_resync_pas_un_saut() {
        let td = tempfile::tempdir().unwrap();
        let wal = ecrire(td.path(), 1, vec![WalPayload::TxCommit { tx: 5 }]);
        let l = lot(FluxCommits::new(&wal).lire(None).unwrap());
        let vieux = l.suivant;
        // Checkpoint : nouveau segment, base bien au-delà du curseur.
        let base2 = vieux.lsn + 4096;
        ecrire(td.path(), base2, vec![WalPayload::TxCommit { tx: 9 }]);
        match FluxCommits::new(&wal).lire(Some(vieux)).unwrap() {
            Lecture::Resync(r) => {
                assert_eq!(r.raison, RaisonResync::HistoriqueNonRetenu);
                assert_eq!(r.plus_ancien_retenu, base2);
            }
            autre => panic!("{autre:?}"),
        }
        // Segment contigu (base == curseur) : continuité, rien de perdu.
        ecrire(td.path(), vieux.lsn, vec![WalPayload::TxCommit { tx: 9 }]);
        let l3 = lot(FluxCommits::new(&wal).lire(Some(vieux)).unwrap());
        assert_eq!(l3.commits.len(), 1);
    }

    #[test]
    fn curseur_d_un_autre_journal_est_refuse() {
        let td = tempfile::tempdir().unwrap();
        let wal = ecrire(
            td.path(),
            1,
            vec![
                WalPayload::TxCommit { tx: 5 },
                WalPayload::TxCommit { tx: 6 },
            ],
        );
        let l = lot(FluxCommits::new(&wal).lire(None).unwrap());
        // Au-delà de la fin.
        let loin = CurseurFlux {
            lsn: l.suivant.lsn + 1000,
            empreinte: 1,
        };
        assert!(matches!(
            FluxCommits::new(&wal).lire(Some(loin)).unwrap(),
            Lecture::Resync(Resync {
                raison: RaisonResync::CurseurAuDelaDeLaFin,
                ..
            })
        ));
        // Au milieu d'une trame.
        let milieu = CurseurFlux {
            lsn: 1 + 10,
            empreinte: 0,
        };
        assert!(matches!(
            FluxCommits::new(&wal).lire(Some(milieu)).unwrap(),
            Lecture::Resync(Resync {
                raison: RaisonResync::CurseurNonAligne,
                ..
            })
        ));
        // Frontière valide mais empreinte d'une autre trame.
        let premier_fin = l.commits[0].fin;
        let faux = CurseurFlux {
            lsn: premier_fin,
            empreinte: 0xDEAD_BEEF,
        };
        assert!(matches!(
            FluxCommits::new(&wal).lire(Some(faux)).unwrap(),
            Lecture::Resync(Resync {
                raison: RaisonResync::CurseurPerime,
                ..
            })
        ));
    }

    #[test]
    fn abonne_confirme_apres_traitement_et_reemet_sinon() {
        let td = tempfile::tempdir().unwrap();
        let wal = ecrire(
            td.path(),
            1,
            vec![
                WalPayload::TxCommit { tx: 5 },
                WalPayload::TxCommit { tx: 6 },
            ],
        );
        let cur = td.path().join("abonne.cur");
        let mut a = AbonneDurable::ouvrir(&wal, &cur).unwrap();
        let l = lot(a.prochain().unwrap());
        assert_eq!(l.commits.len(), 2);
        // Crash avant confirmation : un nouvel abonné relit les deux.
        let b = AbonneDurable::ouvrir(&wal, &cur).unwrap();
        assert_eq!(lot(b.prochain().unwrap()).commits, l.commits);
        // Confirmation du premier seulement.
        let c0 = CurseurFlux {
            lsn: l.commits[0].fin,
            empreinte: 0,
        };
        // (l'empreinte exacte vient du lot : on confirme via `suivant` ci-dessous)
        let _ = c0;
        assert!(a.confirmer(l.suivant).unwrap());
        let c = AbonneDurable::ouvrir(&wal, &cur).unwrap();
        assert_eq!(c.curseur(), Some(l.suivant));
        assert!(lot(c.prochain().unwrap()).commits.is_empty());
        // Un curseur ne recule pas.
        assert!(
            !a.confirmer(CurseurFlux {
                lsn: 1,
                empreinte: 0
            })
            .unwrap()
        );
    }
}
