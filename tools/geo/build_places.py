#!/usr/bin/env python3
"""The places file of the Photos plugin (D-PH-GEO): GeoNames' cities500 as a compact binary
for offline reverse geocoding (`crates/rynas-photos/src/geo.rs` reads it).

    build_places.py <out.bin> [<download folder>]

Downloads `cities500.zip`, `admin1CodesASCII.txt`, `countryInfo.txt` and
`alternateNamesV2.zip` (the names in the interface's languages) from
download.geonames.org (data CC BY 4.0, GeoNames, https://www.geonames.org/) unless they are
already in the download folder, and writes (all little endian):

    b"RYGEO2\\0\\0"
    u32 places, u32 admins, u32 countries, u32 bytes of text, u32 place names, u32 admin names
    countries × (2 bytes code, u32 offset of the English name)
    admins × (u16 country, u32 offset of the name)
    places × (i32 lat × 1e5, i32 lon × 1e5, u32 offset of the name, u16 admin (0xFFFF none), u16 country)
    place names × (u32 place, u8 language, u32 offset of the name)   (sorted by place)
    admin names × (u16 admin, u8 language, u32 offset of the name)   (sorted by admin)
    text: UTF-8 names, each ended by a NUL

Languages: 1 it, 2 ru, 3 zh (GeoNames' own names are the English ones); a translated name is
kept only when it differs from the place's own name (most small places have none).

Test-free on purpose: the reader's tests in geo.rs build their own small file.
"""
import io
import os
import struct
import sys
import urllib.request
import zipfile

BASE = "https://download.geonames.org/export/dump/"
# GeoNames feature codes left out
SKIP_CODES = {"PPLX", "PPLH", "PPLQ", "PPLW", "PPLCH"}
LANGS = {"it": 1, "ru": 2, "zh": 3}


def fetch(folder, name):
    path = os.path.join(folder, name)
    if not os.path.exists(path):
        req = urllib.request.Request(BASE + name, headers={"User-Agent": "rynas-build"})
        with urllib.request.urlopen(req, timeout=120) as r, open(path + ".part", "wb") as f:
            f.write(r.read())
        os.replace(path + ".part", path)
    return path


def main():
    out = sys.argv[1]
    folder = sys.argv[2] if len(sys.argv) > 2 else os.path.dirname(os.path.abspath(out))
    os.makedirs(folder, exist_ok=True)
    cities = fetch(folder, "cities500.zip")
    admin1 = fetch(folder, "admin1CodesASCII.txt")
    countries_txt = fetch(folder, "countryInfo.txt")
    alternates = fetch(folder, "alternateNamesV2.zip")

    text = bytearray()
    offsets = {}

    def name_at(s):
        if s not in offsets:
            offsets[s] = len(text)
            text.extend(s.encode("utf-8") + b"\0")
        return offsets[s]

    countries = []  # (code, name)
    for line in open(countries_txt, encoding="utf-8"):
        if line.startswith("#") or not line.strip():
            continue
        f = line.rstrip("\n").split("\t")
        if len(f) > 4 and len(f[0]) == 2:
            countries.append((f[0], f[4]))
    cindex = {c: i for i, (c, _) in enumerate(countries)}

    admins = []  # (country index, name)
    aindex = {}
    admin_ids = {}  # geonameid -> admin index
    for line in open(admin1, encoding="utf-8"):
        f = line.rstrip("\n").split("\t")
        if len(f) < 2 or "." not in f[0]:
            continue
        cc = f[0].split(".")[0]
        if cc not in cindex:
            continue
        aindex[f[0]] = len(admins)
        if len(f) > 3 and f[3].isdigit():
            admin_ids[int(f[3])] = len(admins)
        admins.append((cindex[cc], f[1]))

    places = []
    with zipfile.ZipFile(cities) as z:
        with z.open("cities500.txt") as raw:
            for line in io.TextIOWrapper(raw, encoding="utf-8"):
                f = line.rstrip("\n").split("\t")
                if len(f) < 11 or f[8] not in cindex:
                    continue
                # sections of a town (Rome's rioni), historical, abandoned or destroyed places:
                # a photo in Rome is in Rome
                if f[7] in SKIP_CODES:
                    continue
                lat, lon = round(float(f[4]) * 1e5), round(float(f[5]) * 1e5)
                a = aindex.get(f"{f[8]}.{f[10]}", 0xFFFF)
                places.append((lat, lon, f[1], a, cindex[f[8]], int(f[0])))
    # a stable order: by latitude, then longitude, then name
    places.sort(key=lambda p: (p[0], p[1], p[2]))
    place_ids = {p[5]: i for i, p in enumerate(places)}

    # the best name of each place and region in each language: short first, then preferred,
    # then plain ones; colloquial and historic names left out
    best = {}  # (kind, index, lang) -> (rank, name)
    with zipfile.ZipFile(alternates) as z:
        with z.open("alternateNamesV2.txt") as raw:
            for line in io.TextIOWrapper(raw, encoding="utf-8"):
                f = line.rstrip("\n").split("\t")
                if len(f) < 4 or f[2] not in LANGS:
                    continue
                gid = int(f[1])
                if gid in place_ids:
                    key = ("p", place_ids[gid], LANGS[f[2]])
                elif gid in admin_ids:
                    key = ("a", admin_ids[gid], LANGS[f[2]])
                else:
                    continue
                flag = lambda i: len(f) > i and f[i] == "1"
                if flag(6) or flag(7):  # colloquial, historic
                    continue
                # the name in everyday use: GeoNames marks "Lombardia" short and "Regione
                # Lombardia" preferred
                rank = 0 if flag(5) else 1 if flag(4) else 2
                if key not in best or rank < best[key][0]:
                    best[key] = (rank, f[3])
    place_names = sorted((i, l, n) for (k, i, l), (_, n) in best.items() if k == "p" and n != places[i][2])
    admin_names = sorted((i, l, n) for (k, i, l), (_, n) in best.items() if k == "a" and n != admins[i][1])

    body = bytearray()
    for code, name in countries:
        body += code.encode("ascii") + struct.pack("<I", name_at(name))
    for c, name in admins:
        body += struct.pack("<HI", c, name_at(name))
    for lat, lon, name, a, c, _ in places:
        body += struct.pack("<iiIHH", lat, lon, name_at(name), a, c)
    for i, l, n in place_names:
        body += struct.pack("<IBI", i, l, name_at(n))
    for i, l, n in admin_names:
        body += struct.pack("<HBI", i, l, name_at(n))
    with open(out + ".part", "wb") as f:
        f.write(b"RYGEO2\0\0")
        f.write(struct.pack("<IIIIII", len(places), len(admins), len(countries), len(text), len(place_names), len(admin_names)))
        f.write(body)
        f.write(text)
    os.replace(out + ".part", out)
    print(f"{out}: {len(places)} places, {len(admins)} regions, {len(countries)} countries, {len(place_names)} + {len(admin_names)} translated names, {os.path.getsize(out) >> 10} KiB")


if __name__ == "__main__":
    main()
