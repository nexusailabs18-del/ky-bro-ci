# WORKTRACK

Durable log of landed work items. One line per item: `DONE <item> - commit <sha> - CI run <id>`.
(Rows are appended only for items whose relevant CI jobs are green.)

DONE W779A (inline `!important` honored in the rendered-text model: `white-space:pre!important` no longer collapses, `display:none!important` box kind agrees with the pruning path, `!important` beats a later normal declaration) - commit c5141de - CI run 53104470042 (check + all 18 package tests incl. `test / dom` success; `test / jsrt (jsc)` / `test / jsrt (optional)` fail identically on main cdcc7fe, pre-existing and unrelated)
