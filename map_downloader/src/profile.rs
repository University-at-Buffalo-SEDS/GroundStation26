//! Coverage and admission limits for the independent recovery-station dataset.
use crate::{DEFAULT_MAX_ZOOM, URRG_BOUNDS, coverage_bounds, tile_range_for_bounds};
use anyhow::{Context, Result, ensure};
use std::collections::HashSet;
pub(crate) type Bounds = (f64, f64, f64, f64);
// UB official visitor directions: north43.001,-78.790; south42.953,-78.818;
// downtown42.899,-78.866. https://www.buffalo.edu/home/visiting-ub.html
pub(crate) const UB_BOUNDS: Bounds = (-78.91, 42.87, -78.74, 43.04);
// Midland city and nearby airport (FAA MAF diagram:31°57'N,102°12'W).
// https://aeronav.faa.gov/afd/22JAN2026/SC_rear_22JAN2026.pdf
pub(crate) const MIDLAND_BOUNDS: Bounds = (-102.30, 31.85, -101.95, 32.10);
/// The West Texas launch site (31.758 N, 102.046 W) with about 10 km of
/// recovery area around it; it adjoins the city box at 31.85 N.
pub(crate) const MIDLAND_LAUNCH_BOUNDS: Bounds = (-102.15, 31.67, -101.94, 31.85);
/// The city box stops one zoom short of the deepest level, so the launch and
/// recovery area fits the RRLS worst-case plan at full detail.
pub(crate) const MIDLAND_CITY_MAX_ZOOM: u32 = 16;
/// The default high-detail regions for both profiles: UB, URRG and Midland
/// (city plus launch and recovery area).
pub(crate) const RRLS_BOUNDS: &[Bounds] = &[
    UB_BOUNDS,
    URRG_BOUNDS,
    MIDLAND_BOUNDS,
    MIDLAND_LAUNCH_BOUNDS,
];
const RRLS_DEEPEST_BOUNDS: &[Bounds] = &[UB_BOUNDS, URRG_BOUNDS, MIDLAND_LAUNCH_BOUNDS];
pub(crate) const RRLS_REGION: &str = "rrls";
/// High-detail regions an operator may pick (download_map.py --regions or
/// its TUI), as MAP_REGIONS=urrg,ub,midland.
pub(crate) const SELECTABLE_REGIONS: &[(&str, &[Bounds])] = &[
    ("urrg", &[URRG_BOUNDS]),
    ("ub", &[UB_BOUNDS]),
    ("midland", &[MIDLAND_BOUNDS, MIDLAND_LAUNCH_BOUNDS]),
];
/// Parses a MAP_REGIONS value: one or more selectable names, comma separated.
pub(crate) fn parse_regions(value: &str) -> Result<Vec<Bounds>> {
    let mut picked = Vec::new();
    for name in value
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        let boxes = SELECTABLE_REGIONS
            .iter()
            .find(|(known, _)| known.eq_ignore_ascii_case(name))
            .map(|(_, boxes)| *boxes)
            .with_context(|| {
                format!("MAP_REGIONS: unknown region {name:?} (choose from urrg, ub, midland)")
            })?;
        for bounds in boxes {
            if !picked.contains(bounds) {
                picked.push(*bounds);
            }
        }
    }
    ensure!(
        !picked.is_empty(),
        "MAP_REGIONS must name at least one of urrg, ub, midland"
    );
    Ok(picked)
}
/// The regions drawn at zoom `z`: the Midland city box ends at
/// MIDLAND_CITY_MAX_ZOOM.
fn at_zoom(regions: &'static [Bounds], deepest: &'static [Bounds], z: u32) -> &'static [Bounds] {
    if z > MIDLAND_CITY_MAX_ZOOM {
        deepest
    } else {
        regions
    }
}
/// The high-detail regions at zoom `z`: the operator's MAP_REGIONS selection,
/// else the defaults (RRLS_BOUNDS).
pub(crate) fn detail_regions(z: u32) -> &'static [Bounds] {
    match selected_regions().ok().flatten() {
        Some(picked) => {
            static DEEPEST: std::sync::OnceLock<Vec<Bounds>> = std::sync::OnceLock::new();
            let deepest = DEEPEST.get_or_init(|| {
                picked
                    .iter()
                    .copied()
                    .filter(|b| *b != MIDLAND_BOUNDS)
                    .collect()
            });
            at_zoom(picked, deepest, z)
        }
        None => at_zoom(RRLS_BOUNDS, RRLS_DEEPEST_BOUNDS, z),
    }
}
/// The default high-detail regions at zoom `z`, whatever MAP_REGIONS says
/// (the coverage pruning keeps unless the operator asks otherwise).
pub(crate) fn default_detail_regions(z: u32) -> &'static [Bounds] {
    at_zoom(RRLS_BOUNDS, RRLS_DEEPEST_BOUNDS, z)
}
/// The operator's high-detail selection, or None (unset) for each profile's
/// default regions. Read once; main validates it before any download.
pub(crate) fn selected_regions() -> Result<Option<&'static [Bounds]>> {
    static SELECTED: std::sync::OnceLock<Option<Vec<Bounds>>> = std::sync::OnceLock::new();
    if let Some(selected) = SELECTED.get() {
        return Ok(selected.as_deref());
    }
    let parsed = match std::env::var("MAP_REGIONS") {
        Ok(value) => Some(parse_regions(&value)?),
        Err(_) => None,
    };
    Ok(SELECTED.get_or_init(|| parsed).as_deref())
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Profile {
    GroundStation,
    Rrls,
}
impl Profile {
    pub(crate) fn parse(value: &str) -> Result<Self> {
        match value {
            "groundstation" => Ok(Self::GroundStation),
            "rrls" => Ok(Self::Rrls),
            _ => anyhow::bail!("MAP_PROFILE must be groundstation or rrls"),
        }
    }
    pub(crate) fn configured() -> Result<Self> {
        Self::parse(&std::env::var("MAP_PROFILE").unwrap_or_else(|_| "groundstation".into()))
    }
    pub(crate) fn bounds(self, z: u32) -> &'static [Bounds] {
        match self {
            Self::GroundStation => coverage_bounds(z),
            Self::Rrls => detail_regions(z),
        }
    }
    /// The profile's default coverage at zoom `z` (MAP_REGIONS ignored).
    pub(crate) fn default_bounds(self, z: u32) -> &'static [Bounds] {
        match self {
            Self::GroundStation if z <= crate::BASE_COVERAGE_MAX_ZOOM => &[crate::NA_BOUNDS],
            _ => default_detail_regions(z),
        }
    }
    pub(crate) fn default_region(self) -> &'static str {
        match self {
            Self::GroundStation => crate::REGION,
            Self::Rrls => RRLS_REGION,
        }
    }
    pub(crate) fn validate(self, z: u32, direct: bool, resume: bool, bundle: bool) -> Result<()> {
        if self == Self::Rrls {
            ensure!(
                z <= DEFAULT_MAX_ZOOM,
                "RRLS profile supports zoom0..=17; higher zoom exceeds the bounded dataset plan"
            );
            ensure!(
                direct && resume && bundle,
                "RRLS profile requires direct-to-DB, bundle and resume enabled; legacy/rebuild modes cannot preserve its storage bound"
            );
            let planned = planned_bytes(z)?;
            ensure!(
                planned <= crate::budget::MAX_DATABASE_BYTES,
                "RRLS worst-case tile plan exceeds its database budget"
            );
            println!(
                "RRLS worst-case database plan: {planned} bytes; dataset cap50,000,000,000 bytes including SQLite WAL and other files"
            );
        }
        Ok(())
    }
}
pub(crate) fn planned_bytes(max_zoom: u32) -> Result<u64> {
    let mut count = 0u64;
    for z in 0..=max_zoom {
        let mut coords = HashSet::new();
        for &b in Profile::Rrls.bounds(z) {
            let (a, c, d, e) = tile_range_for_bounds(b, z);
            for x in a..=c {
                for y in d..=e {
                    coords.insert((x, y));
                }
            }
        }
        count = count
            .checked_add(coords.len() as u64)
            .context("RRLS tile count overflow")?;
    }
    // Maximum admitted image body plus conservative per-tile page/index overhead.
    count
        .checked_mul((crate::network::MAX_TILE_BYTES + 64 * 1024) as u64)
        .and_then(|n| n.checked_add(64 * 1024 * 1024))
        .context("RRLS byte plan overflow")
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn map_regions_selects_one_or_more_named_regions() {
        assert_eq!(parse_regions("urrg").unwrap(), vec![URRG_BOUNDS]);
        assert_eq!(
            parse_regions(" UB , midland,ub").unwrap(),
            vec![UB_BOUNDS, MIDLAND_BOUNDS, MIDLAND_LAUNCH_BOUNDS]
        );
        assert!(parse_regions("").is_err());
        assert!(parse_regions("urrg,texas").is_err());
    }
    #[test]
    fn rrls_never_selects_bulk_regions_and_contains_all_sites() {
        for z in 0..=MIDLAND_CITY_MAX_ZOOM {
            assert_eq!(Profile::Rrls.bounds(z), RRLS_BOUNDS);
        }
        // The deepest zoom keeps the launch and recovery area, not the city.
        assert_eq!(Profile::Rrls.bounds(17), RRLS_DEEPEST_BOUNDS);
        assert!(!Profile::Rrls.bounds(17).contains(&MIDLAND_BOUNDS));
        for (lon, lat) in [
            (-78.790, 43.001),
            (-78.818, 42.953),
            (-78.866, 42.899),
            (-77.1941, 42.7004),
            (-102.20, 31.95),
            (-102.08, 32.0),
            // The West Texas launch site and its recovery area.
            (-102.046, 31.758),
            (-102.14, 31.68),
            (-101.95, 31.84),
        ] {
            assert!(
                RRLS_BOUNDS
                    .iter()
                    .any(|b| lon >= b.0 && lon <= b.2 && lat >= b.1 && lat <= b.3)
            );
        }
        assert_eq!(
            Profile::GroundStation.bounds(crate::BASE_COVERAGE_MAX_ZOOM),
            &[crate::NA_BOUNDS]
        );
    }
    #[test]
    fn worst_case_plan_fits_but_unsupported_modes_are_rejected() {
        assert!(planned_bytes(17).unwrap() < crate::budget::MAX_DATABASE_BYTES);
        assert!(Profile::Rrls.validate(17, true, true, true).is_ok());
        for (z, d, r, b) in [
            (18, true, true, true),
            (17, false, true, true),
            (17, true, false, true),
            (17, true, true, false),
        ] {
            assert!(Profile::Rrls.validate(z, d, r, b).is_err());
        }
        assert!(Profile::parse("typo").is_err());
    }
}
