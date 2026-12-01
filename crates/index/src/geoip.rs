use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};

/// Metadata describing a loaded `geoip.db` SQLite database.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GeoIpMetadata {
    pub path: PathBuf,
    pub source: String,
    pub built_at: String,
    pub ipv4_ranges: i64,
    pub ipv6_ranges: i64,
    pub asn_ranges: i64,
    pub locations: i64,
}

/// Structured offline IP geolocation & ASN lookup result (IPv4 & IPv6).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GeoIpResult {
    pub ip: String,
    pub ip_version: u8,
    /// `"public"`, `"private"`, `"loopback"`, `"cgnat"`, `"link_local"`, `"multicast"`,
    /// `"documentation"`, or `"reserved"`.
    pub network_type: String,
    pub is_private: bool,
    pub found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lat: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lon: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accuracy_km: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub city: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub postcode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asn: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub total_ms: f64,
}

/// In-memory record used by `GeoIpBuilder::build_from_records` (for tests and custom ingestion).
#[derive(Clone, Debug)]
pub struct GeoIpBlockInput {
    pub start_ip: IpAddr,
    pub end_ip: IpAddr,
    pub country_code: String,
    pub region: String,
    pub city: String,
    pub postcode: String,
    pub lat: f64,
    pub lon: f64,
    pub accuracy_km: u32,
    pub timezone: String,
}

#[derive(Clone, Debug)]
pub struct GeoIpAsnInput {
    pub start_ip: IpAddr,
    pub end_ip: IpAddr,
    pub asn: u32,
    pub org: String,
}

/// Read-only mmap-backed SQLite GeoIP reader (`< 20 µs` per IPv4/IPv6 + ASN lookup).
pub struct GeoIpReader {
    conn: Connection,
    path: PathBuf,
    has_asn: bool,
}

