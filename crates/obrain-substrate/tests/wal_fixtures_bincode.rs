//! Fixture d'octets WAL figés : garde que l'ordre bincode de la fin de
//! `WalPayload` ne bouge pas.
//!
//! RAISON D'ÊTRE. `WalRecord::decode` sélectionne la variante par L'INDICE
//! BINCODE DU PAYLOAD (l'octet `kind` de l'en-tête n'est QUE validé par
//! `WalKind::from_u8`). Retirer ou insérer une variante au milieu de
//! `WalPayload` décalerait les indices de TOUTES les variantes suivantes, et
//! rendrait illisibles les frames déjà écrites par les binaires précédents.
//! Un roundtrip du jour (encode + decode avec le binaire courant) ne détecte
//! PAS ce décalage : il reste vert, même après un retrait.
//!
//! Ce fichier gèle les octets EXACTS de quatre frames, produits une seule
//! fois par la révision b8eea17d8fa8c9e9c1181878006923b2d15db8e7 (origin/main,
//! 2026-11-28, PR #443, AVANT tout changement de ce lot), via un émetteur
//! jetable `zz_emit_once.rs` ensuite supprimé. Le test les décode avec le
//! binaire courant et vérifie que la bonne variante est reconstruite. Si une
//! variante de la fin de l'enum est retirée ou déplacée, au moins une des
//! fixtures suivantes rougira — c'est exactement ce que la règle gravée dans
//! `wal.rs` doit garder.
//!
//! Les trois fixtures qui comptent sont PropSetVersioned (0x75, réservée),
//! EngramWeightsSet (0x76, émise en production) et EngramStateSet (0x77,
//! émise en production). TxAnnulee (0x5A) sert de point d'ancrage, pour
//! exclure une dérive globale du format (en-tête, CRC, bincode fixint).
//!
//! VOIR AUSSI : #decision:bb1efb08-a31d-47e2-84cc-d8cc5ee0da28, note
//! gotcha critique 8bc63396-31e6-4888-a784-39ae4d251b93.

use obrain_substrate::wal::{WalPayload, WalRecord};

/// Décode une fixture hex ; renvoie la variante et le nombre d'octets
/// consommés. Panique nommément si la fixture ne décode pas : c'est ce
/// qu'on veut, car cela signifie que le format a changé.
fn decoder_hex(hex: &str) -> (WalPayload, usize) {
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex valide"))
        .collect::<Vec<_>>();
    let (rec, used) = WalRecord::decode(&bytes).unwrap_or_else(|e| {
        panic!(
            "fixture d'octets WAL non décodable par le binaire courant : {e:?}. \
             Une variante a probablement été retirée ou déplacée dans `WalPayload` \
             (encodage bincode PAR INDICE). Voir `wal.rs` / `WalKind::PropSetVersioned`."
        )
    });
    (rec.payload, used)
}

/// Héritée. 0x5A, variante bincode 0x36. Ancre : garantit que le format
/// général (en-tête, CRC, bincode fixint) n'a pas dérivé.
const FIXTURE_TX_ANNULEE: &str =
    "0c0000005a0000000100000000000000000000000000000080d0cf61360000000700000000000000";

/// RÉSERVÉE, jamais émise. 0x75, variante bincode 0x37. Interdit tout
/// décalage de l'indice par retrait ou insertion.
const FIXTURE_PROP_SET_VERSIONED: &str = "2f00000075000000010000000000000000000000000000000b81ce08370000000100000003000000000000006e6f6d04000000000000000c01020307000000000000000900000000000000";

/// Émise en production (writer.rs:2861, rejouée replay.rs:1932).
/// 0x76, variante bincode 0x38 — DOIT rester consécutive après 0x75.
const FIXTURE_ENGRAM_WEIGHTS_SET: &str = "1a000000760000000100000000000000000000000000000090182ab838000000030003000000000000000000003f0000803e0000803f";

/// Émise en production (writer.rs:2804, rejouée replay.rs:1943).
/// 0x77, variante bincode 0x39 — DOIT rester consécutive après 0x76.
const FIXTURE_ENGRAM_STATE_SET: &str = "2e00000077000000010000000000000000000000000000006a7e447b39000000030003000000000000000a000000140000001e00000003000000000000000000003f0000803e0000803f";

#[test]
fn fixture_tx_annulee_decode_a_tx_annulee() {
    let (p, _) = decoder_hex(FIXTURE_TX_ANNULEE);
    match p {
        WalPayload::TxAnnulee { tx } => assert_eq!(tx, 7, "contenu TxAnnulee"),
        other => panic!("fixture TxAnnulee décodée comme {other:?}"),
    }
}

#[test]
fn fixture_prop_set_versioned_decode_a_prop_set_versioned() {
    let (p, _) = decoder_hex(FIXTURE_PROP_SET_VERSIONED);
    match p {
        WalPayload::PropSetVersioned {
            node_id,
            key,
            value_bincode,
            auteur,
            horloge,
        } => {
            assert_eq!(node_id, 1);
            assert_eq!(key, "nom");
            assert_eq!(value_bincode, vec![0x0C, 1, 2, 3]);
            assert_eq!(auteur, 7);
            assert_eq!(horloge, 9);
        }
        other => panic!(
            "fixture PropSetVersioned décodée comme {other:?} — \
             une variante a été retirée ou insérée AVANT PropSetVersioned"
        ),
    }
}

#[test]
fn fixture_engram_weights_set_decode_a_engram_weights_set() {
    let (p, _) = decoder_hex(FIXTURE_ENGRAM_WEIGHTS_SET);
    match p {
        WalPayload::EngramWeightsSet { engram_id, weights } => {
            assert_eq!(engram_id, 3);
            assert_eq!(
                weights,
                vec![0.5f32.to_bits(), 0.25f32.to_bits(), 1.0f32.to_bits()]
            );
        }
        other => panic!(
            "fixture EngramWeightsSet décodée comme {other:?} — \
             PropSetVersioned a probablement été retirée (décalage d'indice)"
        ),
    }
}

#[test]
fn fixture_engram_state_set_decode_a_engram_state_set() {
    let (p, _) = decoder_hex(FIXTURE_ENGRAM_STATE_SET);
    match p {
        WalPayload::EngramStateSet {
            engram_id,
            members,
            weights,
        } => {
            assert_eq!(engram_id, 3);
            assert_eq!(members, vec![10, 20, 30]);
            assert_eq!(
                weights,
                vec![0.5f32.to_bits(), 0.25f32.to_bits(), 1.0f32.to_bits()]
            );
        }
        other => panic!(
            "fixture EngramStateSet décodée comme {other:?} — \
             PropSetVersioned ou EngramWeightsSet a été retirée (décalage d'indice)"
        ),
    }
}
