use super::{geo::dot, Point, Reader, MAX_BYTES};
use std::cmp::Ordering;
use std::collections::BinaryHeap;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

struct Node {
    point: Point,
    landing: bool,
    name: String,
    links: Vec<(usize, usize)>,
}

struct Link {
    start: usize,
    subsea: bool,
    cable: usize,
    km: f64,
    line: Vec<Point>,
}

#[derive(Clone, Copy, PartialEq)]
struct Candidate {
    node: usize,
    km: f64,
}

// All weights are finite, nonnegative distances. Pop the cheapest one first.
impl Eq for Candidate {}
impl Ord for Candidate {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .km
            .total_cmp(&self.km)
            .then_with(|| other.node.cmp(&self.node))
    }
}
impl PartialOrd for Candidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub struct FiberGraph {
    names: Vec<String>,
    nodes: Vec<Node>,
    links: Vec<Link>,
    home: Option<Point>,
    costs: Vec<f64>,
    parent: Vec<Option<(usize, usize)>>,
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
impl FiberGraph {
    pub fn parse(data: &[u8]) -> Option<FiberGraph> {
        let mut reader = Reader(data);
        if data.len() > MAX_BYTES || reader.take(4)? != b"MWFB" || reader.word()? != 1 {
            return None;
        }
        let n = reader.word()?;
        let m = reader.word()?;
        let c = reader.word()?;
        if n == 0 || n > 8192 || m > 32768 || c > 8192 || n * 6 + m * 11 + c > reader.0.len() {
            return None;
        }
        let names = (0..c).map(|_| reader.name()).collect::<Option<Vec<_>>>()?;
        let mut nodes = Vec::with_capacity(n);
        for _ in 0..n {
            let point = reader.point()?;
            let kind = reader.byte()?;
            if kind > 2 {
                return None;
            }
            nodes.push(Node {
                point,
                landing: kind == 0,
                name: reader.name()?,
                links: Vec::new(),
            });
        }
        let mut links = Vec::with_capacity(m);
        for index in 0..m {
            let start = reader.word()?;
            let end = reader.word()?;
            let kind = reader.byte()?;
            let cable = reader.word()?;
            let km = reader.word()? as f64;
            let count = reader.word()?;
            if start == end || kind > 1 || cable >= c || km == 0. || count * 4 > reader.0.len() {
                return None;
            }
            let mut line = vec![nodes.get(start)?.point];
            for _ in 0..count {
                line.push(reader.point()?);
            }
            line.push(nodes.get(end)?.point);
            links.push(Link {
                start,
                subsea: kind == 0,
                cable,
                km,
                line,
            });
            nodes[start].links.push((end, index));
            nodes[end].links.push((start, index));
        }
        reader.0.is_empty().then(|| Self {
            names,
            nodes,
            links,
            home: None,
            costs: vec![f64::INFINITY; n],
            parent: vec![None; n],
        })
    }

    pub fn lines(&self) -> Vec<f64> {
        let mut data = Vec::new();
        for link in &self.links {
            data.extend([u8::from(!link.subsea) as f64, link.line.len() as f64]);
            for point in &link.line {
                point.pack(&mut data);
            }
        }
        data
    }

    // An interleaved GL_LINES buffer of [x,y,z,overland] vertices.
    pub fn vertices(&self) -> Option<Vec<f32>> {
        let mut data = Vec::new();
        for link in &self.links {
            let kind = u8::from(!link.subsea) as f32;
            let mut prev = link.line[0].unit();
            for segment in link.line.windows(2) {
                arc(segment[0], segment[1], 2., |next| {
                    if data.len() >= 8 * 262144 {
                        return None;
                    }
                    for p in [prev, next] {
                        data.extend(p.map(|v| (v * 1.0018) as f32));
                        data.push(kind);
                    }
                    prev = next;
                    Some(())
                })?;
            }
        }
        Some(data)
    }

