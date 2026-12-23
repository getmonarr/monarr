use super::Point;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

const ORBIT_R: f64 = 1.105;
const STARLINK_INCLINATION_RAD: f64 = 53.2_f64.to_radians();

const HOME_PRESETS_TSV: &str = r#"New York, US	40.71	-74.01
London, GB	51.51	-0.13
Amsterdam, NL	52.37	4.90
Frankfurt, DE	50.11	8.68
Tokyo, JP	35.68	139.77
Singapore, SG	1.35	103.82
Sydney, AU	-33.87	151.21"#;

const GEO_CONTINENTS_TSV: &str = r#"NORTH AMERICA	46.0	-101.0
SOUTH AMERICA	-15.0	-59.0
EUROPE	51.0	15.0
AFRICA	7.0	21.0
ASIA	44.0	92.0
OCEANIA	-25.0	136.0"#;

const GEO_COUNTRIES_TSV: &str = r#"Argentina	AR	-33.5	-64.17	1
Australia	AU	-24.13	134.05	1
Brazil	BR	-12.1	-49.56	1
Canada	CA	60.32	-101.91	1
Chile	CL	-38.15	-72.32	1
China	CN	32.5	106.34	1
Colombia	CO	3.37	-73.17	1
Egypt	EG	26.19	29.45	1
Ethiopia	ET	8.03	39.09	1
Finland	FI	63.25	27.28	1
France	FR	46.7	2.55	1
Germany	DE	50.96	9.68	1
India	IN	22.69	79.36	1
Indonesia	ID	-0.95	101.89	1
Italy	IT	44.73	11.08	1
Japan	JP	36.14	138.44	1
Kenya	KE	0.55	37.91	1
Mexico	MX	23.92	-102.29	1
Netherlands	NL	52.42	5.61	1
New Zealand	NZ	-39.76	172.79	1
Nigeria	NG	9.44	7.5	1
Norway	NO	61.36	9.68	1
Peru	PE	-12.98	-72.9	1
Poland	PL	51.99	19.49	1
Russia	RU	58.25	44.69	1
Saudi Arabia	SA	23.81	44.7	1
South Africa	ZA	-29.71	23.67	1
South Korea	KR	36.38	128.13	1
Spain	ES	40.09	-3.46	1
Sweden	SE	65.86	19.02	1
Thailand	TH	15.46	101.07	1
Turkey	TR	39.35	34.51	1
Ukraine	UA	49.72	32.14	1
United Kingdom	GB	54.4	-2.12	1
United States	US	39.54	-97.48	1
Vietnam	VN	21.72	105.39	1
Afghanistan	AF	34.16	66.5	2
Algeria	DZ	27.4	2.81	2
Angola	AO	-12.18	17.98	2
Austria	AT	47.52	14.13	2
Bahamas	BS	26.4	-77.15	2
Bangladesh	BD	24.21	89.68	2
Belarus	BY	53.82	28.42	2
Belgium	BE	50.79	4.8	2
Bolivia	BO	-16.67	-64.59	2
Botswana	BW	-22.1	24.18	2
Bulgaria	BG	42.51	25.16	2
Burkina Faso	BF	12.67	-1.36	2
Cambodia	KH	12.65	104.5	2
Cameroon	CM	4.59	12.47	2
Central African Rep.	CF	6.99	20.91	2
Chad	TD	15.14	18.65	2
Congo	CG	0.14	15.9	2
Cuba	CU	21.33	-77.98	2
DR Congo	CD	-1.86	23.46	2
Denmark	DK	55.97	9.02	2
Ecuador	EC	-1.26	-78.19	2
Eq. Guinea	GQ	2.33	8.99	2
Eritrea	ER	15.79	38.29	2
Gabon	GA	-0.44	11.84	2
Ghana	GH	7.72	-1.04	2
Greece	GR	39.49	21.73	2
Greenland	GL	74.32	-39.34	2
Guatemala	GT	14.98	-90.5	2
Guinea	GN	10.62	-10.02	2
Guyana	GY	5.12	-58.94	2
Iceland	IS	64.78	-18.67	2
Iran	IR	32.17	54.93	2
Iraq	IQ	33.09	43.26	2
Ireland	IE	53.08	-7.8	2
Israel	IL	30.91	34.85	2
Ivory Coast	CI	7.49	-5.57	2
Jamaica	JM	18.14	-77.32	2
Jordan	JO	30.81	36.38	2
Kazakhstan	KZ	49.05	68.69	2
Kyrgyzstan	KG	41.67	74.53	2
Laos	LA	19.43	102.53	2
Liberia	LR	6.45	-9.46	2
Libya	LY	26.64	18.01	2
Madagascar	MG	-18.63	46.7	2
Malaysia	MY	2.53	113.84	2
Mali	ML	18.69	-2.04	2
Mauritania	MR	19.59	-9.74	2
Mongolia	MN	46.0	104.15	2
Morocco	MA	31.65	-7.19	2
Mozambique	MZ	-13.94	37.84	2
Myanmar	MM	21.57	95.8	2
Namibia	NA	-20.58	17.11	2
Nepal	NP	28.3	83.64	2
New Caledonia	NC	-21.06	165.08	2
Niger	NE	17.45	9.5	2
North Korea	KP	39.89	126.44	2
Oman	OM	22.12	57.34	2
Pakistan	PK	29.33	68.55	2
Panama	PA	8.72	-80.35	2
Papua New Guinea	PG	-5.7	143.91	2
Paraguay	PY	-21.67	-60.15	2
Philippines	PH	11.2	122.47	2
Portugal	PT	39.61	-8.27	2
Romania	RO	45.73	24.97	2
Rwanda	RW	-1.9	30.1	2
Senegal	SN	15.14	-14.78	2
Sierra Leone	SL	8.62	-11.76	2
Solomon Is.	SB	-8.03	159.17	2
South Sudan	SS	7.23	30.39	2
Sri Lanka	LK	7.58	80.7	2
Sudan	SD	16.33	29.26	2
Suriname	SR	4.14	-55.91	2
Switzerland	CH	46.72	7.46	2
Syria	SY	35.01	38.28	2
Taiwan	TW	23.65	120.87	2
Tajikistan	TJ	38.2	72.59	2
Tanzania	TZ	-6.05	34.96	2
Tunisia	TN	33.69	9.01	2
Turkmenistan	TM	39.86	58.68	2
Uganda	UG	1.97	32.95	2
United Arab Emirates	AE	23.47	54.55	2
Uruguay	UY	-32.96	-55.97	2
Uzbekistan	UZ	41.69	64.01	2
Vanuatu	VU	-15.37	166.91	2
Venezuela	VE	7.18	-64.6	2
Yemen	YE	15.33	45.87	2
Zambia	ZM	-14.66	26.4	2
Zimbabwe	ZW	-18.91	29.93	2
eSwatini	SZ	-26.53	31.47	2
Albania	AL	40.65	20.11	3
Armenia	AM	40.46	44.8	3
Azerbaijan	AZ	40.4	47.21	3
Belize	BZ	17.2	-88.71	3
Benin	BJ	10.32	2.35	3
Bhutan	BT	27.54	90.04	3
Bosnia & Herz.	BA	44.09	18.07	3
Brunei	BN	4.45	114.55	3
Burundi	BI	-3.33	29.92	3
Costa Rica	CR	10.07	-84.08	3
Croatia	HR	45.81	16.37	3
Cyprus	CY	34.91	33.08	3
Czechia	CZ	49.88	15.38	3
Djibouti	DJ	11.98	42.5	3
Dominican Rep.	DO	19.1	-70.65	3
El Salvador	SV	13.69	-88.89	3
Estonia	EE	58.72	25.87	3
Falkland Is.	FK	-51.61	-58.74	3
Fiji	FJ	-17.83	177.98	3
Gambia	GM	13.64	-15.0	3
Georgia	GE	41.87	43.74	3
Guinea-Bissau	GW	12.16	-14.52	3
Haiti	HT	19.26	-72.22	3
Honduras	HN	14.79	-86.89	3
Hungary	HU	47.09	19.45	3
Kosovo	XK	42.59	20.86	3
Kuwait	KW	29.41	47.31	3
Latvia	LV	57.07	25.46	3
Lebanon	LB	34.13	35.99	3
Lesotho	LS	-29.48	28.25	3
Lithuania	LT	55.1	24.09	3
Luxembourg	LU	49.73	6.08	3
Malawi	MW	-13.39	33.61	3
Moldova	MD	47.43	28.49	3
Montenegro	ME	42.8	19.14	3
Nicaragua	NI	12.67	-85.07	3
North Macedonia	MK	41.56	21.56	3
Palestine	PS	32.05	35.29	3
Puerto Rico	PR	18.23	-66.48	3
Qatar	QA	25.24	51.14	3
Serbia	RS	44.19	20.79	3
Slovakia	SK	48.73	19.05	3
Slovenia	SI	46.06	14.92	3
Somalia	SO	3.57	45.19	3
Timor-Leste	TL	-8.8	125.85	3
Togo	TG	8.81	1.06	3
Trinidad and Tobago	TT	11.0	-60.92	3
W. Sahara	EH	23.97	-12.63	3"#;

