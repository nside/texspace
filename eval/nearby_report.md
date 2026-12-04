# Relational & Nearby Search Benchmark (sqlite, txg_v2, arcgis, pelias, mapbox + `TXGO`)

- **Cases:** 18 planet queries (`limit=15`) backed by independent TfL, Madrid, Brisbane, and Chicago registries + 8 private `TXGO` overlay queries
- **Fairness note:** `sqlite` and `txg_v2` parse natural-language relational & directional queries end-to-end (`"stations within 2km north of 10 Downing Street, London"`), resolving the anchor themselves. External engines lack native NL relational/directional syntax, so they are given the exact ground-truth `(anchor_lat, anchor_lon)` + category/radius directly.

## Summary

| Engine | Queries | Anchor Pass | Radius Invariant | Category Precision | Third-Party Recall@15 | Centroid-Polluted Cases | p50 ms |
|---|---:|---:|---:|---:|---:|---:|---:|
| **sqlite** | 18 | 100.0% (12/12) | 100.0% (243/243) | 98.8% (240/243) | 37.7% (77/204) | 0/18 | 18.7 |
| **txg_v2** | 18 | 100.0% (12/12) | 100.0% (270/270) | 92.2% (249/270) | 30.9% (63/204) | 0/18 | 68.3 |
| **arcgis** | 18 | given GT | 100.0% (270/270) | 100.0% (270/270) | 24.5% (50/204) | 0/18 | 942.1 |
| **pelias** | 18 | given GT | 84.3% (188/223) | 100.0% (223/223) | 33.3% (68/204) | 0/18 | 285.8 |
| **mapbox** | 18 | given GT | 95.8% (23/24) | 100.0% (24/24) | 2.9% (6/204) | 0/18 | 88.0 |

- **sqlite Directional Cone Invariant (within ±55° of cardinal bearing):** **100.0%** (20/20 hits across 2 queries)
- **txg_v2 Directional Cone Invariant (within ±55° of cardinal bearing):** **100.0%** (30/30 hits across 2 queries)
- **arcgis Directional Cone Invariant (within ±55° of cardinal bearing):** **40.0%** (12/30 hits across 2 queries) *(no native directional cone)*
- **pelias Directional Cone Invariant (within ±55° of cardinal bearing):** **47.4%** (9/19 hits across 2 queries) *(no native directional cone)*
- **mapbox Directional Cone Invariant (within ±55° of cardinal bearing):** **0.0%** (0/3 hits across 2 queries) *(no native directional cone)*

## Private `TXGO` Overlay Nearby Fusion

- **Recall:** **100.0%** (40/40 expected sites across 8 hub×category queries)
- **Invariants:** radius violations = `0`, distance-order violations = `0`, cold CLI p50 = `16.5 ms`

## Per-Case Breakdown

| Case | Mode | SQLite Hits (AnchorErr / GT Recall) | TXG v2 Hits (AnchorErr / GT Recall) | TXG Top-3 Sample |
|---|---|---:|---:|---|
| `nl_lon_downing_stations` | relational | 15 (12.2m / 5/13) | 15 (9.3m / 6/13) | London Hetrhow Terminal 5, Westminster Underground Station, Euston Station |
| `nl_lon_british_museum_stations` | relational | 15 (7.8m / 7/18) | 15 (7.8m / 5/18) | St Pancreas Internationl Station, London Heathrow International Airport - Terminal 5, London Underground |
| `nl_lon_tower_bridge_stations` | relational | 15 (13.0m / 2/15) | 15 (13.0m / 2/15) | London Bridge Train Station/Underground, Tower Hill Underground Station, Waterloo East Train Station |
| `nl_lon_baker_stations` | relational | 15 (4.5m / 5/10) | 15 (4.5m / 6/10) | Baker Street Underground Station, Kings. Cross Station, Regent's Park London Underground Station |
| `nl_mad_sol_museums` | relational | 12 (2.0m / 18/38) | 15 (2.0m / 11/38) | Museo del Jamón, Arthemisia Museum, Museum of Senses Madrid |
| `nl_mad_retiro_libraries` | relational | 6 (2.0m / 3/9) | 15 (2.0m / 1/9) | Biblioteca Olmeda De Las Fuentes, Ayuntamiento de Madrid. Biblioteca Técnica, Iván de Vargas Library |
| `nl_chi_millennium_parks` | relational | 15 (27.0m / —) | 15 (27.0m / —) | Quincy Park, Morton Arboretum, D'Angelo Park |
| `nl_sf_mission_parks` | relational | 15 (5.4m / —) | 15 (5.4m / —) | Excelsior Playground, Cayuga Park, Dolores Park |
| `nl_nyc_esb_hospitals` | relational | 15 (35.1m / —) | 15 (35.1m / —) | Healthy Living Longer, New York Arthritis Clinic, Xincon Home Health Care Services |
| `nl_ber_brandenburg_museums` | relational | 15 (3.4m / —) | 15 (3.4m / —) | Kennedy-Museum, Brandenburger Tor Museum, Memorial to Homosexuals Persecuted Under Nazism |
| `coord_lon_kingscross_stations` | coord | 15 (0.0m / 1/15) | 15 (0.0m / 1/15) | 倫敦國王十字火車站 London King's Cross Railway Station, King's Cross St. Pancras Underground Station, York Train Station |
| `coord_lon_southwark_stations` | coord | 15 (0.0m / 4/13) | 15 (0.0m / 2/13) | Southwark Underground Station, Southwark Station, Blackfriars Road railway station |
| `coord_mad_prado_museums` | coord | 10 (0.0m / 16/32) | 15 (0.0m / 10/32) | Museo Nacional del Prado, Museo del Prado, The Army Museum |
| `coord_bri_graceville_parks` | coord | 15 (0.0m / 4/11) | 15 (0.0m / 4/11) | Giraween Park, NADINE STREET PARK, Graceville Park |
| `coord_bri_cbd_parks` | coord | 15 (0.0m / 2/7) | 15 (0.0m / 1/7) | Queen's Park, East Side Plaza, Queens Gardens |
| `coord_chi_lincoln_parks` | coord | 15 (0.0m / —) | 15 (0.0m / —) | St. Vincent's Circle-Depaul University-Lincoln Park, Lincoln Park Shopping, Wizard of Oz- Oz Park |
| `dir_lon_north_stations` | directional | 15 (12.2m / 4/10) | 15 (9.3m / 5/10) | Euston Station, Trafalgar Square tube station, Charing Cross Underground Station |
| `dir_mad_east_museums` | directional | 5 (2.0m / 6/13) | 15 (2.0m / 9/13) | Museum of Senses Madrid, Museo Gran Via 15, Museo ICO |
