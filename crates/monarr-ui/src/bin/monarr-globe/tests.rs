use super::{camera::Camera, map_lines, network::FiberGraph, unproject, MAX_BYTES};

const LAND: &[u8] = include_bytes!("../../../../monarr-web/src/ui/world_land.bin");
const BORDERS: &[u8] = include_bytes!("../../../../monarr-web/src/ui/world_borders.bin");
const FIBER: &[u8] = include_bytes!("../../../../monarr-web/src/ui/world_fiber.bin");

fn near(a: f64, b: f64) {
    assert!((a - b).abs() < 1e-8, "{a} != {b}");
}

#[test]
fn atlas_projection_round_trips_and_rejects_outside_clicks() {
    let graph = FiberGraph::parse(FIBER).unwrap();
    for (data, expected) in [
        (map_lines(LAND, false).unwrap(), 128),
        (map_lines(BORDERS, true).unwrap(), 442),
        (graph.lines(), 2162),
    ] {
        let mut records = data.as_slice();
        let mut count = 0;
        while !records.is_empty() {
            let (line, rest) = records[2..].split_at(4 * records[1] as usize);
            for point in line.as_chunks::<4>().0 {
                if point[0].abs() >= 89.99 || point[1].abs() >= 179.99 {
                    continue;
                }
                let ll = unproject(point[2], point[3]).unwrap();
                near(ll[0], point[0]);
                near(ll[1], point[1]);
            }
            count += 1;
            records = rest;
        }
        assert_eq!(count, expected);
    }
    assert!(unproject(f64::NAN, 0.).is_none());
    assert!(unproject(1.5, 0.).is_none());
    assert!(unproject(0., 1.).is_none());
    let vertices = graph.vertices().unwrap();
    // Native and WASM acos can round an exact 2° multiple differently.
    // Every segment must stay on the sphere and respect the angular limit.
    assert_eq!(vertices.len() % 8, 0);
    assert!(vertices.len() >= 2162 * 8);
    for segment in vertices.as_chunks::<8>().0 {
        let (a, b) = segment.split_at(4);
        assert_eq!(a[3], b[3]);
        for p in [a, b] {
            let radius = p[0].hypot(p[1]).hypot(p[2]);
            assert!((radius - 1.0018).abs() < 1e-6);
        }
        let chord = (a[0] - b[0]).hypot(a[1] - b[1]).hypot(a[2] - b[2]);
        assert!(chord <= 2. * 1.0018 * 1_f32.to_radians().sin() + 1e-6);
    }
}

#[test]
fn malformed_assets_never_return_partial_layers() {
    for (asset, borders) in [(LAND, false), (BORDERS, true)] {
        assert!(map_lines(&asset[..asset.len() - 1], borders).is_none());
        assert!(map_lines(asset, !borders).is_none());
        let mut bad = asset.to_vec();
        bad[8..10].copy_from_slice(&18001_i16.to_le_bytes());
        assert!(map_lines(&bad, borders).is_none());
    }
    let mut invalid = FIBER.to_vec();
    invalid[4] = 9;
    assert!(FiberGraph::parse(&invalid).is_none());
    invalid[4] = 1;
    invalid[13] = 0xff;
    assert!(FiberGraph::parse(&invalid).is_none());
    assert!(FiberGraph::parse(&FIBER[..FIBER.len() - 1]).is_none());
    let mut trailing = FIBER.to_vec();
    trailing.push(0);
    assert!(FiberGraph::parse(&trailing).is_none());
    trailing.resize(MAX_BYTES + 1, 0);
    assert!(FiberGraph::parse(&trailing).is_none());
    let mut bad_edge = b"MWFB\x01\0\x01\0\x01\0\x01\0".to_vec();
    bad_edge.extend([0; 7]); // One anonymous cable and a single node at (0, 0).
    bad_edge.extend([0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0]); // Destination 1 does not exist.
    assert!(FiberGraph::parse(&bad_edge).is_none());
}

#[test]
fn real_fiber_route_matches_reference_and_rebuilds_on_home_change() {
    let mut graph = FiberGraph::parse(FIBER).unwrap();
    assert!(graph.route(51.5, -0.12).is_none());
    assert!(graph.set_home(40.71, -74.01));
    let mut path = graph.route(51.5, -0.12).unwrap();
    assert_eq!((path.subsea_km, path.overland_km), (5405, 422));
    assert_eq!(path.cables(), "North Atlantic Express B (NY-UK)\0North Atlantic Express A (US-IE)\0Trans-Atlantic Direct (NJ-UK-NL)");
    assert_eq!(path.landings(), "Long Island, NY\0Bude, GB");
    assert_eq!(path.take_junctions().len(), 6);
    assert_eq!(path.coordinates().len(), 36);
    assert_eq!(path.take_vertices().len(), 48 * 3);
    let distances = path.take_lengths();
    assert!(distances.windows(2).all(|d| d[1] > d[0]));
    assert_eq!(distances.last(), Some(&(path.total_length as f32)));
    assert!(graph.set_home(51.5, -0.12));
    let mut local = graph.route(51.5, -0.12).unwrap();
    assert_eq!(local.total_length, 0.);
    assert_eq!(local.take_vertices().len(), 3);
    assert_eq!(local.cables(), "");
    assert!(!graph.set_home(91., 0.));
    assert!(graph.route(51.5, -0.12).is_none());
}

