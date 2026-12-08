# Relational & Nearby Search Benchmark (sqlite, txg_v2, arcgis, here, mapbox, pelias + `TXGO`)

- **Cases:** 18 planet queries (`limit=15`) backed by independent TfL, Madrid, Brisbane, and Chicago registries + 8 private `TXGO` overlay queries
- **Fairness note:** `sqlite` and `txg_v2` parse natural-language relational & directional queries end-to-end (`"stations within 2km north of 10 Downing Street, London"`), resolving the anchor themselves. External engines lack native NL relational/directional syntax, so they are given the exact ground-truth `(anchor_lat, anchor_lon)` + category/radius directly.

## Summary

| Engine | Queries | Anchor Pass | Radius Invariant | Category Precision | Third-Party Recall@15 | Centroid-Polluted Cases | p50 ms |
|---|---:|---:|---:|---:|---:|---:|---:|
| **sqlite** | 18 | 100.0% (12/12) | 100.0% (247/247) | 93.5% (231/247) | 42.2% (86/204) | 0/18 | 22.8 |
| **txg_v2** | 18 | 100.0% (12/12) | 100.0% (270/270) | 98.9% (267/270) | 62.7% (128/204) | 0/18 | 117.6 |
| **arcgis** | 18 | given GT | 100.0% (270/270) | 100.0% (270/270) | 24.5% (50/204) | 0/18 | 942.1 |
| **here** | 18 | given GT | 100.0% (242/242) | 98.8% (239/242) | 27.9% (57/204) | 3/18 | 191.6 |
| **mapbox** | 18 | given GT | 95.8% (23/24) | 100.0% (24/24) | 2.9% (6/204) | 0/18 | 88.0 |
| **pelias** | 18 | given GT | 84.3% (188/223) | 100.0% (223/223) | 33.3% (68/204) | 0/18 | 285.8 |

- **sqlite Directional Cone Invariant (within ±55° of cardinal bearing):** **100.0%** (13/13 hits across 2 queries)
- **txg_v2 Directional Cone Invariant (within ±55° of cardinal bearing):** **100.0%** (30/30 hits across 2 queries)
- **arcgis Directional Cone Invariant (within ±55° of cardinal bearing):** **40.0%** (12/30 hits across 2 queries) *(no native directional cone)*
- **here Directional Cone Invariant (within ±55° of cardinal bearing):** **23.3%** (7/30 hits across 2 queries) *(no native directional cone)*
- **mapbox Directional Cone Invariant (within ±55° of cardinal bearing):** **0.0%** (0/3 hits across 2 queries) *(no native directional cone)*
- **pelias Directional Cone Invariant (within ±55° of cardinal bearing):** **47.4%** (9/19 hits across 2 queries) *(no native directional cone)*

## Private `TXGO` Overlay Nearby Fusion

- **Recall:** **100.0%** (40/40 expected sites across 8 hub×category queries)
- **Invariants:** radius violations = `0`, distance-order violations = `0`, cold CLI p50 = `29.7 ms`

## Per-Case Breakdown

| Case | Mode | SQLite Hits (AnchorErr / GT Recall) | TXG v2 Hits (AnchorErr / GT Recall) | TXG Top-3 Sample |
|---|---|---:|---:|---|
| `nl_lon_downing_stations` | relational | 15 (12.2m / 5/13) | 15 (16.2m / 13/13) | Westminster tube station, Charing Cross railway station, Embankment tube station |
| `nl_lon_british_museum_stations` | relational | 15 (6.2m / 9/18) | 15 (6.2m / 11/18) | Russell Square tube station, Tottenham Court Road tube station, British Museum tube station |
| `nl_lon_tower_bridge_stations` | relational | 15 (10.5m / 2/15) | 15 (10.5m / 10/15) | Tower Hill tube station, London Bridge station, Fenchurch Street railway station |
| `nl_lon_baker_stations` | relational | 15 (4.6m / 8/10) | 15 (4.6m / 10/10) | Baker Street tube station, Marylebone station, Edgware Road tube station |
| `nl_mad_sol_museums` | relational | 12 (197.4m / 16/38) | 15 (10.3m / 20/38) | Museo de la Trinidad, Thyssen-Bornemisza Museum, Museo del Prado |
| `nl_mad_retiro_libraries` | relational | 15 (197.4m / 3/9) | 15 (10.3m / 6/9) | Biblioteca Nacional de España, Biblioteca Olmeda De Las Fuentes, Iván de Vargas Library |
| `nl_chi_millennium_parks` | relational | 15 (27.0m / —) | 15 (27.0m / —) | Quincy Park, D'Angelo Park, Morton Arboretum |
| `nl_sf_mission_parks` | relational | 15 (5.4m / —) | 15 (5.4m / —) | Dolores Park, Cayuga Park, Balboa Park |
| `nl_nyc_esb_hospitals` | relational | 15 (35.1m / —) | 15 (35.1m / —) | The Jewish Home & Hospital, New York Eye and Ear Infirmary of Mount Sinai, Nyu Langone Medical Center One Park Ave |
| `nl_ber_brandenburg_museums` | relational | 15 (3.5m / —) | 15 (3.5m / —) | Memorial to the Sinti and Roma victims of National Socialism, Kennedy-Museum, Memorial to Homosexuals Persecuted Under Nazism in Berlin |
| `coord_lon_kingscross_stations` | coord | 15 (0.0m / 9/15) | 15 (0.0m / 7/15) | London King's Cross railway station, St Pancras railway station, York Train Station |
| `coord_lon_southwark_stations` | coord | 15 (0.0m / 3/13) | 15 (0.0m / 11/13) | Southwark tube station, London Waterloo East railway station, Blackfriars Road railway station |
| `coord_mad_prado_museums` | coord | 12 (0.0m / 16/32) | 15 (0.0m / 13/32) | Museo del Prado, Thyssen-Bornemisza Museum, Museo Nacional Centro de Arte Reina Sofía |
| `coord_bri_graceville_parks` | coord | 15 (0.0m / 3/11) | 15 (0.0m / 4/11) | Giraween Park, NADINE STREET PARK, Graceville Park |
| `coord_bri_cbd_parks` | coord | 15 (0.0m / 1/7) | 15 (0.0m / 3/7) | Queen's Park, Queens Gardens, City Botanic Gardens |
| `coord_chi_lincoln_parks` | coord | 15 (0.0m / —) | 15 (0.0m / —) | Rowan Lincoln Park, Oz Park, Trebes Park |
| `dir_lon_north_stations` | directional | 5 (12.2m / 2/10) | 15 (16.2m / 8/10) | Charing Cross railway station, Embankment tube station, Piccadilly Circus tube station |
| `dir_mad_east_museums` | directional | 8 (197.4m / 9/13) | 15 (10.3m / 12/13) | Thyssen-Bornemisza Museum, Museo del Prado, House-Museum of Lope de Vega |
