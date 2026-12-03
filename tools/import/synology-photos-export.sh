#!/bin/sh
# Exports what rynas Photos imports from Synology Photos (D-PH-MIGRATE): users, folders, files,
# albums with their photos, favorites and the names of people, as one JSON file. Run it on the
# Synology NAS as an administrator; it only reads Synology Photos' database.
#
#   sudo sh synology-photos-export.sh > synology-photos.json
#
# Then in rynas: Photos › Albums › Import from Synology Photos, and pick the file.
set -eu
psql_ro() { sudo -u postgres psql -d synofoto -At -v ON_ERROR_STOP=1 -c "SET default_transaction_read_only = on; $1" | tail -n 1; }
psql_ro "SELECT json_build_object(
  'format', 'synology-photos-1',
  'users', (SELECT coalesce(json_agg(json_build_object('id', id, 'name', name)), '[]') FROM user_info),
  'folders', (SELECT coalesce(json_agg(json_build_object('id', id, 'user', id_user, 'name', name)), '[]') FROM folder),
  'files', (SELECT coalesce(json_agg(json_build_object('id', id, 'user', id_user, 'folder', id_folder, 'name', filename,
                                                        'size', filesize, 'taken', takentime, 'item', id_item)), '[]') FROM unit),
  'albums', (SELECT coalesce(json_agg(json_build_object('id', a.id, 'user', a.id_user, 'name', a.name, 'type', a.type,
                'items', (SELECT coalesce(json_agg(m.id_item ORDER BY m.sequence), '[]') FROM many_item_has_many_normal_album m
                          WHERE m.id_normal_album = a.id))), '[]') FROM normal_album a),
  'favorites', (SELECT coalesce(json_agg(json_build_object('file', id_unit, 'user', id_favorite_user)), '[]') FROM many_unit_has_many_favorite_user),
  'people', (SELECT coalesce(json_agg(json_build_object('id', p.id, 'user', p.id_user, 'name', p.name,
                'files', (SELECT coalesce(json_agg(x.id_unit), '[]') FROM many_unit_has_many_person x WHERE x.id_person = p.id))), '[]')
             FROM person p WHERE p.name <> '')
)"
