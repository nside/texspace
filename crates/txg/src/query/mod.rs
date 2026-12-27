//! Sans-I/O HTTP-Range query engine for TXG v2 archives (`TXGR` router + `TXGS` shards).
//!
//! Uses a deterministic cache-driven replay model:
//! 1. Caller invokes `step_*(&target, &mut cache, ...)`
//! 2. Engine returns `Step::NeedRanges(reqs)` containing ALL missing byte ranges for the current
//!    stage so the caller can fetch them in one parallel network RTT (`Promise.all` in JS /
//!    HTTP keep-alive or local `pread` in Rust).
//! 3. Caller inserts fetched bytes into `TxgCache` and calls `step_*` again until `Step::Done(res)`.

pub(crate) mod admin;
mod autocomplete;
mod cache;
pub(crate) mod fuzzy;
mod helpers;
mod house;
mod nearby;
mod rank;
mod reverse;
mod router;
mod search;
mod search_addr;
mod search_place;
mod search_poi_expand;
mod search_rescue;
mod search_stages;
mod structured;
mod types;
mod verify;

pub use autocomplete::step_autocomplete;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use cache::MacroAdminIndex;
pub use cache::{TxgCache, run_sync};
pub use nearby::{TxgNearbyHit, TxgNearbyRequest, TxgNearbyResponse, step_nearby};
pub use rank::set_dump_rank_features;
pub use reverse::step_reverse;
pub use search::{SearchSession, search_sync, step_search};
pub use structured::{
    TxgStructuredHit, TxgStructuredQuery, TxgStructuredResponse, step_structured,
};
pub use verify::{step_prefetch, step_verify};
pub use types::{
    LAYER_ADDRESS, LAYER_CAMPUS, LAYER_COUNTRY, LAYER_COUNTY, LAYER_LANDMARK, LAYER_LOCALITY,
    LAYER_MACROHOOD, LAYER_MICROHOOD, LAYER_NEIGHBOURHOOD, LAYER_PARCEL, LAYER_POSTALCODE,
    LAYER_REGION, LAYER_STREET, LAYER_VENUE, RangeReq, RangeStats, Step, TxgComponents, TxgHit,
    TxgPrefetchResponse, TxgQueryOptions, TxgReverseHit, TxgReverseResponse, TxgSearchResponse,
    TxgTarget, TxgVerifyResponse, layer_name,
};
