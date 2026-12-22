//! Horloge hybride (HLC) pour la convergence CRDT des écritures partagées (#334).
//!
//! Chaque écriture de propriété sera estampillée d'une [`Estampille`]
//! (composante physique + compteur logique). Deux estampilles forment un ordre
//! total : toute écriture qui a *observé* une estampille distante en porte une
//! strictement supérieure, ce qui permet de décider la dernière écriture
//! gagnante (LWW) au rejeu, quel que soit l'ordre de réception.
use serde::{Deserialize, Serialize};

/// Une estampille HLC : `physique` (micros depuis l'époque) puis `logique`
/// (compteur pour départager des événements à la même composante physique).
/// L'ordre est d'abord par `physique`, puis par `logique`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Estampille {
    pub physique: i64,
    pub logique: u32,
}

/// État d'une horloge hybride locale (une par écrivain).
#[derive(Debug, Clone, Copy, Default)]
pub struct HorlogeHybride {
    physique: i64,
    logique: u32,
}

/// Horloge murale en millis depuis l'époque, portable. Sur wasm32 (`SystemTime`
/// indisponible), on rend 0 : l'horloge hybride dégénère en horloge de Lamport
/// (compteur monotone), suffisante en mono-processus navigateur.
pub fn horloge_murale_millis() -> i64 {
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }
    #[cfg(target_arch = "wasm32")]
    {
        0
    }
}

impl Estampille {
    /// Encode en u64 pour le stockage on-disk : 48 bits de `physique` (positif,
    /// millis) + 16 bits de `logique`. Suffit pour la convergence LWW.
    pub fn pack(self) -> u64 {
        ((self.physique.max(0) as u64) << 16) | (self.logique as u64 & 0xFFFF)
    }

    pub fn depaqueter(v: u64) -> Self {
        Estampille {
            physique: (v >> 16) as i64,
            logique: (v & 0xFFFF) as u32,
        }
    }

    /// Plus grande composante physique que `pack` conserve (48 bits de millis).
    pub const PHYSIQUE_MAX: i64 = (1 << 48) - 1;

    /// Les 2²⁰ dernières millisecondes représentables (dix-sept minutes, vers
    /// l'an 10889) sont tenues pour indominables. La marge laisse 2³⁶ tops
    /// logiques avant le bout de la plage : une horloge qui a observé la
    /// dernière estampille admise ne peut pas en sortir en écrivant.
    const MARGE_INDOMINABLE: i64 = 1 << 20;

    /// Une horloge peut-elle suivre cette estampille sans sortir de la plage
    /// que `pack` conserve ? Faux pour une estampille au bout de la plage —
    /// `u64::MAX` dépaqueté, par exemple : corrompue ou forgée, jamais écrite
    /// par une horloge murale.
    pub fn est_observable(self) -> bool {
        self.physique <= Self::PHYSIQUE_MAX - Self::MARGE_INDOMINABLE
    }
}

impl HorlogeHybride {
    pub fn nouvelle() -> Self {
        Self::default()
    }

    /// Progression locale (événement d'écriture). `physique_instant` est
    /// l'horloge murale du moment, injectée pour rendre les tests déterministes.
    pub fn maintenant(&mut self, physique_instant: i64) -> Estampille {
        let plafond = physique_instant.max(self.physique);
        if plafond == self.physique {
            // L'horloge murale n'a pas dépassé notre dernière composante : on
            // avance le compteur logique pour garantir la stricte croissance.
            self.logique += 1;
            if self.logique > 0xFFFF {
                // Débordement du compteur logique (16 bits on-disk) : report
                // sur la composante physique pour préserver la croissance.
                self.physique += 1;
                self.logique = 0;
            }
        } else {
            self.physique = plafond;
            self.logique = 0;
        }
        Estampille {
            physique: self.physique,
            logique: self.logique,
        }
    }

    /// Observation d'une estampille distante (réception). L'horloge locale est
    /// portée strictement au-delà du distant : toute écriture ultérieure dominera.
    ///
    /// EXCEPTION (#500) : une estampille au bout de la plage représentable
    /// ([`Estampille::est_observable`]) n'est PAS observée. La suivre porterait
    /// l'horloge hors des 48 bits que `pack` conserve : les estampilles
    /// suivantes seraient tronquées, et chaque écriture de la session perdrait
    /// contre celles d'avant, sur toutes les clés. L'appelant qui doit dominer
    /// une telle estampille le constate en comparant celle qu'il obtient
    /// ensuite, et refuse.
    pub fn observer(&mut self, distant: Estampille, physique_instant: i64) {
        if !distant.est_observable() {
            return;
        }
        let plafond = physique_instant.max(self.physique).max(distant.physique);
        if plafond == self.physique && plafond == distant.physique {
            self.logique = self.logique.max(distant.logique) + 1;
        } else if plafond == distant.physique {
            self.logique = distant.logique + 1;
        } else if plafond == self.physique {
            self.logique += 1;
        } else {
            self.logique = 0;
        }
        self.physique = plafond;
        if self.logique > 0xFFFF {
            self.physique += 1;
            self.logique = 0;
        }
    }