impl GeoIpReader {
    pub fn open(path: &Path) -> Result<Self> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)
            .with_context(|| format!("opening GeoIP database {}", path.display()))?;
        conn.execute_batch(
            "PRAGMA query_only = ON;
             PRAGMA mmap_size = 536870912;
             PRAGMA cache_size = -16384;
             PRAGMA temp_store = MEMORY;",
        )?;
        let has_asn: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='asn_ipv4')",
                [],
                |row| row.get(0),
            )
            .unwrap_or(false);
        Ok(Self {
            conn,
            path: path.to_path_buf(),
            has_asn,
        })
    }

    pub fn metadata(&self) -> GeoIpMetadata {
        let mut meta = HashMap::<String, String>::new();
        if let Ok(mut stmt) = self.conn.prepare("SELECT key, val FROM meta") {
            if let Ok(rows) = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            }) {
                for r in rows.flatten() {
                    meta.insert(r.0, r.1);
                }
            }
        }
        GeoIpMetadata {
            path: self.path.clone(),
            source: meta.remove("source").unwrap_or_else(|| "geoip.db".to_string()),
            built_at: meta.remove("built_at").unwrap_or_default(),
            ipv4_ranges: meta
                .get("ipv4_ranges")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
            ipv6_ranges: meta
                .get("ipv6_ranges")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
            asn_ranges: meta
                .get("asn_ranges")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
            locations: meta
                .get("locations")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
        }
    }

    /// Resolve an IPv4 or IPv6 address string (also accepts `[ipv6]`, `ip:port`, and `::ffff:a.b.c.d`).
    pub fn lookup(&self, raw_ip: &str) -> Result<GeoIpResult> {
        let t0 = Instant::now();
        let parsed = parse_ip_flexible(raw_ip)
            .with_context(|| format!("invalid IP address '{raw_ip}'"))?;
        let ip = unwrap_v4_mapped(parsed);
        let ip_version = match ip {
            IpAddr::V4(_) => 4,
            IpAddr::V6(_) => 6,
        };
        let (network_type, is_private) = classify_ip(ip);
        if is_private {
            return Ok(GeoIpResult {
                ip: ip.to_string(),
                ip_version,
                network_type: network_type.to_string(),
                is_private: true,
                found: false,
                lat: None,
                lon: None,
                accuracy_km: None,
                city: None,
                region: None,
                country_code: None,
                country_name: None,
                postcode: None,
                timezone: None,
                asn: None,
                org: None,
                label: None,
                total_ms: t0.elapsed().as_secs_f64() * 1000.0,
            });
        }

        #[allow(clippy::type_complexity)]
        let loc_row: Option<(String, String, String, String, String, f64, f64, u32, String)> =
            match ip {
                IpAddr::V4(v4) => {
                    let ip_u32 = u32::from(v4) as i64;
                    let mut stmt = self.conn.prepare_cached(
                        "SELECT b.end_ip, l.country_code, l.country_name, l.region, l.city,
                                l.postcode, l.lat, l.lon, l.accuracy_km, l.timezone
                         FROM ipv4_blocks b
                         JOIN locations l ON l.loc_id = b.loc_id
                         WHERE b.start_ip <= ?1
                         ORDER BY b.start_ip DESC
                         LIMIT 1",
                    )?;
                    stmt.query_row(params![ip_u32], |row| {
                        let end_ip: i64 = row.get(0)?;
                        if ip_u32 <= end_ip {
                            Ok(Some((
                                row.get(1)?,
                                row.get(2)?,
                                row.get(3)?,
                                row.get(4)?,
                                row.get(5)?,
                                row.get(6)?,
                                row.get(7)?,
                                row.get(8)?,
                                row.get(9)?,
                            )))
                        } else {
                            Ok(None)
                        }
                    })
                    .optional()?
                    .flatten()
                }
                IpAddr::V6(v6) => {
                    let octets = v6.octets();
                    let mut stmt = self.conn.prepare_cached(
                        "SELECT b.end_ip, l.country_code, l.country_name, l.region, l.city,
                                l.postcode, l.lat, l.lon, l.accuracy_km, l.timezone
                         FROM ipv6_blocks b
                         JOIN locations l ON l.loc_id = b.loc_id
                         WHERE b.start_ip <= ?1
                         ORDER BY b.start_ip DESC
                         LIMIT 1",
                    )?;
                    stmt.query_row(params![&octets[..]], |row| {
                        let end_ip: Vec<u8> = row.get(0)?;
                        if end_ip.as_slice() >= &octets[..] {
                            Ok(Some((
                                row.get(1)?,
                                row.get(2)?,
                                row.get(3)?,
                                row.get(4)?,
                                row.get(5)?,
                                row.get(6)?,
                                row.get(7)?,
                                row.get(8)?,
                                row.get(9)?,
                            )))
                        } else {
                            Ok(None)
                        }
                    })
                    .optional()?
                    .flatten()
                }
            };

        let asn_row: Option<(u32, String)> = if self.has_asn {
            match ip {
                IpAddr::V4(v4) => {
                    let ip_u32 = u32::from(v4) as i64;
                    let mut stmt = self.conn.prepare_cached(
                        "SELECT end_ip, asn, org FROM asn_ipv4
                         WHERE start_ip <= ?1
                         ORDER BY start_ip DESC
                         LIMIT 1",
                    )?;
                    stmt.query_row(params![ip_u32], |row| {
                        let end_ip: i64 = row.get(0)?;
                        let asn: i64 = row.get(1)?;
                        let org: String = row.get(2)?;
                        if ip_u32 <= end_ip && asn > 0 {
                            Ok(Some((asn as u32, org)))
                        } else {
                            Ok(None)
                        }
                    })
                    .optional()?
                    .flatten()
                }
                IpAddr::V6(v6) => {
                    let octets = v6.octets();
                    let mut stmt = self.conn.prepare_cached(
                        "SELECT end_ip, asn, org FROM asn_ipv6
                         WHERE start_ip <= ?1
                         ORDER BY start_ip DESC
                         LIMIT 1",
                    )?;
                    stmt.query_row(params![&octets[..]], |row| {
                        let end_ip: Vec<u8> = row.get(0)?;
                        let asn: i64 = row.get(1)?;
                        let org: String = row.get(2)?;
                        if end_ip.as_slice() >= &octets[..] && asn > 0 {
                            Ok(Some((asn as u32, org)))
                        } else {
                            Ok(None)
                        }
                    })
                    .optional()?
                    .flatten()
                }
            }
        } else {
            None
        };

        let (asn, org) = match asn_row {
            Some((a, o)) => (Some(a), non_empty(o)),
            None => (None, None),
        };

        let Some((cc, cname, reg, city, pc, lat, lon, acc_km, tz)) = loc_row else {
            return Ok(GeoIpResult {
                ip: ip.to_string(),
                ip_version,
                network_type: network_type.to_string(),
                is_private: false,
                found: asn.is_some(),
                lat: None,
                lon: None,
                accuracy_km: None,
                city: None,
                region: None,
                country_code: None,
                country_name: None,
                postcode: None,
                timezone: None,
                asn,
                org,
                label: None,
                total_ms: t0.elapsed().as_secs_f64() * 1000.0,
            });
        };

        let country_code = non_empty(cc);
        let country_name = non_empty(cname).or_else(|| {
            country_code
                .as_deref()
                .and_then(iso2_country_name)
                .map(str::to_string)
        });
        let region = non_empty(reg);
        let city = non_empty(city);
        let postcode = non_empty(pc);
        let timezone = non_empty(tz);
        let has_coords = lat.is_finite() && lon.is_finite() && (lat != 0.0 || lon != 0.0);
        let label = format_geoip_label(
            city.as_deref(),
            region.as_deref(),
            country_name.as_deref(),
            country_code.as_deref(),
        );

        Ok(GeoIpResult {
            ip: ip.to_string(),
            ip_version,
            network_type: network_type.to_string(),
            is_private: false,
            found: true,
            lat: has_coords.then_some(lat),
            lon: has_coords.then_some(lon),
            accuracy_km: has_coords.then_some(acc_km.max(1)),
            city,
            region,
            country_code,
            country_name,
            postcode,
            timezone,
            asn,
            org,
            label,
            total_ms: t0.elapsed().as_secs_f64() * 1000.0,
        })
    }
}

