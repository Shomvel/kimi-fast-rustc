# Final linked driver ELF measurements

GNU objdump, no raw bytes; function trailing trap/alignment instructions removed. Stack references count rbp/rsp-based addressing instructions, not unique stack slots.

|Driver / caller|Arm|Instructions|Conditional branches|Stack references|Call instructions|Target callee calls|
|---|---|---:|---:|---:|---:|---:|
|base64: decode_complete_quads|base|502|34|159|16|decode_chunk_8: 4|
|base64: decode_complete_quads|v7|1053|66|477|12|decode_chunk_8: 0|
|serde_json: visit_map|base|622|71|241|28|next_entry: 0|
|serde_json: visit_map|v7|549|56|236|23|next_entry: 0|
|semver: matches_req|base|743|136|17|19|is_empty: 4|
|semver: matches_req|v7|669|127|20|20|is_empty: 4|