    // Run one multi-source Dijkstra search for every home change, then reuse
    // the shortest-path tree for all live peers and history frames.
    pub fn set_home(&mut self, lat: f64, lon: f64) -> bool {
        self.home = Point::checked(lat, lon);
        let Some(home) = self.home else { return false };
        self.costs.fill(f64::INFINITY);
        self.parent.fill(None);
        let mut queue = BinaryHeap::new();
        for Candidate { node, km } in self.nearest(home) {
            self.costs[node] = km * 1.35;
            queue.push(Candidate {
                node,
                km: self.costs[node],
            });
        }
        while let Some(Candidate { node, km }) = queue.pop() {
            if km > self.costs[node] {
                continue;
            }
            for &(next, index) in &self.nodes[node].links {
                let link = &self.links[index];
                let cost = km + link.km * if link.subsea { 1. } else { 1.06 };
                if cost < self.costs[next] {
                    self.costs[next] = cost;
                    self.parent[next] = Some((node, index));
                    queue.push(Candidate {
                        node: next,
                        km: cost,
                    });
                }
            }
        }
        true
    }

    pub fn route(&self, lat: f64, lon: f64) -> Option<FiberRoute> {
        let home = self.home?;
        let peer = Point::checked(lat, lon)?;
        let direct = home.km(peer);
        let mut route = FiberRoute::default();
        route.push(home);
        // Avoid implausible detours via distant hubs or the other end of a
        // disconnected network. Local paths also bypass long-haul modeling.
        let end = (direct >= 160.)
            .then(|| {
                self.nearest(peer)
                    .into_iter()
                    .map(|c| (c.node, self.costs[c.node] + c.km * 1.35))
                    .min_by(|a, b| a.1.total_cmp(&b.1))
            })
            .flatten()
            .filter(|&(_, cost)| cost <= 4500_f64.max(direct * 3.2));
        if let Some((end, _)) = end {
            let mut steps = Vec::new();
            let mut start = end;
            while let Some((from, index)) = self.parent[start] {
                steps.push((from, start, index));
                start = from;
            }
            let mut overland = home.km(self.nodes[start].point) + self.nodes[end].point.km(peer);
            let mut seen_landings: Vec<(u64, u64)> = Vec::new();
            if steps.is_empty() {
                route.push(self.nodes[start].point);
            }
            for (from, to, index) in steps.into_iter().rev() {
                let link = &self.links[index];
                if from == link.start {
                    for p in &link.line {
                        route.push(*p);
                    }
                } else {
                    for p in link.line.iter().rev() {
                        route.push(*p);
                    }
                }
                if !link.subsea {
                    overland += link.km;
                    continue;
                }
                route.subsea_km += link.km as u32;
                let cable = &self.names[link.cable];
                if !cable.is_empty() && !route.cables.iter().any(|c| c == cable) {
                    route.cables.push(cable.clone());
                }
                for node in [&self.nodes[from], &self.nodes[to]] {
                    let p = node.point;
                    let key = (p.lat.to_bits(), p.lon.to_bits());
                    if node.landing && !seen_landings.contains(&key) {
                        seen_landings.push(key);
                        if !node.name.is_empty() {
                            route.landings.push(node.name.clone());
                        }
                        route.junctions.extend(p.unit());
                    }
                }
            }
            route.push(peer);
            route.overland_km = overland.round() as u32;
        } else {
            route.points.push(peer);
            route.overland_km = direct.round() as u32;
        }
        route.densify()?;
        Some(route)
    }
}

impl FiberGraph {
    fn nearest(&self, point: Point) -> Vec<Candidate> {
        let pick = |local: bool, limit: usize| {
            let mut top: Vec<Candidate> = Vec::with_capacity(limit + 1);
            for (i, n) in self.nodes.iter().enumerate() {
                if local && (n.point.lat - point.lat).abs() > 20. {
                    continue;
                }
                let km = point.km(n.point);
                if local && km > 1800. {
                    continue;
                }
                let cand = Candidate { node: i, km };
                let pos = top
                    .iter()
                    .position(|other| cand.cmp(other) == Ordering::Greater)
                    .unwrap_or(top.len());
                if pos < limit {
                    top.insert(pos, cand);
                    top.truncate(limit);
                }
            }
            top
        };
        let list = pick(true, 6);
        if list.is_empty() {
            pick(false, 3)
        } else {
            list
        }
    }
}

// Spherical interpolation shared by the GL overlay and per-peer routes.
fn arc(
    from: Point,
    to: Point,
    step_degrees: f64,
    mut push: impl FnMut([f64; 3]) -> Option<()>,
) -> Option<()> {
    let a = from.unit();
    let b = to.unit();
    let angle = (a[0] * b[0] + a[1] * b[1] + a[2] * b[2])
        .clamp(-1., 1.)
        .acos();
    let count = (angle / step_degrees.to_radians()).ceil() as usize;
    let den = angle.sin();
    for i in 1..count {
        let t = i as f64 / count as f64;
        if den.abs() < 1e-12 {
            // Antipodes have no unique great circle. Use the local east vector
            // as an orthogonal tangent, including at either pole.
            let lon = from.lon.to_radians();
            let east = [-lon.sin(), 0., -lon.cos()];
            let (s, c) = (t * angle).sin_cos();
            push(std::array::from_fn(|j| a[j] * c + east[j] * s))?;
        } else {
            let u = ((1. - t) * angle).sin() / den;
            let v = (t * angle).sin() / den;
            push(std::array::from_fn(|j| a[j] * u + b[j] * v))?;
        }
    }
    push(b)
}

#[derive(Default)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub struct FiberRoute {
    points: Vec<Point>,
    xyz: Vec<f64>,
    lengths: Vec<f32>,
    pub total_length: f64,
    pub subsea_km: u32,
    pub overland_km: u32,
    cables: Vec<String>,
    landings: Vec<String>,
    junctions: Vec<f64>,
}

