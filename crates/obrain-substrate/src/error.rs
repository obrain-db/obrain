//! Error types for the substrate crate.

use thiserror::Error;

/// Classification structurée d'une incohérence membres/poids d'engramme.
///
/// Trois familles disjointes, matchables sans décoder un message textuel :
/// - [`EngramIncoherence::PoidsNonLies`] — état pondéré NON QUALIFIÉ (legacy
///   positionnel 0x76) : la cardinalité coïncide avec celle des membres mais
///   aucune identité n'est enregistrée ; réassocier par position serait faux.
/// - [`EngramIncoherence::EmpreinteDivergente`] — poids liés à d'AUTRES
///   membres (empreinte en contradiction avec les membres courants) :
///   corruption d'association.
/// - [`EngramIncoherence::CardinaliteIncoherente`] — incohérence STRUCTURELLE
///   membres↔poids : les longueurs comptables diffèrent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngramIncoherence {
    /// Poids non liés (legacy positionnel) : `membres` membres et autant de
    /// poids, mais aucune empreinte d'identité enregistrée.
    PoidsNonLies { membres: usize },
    /// Poids liés à d'autres membres : l'empreinte stockée ne correspond pas
    /// à celle des membres courants.
    EmpreinteDivergente {
        /// Empreinte lue en tête de la zone des poids.
        empreinte_stockee: u64,
        /// Empreinte recalculée depuis les membres courants.
        empreinte_attendue: u64,
    },
    /// Cardinalité incohérente : `membres` membres, `poids` poids lus.
    CardinaliteIncoherente { membres: usize, poids: usize },
}

impl std::fmt::Display for EngramIncoherence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PoidsNonLies { membres } => write!(
                f,
                "poids non liés (legacy positionnel) : {membres} membres, {membres} poids \
                 sans empreinte — réassociation par position refusée"
            ),
            Self::EmpreinteDivergente {
                empreinte_stockee,
                empreinte_attendue,
            } => write!(
                f,
                "les poids sont liés à d'autres membres (empreinte {empreinte_stockee:#016x} \
                 != {empreinte_attendue:#016x})"
            ),
            Self::CardinaliteIncoherente { membres, poids } => write!(
                f,
                "cardinalité incohérente : {membres} membres, {poids} poids"
            ),
        }
    }
}

