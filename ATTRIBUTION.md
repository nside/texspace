# Open Geospatial Data Attribution & Licensing

The **texspace** engine source code in this repository is licensed under the **MIT License** (`LICENSE`).

Pre-built geographic index shards distributed via `texspace pull` (Cloudflare R2 / Hugging Face mirrors) are compiled exclusively from open geospatial datasets and carry their respective upstream open-data licenses:

- **Overture Maps Foundation** (`divisions`, `addresses`, `places`, `buildings`, `transportation`): Licensed under **CDLA-Permissive-2.0** (administrative divisions, addresses, buildings, places) and **ODbL-1.0** (OpenStreetMap-derived road segments). Source: https://overturemaps.org/
- **OpenStreetMap Contributors** (street networks & UK/IE/KR/ZA/PR rooftop addresses): © OpenStreetMap contributors, licensed under the **Open Database License (ODbL-1.0)**. Source: https://www.openstreetmap.org/copyright
- **GeoNames** (global city populations, multilingual Wikipedia notoriety aliases, notable landmarks, and IATA airport codes): Licensed under **Creative Commons Attribution 4.0 (CC-BY-4.0)**. Source: https://www.geonames.org/
- **US National Address Database (U.S. Department of Transportation)** & **State/County Open GIS Portals** (California, Hawaii, and US municipal address/parcel feeds): Public Domain / Open Government Data.
- **Who's On First (Mapzen / Linux Foundation)**: CC0 / Open Data. Source: https://whosonfirst.org/
- **DB-IP City Lite** (offline IPv4/IPv6 geolocation blocks compiled into `geoip.db`): IP Geolocation by DB-IP (https://db-ip.com), licensed under **Creative Commons Attribution 4.0 (CC-BY-4.0)**.
- **IPtoASN** (offline BGP ASN & organization ranges compiled into `geoip.db`): Public Domain Dedication and License (**PDDL-1.0**). Source: https://iptoasn.com/
- **timezone-boundary-builder** (global IANA timezone polygons including oceans compiled into `tz.db`): Derived from OpenStreetMap contributors, licensed under the **Open Database License (ODbL-1.0)**. Source: https://github.com/evansiroky/timezone-boundary-builder
- **IANA Time Zone Database (TZDB / TZif v2/v3 rules)** (historical, current, and future DST transition rules embedded inside `tz.db`): Public Domain. Source: https://www.iana.org/time-zones
- **Cadastre de France (Etalab / DGFiP)** (cadastral parcel polygons compiled into French `parcels.db` sidecars): Licensed under **Licence Ouverte / Open Licence 2.0**. Source: https://cadastre.data.gouv.fr/
- **City of Vancouver Open Data** (property parcel polygons compiled into `ca_bc/parcels.db`): Licensed under the **Open Government Licence – Vancouver**. Source: https://opendata.vancouver.ca/
- **Texas Geographic Information Office (TxGIO StratMap Land Parcels)** (cadastral parcel polygons compiled into `us_tx/parcels.db`): Public Domain / Open Government Data. Source: https://data.geographic.texas.gov/
- **NYC Department of City Planning (MapPLUTO)** (tax lot parcel polygons compiled into `us_ny/parcels.db`): NYC Open Data. Source: https://www.nyc.gov/content/planning/pages/resources/datasets/mappluto-pluto-change
- **Open Data DC (Office of the Chief Technology Officer)** (property ownership parcel polygons compiled into `us_dc/parcels.db`): Creative Commons Zero (CC0) / Open Government Data. Source: https://opendata.dc.gov/
- **Kadaster / PDOK (Basisregistratie Kadaster — Kadastrale Kaart)** (Dutch national cadastral parcel polygons compiled into `nl_nl/parcels.db`): Creative Commons Zero (CC0). Source: https://www.pdok.nl/
- **MESSY STREETS Evaluation Benchmark** (`scripts/bench_messy_streets.py`, `eval/messy_streets_report.md`): Edward Gaere and Florian von Wangenheim (ACM SIGSPATIAL '26, `doi:10.1145/3841645.3843362`, https://github.com/EdGaere/MessyStreets); benchmark records fetched on demand from Web Data Commons (2024) verified against OpenStreetMap (ODbL-1.0) and OpenAddresses.