const OFFLINE_CITIES_TSV: &str = r#"New York, NY, US	40.71	-74.01
Los Angeles, CA, US	34.05	-118.24
Chicago, IL, US	41.88	-87.63
Houston, TX, US	29.76	-95.37
Phoenix, AZ, US	33.45	-112.07
Philadelphia, PA, US	39.95	-75.17
San Antonio, TX, US	29.42	-98.49
San Diego, CA, US	32.72	-117.16
Dallas, TX, US	32.78	-96.80
Austin, TX, US	30.27	-97.74
San Jose, CA, US	37.34	-121.89
San Francisco, CA, US	37.77	-122.42
Seattle, WA, US	47.61	-122.33
Denver, CO, US	39.74	-104.99
Washington, DC, US	38.91	-77.04
Boston, MA, US	42.36	-71.06
Atlanta, GA, US	33.75	-84.39
Miami, FL, US	25.76	-80.19
Orlando, FL, US	28.54	-81.38
Tampa, FL, US	27.95	-82.46
Charlotte, NC, US	35.23	-80.84
Raleigh, NC, US	35.78	-78.64
Nashville, TN, US	36.16	-86.78
Detroit, MI, US	42.33	-83.05
Minneapolis, MN, US	44.98	-93.27
Portland, OR, US	45.52	-122.68
Las Vegas, NV, US	36.17	-115.14
Salt Lake City, UT, US	40.76	-111.89
Kansas City, MO, US	39.10	-94.58
St. Louis, MO, US	38.63	-90.20
Pittsburgh, PA, US	40.44	-80.00
Columbus, OH, US	39.96	-83.00
Cleveland, OH, US	41.50	-81.69
Indianapolis, IN, US	39.77	-86.16
New Orleans, LA, US	29.95	-90.07
Honolulu, HI, US	21.31	-157.86
Anchorage, AK, US	61.22	-149.90
Toronto, ON, CA	43.65	-79.38
Montreal, QC, CA	45.50	-73.57
Vancouver, BC, CA	49.28	-123.12
Calgary, AB, CA	51.04	-114.07
Ottawa, ON, CA	45.42	-75.70
Edmonton, AB, CA	53.55	-113.49
Mexico City, MX	19.43	-99.13
Guadalajara, MX	20.66	-103.35
Monterrey, MX	25.69	-100.32
Sao Paulo, BR	-23.55	-46.63
Rio de Janeiro, BR	-22.91	-43.17
Buenos Aires, AR	-34.60	-58.38
Santiago, CL	-33.45	-70.67
Bogotá, CO	4.71	-74.07
Medellín, CO	6.24	-75.58
Lima, PE	-12.05	-77.04
London, GB	51.51	-0.13
Manchester, GB	53.48	-2.24
Edinburgh, GB	55.95	-3.19
Dublin, IE	53.35	-6.26
Amsterdam, NL	52.37	4.90
Rotterdam, NL	51.92	4.48
Brussels, BE	50.85	4.35
Paris, FR	48.86	2.35
Lyon, FR	45.76	4.84
Marseille, FR	43.30	5.37
Frankfurt, DE	50.11	8.68
Berlin, DE	52.52	13.40
Munich, DE	48.14	11.58
Hamburg, DE	53.55	9.99
Zurich, CH	47.37	8.54
Geneva, CH	46.20	6.14
Vienna, AT	48.21	16.37
Madrid, ES	40.42	-3.70
Barcelona, ES	41.39	2.17
Lisbon, PT	38.72	-9.14
Rome, IT	41.90	12.50
Milan, IT	45.46	9.19
Stockholm, SE	59.33	18.07
Oslo, NO	59.91	10.75
Copenhagen, DK	55.68	12.57
Helsinki, FI	60.17	24.94
Warsaw, PL	52.23	21.01
Prague, CZ	50.08	14.44
Bucharest, RO	44.43	26.10
Athens, GR	37.98	23.73
Istanbul, TR	41.01	28.98
Kyiv, UA	50.45	30.52
Moscow, RU	55.76	37.62
Cairo, EG	30.04	31.24
Johannesburg, ZA	-26.20	28.05
Cape Town, ZA	-33.92	18.42
Lagos, NG	6.52	3.38
Nairobi, KE	-1.29	36.82
Dubai, AE	25.20	55.27
Tel Aviv, IL	32.09	34.78
Riyadh, SA	24.71	46.68
Mumbai, IN	19.08	72.88
New Delhi, IN	28.61	77.21
Bengaluru, IN	12.97	77.59
Singapore, SG	1.35	103.82
Bangkok, TH	13.76	100.50
Jakarta, ID	-6.21	106.85
Manila, PH	14.60	120.98
Kuala Lumpur, MY	3.14	101.69
Ho Chi Minh City, VN	10.82	106.63
Hong Kong, HK	22.32	114.17
Taipei, TW	25.03	121.57
Shanghai, CN	31.23	121.47
Beijing, CN	39.90	116.41
Seoul, KR	37.57	126.98
Tokyo, JP	35.68	139.77
Osaka, JP	34.69	135.50
Sydney, AU	-33.87	151.21
Melbourne, AU	-37.81	144.96
Brisbane, AU	-27.47	153.03
Perth, AU	-31.95	115.86
Auckland, NZ	-36.85	174.76"#;

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn norm(v: [f64; 3]) -> [f64; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len == 0.0 {
        [0.0, 0.0, 1.0]
    } else {
        [v[0] / len, v[1] / len, v[2] / len]
    }
}