/// Parse an IP string flexibly (`8.8.8.8`, `8.8.8.8:443`, `[2606:4700::1111]:443`, `2606:4700::1111`).
pub fn parse_ip_flexible(raw: &str) -> Result<IpAddr> {
    let s = raw.trim();
    if let Ok(ip) = s.parse::<IpAddr>() {
        return Ok(ip);
    }
    if let Some(rest) = s.strip_prefix('[') {
        if let Some((inside, _)) = rest.split_once(']') {
            if let Ok(ip) = inside.parse::<IpAddr>() {
                return Ok(ip);
            }
        }
    }
    if let Some((host, port)) = s.rsplit_once(':') {
        if !host.contains(':') && port.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(v4) = host.parse::<Ipv4Addr>() {
                return Ok(IpAddr::V4(v4));
            }
        }
    }
    bail!("could not parse IP address '{raw}'")
}

/// Unwrap IPv4-mapped IPv6 addresses (`::ffff:8.8.8.8` -> `8.8.8.8`).
#[inline]
pub fn unwrap_v4_mapped(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    }
}

/// Classify an IP address into RFC network types (`(network_type, is_private)`).
pub fn classify_ip(ip: IpAddr) -> (&'static str, bool) {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            if v4.is_loopback() {
                ("loopback", true)
            } else if v4.is_private() {
                ("private", true)
            } else if a == 100 && (64..=127).contains(&b) {
                ("cgnat", true)
            } else if v4.is_link_local() {
                ("link_local", true)
            } else if v4.is_multicast() {
                ("multicast", true)
            } else if (a == 192 && b == 0 && c == 2)
                || (a == 198 && b == 51 && c == 100)
                || (a == 203 && b == 0 && c == 113)
            {
                ("documentation", true)
            } else if a == 0 || a >= 240 || v4.is_broadcast() {
                ("reserved", true)
            } else {
                ("public", false)
            }
        }
        IpAddr::V6(v6) => {
            let segs = v6.segments();
            if v6.is_loopback() {
                ("loopback", true)
            } else if v6.is_unspecified() {
                ("reserved", true)
            } else if (segs[0] & 0xfe00) == 0xfc00 {
                ("private", true)
            } else if (segs[0] & 0xffc0) == 0xfe80 {
                ("link_local", true)
            } else if v6.is_multicast() {
                ("multicast", true)
            } else if segs[0] == 0x2001 && segs[1] == 0x0db8 {
                ("documentation", true)
            } else {
                ("public", false)
            }
        }
    }
}

pub fn format_geoip_label(
    city: Option<&str>,
    region: Option<&str>,
    country_name: Option<&str>,
    country_code: Option<&str>,
) -> Option<String> {
    let mut parts: Vec<&str> = Vec::with_capacity(3);
    if let Some(c) = city {
        parts.push(c);
    }
    if let Some(r) = region {
        if !parts.iter().any(|p| p.eq_ignore_ascii_case(r)) {
            parts.push(r);
        }
    }
    if let Some(cn) = country_name.or(country_code) {
        if !parts.iter().any(|p| p.eq_ignore_ascii_case(cn)) {
            parts.push(cn);
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(", "))
    }
}

fn non_empty(s: String) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else if t.len() == s.len() {
        Some(s)
    } else {
        Some(t.to_string())
    }
}

/// High-speed bulk builder producing compact, mmap-friendly `geoip.db` SQLite databases.
pub struct GeoIpBuilder;

