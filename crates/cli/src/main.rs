mod args;
mod batch;
mod eval;
mod format_out;
mod mcp;
mod osm_sync;
mod pull;
mod pull_mobile;
mod serve;
mod txg_cli;

use args::{parse_bbox_arg, Cli, Commands, PackMobileMode};
use batch::run_batch;
use format_out::{
    check_audit_invariants, parse_bbox, parse_env_bool, print_audit, print_search_response,
};
use pull::{cmd_pull, cmd_pull_txg, cmd_update, DEFAULT_MANIFEST_URL, DEFAULT_TXG_MANIFEST_URL};
use pull_mobile::{cmd_pull_mobile, parse_lat_lon_arg};

use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use clap::Parser;
use rayon::prelude::*;
use texspace_engine::{
    parse_relational_query, to_compact_nearby_json, to_compact_reverse_json,
    to_compact_search_json, to_compact_structured_json, to_pelias_geojson,
    to_pelias_nearby_geojson, to_pelias_reverse_geojson, to_pelias_structured_geojson,
    CardinalDirection, NearbyQuery, QueryOptions, RankingProfile, ReverseOptions, StructuredQuery,
    TexspaceEngine,
};
use texspace_index::shard::{
    build_router_db, enrich_shard_with_geonames, prune_geonames_from_shard,
    prune_wikidata_from_shard,
};
use texspace_index::{
    build_metro_pack, build_world_base_pack, export_wasm_pack_data, BuildConfig, GeoIpBuilder,
    GeoIpReader, IndexBuilder, IndexReader, MetroPackConfig, MobileAddressMode, RouterReader,
    ShardInput, TimezoneBuilder, TimezoneReader, WorldBaseConfig,
};
use texspace_ingest::{
    buildings, geonames, oa, osm, overlay, overture, parcels, wikidata, wof, Layer, RawAddress,
    RawEntity, RawParcel,
};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    // Always send tracing diagnostics to stderr so stdout stays pure JSON/CSV/JSON-RPC for MCP & batch pipelines.
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();

    match cli.command {
        Commands::Build {
            out,
            wof: wof_path,
            osm: osm_paths,
            oa: oa_paths,
            parcels: parcel_paths,
            geonames: gn_path,
            wikidata: wikidata_paths,
            overture_places,
            overture_divisions,
            overture_roads,
            overture_postcodes,
            bbox,
            max_attr_cells,
            no_audit,
        } => {
            let bbox_filter = parse_bbox(bbox.as_deref())?;
            let mut entities: Vec<RawEntity> = Vec::new();
            let mut addresses: Vec<RawAddress> = Vec::new();
            let mut parcel_rows: Vec<RawParcel> = Vec::new();

            if let Some(p) = wof_path {
                entities.extend(wof::read_wof_sqlite(&p)?);
            }
            for p in osm_paths {
                let mut res = osm::read_osm_pbf(&p)?;
                entities.append(&mut res.entities);
                addresses.append(&mut res.addresses);
            }
            for p in oa_paths {
                addresses.extend(oa::read_openaddresses_dir(&p)?);
            }
            for p in parcel_paths {
                parcel_rows.extend(parcels::read_parcels_path(&p)?);
            }
            if let Some(p) = gn_path {
                entities.extend(geonames::read_geonames_tsv(&p)?);
            }
            for p in wikidata_paths {
                entities.extend(wikidata::read_wikidata_tsv(&p)?);
            }
            for p in overture_places {
                entities.extend(overture::read_overture_places_tsv(&p)?);
            }
            for p in overture_divisions {
                entities.extend(overture::read_overture_divisions_tsv(&p)?);
            }
            for p in overture_roads {
                entities.extend(overture::read_overture_roads_tsv(&p)?);
            }
            for p in overture_postcodes {
                entities.extend(overture::read_overture_postcodes_tsv(&p)?);
            }

            if let Some((min_la, min_lo, max_la, max_lo)) = bbox_filter {
                let in_box = |la: f64, lo: f64| {
                    la >= min_la && la <= max_la && lo >= min_lo && lo <= max_lo
                };
                entities.retain(|e| e.layer == Layer::Country || in_box(e.lat, e.lon));
                addresses.retain(|a| in_box(a.lat, a.lon));
                parcel_rows.retain(|p| in_box(p.lat, p.lon));
            }

            let config = BuildConfig {
                max_attr_cells,
                ..BuildConfig::default()
            };
            let report = IndexBuilder::new(config).build(&out, entities, addresses, parcel_rows)?;
            println!(
                "\nBuilt {} in {:.2}s ({:.2} MB)",
                out.display(),
                report.elapsed_secs,
                report.db_size_bytes as f64 / (1024.0 * 1024.0)
            );
            println!(
                "  entities={}  attributes={}  trigrams={}  cell_links={}  addresses={}  parcels={} (linked={})",
                report.entities,
                report.attributes,
                report.trigrams,
                report.attr_entity_cells,
                report.addresses,
                report.parcels,
                report.parcels_linked
            );

            if !no_audit {
                let reader = IndexReader::open(&out)?;
                let audit = reader.audit(&out, 15)?;
                print_audit(&audit);
            }
        }

        Commands::BuildParcels {
            core,
            parcels: parcel_paths,
            bbox,
            out,
        } => {
            let bbox_filter = parse_bbox(bbox.as_deref())?;
            let mut parcel_rows = Vec::new();
            for p in parcel_paths {
                parcel_rows.extend(parcels::read_parcels_path(&p)?);
            }
            if let Some((min_la, min_lo, max_la, max_lo)) = bbox_filter {
                parcel_rows.retain(|p| {
                    p.lat >= min_la && p.lat <= max_la && p.lon >= min_lo && p.lon <= max_lo
                });
            }
            let report = IndexBuilder::build_parcels_db(&core, &out, parcel_rows)?;
            println!(
                "\nBuilt {} in {:.2}s ({:.2} MB) — parcels={} (linked_to_streets={})",
                out.display(),
                report.elapsed_secs,
                report.db_size_bytes as f64 / (1024.0 * 1024.0),
                report.parcels,
                report.parcels_linked
            );
        }

        Commands::BuildBuildings {
            buildings: bld_paths,
            out,
        } => {
            let mut bld_rows = Vec::new();
            for p in bld_paths {
                bld_rows.extend(buildings::read_buildings_tsv(&p)?);
            }
            let report = IndexBuilder::build_buildings_db(&out, &bld_rows)?;
            println!(
                "\nBuilt {} in {:.2}s ({:.2} MB) — buildings={}",
                out.display(),
                report.elapsed_secs,
                report.db_size_bytes as f64 / (1024.0 * 1024.0),
                report.buildings
            );
        }

        Commands::BuildOverlay { input, out } => {
            let mut entities = Vec::new();
            for p in &input {
                entities.extend(overlay::read_overlay_table(p)?);
            }
            if entities.is_empty() {
                bail!("no valid overlay entities parsed from {:?}", input);
            }
            let report = IndexBuilder::new(BuildConfig::default())
                .build(&out, entities, Vec::new(), Vec::new())?;
            println!(
                "\nBuilt private overlay shard {} in {:.2}s ({:.2} KB) — entities={} attributes={}",
                out.display(),
                report.elapsed_secs,
                report.db_size_bytes as f64 / 1024.0,
                report.entities,
                report.attributes
            );
        }

        Commands::BuildRouter { dir, out } => {
            let shards_dir = dir.join("shards");
            let mut inputs = Vec::new();
            if shards_dir.is_dir() {
                let mut entries: Vec<_> = std::fs::read_dir(&shards_dir)?
                    .filter_map(|e| e.ok())
                    .collect();
                entries.sort_by_key(|e| e.file_name());
                for entry in entries {
                    let sdir = entry.path();
                    if !sdir.is_dir() {
                        continue;
                    }
                    let core = sdir.join("core.db");
                    if !core.exists() {
                        continue;
                    }
                    let parcels_db = sdir.join("parcels.db");
                    let name = entry.file_name().to_string_lossy().into_owned();
                    inputs.push(ShardInput {
                        name,
                        core_path: core,
                        parcels_path: parcels_db.exists().then_some(parcels_db),
                    });
                }
            }
            let out_path = out.unwrap_or_else(|| dir.join("router.db"));
            let report = build_router_db(&inputs, &out_path)?;
            println!(
                "\nBuilt router v3 (RoaringBitmap + prominence + admin trigrams) {} in {:.2}s ({:.2} MB)",
                out_path.display(),
                report.elapsed_secs,
                report.db_size_bytes as f64 / (1024.0 * 1024.0)
            );
            println!(
                "  shards={}  distinct_attributes={}  distinct_apns={}  admin_places={}  admin_trigrams={}",
                report.shards,
                report.distinct_attributes,
                report.distinct_apns,
                report.admin_places,
                report.admin_trigrams
            );
        }

        Commands::EnrichPlanet {
            dir,
            cities_tsv,
            landmarks_tsv,
            overture_places_tsv,
            wikidata_tsv,
            staging_places,
            staging_postcodes,
            prune_geonames,
            prune_wikidata,
            shards,
            min_pop,
        } => {
            let t0 = Instant::now();
            let cities = match cities_tsv {
                Some(p) => geonames::read_geonames_cities_tsv(&p, min_pop)?,
                None => Vec::new(),
            };
            let mut landmarks = match landmarks_tsv {
                Some(p) => geonames::read_geonames_tsv(&p)?,
                None => Vec::new(),
            };
            if let Some(p) = overture_places_tsv {
                landmarks.extend(overture::read_overture_places_tsv(&p)?);
            }
            if let Some(p) = wikidata_tsv {
                landmarks.extend(wikidata::read_wikidata_tsv(&p)?);
            }
            let shard_filter: Option<std::collections::HashSet<String>> = shards.map(|s| {
                s.split(',')
                    .map(|x| x.trim().to_string())
                    .filter(|x| !x.is_empty())
                    .collect()
            });
            let shards_dir = dir.join("shards");
            let staging_dir = dir.join("staging");
            let mut shard_cores: Vec<(String, PathBuf)> = Vec::new();
            if shards_dir.is_dir() {
                let mut entries: Vec<_> = std::fs::read_dir(&shards_dir)?
                    .filter_map(|e| e.ok())
                    .collect();
                entries.sort_by_key(|e| e.file_name());
                for entry in entries {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if let Some(ref flt) = shard_filter {
                        if !flt.contains(&name) {
                            continue;
                        }
                    }
                    let sdir = entry.path();
                    let core = sdir.join("core.db");
                    if sdir.is_dir() && core.exists() {
                        shard_cores.push((name, core));
                    }
                }
            }
            if shard_cores.is_empty() {
                bail!("no shards found under {}", shards_dir.display());
            }
            type EnrichOutcome = (usize, usize, texspace_index::ShardEnrichStats);
            let results: Vec<(String, Result<EnrichOutcome>)> =
                shard_cores
                    .par_iter()
                    .map(|(name, core)| {
                        let res = (|| -> Result<EnrichOutcome> {
                            let (mut pruned_ents, mut pruned_attrs) = if prune_geonames {
                                prune_geonames_from_shard(core)?
                            } else {
                                (0, 0)
                            };
                            if prune_wikidata {
                                let (we, wa) = prune_wikidata_from_shard(core)?;
                                pruned_ents += we;
                                pruned_attrs += wa;
                            }
                            if staging_places || staging_postcodes {
                                let mut combined: Vec<RawEntity> = Vec::new();
                                if staging_places {
                                    let ptsv = staging_dir.join(name).join("places.tsv");
                                    if ptsv.exists() {
                                        combined.extend(overture::read_overture_places_tsv(&ptsv)?);
                                    }
                                }
                                if staging_postcodes {
                                    let pctsv = staging_dir.join(name).join("postcodes.tsv");
                                    if pctsv.exists() {
                                        combined
                                            .extend(overture::read_overture_postcodes_tsv(&pctsv)?);
                                    }
                                }
                                combined.extend(landmarks.iter().cloned());
                                let st = enrich_shard_with_geonames(core, &cities, &combined)?;
                                return Ok((pruned_ents, pruned_attrs, st));
                            }
                            let st = enrich_shard_with_geonames(core, &cities, &landmarks)?;
                            Ok((pruned_ents, pruned_attrs, st))
                        })();
                        (name.clone(), res)
                    })
                    .collect();

            let mut total_pruned_ents = 0usize;
            let mut total_pruned_attrs = 0usize;
            let mut total_cities = 0usize;
            let mut total_landmarks = 0usize;
            let mut total_new_attrs = 0usize;
            for (name, res) in results {
                let (pe, pa, st) = res.with_context(|| format!("enriching shard {name}"))?;
                total_pruned_ents += pe;
                total_pruned_attrs += pa;
                total_cities += st.cities_updated;
                total_landmarks += st.landmarks_added;
                total_new_attrs += st.new_attributes;
            }
            println!(
                "\nEnriched {} shards in {:.2}s — pruned_gn_ents={}  pruned_gn_attrs={}  cities_updated={}  landmarks_added={}  new_attributes={}",
                shard_cores.len(),
                t0.elapsed().as_secs_f64(),
                total_pruned_ents,
                total_pruned_attrs,
                total_cities,
                total_landmarks,
                total_new_attrs
            );
        }

        Commands::ExtractOsmAddresses { osm, out, poi_out } => {
            let t0 = Instant::now();
            let (addresses, pois) = osm::read_osm_addresses_and_pois(&osm, poi_out.is_some())?;
            if let Some(parent) = out.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            let mut wtr = csv::Writer::from_path(&out)?;
            wtr.write_record(["LON", "LAT", "NUMBER", "STREET", "CITY", "POSTCODE"])?;
            for a in &addresses {
                wtr.write_record([
                    format!("{:.6}", a.lon),
                    format!("{:.6}", a.lat),
                    a.housenumber.clone(),
                    a.street_display.clone(),
                    a.city.clone(),
                    a.postcode.clone(),
                ])?;
            }
            wtr.flush()?;
            if let Some(ref ppath) = poi_out {
                use std::io::Write;
                if let Some(parent) = ppath.parent() {
                    if !parent.as_os_str().is_empty() {
                        std::fs::create_dir_all(parent)?;
                    }
                }
                let mut pf = std::io::BufWriter::new(std::fs::File::create(ppath)?);
                writeln!(pf, "id\tname\tcategory\tconfidence\tlat\tlon\talt_names\tbrand")?;
                for p in &pois {
                    writeln!(
                        pf,
                        "{}\t{}\t{}\t0.95\t{:.6}\t{:.6}\t{}\t{}",
                        p.id, p.name, p.category, p.lat, p.lon, p.alt_names, p.brand
                    )?;
                }
                pf.flush()?;
            }
            println!(
                "Extracted {} OSM rooftops & {} POIs from {} -> {} in {:.2}s",
                addresses.len(),
                pois.len(),
                osm.display(),
                out.display(),
                t0.elapsed().as_secs_f64()
            );
        }

        Commands::Pull {
            target,
            out,
            txg: _txg,
            sqlite,
            mobile,
            near,
            compact_geo,
            no_world_base,
            dry_run,
            with_buildings,
            with_parcels,
            with_geoip,
            with_tz,
            with_all,
            list,
            manifest,
            jobs,
            force,
        } => {
            if mobile || near.is_some() {
                let target_str = target.as_deref().unwrap_or("world_base,sf_bay");
                let manifest_url = manifest
                    .as_deref()
                    .unwrap_or("https://shards.texspace.dev/mobile/latest.json");
                let near_coord = match near.as_deref() {
                    Some(raw) => Some(parse_lat_lon_arg(raw)?),
                    None => None,
                };
                cmd_pull_mobile(
                    target_str,
                    &out,
                    near_coord,
                    compact_geo,
                    no_world_base,
                    dry_run,
                    list,
                    manifest_url,
                    jobs,
                    force,
                )?;
            } else if sqlite {
                let target_str = target.as_deref().unwrap_or("us_ca");
                let manifest_url = manifest.as_deref().unwrap_or(DEFAULT_MANIFEST_URL);
                cmd_pull(
                    target_str,
                    &out,
                    with_buildings || with_all,
                    with_parcels || with_all,
                    with_geoip || with_all,
                    with_tz || with_all,
                    list,
                    manifest_url,
                    jobs,
                    force,
                )?;
            } else {
                let target_str = target.as_deref().unwrap_or("us_ca");
                let manifest_url = manifest.as_deref().unwrap_or(DEFAULT_TXG_MANIFEST_URL);
                cmd_pull_txg(
                    target_str,
                    &out,
                    with_buildings,
                    with_parcels,
                    with_geoip || with_all,
                    dry_run,
                    list,
                    manifest_url,
                    jobs,
                    force,
                )?;
            }
        }

        Commands::Update {
            db,
            check,
            with_buildings,
            with_parcels,
            with_geoip,
            with_tz,
            with_all,
            prune_delta,
            manifest,
            jobs,
            force,
        } => {
            cmd_update(
                &db,
                check,
                with_buildings || with_all,
                with_parcels || with_all,
                with_geoip || with_all,
                with_tz || with_all,
                prune_delta,
                manifest.as_deref(),
                jobs,
                force,
            )?;
        }

        Commands::PackMobile { mode } => match mode {
            PackMobileMode::Metro {
                from,
                id,
                bbox,
                out,
                address_mode,
                max_deviation_m,
                anchor_stride,
            } => {
                let parsed_bbox = parse_bbox_arg(&bbox)?;
                let addr_mode = MobileAddressMode::from_str(&address_mode)?;
                let cfg = MetroPackConfig {
                    pack_id: id,
                    bbox: parsed_bbox,
                    address_mode: addr_mode,
                    compact_max_deviation_m: max_deviation_m,
                    compact_anchor_stride: anchor_stride,
                    ..MetroPackConfig::default()
                };
                let rep = build_metro_pack(&from, &out, &cfg)?;
                println!("{}", serde_json::to_string_pretty(&rep)?);
            }
            PackMobileMode::WorldBase {
                from,
                out,
                min_locality_pop,
                min_landmark_pop,
                include_postcodes,
            } => {
                let cfg = WorldBaseConfig {
                    min_locality_pop,
                    min_landmark_pop,
                    include_postcodes,
                    ..WorldBaseConfig::default()
                };
                let rep = build_world_base_pack(&from, &out, &cfg)?;
                println!("{}", serde_json::to_string_pretty(&rep)?);
            }
        },

        Commands::PackWasm {
            from,
            id,
            name,
            bbox,
            context,
            address_mode,
            out,
        } => {
            let t0 = Instant::now();
            let parsed_bbox = parse_bbox_arg(&bbox)?;
            let addr_mode = MobileAddressMode::from_str(&address_mode)?;
            let fallback_ctx = if context.trim().is_empty() {
                name.as_str()
            } else {
                context.trim()
            };
            let (raw_ents, raw_addrs, addrs_in) =
                export_wasm_pack_data(&from, parsed_bbox, fallback_ctx, addr_mode)?;
            let header = texspace_wasm::PackHeader {
                id: id.clone(),
                name: name.clone(),
                bbox: [parsed_bbox.0, parsed_bbox.1, parsed_bbox.2, parsed_bbox.3],
                entities: raw_ents.len() as u32,
                addresses: raw_addrs.len() as u32,
            };
            let wasm_ents: Vec<texspace_wasm::WasmEntity> = raw_ents
                .into_iter()
                .map(|e| texspace_wasm::WasmEntity {
                    layer: e.layer,
                    lat: e.lat,
                    lon: e.lon,
                    pop_u8: e.pop_u8,
                    name: e.name,
                    context: e.context,
                    norm: e.norm,
                })
                .collect();
            let wasm_addrs: Vec<texspace_wasm::WasmAddress> = raw_addrs
                .into_iter()
                .map(|a| texspace_wasm::WasmAddress {
                    street_idx: a.street_idx,
                    lat: a.lat,
                    lon: a.lon,
                    hn: a.hn,
                    hn_norm: String::new(),
                    hn_num: None,
                    postcode: a.postcode,
                })
                .collect();
            let encoded = texspace_wasm::encode_txw(&header, &wasm_ents, &wasm_addrs);
            let raw_bytes = encoded.len();
            if let Some(parent) = out.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            let out_bytes = if out
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("zst"))
            {
                let tmp_raw = out.with_extension("txw.tmp");
                std::fs::write(&tmp_raw, &encoded)?;
                let st = std::process::Command::new("zstd")
                    .args(["-12", "-T0", "--force", "-q"])
                    .arg(&tmp_raw)
                    .arg("-o")
                    .arg(&out)
                    .status()
                    .context("running `zstd` to compress .txw.zst pack")?;
                let _ = std::fs::remove_file(&tmp_raw);
                anyhow::ensure!(st.success(), "zstd compression failed for {}", out.display());
                std::fs::metadata(&out)?.len() as usize
            } else {
                std::fs::write(&out, &encoded)?;
                raw_bytes
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "id": id,
                    "name": name,
                    "bbox": [parsed_bbox.0, parsed_bbox.1, parsed_bbox.2, parsed_bbox.3],
                    "entities": header.entities,
                    "addresses_input": addrs_in,
                    "addresses_kept": header.addresses,
                    "raw_bytes": raw_bytes,
                    "out_bytes": out_bytes,
                    "elapsed_secs": (t0.elapsed().as_secs_f64() * 100.0).round() / 100.0,
                }))?
            );
        }

        Commands::PackTxg {
            from,
            out,
            shards,
            router_only,
            format,
            codec,
            jobs,
        } => {
            txg_cli::run_pack_txg(
                &from,
                &out,
                shards.as_deref(),
                router_only,
                &format,
                &codec,
                jobs,
            )?;
        }

        Commands::RepackTxg {
            input,
            out,
            codec,
            jobs,
        } => {
            txg_cli::run_repack_txg(&input, &out, &codec, jobs)?;
        }

        Commands::PackTzTxg { from, out } => {
            let t0 = Instant::now();
            let stats = texspace_index::pack_tz_db_to_txg(&from, &out)?;
            println!(
                "Packed {} ({} zones, {} polygons, root {:.1} KB, total {:.2} MB) in {:.2}s",
                out.display(),
                stats.zones,
                stats.polys,
                stats.root_bytes as f64 / 1024.0,
                stats.total_bytes as f64 / 1e6,
                t0.elapsed().as_secs_f64(),
            );
        }

        Commands::PackLayer {
            input,
            name,
            description,
            id_prop,
            simplify,
            out,
        } => {
            let t0 = Instant::now();
            let stats = texspace_txg::pack_geojson_to_layer_txg(
                &input,
                &out,
                &name,
                &description,
                id_prop.as_deref(),
                simplify,
            )?;
            println!(
                "Packed TXGL layer {} ({} features, {} polygons, root {:.1} KB, total {:.2} MB) in {:.2}s",
                out.display(),
                stats.features,
                stats.polygons,
                stats.root_bytes as f64 / 1024.0,
                stats.total_bytes as f64 / 1e6,
                t0.elapsed().as_secs_f64(),
            );
        }

        Commands::PackOverlay {
            input,
            name,
            description,
            out,
        } => {
            let t0 = Instant::now();
            let stats = texspace_txg::pack_sites_to_overlay_txg(&input, &out, &name, &description)?;
            println!(
                "Packed TXGO overlay {} ({} sites, {} terms, {} site blks, root {:.1} KB, total {:.2} KB) in {:.2}s",
                out.display(),
                stats.sites,
                stats.terms,
                stats.site_blocks,
                stats.root_bytes as f64 / 1024.0,
                stats.total_bytes as f64 / 1024.0,
                t0.elapsed().as_secs_f64(),
            );
        }

        Commands::Txg {
            txg,
            mode,
            query,
            lat,
            lon,
            focus_lat,
            focus_lon,
            radius,
            category,
            layers,
            overlays,
            spatial,
            geometry,
            no_reverse,
            no_timezone,
            limit,
            json,
        } => {
            txg_cli::run_txg_query(
                &txg,
                &mode,
                query.as_deref(),
                lat,
                lon,
                focus_lat,
                focus_lon,
                radius,
                category.as_deref(),
                &layers,
                &overlays,
                spatial,
                geometry,
                no_reverse,
                no_timezone,
                limit,
                json,
            )?;
        }

        Commands::Audit { db, top, check } => {
            if let Some(router_path) = RouterReader::resolve_router_path(&db) {
                let router = RouterReader::open(&router_path)?;
                println!(
                    "=== Partitioned Index Router ({}, {} shards) ===",
                    router_path.display(),
                    router.shards().len()
                );
                for sd in router.shards() {
                    println!("\n--- Shard [{}] ({}) ---", sd.name, sd.core_path.display());
                    let reader = IndexReader::open_with_parcels(
                        &sd.core_path,
                        sd.parcels_path.as_deref(),
                    )?;
                    let report = reader.audit(&sd.core_path, top)?;
                    print_audit(&report);
                    if check {
                        check_audit_invariants(&report, &sd.name)?;
                    }
                }
            } else {
                let reader = IndexReader::open(&db)?;
                let report = reader.audit(&db, top)?;
                print_audit(&report);
                if check {
                    check_audit_invariants(&report, "index")?;
                }
            }
        }

        Commands::Query {
            db,
            overlay: overlays,
            text,
            limit,
            profile,
            explain,
            compact,
            json,
            pelias,
            focus_lat,
            focus_lon,
            bbox,
        } => {
            if eval::is_txg_path(&db) {
                let t0 = Instant::now();
                let ov_strs: Vec<String> = overlays
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                let engine = texspace_txg::TxgLocalEngine::open(&db)?.with_overlays(ov_strs);
                let opts = texspace_txg::TxgQueryOptions {
                    limit,
                    focus_lat,
                    focus_lon,
                };
                let resp = engine.search(&text, &opts)?;
                if json || compact || pelias {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                } else {
                    println!(
                        "Query: \"{}\" ({:.2} ms | TXG v4 mmap | rtts={} ranges={} cache_hits={} bytes={:.1} KB)",
                        text,
                        t0.elapsed().as_secs_f64() * 1000.0,
                        resp.range_stats.rtt_rounds,
                        resp.range_stats.range_requests,
                        resp.range_stats.cache_hits,
                        resp.range_stats.bytes_fetched as f64 / 1024.0,
                    );
                    if resp.results.is_empty() {
                        println!("  (no results)");
                    }
                    for (i, r) in resp.results.iter().enumerate() {
                        println!(
                            "  {}. {} [{}/{}]  ({:.5}, {:.5})  score={:.2} conf={:.2}",
                            i + 1,
                            r.label,
                            r.layer,
                            r.match_level,
                            r.lat,
                            r.lon,
                            r.score,
                            r.confidence,
                        );
                    }
                }
            } else {
                let engine = TexspaceEngine::open_with_overlays(&db, &overlays)?;
                let opts = QueryOptions {
                    limit,
                    focus_point: focus_lat.zip(focus_lon),
                    boundary_rect: parse_bbox(bbox.as_deref())?,
                    explain,
                    profile: RankingProfile::from_str(&profile)?,
                    ..QueryOptions::default()
                };
                let resp = engine.query(&text, &opts)?;
                if compact {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&to_compact_search_json(&resp))?
                    );
                } else if pelias {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&to_pelias_geojson(&resp))?
                    );
                } else if json {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                } else {
                    print_search_response(&resp);
                }
            }
        }

        Commands::Structured {
            db,
            overlay: overlays,
            address,
            housenumber,
            street,
            unit,
            locality,
            region,
            postalcode,
            apn,
            profile,
            limit,
            explain,
            compact,
            json,
            pelias,
        } => {
            if eval::is_txg_path(&db) {
                let t0 = Instant::now();
                let ov_strs: Vec<String> = overlays
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                let engine = texspace_txg::TxgLocalEngine::open(&db)?.with_overlays(ov_strs);
                let sq = texspace_txg::TxgStructuredQuery {
                    housenumber,
                    street: street.or(address),
                    unit,
                    locality,
                    region,
                    postcode: postalcode,
                    ..texspace_txg::TxgStructuredQuery::default()
                };
                let _ = apn;
                let opts = texspace_txg::TxgQueryOptions {
                    limit,
                    ..texspace_txg::TxgQueryOptions::default()
                };
                let resp = engine.structured(&sq, &opts)?;
                if json || compact || pelias {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                } else {
                    println!(
                        "Structured: \"{}\" ({:.2} ms | TXG v4 mmap)",
                        resp.composed_query,
                        t0.elapsed().as_secs_f64() * 1000.0,
                    );
                    for (i, r) in resp.results.iter().enumerate() {
                        println!(
                            "  {}. {} [{}/{}] ({:.5}, {:.5}) score={:.2} conf={:.2} conflicts={:?}",
                            i + 1,
                            r.hit.label,
                            r.hit.layer,
                            r.hit.match_level,
                            r.hit.lat,
                            r.hit.lon,
                            r.hit.score,
                            r.hit.confidence,
                            r.field_conflicts
                        );
                    }
                }
            } else {
                let engine = TexspaceEngine::open_with_overlays(&db, &overlays)?;
                let req = StructuredQuery {
                    address,
                    housenumber,
                    street,
                    unit,
                    locality,
                    region,
                    postalcode,
                    apn,
                    profile: RankingProfile::from_str(&profile)?,
                    limit,
                    explain,
                    ..StructuredQuery::default()
                };
                let resp = engine.structured(&req)?;
                if compact {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&to_compact_structured_json(&resp))?
                    );
                } else if pelias {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&to_pelias_structured_geojson(&resp))?
                    );
                } else if json {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                } else {
                    println!(
                        "Structured: \"{}\" ({:.2} ms | field_conflicts={:?})",
                        resp.canonical_query, resp.timings.total_ms, resp.field_conflicts
                    );
                    for (i, r) in resp.results.iter().enumerate() {
                        println!(
                            "  {}. {} [{}/{} | level={}] ({:.5}, {:.5}) score={:.2} conf={:.2}",
                            i + 1,
                            r.label,
                            r.source.as_str(),
                            r.layer.as_str(),
                            r.match_level,
                            r.lat,
                            r.lon,
                            r.score,
                            r.confidence
                        );
                    }
                }
            }
        }

        Commands::Nearby {
            db,
            overlay: overlays,
            query,
            what,
            anchor,
            lat,
            lon,
            radius_m,
            direction,
            limit,
            compact,
            json,
            pelias,
        } => {
            if eval::is_txg_path(&db) {
                let t0 = Instant::now();
                let ov_strs: Vec<String> = overlays
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                let engine = texspace_txg::TxgLocalEngine::open(&db)?.with_overlays(ov_strs);
                let q_text = match (&query, &what, &anchor) {
                    (Some(q), _, _) if !q.trim().is_empty() => Some(q.clone()),
                    (_, Some(w), Some(a)) => Some(format!("{w} near {a}")),
                    (_, _, Some(a)) => Some(a.clone()),
                    _ => None,
                };
                let req = texspace_txg::TxgNearbyRequest {
                    query: q_text,
                    category: what,
                    lat,
                    lon,
                    radius_m: radius_m.unwrap_or(2000.0),
                    limit,
                    include_planet: true,
                    include_overlays: true,
                    focus_lat: None,
                    focus_lon: None,
                    direction,
                };
                let resp = engine.nearby(&req)?;
                if json || compact || pelias {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                } else {
                    println!(
                        "Nearby filter={:?} anchor={:?} r={:.0}m dir={:?} ({:.2} ms | TXG v4 mmap)",
                        resp.filter,
                        resp.anchor_label,
                        resp.radius_m,
                        resp.direction,
                        t0.elapsed().as_secs_f64() * 1000.0
                    );
                    for (i, r) in resp.results.iter().enumerate() {
                        println!(
                            "  {}. {} [{}]  ({:.5}, {:.5})  dist={:.0}m ({:.0}°)",
                            i + 1,
                            r.label,
                            r.layer,
                            r.lat,
                            r.lon,
                            r.distance_m,
                            r.bearing_deg
                        );
                    }
                }
            } else {
                let engine = TexspaceEngine::open_with_overlays(&db, &overlays)?;
                let mut req = if let Some(raw_q) = query.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    parse_relational_query(raw_q).with_context(|| {
                        format!("could not parse relational query '{raw_q}' (e.g. 'hospitals within 2km of SFO' or '200m north of Market and Castro, SF')")
                    })?
                } else {
                    NearbyQuery::default()
                };
                if let Some(w) = what {
                    req.what = Some(w);
                }
                if let Some(a) = anchor {
                    req.anchor_query = Some(a);
                }
                if let Some(pt) = lat.zip(lon) {
                    req.anchor_point = Some(pt);
                }
                if let Some(r) = radius_m {
                    req.radius_m = r;
                }
                if let Some(d) = direction {
                    req.direction = Some(CardinalDirection::from_str(&d)?);
                }
                req.limit = limit;

                let resp = engine.nearby(&req)?;
                if compact {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&to_compact_nearby_json(&resp))?
                    );
                } else if pelias {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&to_pelias_nearby_geojson(&resp))?
                    );
                } else if json {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                } else {
                    if let Some(anc) = &resp.anchor {
                        println!(
                            "Nearby what={:?} anchor=\"{}\" ({:.5}, {:.5}) r={:.0}m dir={:?} [{:.2} ms]",
                            resp.what, anc.label, anc.lat, anc.lon, resp.radius_m, resp.direction, resp.total_ms
                        );
                    } else {
                        println!("Nearby: anchor not found ({:.2} ms)", resp.total_ms);
                    }
                    for (i, r) in resp.results.iter().enumerate() {
                        println!(
                            "  {}. {} [{}/{} | {}]  ({:.5}, {:.5})  dist={:.0}m ({})",
                            i + 1,
                            r.label,
                            r.source.as_str(),
                            r.layer.as_str(),
                            r.match_level,
                            r.lat,
                            r.lon,
                            r.distance_m,
                            r.compass
                        );
                    }
                }
            }
        }

        Commands::Reverse {
            db,
            overlay: overlays,
            lat,
            lon,
            limit,
            radius_m,
            compact,
            json,
            pelias,
        } => {
            if eval::is_txg_path(&db) {
                let t0 = Instant::now();
                let ov_strs: Vec<String> = overlays
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                let engine = texspace_txg::TxgLocalEngine::open(&db)?.with_overlays(ov_strs);
                let resp = engine.reverse(lat, lon, limit)?;
                if json || compact || pelias {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                } else {
                    println!(
                        "Reverse ({:.5}, {:.5}) [{:.2} ms | TXG v4 mmap]",
                        resp.lat,
                        resp.lon,
                        t0.elapsed().as_secs_f64() * 1000.0
                    );
                    for (i, r) in resp.results.iter().enumerate() {
                        println!(
                            "  {}. {} [{}: {}]  ({:.5}, {:.5})  dist={:.1}m conf={:.2}",
                            i + 1,
                            r.label,
                            r.layer,
                            r.match_level,
                            r.lat,
                            r.lon,
                            r.distance_m,
                            r.confidence,
                        );
                    }
                }
            } else {
                let engine = TexspaceEngine::open_with_overlays(&db, &overlays)?;
                let opts = ReverseOptions {
                    limit,
                    max_radius_m: radius_m,
                };
                let resp = engine.reverse(lat, lon, &opts)?;
                if compact {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&to_compact_reverse_json(&resp))?
                    );
                } else if pelias {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&to_pelias_reverse_geojson(&resp))?
                    );
                } else if json {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                } else {
                    println!(
                        "Reverse ({:.5}, {:.5}) [{:.2} ms | shards={:?}]",
                        resp.lat, resp.lon, resp.total_ms, resp.routed_shards
                    );
                    for (i, r) in resp.results.iter().enumerate() {
                        let apn = r
                            .apn
                            .as_deref()
                            .map(|a| format!(" apn={a}"))
                            .unwrap_or_default();
                        println!(
                            "  {}. {} [{}/{}: {}]  ({:.5}, {:.5})  dist={:.1}m conf={:.2}{}",
                            i + 1,
                            r.label,
                            r.source.as_str(),
                            r.layer.as_str(),
                            r.match_type,
                            r.lat,
                            r.lon,
                            r.distance_m,
                            r.confidence,
                            apn
                        );
                    }
                }
            }
        }

        Commands::Autocomplete {
            db,
            overlay: overlays,
            text,
            limit,
            compact,
            json,
            pelias,
            focus_lat,
            focus_lon,
            bbox,
        } => {
            if eval::is_txg_path(&db) {
                let t0 = Instant::now();
                let ov_strs: Vec<String> = overlays
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                let engine = texspace_txg::TxgLocalEngine::open(&db)?.with_overlays(ov_strs);
                let opts = texspace_txg::TxgQueryOptions {
                    limit,
                    focus_lat,
                    focus_lon,
                };
                let resp = engine.autocomplete(&text, &opts)?;
                if json || compact || pelias {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                } else {
                    println!(
                        "Autocomplete: \"{}\" ({:.2} ms | TXG v4 mmap)",
                        text,
                        t0.elapsed().as_secs_f64() * 1000.0
                    );
                    for (i, r) in resp.results.iter().enumerate() {
                        println!(
                            "  {}. {} [{}/{}]  ({:.5}, {:.5})  score={:.2} conf={:.2}",
                            i + 1,
                            r.label,
                            r.layer,
                            r.match_level,
                            r.lat,
                            r.lon,
                            r.score,
                            r.confidence,
                        );
                    }
                }
            } else {
                let engine = TexspaceEngine::open_with_overlays(&db, &overlays)?;
                let opts = QueryOptions {
                    limit,
                    focus_point: focus_lat.zip(focus_lon),
                    boundary_rect: parse_bbox(bbox.as_deref())?,
                    ..QueryOptions::default()
                };
                let resp = engine.autocomplete(&text, &opts)?;
                if compact {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&to_compact_search_json(&resp))?
                    );
                } else if pelias {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&to_pelias_geojson(&resp))?
                    );
                } else if json {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                } else {
                    print_search_response(&resp);
                }
            }
        }

        Commands::Repl {
            db,
            overlay: overlays,
            limit,
            explain,
        } => {
            if eval::is_txg_path(&db) {
                let ov_strs: Vec<String> = overlays
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                let engine = texspace_txg::TxgLocalEngine::open(&db)?.with_overlays(ov_strs);
                println!(
                    "texspace REPL (TXG v4 mmap: {}). Enter a query or Ctrl-D to quit.",
                    db.display()
                );
                let stdin = io::stdin();
                let mut stdout = io::stdout();
                let mut cache = engine.make_cache();
                loop {
                    print!("\ntexspace> ");
                    stdout.flush()?;
                    let mut line = String::new();
                    if stdin.lock().read_line(&mut line)? == 0 {
                        break;
                    }
                    let q = line.trim();
                    if q.is_empty() {
                        continue;
                    }
                    let t0 = Instant::now();
                    let opts = texspace_txg::TxgQueryOptions {
                        limit,
                        ..texspace_txg::TxgQueryOptions::default()
                    };
                    match engine.search_with_cache(&mut cache, q, &opts) {
                        Ok(resp) => {
                            println!(
                                "Query: \"{}\" ({:.2} ms)",
                                q,
                                t0.elapsed().as_secs_f64() * 1000.0
                            );
                            for (i, r) in resp.results.iter().enumerate() {
                                println!(
                                    "  {}. {} [{}/{}]  ({:.5}, {:.5})  conf={:.2}",
                                    i + 1,
                                    r.label,
                                    r.layer,
                                    r.match_level,
                                    r.lat,
                                    r.lon,
                                    r.confidence
                                );
                            }
                        }
                        Err(e) => eprintln!("Error: {e:#}"),
                    }
                }
            } else {
                let engine = TexspaceEngine::open_with_overlays(&db, &overlays)?;
                println!(
                    "texspace REPL (db={}). Enter a query or Ctrl-D to quit.",
                    db.display()
                );
                let stdin = io::stdin();
                let mut stdout = io::stdout();
                loop {
                    print!("\ntexspace> ");
                    stdout.flush()?;
                    let mut line = String::new();
                    if stdin.lock().read_line(&mut line)? == 0 {
                        break;
                    }
                    let q = line.trim();
                    if q.is_empty() {
                        continue;
                    }
                    let opts = QueryOptions {
                        limit,
                        explain,
                        ..QueryOptions::default()
                    };
                    match engine.query(q, &opts) {
                        Ok(resp) => print_search_response(&resp),
                        Err(e) => eprintln!("Error: {e:#}"),
                    }
                }
            }
        }

        Commands::Eval {
            db,
            queries,
            top_k,
            save_baseline,
            baseline,
            max_drop_pct,
            verbose,
        } => {
            eval::run_eval(
                &db,
                &queries,
                top_k,
                save_baseline.as_deref(),
                baseline.as_deref(),
                max_drop_pct,
                verbose,
            )?;
        }

        Commands::BuildGeoip {
            city_csv,
            asn_tsv,
            out,
            source,
        } => {
            let t0 = Instant::now();
            let meta =
                GeoIpBuilder::build_from_files(&city_csv, asn_tsv.as_deref(), &out, &source)?;
            println!(
                "Built {} in {:.2}s (source: {}, ipv4: {}, ipv6: {}, asn: {}, unique locations: {})",
                meta.path.display(),
                t0.elapsed().as_secs_f64(),
                meta.source,
                meta.ipv4_ranges,
                meta.ipv6_ranges,
                meta.asn_ranges,
                meta.locations
            );
        }

        Commands::Geoip {
            db,
            geoip,
            mut ips,
            json: as_json,
        } => {
            if ips.is_empty() {
                let stdin = io::stdin();
                for line in stdin.lock().lines() {
                    let l = line?;
                    let t = l.trim();
                    if !t.is_empty() {
                        ips.push(t.to_string());
                    }
                }
            }
            if ips.is_empty() {
                bail!("provide at least one IP address as an argument or via stdin");
            }
            let engine_opt = match (&db, &geoip) {
                (Some(db_path), _) if eval::is_txg_path(db_path) => None,
                (Some(db_path), Some(gp)) => {
                    let mut e = TexspaceEngine::open(db_path)?;
                    e.attach_geoip(gp)?;
                    Some(e)
                }
                (Some(db_path), None) => Some(TexspaceEngine::open(db_path)?),
                (None, _) => None,
            };
            let standalone_reader = if engine_opt.is_none() {
                let gp = geoip
                    .or_else(|| {
                        db.as_ref().map(|d| {
                            if d.is_dir() {
                                d.join("geoip.db")
                            } else {
                                d.parent().unwrap_or(d).join("geoip.db")
                            }
                        })
                    })
                    .ok_or_else(|| {
                        anyhow::anyhow!("pass --geoip <path/to/geoip.db> or --db <index_dir>")
                    })?;
                Some(GeoIpReader::open(&gp)?)
            } else {
                None
            };

            let single = ips.len() == 1;
            for ip in &ips {
                let res = if let Some(ref eng) = engine_opt {
                    eng.geoip(ip)?
                } else {
                    standalone_reader.as_ref().unwrap().lookup(ip)?
                };
                if as_json {
                    if single {
                        println!("{}", serde_json::to_string_pretty(&res)?);
                    } else {
                        println!("{}", serde_json::to_string(&res)?);
                    }
                } else if res.is_private {
                    println!(
                        "{}  [IPv{} | {}]  (private/special-use, {:.3} ms)",
                        res.ip, res.ip_version, res.network_type, res.total_ms
                    );
                } else if res.found {
                    let lbl = res.label.as_deref().unwrap_or("unknown");
                    let coord = match (res.lat, res.lon) {
                        (Some(la), Some(lo)) => format!("({la:.4}, {lo:.4})"),
                        _ => "(no coords)".to_string(),
                    };
                    let asn_str = match (res.asn, res.org.as_deref()) {
                        (Some(a), Some(o)) => format!("  AS{a} {o}"),
                        (Some(a), None) => format!("  AS{a}"),
                        _ => String::new(),
                    };
                    println!(
                        "{}  {}  {}{asn_str}  [{:.3} ms]",
                        res.ip, lbl, coord, res.total_ms
                    );
                } else {
                    println!("{}  (not found, {:.3} ms)", res.ip, res.total_ms);
                }
            }
        }

        Commands::BuildTz {
            tsv,
            zoneinfo,
            out,
            source,
            simplify,
        } => {
            let t0 = Instant::now();
            let meta = TimezoneBuilder::build_from_tsv_with_simplify(
                &tsv,
                zoneinfo.as_deref(),
                &out,
                &source,
                simplify,
            )?;
            println!(
                "Built {} in {:.2}s ({:.2} MB | source: {} | zones: {} | polygons: {} | tzif_rules: {})",
                meta.path.display(),
                t0.elapsed().as_secs_f64(),
                meta.db_size_bytes as f64 / (1024.0 * 1024.0),
                meta.source,
                meta.zones,
                meta.polygons,
                meta.tzif_rules
            );
        }

        Commands::Timezone {
            db,
            tz,
            lat,
            lon,
            timestamp,
            json: as_json,
        } => {
            let txg_tz = tz
                .as_ref()
                .filter(|p| eval::is_txg_path(p))
                .cloned()
                .or_else(|| {
                    db.as_ref()
                        .filter(|d| eval::is_txg_path(d) || d.join("tz.txg").is_file())
                        .map(|d| if d.is_dir() { d.join("tz.txg") } else { d.clone() })
                        .filter(|p| p.is_file())
                });
            if let Some(tz_txg_path) = txg_tz {
                let t0 = Instant::now();
                let engine = texspace_txg::TxgLocalEngine::open(
                    db.as_deref().unwrap_or(&tz_txg_path),
                )?
                .with_tz_path(Some(tz_txg_path.to_string_lossy().into_owned()));
                let res = engine.timezone(lat, lon, timestamp)?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&res)?);
                } else {
                    let dst_lbl = if res.is_dst { "DST" } else { "STD" };
                    println!(
                        "{} ({}, UTC{}, {})  local={}  [{:.3} ms]",
                        res.tzid,
                        res.abbreviation,
                        res.utc_offset,
                        dst_lbl,
                        res.local_time,
                        t0.elapsed().as_secs_f64() * 1000.0
                    );
                }
            } else {
                let res = match (&db, &tz) {
                    (Some(db_path), Some(tp)) => {
                        let mut e = TexspaceEngine::open(db_path)?;
                        e.attach_timezone(tp)?;
                        e.timezone(lat, lon, timestamp)?
                    }
                    (Some(db_path), None) => {
                        let e = TexspaceEngine::open(db_path)?;
                        e.timezone(lat, lon, timestamp)?
                    }
                    (None, Some(tp)) => {
                        let r = TimezoneReader::open(tp)?;
                        r.lookup(lat, lon, timestamp)?
                    }
                    (None, None) => {
                        bail!("pass --tz <path/to/tz.db|tz.txg> or --db <index_dir>")
                    }
                };
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&res)?);
                } else {
                    let dst_lbl = if res.is_dst { "DST" } else { "STD" };
                    println!(
                        "{} ({}, UTC{}, {})  local={}  [{:.3} ms]",
                        res.tzid,
                        res.abbreviation,
                        res.utc_offset,
                        dst_lbl,
                        res.local_time,
                        res.total_ms
                    );
                }
            }
        }

        Commands::ApplyOsc {
            db,
            out,
            bbox,
            sequence,
            files,
        } => {
            let bbox_filter = parse_bbox(bbox.as_deref())?;
            let delta_path = osm_sync::resolve_delta_path(&db, out.as_deref());
            let meta = osm_sync::apply_local_osc_files(&delta_path, &files, bbox_filter, sequence)?;
            println!(
                "Applied {} diff(s) -> {} (seq={:?}, entities={}, addresses={}, tombstones={})",
                files.len(),
                meta.path.display(),
                meta.sequence,
                meta.entities,
                meta.addresses,
                meta.tombstones
            );
        }

        Commands::SyncOsm {
            db,
            out,
            source,
            sequence,
            max_steps,
            bbox,
            watch,
            interval_secs,
        } => {
            let bbox_filter = parse_bbox(bbox.as_deref())?;
            let delta_path = osm_sync::resolve_delta_path(&db, out.as_deref());
            let interval =
                interval_secs.unwrap_or_else(|| osm_sync::default_sync_interval_secs(&source));
            let mut next_explicit = sequence;
            loop {
                let (applied, meta) = osm_sync::sync_osm_once(
                    &delta_path,
                    &source,
                    next_explicit,
                    max_steps,
                    bbox_filter,
                )?;
                next_explicit = None;
                println!(
                    "OSM sync ({}): applied={} seq={:?} ts={} delta_entities={} delta_addresses={} tombstones={} -> {}",
                    source,
                    applied,
                    meta.sequence,
                    meta.timestamp.as_deref().unwrap_or("-"),
                    meta.entities,
                    meta.addresses,
                    meta.tombstones,
                    delta_path.display()
                );
                if !watch {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_secs(interval.max(15))).await;
            }
        }

        Commands::Serve {
            db,
            overlay: overlays,
            geoip,
            tz,
            host,
            port,
            max_batch_size,
            max_concurrent_batches,
            cache_seconds,
            ip_focus,
            no_ip_focus,
            osm_sync,
            osm_sync_interval,
            osm_sync_bbox,
        } => {
            let max_batch_size = max_batch_size
                .or_else(|| std::env::var("TEXSPACE_MAX_BATCH_SIZE").ok()?.parse().ok())
                .unwrap_or(10_000);
            let max_concurrent_batches = max_concurrent_batches
                .or_else(|| {
                    std::env::var("TEXSPACE_MAX_CONCURRENT_BATCHES")
                        .ok()?
                        .parse()
                        .ok()
                })
                .unwrap_or(4);
            let cache_seconds = cache_seconds
                .or_else(|| std::env::var("TEXSPACE_CACHE_SECONDS").ok()?.parse().ok())
                .unwrap_or(300);
            let ip_focus_default = if no_ip_focus {
                false
            } else if let Some(v) = ip_focus {
                v
            } else {
                std::env::var("TEXSPACE_IP_FOCUS")
                    .ok()
                    .and_then(|raw| parse_env_bool(&raw))
                    .unwrap_or(true)
            };
            let osm_sync_src = osm_sync.or_else(|| {
                std::env::var("TEXSPACE_OSM_SYNC")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });
            if let Some(src) = osm_sync_src {
                let delta_path = osm_sync::resolve_delta_path(&db, None);
                let interval = osm_sync_interval
                    .unwrap_or_else(|| osm_sync::default_sync_interval_secs(&src));
                let bbox_filter = parse_bbox(osm_sync_bbox.as_deref())?;
                osm_sync::spawn_background_osm_sync(delta_path, src, interval, bbox_filter);
            }
            serve::run_server(
                db,
                overlays,
                geoip,
                tz,
                &host,
                port,
                serve::ServerConfig {
                    max_batch_size,
                    max_concurrent_batches,
                    cache_seconds,
                    ip_focus_default,
                },
            )
            .await?;
        }

        Commands::Mcp {
            db,
            overlay: overlays,
            geoip,
            tz,
        } => {
            mcp::run_mcp_server(db, overlays, geoip, tz)?;
        }

        Commands::Batch {
            db,
            overlay: overlays,
            input,
            output,
            query_col,
            threads,
            limit,
            profile,
            compact,
            dump_features,
            stats,
        } => {
            run_batch(
                db,
                overlays,
                input,
                output,
                query_col,
                threads,
                limit,
                RankingProfile::from_str(&profile)?,
                compact,
                dump_features,
                stats,
            )?;
        }
    }

    Ok(())
}