pub(super) fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// `rem_euclid` for a positive period, using a native rounding instruction.
/// The standard library's remainder adds over 1 KB to the compressed globe.
pub(super) fn cycle(value: f64, period: f64) -> f64 {
    value - period * (value / period).floor()
}

fn unit_to_lat_lon(u: [f64; 3]) -> (f64, f64) {
    let r = (u[0] * u[0] + u[1] * u[1] + u[2] * u[2]).sqrt().max(1.0);
    let lat = (u[1] / r).clamp(-1.0, 1.0).asin().to_degrees();
    let lon = (-u[2]).atan2(u[0]).to_degrees();
    (lat, lon)
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub fn geo_tables() -> String {
    let cap = GEO_CONTINENTS_TSV.len()
        + GEO_COUNTRIES_TSV.len()
        + HOME_PRESETS_TSV.len()
        + OFFLINE_CITIES_TSV.len()
        + 3;
    let mut out = String::with_capacity(cap);
    out.push_str(GEO_CONTINENTS_TSV);
    out.push('\x1e');
    out.push_str(GEO_COUNTRIES_TSV);
    out.push('\x1e');
    out.push_str(HOME_PRESETS_TSV);
    out.push('\x1e');
    out.push_str(OFFLINE_CITIES_TSV);
    out
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
#[allow(clippy::too_many_arguments)]
pub fn geo_step(
    op: u8,
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    e: f64,
    f: f64,
    g: f64,
    h: f64,
    k: f64,
) -> Vec<f64> {
    match op {
        0 => equal_earth(a, b),
        1 => subsolar_dir(a),
        2 => vec![arc_height(a, b, c, d, e, f)],
        3 => slerp_arc_point([a, b, c], [d, e, f], g, h, k),
        4 => starlink_satellites(a),
        5 => pick_overhead_satellite(a, b, c, d),
        6 => vec![log_score(a)],
        _ => vec![ws_backoff_ms(a as u32, b) as f64],
    }
}

pub fn equal_earth(lat_deg: f64, lon_deg: f64) -> Vec<f64> {
    let p = Point {
        lat: lat_deg.clamp(-90.0, 90.0),
        lon: cycle(lon_deg + 180.0, 360.0) - 180.0,
    };
    let mut packed = Vec::with_capacity(4);
    p.pack(&mut packed);
    vec![packed[2], packed[3]]
}

pub fn subsolar_dir(epoch_ms: f64) -> Vec<f64> {
    let ms = if epoch_ms.is_finite() { epoch_ms } else { 0.0 };
    let sec_of_day = cycle(ms / 1000.0, 86_400.0);
    let doy = cycle(ms / 86_400_000.0, 365.2422);
    let decl = -23.44 * (((360.0 / 365.2422) * (doy + 10.0)).to_radians()).cos();
    let utc_hrs = sec_of_day / 3600.0;
    let sub_lon = (12.0 - utc_hrs) * 15.0;
    Point {
        lat: decl,
        lon: cycle(sub_lon + 180.0, 360.0) - 180.0,
    }
    .unit()
    .to_vec()
}

pub fn arc_height(u0x: f64, u0y: f64, u0z: f64, u1x: f64, u1y: f64, u1z: f64) -> f64 {
    let theta = dot([u0x, u0y, u0z], [u1x, u1y, u1z])
        .clamp(-1.0, 1.0)
        .acos();
    let t = theta / std::f64::consts::PI;
    let r = t.sqrt();
    (0.035 + 0.30 * (r * r.sqrt() * (0.94 + 0.06 * t))).clamp(0.035, 0.36)
}

pub fn slerp_arc_point(
    u0: [f64; 3],
    u1: [f64; 3],
    t: f64,
    alt_scale: f64,
    binormal_offset: f64,
) -> Vec<f64> {
    let d = dot(u0, u1).clamp(-1.0, 1.0);
    let dir = if d > 0.99995 {
        norm([
            u0[0] + (u1[0] - u0[0]) * t,
            u0[1] + (u1[1] - u0[1]) * t,
            u0[2] + (u1[2] - u0[2]) * t,
        ])
    } else if d < -0.9995 {
        let up = if u0[1].abs() < 0.9 {
            [0.0, 1.0, 0.0]
        } else {
            [1.0, 0.0, 0.0]
        };
        let ortho = norm(cross(u0, up));
        let ang = std::f64::consts::PI * t;
        [
            u0[0] * ang.cos() + ortho[0] * ang.sin(),
            u0[1] * ang.cos() + ortho[1] * ang.sin(),
            u0[2] * ang.cos() + ortho[2] * ang.sin(),
        ]
    } else {
        let theta = d.acos();
        let s = theta.sin();
        let w0 = ((1.0 - t) * theta).sin() / s;
        let w1 = (t * theta).sin() / s;
        [
            u0[0] * w0 + u1[0] * w1,
            u0[1] * w0 + u1[1] * w1,
            u0[2] * w0 + u1[2] * w1,
        ]
    };
    let lift = (std::f64::consts::PI * t).sin();
    let r = 1.005 + alt_scale * lift;
    let mut px = dir[0] * r;
    let mut py = dir[1] * r;
    let mut pz = dir[2] * r;
    if binormal_offset != 0.0 {
        let b = cross(u0, u1);
        let bl = (b[0] * b[0] + b[1] * b[1] + b[2] * b[2]).sqrt();
        if bl > 1e-4 {
            let off = binormal_offset * lift;
            px += (b[0] / bl) * off;
            py += (b[1] / bl) * off;
            pz += (b[2] / bl) * off;
        }
    }
    vec![px, py, pz]
}

fn contains_word_ascii_ci(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return false;
    }
    for i in 0..=h.len() - n.len() {
        let before_ok = i == 0 || (!h[i - 1].is_ascii_alphanumeric() && h[i - 1] != b'_');
        let after_idx = i + n.len();
        let after_ok =
            after_idx == h.len() || (!h[after_idx].is_ascii_alphanumeric() && h[after_idx] != b'_');
        if before_ok && after_ok && h[i..after_idx].eq_ignore_ascii_case(n) {
            return true;
        }
    }
    false
}

pub fn is_starlink_network(label: &str) -> bool {
    contains_word_ascii_ci(label, "as14593")
        || contains_word_ascii_ci(label, "starlink")
        || contains_word_ascii_ci(label, "spacex")
}

fn starlink_pos(plane: usize, slot: usize, sin_i: f64, cos_i: f64, phase_spin: f64) -> [f64; 3] {
    let raan = (plane as f64) * std::f64::consts::PI / 3.0;
    let (sin_o, cos_o) = raan.sin_cos();
    let u = (slot as f64) * 2.0 * std::f64::consts::PI / 6.0
        + (plane as f64) * (std::f64::consts::PI / 6.0)
        + phase_spin;
    let (su, x0) = u.sin_cos();
    let y0 = su * sin_i;
    let z0 = su * cos_i;
    [x0 * cos_o - z0 * sin_o, y0, x0 * sin_o + z0 * cos_o]
}

/// Packs 36 satellites, 8 f64 each: [ux, uy, uz, vx, vy, vz, lat, lon].
pub fn starlink_satellites(now_sec: f64) -> Vec<f64> {
    let mut out = Vec::with_capacity(36 * 8);
    let (sin_i, cos_i) = STARLINK_INCLINATION_RAD.sin_cos();
    let phase_spin = if now_sec.is_finite() {
        now_sec * 0.022
    } else {
        0.0
    };
    for p in 0..6 {
        for s in 0..6 {
            let [ux, uy, uz] = starlink_pos(p, s, sin_i, cos_i, phase_spin);
            let (lat, lon) = unit_to_lat_lon([ux, uy, uz]);
            out.extend([
                ux,
                uy,
                uz,
                ux * ORBIT_R,
                uy * ORBIT_R,
                uz * ORBIT_R,
                lat,
                lon,
            ]);
        }
    }
    out
}

/// Picks index of overhead satellite (> 0.90 dot) or returns -1 and zenith coordinates.
/// Result: [sat_index_or_-1, ux, uy, uz, vx, vy, vz, lat, lon].
pub fn pick_overhead_satellite(now_sec: f64, tx: f64, ty: f64, tz: f64) -> Vec<f64> {
    let (sin_i, cos_i) = STARLINK_INCLINATION_RAD.sin_cos();
    let phase_spin = if now_sec.is_finite() {
        now_sec * 0.022
    } else {
        0.0
    };
    let mut best_idx = -1_i32;
    let mut best_dot = -1.0_f64;
    let mut best_u = [0.0; 3];
    for p in 0..6 {
        for s in 0..6 {
            let u = starlink_pos(p, s, sin_i, cos_i, phase_spin);
            let d = u[0] * tx + u[1] * ty + u[2] * tz;
            if d > best_dot {
                best_dot = d;
                best_idx = (p * 6 + s) as i32;
                best_u = u;
            }
        }
    }
    if best_idx >= 0 && best_dot > 0.90 {
        let (lat, lon) = unit_to_lat_lon(best_u);
        return vec![
            best_idx as f64,
            best_u[0],
            best_u[1],
            best_u[2],
            best_u[0] * ORBIT_R,
            best_u[1] * ORBIT_R,
            best_u[2] * ORBIT_R,
            lat,
            lon,
        ];
    }
    let u = norm([tx, ty, tz]);
    let (lat, lon) = unit_to_lat_lon(u);
    vec![
        -1.0,
        u[0],
        u[1],
        u[2],
        u[0] * ORBIT_R,
        u[1] * ORBIT_R,
        u[2] * ORBIT_R,
        lat,
        lon,
    ]
}

pub fn log_score(rate_bps: f64) -> f64 {
    if !rate_bps.is_finite() || rate_bps <= 0.0 {
        return 0.14;
    }
    let x = 1.0 + rate_bps / 1024.0;
    let exp = ((x.to_bits() >> 52) as i64 - 1023) as f64;
    let mant = f64::from_bits((x.to_bits() & 0x000F_FFFF_FFFF_FFFF) | 0x3FF0_0000_0000_0000) - 1.0;
    let log2 = exp + mant * (std::f64::consts::LOG2_E - 0.442695 * mant);
    (log2 / 16.60964).clamp(0.16, 1.0)
}

pub fn ws_backoff_ms(attempt: u32, jitter_01: f64) -> u32 {
    const SCHED: [f64; 6] = [1000.0, 2000.0, 4000.0, 8000.0, 16000.0, 30000.0];
    let base = SCHED[(attempt as usize).min(SCHED.len() - 1)];
    let j = if jitter_01.is_finite() {
        jitter_01.clamp(0.0, 1.0)
    } else {
        0.5
    };
    (base * (0.75 + j * 0.5)).round() as u32
}