impl GeoIpBuilder {
    /// Build a `geoip.db` from a DB-IP City Lite CSV (uncompressed `.csv`) plus an optional
    /// IPtoASN TSV (`ip2asn-combined.tsv`).
    pub fn build_from_files(
        city_csv: &Path,
        asn_tsv: Option<&Path>,
        out_db: &Path,
        source_label: &str,
    ) -> Result<GeoIpMetadata> {
        if let Some(parent) = out_db.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let tmp_db = out_db.with_extension("db.tmp");
        let _ = std::fs::remove_file(&tmp_db);

        let mut conn = Connection::open(&tmp_db)
            .with_context(|| format!("creating temporary GeoIP db {}", tmp_db.display()))?;
        init_geoip_schema(&conn)?;

        let mut loc_intern: HashMap<(String, String, String, i32, i32), i64> = HashMap::new();
        let mut next_loc_id: i64 = 1;
        let mut ipv4_count: i64 = 0;
        let mut ipv6_count: i64 = 0;
        let mut asn_count: i64 = 0;

        {
            let tx = conn.transaction()?;
            {
                let mut ins_loc = tx.prepare(
                    "INSERT INTO locations (loc_id, country_code, country_name, region, city, postcode, lat, lon, accuracy_km, timezone)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                )?;
                let mut ins_v4 = tx.prepare(
                    "INSERT OR REPLACE INTO ipv4_blocks (start_ip, end_ip, loc_id) VALUES (?1, ?2, ?3)",
                )?;
                let mut ins_v6 = tx.prepare(
                    "INSERT OR REPLACE INTO ipv6_blocks (start_ip, end_ip, loc_id) VALUES (?1, ?2, ?3)",
                )?;

                let file = File::open(city_csv)
                    .with_context(|| format!("opening GeoIP city CSV {}", city_csv.display()))?;
                let reader = BufReader::with_capacity(1 << 20, file);
                let mut fields: Vec<String> = Vec::with_capacity(10);

                for line_res in reader.lines() {
                    let line = line_res?;
                    if line.is_empty() || line.starts_with('#') {
                        continue;
                    }
                    parse_csv_line(&line, &mut fields);
                    // DB-IP City Lite format (8 cols):
                    //   0: ip_start, 1: ip_end, 2: continent, 3: country_code,
                    //   4: stateprov, 5: city, 6: latitude, 7: longitude
                    // Extended format (10 cols): + 8: postcode, 9: timezone
                    if fields.len() < 8 {
                        continue;
                    }
                    let Ok(start_ip) = fields[0].trim().parse::<IpAddr>() else {
                        continue;
                    };
                    let Ok(end_ip) = fields[1].trim().parse::<IpAddr>() else {
                        continue;
                    };
                    let cc = fields[3].trim().to_ascii_uppercase();
                    if cc.is_empty() || cc == "ZZ" {
                        continue;
                    }
                    let region = fields[4].trim();
                    let city = fields[5].trim();
                    let lat: f64 = fields[6].trim().parse().unwrap_or(0.0);
                    let lon: f64 = fields[7].trim().parse().unwrap_or(0.0);
                    let postcode = fields.get(8).map(|s| s.trim()).unwrap_or("");
                    let timezone = fields.get(9).map(|s| s.trim()).unwrap_or("");
                    let accuracy_km: u32 = if !city.is_empty() {
                        25
                    } else if !region.is_empty() {
                        100
                    } else {
                        500
                    };

                    let key = (
                        cc.clone(),
                        region.to_string(),
                        city.to_string(),
                        (lat * 10_000.0).round() as i32,
                        (lon * 10_000.0).round() as i32,
                    );
                    let loc_id = if let Some(&id) = loc_intern.get(&key) {
                        id
                    } else {
                        let id = next_loc_id;
                        next_loc_id += 1;
                        let cname = iso2_country_name(&cc).unwrap_or("");
                        ins_loc.execute(params![
                            id,
                            cc,
                            cname,
                            region,
                            city,
                            postcode,
                            lat,
                            lon,
                            accuracy_km,
                            timezone
                        ])?;
                        loc_intern.insert(key, id);
                        id
                    };

                    match (start_ip, end_ip) {
                        (IpAddr::V4(s), IpAddr::V4(e)) => {
                            ins_v4.execute(params![u32::from(s) as i64, u32::from(e) as i64, loc_id])?;
                            ipv4_count += 1;
                        }
                        (IpAddr::V6(s), IpAddr::V6(e)) => {
                            let sb = s.octets();
                            let eb = e.octets();
                            ins_v6.execute(params![&sb[..], &eb[..], loc_id])?;
                            ipv6_count += 1;
                        }
                        _ => {}
                    }
                }
            }

            if let Some(asn_path) = asn_tsv {
                let mut ins_asn4 = tx.prepare(
                    "INSERT OR REPLACE INTO asn_ipv4 (start_ip, end_ip, asn, org) VALUES (?1, ?2, ?3, ?4)",
                )?;
                let mut ins_asn6 = tx.prepare(
                    "INSERT OR REPLACE INTO asn_ipv6 (start_ip, end_ip, asn, org) VALUES (?1, ?2, ?3, ?4)",
                )?;
                let file = File::open(asn_path)
                    .with_context(|| format!("opening ASN TSV {}", asn_path.display()))?;
                let reader = BufReader::with_capacity(1 << 20, file);
                for line_res in reader.lines() {
                    let line = line_res?;
                    if line.is_empty() || line.starts_with('#') {
                        continue;
                    }
                    let mut parts = line.split('\t');
                    let (Some(s_str), Some(e_str), Some(asn_str), Some(_cc), Some(org)) = (
                        parts.next(),
                        parts.next(),
                        parts.next(),
                        parts.next(),
                        parts.next(),
                    ) else {
                        continue;
                    };
                    let Ok(asn) = asn_str.trim().parse::<u32>() else {
                        continue;
                    };
                    if asn == 0 {
                        continue;
                    }
                    let Ok(start_ip) = s_str.trim().parse::<IpAddr>() else {
                        continue;
                    };
                    let Ok(end_ip) = e_str.trim().parse::<IpAddr>() else {
                        continue;
                    };
                    let org_clean = org.trim();
                    match (start_ip, end_ip) {
                        (IpAddr::V4(s), IpAddr::V4(e)) => {
                            ins_asn4.execute(params![
                                u32::from(s) as i64,
                                u32::from(e) as i64,
                                asn as i64,
                                org_clean
                            ])?;
                            asn_count += 1;
                        }
                        (IpAddr::V6(s), IpAddr::V6(e)) => {
                            let sb = s.octets();
                            let eb = e.octets();
                            ins_asn6.execute(params![&sb[..], &eb[..], asn as i64, org_clean])?;
                            asn_count += 1;
                        }
                        _ => {}
                    }
                }
            }

            let built_at = format!(
                "{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
            );
            let locs = loc_intern.len() as i64;
            write_geoip_meta(
                &tx,
                source_label,
                &built_at,
                ipv4_count,
                ipv6_count,
                asn_count,
                locs,
            )?;
            tx.commit()?;
        }

        conn.execute_batch("PRAGMA optimize;")?;
        drop(conn);
        std::fs::rename(&tmp_db, out_db)?;

        let reader = GeoIpReader::open(out_db)?;
        Ok(reader.metadata())
    }

    /// Hermetic in-memory builder for unit/integration tests and programmatic overlays.
    pub fn build_from_records(
        out_db: &Path,
        blocks: &[GeoIpBlockInput],
        asns: &[GeoIpAsnInput],
        source_label: &str,
    ) -> Result<GeoIpMetadata> {
        if let Some(parent) = out_db.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let _ = std::fs::remove_file(out_db);
        let mut conn = Connection::open(out_db)?;
        init_geoip_schema(&conn)?;

        let mut ipv4_count = 0i64;
        let mut ipv6_count = 0i64;
        let mut asn_count = 0i64;
        let mut loc_id = 0i64;

        {
            let tx = conn.transaction()?;
            {
                let mut ins_loc = tx.prepare(
                    "INSERT INTO locations (loc_id, country_code, country_name, region, city, postcode, lat, lon, accuracy_km, timezone)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                )?;
                let mut ins_v4 = tx.prepare(
                    "INSERT OR REPLACE INTO ipv4_blocks (start_ip, end_ip, loc_id) VALUES (?1, ?2, ?3)",
                )?;
                let mut ins_v6 = tx.prepare(
                    "INSERT OR REPLACE INTO ipv6_blocks (start_ip, end_ip, loc_id) VALUES (?1, ?2, ?3)",
                )?;
                for b in blocks {
                    loc_id += 1;
                    let cc = b.country_code.to_ascii_uppercase();
                    let cname = iso2_country_name(&cc).unwrap_or("");
                    ins_loc.execute(params![
                        loc_id,
                        cc,
                        cname,
                        b.region,
                        b.city,
                        b.postcode,
                        b.lat,
                        b.lon,
                        b.accuracy_km,
                        b.timezone
                    ])?;
                    match (b.start_ip, b.end_ip) {
                        (IpAddr::V4(s), IpAddr::V4(e)) => {
                            ins_v4.execute(params![u32::from(s) as i64, u32::from(e) as i64, loc_id])?;
                            ipv4_count += 1;
                        }
                        (IpAddr::V6(s), IpAddr::V6(e)) => {
                            let sb = s.octets();
                            let eb = e.octets();
                            ins_v6.execute(params![&sb[..], &eb[..], loc_id])?;
                            ipv6_count += 1;
                        }
                        _ => {}
                    }
                }
            }
            {
                let mut ins_asn4 = tx.prepare(
                    "INSERT OR REPLACE INTO asn_ipv4 (start_ip, end_ip, asn, org) VALUES (?1, ?2, ?3, ?4)",
                )?;
                let mut ins_asn6 = tx.prepare(
                    "INSERT OR REPLACE INTO asn_ipv6 (start_ip, end_ip, asn, org) VALUES (?1, ?2, ?3, ?4)",
                )?;
                for a in asns {
                    match (a.start_ip, a.end_ip) {
                        (IpAddr::V4(s), IpAddr::V4(e)) => {
                            ins_asn4.execute(params![
                                u32::from(s) as i64,
                                u32::from(e) as i64,
                                a.asn as i64,
                                a.org
                            ])?;
                            asn_count += 1;
                        }
                        (IpAddr::V6(s), IpAddr::V6(e)) => {
                            let sb = s.octets();
                            let eb = e.octets();
                            ins_asn6.execute(params![&sb[..], &eb[..], a.asn as i64, a.org])?;
                            asn_count += 1;
                        }
                        _ => {}
                    }
                }
            }
            write_geoip_meta(&tx, source_label, "test", ipv4_count, ipv6_count, asn_count, loc_id)?;
            tx.commit()?;
        }
        drop(conn);
        let reader = GeoIpReader::open(out_db)?;
        Ok(reader.metadata())
    }
}

fn init_geoip_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "PRAGMA journal_mode = OFF;
         PRAGMA synchronous = OFF;
         PRAGMA temp_store = MEMORY;
         PRAGMA page_size = 8192;
         CREATE TABLE meta (
             key TEXT PRIMARY KEY,
             val TEXT NOT NULL
         );
         CREATE TABLE locations (
             loc_id       INTEGER PRIMARY KEY,
             country_code TEXT NOT NULL,
             country_name TEXT NOT NULL,
             region       TEXT NOT NULL,
             city         TEXT NOT NULL,
             postcode     TEXT NOT NULL,
             lat          REAL NOT NULL,
             lon          REAL NOT NULL,
             accuracy_km  INTEGER NOT NULL,
             timezone     TEXT NOT NULL
         );
         CREATE TABLE ipv4_blocks (
             start_ip INTEGER PRIMARY KEY,
             end_ip   INTEGER NOT NULL,
             loc_id   INTEGER NOT NULL
         ) WITHOUT ROWID;
         CREATE TABLE ipv6_blocks (
             start_ip BLOB PRIMARY KEY,
             end_ip   BLOB NOT NULL,
             loc_id   INTEGER NOT NULL
         ) WITHOUT ROWID;
         CREATE TABLE asn_ipv4 (
             start_ip INTEGER PRIMARY KEY,
             end_ip   INTEGER NOT NULL,
             asn      INTEGER NOT NULL,
             org      TEXT NOT NULL
         ) WITHOUT ROWID;
         CREATE TABLE asn_ipv6 (
             start_ip BLOB PRIMARY KEY,
             end_ip   BLOB NOT NULL,
             asn      INTEGER NOT NULL,
             org      TEXT NOT NULL
         ) WITHOUT ROWID;",
    )?;
    Ok(())
}