#[test]
fn camera_uses_shortest_flight_and_settles_after_drag() {
    let mut cam = Camera::create(20., 179., 3.2);
    cam.fly(30., -179., 2.4, 0., false);
    assert!(cam.advance(310., false));
    near(cam.longitude(), -179.25);
    near(cam.latitude(), 28.75);
    assert!(cam.advance(620., false));
    assert!(!cam.advance(625., false));
    cam.drag(100., 20.);
    assert!(cam.advance(640., false));
    for t in 1..150 {
        cam.advance(640. + t as f64 * 16., false);
    }
    assert!(!cam.advance(3200., false));
    cam.pan(100., 0.);
    near(cam.latitude(), 82.);
    cam.wheel(1e7);
    near(cam.distance(), 5.2);
    cam.zoom(0.01);
    near(cam.distance(), 1.42);
    cam.fly(-90., 180., 2.4, 0., true);
    near(cam.latitude(), -82.);
    near(cam.longitude(), -180.);
    assert!(cam.advance(0., true));
    near(cam.longitude(), -179.96);
}

#[test]
fn cycle_matches_the_standard_remainder() {
    use super::geo::cycle;
    for lon in -1440..=1440 {
        // Quarter degrees reach every wrap boundary exactly.
        let lon = f64::from(lon) / 4. + 180.;
        assert_eq!(cycle(lon, 360.), lon.rem_euclid(360.), "{lon}");
    }
    for ms in [-86_400_001.0, -1.0, 0.0, 1.7e12, 1_797_970_843_123.0] {
        near(cycle(ms / 1000., 86_400.), (ms / 1000.).rem_euclid(86_400.));
        let days = ms / 86_400_000.;
        near(cycle(days, 365.2422), days.rem_euclid(365.2422));
    }
}

#[test]
fn geo_tables_math_and_satellites_match_globe_contracts() {
    use super::geo::{
        arc_height, equal_earth, geo_tables, is_starlink_network, log_score,
        pick_overhead_satellite, slerp_arc_point, starlink_satellites, subsolar_dir, ws_backoff_ms,
    };

    let tables = geo_tables();
    let mut tbl = tables.split('\x1e');
    assert_eq!(tbl.next().unwrap().lines().count(), 6);
    assert_eq!(tbl.next().unwrap().lines().count(), 173);
    assert_eq!(tbl.next().unwrap().lines().count(), 7);
    let mut cities = std::collections::BTreeMap::new();
    for row in tbl.next().unwrap().lines() {
        let mut fields = row.split('\t');
        let name = fields.next().unwrap();
        let lat = fields.next().unwrap().parse::<f64>().unwrap();
        let lon = fields.next().unwrap().parse::<f64>().unwrap();
        assert!(fields.next().is_none() && !name.trim().is_empty());
        assert!((-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon));
        assert!(
            cities.insert(name, (lat, lon)).is_none(),
            "duplicate {name}"
        );
    }
    assert_eq!(cities.len(), 115);
    assert_eq!(cities["Medellín, CO"], (6.24, -75.58));
    assert_eq!(cities["Bogotá, CO"], (4.71, -74.07));
    assert_eq!(cities["Tokyo, JP"], (35.68, 139.77));
    assert_eq!(cities["Auckland, NZ"], (-36.85, 174.76));

    assert!(is_starlink_network("SpaceX Starlink AS14593"));
    assert!(!is_starlink_network("Comcast Cable"));

    let eq = equal_earth(40.71, -74.01);
    assert_eq!(eq.len(), 2);
    let sun = subsolar_dir(1_700_000_000_000.0);
    assert_eq!(sun.len(), 3);
    assert!((sun[0] * sun[0] + sun[1] * sun[1] + sun[2] * sun[2] - 1.0).abs() < 1e-6);

    let h = arc_height(1.0, 0.0, 0.0, 0.0, 1.0, 0.0);
    assert!((0.035..=0.36).contains(&h));
    let arc = slerp_arc_point([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], 0.5, h, 0.01);
    assert_eq!(arc.len(), 3);

    let sats = starlink_satellites(1234.5);
    assert_eq!(sats.len(), 36 * 8);
    let picked = pick_overhead_satellite(1234.5, sats[0], sats[1], sats[2]);
    assert_eq!(picked[0], 0.0);
    let zenith = pick_overhead_satellite(1234.5, -sats[0], -sats[1], -sats[2]);
    let _ = zenith[1];

    assert_eq!(log_score(0.0), 0.14);
    assert!(log_score(10_000_000.0) >= 0.16);
    assert_eq!(ws_backoff_ms(0, 0.0), 750);
    assert_eq!(ws_backoff_ms(99, 1.0), 37500);
}
