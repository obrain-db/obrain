//! Ce qu'un test journalise.
//!
//! `tracing` décide au premier passage par un événement si quelqu'un l'écoute, et s'en
//! souvient. Tant que le processus n'a qu'un abonné, il ne le demande qu'à celui du fil qui
//! passe. Si c'est le fil d'un autre test, sans abonné, l'événement se tait pour tous, et le
//! test qui l'attend échoue. [`Journal::ecouter`] enregistre donc deux abonnés : `tracing`
//! les interroge alors tous, quel que soit le fil.

use std::fmt::Write;
use std::sync::{Arc, Mutex};

/// Les événements reçus : leur niveau, puis leur message et leurs champs.
#[derive(Clone, Default)]
pub(crate) struct Journal(Arc<Mutex<Vec<(tracing::Level, String)>>>);

impl Journal {
    /// Joue `f`, et retient ce que ce fil journalise.
    pub(crate) fn ecouter<T>(&self, f: impl FnOnce() -> T) -> T {
        let journal = tracing::Dispatch::new(self.clone());
        let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
        tracing::dispatcher::with_default(&journal, f)
    }

    pub(crate) fn contient(&self, niveau: tracing::Level, extrait: &str) -> bool {
        (self.tout().iter()).any(|(n, texte)| *n == niveau && texte.contains(extrait))
    }

    pub(crate) fn tout(&self) -> Vec<(tracing::Level, String)> {
        self.0.lock().unwrap().clone()
    }
}

struct Texte(String);

impl tracing::field::Visit for Texte {
    fn record_debug(&mut self, champ: &tracing::field::Field, valeur: &dyn std::fmt::Debug) {
        if champ.name() == "message" {
            self.0.insert_str(0, &format!("{valeur:?}"));
        } else {
            write!(self.0, " {}={valeur:?}", champ.name()).unwrap();
        }
    }
}

impl tracing::Subscriber for Journal {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, evenement: &tracing::Event<'_>) {
        let mut texte = Texte(String::new());
        evenement.record(&mut texte);
        let niveau = *evenement.metadata().level();
        self.0.lock().unwrap().push((niveau, texte.0));
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// Un autre fil, sans abonné, passe le premier par l'événement.
#[test]
fn un_evenement_deja_vu_par_un_autre_fil_se_lit_encore() {
    fn avertir() {
        tracing::warn!(n = 3, "attention");
    }
    let journal = Journal::default();
    journal.ecouter(|| {
        std::thread::scope(|fils| {
            fils.spawn(avertir);
        });
        avertir();
    });
    assert_eq!(
        journal.tout(),
        [(tracing::Level::WARN, "attention n=3".to_string())]
    );
    assert!(journal.contient(tracing::Level::WARN, "attention"));
    assert!(!journal.contient(tracing::Level::ERROR, "attention"));
}

/// Un événement émis dans un span est retenu comme les autres.
#[test]
fn un_evenement_se_lit_dans_un_span() {
    let journal = Journal::default();
    journal.ecouter(|| {
        let span = tracing::info_span!("travail", n = tracing::field::Empty);
        span.record("n", 3);
        span.follows_from(span.id());
        span.in_scope(|| tracing::error!("panne"));
    });
    assert_eq!(
        journal.tout(),
        [(tracing::Level::ERROR, "panne".to_string())]
    );
}