fn write_geoip_meta(
    tx: &rusqlite::Transaction<'_>,
    source: &str,
    built_at: &str,
    ipv4_ranges: i64,
    ipv6_ranges: i64,
    asn_ranges: i64,
    locations: i64,
) -> Result<()> {
    let mut stmt = tx.prepare("INSERT OR REPLACE INTO meta (key, val) VALUES (?1, ?2)")?;
    stmt.execute(params!["schema_version", "1"])?;
    stmt.execute(params!["source", source])?;
    stmt.execute(params!["built_at", built_at])?;
    stmt.execute(params!["ipv4_ranges", ipv4_ranges.to_string()])?;
    stmt.execute(params!["ipv6_ranges", ipv6_ranges.to_string()])?;
    stmt.execute(params!["asn_ranges", asn_ranges.to_string()])?;
    stmt.execute(params!["locations", locations.to_string()])?;
    Ok(())
}

/// Fast RFC-4180 CSV line parser handling quoted commas and escaped `""` without extra crate overhead.
fn parse_csv_line(line: &str, out: &mut Vec<String>) {
    out.clear();
    let mut cur = String::new();
    let mut in_quotes = false;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_quotes {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    cur.push('"');
                    i += 2;
                    continue;
                }
                in_quotes = false;
            } else {
                // Safe UTF-8 pass-through via char decoding when non-ASCII
                if b < 0x80 {
                    cur.push(b as char);
                } else {
                    let ch = line[i..].chars().next().unwrap();
                    cur.push(ch);
                    i += ch.len_utf8();
                    continue;
                }
            }
        } else if b == b'"' && cur.is_empty() {
            in_quotes = true;
        } else if b == b',' {
            out.push(std::mem::take(&mut cur));
        } else if b == b'\r' {
            // ignore CR
        } else if b < 0x80 {
            cur.push(b as char);
        } else {
            let ch = line[i..].chars().next().unwrap();
            cur.push(ch);
            i += ch.len_utf8();
            continue;
        }
        i += 1;
    }
    out.push(cur);
}

