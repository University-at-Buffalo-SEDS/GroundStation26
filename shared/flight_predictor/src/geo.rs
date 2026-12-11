//! Local geometry, rounding and a small deterministic RNG shared by the
//! flight plans, the loss-of-signal prediction and the drift model.
use serde::{Deserialize, Serialize};

/// Mean Earth radius, as the UI's replay scene uses.
pub const EARTH_RADIUS_M: f64 = 6_371_008.8;

// ------------------------------------------------------------ geometry

/// Local tangent plane: ENU metres from an origin to latitude/longitude.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Origin {
    pub lat_deg: f64,
    pub lon_deg: f64,
    pub alt_msl_m: f64,
}

impl Origin {
    pub fn lat_lon(&self, e: f64, n: f64) -> (f64, f64) {
        let lat = self.lat_deg + (n / EARTH_RADIUS_M).to_degrees();
        let lon = self.lon_deg
            + (e / (EARTH_RADIUS_M * self.lat_deg.to_radians().cos().max(1e-6))).to_degrees();
        (lat, lon)
    }
    pub fn en(&self, lat: f64, lon: f64) -> (f64, f64) {
        let n = (lat - self.lat_deg).to_radians() * EARTH_RADIUS_M;
        let e = (lon - self.lon_deg).to_radians()
            * EARTH_RADIUS_M
            * self.lat_deg.to_radians().cos().max(1e-6);
        (e, n)
    }
}

pub fn round(x: f64, places: i32) -> f64 {
    let k = 10f64.powi(places);
    let r = (x * k).round() / k;
    if r == 0.0 { 0.0 } else { r }
}

/// Great-circle distance (m) and initial bearing (deg from north) from a to b.
pub fn distance_bearing(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> (f64, f64) {
    let (p1, p2) = (lat1.to_radians(), lat2.to_radians());
    let dp = p2 - p1;
    let dl = (lon2 - lon1).to_radians();
    let a = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
    let d = 2.0 * EARTH_RADIUS_M * a.sqrt().atan2((1.0 - a).sqrt());
    let y = dl.sin() * p2.cos();
    let x = p1.cos() * p2.sin() - p1.sin() * p2.cos() * dl.cos();
    (d, y.atan2(x).to_degrees().rem_euclid(360.0))
}

/// A 2D Gaussian summary of points (east, north m): mean, and the ellipse
/// holding `chi2` of the mass (semi-axes m, major axis bearing deg).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ellipse {
    pub e: f64,
    pub n: f64,
    pub semi_major_m: f64,
    pub semi_minor_m: f64,
    pub major_bearing_deg: f64,
}

impl Ellipse {
    pub fn of(points: &[(f64, f64)], chi2: f64) -> Option<Self> {
        if points.len() < 3 {
            return None;
        }
        let k = points.len() as f64;
        let (me, mn) = points
            .iter()
            .fold((0.0, 0.0), |a, p| (a.0 + p.0 / k, a.1 + p.1 / k));
        let (mut a, mut b, mut c) = (0.0, 0.0, 0.0);
        for p in points {
            let (de, dn) = (p.0 - me, p.1 - mn);
            a += de * de;
            b += de * dn;
            c += dn * dn;
        }
        let d = k - 1.0;
        Some(Self::from_covariance(me, mn, a / d, b / d, c / d, chi2))
    }
    /// From a covariance [[ee, en], [en, nn]].
    pub fn from_covariance(e: f64, n: f64, ee: f64, en: f64, nn: f64, chi2: f64) -> Self {
        let mid = (ee + nn) / 2.0;
        let r = (((ee - nn) / 2.0).powi(2) + en * en).sqrt();
        let (l1, l2) = ((mid + r).max(0.0), (mid - r).max(0.0));
        // Angle of the major axis from east, counter-clockwise.
        let theta = 0.5 * (2.0 * en).atan2(ee - nn);
        Self {
            e,
            n,
            semi_major_m: (l1 * chi2).sqrt(),
            semi_minor_m: (l2 * chi2).sqrt(),
            major_bearing_deg: (90.0 - theta.to_degrees()).rem_euclid(180.0),
        }
    }
    /// A closed ring (first point not repeated) of `k` points, [lat, lon].
    pub fn polygon(&self, origin: &Origin, k: usize) -> Vec<[f64; 2]> {
        let b = self.major_bearing_deg.to_radians();
        // Unit vectors (east, north) of the major and minor axes.
        let (ue, un) = (b.sin(), b.cos());
        let (ve, vn) = (un, -ue);
        (0..k)
            .map(|i| {
                let phi = 2.0 * std::f64::consts::PI * i as f64 / k as f64;
                let (x, y) = (
                    self.semi_major_m * phi.cos(),
                    self.semi_minor_m.max(0.5) * phi.sin(),
                );
                let (lat, lon) = origin.lat_lon(self.e + x * ue + y * ve, self.n + x * un + y * vn);
                [round(lat, 7), round(lon, 7)]
            })
            .collect()
    }
}

// ------------------------------------------------------------ random numbers

/// SplitMix64 with Box-Muller normals: small, deterministic per seed.
pub struct Rng(u64, Option<f64>);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed ^ 0x9E37_79B9_7F4A_7C15, None)
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    pub fn uniform(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    }
    pub fn normal(&mut self) -> f64 {
        if let Some(z) = self.1.take() {
            return z;
        }
        let (u1, u2) = (self.uniform(), self.uniform());
        let r = (-2.0 * u1.ln()).sqrt();
        let a = 2.0 * std::f64::consts::PI * u2;
        self.1 = Some(r * a.sin());
        r * a.cos()
    }
}

/// "12s", "4m 05s", "1h 02m".
pub fn format_age(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{}h {:02}m", s / 3600, (s % 3600) / 60)
    }
}
