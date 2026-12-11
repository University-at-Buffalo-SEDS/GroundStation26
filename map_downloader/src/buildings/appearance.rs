//! What a building looks like, from its OpenStreetMap tags: its type, levels,
//! wall and roof material, roof shape and colours, stored per z15 tile in the
//! optional `building_appearance` side table (`gs26-bldg-look-v1`) beside the
//! unchanged `gs26-bldg-v1` geometry. The station appends these records to a
//! v1 tile to serve `gs26-bldg-v2` (docs/backend/buildings.md, "Appearance").
//!
//! One record per building, in the tile's building order: a flags byte, then
//! only the fields its bits name, one byte each (colours three, RGB):
//!
//! | bit | field | |
//! | --- | --- | --- |
//! | 0 | kind | [`KINDS`] code |
//! | 1 | levels | `building:levels`, rounded, 1-255 |
//! | 2 | roof levels | `roof:levels`, rounded, 1-255 |
//! | 3 | wall material | [`WALL_MATERIALS`] code |
//! | 4 | roof material | [`ROOF_MATERIALS`] code |
//! | 5 | roof shape | [`ROOF_SHAPES`] code |
//! | 6 | wall colour | `building:colour`, R G B |
//! | 7 | roof colour | `roof:colour`, R G B |
//!
//! A building with none of them is the single byte 0.
use super::*;

pub(crate) const LOOK_ENCODING: &str = "gs26-bldg-look-v1";
pub(crate) const LOOK_MAGIC: &[u8; 4] = b"GSA1";

/// Building type codes (1-based; 0 = unknown or `yes`), from `building` (or `building:part`).
pub(crate) const KINDS: &[(&str, &[&str])] = &[
    (
        "house",
        &[
            "house",
            "detached",
            "semidetached_house",
            "terrace",
            "bungalow",
            "cabin",
            "farm",
            "static_caravan",
            "houseboat",
        ],
    ),
    ("residential", &["residential", "apartments", "dormitory"]),
    (
        "commercial",
        &[
            "commercial",
            "office",
            "retail",
            "supermarket",
            "hotel",
            "kiosk",
        ],
    ),
    (
        "industrial",
        &[
            "industrial",
            "warehouse",
            "manufacture",
            "factory",
            "hangar",
            "storage_tank",
            "digester",
        ],
    ),
    (
        "civic",
        &[
            "school",
            "university",
            "college",
            "public",
            "civic",
            "government",
            "hospital",
            "fire_station",
            "train_station",
            "transportation",
            "library",
            "museum",
            "sports_hall",
            "stadium",
            "kindergarten",
            "grandstand",
        ],
    ),
    (
        "religious",
        &[
            "church",
            "chapel",
            "cathedral",
            "mosque",
            "temple",
            "synagogue",
            "shrine",
            "religious",
            "monastery",
        ],
    ),
    (
        "outbuilding",
        &[
            "garage",
            "garages",
            "shed",
            "hut",
            "service",
            "toilets",
            "container",
            "bunker",
        ],
    ),
    (
        "farm",
        &["barn", "farm_auxiliary", "stable", "cowshed", "sty", "silo"],
    ),
    ("parking", &["parking"]),
    ("greenhouse", &["greenhouse", "glasshouse"]),
    ("roof", &["roof", "carport"]),
];

/// `building:material` codes (1-based; 0 = unknown).
pub(crate) const WALL_MATERIALS: &[(&str, &[&str])] = &[
    ("brick", &["brick", "bricks", "clay"]),
    (
        "concrete",
        &[
            "concrete",
            "cement_block",
            "reinforced_concrete",
            "cinder_block",
            "block",
        ],
    ),
    ("glass", &["glass", "mirror"]),
    (
        "metal",
        &["metal", "steel", "aluminium", "aluminum", "copper", "tin"],
    ),
    (
        "wood",
        &["wood", "timber_framing", "timber", "log", "vinyl", "siding"],
    ),
    ("plaster", &["plaster", "stucco", "render", "adobe", "loam"]),
    (
        "stone",
        &["stone", "sandstone", "limestone", "granite", "marble"],
    ),
];

