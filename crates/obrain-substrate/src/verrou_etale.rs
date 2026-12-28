//! Un verrou de lecture que plusieurs fils prennent sans se gêner.
//!
//! Prendre un `RwLock` en lecture écrit dans le verrou. Quand toutes les lectures passent par le
//! même, chaque fil arrache sa ligne de cache aux autres, et deux fils lisaient des nœuds au
//! rythme d'un seul.
//!
//! Ici, tant que personne n'écrit, chaque fil se compte dans sa case. Un écrivain prend le verrou
//! central, ferme les cases, et attend qu'elles se vident ; les lecteurs passent alors par le
//! verrou central, jusqu'à ce qu'ils aient été assez nombreux d'affilée pour rouvrir les cases.
//! Une suite d'écritures ne paie donc pas pour elles. (« BRAVO », Dice et Kogan, USENIX ATC 2019.)
//!
//! Et on attend un peu avant de s'endormir. Ces verrous se tiennent une ou deux microsecondes ;
//! endormir un fil puis le réveiller en prend dix ou vingt. Deux fils qui écrivaient des
//! propriétés y passaient les neuf dixièmes de leur temps.

// Le contrat d'un `RawRwLock` est `unsafe` ; ce module n'en fait que composer un existant.
#![allow(unsafe_code)]

use std::cell::Cell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::time::Duration;

use parking_lot::RawRwLock;
use parking_lot::lock_api::{self, GuardNoSend, RawRwLock as _};

pub(crate) type Verrou<T> = lock_api::RwLock<Etale, T>;
pub(crate) type Lecture<'a, T> = lock_api::RwLockReadGuard<'a, Etale, T>;
pub(crate) type Ecriture<'a, T> = lock_api::RwLockWriteGuard<'a, Etale, T>;

const CASES: usize = 32;

/// Combien de lectures sans écriture avant de rouvrir les cases. Les fermer coûte à l'écrivain
/// autant de lignes de cache qu'il y a de cases.
const CALME: u32 = 256;

/// Combien de temps retenter avant de s'endormir : quelques fois ce que ces verrous se tiennent.
const PATIENCE: Duration = Duration::from_micros(20);

/// Loin des autres : une ligne de cache, et celle que le processeur charge avec elle.
#[repr(align(128))]
struct Seul<T>(T);

/// Voir la documentation du module.
///
/// Les prises en lecture se comptent dans les cases et dans le verrou central. Un fil qui rend la
/// sienne la retire de sa case si elle n'est pas vide, du verrou central sinon : peu importe
/// laquelle, c'est leur somme qui dit combien lisent encore.
pub struct Etale {
    central: Seul<RawRwLock>,
    /// Les cases sont ouvertes. Ne passe à vrai que sous le verrou central.
    ouvertes: Seul<AtomicBool>,
    /// Les lectures passées par le verrou central depuis la dernière écriture, à peu près.
    depuis: AtomicU32,
    /// Allouées à la première ouverture : quatre Kio, qu'un verrou peu lu ne prend pas.
    cases: OnceLock<Box<[Seul<AtomicU32>; CASES]>>,
}

/// La case de ce fil, la même tant qu'il vit.
#[inline]
fn ici() -> usize {
    static SUIVANTE: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static MIENNE: Cell<usize> = const { Cell::new(usize::MAX) };
    }
    MIENNE.with(|m| {
        if m.get() == usize::MAX {
            m.set(SUIVANTE.fetch_add(1, Ordering::Relaxed) % CASES);
        }
        m.get()
    })
}

/// Retente `prendre` ; `false` : la patience est passée.
#[cold]
fn patienter(prendre: impl Fn() -> bool) -> bool {
    let debut = web_time::Instant::now();
    while debut.elapsed() < PATIENCE {
        for _ in 0..16 {
            std::hint::spin_loop();
        }
        if prendre() {
            return true;
        }
    }
    false
}

impl Etale {
    /// Se compte dans sa case, si elles sont ouvertes.
    #[inline]
    fn dans_ma_case(&self) -> bool {
        if !self.ouvertes.0.load(Ordering::Relaxed) {
            return false;
        }
        let Some(cases) = self.cases.get() else {
            return false;
        };
        // D'abord se compter, puis relire ; l'écrivain ferme, puis lit les comptes. L'un des
        // deux voit l'autre.
        cases[ici()].0.fetch_add(1, Ordering::SeqCst);
        if self.ouvertes.0.load(Ordering::SeqCst) {
            return true;
        }
        self.rendre();
        false
    }