impl FiberRoute {
    fn push(&mut self, p: Point) {
        if self
            .points
            .last()
            .is_none_or(|last| (p.lat - last.lat).abs() > 1e-4 || (p.lon - last.lon).abs() > 1e-4)
        {
            self.points.push(p);
        }
    }

    fn densify(&mut self) -> Option<()> {
        let mut push = |unit: [f64; 3]| {
            let p = unit.map(|v| v * 1.0045);
            if let Some(last) = self.xyz.rchunks_exact(3).next() {
                // `hypot` guards against overflow, which a unit globe cannot reach.
                let step = [p[0] - last[0], p[1] - last[1], p[2] - last[2]];
                let d = dot(step, step).sqrt();
                if d < 1e-5 {
                    return Some(());
                }
                self.total_length += d;
            }
            if self.lengths.len() >= 65536 {
                return None;
            }
            self.xyz.extend(p);
            self.lengths.push(self.total_length as f32);
            Some(())
        };
        push(self.points.first()?.unit())?;
        for pair in self.points.windows(2) {
            arc(pair[0], pair[1], 1.5, &mut push)?;
        }
        Some(())
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
impl FiberRoute {
    pub fn coordinates(&self) -> Vec<f64> {
        self.points.iter().flat_map(|p| [p.lat, p.lon]).collect()
    }
    pub fn take_vertices(&mut self) -> Vec<f64> {
        std::mem::take(&mut self.xyz)
    }
    pub fn take_lengths(&mut self) -> Vec<f32> {
        std::mem::take(&mut self.lengths)
    }
    pub fn take_junctions(&mut self) -> Vec<f64> {
        std::mem::take(&mut self.junctions)
    }
    pub fn cables(&self) -> String {
        self.cables.join("\0")
    }
    pub fn landings(&self) -> String {
        self.landings.join("\0")
    }
}
