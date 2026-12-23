#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

#[derive(Clone, Copy)]
struct Pose {
    lat: f64,
    lon: f64,
    dist: f64,
}

fn wrap(lon: f64) -> f64 {
    super::geo::cycle(lon + 180., 360.) - 180.
}

struct Flight {
    origin: Pose,
    target: Pose,
    start: f64,
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub struct Camera {
    pose: Pose,
    inertia: [f64; 2],
    flight: Option<Flight>,
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
impl Camera {
    pub fn create(lat: f64, lon: f64, dist: f64) -> Camera {
        let mut camera = Self {
            pose: Pose {
                lat: 0.,
                lon: 0.,
                dist: 3.2,
            },
            inertia: [0.; 2],
            flight: None,
        };
        camera.fly(lat, lon, dist, 0., true);
        camera
    }

    pub fn latitude(&self) -> f64 {
        self.pose.lat
    }
    pub fn longitude(&self) -> f64 {
        self.pose.lon
    }
    pub fn distance(&self) -> f64 {
        self.pose.dist
    }

    pub fn cancel(&mut self) {
        self.inertia = [0.; 2];
        self.flight = None;
    }

    pub fn pan(&mut self, lat: f64, lon: f64) {
        if lat.is_finite() && lon.is_finite() {
            self.pose.lat = (self.pose.lat + lat).clamp(-82., 82.);
            self.pose.lon = wrap(self.pose.lon + lon);
        }
    }

    pub fn drag(&mut self, dx: f64, dy: f64) {
        if !dx.is_finite() || !dy.is_finite() {
            return;
        }
        let step = 0.16 * ((self.pose.dist - 1.) * 0.55).max(0.32);
        self.inertia = [dy * step, -dx * step];
        self.pan(self.inertia[0], self.inertia[1]);
    }

    pub fn zoom(&mut self, factor: f64) {
        if !factor.is_nan() {
            self.pose.dist = (self.pose.dist * factor).clamp(1.42, 5.2);
        }
    }

    pub fn wheel(&mut self, delta: f64) {
        self.zoom((delta * 0.0011).exp());
    }

    pub fn fly(&mut self, lat: f64, lon: f64, dist: f64, now: f64, immediate: bool) {
        if ![lat, lon, dist, now].iter().all(|n| n.is_finite()) {
            return;
        }
        let target = Pose {
            lat: lat.clamp(-82., 82.),
            lon: wrap(lon),
            dist: dist.clamp(1.42, 5.2),
        };
        self.cancel();
        if immediate {
            self.pose = target;
        } else {
            self.flight = Some(Flight {
                origin: self.pose,
                target,
                start: now,
            });
        }
    }

    pub fn advance(&mut self, now: f64, orbit: bool) -> bool {
        if !now.is_finite() {
            return false;
        }
        if let Some(Flight {
            origin,
            target,
            start,
        }) = &self.flight
        {
            let t = ((now - start) / 620.).clamp(0., 1.);
            let ease = 1. - (1. - t).powi(3);
            self.pose = Pose {
                lat: origin.lat + (target.lat - origin.lat) * ease,
                lon: wrap(origin.lon + wrap(target.lon - origin.lon) * ease),
                dist: origin.dist + (target.dist - origin.dist) * ease,
            };
            if t >= 1. {
                self.flight = None;
            }
        } else if self.inertia.iter().any(|v| v.abs() > 1e-3) {
            self.pan(self.inertia[0], self.inertia[1]);
            for axis in &mut self.inertia {
                *axis *= 0.91;
                if axis.abs() <= 1e-3 {
                    *axis = 0.;
                }
            }
        } else if orbit {
            self.pan(0., 0.04);
        } else {
            return false;
        }
        true
    }
}