    /// Retire une prise en lecture.
    #[inline]
    fn rendre(&self) {
        if let Some(cases) = self.cases.get() {
            let case = &cases[ici()].0;
            let mut n = case.load(Ordering::Relaxed);
            while n != 0 {
                match case.compare_exchange_weak(n, n - 1, Ordering::Release, Ordering::Relaxed) {
                    Ok(_) => return,
                    Err(vu) => n = vu,
                }
            }
        }
        // SAFETY: autant de prises que de retraits, et aucune ne reste dans la case de ce fil :
        // la sienne est au verrou central.
        unsafe { self.central.0.unlock_shared() }
    }

    /// Une lecture de plus par le verrou central, qui est tenu.
    #[inline]
    fn compter_le_calme(&self) {
        // Deux fils peuvent n'en compter qu'une : c'est un ordre de grandeur.
        let n = self.depuis.load(Ordering::Relaxed) + 1;
        if n < CALME {
            self.depuis.store(n, Ordering::Relaxed);
        } else {
            self.cases
                .get_or_init(|| Box::new([const { Seul(AtomicU32::new(0)) }; CASES]));
            self.ouvertes.0.store(true, Ordering::Release);
        }
    }

    fn vides(&self) -> bool {
        self.cases
            .get()
            .is_none_or(|cases| cases.iter().all(|c| c.0.load(Ordering::SeqCst) == 0))
    }

    /// Le verrou central est pris en écriture. Ferme les cases ; `true` si elles sont vides, ce
    /// qu'elles sont toujours quand personne ne les a rouvertes.
    #[inline]
    fn fermer(&self) -> bool {
        self.depuis.store(0, Ordering::Relaxed);
        if !self.ouvertes.0.load(Ordering::Relaxed) {
            return true;
        }
        self.ouvertes.0.store(false, Ordering::SeqCst);
        self.vides()
    }
}

// SAFETY: un écrivain tient le verrou central en écriture, et a vu les cases vides après les
// avoir fermées : aucune prise en lecture n'est en cours, et aucune ne commence tant qu'il le
// tient. Deux écrivains s'excluent par le verrou central.
unsafe impl lock_api::RawRwLock for Etale {
    #[allow(clippy::declare_interior_mutable_const)]
    const INIT: Self = Self {
        central: Seul(RawRwLock::INIT),
        ouvertes: Seul(AtomicBool::new(false)),
        depuis: AtomicU32::new(0),
        cases: OnceLock::new(),
    };

    // Le fil qui rend une lecture doit être celui qui l'a prise : il en a la case.
    type GuardMarker = GuardNoSend;

    #[inline]
    fn lock_shared(&self) {
        if self.dans_ma_case() {
            return;
        }
        let central = &self.central.0;
        if !central.try_lock_shared() && !patienter(|| central.try_lock_shared()) {
            central.lock_shared();
        }
        self.compter_le_calme();
    }

    #[inline]
    fn try_lock_shared(&self) -> bool {
        self.dans_ma_case() || self.central.0.try_lock_shared()
    }

    #[inline]
    unsafe fn unlock_shared(&self) {
        self.rendre();
    }

    #[inline]
    fn lock_exclusive(&self) {
        let central = &self.central.0;
        if !central.try_lock_exclusive() && !patienter(|| central.try_lock_exclusive()) {
            central.lock_exclusive();
        }
        if !self.fermer() && !patienter(|| self.vides()) {
            // Une longue lecture. Rien ne réveille l'écrivain : il repasse.
            while !self.vides() {
                std::thread::sleep(PATIENCE);
            }
        }
    }

    fn try_lock_exclusive(&self) -> bool {
        if !self.central.0.try_lock_exclusive() {
            return false;
        }
        if self.fermer() {
            return true;
        }
        // Des lectures sont encore dans les cases. Fermées, elles diraient au prochain écrivain
        // qu'il n'y en a plus.
        self.ouvertes.0.store(true, Ordering::Release);
        // SAFETY: pris à l'instant.
        unsafe { self.central.0.unlock_exclusive() }
        false
    }