#[derive(Debug, Error)]
pub enum SubstrateError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid magic — not a substrate file")]
    BadMagic,

    #[error("unsupported format version {0} (expected {1})")]
    UnsupportedVersion(u32, u32),

    #[error("schema CRC mismatch: claimed {claimed:#x}, actual {actual:#x}")]
    SchemaCrcMismatch { claimed: u32, actual: u32 },

    /// L'index simplicial ne peut pas être publié dans un état partiel.
    #[error("reconstruction de l'incidence simpliciale impossible : {0}")]
    ReconstructionIncidence(#[source] Box<SubstrateError>),

    #[error("WAL encode failed: {0}")]
    WalEncode(String),

    /// Un append WAL a échoué (la trame n'est pas au journal) et l'erreur n'a
    /// pas encore été levée par un flush complet réussi : durabilité refusée.
    #[error("échec d'append WAL non réparé — un flush complet doit réussir : {0}")]
    EchecAppendWal(String),

    #[error("WAL decode failed: {0}")]
    WalDecode(String),

    #[error("WAL short read: needed {needed} bytes, got {got}")]
    WalShortRead { needed: usize, got: usize },

    #[error("WAL frame invalid: {0}")]
    WalBadFrame(String),

    /// ── UN OPCODE INCONNU N'EST NI UNE CORRUPTION NI UNE FRONTIÈRE DE CRASH ─
    ///
    /// Une frame COMPLÈTE, à CRC valide (le CRC couvre l'octet `kind`), dont
    /// le `kind` n'est pas dans la table de CE binaire : elle a été écrite par
    /// un binaire PLUS RÉCENT, et tout ce qui la suit lui est illisible.
    /// Jusqu'au 2026-11-07 elle sortait en `WalBadFrame`, que le rejeu
    /// confondait avec une queue déchirée : la base s'ouvrait sur un préfixe,
    /// des tombstones se posaient sur un rejeu tronqué, et le checkpoint
    /// suivant TRONQUAIT le WAL — perte définitive des frames postérieures.
    ///
    /// Cette variante existe pour que l'ouverture REFUSE, en nommant l'opcode
    /// et l'offset, sans rien écrire. `offset` est absolu dans
    /// `substrate.wal` (posé par l'itérateur ; `WalRecord::decode`, qui ne
    /// voit qu'une tranche, le met à 0).
    #[error(
        "opcode WAL inconnu {kind:#04X} à l'offset {offset} : ce WAL a été écrit par une \
         version plus récente ; rouvrir avec cette version ou checkpointer avant de rétrograder"
    )]
    WalOpcodeInconnu { kind: u8, offset: u64 },

    /// ── BASE HÉRITÉE EN ÉCRITURE PARTAGÉE : REFUS NOMMÉ ─────────────────────
    ///
    /// Un sidecar du régime hérité (`substrate.props`, `substrate.edge_props`,
    /// `substrate.extedges`) porte des données. Ces données vivent dans l'état
    /// LOCAL du processus (DashMap) et sont réécrites au flush depuis lui : un
    /// second écrivain partagé les écraserait ou les perdrait en silence. La
    /// garantie v0.0.1 ne couvre que nœuds et arêtes sans propriété, donc
    /// `open_shared_write` refuse, sans rien écrire.
    #[error(
        "base héritée : le sidecar `{sidecar}` porte des données, et l'écriture partagée \
         n'est pas garantie sur ce régime (propriétés perdues ou écrasées entre \
         processus) ; migrer la base vers le format v2, ou l'ouvrir en exclusif"
    )]
    BaseHeritee { sidecar: String },

    /// ── LECTURE SEULE : UNE MUTATION EST REFUSÉE, PAS EXÉCUTÉE ──────────────
    ///
    /// La base a été ouverte par `open_read_only`. Cette session ne modifie
    /// aucun octet d'aucun fichier : toute opération qui écrirait (append WAL,
    /// flush, checkpoint, publication d'un dictionnaire, d'un index, d'un
    /// catalogue, suppression d'un fichier) rend cette erreur AVANT d'agir.
    #[error(
        "base ouverte en lecture seule : {operation} est refusé — cette session ne \
         modifie aucun fichier ; rouvrez la base en écriture pour le faire"
    )]
    LectureSeule { operation: String },

    /// ── LECTURE SEULE : L'OUVERTURE ELLE-MÊME EST REFUSÉE ───────────────────
    ///
    /// La base est dans un état qu'une ouverture en lecture seule ne sait pas
    /// servir SANS ÉCRIRE (format antérieur à migrer, fichier de verrou absent,
    /// sidecar hérité à migrer, zone à consolider). Plutôt que d'écrire en
    /// douce, l'ouverture échoue et dit quoi lancer. Rien n'a été modifié.
    #[error("ouverture en lecture seule refusée : {raison}")]
    LectureSeuleRefusee { raison: String },

    #[error("WAL CRC mismatch: claimed {claimed:#x}, actual {actual:#x}")]
    WalCrcMismatch { claimed: u32, actual: u32 },

    /// ── UN TROU DE ZÉROS N'EST NI UNE FIN NI UNE FRONTIÈRE DE CRASH ───────
    ///
    /// Une plage d'octets NULS suivie de DONNÉES, au milieu du WAL. Le lecteur
    /// s'arrêtait dessus en la confondant avec une fin de fichier (pré-allocation)
    /// ou avec une queue déchirée (frontière de crash) : dans les deux cas le
    /// rejeu s'arrêtait SANS LE DIRE, et tout ce qui suivait le trou était perdu
    /// en silence — indiscernable d'une absence.
    ///
    /// Cette variante existe pour que le fait soit NOMMÉ, avec ses bornes, et
    /// pour qu'aucune réparation ne puisse tronquer à l'aveugle des frames
    /// valides situées APRÈS le trou.
    #[error(
        "WAL : TROU de {longueur} octets nuls à l'offset {offset}, suivi de données — \
         ce n'est ni une fin de fichier pré-allouée ni une frontière de crash : le \
         rejeu s'arrête ICI et le dit (ne tronquez pas, resynchronisez)"
    )]
    WalTrou { offset: u64, longueur: u64 },

    /// ── UNE FRAME QU'UN SEUL `write` NE PEUT PAS POSER D'UN BLOC ──────────
    ///
    /// Au-delà de `MAX_RW_COUNT` (~1 Gio sur Linux), le noyau écrit une frame en
    /// PLUSIEURS fois. Un `write_all` rejoué après un `EINTR`/`ENOSPC` partiel
    /// fabriquerait donc une frame HYBRIDE (en-tête d'un record, corps d'un
    /// autre) : indécodable, et pire, indiscernable d'une frontière de crash. On
    /// refuse à l'encodage plutôt que d'espérer.
    #[error(
        "frame WAL de {taille} octets > {max} : au-delà, un seul write ne suffit plus \
         et la frame deviendrait HYBRIDE (déchirée au milieu). Refus à l'encodage"
    )]
    WalFrameTropGrande { taille: usize, max: usize },

    /// ── ÉCRITURE COURTE : LA FRAME A ÉTÉ DÉCHIRÉE, ET ON L'A ANNULÉE ────
    ///
    /// Le disque a accepté `ecrits` octets sur `demandes` (quota atteint en plein
    /// milieu de la frame). La frame partielle a été RETIRÉE par troncature à
    /// `position` : la queue du WAL est propre, et l'append a échoué proprement
    /// plutôt que de laisser une frame hybride.
    #[error(
        "écriture WAL COURTE : {ecrits} octets écrits sur {demandes} (disque plein ?) — \
         frame partielle ANNULÉE par troncature à l'offset {position}, la queue est propre"
    )]
    WalEcritureCourte {
        ecrits: usize,
        demandes: usize,
        position: u64,
    },

    /// ── LA QUEUE EST DÉCHIRÉE ET N'A PAS PU ÊTRE RÉPARÉE ─────────────────
    ///
    /// L'annulation d'une écriture courte a elle-même échoué (ou une queue
    /// déchirée a été trouvée à l'ouverture) : écrire à la suite produirait des
    /// frames que plus aucun lecteur ne verrait, puisque le rejeu s'arrête sur la
    /// déchirure. On refuse donc TOUT append, en le disant, jusqu'à
    /// [`crate::wal_io::WalWriter::reparer_queue`].
    #[error(
        "queue du WAL déchirée ({raison}) : append REFUSÉ tant qu'elle n'est pas \
         réparée — appelez `WalWriter::reparer_queue()` (le rejeu s'arrête sur la \
         déchirure, donc tout append ultérieur serait invisible à la relecture)"
    )]
    WalQueueAPreparer { raison: String },

    /// ── PHASE B, PIÈCE 1 : LE CHECKPOINTEUR EST ÉLU, ET CE N'EST PAS NOUS ──
    ///
    /// Un checkpoint inter-processus n'est sûr que s'il est UNIQUE : l'avance
    /// d'ancre et la troncature ne sont pas atomiques l'une par rapport à
    /// l'autre, et deux checkpointeurs concurrents feraient recouvrir les LSN du
    /// nouveau segment sur ceux du précédent (chacun avançant l'ancre de SA
    /// mesure). Le fence `<wal>.chk` (flock exclusif non bloquant) désigne LE
    /// checkpointeur ; ce refus dit qu'un pair le détient.
    ///
    /// Ce n'est PAS une panne : le WAL n'a rien perdu, il n'a simplement pas
    /// été tronqué. L'appelant automatique (`checkpoint_si_wal_trop_gros`) le
    /// traite comme un « rien à faire » ; l'appelant EXPLICITE le lit comme
    /// « un autre checkpointe, réessayez ».
    #[error(
        "checkpoint NON ÉLU : un autre processus détient le fence {fence} — rien n'a été \
         tronqué (l'avance d'ancre et la troncature ne sont pas atomiques l'une par \
         rapport à l'autre : deux checkpointeurs feraient recouvrir les LSN du nouveau \
         segment sur ceux du précédent)"
    )]
    CheckpointNonElu { fence: String },

    /// ── MP-8 : LE CHECKPOINT NE TRONQUE PAS AU-DELÀ D'UNE TRANSACTION EN VOL ──
    ///
    /// Une déclaration `TxNoeudEnAttente` / `TxAreteEnAttente` dont la
    /// transaction n'est pas scellée (ni `TxCommit`, ni suppression) est encore
    /// nécessaire au rejeu d'un processus qui pourrait être mort. Tronquer le
    /// WAL la ferait disparaître : ses entités, déjà dans les zones, seraient
    /// publiées à la réouverture. Le checkpoint est donc REFUSÉ, le WAL intact.
    #[error(
        "checkpoint DIFFÉRÉ : la transaction {tx} n'est pas scellée, et sa déclaration est \
         au décalage {offset} du WAL — rien n'a été tronqué. La troncature reprendra quand \
         cette transaction sera scellée ou abandonnée"
    )]
    CheckpointDiffere { offset: u64, tx: u64 },

    /// ── #499 : LA TRONCATURE NE PASSE PAS UN ÉCRIVAIN NON EXCLU ─────────────
    ///
    /// `WalWriter::truncate` mesure la taille du segment, puis le jette. Entre les
    /// deux, un écrivain d'un AUTRE processus peut appender et ACQUITTER un
    /// commit : sa frame serait jetée avec le segment alors que l'ancre publiée
    /// (`base + taille mesurée`) ne la couvre pas — le flux de commits répondrait
    /// « à jour » sans `Resync` (mesuré, `flux_retention_gate`). Tant que la chaîne
    /// de réservation partagée n'a pas été FERMÉE à exactement la taille mesurée,
    /// l'exclusion n'est pas prouvée : rien n'est publié, rien n'est tronqué.
    #[error(
        "troncature du WAL DIFFÉRÉE : exclusion des écrivains non prouvée ({raison}) — \
         taille mesurée {taille}, tête de réservation {tete}. Rien n'a été tronqué"
    )]
    TroncatureDifferee {
        taille: u64,
        tete: u64,
        raison: &'static str,
    },

    /// ── PHASE B, PIÈCE 1 : LA FRAME A ÉTÉ DÉTRUITE, PUIS ENCORE ───────────
    ///
    /// Un checkpoint d'un AUTRE processus a tronqué le WAL entre notre lecture de
    /// la fin et notre `write` : la frame a été emportée. C'est RÉCUPÉRABLE (on
    /// relit l'ancre, on recale la position, on réécrit) — mais seulement un
    /// nombre BORNÉ de fois. Cette variante nomme l'épuisement des reprises :
    /// sans elle, on boucherait indéfiniment sur un store où un pair checkpoint à
    /// chaque append, et l'appelant croirait à un blocage.
    #[error(
        "frame WAL détruite {essais} fois de suite par une troncature CONCURRENTE \
         (dernière position {position}) : reprises épuisées — le WAL est sain, \
         l'enregistrement n'a pas été posé"
    )]
    WalTroncatureConcurrente { essais: u32, position: u64 },

    #[error("substrate file out of space (array capacity exhausted)")]
    OutOfSpace,

    #[error("node id out of bounds: {0}")]
    NodeOutOfBounds(u32),

    #[error("edge id out of bounds: {0}")]
    EdgeOutOfBounds(u64),

    /// Chantier SlotRemappable (revue adversariale #2, 2026-08-24) — une
    /// repermutation de slots a ete ANNONCEE (`pending`) sans jamais etre
    /// CONFIRMEE (`committed`). Le processus est mort entre la premiere
    /// mutation de zone et la barriere de durabilite : les zones noeuds /
    /// aretes peuvent etre intactes, a moitie permutees ou entierement
    /// permutees, et RIEN de l'exterieur ne les distingue.
    ///
    /// Cette variante existe pour une seule raison : le canal `Err` de
    /// `replay_from` signifie historiquement « le WAL a ete tronque par une
    /// panne, c'est normal, on ouvre quand meme ». Y injecter « les donnees
    /// sont indeterminees, n'ouvrez pas » sans variante distincte, c'est
    /// garantir que le refus soit avale un etage plus haut. Voir
    /// `SubstrateStore::from_substrate`.
    /// ── LE MESSAGE FAIT PARTIE DU MECANISME DE SURETE ──
    ///
    /// Il ne dit pas seulement « je refuse » : il ACHEMINE l'operateur
    /// vers le seul chemin sur. La version precedente renvoyait vers une
    /// variable d'environnement qui effacait l'annonce a l'aveugle — et
    /// la revue a prouve que cela corrompt quand la barriere avait ete
    /// franchie. Un refus qui oriente vaut infiniment mieux qu'un refus
    /// qui bloque.
    ///
    /// La consigne vit dans le `Display` et non dans un `tracing::error!`
    /// precisement pour qu'une assertion puisse l'exiger.
    ///
    /// (Revue #5) Le nom de la commande n'est plus un LITTERAL JUMEAU : il
    /// est interpole depuis `slot_remap::COMMANDE_REPARATION`, et un test
    /// du CLI verifie que cette constante designe bien la sous-commande
    /// clap REELLE. Avant, renommer la sous-commande laissait ce message
    /// envoyer l'operateur vers `error: unrecognized subcommand` — la
    /// troisieme consigne morte de la meme famille.
    #[error(
        "repermutation epoch {epoch} annoncee sans confirmation : l'etat des zones \
         noeuds/aretes est INDETERMINE (intact, a moitie permute, ou entierement \
         permute — rien ne les distingue). Ouvrir la base servirait des reponses \
         potentiellement fausses, avec des CRC valides. NE DEVINEZ PAS : lancez \
         `{commande} {base} --dry-run`, qui etablit ce qui est observable et dit ce \
         qu'il ferait SANS RIEN MODIFIER ; puis, seulement si le diagnostic est \
         concluant, `{commande} --apply` sur ce meme diagnostic.",
        commande = crate::slot_remap::COMMANDE_REPARATION
    )]
    RepermutationIndeterminee {
        epoch: u32,
        /// Chemin de la base concernee — sans lui, la consigne ne serait
        /// pas actionnable sur un processus qui monte plusieurs bases
        /// (les graphes nommes enfants sont montes dans le meme
        /// processus, chacun avec son compteur d'epoch reparti a 1).
        base: String,
    },

    /// Revue #3 (2026-08-24) — la zone `substrate.remap.epoch` est
    /// PRESENTE mais ne se relit pas : magic, version ou CRC.
    ///
    /// Cette zone est l'ORACLE de tout le mecanisme de repermutation.
    /// Jusqu'ici elle echouait EN MODE OUVERT : la moindre anomalie la
    /// faisait relire comme `default()`, donc `committed = 0`, donc le
    /// cas 3 du bras `HilbertRepermuteV2` re-appliquait la permutation
    /// sur des zones DEJA permutees, avec des CRC valides et sans un mot.
    /// Un octet suffisait.
    ///
    /// Le vecteur n'est PAS une corruption de bit improbable : la
    /// constante `REMAP_EPOCH_VERSION` vaut deja 2, donc une version 1 a
    /// existe. Toute montee de version ferait relire TOUTE base comme
    /// `default()`. C'est un evenement PLANIFIE, pas un accident.
    ///
    /// Distinguer ABSENTE (legitime : base jamais repermutee) de
    /// PRESENTE-MAIS-ILLISIBLE (jamais legitime) est exactement ce que
    /// fait `slot_remap::lire_etat_epoch`.
    #[error(
        "zone d'epoch de repermutation illisible ({raison}) : c'est l'ORACLE dont depend \
         toute la protection contre la double application d'une permutation. La lire \
         comme neuve ferait re-permuter des zones deja permutees, avec des CRC valides \
         et sans aucun symptome. La base n'est PAS ouverte. Restaurez la zone \
         substrate.remap.epoch depuis une sauvegarde, ou reconstruisez la base."
    )]
    EpoqueRemapIllisible { raison: String },

    /// Catch-all for in-crate invariants that don't deserve a bespoke
    /// variant. Used by higher-level components (e.g. the label registry)
    /// when they need to surface a structured error without widening the
    /// public error API.
    #[error("substrate invariant violated: {0}")]
    Internal(String),
    /// ── LECTURE D'UN ÉTAT D'ENGRAMME INCOHÉRENT : REFUS NOMMÉ ───────────
    ///
    /// Les poids d'un engramme sont liés à l'IDENTITÉ des membres (empreinte
    /// 64 bits), pas à leur position. Un écrivain qui mute les membres sans
    /// réécrire les poids (chemin « membres seuls », 0x70) laisse une
    /// empreinte périmée dans la zone des poids ; réassocier les poids PAR
    /// POSITION ferait hériter silencieusement à un membre nouveau le poids
    /// d'un membre disparu. La lecture refuse donc, en nommant la cause, au
    /// lieu de réassocier en silence.
    #[error(
        "engram {engram_id} : état membres/poids incohérent ({incoherence}) — lecture refusée \
         (pas de réassociation par position)"
    )]
    EngramIncoherent {
        engram_id: u16,
        incoherence: EngramIncoherence,
    },

    /// ── ÉCRIRE DES POIDS SEULS EST IMPOSSIBLE EN V4 ───────────────────────
    ///
    /// `Writer::set_engram_weights` est l'ancienne porte « poids seuls » (0x76,
    /// forme NON LIÉE, sans empreinte). Sous V4, les poids sont liés à
    /// l'IDENTITÉ des membres : écrire des poids sans membres recréerait un
    /// état pondéré non qualifié que la lecture refuse ensuite. La porte
    /// REFUSE donc, au lieu d'écrire en silence.
    #[error(
        "engram {engram_id} : `set_engram_weights` (poids seuls, non liés) est impossible en V4 \
         — les poids sont liés à l'identité des membres ; utiliser `set_engram_state(membres, \
         poids)`"
    )]
    PoidsNonLiesImpossiblesEnV4 { engram_id: u16 },

    /// Une référence de tentative ne peut pas être ATTRIBUÉE en l'état — cas
    /// nommé : le chemin de préparation différée, où l'estampille n'existe
    /// qu'à la matérialisation. Refus explicite et matchable : jamais une
    /// estampille anticipée, jamais un `None` silencieux.
    #[error("référence de tentative non attribuable : {raison}")]
    ReferenceNonAttribuable { raison: String },

    /// (jalon 3) Un principal est DEJA pose sur ce handle de store. Le
    /// principal est immuable une fois pose — pas de re-pose, pas
    /// d'effacement (la lecon du `access_context` mutable : une identite
    /// qui peut changer apres coup n'est pas une garantie). Pour lire sous
    /// une autre identite, ouvrez un autre handle.
    #[error(
        "principal deja pose sur ce store (tenant {existant}) : le principal est \
         immuable une fois pose — ouvrez un autre handle pour une autre identite"
    )]
    PrincipalDejaPose { existant: u32 },

    /// (jalon 3) La valeur ne peut pas devenir une portee de lecture :
    /// `u32::MAX` est la sentinelle A5 « non migre », invisible de tous.
    /// L'accepter comme principal la rendrait visible d'elle-meme —
    /// l'inverse exact du fail-closed.
    #[error("tenant {0} irrecevable comme principal (sentinelle non-migre reservee)")]
    PrincipalIrrecevable(u32),

    /// ── UNE TÊTE DE CHAÎNE POINTE SUR UNE PAGE RÉSERVÉE JAMAIS ÉCRITE ─────
    ///
    /// `append_entry_inner` lit la page de tête (`read_page(h)`). Quand cette
    /// page est en magic 0 (jamais écrite) MAIS que son index est SOUS la
    /// frontière d'allocation (`BorneAllocation::pages_props` / miroir local),
    /// ce n'est PAS une valeur parasite de base héritée — celles-ci tombent
    /// AU-DESSUS de la frontière, puisque la frontière est par construction le
    /// premier index jamais alloué. C'est une page RÉSERVÉE qu'aucun écrivain
    /// n'a jamais remplie : un écrivain tué (`kill -9`) entre la réservation
    /// (`reserver_et_avancer`) et l'écriture, ou un `flush` qui a synchronisé
    /// les têtes avant la zone de propriétés.
    ///
    /// Traiter cette tête comme ABSENTE (sémantique 19/08) allouait une page
    /// neuve SANS chaînage sur l'ancienne : toute la chaîne antérieure devenait
    /// inatteignable, en silence (le journal était en `debug!`). On refuse
    /// donc, en le nommant — rien n'est écrit, la chaîne antérieure reste
    /// intacte. L'appelant de plus haut niveau (`set_node_property`) compte le
    /// refus (`v2_appends_refuses`) et replie sur la DashMap : la valeur n'est
    /// pas perdue, et le refus devient VISIBLE au lieu d'une perte muette.
    #[error(
        "tête de chaîne de propriétés INEXPLOITABLE : la page {page} du propriétaire \
         {demandeur} est en magic 0 sous la frontière d'allocation {frontiere} — page \
         RÉSERVÉE mais jamais écrite (écrivain tué, ou flush ayant synchronisé les têtes \
         avant la zone de propriétés). Repartir sur une page neuve sans chaînage rendrait \
         la chaîne antérieure inatteignable en silence : refus nommé, rien n'est écrit"
    )]
    TeteInexploitable {
        page: u32,
        demandeur: u32,
        frontiere: u32,
    },

    /// ── PUBLICATION REFUSÉE : LE DOMAINE A ÉTÉ FORKÉ DEPUIS LA PRÉPARATION ──
    ///
    /// Une transformation a CAPTURÉ l'identité de DOMAINE de la base à la
    /// PRÉPARATION (`domaine.id`, #334). Si un AUTRE processus a fork le
    /// domaine entre-temps, le domaine PERSISTANT a changé : publier sous
    /// l'ancienne origine produirait un commit fantôme — une confirmation
    /// qu'aucun résolveur au domaine courant n'accepterait (la garde de
    /// `resoudre_reference` la rendrait indéterminée). Refus net, rien n'est
    /// écrit.
    #[error(
        "publication refusée : le domaine a été fork depuis la préparation \
         (préparé sous {prepare_sous:#x}, courant {courant:#x}) — pas de commit fantôme"
    )]
    DomaineForke { prepare_sous: u128, courant: u128 },

    /// ── RESTAURATION CONTINUE REFUSÉE : L'IMAGE NE PORTE PAS L'IDENTITÉ ───
    ///
    /// Une restauration DÉCLARÉE CONTINUE (`instantane::restaurer_continue`)
    /// exige que l'image transporte la paire `domaine.id` + `domaine.init`
    /// (identité persistée cohérente). Si elle ne la porte pas (instantané pris
    /// PENDANT un fork — la paire en cours de réécriture est exclue, cf.
    /// `file::zone_names`), restaurer produirait une base ÉPHÉMÈRE : la
    /// continuité d'origine serait perdue SILENCIEUSEMENT. Refus explicite —
    /// l'appelant choisit entre une restauration sans continuité (`restaurer`)
    /// ou le rétablissement d'une identité par migration legacy explicite.
    #[error(
        "restauration continue refusée : l'instantané ne porte pas la paire \
         domaine.id + domaine.init (continuité d'origine indisponible) — \
         restaurer sans continuité, ou matérialiser une identité explicitement"
    )]
    ContinuiteIndisponible,

    /// Le parcours a ete INTERROMPU par une annulation cooperative.
    ///
    /// N'est PAS une erreur de stockage : rien n'est corrompu, rien n'a
    /// echoue. C'est le seul moyen pour un balayage interruptible de dire
    /// « je n'ai pas fini » — sans cette variante, un parcours tronque
    /// rendrait un resultat PARTIEL indiscernable d'un resultat complet,
    /// ce qui transformerait une annulation en fausse reponse.
    #[error("scan cancelled")]
    Cancelled,
}

impl From<obrain_common::utils::cancel::Cancelled> for SubstrateError {
    fn from(_: obrain_common::utils::cancel::Cancelled) -> Self {
        SubstrateError::Cancelled
    }
}

pub type SubstrateResult<T> = Result<T, SubstrateError>;
