//! Ne pas donner de disque à des zéros.
//!
//! Une colonne a une place par nœud, et peu de nœuds en remplissent la plupart : un type de
//! relation, une propriété longue n'en concernent souvent que quelques-uns. Le système de
//! fichiers laisse un trou où rien n'est écrit, tant que personne n'y écrit des zéros. Une base
//! réelle de 4 millions de nœuds en portait 5,3 Gio.

use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::Path;

use crate::file::ZoneFile;

/// Ce que le système de fichiers donne ou laisse en trou.
const BLOC: usize = 4096;

pub(crate) fn nul(octets: &[u8]) -> bool {
    (octets.chunks(64)).all(|c| c.iter().fold(0, |tout, o| tout | o) == 0)
}

/// Donne à `voir` ce que porte `zone` à partir de `debut`, par blocs, sans les blocs nuls ni
/// toucher aux pages d'un trou que le système de fichiers annonce.
pub(crate) fn pleins(zone: &ZoneFile, debut: usize, mut voir: impl FnMut(&[u8])) {
    let porte = zone.as_slice();
    let mut position = debut;
    while position < porte.len() {
        let bloc = &porte[position..porte.len().min(position + BLOC)];
        if !nul(bloc) {
            voir(bloc);
            position += BLOC;
            continue;
        }
        // Demandé au premier bloc nul seulement : un appel système par trou.
        let suite = usize::try_from(zone.fin_du_trou(position as u64)).unwrap_or(porte.len());
        position += BLOC.max((suite - position) / BLOC * BLOC);
    }
}

/// Copie `source` sur `cible`, sans toucher aux blocs qui disent déjà la même chose.
pub(crate) fn poser(cible: &mut [u8], source: &[u8]) {
    debug_assert_eq!(cible.len(), source.len());
    for (cible, source) in cible.chunks_mut(BLOC).zip(source.chunks(BLOC)) {
        if cible != source {
            cible.copy_from_slice(source);
        }
    }
}

/// Met `cible` à zéro, sans toucher aux blocs qui y sont.
pub(crate) fn effacer(cible: &mut [u8]) {
    for bloc in cible.chunks_mut(BLOC) {
        if !nul(bloc) {
            bloc.fill(0);
        }
    }
}

/// Copie un fichier. S'il porte plus d'un huitième de zéros, la copie a des trous à leur place ;
/// sinon c'est celle du système, qui sait parfois ne rien écrire du tout.
pub(crate) fn copier(source: &Path, destination: &Path) -> std::io::Result<()> {
    let mut fichier = File::open(source)?;
    let mut zeros = 0;
    par_tranches(&mut fichier, |_, tranche| {
        zeros += tranche.chunks(BLOC).filter(|b| nul(b)).count() as u64 * BLOC as u64;
        Ok(())
    })?;
    let etat = fichier.metadata()?;
    if zeros <= etat.len() / 8 {
        return std::fs::copy(source, destination).map(drop);
    }
    fichier.rewind()?;
    let mut copie = File::create_new(destination)?;
    copie.set_len(etat.len())?;
    par_tranches(&mut fichier, |debut, tranche| {
        let mut position = debut;
        for bloc in tranche.chunks(BLOC) {
            if !nul(bloc) {
                copie.seek(SeekFrom::Start(position))?;
                copie.write_all(bloc)?;
            }
            position += bloc.len() as u64;
        }
        Ok(())
    })?;
    copie.set_permissions(etat.permissions())
}

