//! Display label assembly with WOF hierarchy and rooftop postcode context.

use anyhow::Result;
use texspace_index::{EntityRecord, IndexReader};
use texspace_ingest::Layer;

pub(crate) fn format_entity_label(
    reader: &IndexReader,
    primary: &EntityRecord,
    all_ents: &[&EntityRecord],
) -> Result<String> {
    if !primary.parents.is_empty() {
        let labels = reader.fetch_wof_labels(&primary.parents)?;
        let mut parts = vec![primary.name.clone()];
        for &pid in &primary.parents {
            if let Some(lbl) = labels.get(&pid) {
                let text = if matches!(lbl.layer, Layer::Region | Layer::Country)
                    && !lbl.shortcode.is_empty()
                {
                    lbl.shortcode.clone()
                } else {
                    lbl.name.clone()
                };
                if !parts.iter().any(|p| p.eq_ignore_ascii_case(&text))
                    && lbl.layer != Layer::County
                {
                    parts.push(text);
                }
            }
        }
        return Ok(parts.join(", "));
    }
    append_context_label(reader, &primary.name, all_ents)
}

pub(crate) fn append_context_label(
    reader: &IndexReader,
    base_name: &str,
    all_ents: &[&EntityRecord],
) -> Result<String> {
    append_context_label_with_postcode(reader, base_name, all_ents, None)
}

pub(crate) fn append_context_label_with_postcode(
    reader: &IndexReader,
    base_name: &str,
    all_ents: &[&EntityRecord],
    rooftop_postcode: Option<&str>,
) -> Result<String> {
    let mut parts = vec![base_name.to_string()];
    let mut has_region = false;
    let mut has_postal = false;
    let has_local = all_ents
        .iter()
        .any(|e| matches!(e.layer, Layer::Macrohood | Layer::Locality));
    // Attach matched suburb/macrohood, locality (or county when neither is present), postalcode, and region.
    for target_layer in [
        Layer::Macrohood,
        Layer::Locality,
        Layer::County,
        Layer::PostalCode,
        Layer::Region,
    ] {
        if target_layer == Layer::County && has_local {
            continue;
        }
        if target_layer == Layer::Region && has_region {
            continue;
        }
        if let Some(ctx_ent) = all_ents.iter().find(|e| e.layer == target_layer) {
            if target_layer == Layer::Region {
                has_region = true;
            }
            if target_layer == Layer::PostalCode {
                has_postal = true;
            }
            if !parts.iter().any(|p| p.eq_ignore_ascii_case(&ctx_ent.name)) {
                parts.push(ctx_ent.name.clone());
            }
            if target_layer == Layer::Locality && !ctx_ent.parents.is_empty() {
                let labels = reader.fetch_wof_labels(&ctx_ent.parents)?;
                for &pid in &ctx_ent.parents {
                    if let Some(lbl) = labels.get(&pid) {
                        if lbl.layer == Layer::Region && !has_region {
                            let s = if !lbl.shortcode.is_empty() {
                                lbl.shortcode.clone()
                            } else {
                                lbl.name.clone()
                            };
                            if !parts.iter().any(|p| p.eq_ignore_ascii_case(&s)) {
                                parts.push(s);
                                has_region = true;
                            }
                        }
                    }
                }
            }
        } else if target_layer == Layer::PostalCode && !has_postal {
            // When the resolved rooftop record carries an authoritative postcode (e.g. `78732`,
            // `V6K2E1`, `11105`) and no separate PostalCode entity matched in `all_ents`,
            // include it cleanly right after Locality and before Region.
            if let Some(pc) = rooftop_postcode.map(str::trim).filter(|p| !p.is_empty()) {
                if !parts.iter().any(|p| p.eq_ignore_ascii_case(pc)) {
                    parts.push(pc.to_string());
                    has_postal = true;
                }
            }
        }
    }
    Ok(parts.join(", "))
}