    pub fn derniere(&self) -> Estampille {
        Estampille {
            physique: self.physique,
            logique: self.logique,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Estampille, HorlogeHybride};

    #[test]
    fn maintenant_est_strictement_croissant_a_physique_fixe() {
        let mut h = HorlogeHybride::nouvelle();
        let a = h.maintenant(1_000);
        let b = h.maintenant(1_000);
        let c = h.maintenant(1_000);
        assert!(
            a < b && b < c,
            "même composante physique, logique croissante"
        );
        assert_eq!((a.physique, a.logique), (1_000, 0));
        assert_eq!((b.physique, b.logique), (1_000, 1));
        assert_eq!((c.physique, c.logique), (1_000, 2));
    }

    #[test]
    fn maintenant_reinitialise_le_logique_quand_la_physique_avance() {
        let mut h = HorlogeHybride::nouvelle();
        h.maintenant(1_000);
        h.maintenant(1_000);
        let e = h.maintenant(2_000);
        assert_eq!((e.physique, e.logique), (2_000, 0));
    }

    #[test]
    fn observer_puis_maintenant_domine_une_estampille_en_avance() {
        // Racine du flake #452 : une estampille persistée EN AVANCE (pair au
        // clock plus rapide, ou horloge murale reculée) doit être OBSERVÉE
        // avant la prochaine écriture pour que l'effet la domine strictement.
        let distant = Estampille {
            physique: 5_000,
            logique: 3,
        };
        let mut h = HorlogeHybride::nouvelle();
        // Horloge murale reculée (0) : sans observation, `maintenant(0)`
        // rendrait (0, 0), inférieur au distant.
        h.observer(distant, 0);
        let effet = h.maintenant(0);
        assert!(
            effet > distant,
            "l'observation doit faire dominer {distant:?}, reçu {effet:?}"
        );
    }

    #[test]
    fn debordement_logique_reporte_sur_la_physique() {
        let mut h = HorlogeHybride::nouvelle();
        h.maintenant(1_000);
        // Pousse le compteur logique jusqu'au plafond 16 bits on-disk.
        for _ in 0..0xFFFF {
            h.maintenant(1_000);
        }
        let avant = h.derniere();
        assert_eq!((avant.physique, avant.logique), (1_000, 0xFFFF));
        // Une écriture de plus déborde : la physique avance, le logique retombe.
        let apres = h.maintenant(1_000);
        assert_eq!((apres.physique, apres.logique), (1_001, 0));
        assert!(
            apres.pack() > avant.pack(),
            "monotonie préservée au débordement du compteur logique"
        );
    }

    #[test]
    fn observer_porte_l_horloge_au_dela_du_distant() {
        let mut h = HorlogeHybride::nouvelle();
        h.maintenant(1_000);
        let distant = Estampille {
            physique: 5_000,
            logique: 7,
        };
        h.observer(distant, 1_000);
        // La prochaine écriture locale doit dominer strictement le distant.
        let e = h.maintenant(1_000);
        assert!(e > distant, "l'écriture post-observation domine le distant");
        assert_eq!(e.physique, 5_000);
    }

    /// #500 — une estampille au bout de la plage représentable n'emporte pas
    /// l'horloge. `u64::MAX` dépaqueté vaut (2⁴⁸ − 1, 0xFFFF) : la suivre
    /// porterait la composante physique à 2⁴⁸, que `pack` tronque à zéro.
    /// Avant #500 l'horloge suivait, et l'estampille d'après valait 1.
    #[test]
    fn observer_ignore_une_estampille_au_bout_de_la_plage() {
        let mut h = HorlogeHybride::nouvelle();
        let avant = h.maintenant(1_000);
        let indominable = Estampille::depaqueter(u64::MAX);
        assert!(!indominable.est_observable());
        h.observer(indominable, 1_000);
        assert_eq!(h.derniere(), avant, "l'horloge ne doit pas avoir bougé");
        let apres = h.maintenant(1_000);
        assert!(
            apres.pack() > avant.pack(),
            "les estampilles suivantes restent croissantes une fois stockées"
        );
        assert!(
            apres.pack() < indominable.pack(),
            "et l'appelant voit qu'il ne domine pas"
        );
    }

    /// La frontière : la dernière estampille admise est suivie, et l'horloge
    /// garde de la marge ; celle d'après est ignorée.
    #[test]
    fn est_observable_s_arrete_a_la_marge() {
        let derniere_admise = Estampille {
            physique: Estampille::PHYSIQUE_MAX - (1 << 20),
            logique: 0xFFFF,
        };
        let premiere_refusee = Estampille {
            physique: derniere_admise.physique + 1,
            logique: 0,
        };
        assert!(derniere_admise.est_observable());
        assert!(!premiere_refusee.est_observable());

        let mut h = HorlogeHybride::nouvelle();
        h.observer(derniere_admise, 1_000);
        let suivante = h.maintenant(1_000);
        assert!(suivante > derniere_admise);
        assert!(suivante.physique <= Estampille::PHYSIQUE_MAX);
        assert!(suivante.pack() > derniere_admise.pack());
        assert_eq!(Estampille::depaqueter(suivante.pack()), suivante);
    }

    #[test]
    fn ordre_total_physique_puis_logique() {
        let a = Estampille {
            physique: 1,
            logique: 9,
        };
        let b = Estampille {
            physique: 2,
            logique: 0,
        };
        let c = Estampille {
            physique: 2,
            logique: 1,
        };
        assert!(a < b && b < c);
        assert_eq!(c.max(a), c);
    }

    #[test]
    fn derniere_rend_la_derniere_estampille() {
        let mut h = HorlogeHybride::nouvelle();
        assert_eq!(
            h.derniere(),
            Estampille {
                physique: 0,
                logique: 0
            }
        );
        let e = h.maintenant(1_000);
        assert_eq!(h.derniere(), e);
    }

    #[test]
    fn estampille_pack_depaquete_roundtrip() {
        let e = Estampille {
            physique: 1_725_000_000,
            logique: 0xABCD,
        };
        let paquet = e.pack();
        assert_eq!(Estampille::depaqueter(paquet), e);
        // la borne basse : physique nul et logique nul
        let nulle = Estampille {
            physique: 0,
            logique: 0,
        };
        assert_eq!(Estampille::depaqueter(nulle.pack()), nulle);
    }

    #[test]
    fn estampille_serialise_et_deserialise() {
        let e = Estampille {
            physique: 42,
            logique: 7,
        };
        let octets =
            bincode::serde::encode_to_vec(e, bincode::config::standard()).expect("sérialisation");
        let (d, _): (Estampille, usize) =
            bincode::serde::decode_from_slice(&octets, bincode::config::standard())
                .expect("désérialisation");
        assert_eq!(d, e);
    }

    #[test]
    fn observer_branche_egalite_physique() {
        let mut h = HorlogeHybride::nouvelle();
        h.maintenant(1_000);
        let distant = Estampille {
            physique: 1_000,
            logique: 5,
        };
        h.observer(distant, 500);
        // plafond == self.physique == distant.physique : logique = max(0, 5) + 1.
        assert_eq!(
            h.derniere(),
            Estampille {
                physique: 1_000,
                logique: 6
            }
        );
    }

    #[test]
    fn observer_branche_self_en_avance() {
        let mut h = HorlogeHybride::nouvelle();
        h.maintenant(1_000);
        h.maintenant(1_000);
        let distant = Estampille {
            physique: 500,
            logique: 9,
        };
        h.observer(distant, 500);
        // plafond == self.physique (local en avance) : logique += 1.
        assert_eq!(
            h.derniere(),
            Estampille {
                physique: 1_000,
                logique: 2
            }
        );
    }

    #[test]
    fn observer_quand_le_mur_est_en_avance_reinitialise_le_logique() {
        let mut h = HorlogeHybride::nouvelle();
        h.maintenant(1_000);
        h.maintenant(1_000);
        let distant = Estampille {
            physique: 1_000,
            logique: 3,
        };
        // physique_instant (2_000) dépasse self et distant : plafond == physique_instant.
        h.observer(distant, 2_000);
        assert_eq!(
            h.derniere(),
            Estampille {
                physique: 2_000,
                logique: 0
            }
        );
    }

    #[test]
    fn observer_reporte_le_debordement_sur_la_physique() {
        let mut h = HorlogeHybride::nouvelle();
        h.maintenant(1_000);
        let distant = Estampille {
            physique: 1_000,
            logique: 0xFFFF,
        };
        h.observer(distant, 500);
        // plafond == self.physique == distant.physique : logique = max(0, 0xFFFF) + 1,
        // soit 0x10000 — débordement : la physique avance, le logique retombe à 0.
        assert_eq!(
            h.derniere(),
            Estampille {
                physique: 1_001,
                logique: 0
            }
        );
    }

    #[test]
    fn deux_ecrivains_qui_s_observent_convergent() {
        let mut x = HorlogeHybride::nouvelle();
        let mut y = HorlogeHybride::nouvelle();
        // x écrit, y l'observe, puis chacun écrit : l'estampille de x domine y,
        // et réciproquement — un ordre total unique émerge.
        let x1 = x.maintenant(1_000);
        y.observer(x1, 900);
        let y1 = y.maintenant(1_000);
        x.observer(y1, 1_100);
        let x2 = x.maintenant(1_100);
        assert!(x2 > y1, "x a observé y1 et écrit après");
    }
}
