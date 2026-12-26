//! Décoder ce qui vient du disque.

/// La plus grande taille qu'un contenu décodé peut annoncer. Sans borne, bincode réserve
/// d'avance la longueur qu'il lit : quelques octets altérés dans une chaîne faisaient paniquer
/// le lecteur, « capacity overflow ». Les longueurs que le format écrit tiennent sur 32 bits.
pub(crate) const TAILLE_MAX: usize = if usize::BITS > 32 {
    u32::MAX as usize
} else {
    1 << 30
};
