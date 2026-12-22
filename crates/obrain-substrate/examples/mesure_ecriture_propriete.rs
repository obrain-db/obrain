//! Mesure le coût d'une écriture et d'une lecture de propriété (obrain#500).
//!
//! Depuis #500 une écriture qui recouvre une clé lit d'abord l'entrée courante
//! de cette clé — un parcours de la chaîne — pour porter une estampille qui la
//! domine. Cette sonde chiffre ce que ce parcours coûte, sur trois formes :
//!
//! 1. **mise à jour typique** : N nœuds à six propriétés courtes, une clé
//!    existante réécrite une fois par nœud (chaîne d'une unité) ;
//! 2. **clé chaude** : un seul nœud, la même clé réécrite K fois. La chaîne
//!    s'allonge d'une entrée par écriture ; le coût par écriture est relevé
//!    par tranches, pour voir s'il croît avec la longueur ;
//! 3. **lectures** : `get_node_property` et `get_node` sur les N nœuds ;
//! 4. **après réouverture** : la même clé réécrite une fois par nœud par une
//!    session neuve. C'est là que la chaîne est relue, une fois par nœud.
//!
//! ```bash
//! cargo run -p obrain-substrate --example mesure_ecriture_propriete -- 100000 50000
//! ```
//!
//! Elle n'affirme rien : elle imprime. Le fichier se compile tel quel sur un
//! commit antérieur à #500, ce qui donne la colonne « avant ».

use std::time::Instant;

use obrain_common::types::{PropertyKey, Value};
use obrain_core::graph::traits::{GraphStore, GraphStoreMut};
use obrain_substrate::SubstrateStore;

fn ns_par(op: u64, depuis: Instant) -> f64 {
    depuis.elapsed().as_nanos() as f64 / op.max(1) as f64
}

fn main() {
    let mut args = std::env::args().skip(1);
    let n: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(100_000);
    let k: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(50_000);
    let dir = std::env::temp_dir().join(format!("obrain-500-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("répertoire temporaire");
    let s = SubstrateStore::create(&dir).expect("création de la base");

    // ── 1. Mise à jour typique ───────────────────────────────────────────────
    let cles = ["id", "status", "n", "label", "owner", "site"];
    let mut noeuds = Vec::with_capacity(n as usize);
    let t = Instant::now();
    for i in 0..n {
        let id = s.create_node(&["Task"]);
        for c in cles {
            s.set_node_property(id, c, Value::Int64(i as i64));
        }
        noeuds.push(id);
    }
    println!(
        "création            : {n} nœuds × 6 propriétés, {:>8.0} ns par écriture (chaîne neuve puis ajouts)",
        ns_par(n * 6, t)
    );
    let t = Instant::now();
    for (i, id) in noeuds.iter().enumerate() {
        s.set_node_property(*id, "status", Value::Int64(-(i as i64)));
    }
    println!(
        "réécriture typique  : {n} nœuds, une clé existante, {:>8.0} ns par écriture",
        ns_par(n, t)
    );

    // ── 3. Lectures (avant la clé chaude, sur les mêmes nœuds) ───────────────
    let statut = PropertyKey::new("status");
    let t = Instant::now();
    let mut somme = 0i64;
    for id in &noeuds {
        if let Some(Value::Int64(v)) = s.get_node_property(*id, &statut) {
            somme += v;
        }
    }
    println!(
        "lecture ponctuelle  : {n} nœuds, {:>8.0} ns par lecture (somme {somme})",
        ns_par(n, t)
    );
    let t = Instant::now();
    let mut proprietes = 0usize;
    for id in &noeuds {
        if let Some(noeud) = s.get_node(*id) {
            proprietes += noeud.properties.len();
        }
    }
    println!(
        "nœud hydraté        : {n} nœuds, {:>8.0} ns par nœud ({proprietes} propriétés)",
        ns_par(n, t)
    );

    // ── 2. Clé chaude ────────────────────────────────────────────────────────
    let chaud = s.create_node(&["Compteur"]);
    s.set_node_property(chaud, "v", Value::Int64(0));
    let tranche = (k / 5).max(1);
    println!(
        "clé chaude          : un nœud, la même clé réécrite {k} fois, par tranches de {tranche}"
    );
    let mut faites = 0u64;
    while faites < k {
        let t = Instant::now();
        for j in 0..tranche {
            s.set_node_property(chaud, "v", Value::Int64((faites + j) as i64));
        }
        faites += tranche;
        println!(
            "  après {faites:>7} écritures : {:>8.0} ns par écriture",
            ns_par(tranche, t)
        );
    }
    let t = Instant::now();
    let lectures = 1_000u64;
    let cle = PropertyKey::new("v");
    for _ in 0..lectures {
        let _ = s.get_node_property(chaud, &cle);
    }
    println!(
        "  lecture ponctuelle de la clé chaude ({faites} entrées dans la chaîne) : {:>8.0} ns",
        ns_par(lectures, t)
    );

    // ── 4. Après réouverture : première écriture de la session sur chaque chaîne ─
    s.flush().expect("flush");
    drop(s);
    let s = SubstrateStore::open(&dir).expect("réouverture");
    let t = Instant::now();
    for (i, id) in noeuds.iter().enumerate() {
        s.set_node_property(*id, "status", Value::Int64(i as i64));
    }
    println!(
        "après réouverture   : {n} nœuds, une clé existante, {:>8.0} ns par écriture",
        ns_par(n, t)
    );
    let t = Instant::now();
    for (i, id) in noeuds.iter().enumerate() {
        s.set_node_property(*id, "status", Value::Int64(-(i as i64)));
    }
    println!(
        "  seconde passe     : {n} nœuds, la même clé,       {:>8.0} ns par écriture",
        ns_par(n, t)
    );

    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}
