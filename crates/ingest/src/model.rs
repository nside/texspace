use geo::Geometry;
use serde::{Deserialize, Serialize};
use texspace_spatial::PointKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum Source {
    Wof = 0,
    Osm = 1,
    OpenAddresses = 2,
    Geonames = 3,
    Parcels = 4,
    Overture = 5,
    Overlay = 6,
}

impl Source {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Source::Wof,
            1 => Source::Osm,
            2 => Source::OpenAddresses,
            3 => Source::Geonames,
            4 => Source::Parcels,
            5 => Source::Overture,
            _ => Source::Overlay,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Source::Wof => "whosonfirst",
            Source::Osm => "openstreetmap",
            Source::OpenAddresses => "openaddresses",
            Source::Geonames => "geonames",
            Source::Parcels => "parcels",
            Source::Overture => "overture",
            Source::Overlay => "overlay",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[repr(u8)]
pub enum Layer {
    Country = 0,
    Region = 1,
    County = 2,
    Locality = 3,
    Macrohood = 4,
    Neighbourhood = 5,
    Microhood = 6,
    PostalCode = 7,
    Campus = 8,
    Street = 9,
    Landmark = 10,
    Venue = 11,
    Address = 12,
    Parcel = 13,
}

impl Layer {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Layer::Country,
            1 => Layer::Region,
            2 => Layer::County,
            3 => Layer::Locality,
            4 => Layer::Macrohood,
            5 => Layer::Neighbourhood,
            6 => Layer::Microhood,
            7 => Layer::PostalCode,
            8 => Layer::Campus,
            9 => Layer::Street,
            10 => Layer::Landmark,
            11 => Layer::Venue,
            12 => Layer::Address,
            _ => Layer::Parcel,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Layer::Country => "country",
            Layer::Region => "region",
            Layer::County => "county",
            Layer::Locality => "locality",
            Layer::Macrohood => "macrohood",
            Layer::Neighbourhood => "neighbourhood",
            Layer::Microhood => "microhood",
            Layer::PostalCode => "postalcode",
            Layer::Campus => "campus",
            Layer::Street => "street",
            Layer::Landmark => "landmark",
            Layer::Venue => "venue",
            Layer::Address => "address",
            Layer::Parcel => "parcel",
        }
    }

    pub fn default_point_radius_m(self) -> f64 {
        match self {
            Layer::Country | Layer::Region => PointKind::Region.default_radius_m(),
            Layer::County => PointKind::County.default_radius_m(),
            Layer::Locality => PointKind::Locality.default_radius_m(),
            Layer::Macrohood | Layer::Neighbourhood => PointKind::Neighbourhood.default_radius_m(),
            Layer::Microhood | Layer::Campus => PointKind::Microhood.default_radius_m(),
            Layer::PostalCode => PointKind::PostalCode.default_radius_m(),
            Layer::Street | Layer::Landmark | Layer::Venue => PointKind::Poi.default_radius_m(),
            Layer::Address | Layer::Parcel => PointKind::Address.default_radius_m(),
        }
    }

    /// Relative specificity prior for ranking (more specific features rank higher when
    /// query tokens are equally explained).
    pub fn specificity_weight(self) -> f64 {
        match self {
            Layer::Parcel => 1.02,
            Layer::Address => 1.00,
            Layer::Venue => 0.90,
            Layer::Street => 0.89,
            Layer::Landmark => 0.87,
            Layer::Campus => 0.80,
            Layer::PostalCode => 0.75,
            Layer::Microhood => 0.72,
            Layer::Neighbourhood => 0.70,
            Layer::Macrohood => 0.65,
            Layer::Locality => 0.60,
            Layer::County => 0.45,
            Layer::Region => 0.30,
            Layer::Country => 0.15,
        }
    }
}

/// A single spatial entity produced by any Pelias source importer.
#[derive(Clone, Debug)]
pub struct RawEntity {
    pub source: Source,
    pub layer: Layer,
    pub source_id: String,
    pub name: String,
    pub shortcode: String,
    pub lat: f64,
    pub lon: f64,
    pub popularity: f64,
    /// Deduplicated, normalized attribute strings associated with this entity.
    pub attributes: Vec<String>,
    /// Optional WOF hierarchy IDs (country, region, county, locality, etc.).
    pub parents: Vec<i64>,
    pub geometry: Geometry<f64>,
    pub point_radius_m: f64,
}

/// An address-point record (from OpenAddresses / EAS or OSM `addr:*`) attached to a street
/// entity rather than polluting the primary TEXSPACE attribute space with raw house numbers.
#[derive(Clone, Debug)]
pub struct RawAddress {
    pub street_norm: String,
    pub street_display: String,
    pub housenumber: String,
    pub lat: f64,
    pub lon: f64,
    pub postcode: String,
    pub city: String,
}

/// A cadastral parcel polygon (e.g. CA APN or Hawaii TMK) optionally linked to a street
/// and house-number range. Stored in a dedicated `parcels` table so millions of parcels
/// never bloat TEXSPACE's primary attribute footprint or trigram index.
#[derive(Clone, Debug)]
pub struct RawParcel {
    pub apn_norm: String,
    pub apn_display: String,
    pub street_norm: Option<String>,
    pub street_display: Option<String>,
    pub from_number: Option<String>,
    pub to_number: Option<String>,
    pub lat: f64,
    pub lon: f64,
    pub postcode: String,
    pub geometry: Geometry<f64>,
}

#[derive(Default, Debug)]
pub struct IngestOutput {
    pub entities: Vec<RawEntity>,
    pub addresses: Vec<RawAddress>,
}