/// Lit `fichier` par tranches d'un nombre entier de blocs, la dernière peut-être plus courte.
fn par_tranches(
    fichier: &mut File,
    mut f: impl FnMut(u64, &[u8]) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut tranche = vec![0; 256 * BLOC];
    let mut debut = 0;
    loop {
        let mut lus = 0;
        while lus < tranche.len() {
            match fichier.read(&mut tranche[lus..])? {
                0 => break,
                n => lus += n,
            }
        }
        if lus == 0 {
            return Ok(());
        }
        f(debut, &tranche[..lus])?;
        debut += lus as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poser_et_effacer_rendent_les_memes_octets_qu_une_copie() {
        let source: Vec<u8> = (0..20_000_usize)
            .map(|i| {
                if (i / 5000).is_multiple_of(2) {
                    (i % 251) as u8
                } else {
                    0
                }
            })
            .collect();
        for avant in [0, 7] {
            let mut cible = vec![avant; source.len()];
            poser(&mut cible, &source);
            assert_eq!(cible, source);
            effacer(&mut cible);
            assert!(nul(&cible));
        }
    }

    #[test]
    fn les_blocs_pleins_sont_tous_vus_a_leur_place_et_eux_seuls() {
        let rep = tempfile::tempdir().unwrap();
        // Un en-tête, puis des places de seize octets.
        let mut zone = ZoneFile::open_or_create(&rep.path().join("z")).unwrap();
        zone.grow_to(64 + 3000 * BLOC as u64 + 48).unwrap();
        let places = [0, 1, 700, 701, 300_000, (3000 * BLOC + 48) / 16 - 1];
        for (n, place) in places.iter().enumerate() {
            zone.as_slice_mut()[64 + place * 16] = n as u8 + 1;
        }
        let (mut vus, mut octets) = (Vec::new(), 0);
        pleins(&zone, 64, |bloc| {
            octets += bloc.len();
            vus.extend(
                bloc.as_chunks::<16>()
                    .0
                    .iter()
                    .map(|p| p[0])
                    .filter(|o| *o != 0),
            );
        });
        assert_eq!(vus, [1, 2, 3, 4, 5, 6]);
        assert!(octets <= places.len() * BLOC, "{octets}");
        pleins(&zone, 1 << 30, |_| panic!("rien après la fin"));
    }

    /// APFS donne du disque à tout ce qui est entre deux pages écrites : une colonne presque
    /// vide y est pleine de zéros, que rien n'annonce.
    #[test]
    fn des_zeros_ecrits_ne_se_redemandent_pas_bloc_par_bloc() {
        let rep = tempfile::tempdir().unwrap();
        let chemin = rep.path().join("substrate.blobcol.node.0001.idx");
        let mut octets = vec![0; 2000 * BLOC];
        octets[1999 * BLOC] = 7;
        std::fs::write(&chemin, octets).unwrap();
        let zone = ZoneFile::open_or_create(&chemin).unwrap();
        crate::file::TROUS_DEMANDES.with(|n| n.set(0));
        let mut vus = 0;
        pleins(&zone, 0, |bloc| vus += usize::from(bloc[0]));
        assert_eq!(vus, 7);
        let demandes = crate::file::TROUS_DEMANDES.with(std::cell::Cell::get);
        assert!(demandes <= 2, "{demandes} fois");
    }

    /// Écrites par une projection, par une autre ou dans le fichier, sans que rien ne les ait
    /// rendues au disque : aucune page n'est dans un trou annoncé.
    #[test]
    #[cfg(unix)]
    fn un_trou_annonce_ne_cache_rien_de_ce_qui_est_ecrit() {
        use std::os::unix::fs::FileExt as _;
        const PAGES: usize = 1 << 18;
        let rep = tempfile::tempdir().unwrap();
        let chemin = rep.path().join("substrate.veccol.node.0001.f32.768");
        let mut zone = ZoneFile::open_or_create(&chemin).unwrap();
        zone.grow_to((PAGES * BLOC) as u64).unwrap();
        let mut autre = ZoneFile::open_or_create(&chemin).unwrap();
        let fichier = File::options().write(true).open(&chemin).unwrap();
        let mut hasard = 7_usize;
        let ecrites: Vec<usize> = (0..90)
            .map(|n| {
                hasard = (hasard * 1_103_515_245 + 12_345) % (1 << 31);
                let page = hasard % PAGES;
                match n % 3 {
                    0 => zone.as_slice_mut()[page * BLOC + 9] = 1,
                    1 => autre.as_slice_mut()[page * BLOC + 9] = 1,
                    _ => fichier
                        .write_all_at(&[1], (page * BLOC + 9) as u64)
                        .unwrap(),
                }
                page
            })
            .collect();
        for page in ecrites {
            let position = (page * BLOC) as u64;
            assert_eq!(zone.fin_du_trou_releve(position), position, "page {page}");
            assert_eq!(zone.fin_du_trou(position), position, "page {page}");
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let en_trou = (0..PAGES as u64)
                .filter(|p| zone.fin_du_trou_releve(p * BLOC as u64) != p * BLOC as u64)
                .count();
            // macOS a pu donner du disque à ce qui est entre deux pages.
            println!("{en_trou} pages de trous sur {PAGES}");
            #[cfg(target_os = "linux")]
            assert!(en_trou > PAGES / 2, "{en_trou}");
        }
        // Ce qui s'est écrit depuis le relevé se redemande.
        zone.as_slice_mut()[5 * BLOC] = 1;
        zone.oublier_les_trous();
        assert_eq!(zone.fin_du_trou_releve(5 * BLOC as u64), 5 * BLOC as u64);
    }

    #[test]
    fn creuser_rend_les_zeros_et_garde_tout_le_reste() {
        let rep = tempfile::tempdir().unwrap();
        let chemin = rep.path().join("substrate.blobcol.node.0001.idx");
        std::fs::write(&chemin, []).unwrap();
        let mut zone = ZoneFile::open_or_create(&chemin).unwrap();
        // Des zéros écrits, une valeur au milieu, et une fin qui ne tombe pas juste.
        let mut octets = vec![0; (4 << 20) + 5];
        octets[(2 << 20) + 3] = 7;
        *octets.last_mut().unwrap() = 8;
        zone.grow_to(octets.len() as u64).unwrap();
        std::fs::write(&chemin, &octets).unwrap();
        assert_eq!(
            zone.creuser(8 << 20),
            0,
            "peu de disque pris : on n'y touche pas"
        );
        let rendus = zone.creuser(1 << 20);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(rendus > 3 << 20, "{rendus}");
        assert!(zone.as_slice() == octets);
        assert!(std::fs::read(&chemin).unwrap() == octets);
        zone.as_slice_mut()[1 << 20] = 9;
        assert_eq!(zone.creuser(1 << 20), 0, "déjà creusée");
        zone.msync().unwrap();
        drop(zone);
        octets[1 << 20] = 9;
        assert!(std::fs::read(&chemin).unwrap() == octets);
    }

    #[test]
    fn une_copie_a_les_memes_octets_trous_ou_non() {
        let rep = tempfile::tempdir().unwrap();
        let plein = vec![3; 3 * BLOC + 5];
        let creux = [vec![0; 300 * BLOC], vec![9; 10], vec![0; 40 * BLOC]].concat();
        for (nom, octets) in [("plein", plein), ("creux", creux), ("vide", Vec::new())] {
            let (source, copie) = (rep.path().join(nom), rep.path().join(format!("{nom}2")));
            std::fs::write(&source, &octets).unwrap();
            copier(&source, &copie).unwrap();
            assert_eq!(std::fs::read(&copie).unwrap(), octets, "{nom}");
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt as _;
            let disque = |nom: &str| rep.path().join(nom).metadata().unwrap().blocks() * 512;
            assert!(disque("creux") > 300 * BLOC as u64);
            assert!(disque("creux2") <= 4 * BLOC as u64, "{}", disque("creux2"));
        }
    }
}