    #[inline]
    unsafe fn unlock_exclusive(&self) {
        // SAFETY: l'écrivain le tient.
        unsafe { self.central.0.unlock_exclusive() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ouvre les cases.
    fn calmer<T>(verrou: &Verrou<T>) {
        for _ in 0..=CALME {
            drop(verrou.read());
        }
        // SAFETY: on ne fait que regarder.
        assert!(unsafe { verrou.raw() }.ouvertes.0.load(Ordering::SeqCst));
    }

    #[test]
    fn des_prises_imbriquees_d_avant_et_d_apres_l_ouverture_se_rendent_toutes() {
        let verrou: Verrou<u8> = Verrou::new(1);
        let avant = verrou.read();
        calmer(&verrou);
        let apres = verrou.read();
        assert!(verrou.try_write().is_none());
        // Rendues dans l'ordre inverse de celui qui les distinguerait.
        drop(avant);
        assert!(verrou.try_write().is_none());
        drop(apres);
        assert!(verrou.try_write().is_some());
        calmer(&verrou);
        *verrou.write() = 2;
        assert_eq!(*verrou.read(), 2);
    }

    #[test]
    fn un_essai_refuse_ne_laisse_pas_entrer_l_essai_suivant() {
        let verrou: Verrou<u8> = Verrou::new(1);
        calmer(&verrou);
        let lecture = verrou.read();
        for _ in 0..3 {
            assert!(verrou.try_write().is_none());
        }
        drop(lecture);
        assert!(verrou.try_write().is_some());
    }

    #[test]
    fn un_ecrivain_attend_une_longue_lecture() {
        let verrou: Verrou<u8> = Verrou::new(1);
        calmer(&verrou);
        let lecture = verrou.read();
        std::thread::scope(|s| {
            let ecrivain = s.spawn(|| *verrou.write() = 2);
            std::thread::sleep(Duration::from_millis(5));
            assert_eq!(*lecture, 1);
            assert!(!ecrivain.is_finished());
            drop(lecture);
        });
        assert_eq!(*verrou.read(), 2);
    }

    #[test]
    fn ecrivains_et_lecteurs_s_excluent() {
        // Deux entiers qui doivent toujours se lire égaux.
        let verrou: Verrou<(u64, u64)> = Verrou::new((0, 0));
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for i in 0..5_000 {
                        // Des calmes assez longs pour que les cases se rouvrent.
                        if i % 100 == 0 {
                            std::thread::sleep(Duration::from_micros(200));
                        }
                        let mut g = verrou.write();
                        g.0 += 1;
                        std::hint::spin_loop();
                        g.1 += 1;
                    }
                });
                s.spawn(|| {
                    for _ in 0..200_000 {
                        let g = verrou.read();
                        assert_eq!(g.0, g.1);
                    }
                });
            }
        });
        assert_eq!(*verrou.read(), (20_000, 20_000));
    }

    #[test]
    fn un_essai_echoue_tant_qu_un_autre_tient_et_ne_garde_rien() {
        let verrou: Verrou<u8> = Verrou::new(3);
        // Vingt lecteurs, de cases différentes, tour à tour.
        std::thread::scope(|s| {
            for _ in 0..20 {
                let (pris, attendre) = std::sync::mpsc::channel();
                let (rendre, fin) = std::sync::mpsc::channel::<()>();
                let verrou = &verrou;
                let fil = s.spawn(move || {
                    let g = verrou.read();
                    pris.send(()).unwrap();
                    fin.recv().unwrap();
                    *g
                });
                attendre.recv().unwrap();
                assert!(verrou.try_write().is_none());
                assert!(verrou.try_read().is_some());
                rendre.send(()).unwrap();
                assert_eq!(fil.join().unwrap(), 3);
                assert!(verrou.try_write().is_some());
            }
        });
        let ecrivain = verrou.write();
        std::thread::scope(|s| {
            s.spawn(|| assert!(verrou.try_read().is_none()));
        });
        drop(ecrivain);
        assert!(verrou.try_read().is_some());
    }
}