/// `roof:material` codes (1-based; 0 = unknown).
pub(crate) const ROOF_MATERIALS: &[(&str, &[&str])] = &[
    ("tiles", &["roof_tiles", "tile", "tiles", "clay", "ceramic"]),
    ("concrete", &["concrete", "eternit", "cement"]),
    (
        "metal",
        &[
            "metal",
            "metal_sheet",
            "tin",
            "copper",
            "zinc",
            "steel",
            "aluminium",
            "aluminum",
        ],
    ),
    (
        "asphalt",
        &[
            "asphalt_shingle",
            "asphalt",
            "tar_paper",
            "bitumen",
            "shingle",
            "shingles",
            "roofing_felt",
            "membrane",
            "pvc",
            "epdm",
        ],
    ),
    ("slate", &["slate"]),
    ("glass", &["glass", "acrylic_glass", "plastic"]),
    ("grass", &["grass", "plants", "green"]),
    ("wood", &["wood", "wooden_shingles"]),
    ("gravel", &["gravel", "pebblestone"]),
    ("stone", &["stone"]),
    ("thatch", &["thatch", "reed", "straw"]),
];

/// `roof:shape` codes (1-based; 0 = unknown).
pub(crate) const ROOF_SHAPES: &[(&str, &[&str])] = &[
    ("flat", &["flat"]),
    ("gabled", &["gabled", "gable"]),
    ("hipped", &["hipped", "hip"]),
    ("pyramidal", &["pyramidal", "pyramid"]),
    ("skillion", &["skillion", "lean_to", "shed"]),
    ("dome", &["dome"]),
    ("gambrel", &["gambrel"]),
    ("mansard", &["mansard"]),
    ("half-hipped", &["half-hipped", "half_hipped"]),
    ("round", &["round", "barrel"]),
    ("onion", &["onion"]),
    ("cone", &["cone", "conical"]),
    ("saltbox", &["saltbox"]),
    ("sawtooth", &["sawtooth"]),
];

/// A building's appearance; 0 / None = not tagged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Appearance {
    pub kind: u8,
    pub levels: u8,
    pub roof_levels: u8,
    pub wall_material: u8,
    pub roof_material: u8,
    pub roof_shape: u8,
    pub wall_colour: Option<[u8; 3]>,
    pub roof_colour: Option<[u8; 3]>,
}

fn normalise(raw: &str) -> String {
    raw.split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .replace([' ', '-'], "_")
}

/// The 1-based code of a tag value in a table, 0 when unknown.
pub(crate) fn code(table: &[(&str, &[&str])], raw: Option<&str>) -> u8 {
    let Some(raw) = raw else { return 0 };
    let value = normalise(raw);
    let value = value.as_str();
    table
        .iter()
        .position(|(name, aliases)| {
            name.replace('-', "_") == value || aliases.iter().any(|a| a.replace('-', "_") == value)
        })
        .map_or(0, |i| (i + 1) as u8)
}

