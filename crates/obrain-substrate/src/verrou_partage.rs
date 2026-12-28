//! ── UN MOT PARTAGÉ QUI N'A QU'UN DÉTENTEUR, ET QUI SURVIT À SA MORT ─────────
//!
//! Zéro : libre. Sinon, le jeton du processus qui le tient
//! ([`jeton_du_processus`](crate::borne_allocation::jeton_du_processus)).
//!
//! Un détenteur vivant garde son mot, si longtemps qu'il soit préempté : un délai ne
//! distingue pas « mort » de « lent ». Le mot n'est repris que sur preuve de mort (pid
//! disparu, zombie, ou réattribué à un processus démarré après lui).

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::borne_allocation::{jeton_du_processus, processus_mort};

/// Comment le mot a été obtenu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Prise {
    Libre,
    /// Un autre le tenait, il l'a rendu.
    Attendue,
    /// Son détenteur est mort en le tenant : ce qu'il protège est peut-être à moitié fait.
    Reprise,
}

/// Prend le mot, en attendant qu'il se libère.
pub(crate) fn prendre(mot: &AtomicU64) -> Prise {
    let jeton = jeton_du_processus();
    let mut tours: u32 = 0;
    loop {
        let Err(courant) = mot.compare_exchange(0, jeton, Ordering::AcqRel, Ordering::Acquire)
        else {
            return if tours == 0 {
                Prise::Libre
            } else {
                Prise::Attendue
            };
        };
        // `wrapping_add` : à saturation, la preuve de vie ne serait plus jamais demandée.
        tours = tours.wrapping_add(1);
        // Un aller-retour noyau : pas avant 64 tours, et au plus tous les 64.
        if tours > 64
            && tours.is_multiple_of(64)
            && processus_mort(courant)
            && mot
                .compare_exchange(courant, jeton, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            return Prise::Reprise;
        }
        if tours < 64 {
            std::hint::spin_loop();
        } else if tours < 256 {
            std::thread::yield_now();
        } else {
            std::thread::sleep(Duration::from_micros(100));
        }
    }
}

/// Rend le mot, s'il est encore à nous.
pub(crate) fn rendre(mot: &AtomicU64) {
    let _ = mot.compare_exchange(
        jeton_du_processus(),
        0,
        Ordering::Release,
        Ordering::Relaxed,
    );
}