/// Common ISO 3166-1 alpha-2 country code -> English country name lookup.
pub fn iso2_country_name(cc: &str) -> Option<&'static str> {
    match cc {
        "AD" => Some("Andorra"),
        "AE" => Some("United Arab Emirates"),
        "AF" => Some("Afghanistan"),
        "AL" => Some("Albania"),
        "AM" => Some("Armenia"),
        "AO" => Some("Angola"),
        "AR" => Some("Argentina"),
        "AT" => Some("Austria"),
        "AU" => Some("Australia"),
        "AZ" => Some("Azerbaijan"),
        "BA" => Some("Bosnia and Herzegovina"),
        "BD" => Some("Bangladesh"),
        "BE" => Some("Belgium"),
        "BG" => Some("Bulgaria"),
        "BH" => Some("Bahrain"),
        "BO" => Some("Bolivia"),
        "BR" => Some("Brazil"),
        "BY" => Some("Belarus"),
        "CA" => Some("Canada"),
        "CH" => Some("Switzerland"),
        "CI" => Some("Côte d'Ivoire"),
        "CL" => Some("Chile"),
        "CM" => Some("Cameroon"),
        "CN" => Some("China"),
        "CO" => Some("Colombia"),
        "CR" => Some("Costa Rica"),
        "CU" => Some("Cuba"),
        "CY" => Some("Cyprus"),
        "CZ" => Some("Czechia"),
        "DE" => Some("Germany"),
        "DK" => Some("Denmark"),
        "DO" => Some("Dominican Republic"),
        "DZ" => Some("Algeria"),
        "EC" => Some("Ecuador"),
        "EE" => Some("Estonia"),
        "EG" => Some("Egypt"),
        "ES" => Some("Spain"),
        "ET" => Some("Ethiopia"),
        "FI" => Some("Finland"),
        "FR" => Some("France"),
        "GB" => Some("United Kingdom"),
        "GE" => Some("Georgia"),
        "GH" => Some("Ghana"),
        "GR" => Some("Greece"),
        "GT" => Some("Guatemala"),
        "HK" => Some("Hong Kong"),
        "HN" => Some("Honduras"),
        "HR" => Some("Croatia"),
        "HU" => Some("Hungary"),
        "ID" => Some("Indonesia"),
        "IE" => Some("Ireland"),
        "IL" => Some("Israel"),
        "IN" => Some("India"),
        "IQ" => Some("Iraq"),
        "IR" => Some("Iran"),
        "IS" => Some("Iceland"),
        "IT" => Some("Italy"),
        "JM" => Some("Jamaica"),
        "JO" => Some("Jordan"),
        "JP" => Some("Japan"),
        "KE" => Some("Kenya"),
        "KG" => Some("Kyrgyzstan"),
        "KH" => Some("Cambodia"),
        "KR" => Some("South Korea"),
        "KW" => Some("Kuwait"),
        "KZ" => Some("Kazakhstan"),
        "LA" => Some("Laos"),
        "LB" => Some("Lebanon"),
        "LI" => Some("Liechtenstein"),
        "LK" => Some("Sri Lanka"),
        "LT" => Some("Lithuania"),
        "LU" => Some("Luxembourg"),
        "LV" => Some("Latvia"),
        "LY" => Some("Libya"),
        "MA" => Some("Morocco"),
        "MC" => Some("Monaco"),
        "MD" => Some("Moldova"),
        "ME" => Some("Montenegro"),
        "MG" => Some("Madagascar"),
        "MK" => Some("North Macedonia"),
        "MM" => Some("Myanmar"),
        "MN" => Some("Mongolia"),
        "MO" => Some("Macau"),
        "MT" => Some("Malta"),
        "MU" => Some("Mauritius"),
        "MV" => Some("Maldives"),
        "MX" => Some("Mexico"),
        "MY" => Some("Malaysia"),
        "MZ" => Some("Mozambique"),
        "NA" => Some("Namibia"),
        "NG" => Some("Nigeria"),
        "NI" => Some("Nicaragua"),
        "NL" => Some("Netherlands"),
        "NO" => Some("Norway"),
        "NP" => Some("Nepal"),
        "NZ" => Some("New Zealand"),
        "OM" => Some("Oman"),
        "PA" => Some("Panama"),
        "PE" => Some("Peru"),
        "PH" => Some("Philippines"),
        "PK" => Some("Pakistan"),
        "PL" => Some("Poland"),
        "PR" => Some("Puerto Rico"),
        "PS" => Some("Palestine"),
        "PT" => Some("Portugal"),
        "PY" => Some("Paraguay"),
        "QA" => Some("Qatar"),
        "RO" => Some("Romania"),
        "RS" => Some("Serbia"),
        "RU" => Some("Russia"),
        "RW" => Some("Rwanda"),
        "SA" => Some("Saudi Arabia"),
        "SD" => Some("Sudan"),
        "SE" => Some("Sweden"),
        "SG" => Some("Singapore"),
        "SI" => Some("Slovenia"),
        "SK" => Some("Slovakia"),
        "SN" => Some("Senegal"),
        "SV" => Some("El Salvador"),
        "SY" => Some("Syria"),
        "TH" => Some("Thailand"),
        "TN" => Some("Tunisia"),
        "TR" => Some("Turkey"),
        "TT" => Some("Trinidad and Tobago"),
        "TW" => Some("Taiwan"),
        "TZ" => Some("Tanzania"),
        "UA" => Some("Ukraine"),
        "UG" => Some("Uganda"),
        "US" => Some("United States"),
        "UY" => Some("Uruguay"),
        "UZ" => Some("Uzbekistan"),
        "VE" => Some("Venezuela"),
        "VN" => Some("Vietnam"),
        "YE" => Some("Yemen"),
        "ZA" => Some("South Africa"),
        "ZM" => Some("Zambia"),
        "ZW" => Some("Zimbabwe"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geoip_ipv4_ipv6_asn_and_private_classification() {
        let dir = std::env::temp_dir().join("texspace_geoip_unit_test");
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("geoip.db");

        let blocks = vec![
            GeoIpBlockInput {
                start_ip: "8.8.8.0".parse().unwrap(),
                end_ip: "8.8.8.255".parse().unwrap(),
                country_code: "US".into(),
                region: "California".into(),
                city: "Mountain View".into(),
                postcode: "94043".into(),
                lat: 37.4056,
                lon: -122.0775,
                accuracy_km: 25,
                timezone: "America/Los_Angeles".into(),
            },
            GeoIpBlockInput {
                start_ip: "2606:4700:4700::".parse().unwrap(),
                end_ip: "2606:4700:4700:ffff:ffff:ffff:ffff:ffff".parse().unwrap(),
                country_code: "US".into(),
                region: "California".into(),
                city: "San Francisco".into(),
                postcode: "94107".into(),
                lat: 37.7749,
                lon: -122.4194,
                accuracy_km: 25,
                timezone: "America/Los_Angeles".into(),
            },
        ];
        let asns = vec![
            GeoIpAsnInput {
                start_ip: "8.8.8.0".parse().unwrap(),
                end_ip: "8.8.8.255".parse().unwrap(),
                asn: 15169,
                org: "GOOGLE".into(),
            },
            GeoIpAsnInput {
                start_ip: "2606:4700::".parse().unwrap(),
                end_ip: "2606:4700:ffff:ffff:ffff:ffff:ffff:ffff".parse().unwrap(),
                asn: 13335,
                org: "CLOUDFLARENET".into(),
            },
        ];

        let meta = GeoIpBuilder::build_from_records(&db, &blocks, &asns, "unit-test").unwrap();
        assert_eq!(meta.ipv4_ranges, 1);
        assert_eq!(meta.ipv6_ranges, 1);
        assert_eq!(meta.asn_ranges, 2);

        let reader = GeoIpReader::open(&db).unwrap();

        // IPv4 + ASN
        let r4 = reader.lookup("8.8.8.8").unwrap();
        assert!(r4.found);
        assert_eq!(r4.ip_version, 4);
        assert!(!r4.is_private);
        assert_eq!(r4.city.as_deref(), Some("Mountain View"));
        assert_eq!(r4.country_code.as_deref(), Some("US"));
        assert_eq!(r4.country_name.as_deref(), Some("United States"));
        assert_eq!(r4.asn, Some(15169));
        assert_eq!(r4.org.as_deref(), Some("GOOGLE"));

        // IPv4-mapped IPv6 unwraps cleanly to IPv4
        let mapped = reader.lookup("::ffff:8.8.8.8").unwrap();
        assert!(mapped.found);
        assert_eq!(mapped.ip, "8.8.8.8");
        assert_eq!(mapped.city.as_deref(), Some("Mountain View"));

        // IPv6 + ASN + bracketed port stripping
        let r6 = reader.lookup("[2606:4700:4700::1111]:443").unwrap();
        assert!(r6.found);
        assert_eq!(r6.ip_version, 6);
        assert_eq!(r6.city.as_deref(), Some("San Francisco"));
        assert_eq!(r6.asn, Some(13335));
        assert_eq!(r6.org.as_deref(), Some("CLOUDFLARENET"));

        // Private, loopback, CGNAT, documentation IPs
        for (ip, expected_type) in [
            ("127.0.0.1", "loopback"),
            ("::1", "loopback"),
            ("10.0.0.1", "private"),
            ("192.168.1.42", "private"),
            ("100.64.0.1", "cgnat"),
            ("fc00::1", "private"),
            ("fe80::1", "link_local"),
            ("203.0.113.5", "documentation"),
        ] {
            let r = reader.lookup(ip).unwrap();
            assert!(r.is_private, "expected {ip} private");
            assert!(!r.found);
            assert_eq!(r.network_type, expected_type);
        }

        // Unmatched public IP
        let miss = reader.lookup("1.2.3.4").unwrap();
        assert!(!miss.is_private);
        assert!(!miss.found);
        assert_eq!(miss.network_type, "public");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
