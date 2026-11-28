#!/bin/sh
# Trunk post_build hook: the translations (assets/i18n, docs/i18n.md) are one file per language
# and per part. The wasm reads its parts (core.txt, module-*.txt) as one file per language,
# i18n/<code>.txt, made here, so a language costs one request. The File app keeps reading
# i18n/<code>/files.txt; notify.txt is compiled into rynasd (rynas-notify) and not served.
set -eu
cd "$TRUNK_STAGING_DIR"
[ -d i18n ] || exit 0
for d in i18n/*/; do
    [ -d "$d" ] || continue
    code=$(basename "$d")
    out="i18n/$code.txt"
    : > "$out"
    for f in "$d"core.txt "$d"module-*.txt; do
        [ -f "$f" ] || continue
        grep -v '^#' "$f" >> "$out" || true
        rm "$f"
    done
    # A counted event text has only plural forms, nev.<code>.<part>[_2|_3].<field>.<category>
    # (docs/i18n.md). Clients that know no forms (the Android app before them) look up the
    # plain key: it gets the `other` form, and clients that know the forms prefer those.
    awk -F '\t' '
        { have[$1] = 1; line[NR] = $0 }
        END {
            for (i = 1; i <= NR; i++) {
                split(line[i], f, "\t")
                k = f[1]
                if (k !~ /^nev\..*\.(title|body)(_[23])?\.[a-z0-9_]+\.other$/) continue
                base = k
                sub(/\.[a-z0-9_]+\.other$/, "", base)
                if (base in have) continue
                have[base] = 1
                print base "\t" substr(line[i], length(k) + 2)
            }
        }' "$out" > "$out.plain"
    cat "$out.plain" >> "$out"
    rm "$out.plain"
    rm -f "$d"notify.txt
    rmdir "$d" 2>/dev/null || true
done
