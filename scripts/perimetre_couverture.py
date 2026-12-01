#!/usr/bin/env python3
"""Périmètre de mesure de couverture du job CI « Couverture ».

Rend sur stdout les arguments `-p pkg …` des packages réellement MESURÉS.

Deux gains par rapport à `cargo llvm-cov --workspace` :

1. ON NE COMPILE PLUS CE QU'ON JETTE. Le rapport exclut déjà `/bindings/` et
   `/obrain-web/` (`COUVERTURE_EXCLUS`). Or `--workspace` compilait et testait
   ces 5 crates (web wasm + 4 bindings FFI, les plus chères) sous
   instrumentation, deux fois, pour une couverture jetée. On les retire donc du
   périmètre : le rapport est IDENTIQUE (mêmes fichiers), la compilation est
   moindre.

2. SUR UNE PR, ON RESTREINT AUX CRATES MODIFIÉES + LEURS DÉPENDANTS. Le contrôle
   « code neuf » ne mesure que les lignes ajoutées ; restreindre aux crates
   concernées + dépendants transitifs (un test d'intégration d'un dépendant
   exerce parfois le code ajouté) ne lui retire rien, et coupe la mesure pour
   les crates de haut niveau (bindings, web, indexer).

Sur un push (main), on mesure tout le périmètre de rapport (plancher global +
badge). Sur une PR, on le restreint au sous-graphe touché.

Repli sur `--workspace` si `cargo metadata` échoue (jamais pire que l'existant).
"""
from __future__ import annotations

import json
import os
import subprocess
import sys

# Crates hors du rapport de couverture : ne les mesure jamais.
HORS_RAPPORT = ("bindings/", "obrain-web")


def _git(*args: str) -> str:
    return subprocess.run(
        ["git", *args], check=True, capture_output=True, text=True
    ).stdout


def _metadata() -> dict:
    return json.loads(
        subprocess.run(
            ["cargo", "metadata", "--format-version", "1"],
            check=True,
            capture_output=True,
            text=True,
        ).stdout
    )


def _carte(meta: dict) -> dict[str, str]:
    """dossier-de-crate (après `crates/`) -> nom de package."""
    carte: dict[str, str] = {}
    for p in meta["packages"]:
        mp = p["manifest_path"].replace(os.sep, "/")
        if "/crates/" in mp:
            d = mp.split("/crates/", 1)[1].rsplit("/", 1)[0]
            carte[d] = p["name"]
    return carte


def _dans_rapport(dossier: str) -> bool:
    return not any(seg in dossier for seg in HORS_RAPPORT)


def _pkg_du_fichier(f: str, carte: dict[str, str]) -> str | None:
    f = f.replace(os.sep, "/")
    if not f.startswith("crates/"):
        return None
    rel = f[len("crates/"):]
    best = None
    for d in carte:
        if rel == d or rel.startswith(d + "/"):
            if best is None or len(d) > len(best):
                best = d
    return carte[best] if best is not None else None


def perimetre(fichiers: list[str], meta: dict) -> str:
    carte = _carte(meta)
    base = {carte[d] for d in carte if _dans_rapport(d)}  # crates qui alimentent le rapport
    nom_par_id = {p["id"]: p["name"] for p in meta["packages"]}
    rev: dict[str, set[str]] = {}
    for node in meta["resolve"]["nodes"]:
        src = nom_par_id.get(node["id"])
        if src is None:
            continue
        for dep in node["deps"]:
            cible = nom_par_id.get(dep["pkg"])
            if cible is not None:
                rev.setdefault(cible, set()).add(src)

    modifies: set[str] = set()
    hors_crate = False
    for f in fichiers:
        if not f.strip():
            continue
        pkg = _pkg_du_fichier(f, carte)
        if pkg is None:
            # fichier hors crate (Cargo.toml racine, docs, scripts) : toute crate
            # peut être affectée -> on mesure tout le périmètre de rapport.
            hors_crate = True
        else:
            modifies.add(pkg)

    if hors_crate or not modifies:
        cibles = base
    else:
        closure = set(modifies)
        pile = list(modifies)
        while pile:
            x = pile.pop()
            for d in rev.get(x, ()):
                if d not in closure:
                    closure.add(d)
                    pile.append(d)
        cibles = base & closure

    if not cibles:
        cibles = base
    args: list[str] = []
    for p in sorted(cibles):
        args += ["-p", p]
    return " ".join(args) if args else "--workspace"


def main(argv: list[str]) -> int:
    try:
        meta = _metadata()
    except Exception:
        print("--workspace")
        return 0
    if "--base" in argv:
        base = argv[argv.index("--base") + 1]
        fichiers = _git("diff", "--name-only", f"{base}...HEAD").splitlines()
    elif len(argv) > 1:
        fichiers = argv[1:]
    else:
        # ni --base ni fichiers : on rend tout le périmètre de rapport.
        fichiers = ["Cargo.toml"]  # force le cas « hors crate » -> tout le périmètre
    print(perimetre(fichiers, meta))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