/// CSS and common OpenStreetMap colour names.
const NAMED_COLOURS: &[(&str, [u8; 3])] = &[
    ("white", [255, 255, 255]),
    ("black", [0, 0, 0]),
    ("grey", [128, 128, 128]),
    ("gray", [128, 128, 128]),
    ("lightgrey", [211, 211, 211]),
    ("lightgray", [211, 211, 211]),
    ("darkgrey", [169, 169, 169]),
    ("darkgray", [169, 169, 169]),
    ("dimgrey", [105, 105, 105]),
    ("dimgray", [105, 105, 105]),
    ("silver", [192, 192, 192]),
    ("gainsboro", [220, 220, 220]),
    ("whitesmoke", [245, 245, 245]),
    ("red", [255, 0, 0]),
    ("darkred", [139, 0, 0]),
    ("maroon", [128, 0, 0]),
    ("brown", [165, 42, 42]),
    ("saddlebrown", [139, 69, 19]),
    ("sienna", [160, 82, 45]),
    ("chocolate", [210, 105, 30]),
    ("peru", [205, 133, 63]),
    ("sandybrown", [244, 164, 96]),
    ("burlywood", [222, 184, 135]),
    ("tan", [210, 180, 140]),
    ("wheat", [245, 222, 179]),
    ("beige", [245, 245, 220]),
    ("cream", [255, 253, 208]),
    ("ivory", [255, 255, 240]),
    ("linen", [250, 240, 230]),
    ("antiquewhite", [250, 235, 215]),
    ("bisque", [255, 228, 196]),
    ("khaki", [240, 230, 140]),
    ("yellow", [255, 255, 0]),
    ("gold", [255, 215, 0]),
    ("orange", [255, 165, 0]),
    ("darkorange", [255, 140, 0]),
    ("coral", [255, 127, 80]),
    ("salmon", [250, 128, 114]),
    ("terracotta", [204, 78, 92]),
    ("pink", [255, 192, 203]),
    ("green", [0, 128, 0]),
    ("darkgreen", [0, 100, 0]),
    ("olive", [128, 128, 0]),
    ("lightgreen", [144, 238, 144]),
    ("teal", [0, 128, 128]),
    ("blue", [0, 0, 255]),
    ("navy", [0, 0, 128]),
    ("darkblue", [0, 0, 139]),
    ("lightblue", [173, 216, 230]),
    ("steelblue", [70, 130, 180]),
    ("slategrey", [112, 128, 144]),
    ("slategray", [112, 128, 144]),
    ("darkslategrey", [47, 79, 79]),
    ("darkslategray", [47, 79, 79]),
    ("purple", [128, 0, 128]),
];

/// A colour tag: `#rgb`, `#rrggbb` (with or without `#`) or a colour name
/// (`light grey`, `light_grey` and `lightgrey` alike).
pub(crate) fn parse_colour(raw: &str) -> Option<[u8; 3]> {
    let s = raw.split(';').next()?.trim().to_ascii_lowercase();
    let hex = s.strip_prefix('#').unwrap_or(&s);
    if (hex.len() == 3 || hex.len() == 6) && hex.chars().all(|c| c.is_ascii_hexdigit()) {
        let v: Vec<u8> = if hex.len() == 3 {
            hex.chars()
                .map(|c| u8::from_str_radix(&c.to_string(), 16).map(|d| d * 17))
                .collect::<Result<_, _>>()
                .ok()?
        } else {
            (0..3)
                .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16))
                .collect::<Result<_, _>>()
                .ok()?
        };
        // "bad" or "add" are words, not colours: only a '#' makes three letters hex.
        if s.starts_with('#') || hex.len() == 6 || hex.chars().any(|c| c.is_ascii_digit()) {
            return Some([v[0], v[1], v[2]]);
        }
    }
    let name: String = s.chars().filter(|c| c.is_ascii_alphabetic()).collect();
    NAMED_COLOURS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, rgb)| *rgb)
}

fn level_count(raw: Option<&str>) -> u8 {
    raw.and_then(|r| {
        r.split(';')
            .next()?
            .trim()
            .replace(',', ".")
            .parse::<f32>()
            .ok()
    })
    .filter(|v| v.is_finite() && *v > 0.0)
    .map_or(0, |v| v.round().clamp(1.0, 255.0) as u8)
}

/// The appearance tags of one element.
pub(crate) fn appearance(tags: &Map<String, Value>) -> Appearance {
    let kind = tag(tags, "building")
        .filter(|k| *k != "yes")
        .or_else(|| tag(tags, "building:part").filter(|k| *k != "yes"));
    Appearance {
        kind: code(KINDS, kind),
        levels: level_count(tag(tags, "building:levels")),
        roof_levels: level_count(tag(tags, "roof:levels")),
        wall_material: code(
            WALL_MATERIALS,
            tag(tags, "building:material").or_else(|| tag(tags, "building:facade:material")),
        ),
        roof_material: code(ROOF_MATERIALS, tag(tags, "roof:material")),
        roof_shape: code(ROOF_SHAPES, tag(tags, "roof:shape")),
        wall_colour: tag(tags, "building:colour")
            .or_else(|| tag(tags, "building:color"))
            .or_else(|| tag(tags, "building:facade:colour"))
            .and_then(parse_colour),
        roof_colour: tag(tags, "roof:colour")
            .or_else(|| tag(tags, "roof:color"))
            .and_then(parse_colour),
    }
}

