#!/usr/bin/env python3
"""Test du sélecteur de périmètre de couverture (cas négatifs compris).

Construit un `cargo metadata` SYNTHÉTIQUE (aucune compilation) et vérifie la
logique de fermeture, l'exclusion des crates hors rapport, et le piège du nom
de dépendance : `deps[].name` est le nom de LIB (underscore), ce n'est PAS le
nom de package — on doit passer par `deps[].pkg` (l'ID). Sans ce test, une
régression y ferait croire à tort qu'une crate basse n'a aucun dépendant.
"""
import importlib.util
import pathlib
import sys

_RACINE = pathlib.Path(__file__).resolve().parent
_spec = importlib.util.spec_from_file_location(
    "perimetre", _RACINE / "perimetre_couverture.py"
)
peri = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(peri)


def _meta():
    # 5 crates : common (bas) <- core <- substrate <- engine ; + obrain-web (haut, hors rapport)
    crates = {
        "obrain-common": "crates/obrain-common/Cargo.toml",
        "obrain-core": "crates/obrain-core/Cargo.toml",
        "obrain-substrate": "crates/obrain-substrate/Cargo.toml",
        "obrain-engine": "crates/obrain-engine/Cargo.toml",
        "obrain-web": "crates/obrain-web/Cargo.toml",
        "obrain-node": "crates/bindings/node/Cargo.toml",
    }
    pkgs = [{"id": f"id-{n}", "name": n, "manifest_path": f"/x/{m}"} for n, m in crates.items()]
    # deps[].name = underscore ; deps[].pkg = id
    def node(src, deps):
        return {
            "id": f"id-{src}",
            "deps": [{"name": d.replace("-", "_"), "pkg": f"id-{d}"} for d in deps],
        }
    resolve = {
        "nodes": [
            node("obrain-common", []),
            node("obrain-core", ["obrain-common"]),
            node("obrain-substrate", ["obrain-core", "obrain-common"]),
            node("obrain-engine", ["obrain-substrate", "obrain-core"]),
            node("obrain-web", ["obrain-engine"]),
            node("obrain-node", ["obrain-engine"]),
        ]
    }
    return {"packages": pkgs, "resolve": resolve}


def _check(nom, obtenu, attendu):
    assert obtenu == attendu, f"{nom} : obtenu {obtenu!r}, attendu {attendu!r}"
    print(f"  ok {nom}")


def main():
    m = _meta()
    # Fichier hors crate -> tout le périmètre de rapport (sans web/bindings).
    p = peri.perimetre(["Cargo.toml"], m)
    _check("hors-crate = tout le périmètre de rapport",
           set(p.split()[1::2]),
           {"obrain-common", "obrain-core", "obrain-substrate", "obrain-engine"})
    # Crate HAUTE (engine) -> seulement elle + ses dépendants (aucun ici).
    p = peri.perimetre(["crates/obrain-engine/src/lib.rs"], m)
    _check("engine = perimeter restreint", set(p.split()[1::2]), {"obrain-engine"})
    # Crate BASSE (core) -> elle + tous ses dépendants inverses (piège underscore).
    p = peri.perimetre(["crates/obrain-core/src/lib.rs"], m)
    _check("core = dépendants inverses (via deps[].pkg)",
           set(p.split()[1::2]),
           {"obrain-core", "obrain-substrate", "obrain-engine"})
    # Crate hors rapport (web) -> jamais dans le périmètre mesuré.
    p = peri.perimetre(["crates/obrain-web/src/lib.rs"], m)
    _check("web jamais mesuré", "obrain-web" in p, False)
    # tous les résultats sont des crates du rapport
    assert "obrain-node" not in peri.perimetre(["crates/obrain-engine/src/lib.rs"], m)
    print("TOUS LES TESTS PASSENT")
    return 0


if __name__ == "__main__":
    sys.exit(main())
