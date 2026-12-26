//! Sans-I/O address verification (`step_verify`) and router/shard warm-up (`step_prefetch`).

use anyhow::Result;

use super::admin::format_postal_lines;
use super::cache::TxgCache;
use super::router::pick_shard_for_point;
use super::search::step_search;
use super::types::*;

pub fn step_verify(
    target: &TxgTarget,
    cache: &mut TxgCache,
    query: &str,
    opts: &TxgQueryOptions,
) -> Result<Step<TxgVerifyResponse>> {
    let mut s_opts = opts.clone();
    s_opts.limit = s_opts.limit.max(5);
    let resp = match step_search(target, cache, query, &s_opts)? {
        Step::NeedRanges(reqs) => return Ok(Step::NeedRanges(reqs)),
        Step::Done(r) => r,
    };
    let Some(top) = resp.results.first() else {
        return Ok(Step::Done(TxgVerifyResponse {
            query: query.to_string(),
            verified: false,
            deliverable: false,
            status: "unverified".to_string(),
            precision: "none".to_string(),
            confidence: 0.0,
            label: None,
            lat: None,
            lon: None,
            apn: None,
            components: TxgComponents::default(),
            formatted_lines: Vec::new(),
            corrections: Vec::new(),
            conflicting_tokens: Vec::new(),
            alternatives: Vec::new(),
            range_stats: resp.range_stats,
        }));
    };

    let (status, base_deliverable) = match top.match_level.as_str() {
        "parcel" | "parcel_apn" => ("verified_parcel", true),
        "rooftop" => ("verified_rooftop", true),
        "interpolated" => ("interpolated", true),
        "street" => ("street_only", false),
        "postalcode" => ("postcode_only", false),
        "locality" | "macrohood" | "neighbourhood" => ("locality_only", false),
        _ => ("unverified", false),
    };
    let deliverable = base_deliverable && top.confidence >= 0.60;
    let comps = top.components.clone().unwrap_or_default();
    let mut corrections: Vec<String> = Vec::new();
    if top.unit.is_some() {
        corrections.push("extracted_unit".to_string());
    }
    if !top.conflicting_tokens.is_empty() {
        corrections.push("ignored_conflicting_tokens".to_string());
        if let Some(ref loc) = comps.locality {
            if !query.to_lowercase().contains(&loc.to_lowercase()) {
                corrections.push("corrected_city".to_string());
            }
        }
    }
    let formatted_lines = format_postal_lines(&comps, &top.name);

    Ok(Step::Done(TxgVerifyResponse {
        query: query.to_string(),
        verified: deliverable,
        deliverable,
        status: status.to_string(),
        precision: top.match_level.clone(),
        confidence: top.confidence,
        label: Some(top.label.clone()),
        lat: Some(top.lat),
        lon: Some(top.lon),
        apn: top.apn.clone(),
        components: comps,
        formatted_lines,
        corrections,
        conflicting_tokens: top.conflicting_tokens.clone(),
        alternatives: resp.results.into_iter().skip(1).collect(),
        range_stats: resp.range_stats,
    }))
}

/// Pre-warm `router.txg` root (and optionally the regional shard root + `ADMIN_MACRO` for `(lat, lon)`)
/// on page load or map mount so the user's very first query runs in 1–4 RTTs instead of 6–7!
pub fn step_prefetch(
    target: &TxgTarget,
    cache: &mut TxgCache,
    lat: Option<f64>,
    lon: Option<f64>,
) -> Result<Step<TxgPrefetchResponse>> {
    let mut missing: Vec<RangeReq> = Vec::new();
    match target {
        TxgTarget::SingleShard { shard_path } => {
            let Some(root) = cache.ensure_shard(shard_path, None, &mut missing)? else {
                return Ok(Step::NeedRanges(missing));
            };
            let Some(macros) = cache.get_shard_admin_names(
                shard_path,
                root.compression,
                root.admin_names_block,
                &mut missing,
            )?
            else {
                return Ok(Step::NeedRanges(missing));
            };
            Ok(Step::Done(TxgPrefetchResponse {
                router_loaded: false,
                shard_id: Some(root.shard_id.clone()),
                shard_path: Some(shard_path.clone()),
                macro_admins_loaded: macros.len(),
                range_stats: cache.take_query_stats(),
            }))
        }
        TxgTarget::Routed { router_path } => {
            let Some(router) = cache.ensure_router(router_path, &mut missing)? else {
                return Ok(Step::NeedRanges(missing));
            };
            let Some((la, lo)) = lat.zip(lon) else {
                return Ok(Step::Done(TxgPrefetchResponse {
                    router_loaded: true,
                    shard_id: None,
                    shard_path: None,
                    macro_admins_loaded: 0,
                    range_stats: cache.take_query_stats(),
                }));
            };
            let Some(sd) = pick_shard_for_point(&router.shards, la, lo)
                .filter(|sd| cache.is_shard_available(&sd.rel_path))
            else {
                return Ok(Step::Done(TxgPrefetchResponse {
                    router_loaded: true,
                    shard_id: None,
                    shard_path: None,
                    macro_admins_loaded: 0,
                    range_stats: cache.take_query_stats(),
                }));
            };
            let sp = sd.rel_path.clone();
            let Some(root) = cache.ensure_shard(&sp, Some(sd.shard_root_end), &mut missing)? else {
                return Ok(Step::NeedRanges(missing));
            };
            let Some(macros) = cache.get_shard_admin_names(
                &sp,
                root.compression,
                root.admin_names_block,
                &mut missing,
            )?
            else {
                return Ok(Step::NeedRanges(missing));
            };
            Ok(Step::Done(TxgPrefetchResponse {
                router_loaded: true,
                shard_id: Some(root.shard_id.clone()),
                shard_path: Some(sp),
                macro_admins_loaded: macros.len(),
                range_stats: cache.take_query_stats(),
            }))
        }
    }
}

