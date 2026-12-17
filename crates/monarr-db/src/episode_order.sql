-- One row per physical segment in stable file order. Serialize the episode
-- coordinates separately from the release path. Provider and release numbers
-- need not match. Changes to either invalidate the reviewed order.
SELECT json_array(b.id, b.info_hash, b.catalog_item_id, b.node_ids_json,
                  b.release_title, b.state, h.reason, m.id, m.path, m.dev, m.ino,
                  m.size_bytes, d.original_file_path, d.node_ids_json,
                  f.file_index, f.relative_path, f.catalog_node_id, sh.reason,
                  n.id, n.parent_node_id, n.index_number, n.secondary_index,
                  n.title, json_extract(n.domain_meta_json,'$.tvmaze_episode_id'),
                  json_extract(n.domain_meta_json,'$.tmdb_episode_id')), n.id
FROM transfer_bindings b
JOIN transfer_resolution_holds h ON h.source='binding' AND h.row_key=b.id
JOIN media_files m INDEXED BY idx_media_files_hash
  ON m.source_info_hash=b.info_hash AND m.catalog_item_id=b.catalog_item_id
JOIN media_file_details d ON d.media_file_id=m.id
JOIN json_each(d.node_ids_json) j
JOIN catalog_nodes n ON n.id=j.value AND n.catalog_item_id=b.catalog_item_id
LEFT JOIN transfer_file_bindings f ON f.binding_id=b.id AND f.media_file_id=m.id
LEFT JOIN transfer_resolution_holds sh ON sh.source='slot'
  AND sh.row_key=f.info_hash||':'||f.file_index
WHERE b.id=?1 AND b.catalog_item_id=?2 AND b.attempt_id='' AND b.state='seeding'
  AND b.hnr_protected=1 AND b.blocklisted=0 AND m.superseded=0
  AND n.node_kind='episode' AND n.status IN ('available','upgradeable')
  AND json_extract(n.domain_meta_json,'$.reviewed_episode_order')=1
  AND json_extract(n.domain_meta_json,'$.episode_file_id')=m.id
  AND (f.file_index IS NULL OR (sh.row_key IS NOT NULL AND f.info_hash=b.info_hash
       AND f.catalog_item_id=b.catalog_item_id AND f.dev=m.dev AND f.ino=m.ino
       AND f.size_bytes=m.size_bytes AND f.imported_at IS NOT NULL
       AND f.catalog_node_id=json_extract(d.node_ids_json,'$[0]')))
ORDER BY m.id, j.key
