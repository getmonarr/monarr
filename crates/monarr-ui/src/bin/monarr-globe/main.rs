//! On-demand globe geometry. JS owns browser resources, GPU submission and the
//! render loop. This module owns decoding, path selection and camera motion.
pub mod camera;
pub mod geo;
pub mod network;

#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

fn main() {}

// Inputs are local, versioned assets (currently 17–48 KiB). Check lengths and
// references before expanding them into renderable map or graph structures.
const MAX_BYTES: usize = 512 * 1024;

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take(&mut self, len: usize) -> Option<&[u8]> {
        let (head, tail) = self.0.split_at_checked(len)?;
        self.0 = tail;
        Some(head)
    }

    fn byte(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    fn word(&mut self) -> Option<usize> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?) as usize)
    }

    fn point(&mut self) -> Option<Point> {
        let lon = self.word()? as i16;
        let lat = self.word()? as i16;
        Point::checked(lat as f64 / 100., lon as f64 / 100.)
    }

    fn name(&mut self) -> Option<String> {
        let len = self.byte()? as usize;
        let name = std::str::from_utf8(self.take(len)?).ok()?;
        (!name.contains('\0')).then(|| name.to_owned())
    }
}

#[derive(Clone, Copy)]
struct Point {
    lat: f64,
    lon: f64,
}

impl Point {
    fn checked(lat: f64, lon: f64) -> Option<Self> {
        (lat.abs() <= 90. && lon.abs() <= 180.).then_some(Self { lat, lon })
    }

    fn unit(self) -> [f64; 3] {
        let (s, c) = self.lat.to_radians().sin_cos();
        let (sl, cl) = self.lon.to_radians().sin_cos();
        [c * cl, s, -c * sl]
    }

    fn km(self, other: Self) -> f64 {
        let a = self.lat.to_radians();
        let b = other.lat.to_radians();
        let x = ((b - a) * 0.5).sin();
        let y = ((other.lon - self.lon).to_radians() * 0.5).sin();
        12742.
            * (x * x + a.cos() * b.cos() * y * y)
                .clamp(0., 1.)
                .sqrt()
                .asin()
    }

    // Preproject the static map once. Each frame then only needs scale and translation.
    fn pack(self, output: &mut Vec<f64>) {
        let theta = (ROOT3 * 0.5 * self.lat.to_radians().sin()).asin();
        let (y, dy) = equal_earth_y(theta);
        let x = 2. * ROOT3 * self.lon.to_radians() * theta.cos() / (3. * dy);
        output.extend([self.lat, self.lon, x / 2.75, y / 2.75]);
    }
}

const ROOT3: f64 = 1.732_050_807_568_877_2;

// Equal Earth projection and its derivative for Newton inversion.
fn equal_earth_y(theta: f64) -> (f64, f64) {
    let [a, b, c, d] = [1.340264, -0.081106, 0.000893, 0.003796];
    let t2 = theta * theta;
    let t6 = t2 * t2 * t2;
    (
        theta * (a + b * t2 + t6 * (c + d * t2)),
        a + 3. * b * t2 + t6 * (7. * c + 9. * d * t2),
    )
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub fn unproject(nx: f64, ny: f64) -> Option<Vec<f64>> {
    let y = ny * 2.75;
    if y.abs() > 1.32 || !y.is_finite() {
        return None;
    }
    let mut theta = y / 1.340264;
    for _ in 0..6 {
        let (f, df) = equal_earth_y(theta);
        theta -= (f - y) / df;
    }
    let lat = (2. / ROOT3 * theta.sin()).asin().to_degrees();
    let lon = (3. * nx * 2.75 * equal_earth_y(theta).1 / (2. * ROOT3 * theta.cos())).to_degrees();
    Point::checked(lat, lon)?;
    Some(vec![lat, lon])
}

// Record format shared with fiber overlays: group, point count, then
// [latitude, longitude, normalized x, normalized y] for each point.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub fn map_lines(data: &[u8], borders: bool) -> Option<Vec<f64>> {
    let mut input = Reader(data);
    let magic = if borders { b"MWBD" } else { b"MWLD" };
    if data.len() > MAX_BYTES || input.take(4)? != magic {
        return None;
    }
    let mut lines = Vec::new();
    for group in 0..=usize::from(borders) {
        for _ in 0..input.word()? {
            let count = input.word()?;
            if count < 2 {
                return None;
            }
            lines.extend([group as f64, count as f64]);
            for _ in 0..count {
                input.point()?.pack(&mut lines);
            }
        }
    }
    input.0.is_empty().then_some(lines)
}

#[cfg(test)]
mod tests;
