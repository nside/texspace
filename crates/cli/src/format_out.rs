//! CLI output formatting, audit invariant checks, and flag parsers.

use anyhow::{bail, Result};
use texspace_text::is_bare_street_affix;

pub(crate) fn check_audit_invariants(r: &texspace_index::AuditReport, label: &str) -> Result<()> {
    if r.total_entities == 0 || r.total_attributes == 0 {
        bail!("[audit-check FAIL] {label}: empty index");
    }
    for (norm, ec, _) in &r.top_by_entity_count {
        if is_bare_street_affix(norm) {
            bail!(
                "[audit-check FAIL] {label}: bare street suffix '{norm}' appeared in top attributes (entities={ec})"
            );
        }
    }
    println!("[audit-check PASS] {label} hygiene invariants OK");
    Ok(())
}

pub(crate) fn parse_env_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

pub(crate) fn parse_bbox(s: Option<&str>) -> Result<Option<(f64, f64, f64, f64)>> {
    let Some(raw) = s else {
        return Ok(None);
    };
    let parts: Vec<f64> = raw
        .split(',')
        .map(|p| p.trim().parse::<f64>())
        .collect::<std::result::Result<Vec<_>, _>>()?;
    anyhow::ensure!(
        parts.len() == 4,
        "bbox must be 4 comma-separated floats: min_lat,min_lon,max_lat,max_lon"
    );
    Ok(Some((parts[0], parts[1], parts[2], parts[3])))
}

pub(crate) fn print_search_response(resp: &texspace_engine::SearchResponse) {
    println!(
        "Query: \"{}\" ({:.2} ms total | subseq={:.2}ms dfs={:.2}ms resolve={:.2}ms)",
        resp.query,
        resp.timings.total_ms,
        resp.timings.subsequence_ms,
        resp.timings.texspace_dfs_ms,
        resp.timings.resolve_rank_ms,
    );

    if let Some(exp) = &resp.explain {
        println!(
            "  Explain: shards={:?} | tokens={:?} | amrs={} | dfs_states={} | raw_interps={}",
            exp.routed_shards,
            exp.tokens,
            exp.amrs.len(),
            exp.states_explored,
            exp.raw_interpretations
        );
        for a in exp.amrs.iter().take(15) {
            println!(
                "    AMR {:<20} -> {:<20} score={:.2} idf={:.2} ents={} cells={} {}",
                format!("\"{}\"", a.subseq),
                format!("\"{}\"", a.matched_attr),
                a.text_score,
                a.idf,
                a.entity_count,
                a.footprint_cells,
                if a.exact { "[exact]" } else { "[fuzzy]" }
            );
        }
    }

    if resp.results.is_empty() {
        println!("  (no results)");
        return;
    }

    for (i, r) in resp.results.iter().enumerate() {
        let apn_tag = match &r.apn {
            Some(a) => format!(" apn={a}"),
            None => String::new(),
        };
        let poly_tag = if r.parcel_geometry.is_some() {
            " +poly"
        } else {
            ""
        };
        let conflict_tag = if !r.conflicting_tokens.is_empty() {
            format!(" conflicts={:?}", r.conflicting_tokens)
        } else {
            String::new()
        };
        println!(
            "  {}. {} [{}/{}: {}{}{}]  ({:.5}, {:.5})  score={:.2} conf={:.2}  matched={:?}{}",
            i + 1,
            r.label,
            r.source.as_str(),
            r.layer.as_str(),
            r.match_level,
            apn_tag,
            poly_tag,
            r.lat,
            r.lon,
            r.score,
            r.confidence,
            r.matched_attributes,
            conflict_tag
        );
    }
}

pub(crate) fn print_audit(r: &texspace_index::AuditReport) {
    println!("\n=== TEXSPACE Index Audit ({:.2} MB) ===", r.db_size_mb);
    println!(
        "Totals: entities={} attributes={} trigrams={} cell_links={} addresses={} parcels={} (linked={})",
        r.total_entities,
        r.total_attributes,
        r.total_trigrams,
        r.total_attr_entity_cells,
        r.total_addresses,
        r.total_parcels,
        r.linked_parcels
    );
    println!("\nBy Source:");
    for (s, c) in &r.by_source {
        println!("  {s:<16} {c:>10}");
    }
    println!("\nBy Layer:");
    for (l, c) in &r.by_layer {
        println!("  {l:<16} {c:>10}");
    }
    println!("\nTop Attributes by Entity Count:");
    for (norm, ec, cc) in &r.top_by_entity_count {
        println!("  {norm:<28} entities={ec:>7} cells={cc:>4}");
    }
    println!("\nTop Attributes by Footprint Cell Count:");
    for (norm, ec, cc) in &r.top_by_cell_count {
        println!("  {norm:<28} cells={cc:>4} entities={ec:>7}");
    }
}
