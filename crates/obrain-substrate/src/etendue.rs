//! Étendues physiques à une frontière durable (#605). Les réservations
//! bornent la recherche. Seuls les octets effectivement écrits comptent.

use crate::dict::EtenduesEcrites;
use crate::error::SubstrateResult;
use crate::file::{SubstrateFile, Zone, ZoneFile};
use crate::record::{EdgeRecord, NodeRecord};
use crate::wal::{WalPayload, WalRecord};
use crate::wal_io::{WalWriter, lire_ancre_durable};

/// Le checkpoint synchronise toutes les zones. Le flush synchronise le
/// cache du Writer, parfois incomplet après un rejeu ou un import.
pub(crate) enum ZonesSynchronisees<'a> {
    Checkpoint,
    Flush {
        noeuds: Option<&'a ZoneFile>,
        aretes: Option<&'a ZoneFile>,
    },
}

/// Sous la garde des zones du Writer, après synchronisation. En l'absence
/// de cache (checkpoint), toutes les zones ont déjà été synchronisées.
pub(crate) fn mesurer(
    sub: &SubstrateFile,
    zones: ZonesSynchronisees<'_>,
    bornes: (u64, u64),
    wal: &WalWriter,
) -> SubstrateResult<EtenduesEcrites> {
    let fin = |mut projection: Option<&ZoneFile>,
               zone: Zone,
               taille: usize,
               borne: u64|
     -> SubstrateResult<u64> {
        // Une autre poignée peut avoir agrandi une zone puis être partie.
        // Si toute la réservation tient dans le cache, inutile de sonder.
        if let Some(z) = projection
            && borne > z.len() / taille as u64
            && std::fs::metadata(z.path())?.len() > z.len()
        {
            projection = None;
        }
        let fichier;
        let z = if let Some(z) = projection {
            z
        } else {
            let Some(z) = sub.open_zone_existante(zone)? else {
                return Ok(0);
            };
            if matches!(zones, ZonesSynchronisees::Flush { .. }) {
                z.msync()?;
                z.fsync()?;
            }
            fichier = z;
            &fichier
        };
        let capacite = z.as_slice().len() / taille;
        let fin = capacite.min(usize::try_from(borne).unwrap_or(usize::MAX));
        // Le slot 0 est une sentinelle. Une réservation vide est à zéro.
        // Un slot supprimé peut encore être la dernière écriture.
        let dernier = (1..fin).rev().find(|&slot| {
            let record = &z.as_slice()[slot * taille..(slot + 1) * taille];
            record.iter().any(|&octet| octet != 0)
        });
        Ok(dernier.map_or(0, |i| i as u64 + 1))
    };
    let (noeuds, aretes) = match zones {
        ZonesSynchronisees::Checkpoint => (None, None),
        ZonesSynchronisees::Flush { noeuds, aretes } => (noeuds, aretes),
    };
    Ok(EtenduesEcrites {
        noeuds: fin(noeuds, Zone::Nodes, NodeRecord::SIZE, bornes.0)?,
        aretes: fin(aretes, Zone::Edges, EdgeRecord::SIZE, bornes.1)?,
        ancre_wal: wal.ancre(),
        fin_wal: wal.offset(),
    })
}

impl EtenduesEcrites {
    /// Le reçu atteste une longueur minimale, jamais l'identité ni le
    /// contenu des enregistrements.
    pub(crate) fn a_jour(self, wal: &WalWriter) -> bool {
        let Some(ancre) = lire_ancre_durable(wal.path()) else {
            return false;
        };
        if self.ancre_wal != ancre.ancre
            || self.ancre_wal != wal.ancre()
            || self.fin_wal < ancre.plancher
        {
            return false;
        }
        let Some(reste) = wal.offset().checked_sub(self.fin_wal) else {
            return false;
        };
        if reste == 0 {
            return true;
        }
        // Un flush propre ajoute un NoOp de commit sans réécrire le dict.
        // On borne cette vérification pour garder l'ouverture en O(1).
        if reste > 4096 {
            return false;
        }
        let Ok(fichier) = crate::es::ouvrir_journal_lecture_seule(wal.path()) else {
            return false;
        };
        let mut fin = vec![0; reste as usize];
        if fichier.lire_a(self.fin_wal, &mut fin).is_err() {
            return false;
        }
        let mut trames = fin.as_slice();
        while !trames.is_empty() {
            let Ok((trame, n)) = WalRecord::decode(trames) else {
                return false;
            };
            if !trame.is_commit() || !matches!(trame.payload, WalPayload::NoOp) {
                return false;
            }
            trames = &trames[n..];
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use crate::{DictSnapshot, SubstrateStore};
    use obrain_core::graph::GraphStoreMut as _;

    #[test]
    fn echec_msync_ne_publie_pas_les_etendues() {
        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().join("kb");
        let s = SubstrateStore::create(&chemin).unwrap();
        let lire = || {
            DictSnapshot::load(&chemin.join("substrate.dict"))
                .unwrap()
                .etendues
                .unwrap()
        };
        s.create_node(&["N"]);
        s.flush().unwrap();
        let avant = lire();
        let n = s.create_node(&["N"]);
        crate::writer::armer_echec_msync("substrate.nodes");
        assert!(s.flush().is_err());
        assert!(crate::writer::echec_msync_a_tire());
        assert_eq!(lire(), avant);
        s.flush().unwrap();
        assert_eq!(lire().noeuds, n.0 + 1);
    }
}