impl Appearance {
    pub(crate) fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The record (see the module documentation).
    pub(crate) fn encode(&self, out: &mut Vec<u8>) {
        let bytes = [
            self.kind,
            self.levels,
            self.roof_levels,
            self.wall_material,
            self.roof_material,
            self.roof_shape,
        ];
        let mut flags = 0u8;
        for (i, b) in bytes.iter().enumerate() {
            if *b != 0 {
                flags |= 1 << i;
            }
        }
        if self.wall_colour.is_some() {
            flags |= 1 << 6;
        }
        if self.roof_colour.is_some() {
            flags |= 1 << 7;
        }
        out.push(flags);
        out.extend(bytes.iter().filter(|b| **b != 0));
        out.extend(self.wall_colour.iter().flatten());
        out.extend(self.roof_colour.iter().flatten());
    }

    /// One record at `at`; advances it.
    pub(crate) fn decode(bytes: &[u8], at: &mut usize) -> Result<Self> {
        let mut take = || -> Result<u8> {
            let b = *bytes.get(*at).context("truncated appearance record")?;
            *at += 1;
            Ok(b)
        };
        let flags = take()?;
        let mut field = |bit: u8| -> Result<u8> {
            if flags & (1 << bit) != 0 {
                take()
            } else {
                Ok(0)
            }
        };
        let mut out = Self {
            kind: field(0)?,
            levels: field(1)?,
            roof_levels: field(2)?,
            wall_material: field(3)?,
            roof_material: field(4)?,
            roof_shape: field(5)?,
            ..Self::default()
        };
        let mut rgb = |bit: u8| -> Result<Option<[u8; 3]>> {
            if flags & (1 << bit) == 0 {
                return Ok(None);
            }
            let s = bytes
                .get(*at..*at + 3)
                .context("truncated appearance colour")?;
            *at += 3;
            Ok(Some([s[0], s[1], s[2]]))
        };
        out.wall_colour = rgb(6)?;
        out.roof_colour = rgb(7)?;
        Ok(out)
    }
}

/// `gs26-bldg-look-v1` for one tile: `GSA1`, varint count, one record per
/// building in the tile's order. None when no building has any appearance.
pub(crate) fn encode_looks(buildings: &[Footprint]) -> Option<Vec<u8>> {
    if buildings.iter().all(|b| b.look.is_empty()) {
        return None;
    }
    let mut out = LOOK_MAGIC.to_vec();
    put_varint(&mut out, buildings.len() as u64);
    for b in buildings {
        b.look.encode(&mut out);
    }
    Some(out)
}

/// Validates and decodes a `gs26-bldg-look-v1` blob.
pub(crate) fn decode_looks(bytes: &[u8]) -> Result<Vec<Appearance>> {
    ensure!(
        bytes.len() >= 5 && &bytes[..4] == LOOK_MAGIC,
        "not a {LOOK_ENCODING} record set"
    );
    let mut at = 4usize;
    let mut count = 0u64;
    for shift in (0..64).step_by(7) {
        let b = *bytes.get(at).context("truncated appearance count")?;
        at += 1;
        count |= u64::from(b & 0x7f) << shift;
        if b < 0x80 {
            break;
        }
    }
    ensure!(count <= 1_000_000, "implausible appearance count");
    let mut out = Vec::with_capacity(count as usize);
    for _ in 0..count {
        out.push(Appearance::decode(bytes, &mut at)?);
    }
    ensure!(at == bytes.len(), "trailing bytes in appearance records");
    Ok(out)
}

/// CRC-32 of a stored (compressed) tile: an appearance row applies only to
/// the tile it was written with.
pub(crate) fn tile_crc(blob: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(blob);
    crc.sum()
}

#[cfg(test)]
#[path = "appearance_tests.rs"]
mod tests;
