# Global Multi-Country & Multi-Script Benchmark (`texspace`)

- **Index:** `data/global` | **Router:** v3 | **Shards:** 127 | **Entities:** 73,294,294
- **Top-1 Pass:** **60/62 (96.8%)** | **Top-3 Pass:** **60/62 (96.8%)**
- **Latency (native FFI, warm):** **p50 = 3.88 ms** | **p95 = 30.88 ms** *(cold first-touch: p50 = 25.55 ms, p95 = 354.51 ms)*

| ID | Region | Query | Top-1 | Err (m) | Level | Shards | ms | Top Label |
|---|---|---|:---:|---:|---|---|---:|---|
| `us_ny_esb` | US-NY | `350 5th Ave, New York, NY 10118` | **PASS** | 35 | `rooftop` | `us_ny,us_nj,gb_eng_n,us_oh` | 37.2 | 350 5th Avenue, New York, 10118 |
| `us_ny_tsq` | US-NY | `Times Square, New York, NY` | **PASS** | 113 | `poi` | `us_ny` | 17.4 | Times Square, New York |
| `us_tx_cap` | US-TX | `1100 Congress Ave, Austin, TX 78701` | **PASS** | 147 | `interpolated` | `us_tx,mx_mx,eu_east` | 16.0 | 1100 Congress Avenue, Austin, 78701, Texas |
| `us_tx_hou` | US-TX | `1601 Smith St, Houston, TX 77002` | **PASS** | 225 | `interpolated` | `us_tx` | 8.5 | 1601 Smith Street, Houston, 77002, Texas |
| `us_ca_sf` | US-CA | `4865 Mission St, San Francisco, CA 94112` | **PASS** | 0 | `parcel` | `us_ca` | 1.3 | 4865 Mission Street, San Francisco, 94112, California |
| `us_ca_conflict` | US-CA | `4865 Mission St 94112 Oakland` | **PASS** | 0 | `parcel` | `us_ca,pl_pl,sea_id_ph` | 11.7 | 4865 Mission Street, 94112 |
| `us_hi_hon` | US-HI | `2250 Kalakaua Ave, Honolulu, HI 96815` | **PASS** | 38 | `rooftop` | `us_hi,eu_balkans` | 17.0 | 2250 Kalākaua Avenue, Honolulu, 96815, Hawaii |
| `us_hi_diac` | US-HI | `Kāneʻohe, Hawaiʻi` | **PASS** | 2094 | `locality` | `us_hi` | 0.3 | Kāneʻohe, Kaneohe, Hawaii |
| `gb_downing` | GB | `10 Downing Street, London, SW1A 2AA` | **PASS** | 12 | `interpolated_building` | `gb_lon` | 0.8 | 10 Downing Street, London, SW1A 2AA |
| `gb_baker` | GB | `221B Baker Street, London` | **PASS** | 4 | `rooftop` | `ca_on,gb_lon,us_mo,us_il` | 17.1 | 221b Baker Street, London |
| `gb_typo` | GB | `10 Downing St Londn` | **PASS** | 12 | `interpolated_building` | `gb_lon` | 8.5 | 10 Downing Street, London |
| `gb_tower` | GB | `Tower Bridge, London` | **PASS** | 13 | `poi` | `gb_lon` | 0.6 | Tower Bridge, London |
| `de_friedrich` | DE | `Friedrichstraße 43, 10117 Berlin` | **PASS** | 28 | `interpolated_building` | `de_be,de_north,cz_sk_hu,pl_pl` | 12.1 | 43 Friedrichstraße, Berlin, 10117 |
| `de_decompound` | DE | `Friedrich Str 43 Berlin` | **PASS** | 79 | `rooftop` | `de_be,de_north` | 2.5 | 43 Friedrichstraße, Berlin |
| `de_brandenburg` | DE | `Brandenburger Tor, Berlin` | **PASS** | 3 | `poi` | `de_north,de_be,us_wy` | 2.2 | Brandenburg Gate, Berlin |
| `de_alex` | DE | `Alexanderplatz, Berlin` | **PASS** | 139 | `poi` | `de_be,de_north` | 0.4 | Alexanderplatz, Berlin |
| `de_typo` | DE | `Berlnn` | **PASS** | 728 | `locality` | `de_be,de_north,us_oh,us_nh` | 5.8 | Berlin |
| `fr_paris_bare` | FR | `Paris` | **PASS** | 2366 | `locality` | `fr_idf,fr_north,us_ok,us_tx` | 2.7 | Paris |
| `fr_rivoli` | FR | `99 Rue de Rivoli, 75001 Paris` | **PASS** | 311 | `rooftop` | `fr_north,fr_idf,us_tx,it_it` | 26.5 | 99 Rue de Rivoli, Paris, 75001 |
| `fr_champs` | FR | `Avenue des Champs-Élysées, Paris` | **PASS** | 90 | `street` | `fr_north,fr_idf` | 30.9 | Avenue des Champs-Élysées, Paris |
| `fr_eiffel` | FR | `Tour Eiffel, Paris` | **PASS** | 9 | `poi` | `fr_north,fr_idf` | 2.1 | Tour Eiffel, Paris |
| `jp_tokyo_kanji` | JP | `東京駅` | **PASS** | 9 | `poi` | `jp_kanto` | 0.5 | Tōkyō |
| `jp_tokyo_en` | JP | `Tokyo Station, Tokyo` | **PASS** | 9 | `poi` | `jp_kanto` | 0.6 | Tōkyō, 東京都 |
| `jp_shibuya_kanji` | JP | `東京都渋谷区` | **PASS** | 604 | `locality` | `jp_kanto` | 0.4 | 渋谷区, 東京都 |
| `jp_shinjuku_en` | JP | `Shinjuku, Tokyo` | **PASS** | 21 | `locality` | `jp_kanto` | 0.7 | 新宿区, 新宿 |
| `ca_cn_tower` | CA | `290 Bremner Blvd, Toronto` | **PASS** | 184 | `interpolated_building` | `ca_on,us_ny` | 7.8 | 290 Bremner Boulevard, Toronto |
| `ca_ottawa` | CA | `111 Wellington St, Ottawa` | **PASS** | 164 | `interpolated_building` | `ca_on,ca_qc,us_ks,us_mo` | 10.2 | 111 Wellington Street, Ottawa |
| `au_opera` | AU | `Sydney Opera House, Sydney` | **PASS** | 28 | `poi` | `au_nsw` | 0.9 | Sydney Opera House, Sydney |
| `au_george` | AU | `200 George Street, Sydney` | **PASS** | 84 | `rooftop` | `au_nsw,ca_east,ca_qc` | 6.1 | 200 George Street, Sydney |
| `olc_tokyo` | OLC | `8Q7XMQJ9+X7` | **PASS** | 169 | `plus_code` | `` | 0.6 | 成城石井 東京駅一番街店, 千代田区 (35.68244, 139.76819) |
| `olc_googleplex` | OLC | `849VCWC8+R9` | **PASS** | 8 | `plus_code` | `` | 0.4 | Focus On Wellness, Mountain View (37.42206, -122.08406) |
| `coord_london` | COORD | `51.5034, -0.1276` | **PASS** | 0 | `coordinate` | `` | 0.8 | 11 Downing Street, SW1A 2AB (51.50340, -0.12760) |
| `us_il_chi` | US-IL | `233 S Wacker Dr, Chicago, IL 60606` | **PASS** | 27 | `rooftop` | `us_il,us_mi` | 6.0 | 233 South Wacker Drive, Chicago, 60606, Illinois |
| `us_wa_sea` | US-WA | `400 Broad St, Seattle, WA 98109` | **PASS** | 1 | `rooftop` | `us_wa` | 1.7 | 400 Broad Street, Seattle, 98109, Washington |
| `us_fl_mia` | US-FL | `1001 Ocean Dr, Miami Beach, FL 33139` | **PASS** | 35 | `rooftop` | `us_fl,mx_mx,sea_id_ph,es_pt` | 21.8 | 1001 Ocean Drive, Miami, 33139 |
| `us_dc_wh` | US-DC | `1600 Pennsylvania Ave NW, Washington, DC 20500` | **PASS** | 5 | `rooftop` | `us_dc,us_md,us_va,co_pe_ec` | 28.3 | 1600 Pennsylvania Avenue Northwest, 20500 |
| `us_ma_bos` | US-MA | `700 Boylston St, Boston, MA 02116` | **PASS** | 23 | `rooftop` | `us_ma` | 3.0 | 700 Boylston Street, Boston, 02116, Massachusetts |
| `us_co_den` | US-CO | `1701 Wynkoop St, Denver, CO 80202` | **PASS** | 66 | `rooftop` | `us_co,latam_central,sea_id_ph` | 13.2 | 1701 Wynkoop Street, Denver, Colorado |
| `us_ga_atl` | US-GA | `225 Baker St NW, Atlanta, GA 30313` | **PASS** | 92 | `rooftop` | `us_ga,af_east` | 17.0 | 225 Baker Street Northwest, Atlanta, 30313, Georgia |
| `us_nv_lv` | US-NV | `3600 S Las Vegas Blvd, Las Vegas, NV 89109` | **FAIL** | 747 | `street` | `us_ca,us_nv,us_ut,us_tx` | 61.2 | South Las Vegas Boulevard, Las Vegas, 89109, Nevada |
| `us_az_phx` | US-AZ | `201 E Jefferson St, Phoenix, AZ 85004` | **PASS** | 103 | `rooftop` | `us_az` | 5.2 | 201 East Jefferson Street, Phoenix, 85004, Arizona |
| `us_pa_phi` | US-PA | `520 Chestnut St, Philadelphia, PA 19106` | **FAIL** | 3203 | `interpolated_building` | `us_pa,af_north,us_nj,dk_fi_is` | 38.0 | 520 Chestnut Street |
| `us_la_nola` | US-LA | `700 Decatur St, New Orleans, LA 70116` | **PASS** | 71 | `rooftop` | `us_la,sea_id_ph,af_west,se_no` | 27.7 | 700 Decatur Street, New Orleans, 70116, Louisiana |
| `us_or_pdx` | US-OR | `1005 W Burnside St, Portland, OR 97209` | **PASS** | 11 | `rooftop` | `us_or,us_ut,mx_mx,us_wa` | 16.2 | 1005 West Burnside Street, Portland, 97209 |
| `nl_ams` | NL | `Damrak 1, 1012 LG Amsterdam` | **PASS** | 110 | `rooftop` | `nl_nl,asia_pk_ir,cz_sk_hu,pl_pl` | 11.8 | 1 Damrak, Amsterdam, 1012 |
| `es_mad` | ES | `Puerta del Sol, Madrid` | **PASS** | 2 | `poi` | `es_pt,cn_west,sea_id_ph,co_pe_ec` | 28.7 | Puerta del Sol, Madrid |
| `it_rom` | IT | `Colosseo, Roma` | **PASS** | 9 | `poi` | `it_it` | 0.4 | Colosseum, Roma |
| `ch_zrh` | CH | `Bahnhofstrasse 1, 8001 Zurich` | **PASS** | 31 | `rooftop` | `ch_li,se_no,eu_balkans,sea_id_ph` | 14.8 | 1 Bahnhofstrasse, Zürich, 8001 |
| `kr_seoul` | KR | `서울특별시` | **PASS** | 32 | `locality` | `kr_kr` | 0.2 | 서울특별시 |
| `sg_mbs` | SG | `Marina Bay Sands, Singapore` | **PASS** | 174 | `poi` | `sea_id_ph` | 4.7 | Marina Bay Sands, Singapore |
| `in_taj` | IN | `Taj Mahal, Agra` | **PASS** | 9 | `poi` | `in_north,in_south` | 2.6 | Tāj Mahal, Agra |
| `mx_cdmx` | MX | `Zocalo, Ciudad de Mexico` | **PASS** | 4 | `fallback_locality` | `mx_mx` | 1.7 | Ciudad de México |
| `br_sp` | BR | `Avenida Paulista, Sao Paulo` | **PASS** | 83 | `street` | `br_se,br_other,af_east` | 15.4 | Avenida Paulista, São Paulo |
| `ae_burj` | AE | `Burj Khalifa, Dubai` | **PASS** | 20 | `poi` | `asia_pk_ir,ae_gulf` | 2.6 | Burj Khalifa, Dubai |
| `za_cpt` | ZA | `Table Mountain, Cape Town` | **PASS** | 350 | `poi` | `za_south_af` | 0.3 | Table Mountain, Cape Town |
| `nz_akl` | NZ | `Sky Tower, Auckland` | **PASS** | 6 | `poi` | `nz_nz,us_oh,gb_lon` | 14.2 | Sky Tower, Auckland |
| `cn_bj` | CN | `北京市` | **PASS** | 1384 | `locality` | `cn_north` | 0.6 | 北京市 |
| `cn_sh` | CN | `Shanghai` | **PASS** | 488 | `locality` | `cn_east` | 0.1 | 上海市 |
| `eg_cairo` | EG | `Cairo` | **PASS** | 3 | `locality` | `af_north` | 0.3 | القاهرة |
| `th_bkk` | TH | `Bangkok` | **PASS** | 261 | `locality` | `sea_id_ph,sea_th_vn` | 2.5 | Bangkok |
| `ru_msk` | RU | `Moscow` | **PASS** | 419 | `locality` | `eu_east,ru_west` | 1.1 | Moscow |
| `ke_nbo` | KE | `Nairobi` | **PASS** | 618 | `locality` | `af_east` | 0.7 | Nairobi |
