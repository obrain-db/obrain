//! Les documents d'un terme, serrés.
//!
//! Un index tient en mémoire autant de publications que de mots différents par document : c'est
//! presque toute sa taille. Chacune prenait douze octets (document, fréquence, longueur du
//! document) dans un `Vec` qui double ; elle en prend un ou deux ici. Un document se dit par son
//! écart au précédent, et la longueur se lit dans l'index, où elle est une fois.

/// Un document qui porte le terme, et combien de fois.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Publication {
    pub doc: u32,
    pub freq: u32,
}

/// Les publications d'un terme, par document croissant.
#[derive(Debug, Clone, Default)]
pub(super) struct Liste {
    /// Pour chacune : l'écart au document précédent, doublé, avec un bit qui dit « une seule
    /// fois » ; sinon la fréquence ensuite. Sept bits par octet, le plus petit d'abord.
    octets: Vec<u8>,
    combien: u32,
    dernier: u32,
}

fn ecrire(octets: &mut Vec<u8>, mut n: u64) {
    while n >= 0x80 {
        octets.push(n as u8 | 0x80);
        n >>= 7;
    }
    octets.push(n as u8);
}

#[inline]
fn lire(octets: &[u8], place: &mut usize) -> u64 {
    let premier = octets[*place];
    *place += 1;
    if premier < 0x80 {
        return u64::from(premier);
    }
    let (mut n, mut decalage) = (u64::from(premier & 0x7f), 7);
    loop {
        let octet = octets[*place];
        *place += 1;
        n |= u64::from(octet & 0x7f) << decalage;
        if octet < 0x80 {
            return n;
        }
        decalage += 7;
    }
}

impl Liste {
    /// `doc` vient après tous ceux de la liste.
    pub fn ajouter(&mut self, Publication { doc, freq }: Publication) {
        debug_assert!(self.combien == 0 || doc > self.dernier);
        debug_assert!(freq > 0);
        let ecart = u64::from(doc - self.dernier) << 1;
        if freq == 1 {
            ecrire(&mut self.octets, ecart | 1);
        } else {
            ecrire(&mut self.octets, ecart);
            ecrire(&mut self.octets, u64::from(freq));
        }
        self.dernier = doc;
        self.combien += 1;
    }

    pub fn len(&self) -> usize {
        self.combien as usize
    }

    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = Publication> + '_ {
        let (mut place, mut doc) = (0, 0);
        std::iter::from_fn(move || {
            if place == self.octets.len() {
                return None;
            }
            let ecart = lire(&self.octets, &mut place);
            doc += (ecart >> 1) as u32;
            let freq = if ecart & 1 == 1 {
                1
            } else {
                lire(&self.octets, &mut place) as u32
            };
            Some(Publication { doc, freq })
        })
    }

    /// Ce qu'elle prend hors d'elle-même.
    pub fn octets(&self) -> usize {
        self.octets.capacity()
    }
}

impl FromIterator<Publication> for Liste {
    fn from_iter<T: IntoIterator<Item = Publication>>(publications: T) -> Self {
        let mut liste = Self::default();
        for p in publications {
            liste.ajouter(p);
        }
        liste.octets.shrink_to_fit();
        liste
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn une_liste_rend_ce_qu_on_y_met() {
        let mut graine = 11u64;
        let mut hasard = |n: u64| {
            graine = graine.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(1);
            (graine >> 33) % n
        };
        for _ in 0..200 {
            let (mut doc, mut mises) = (0u32, Vec::new());
            for rang in 0..hasard(300) {
                let ecart = match hasard(4) {
                    0 => hasard(40_000_000),
                    1 => hasard(200),
                    _ => hasard(4),
                } as u32;
                doc += ecart + u32::from(rang > 0);
                let freq = [1, 1, 2, 127, 128, u32::MAX][hasard(6) as usize];
                mises.push(Publication { doc, freq });
            }
            let liste: Liste = mises.iter().copied().collect();
            assert_eq!(liste.iter().collect::<Vec<_>>(), mises);
            assert_eq!(liste.len(), mises.len());
        }
        let bord = Publication {
            doc: u32::MAX,
            freq: u32::MAX,
        };
        let liste: Liste = [bord].into_iter().collect();
        assert_eq!(liste.iter().collect::<Vec<_>>(), [bord]);
    }
}
