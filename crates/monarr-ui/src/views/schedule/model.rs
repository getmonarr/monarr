use crate::api::{b_field, i_field, item_poster_url, s_field, schedule_date_str, strip_html_noise};
use crate::components::media_kind::valid_imdb_id;
use crate::json_lite::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CalDate {
    pub year: i32,
    pub month: u8,
    pub day: u8,
}

#[allow(dead_code)]
impl CalDate {
    pub fn new(year: i32, month: u8, day: u8) -> Option<Self> {
        if !(1..=9999).contains(&year) || !(1..=12).contains(&month) {
            return None;
        }
        let max_d = Self::days_in_month(year, month);
        if !(1..=max_d).contains(&day) {
            return None;
        }
        Some(Self { year, month, day })
    }

    pub fn is_leap_year(year: i32) -> bool {
        (year.rem_euclid(4) == 0 && year.rem_euclid(100) != 0) || year.rem_euclid(400) == 0
    }

    pub fn days_in_month(year: i32, month: u8) -> u8 {
        match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 => {
                if Self::is_leap_year(year) {
                    29
                } else {
                    28
                }
            }
            _ => 0,
        }
    }

    pub fn parse_iso(s: &str) -> Option<Self> {
        let trimmed = s.trim();
        let bytes = trimmed.as_bytes();
        if bytes.len() < 10 || bytes[4] != b'-' || bytes[7] != b'-' {
            return None;
        }
        if !bytes[0..4].iter().all(u8::is_ascii_digit)
            || !bytes[5..7].iter().all(u8::is_ascii_digit)
            || !bytes[8..10].iter().all(u8::is_ascii_digit)
        {
            return None;
        }
        let year: i32 = trimmed[0..4].parse().ok()?;
        let month: u8 = trimmed[5..7].parse().ok()?;
        let day: u8 = trimmed[8..10].parse().ok()?;
        Self::new(year, month, day)
    }

    pub fn format_iso(self) -> String {
        crate::api::sbuf!(
            crate::api::PadVal(&(self.year), 4),
            "-",
            crate::api::PadVal(&(self.month), 2),
            "-",
            crate::api::PadVal(&(self.day), 2)
        )
    }

    /// Howard Hinnant civil-from-days / days-from-civil algorithm (days since 1970-01-01).
    pub fn to_days(self) -> i64 {
        let y = self.year as i64 - i64::from(self.month <= 2);
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let m = self.month as i64;
        let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + self.day as i64 - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    pub fn from_days(z: i64) -> Self {
        let z = z + 719_468;
        let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = mp + if mp < 10 { 3 } else { -9 };
        let year = (y + i64::from(m <= 2)) as i32;
        Self {
            year,
            month: m as u8,
            day: d as u8,
        }
    }

    pub fn add_days(self, delta: i64) -> Self {
        Self::from_days(self.to_days().saturating_add(delta))
    }

    pub fn add_months(self, delta: i32) -> Self {
        let total_months = (self.year as i64) * 12 + (self.month as i64 - 1) + (delta as i64);
        let target_year = total_months.div_euclid(12) as i32;
        let target_month = (total_months.rem_euclid(12) + 1) as u8;
        let max_day = Self::days_in_month(target_year, target_month);
        Self {
            year: target_year,
            month: target_month,
            day: self.day.min(max_day),
        }
    }

    /// 0 = Sunday .. 6 = Saturday (1970-01-01 was Thursday = 4).
    pub fn weekday_sun0(self) -> u8 {
        (self.to_days() + 4).rem_euclid(7) as u8
    }

    pub fn is_weekend(self) -> bool {
        matches!(self.weekday_sun0(), 0 | 6)
    }

    pub fn month_name(self) -> &'static str {
        match self.month {
            1 => "January",
            2 => "February",
            3 => "March",
            4 => "April",
            5 => "May",
            6 => "June",
            7 => "July",
            8 => "August",
            9 => "September",
            10 => "October",
            11 => "November",
            12 => "December",
            _ => "",
        }
    }

    pub fn month_short(self) -> &'static str {
        match self.month {
            1 => "Jan",
            2 => "Feb",
            3 => "Mar",
            4 => "Apr",
            5 => "May",
            6 => "Jun",
            7 => "Jul",
            8 => "Aug",
            9 => "Sep",
            10 => "Oct",
            11 => "Nov",
            12 => "Dec",
            _ => "",
        }
    }

    pub fn weekday_full(self) -> &'static str {
        match self.weekday_sun0() {
            0 => "Sunday",
            1 => "Monday",
            2 => "Tuesday",
            3 => "Wednesday",
            4 => "Thursday",
            5 => "Friday",
            6 => "Saturday",
            _ => "",
        }
    }

    pub fn weekday_short(self) -> &'static str {
        match self.weekday_sun0() {
            0 => "Sun",
            1 => "Mon",
            2 => "Tue",
            3 => "Wed",
            4 => "Thu",
            5 => "Fri",
            6 => "Sat",
            _ => "",
        }
    }

    pub fn relative_label(self, today: CalDate) -> String {
        let diff = self.to_days() - today.to_days();
        match diff {
            0 => "Today".to_string(),
            1 => "Tomorrow".to_string(),
            -1 => "Yesterday".to_string(),
            d if d > 1 => crate::api::fmt_wrap("In ", &(d), " days"),
            d => crate::api::fmt_suf(&(-d), " days ago"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WeekStart {
    Sunday,
    Monday,
}

#[allow(dead_code)]
impl WeekStart {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sunday => "sunday",
            Self::Monday => "monday",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "mon" | "monday" => Self::Monday,
            _ => Self::Sunday,
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Self::Sunday => Self::Monday,
            Self::Monday => Self::Sunday,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalViewMode {
    Month,
    Week,
    Agenda,
    Premieres,
}

#[allow(dead_code)]
impl CalViewMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Month => "month",
            Self::Week => "week",
            Self::Agenda => "agenda",
            Self::Premieres => "premieres",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "week" => Self::Week,
            "agenda" => Self::Agenda,
            "premieres" | "forecast" | "horizon" => Self::Premieres,
            _ => Self::Month,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Month => "Month",
            Self::Week => "Week",
            Self::Agenda => "Agenda",
            Self::Premieres => "Premieres",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum KindFilter {
    All,
    Tv,
    Movie,
}

#[allow(dead_code)]
impl KindFilter {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Tv => "tv",
            Self::Movie => "movie",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "tv" => Self::Tv,
            "movie" | "movies" => Self::Movie,
            _ => Self::All,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum StatusFilter {
    All,
    Missing,
    Today,
    Scheduled,
    Downloaded,
    Upcoming,
    Radar,
    Unmonitored,
}

#[allow(dead_code)]
impl StatusFilter {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Missing => "missing",
            Self::Today => "today",
            Self::Scheduled => "scheduled",
            Self::Downloaded => "downloaded",
            Self::Upcoming => "upcoming",
            Self::Radar => "radar",
            Self::Unmonitored => "unmonitored",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "missing" => Self::Missing,
            "today" | "airing_today" => Self::Today,
            "scheduled" => Self::Scheduled,
            "downloaded" => Self::Downloaded,
            "upcoming" => Self::Upcoming,
            "radar" => Self::Radar,
            "unmonitored" => Self::Unmonitored,
            _ => Self::All,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum PremiereFilter {
    All,
    SeriesPremieres,
    Returning,
}

#[allow(dead_code)]
impl PremiereFilter {
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "series_premiere" | "series_premieres" | "new_series" => Self::SeriesPremieres,
            "returning" | "season_premiere" | "returning_season" => Self::Returning,
            _ => Self::All,
        }
    }
}

#[allow(dead_code)]
pub fn normalize_card_size(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "s" => "s",
        "l" => "l",
        "xl" => "xl",
        _ => "m",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum HorizonOverlay {
    Off,
    Premieres,
    All,
}

#[allow(dead_code)]
impl HorizonOverlay {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Premieres => "premieres",
            Self::All => "all",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Self::Off,
            "all" => Self::All,
            _ => Self::Premieres,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum FetchState {
    Loading,
    Loaded { synced_hm: String },
    Error(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EventStatus {
    Missing,
    AiringToday,
    Scheduled,
    Downloaded,
    Radar,
    Unmonitored,
}

#[allow(dead_code)]
impl EventStatus {
    pub fn badge_tone(&self) -> &'static str {
        match self {
            Self::Missing => "danger",
            Self::AiringToday => "accent",
            Self::Scheduled => "info",
            Self::Downloaded => "ok",
            Self::Radar => "violet",
            Self::Unmonitored => "",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Missing => "Missing",
            Self::AiringToday => "Today",
            Self::Scheduled => "Scheduled",
            Self::Downloaded => "Downloaded",
            Self::Radar => "Radar",
            Self::Unmonitored => "Unmonitored",
        }
    }

    pub fn css_modifier(&self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::AiringToday => "airing-today",
            Self::Scheduled => "scheduled",
            Self::Downloaded => "downloaded",
            Self::Radar => "radar",
            Self::Unmonitored => "unmonitored",
        }
    }

    pub fn pill_class(&self) -> &'static str {
        match self {
            Self::Missing => "cal-pill missing",
            Self::AiringToday => "cal-pill airing-today",
            Self::Scheduled => "cal-pill scheduled",
            Self::Downloaded => "cal-pill downloaded",
            Self::Radar => "cal-pill radar",
            Self::Unmonitored => "cal-pill unmonitored",
        }
    }

    pub fn dot_class(&self) -> &'static str {
        match self {
            Self::Missing => "cal-dot missing",
            Self::AiringToday => "cal-dot airing-today",
            Self::Scheduled => "cal-dot scheduled",
            Self::Downloaded => "cal-dot downloaded",
            Self::Radar => "cal-dot radar",
            Self::Unmonitored => "cal-dot unmonitored",
        }
    }

    pub fn symbol(&self) -> &'static str {
        match self {
            Self::Missing => "!",
            Self::AiringToday => "●",
            Self::Scheduled => "○",
            Self::Downloaded => "✓",
            Self::Radar => "✦",
            Self::Unmonitored => "◌",
        }
    }
}

#[allow(dead_code)]
pub fn month_grid_days(year: i32, month: u8, week_start: WeekStart) -> Vec<CalDate> {
    let clamped_month = month.clamp(1, 12);
    let first = CalDate::new(year, clamped_month, 1).unwrap_or(CalDate {
        year: 2026,
        month: clamped_month,
        day: 1,
    });
    let first_wd = first.weekday_sun0();
    let lead = match week_start {
        WeekStart::Sunday => first_wd as i64,
        WeekStart::Monday => ((first_wd + 6) % 7) as i64,
    };
    let days_in = CalDate::days_in_month(first.year, first.month) as i64;
    let total_cells = if lead + days_in > 35 { 42 } else { 35 };
    let grid_start = first.add_days(-lead);
    (0..total_cells).map(|i| grid_start.add_days(i)).collect()
}

#[allow(dead_code)]
pub fn week_days(anchor: CalDate, week_start: WeekStart) -> [CalDate; 7] {
    let wd = anchor.weekday_sun0();
    let offset = match week_start {
        WeekStart::Sunday => wd as i64,
        WeekStart::Monday => ((wd + 6) % 7) as i64,
    };
    let start = anchor.add_days(-offset);
    [
        start,
        start.add_days(1),
        start.add_days(2),
        start.add_days(3),
        start.add_days(4),
        start.add_days(5),
        start.add_days(6),
    ]
}

#[allow(dead_code)]
pub fn weekday_headers(week_start: WeekStart) -> [&'static str; 7] {
    match week_start {
        WeekStart::Sunday => ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"],
        WeekStart::Monday => ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"],
    }
}

#[allow(dead_code)]
pub fn is_weekend_col(col_idx: usize, week_start: WeekStart) -> bool {
    match week_start {
        WeekStart::Sunday => col_idx == 0 || col_idx == 6,
        WeekStart::Monday => col_idx == 5 || col_idx == 6,
    }
}

#[cfg(target_arch = "wasm32")]
#[allow(dead_code)]
pub fn local_today() -> CalDate {
    let d = js_sys::Date::new_0();
    CalDate::new(
        d.get_full_year() as i32,
        (d.get_month() + 1) as u8,
        d.get_date() as u8,
    )
    .unwrap_or(CalDate {
        year: 2026,
        month: 12,
        day: 6,
    })
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(dead_code)]
pub fn local_today() -> CalDate {
    CalDate {
        year: 2026,
        month: 12,
        day: 6,
    }
}

#[cfg(target_arch = "wasm32")]
#[allow(dead_code)]
pub fn current_local_hm() -> String {
    let d = js_sys::Date::new_0();
    crate::api::sbuf!(
        crate::api::PadVal(&(d.get_hours()), 2),
        ":",
        crate::api::PadVal(&(d.get_minutes()), 2)
    )
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(dead_code)]
pub fn current_local_hm() -> String {
    "00:00".to_string()
}

#[allow(dead_code)]
pub fn format_utc_to_local_hm(iso_utc: &str) -> Option<String> {
    let s = iso_utc.trim();
    CalDate::parse_iso(s)?;
    let bytes = s.as_bytes();
    if bytes.len() < 16
        || (bytes[10] != b'T' && bytes[10] != b' ')
        || bytes[13] != b':'
        || !bytes[11..13].iter().all(u8::is_ascii_digit)
        || !bytes[14..16].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    #[cfg(target_arch = "wasm32")]
    {
        let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_str(s));
        let t = d.get_time();
        if t.is_nan() {
            return None;
        }
        Some(crate::api::sbuf!(
            crate::api::PadVal(&(d.get_hours()), 2),
            ":",
            crate::api::PadVal(&(d.get_minutes()), 2)
        ))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let hh: u8 = s[11..13].parse().ok()?;
        let mm: u8 = s[14..16].parse().ok()?;
        if hh <= 23 && mm <= 59 {
            Some(crate::api::sbuf!(
                crate::api::PadVal(&(hh), 2),
                ":",
                crate::api::PadVal(&(mm), 2)
            ))
        } else {
            None
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CalendarEvent {
    pub key: String,
    pub title_id: Option<String>,
    pub catalog_item_id: Option<String>,
    pub node_id: Option<String>,
    pub kind: String,
    pub display_title: String,
    pub year: Option<u16>,
    pub genre: String,
    pub episode_code: Option<String>,
    pub episode_title: Option<String>,
    pub milestone_label: Option<String>,
    pub date: Option<CalDate>,
    pub local_hm: Option<String>,
    pub network: String,
    pub quality_profile: String,
    pub overview: String,
    pub poster_url: Option<String>,
    pub status: EventStatus,
    pub is_radar: bool,
    pub in_library: bool,
    pub has_file: bool,
    pub monitored: bool,
    pub heat_score: i64,
    pub premiere_tag: Option<&'static str>,
    pub is_new_series: bool,
    pub premiere_kind: String,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<u64>,
    pub tvdb_id: Option<u64>,
    pub tvmaze_id: Option<u64>,
    pub is_streaming: bool,
    pub source_count: i64,
    pub rating: Option<f64>,
    pub language: String,
    pub primary_source: String,
}

#[allow(dead_code)]
impl CalendarEvent {
    pub fn source_label(&self) -> &str {
        let net = self.network.trim();
        if !net.is_empty() {
            net
        } else if self.is_streaming {
            "Streaming"
        } else {
            "Unspecified"
        }
    }

    pub fn source_key(&self) -> String {
        self.source_label().to_ascii_lowercase()
    }

    pub fn has_named_source(&self) -> bool {
        !self.network.trim().is_empty() || self.is_streaming
    }

    pub fn is_english(&self) -> bool {
        self.language.eq_ignore_ascii_case("English")
    }

    pub fn is_series_premiere(&self) -> bool {
        self.kind.eq_ignore_ascii_case("tv")
            && (self.is_new_series
                || self.premiere_kind.eq_ignore_ascii_case("new_series")
                || self.premiere_tag == Some("NEW")
                || (self.season == Some(1) && self.episode == Some(1)))
    }

    pub fn is_season_premiere(&self) -> bool {
        self.kind.eq_ignore_ascii_case("tv")
            && !self.is_series_premiere()
            && (self.premiere_kind.eq_ignore_ascii_case("returning_season")
                || self.premiere_tag == Some("RET")
                || (self.season.is_some_and(|s| s > 1) && self.episode == Some(1)))
    }

    pub fn external_links(&self) -> Vec<(&'static str, String)> {
        let mut links = Vec::new();
        if let Some(imdb) = self.imdb_id.as_deref().and_then(valid_imdb_id) {
            links.push((
                "IMDb",
                crate::api::fmt_wrap("https://www.imdb.com/title/", &(imdb), "/"),
            ));
        }
        if let Some(tmdb) = self.tmdb_id.filter(|&id| id > 0) {
            let seg = if self.kind.eq_ignore_ascii_case("movie") {
                "movie"
            } else {
                "tv"
            };
            links.push((
                "TMDB",
                crate::api::sbuf!("https://www.themoviedb.org/", seg, "/", tmdb),
            ));
        }
        if let Some(tvdb) = self.tvdb_id.filter(|&id| id > 0) {
            if !self.kind.eq_ignore_ascii_case("movie") {
                links.push((
                    "TVDB",
                    crate::api::fmt_pre("https://thetvdb.com/dereferrer/series/", &(tvdb)),
                ));
            }
        }
        if let Some(tvm) = self.tvmaze_id.filter(|&id| id > 0) {
            if !self.kind.eq_ignore_ascii_case("movie") {
                links.push((
                    "TVMaze",
                    crate::api::fmt_pre("https://www.tvmaze.com/shows/", &(tvm)),
                ));
            }
        }
        links
    }
}

pub fn sanitize_overview(raw: &str) -> String {
    let cleaned = strip_html_noise(raw);
    if cleaned.is_empty() {
        return String::new();
    }
    let lower = cleaned.to_ascii_lowercase();
    if lower.contains("pogdesign countdown:")
        || lower.contains("(via http")
        || lower.contains("btn series (")
        || lower.contains("font/bbrbr")
        || lower.contains("/font/b")
        || lower.contains("bfont color=")
    {
        String::new()
    } else {
        cleaned
    }
}

pub fn safe_poster_url(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() || t.chars().any(char::is_control) {
        return None;
    }
    let lower = t.to_ascii_lowercase();
    if (t.starts_with('/') && !t.starts_with("//"))
        || lower.starts_with("https://")
        || lower.starts_with("http://")
    {
        Some(t.to_string())
    } else {
        None
    }
}

fn opt_str(v: &Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(|x| x.as_str()) {
            let t = s.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn opt_i64(v: &Value, keys: &[&str]) -> Option<i64> {
    for k in keys {
        if let Some(val) = v.get(*k) {
            if let Some(n) = val.as_i64() {
                return Some(n);
            }
            if let Some(n) = val.as_u64() {
                return Some(n as i64);
            }
        }
    }
    None
}

fn opt_u64(v: &Value, keys: &[&str]) -> Option<u64> {
    for k in keys {
        if let Some(val) = v.get(*k) {
            if let Some(n) = val.as_u64().filter(|&n| n > 0) {
                return Some(n);
            }
            if let Some(n) = val.as_i64().filter(|&n| n > 0) {
                return Some(n as u64);
            }
            if let Some(n) = val
                .as_str()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .filter(|&n| n > 0)
            {
                return Some(n);
            }
        }
    }
    None
}

fn title_case_snake(raw: &str) -> String {
    raw.split('_')
        .filter(|part| !part.is_empty())
        .map(crate::api::cap_first_lower_rest_ascii)
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_milestone_label(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("episode_air") {
        return None;
    }
    let pretty = match s.to_ascii_lowercase().as_str() {
        "in_cinemas" => "In Cinemas".to_string(),
        "digital_release" => "Digital Release".to_string(),
        "physical_release" => "Physical Release".to_string(),
        "new_series" => "New Series".to_string(),
        "returning_season" => "Returning Season".to_string(),
        _ => title_case_snake(s),
    };
    if pretty.is_empty() {
        None
    } else {
        Some(pretty)
    }
}

fn has_finale_flag(v: &Value) -> bool {
    for key in ["flags", "episode_flags"] {
        if let Some(arr) = v.get(key).and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    if s.trim().to_ascii_lowercase().contains("finale") {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn has_flag(v: &Value, needle: &str) -> bool {
    for key in ["flags", "episode_flags"] {
        if let Some(arr) = v.get(key).and_then(Value::as_array) {
            if arr
                .iter()
                .filter_map(Value::as_str)
                .any(|s| s.trim().eq_ignore_ascii_case(needle))
            {
                return true;
            }
        }
    }
    false
}

#[allow(dead_code)]
pub fn parse_calendar_event(v: &Value, today: CalDate, force_radar: bool) -> CalendarEvent {
    let first_ms = v
        .get("milestones")
        .and_then(Value::as_array)
        .and_then(|a| a.first());

    let title_id = opt_str(v, &["title_id"]);
    let catalog_item_id = opt_str(v, &["catalog_item_id"]);
    let node_id = opt_str(v, &["node_id"]);

    let raw_kind = s_field(v, &["kind", "media_kind"]).trim();
    let kind = if raw_kind.eq_ignore_ascii_case("tv") || raw_kind.eq_ignore_ascii_case("series") {
        "tv".to_string()
    } else if raw_kind.eq_ignore_ascii_case("movie") {
        "movie".to_string()
    } else {
        raw_kind.to_ascii_lowercase()
    };

    let series_title = opt_str(v, &["series_title"]);
    let title_field = opt_str(v, &["title", "raw_title", "name"]);
    let display_title = series_title
        .clone()
        .or_else(|| title_field.clone())
        .unwrap_or_else(|| "Untitled".to_string());

    let explicit_ep_title = opt_str(v, &["episode_title"])
        .or_else(|| first_ms.and_then(|m| opt_str(m, &["episode_title"])));
    let episode_title = explicit_ep_title
        .filter(|et| !et.eq_ignore_ascii_case(&display_title))
        .or_else(|| {
            if series_title.is_some() {
                title_field.filter(|rt| !rt.eq_ignore_ascii_case(&display_title))
            } else {
                None
            }
        });

    let season = opt_i64(v, &["season"]).or_else(|| first_ms.and_then(|m| opt_i64(m, &["season"])));
    let episode =
        opt_i64(v, &["episode"]).or_else(|| first_ms.and_then(|m| opt_i64(m, &["episode"])));
    let episode_code = match (season, episode) {
        (Some(s), Some(e)) if s > 0 || e > 0 => Some(crate::api::sbuf!(
            "S",
            crate::api::PadVal(&(s), 2),
            "E",
            crate::api::PadVal(&(e), 2)
        )),
        (Some(s), None) if s > 0 => Some(crate::api::fmt_pre("S", &(crate::api::PadVal(&(s), 2)))),
        _ => None,
    };

    let raw_milestone = opt_str(
        v,
        &["milestone", "event_type", "premiere_kind", "release_type"],
    )
    .or_else(|| first_ms.and_then(|m| opt_str(m, &["milestone", "premiere_kind"])))
    .unwrap_or_default();
    let milestone_label = format_milestone_label(&raw_milestone);

    let date_raw = schedule_date_str(v);
    let date = CalDate::parse_iso(&date_raw);

    let has_exact_time = v
        .get("has_exact_time")
        .and_then(Value::as_bool)
        .or_else(|| first_ms.and_then(|m| m.get("has_exact_time").and_then(Value::as_bool)));
    let exact_time = if has_exact_time == Some(false) {
        None
    } else {
        opt_str(v, &["air_date_utc", "release_time_utc"])
            .or_else(|| first_ms.and_then(|m| opt_str(m, &["release_time_utc"])))
    };
    let local_hm = exact_time.as_deref().and_then(format_utc_to_local_hm);
    // Only instants have a timezone. A release date without an air time stays on that day.
    #[cfg(target_arch = "wasm32")]
    let date = exact_time
        .as_deref()
        .filter(|_| local_hm.is_some())
        .and_then(|ts| {
            let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_str(ts));
            CalDate::new(
                d.get_full_year() as i32,
                (d.get_month() + 1) as u8,
                d.get_date() as u8,
            )
        })
        .or(date);

    let network = strip_html_noise(s_field(v, &["network", "studio"]));
    let quality_profile = s_field(v, &["quality_profile"]).trim().to_string();
    let overview = sanitize_overview(s_field(v, &["overview", "summary"]));
    let year = opt_u64(v, &["year"])
        .and_then(|y| u16::try_from(y).ok())
        .filter(|&y| (1880..=2100).contains(&y));
    let genre = opt_str(v, &["genre"])
        .or_else(|| {
            v.get("genres").and_then(Value::as_array).map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().or_else(|| x.get("name").and_then(Value::as_str)))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
        })
        .map(|s| strip_html_noise(&s))
        .unwrap_or_default();
    let meta = v.get("metadata_json");
    let imdb_id = opt_str(v, &["imdb_id"])
        .or_else(|| meta.and_then(|m| opt_str(m, &["imdb_id"])))
        .and_then(|s| valid_imdb_id(&s));
    let tmdb_id = opt_u64(v, &["tmdb_id"]).or_else(|| meta.and_then(|m| opt_u64(m, &["tmdb_id"])));
    let tvdb_id = opt_u64(v, &["tvdb_id"]).or_else(|| meta.and_then(|m| opt_u64(m, &["tvdb_id"])));
    let tvmaze_id =
        opt_u64(v, &["tvmaze_id"]).or_else(|| meta.and_then(|m| opt_u64(m, &["tvmaze_id"])));
    let raw_poster = item_poster_url(v);
    let poster_url = safe_poster_url(&raw_poster);

    let is_horizon_source = s_field(v, &["source"]).eq_ignore_ascii_case("horizon");
    let in_library = v
        .get("in_library")
        .and_then(Value::as_bool)
        .unwrap_or((!force_radar && !is_horizon_source) || catalog_item_id.is_some());
    let is_radar = force_radar
        || (s_field(v, &["source"]) == "horizon" && !b_field(v, &["in_library"]))
        || b_field(v, &["_radar"]);
    let monitored = v
        .get("monitored")
        .and_then(Value::as_bool)
        .unwrap_or(!is_radar);
    let has_file = b_field(v, &["has_file", "downloaded"]);

    let status = if is_radar {
        EventStatus::Radar
    } else if has_file {
        EventStatus::Downloaded
    } else if !monitored {
        EventStatus::Unmonitored
    } else if date.is_some_and(|d| d < today) {
        EventStatus::Missing
    } else if date == Some(today) {
        EventStatus::AiringToday
    } else {
        EventStatus::Scheduled
    };

    let heat_score = i_field(v, &["heat_score", "heat"]);
    let is_streaming = b_field(v, &["is_streaming"]);
    let source_count = i_field(v, &["source_count"]);
    let rating = v.get("rating").and_then(Value::as_f64);
    let language = opt_str(v, &["language", "original_language"])
        .map(|s| normalize_language(&s))
        .unwrap_or_default();
    let primary_source = opt_str(v, &["primary_source"]).unwrap_or_default();

    let premiere_kind = opt_str(v, &["premiere_kind"])
        .or_else(|| first_ms.and_then(|m| opt_str(m, &["premiere_kind"])))
        .unwrap_or_default();
    let is_new_series = b_field(v, &["is_new_series"]);
    let premiere_tag = if has_finale_flag(v) {
        Some("FIN")
    } else if premiere_kind.eq_ignore_ascii_case("new_series")
        || has_flag(v, "new_series")
        || (season == Some(1) && episode == Some(1))
        || (is_new_series && episode == Some(1))
    {
        Some("NEW")
    } else if premiere_kind.eq_ignore_ascii_case("returning_season")
        || has_flag(v, "returning_season")
        || (season.is_some_and(|s| s > 1) && episode == Some(1))
    {
        Some("RET")
    } else {
        None
    };

    let explicit_id = opt_str(v, &["event_id", "id"])
        .or_else(|| first_ms.and_then(|m| opt_str(m, &["event_id"])));
    let date_key = date.map_or_else(|| "tbd".to_string(), CalDate::format_iso);
    let key = if let Some(nid) = &node_id {
        crate::api::fmt_pre("node:", &(nid))
    } else if let Some(eid) = &explicit_id {
        crate::api::fmt_pre("ev:", &(eid))
    } else if let Some(cid) = &catalog_item_id {
        crate::api::sbuf!("cat:", cid, ":", raw_milestone, ":", date_key)
    } else if let Some(tid) = &title_id {
        crate::api::sbuf!("hz:", tid, ":", raw_milestone, ":", date_key)
    } else {
        crate::api::sbuf!(
            "raw:",
            kind,
            ":",
            display_title,
            ":",
            episode_code.as_deref().unwrap_or(""),
            ":",
            date_key
        )
    };

    CalendarEvent {
        key,
        title_id,
        catalog_item_id,
        node_id,
        kind,
        display_title,
        year,
        genre,
        episode_code,
        episode_title,
        milestone_label,
        date,
        local_hm,
        network,
        quality_profile,
        overview,
        poster_url,
        status,
        is_radar,
        in_library,
        has_file,
        monitored,
        heat_score,
        premiere_tag,
        is_new_series,
        premiere_kind,
        season,
        episode,
        imdb_id,
        tmdb_id,
        tvdb_id,
        tvmaze_id,
        is_streaming,
        source_count,
        rating,
        language,
        primary_source,
    }
}

pub const MAX_MUTED_SOURCES: usize = 200;
pub const MAX_MUTED_SOURCE_LEN: usize = 64;

pub fn normalize_language(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower_full = trimmed.to_ascii_lowercase();
    if matches!(lower_full.as_str(), "und" | "xx" | "unknown") {
        return String::new();
    }
    let candidate = match trimmed.split_once(['-', '_']) {
        Some((base, _))
            if (2..=3).contains(&base.len()) && base.bytes().all(|b| b.is_ascii_alphabetic()) =>
        {
            base
        }
        _ => trimmed,
    };
    let code = candidate.to_ascii_lowercase();
    #[cfg(not(target_arch = "wasm32"))]
    let mapped = match code.as_str() {
        "en" | "eng" | "english" => Some("English"),
        "zh" | "zho" | "chi" | "cmn" | "yue" | "chinese" => Some("Chinese"),
        "ja" | "jpn" | "japanese" => Some("Japanese"),
        "ko" | "kor" | "korean" => Some("Korean"),
        "es" | "spa" | "spanish" => Some("Spanish"),
        "fr" | "fra" | "fre" | "french" => Some("French"),
        "de" | "deu" | "ger" | "german" => Some("German"),
        "it" | "ita" | "italian" => Some("Italian"),
        "pt" | "por" | "portuguese" => Some("Portuguese"),
        "hi" | "hin" | "hindi" => Some("Hindi"),
        "ur" | "urd" | "urdu" => Some("Urdu"),
        "ru" | "rus" | "russian" => Some("Russian"),
        "ar" | "ara" | "arabic" => Some("Arabic"),
        "tr" | "tur" | "turkish" => Some("Turkish"),
        "th" | "tha" | "thai" => Some("Thai"),
        "nl" | "nld" | "dut" | "dutch" => Some("Dutch"),
        "sv" | "swe" | "swedish" => Some("Swedish"),
        "pl" | "pol" | "polish" => Some("Polish"),
        "no" | "nb" | "nn" | "nor" | "norwegian" => Some("Norwegian"),
        "da" | "dan" | "danish" => Some("Danish"),
        "fi" | "fin" | "finnish" => Some("Finnish"),
        "id" | "ind" | "indonesian" => Some("Indonesian"),
        "vi" | "vie" | "vietnamese" => Some("Vietnamese"),
        "tl" | "fil" | "tagalog" | "filipino" => Some("Tagalog"),
        "he" | "heb" | "hebrew" => Some("Hebrew"),
        "uk" | "ukr" | "ukrainian" => Some("Ukrainian"),
        "cs" | "ces" | "cze" | "czech" => Some("Czech"),
        "el" | "ell" | "gre" | "greek" => Some("Greek"),
        "hu" | "hun" | "hungarian" => Some("Hungarian"),
        "ro" | "ron" | "rum" | "romanian" => Some("Romanian"),
        "fa" | "fas" | "per" | "persian" => Some("Persian"),
        "ta" | "tam" | "tamil" => Some("Tamil"),
        "te" | "tel" | "telugu" => Some("Telugu"),
        "ml" | "mal" | "malayalam" => Some("Malayalam"),
        "bn" | "ben" | "bengali" => Some("Bengali"),
        _ => None,
    };
    #[cfg(target_arch = "wasm32")]
    let mapped = match code.as_str() {
        "cmn" | "yue" => Some("Chinese"),
        _ => None,
    };
    if let Some(name) = mapped {
        return name.to_string();
    }
    let resolved = crate::components::dom::language_name(candidate);
    if resolved.is_empty() {
        return String::new();
    }
    if resolved.len() > 3 && resolved.is_ascii() {
        resolved
            .split_whitespace()
            .map(crate::api::cap_first_lower_rest_ascii)
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        resolved
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PremiereSort {
    Date,
    SourceGroup,
    SourceAsc,
    LangGroup,
    LangAsc,
    Heat,
    Rating,
    Title,
}

#[allow(dead_code)]
impl PremiereSort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Date => "date",
            Self::SourceGroup => "source_group",
            Self::SourceAsc => "source_asc",
            Self::LangGroup => "lang_group",
            Self::LangAsc => "lang_asc",
            Self::Heat => "heat",
            Self::Rating => "rating",
            Self::Title => "title",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "source_group" | "group" | "group_source" => Self::SourceGroup,
            "source_asc" | "source" | "network" => Self::SourceAsc,
            "lang_group" | "group_lang" => Self::LangGroup,
            "lang_asc" | "lang" | "language" => Self::LangAsc,
            "heat" | "popularity" => Self::Heat,
            "rating" => Self::Rating,
            "title" => Self::Title,
            _ => Self::Date,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PremiereCategory {
    All,
    NewTv,
    Returning,
    Movies,
}

#[allow(dead_code)]
impl PremiereCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::NewTv => "new_tv",
            Self::Returning => "returning",
            Self::Movies => "movies",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "new_tv" | "series_premiere" | "series_premieres" | "new_series" => Self::NewTv,
            "returning" | "returning_tv" | "season_premiere" | "returning_season" => {
                Self::Returning
            }
            "movies" | "movie" => Self::Movies,
            _ => Self::All,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LanguageFilter {
    All,
    EnglishPlusUntagged,
    EnglishOnly,
    Untagged,
    Specific(String),
}

impl LanguageFilter {
    pub fn encode(&self) -> String {
        match self {
            Self::All => "all".to_string(),
            Self::EnglishPlusUntagged => "en_or_unknown".to_string(),
            Self::EnglishOnly => "en".to_string(),
            Self::Untagged => "untagged".to_string(),
            Self::Specific(name) => crate::api::fmt_pre("lang:", name),
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        let t = s.trim();
        let lower = t.to_ascii_lowercase();
        match lower.as_str() {
            "" | "all" => Self::All,
            "en_or_unknown" | "en+" | "english_or_untagged" => Self::EnglishPlusUntagged,
            "en" | "english" => Self::EnglishOnly,
            "untagged" | "unknown" => Self::Untagged,
            _ => {
                if let Some(rest) = t.strip_prefix("lang:").or_else(|| t.strip_prefix("LANG:")) {
                    let norm = normalize_language(rest);
                    if !norm.is_empty() {
                        return Self::Specific(norm);
                    }
                }
                Self::All
            }
        }
    }

    pub fn matches(&self, ev: &CalendarEvent) -> bool {
        match self {
            Self::All => true,
            Self::EnglishPlusUntagged => ev.language.is_empty() || ev.is_english(),
            Self::EnglishOnly => ev.is_english(),
            Self::Untagged => ev.language.is_empty(),
            Self::Specific(target) => ev.language.eq_ignore_ascii_case(target),
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::All => "All languages".to_string(),
            Self::EnglishPlusUntagged => "English (+ untagged)".to_string(),
            Self::EnglishOnly => "English only".to_string(),
            Self::Untagged => "Untagged only".to_string(),
            Self::Specific(name) => name.clone(),
        }
    }
}

fn sanitize_source_label(raw: &str) -> String {
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    trimmed.chars().take(MAX_MUTED_SOURCE_LEN).collect()
}

pub fn encode_muted_sources(sources: &BTreeSet<String>) -> String {
    let mut seen = BTreeSet::new();
    let mut entries: Vec<(String, String)> = Vec::new();
    for raw in sources {
        if entries.len() >= MAX_MUTED_SOURCES {
            break;
        }
        let clean = sanitize_source_label(raw);
        if clean.is_empty() {
            continue;
        }
        let key = clean.to_ascii_lowercase();
        if seen.insert(key.clone()) {
            entries.push((key, clean));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
        .into_iter()
        .map(|(_, label)| label)
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn decode_muted_sources(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut seen = BTreeSet::new();
    let mut out: Vec<(String, String)> = Vec::new();
    let mut push_one = |candidate: &str| {
        if out.len() >= MAX_MUTED_SOURCES {
            return;
        }
        let clean = sanitize_source_label(candidate);
        if clean.is_empty() {
            return;
        }
        let key = clean.to_ascii_lowercase();
        if seen.insert(key.clone()) {
            out.push((key, clean));
        }
    };
    if trimmed.starts_with('[') {
        if let Ok(Value::Array(arr)) = crate::json_lite::from_str(trimmed) {
            for item in arr.iter().take(MAX_MUTED_SOURCES * 2) {
                if let Some(s) = item.as_str() {
                    push_one(s);
                }
            }
        }
    } else {
        for line in trimmed.split('\n').take(MAX_MUTED_SOURCES * 2) {
            push_one(line);
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.into_iter().map(|(_, label)| label).collect()
}

pub fn muted_keys(list: &[String]) -> BTreeSet<String> {
    list.iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceFacet {
    pub label: String,
    pub key: String,
    pub total: usize,
    pub languages: Vec<String>,
    pub all_non_english: bool,
    pub named: bool,
}

pub fn compute_source_facets(events: &[CalendarEvent]) -> Vec<SourceFacet> {
    struct Acc {
        label: String,
        total: usize,
        named: bool,
        all_known_non_english: bool,
        langs: BTreeMap<String, usize>,
    }
    let mut map: BTreeMap<String, Acc> = BTreeMap::new();
    for ev in events {
        let key = ev.source_key();
        let entry = map.entry(key).or_insert_with(|| Acc {
            label: ev.source_label().to_string(),
            total: 0,
            named: ev.has_named_source(),
            all_known_non_english: true,
            langs: BTreeMap::new(),
        });
        entry.total += 1;
        if ev.has_named_source() {
            entry.named = true;
        }
        if ev.language.is_empty() || ev.is_english() {
            entry.all_known_non_english = false;
        } else {
            *entry.langs.entry(ev.language.clone()).or_insert(0) += 1;
        }
        if ev.is_english() {
            *entry.langs.entry(ev.language.clone()).or_insert(0) += 1;
        }
    }
    let mut facets: Vec<SourceFacet> = map
        .into_iter()
        .map(|(key, acc)| {
            let mut langs: Vec<(String, usize)> = acc.langs.into_iter().collect();
            langs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            SourceFacet {
                label: acc.label,
                key,
                total: acc.total,
                languages: langs.into_iter().map(|(l, _)| l).collect(),
                all_non_english: acc.total > 0 && acc.all_known_non_english,
                named: acc.named,
            }
        })
        .collect();
    facets.sort_by(|a, b| {
        b.total
            .cmp(&a.total)
            .then_with(|| b.named.cmp(&a.named))
            .then_with(|| a.key.cmp(&b.key))
    });
    facets
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LanguageSummary {
    pub total: usize,
    pub english: usize,
    pub english_plus_untagged: usize,
    pub untagged: usize,
    pub by_lang: Vec<(String, usize)>,
}

pub fn compute_language_summary(events: &[CalendarEvent]) -> LanguageSummary {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut english = 0usize;
    let mut untagged = 0usize;
    for ev in events {
        if ev.language.is_empty() {
            untagged += 1;
        } else {
            if ev.is_english() {
                english += 1;
            }
            *counts.entry(ev.language.clone()).or_insert(0) += 1;
        }
    }
    let mut by_lang: Vec<(String, usize)> = counts.into_iter().collect();
    by_lang.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    LanguageSummary {
        total: events.len(),
        english,
        english_plus_untagged: english + untagged,
        untagged,
        by_lang,
    }
}

fn cmp_opt_rating_desc(a: Option<f64>, b: Option<f64>) -> std::cmp::Ordering {
    let norm = |r: Option<f64>| r.filter(|v| v.is_finite() && *v > 0.0);
    match (norm(a), norm(b)) {
        (Some(x), Some(y)) => y.total_cmp(&x),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

fn cmp_date_asc(a: &CalendarEvent, b: &CalendarEvent) -> std::cmp::Ordering {
    a.date
        .is_none()
        .cmp(&b.date.is_none())
        .then_with(|| a.date.cmp(&b.date))
}

fn cmp_title_asc(a: &CalendarEvent, b: &CalendarEvent) -> std::cmp::Ordering {
    a.display_title
        .to_ascii_lowercase()
        .cmp(&b.display_title.to_ascii_lowercase())
}

fn lang_sort_bucket(ev: &CalendarEvent) -> u8 {
    if ev.is_english() {
        0
    } else if ev.language.is_empty() {
        2
    } else {
        1
    }
}

fn cmp_language_english_first(a: &CalendarEvent, b: &CalendarEvent) -> std::cmp::Ordering {
    lang_sort_bucket(a).cmp(&lang_sort_bucket(b)).then_with(|| {
        a.language
            .to_ascii_lowercase()
            .cmp(&b.language.to_ascii_lowercase())
    })
}

pub fn sort_premiere_events(events: &mut [CalendarEvent], sort: PremiereSort) {
    crate::api::sort_slice_by(events, |a, b| match sort {
        PremiereSort::Date => cmp_date_asc(a, b)
            .then_with(|| b.heat_score.cmp(&a.heat_score))
            .then_with(|| cmp_title_asc(a, b))
            .then_with(|| a.key.cmp(&b.key)),
        PremiereSort::SourceAsc | PremiereSort::SourceGroup => (!a.has_named_source())
            .cmp(&!b.has_named_source())
            .then_with(|| a.source_key().cmp(&b.source_key()))
            .then_with(|| b.heat_score.cmp(&a.heat_score))
            .then_with(|| cmp_date_asc(a, b))
            .then_with(|| cmp_title_asc(a, b))
            .then_with(|| a.key.cmp(&b.key)),
        PremiereSort::LangAsc | PremiereSort::LangGroup => cmp_language_english_first(a, b)
            .then_with(|| (!a.has_named_source()).cmp(&!b.has_named_source()))
            .then_with(|| a.source_key().cmp(&b.source_key()))
            .then_with(|| b.heat_score.cmp(&a.heat_score))
            .then_with(|| cmp_date_asc(a, b))
            .then_with(|| cmp_title_asc(a, b))
            .then_with(|| a.key.cmp(&b.key)),
        PremiereSort::Heat => b
            .heat_score
            .cmp(&a.heat_score)
            .then_with(|| cmp_opt_rating_desc(a.rating, b.rating))
            .then_with(|| cmp_date_asc(a, b))
            .then_with(|| cmp_title_asc(a, b))
            .then_with(|| a.key.cmp(&b.key)),
        PremiereSort::Rating => cmp_opt_rating_desc(a.rating, b.rating)
            .then_with(|| b.heat_score.cmp(&a.heat_score))
            .then_with(|| cmp_title_asc(a, b))
            .then_with(|| a.key.cmp(&b.key)),
        PremiereSort::Title => cmp_title_asc(a, b)
            .then_with(|| cmp_date_asc(a, b))
            .then_with(|| a.key.cmp(&b.key)),
    });
}

pub fn group_premieres_by_source(events: &[CalendarEvent]) -> Vec<(String, Vec<CalendarEvent>)> {
    let mut map: BTreeMap<(bool, String), (String, Vec<CalendarEvent>)> = BTreeMap::new();
    for ev in events {
        let map_key = (!ev.has_named_source(), ev.source_key());
        let entry = map
            .entry(map_key)
            .or_insert_with(|| (ev.source_label().to_string(), Vec::new()));
        entry.1.push(ev.clone());
    }
    let mut out = Vec::with_capacity(map.len());
    for (_, (label, mut items)) in map {
        sort_premiere_events(&mut items, PremiereSort::Date);
        out.push((label, items));
    }
    out
}

pub fn group_premieres_by_language(events: &[CalendarEvent]) -> Vec<(String, Vec<CalendarEvent>)> {
    let mut map: BTreeMap<(u8, String), (String, Vec<CalendarEvent>)> = BTreeMap::new();
    for ev in events {
        let map_key = (lang_sort_bucket(ev), ev.language.to_ascii_lowercase());
        let label = if ev.language.is_empty() {
            "Untagged".to_string()
        } else {
            ev.language.clone()
        };
        let entry = map.entry(map_key).or_insert_with(|| (label, Vec::new()));
        entry.1.push(ev.clone());
    }
    let mut out = Vec::with_capacity(map.len());
    for (_, (label, mut items)) in map {
        sort_premiere_events(&mut items, PremiereSort::Date);
        out.push((label, items));
    }
    out
}

pub fn filter_premiere_list(
    events: &[CalendarEvent],
    lang: &LanguageFilter,
    focused_source: &str,
    muted_keys: &BTreeSet<String>,
    query: &str,
) -> Vec<CalendarEvent> {
    let focused = focused_source.trim().to_ascii_lowercase();
    let q = query.trim().to_ascii_lowercase();
    events
        .iter()
        .filter(|ev| {
            let sk = ev.source_key();
            if !focused.is_empty() {
                if sk != focused {
                    return false;
                }
            } else if muted_keys.contains(&sk) {
                return false;
            }
            if !lang.matches(ev) {
                return false;
            }
            if q.is_empty() {
                return true;
            }
            let date_iso = ev.date.map(CalDate::format_iso).unwrap_or_default();
            ev.display_title.to_ascii_lowercase().contains(&q)
                || sk.contains(&q)
                || ev.language.to_ascii_lowercase().contains(&q)
                || ev.genre.to_ascii_lowercase().contains(&q)
                || ev.overview.to_ascii_lowercase().contains(&q)
                || ev
                    .episode_title
                    .as_deref()
                    .is_some_and(|t| t.to_ascii_lowercase().contains(&q))
                || ev.primary_source.to_ascii_lowercase().contains(&q)
                || date_iso.contains(&q)
        })
        .cloned()
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PremieresGroups {
    pub new_tv: Vec<CalendarEvent>,
    pub returning_tv: Vec<CalendarEvent>,
    pub movies: Vec<CalendarEvent>,
}

#[allow(dead_code)]
pub fn parse_premieres_response(v: &Value, today: CalDate) -> PremieresGroups {
    let mut groups = PremieresGroups::default();

    let parse_bucket = |key: &str, fallback_kind: &str| -> Vec<CalendarEvent> {
        v.get(key)
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|item| {
                        let mut ev = parse_calendar_event(item, today, true);
                        if ev.kind.is_empty() && !fallback_kind.is_empty() {
                            ev.kind = fallback_kind.to_string();
                        }
                        ev
                    })
                    .collect()
            })
            .unwrap_or_default()
    };

    groups.new_tv = parse_bucket("new_tv", "tv");
    groups.returning_tv = parse_bucket("returning_tv", "tv");
    groups.movies = parse_bucket("movies", "movie");

    if groups.new_tv.is_empty() && groups.returning_tv.is_empty() && groups.movies.is_empty() {
        for fallback_key in ["items", "premieres"] {
            if let Some(arr) = v.get(fallback_key).and_then(Value::as_array) {
                for item in arr {
                    let ev = parse_calendar_event(item, today, true);
                    if ev.kind.eq_ignore_ascii_case("movie") {
                        groups.movies.push(ev);
                    } else if ev.premiere_tag == Some("NEW") {
                        groups.new_tv.push(ev);
                    } else {
                        groups.returning_tv.push(ev);
                    }
                }
            }
        }
    }

    groups
}

#[allow(dead_code)]
pub fn filter_calendar_events(
    events: &[CalendarEvent],
    kind: KindFilter,
    status: StatusFilter,
    premiere: PremiereFilter,
    query: &str,
    lang: &LanguageFilter,
    muted_keys: &BTreeSet<String>,
) -> Vec<CalendarEvent> {
    filter_events_with_premiere(events, kind, status, premiere, query)
        .into_iter()
        .filter(|ev| ev.in_library || (lang.matches(ev) && !muted_keys.contains(&ev.source_key())))
        .collect()
}

#[allow(dead_code)]
pub fn filter_events_with_premiere(
    events: &[CalendarEvent],
    kind: KindFilter,
    status: StatusFilter,
    premiere: PremiereFilter,
    query: &str,
) -> Vec<CalendarEvent> {
    let base = filter_events(events, kind, status, query);
    match premiere {
        PremiereFilter::All => base,
        PremiereFilter::SeriesPremieres => base
            .into_iter()
            .filter(|e| e.is_series_premiere())
            .collect(),
        PremiereFilter::Returning => base
            .into_iter()
            .filter(|e| e.is_season_premiere())
            .collect(),
    }
}

#[allow(dead_code)]
pub fn filter_events(
    events: &[CalendarEvent],
    kind: KindFilter,
    status: StatusFilter,
    query: &str,
) -> Vec<CalendarEvent> {
    let q = query.trim().to_ascii_lowercase();
    events
        .iter()
        .filter(|ev| {
            let kind_ok = match kind {
                KindFilter::All => true,
                KindFilter::Tv => ev.kind.eq_ignore_ascii_case("tv"),
                KindFilter::Movie => ev.kind.eq_ignore_ascii_case("movie"),
            };
            if !kind_ok {
                return false;
            }

            let status_ok = match status {
                StatusFilter::All => true,
                StatusFilter::Missing => ev.status == EventStatus::Missing,
                StatusFilter::Today => ev.status == EventStatus::AiringToday,
                StatusFilter::Scheduled => ev.status == EventStatus::Scheduled,
                StatusFilter::Downloaded => ev.status == EventStatus::Downloaded,
                StatusFilter::Upcoming => {
                    matches!(ev.status, EventStatus::AiringToday | EventStatus::Scheduled)
                }
                StatusFilter::Radar => ev.status == EventStatus::Radar || ev.is_radar,
                StatusFilter::Unmonitored => ev.status == EventStatus::Unmonitored,
            };
            if !status_ok {
                return false;
            }

            if q.is_empty() {
                return true;
            }

            let date_iso = ev.date.map(CalDate::format_iso).unwrap_or_default();
            ev.display_title.to_ascii_lowercase().contains(&q)
                || ev
                    .episode_code
                    .as_deref()
                    .is_some_and(|c| c.to_ascii_lowercase().contains(&q))
                || ev
                    .episode_title
                    .as_deref()
                    .is_some_and(|t| t.to_ascii_lowercase().contains(&q))
                || ev.network.to_ascii_lowercase().contains(&q)
                || ev
                    .milestone_label
                    .as_deref()
                    .is_some_and(|m| m.to_ascii_lowercase().contains(&q))
                || ev.quality_profile.to_ascii_lowercase().contains(&q)
                || date_iso.contains(&q)
        })
        .cloned()
        .collect()
}

#[allow(dead_code)]
pub fn sort_day_events(events: &mut [CalendarEvent]) {
    crate::api::sort_slice_by(events, |a, b| {
        a.status
            .cmp(&b.status)
            .then_with(|| a.local_hm.is_none().cmp(&b.local_hm.is_none()))
            .then_with(|| a.local_hm.cmp(&b.local_hm))
            .then_with(|| b.heat_score.cmp(&a.heat_score))
            .then_with(|| {
                a.display_title
                    .to_ascii_lowercase()
                    .cmp(&b.display_title.to_ascii_lowercase())
            })
            .then_with(|| a.episode_code.cmp(&b.episode_code))
            .then_with(|| a.key.cmp(&b.key))
    });
}

pub fn escape_ics_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push_str("\\n");
            }
            '\n' => out.push_str("\\n"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn sanitize_ics_uid(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "event".to_string()
    } else {
        cleaned
    }
}

#[allow(dead_code)]
pub fn build_ics_feed(events: &[CalendarEvent]) -> String {
    let mut out = String::from(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Monarr//Schedule//EN\r\nCALSCALE:GREGORIAN\r\n",
    );
    for ev in events {
        let Some(d) = ev.date else {
            continue;
        };
        let end = d.add_days(1);
        let dtstart = crate::api::sbuf!(
            crate::api::PadVal(&(d.year), 4),
            crate::api::PadVal(&(d.month), 2),
            crate::api::PadVal(&(d.day), 2)
        );
        let dtend = crate::api::sbuf!(
            crate::api::PadVal(&(end.year), 4),
            crate::api::PadVal(&(end.month), 2),
            crate::api::PadVal(&(end.day), 2)
        );
        let uid = crate::api::fmt_suf(&(sanitize_ics_uid(&ev.key)), "@monarr.local");

        let mut summary_raw = ev.display_title.clone();
        if let Some(code) = &ev.episode_code {
            summary_raw.push(' ');
            summary_raw.push_str(code);
        }
        if let Some(ep) = &ev.episode_title {
            summary_raw.push_str(" - ");
            summary_raw.push_str(ep);
        } else if let Some(ms) = &ev.milestone_label {
            summary_raw.push_str(" (");
            summary_raw.push_str(ms);
            summary_raw.push(')');
        }

        let mut desc_parts: Vec<String> =
            vec![crate::api::fmt_pre("Status: ", &(ev.status.label()))];
        if let Some(hm) = &ev.local_hm {
            desc_parts.push(crate::api::fmt_pre("Time: ", &(hm)));
        }
        if !ev.network.is_empty() {
            desc_parts.push(crate::api::fmt_pre("Network: ", &(ev.network)));
        }
        if !ev.quality_profile.is_empty() {
            desc_parts.push(crate::api::fmt_pre("Profile: ", &(ev.quality_profile)));
        }
        if !ev.overview.is_empty() {
            desc_parts.push(ev.overview.clone());
        }
        let desc_raw = desc_parts.join("\n");

        out.push_str("BEGIN:VEVENT\r\n");
        out.push_str(&crate::api::fmt_wrap("UID:", &(uid), "\r\n"));
        out.push_str(&crate::api::fmt_wrap(
            "DTSTART;VALUE=DATE:",
            &(dtstart),
            "\r\n",
        ));
        out.push_str(&crate::api::fmt_wrap("DTEND;VALUE=DATE:", &(dtend), "\r\n"));
        out.push_str(&crate::api::fmt_wrap(
            "SUMMARY:",
            &(escape_ics_text(&summary_raw)),
            "\r\n",
        ));
        out.push_str(&crate::api::fmt_wrap(
            "DESCRIPTION:",
            &(escape_ics_text(&desc_raw)),
            "\r\n",
        ));
        out.push_str("END:VEVENT\r\n");
    }
    out.push_str("END:VCALENDAR\r\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_lite::json;

    #[test]
    fn leap_years_and_days_in_month() {
        assert!(!CalDate::is_leap_year(1900));
        assert!(CalDate::is_leap_year(2000));
        assert!(CalDate::is_leap_year(2024));
        assert!(!CalDate::is_leap_year(2026));

        assert_eq!(CalDate::days_in_month(1900, 2), 28);
        assert_eq!(CalDate::days_in_month(2000, 2), 29);
        assert_eq!(CalDate::days_in_month(2024, 2), 29);
        assert_eq!(CalDate::days_in_month(2026, 2), 28);

        assert!(CalDate::new(1900, 2, 29).is_none());
        assert!(CalDate::new(2000, 2, 29).is_some());
        assert!(CalDate::new(2024, 2, 29).is_some());
        assert!(CalDate::new(2026, 2, 29).is_none());
        assert!(CalDate::new(2026, 13, 1).is_none());
        assert!(CalDate::new(2026, 0, 1).is_none());
    }

    #[test]
    fn civil_date_roundtrip_and_weekdays() {
        let epoch = CalDate::new(1970, 1, 1).unwrap();
        assert_eq!(epoch.to_days(), 0);
        assert_eq!(CalDate::from_days(0), epoch);
        assert_eq!(epoch.weekday_sun0(), 4); // Thursday
        assert!(!epoch.is_weekend());

        let sun = CalDate::new(2026, 12, 6).unwrap();
        assert_eq!(sun.weekday_sun0(), 0);
        assert_eq!(sun.weekday_full(), "Sunday");
        assert_eq!(sun.weekday_short(), "Sun");
        assert!(sun.is_weekend());

        let sat = CalDate::new(2026, 12, 5).unwrap();
        assert_eq!(sat.weekday_sun0(), 6);
        assert!(sat.is_weekend());

        for offset in -2000..=2000 {
            let d = sun.add_days(offset);
            assert_eq!(CalDate::from_days(d.to_days()), d);
        }
    }

    #[test]
    fn parse_iso_and_add_months_clamping() {
        assert_eq!(
            CalDate::parse_iso("2026-12-06T21:00:00Z"),
            CalDate::new(2026, 12, 6)
        );
        assert_eq!(
            CalDate::parse_iso("  2024-02-29  "),
            CalDate::new(2024, 2, 29)
        );
        assert_eq!(CalDate::parse_iso("2026-02-29"), None);
        assert_eq!(CalDate::parse_iso("2026-12"), None);
        assert_eq!(CalDate::parse_iso("not-a-date!!"), None);

        let jan31 = CalDate::new(2024, 1, 31).unwrap();
        assert_eq!(jan31.add_months(1), CalDate::new(2024, 2, 29).unwrap());
        assert_eq!(jan31.add_months(13), CalDate::new(2025, 2, 28).unwrap());
        assert_eq!(jan31.add_months(-1), CalDate::new(2023, 12, 31).unwrap());
        assert_eq!(
            CalDate::new(2026, 12, 15).unwrap().add_months(1),
            CalDate::new(2027, 1, 15).unwrap()
        );
    }

    #[test]
    fn relative_labels_and_month_names() {
        let today = CalDate::new(2026, 12, 6).unwrap();
        assert_eq!(today.month_name(), "December");
        assert_eq!(today.month_short(), "Dec");
        assert_eq!(today.relative_label(today), "Today");
        assert_eq!(today.add_days(1).relative_label(today), "Tomorrow");
        assert_eq!(today.add_days(-1).relative_label(today), "Yesterday");
        assert_eq!(today.add_days(5).relative_label(today), "In 5 days");
        assert_eq!(today.add_days(-3).relative_label(today), "3 days ago");
    }

    #[test]
    fn month_grid_days_35_vs_42_and_dec_jan_boundary() {
        // May 2026 starts on Friday (5): Sun-start needs 5+31=36 -> 42 cells; Mon-start needs 4+31=35 -> 35 cells.
        let may_sun = month_grid_days(2026, 5, WeekStart::Sunday);
        assert_eq!(may_sun.len(), 42);
        assert_eq!(may_sun[0].weekday_sun0(), 0);
        assert_eq!(may_sun[0], CalDate::new(2026, 4, 26).unwrap());
        assert_eq!(may_sun[41], CalDate::new(2026, 6, 6).unwrap());

        let may_mon = month_grid_days(2026, 5, WeekStart::Monday);
        assert_eq!(may_mon.len(), 35);
        assert_eq!(may_mon[0].weekday_sun0(), 1);
        assert_eq!(may_mon[0], CalDate::new(2026, 4, 27).unwrap());
        assert_eq!(may_mon[34], CalDate::new(2026, 5, 31).unwrap());

        // Dec 2026 crosses Dec/Jan year boundary cleanly.
        let dec_sun = month_grid_days(2026, 12, WeekStart::Sunday);
        assert_eq!(dec_sun.len(), 35);
        assert_eq!(dec_sun[0], CalDate::new(2026, 11, 29).unwrap());
        assert_eq!(dec_sun[34], CalDate::new(2027, 1, 2).unwrap());
        for pair in dec_sun.windows(2) {
            assert_eq!(pair[1].to_days() - pair[0].to_days(), 1);
        }

        let dec_mon = month_grid_days(2026, 12, WeekStart::Monday);
        assert_eq!(dec_mon.len(), 35);
        assert_eq!(dec_mon[0], CalDate::new(2026, 11, 30).unwrap());
        assert_eq!(dec_mon[34], CalDate::new(2027, 1, 3).unwrap());
    }

    #[test]
    fn week_days_and_headers_sun_and_mon_start() {
        let anchor = CalDate::new(2026, 12, 6).unwrap(); // Sunday
        let sun_week = week_days(anchor, WeekStart::Sunday);
        assert_eq!(sun_week[0], CalDate::new(2026, 12, 6).unwrap());
        assert_eq!(sun_week[6], CalDate::new(2026, 12, 12).unwrap());

        let mon_week = week_days(anchor, WeekStart::Monday);
        assert_eq!(mon_week[0], CalDate::new(2026, 11, 30).unwrap());
        assert_eq!(mon_week[6], CalDate::new(2026, 12, 6).unwrap());
        assert!(mon_week.contains(&anchor));

        assert_eq!(weekday_headers(WeekStart::Sunday)[0], "Sun");
        assert_eq!(weekday_headers(WeekStart::Monday)[0], "Mon");
        assert_eq!(WeekStart::Sunday.toggle(), WeekStart::Monday);
        assert_eq!(WeekStart::from_str("mon"), WeekStart::Monday);
        assert_eq!(WeekStart::from_str("sunday"), WeekStart::Sunday);
    }

    #[test]
    fn event_status_classification_all_six_states() {
        let today = CalDate::new(2026, 12, 6).unwrap();

        let missing = parse_calendar_event(
            &json!({
                "kind": "tv",
                "series_title": "Past Show",
                "title": "Episode One",
                "season": 1,
                "episode": 1,
                "release_date": "2026-12-01",
                "monitored": true,
                "has_file": false,
                "source": "library"
            }),
            today,
            false,
        );
        assert_eq!(missing.status, EventStatus::Missing);
        assert_eq!(missing.status.symbol(), "!");
        assert_eq!(missing.status.badge_tone(), "danger");
        assert_eq!(missing.premiere_tag, Some("NEW"));

        let airing_today = parse_calendar_event(
            &json!({
                "kind": "tv",
                "series_title": "Live Show",
                "title": "Tonight",
                "season": 2,
                "episode": 1,
                "release_date": "2026-12-06",
                "air_date_utc": "2026-12-06T21:00:00Z",
                "source": "library"
            }),
            today,
            false,
        );
        assert_eq!(airing_today.status, EventStatus::AiringToday);
        assert_eq!(airing_today.status.symbol(), "●");
        assert_eq!(airing_today.premiere_tag, Some("RET"));
        assert_eq!(airing_today.local_hm.as_deref(), Some("21:00"));
        assert!(airing_today.monitored);

        let scheduled = parse_calendar_event(
            &json!({
                "kind": "movie",
                "event_type": "in_cinemas",
                "title": "Future Film",
                "release_date": "2026-12-20",
                "studio": "bfont color=\"#666666\"A24",
                "flags": ["finale"],
                "source": "library"
            }),
            today,
            false,
        );
        assert_eq!(scheduled.status, EventStatus::Scheduled);
        assert_eq!(scheduled.status.symbol(), "○");
        assert_eq!(scheduled.network, "A24");
        assert_eq!(scheduled.milestone_label.as_deref(), Some("In Cinemas"));
        assert_eq!(scheduled.premiere_tag, Some("FIN"));

        let downloaded = parse_calendar_event(
            &json!({
                "kind": "tv",
                "series_title": "Done Show",
                "release_date": "2026-12-01",
                "has_file": true,
                "monitored": false,
                "source": "library"
            }),
            today,
            false,
        );
        assert_eq!(downloaded.status, EventStatus::Downloaded);
        assert_eq!(downloaded.status.symbol(), "✓");

        let radar = parse_calendar_event(
            &json!({
                "kind": "tv",
                "title_id": "t-1",
                "series_title": "Radar Series",
                "release_date": "2026-12-10",
                "source": "horizon",
                "in_library": false,
                "heat_score": 92
            }),
            today,
            false,
        );
        assert_eq!(radar.status, EventStatus::Radar);
        assert_eq!(radar.status.symbol(), "✦");
        assert!(radar.is_radar);
        assert!(!radar.in_library);

        let unmonitored = parse_calendar_event(
            &json!({
                "kind": "tv",
                "series_title": "Muted Show",
                "release_date": "2026-12-02",
                "monitored": false,
                "has_file": false,
                "source": "library"
            }),
            today,
            false,
        );
        assert_eq!(unmonitored.status, EventStatus::Unmonitored);
        assert_eq!(unmonitored.status.symbol(), "◌");
    }

    #[test]
    fn safe_poster_url_allows_only_safe_schemes() {
        assert_eq!(
            safe_poster_url("  /api/v1/artwork/123  "),
            Some("/api/v1/artwork/123".to_string())
        );
        assert_eq!(
            safe_poster_url("https://image.tmdb.org/t/p/w500/abc.jpg"),
            Some("https://image.tmdb.org/t/p/w500/abc.jpg".to_string())
        );
        assert_eq!(
            safe_poster_url("http://localhost:8787/poster.png"),
            Some("http://localhost:8787/poster.png".to_string())
        );
        assert_eq!(safe_poster_url("javascript:alert(1)"), None);
        assert_eq!(safe_poster_url("JAVASCRIPT:alert(1)"), None);
        assert_eq!(safe_poster_url("data:text/html,<script>"), None);
        assert_eq!(safe_poster_url("//evil.example/x.png"), None);
        assert_eq!(safe_poster_url("   "), None);
    }

    #[test]
    fn ics_escaping_and_valarm_injection_prevention() {
        let raw = "Show; Part, 1\\2\r\nBEGIN:VALARM\nACTION:PROCEDURE\nEND:VALARM";
        let escaped = escape_ics_text(raw);
        assert!(!escaped.contains('\r'));
        assert!(!escaped.contains('\n'));
        assert_eq!(
            escaped,
            "Show\\; Part\\, 1\\\\2\\nBEGIN:VALARM\\nACTION:PROCEDURE\\nEND:VALARM"
        );

        let today = CalDate::new(2026, 12, 6).unwrap();
        let ev = parse_calendar_event(
            &json!({
                "node_id": "ep-1\r\nBAD",
                "kind": "tv",
                "series_title": "Title\nBEGIN:VALARM",
                "title": "Ep; 1, Two",
                "season": 1,
                "episode": 2,
                "release_date": "2026-12-06",
                "overview": "Line1\r\nLine2"
            }),
            today,
            false,
        );
        let undated = parse_calendar_event(&json!({ "title": "No Date" }), today, false);
        let ics = build_ics_feed(&[ev, undated]);
        assert!(ics.contains("DTSTART;VALUE=DATE:20261206\r\n"));
        assert!(ics.contains("DTEND;VALUE=DATE:20261207\r\n"));
        assert!(ics.contains("SUMMARY:Title\\nBEGIN:VALARM S01E02 - Ep\\; 1\\, Two\r\n"));
        assert!(!ics.contains("\nBEGIN:VALARM"));
        assert!(!ics.contains("No Date"));
    }

    #[test]
    fn filter_events_by_kind_status_and_query() {
        let today = CalDate::new(2026, 12, 6).unwrap();
        let items = vec![
            parse_calendar_event(
                &json!({ "node_id": "1", "kind": "tv", "series_title": "Severance", "title": "Cold Harbor", "season": 2, "episode": 1, "release_date": "2026-12-01", "has_file": false }),
                today,
                false,
            ),
            parse_calendar_event(
                &json!({ "node_id": "2", "kind": "tv", "series_title": "Andor", "release_date": "2026-12-06", "has_file": true }),
                today,
                false,
            ),
            parse_calendar_event(
                &json!({ "catalog_item_id": "m1", "kind": "movie", "title": "Dune", "event_type": "digital_release", "release_date": "2026-12-12" }),
                today,
                false,
            ),
            parse_calendar_event(
                &json!({ "title_id": "h1", "kind": "movie", "title": "Horizon Film", "release_date": "2026-12-15", "source": "horizon", "in_library": false }),
                today,
                false,
            ),
        ];

        assert_eq!(
            filter_events(&items, KindFilter::Tv, StatusFilter::All, "").len(),
            2
        );
        assert_eq!(
            filter_events(&items, KindFilter::Movie, StatusFilter::All, "").len(),
            2
        );
        assert_eq!(
            filter_events(&items, KindFilter::All, StatusFilter::Missing, "").len(),
            1
        );
        assert_eq!(
            filter_events(&items, KindFilter::All, StatusFilter::Downloaded, "").len(),
            1
        );
        assert_eq!(
            filter_events(&items, KindFilter::All, StatusFilter::Upcoming, "").len(),
            1
        );
        assert_eq!(
            filter_events(&items, KindFilter::All, StatusFilter::Radar, "").len(),
            1
        );
        let q_res = filter_events(&items, KindFilter::All, StatusFilter::All, "s02e01");
        assert_eq!(q_res.len(), 1);
        assert_eq!(q_res[0].display_title, "Severance");
    }

    #[test]
    fn sort_day_events_orders_by_status_time_and_heat() {
        let today = CalDate::new(2026, 12, 6).unwrap();
        let mut events = vec![
            parse_calendar_event(
                &json!({ "title_id": "r-low", "kind": "tv", "series_title": "Low Heat", "release_date": "2026-12-06", "source": "horizon", "in_library": false, "heat_score": 20 }),
                today,
                false,
            ),
            parse_calendar_event(
                &json!({ "title_id": "r-high", "kind": "tv", "series_title": "High Heat", "release_date": "2026-12-06", "source": "horizon", "in_library": false, "heat_score": 95 }),
                today,
                false,
            ),
            parse_calendar_event(
                &json!({ "node_id": "d1", "kind": "tv", "series_title": "Downloaded", "release_date": "2026-12-06", "has_file": true }),
                today,
                false,
            ),
            parse_calendar_event(
                &json!({ "node_id": "a2", "kind": "tv", "series_title": "Late Show", "release_date": "2026-12-06", "air_date_utc": "2026-12-06T22:00:00Z" }),
                today,
                false,
            ),
            parse_calendar_event(
                &json!({ "node_id": "a1", "kind": "tv", "series_title": "Early Show", "release_date": "2026-12-06", "air_date_utc": "2026-12-06T19:00:00Z" }),
                today,
                false,
            ),
            parse_calendar_event(
                &json!({ "node_id": "m1", "kind": "tv", "series_title": "Missed", "release_date": "2026-12-05" }),
                today,
                false,
            ),
        ];

        sort_day_events(&mut events);
        let titles: Vec<&str> = events.iter().map(|e| e.display_title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "Missed",
                "Early Show",
                "Late Show",
                "Downloaded",
                "High Heat",
                "Low Heat"
            ]
        );
    }

    #[test]
    fn parse_premieres_response_handles_horizon_card_view() {
        let today = CalDate::new(2026, 12, 6).unwrap();
        let payload = json!({
            "month": "2026-12",
            "month_label": "December 2026",
            "new_tv": [{
                "title_id": "t-new",
                "kind": "tv",
                "title": "New SciFi",
                "network": "Apple TV+",
                "heat_score": 88,
                "is_new_series": true,
                "in_library": false,
                "premiere_kind": "new_series",
                "season": 1,
                "episode": 1,
                "episode_title": "Genesis",
                "release_time_utc": "2026-12-10T08:00:00Z",
                "has_exact_time": true,
                "is_streaming": true,
                "source_count": 3,
                "rating": 8.4,
                "milestones": []
            }],
            "returning_tv": [{
                "title_id": "t-ret",
                "kind": "tv",
                "title": "Returning Drama",
                "heat_score": 70,
                "is_new_series": false,
                "in_library": true,
                "catalog_item_id": "cat-9",
                "premiere_kind": "returning_season",
                "season": 3,
                "episode": 1,
                "release_time_utc": "2026-12-12T00:00:00Z",
                "has_exact_time": false,
                "milestones": []
            }],
            "movies": [{
                "title_id": "m-1",
                "kind": "movie",
                "title": "Winter Blockbuster",
                "heat_score": 91,
                "in_library": false,
                "milestone": "theatrical",
                "release_time_utc": "2026-12-25T00:00:00Z",
                "has_exact_time": false,
                "milestones": []
            }]
        });

        let groups = parse_premieres_response(&payload, today);
        assert_eq!(groups.new_tv.len(), 1);
        assert_eq!(groups.new_tv[0].premiere_tag, Some("NEW"));
        assert_eq!(groups.new_tv[0].episode_code.as_deref(), Some("S01E01"));
        assert_eq!(groups.new_tv[0].episode_title.as_deref(), Some("Genesis"));
        assert_eq!(groups.new_tv[0].local_hm.as_deref(), Some("08:00"));
        assert!(groups.new_tv[0].is_streaming);

        assert_eq!(groups.returning_tv.len(), 1);
        assert!(groups.returning_tv[0].in_library);
        assert_eq!(
            groups.returning_tv[0].catalog_item_id.as_deref(),
            Some("cat-9")
        );
        assert_eq!(groups.returning_tv[0].local_hm, None);
        assert_eq!(groups.returning_tv[0].premiere_tag, Some("RET"));

        assert_eq!(groups.movies.len(), 1);
        assert_eq!(
            groups.movies[0].milestone_label.as_deref(),
            Some("Theatrical")
        );
        assert_eq!(groups.movies[0].date, CalDate::new(2026, 12, 25));
    }

    #[test]
    fn format_utc_to_local_hm_rejects_date_only_and_invalid() {
        assert_eq!(
            format_utc_to_local_hm("2026-12-06T19:45:00Z").as_deref(),
            Some("19:45")
        );
        assert_eq!(format_utc_to_local_hm("2026-12-06"), None);
        assert_eq!(format_utc_to_local_hm("bad-date-T12:00:00Z"), None);
        assert_eq!(format_utc_to_local_hm(""), None);
    }

    #[test]
    fn sanitize_overview_and_external_links_validate_inputs() {
        assert_eq!(sanitize_overview("PoGDesign countdown: 3 days"), "");
        assert_eq!(sanitize_overview("font/bbrbr"), "");
        assert_eq!(
            sanitize_overview("Rated R (via https://www.dvdsreleasedates.com/)"),
            ""
        );
        assert_eq!(
            sanitize_overview("BTN series (Continuing) — 10 torrents"),
            ""
        );
        assert_eq!(
            sanitize_overview("<p>Real plot summary.</p>"),
            "Real plot summary."
        );

        assert_eq!(valid_imdb_id("tt1234567").as_deref(), Some("tt1234567"));
        assert_eq!(valid_imdb_id("javascript:alert(1)"), None);
        assert_eq!(valid_imdb_id("ttabc"), None);

        let today = CalDate::new(2026, 12, 6).unwrap();
        let ev = parse_calendar_event(
            &json!({
                "kind": "tv",
                "title": "Sample Show",
                "year": 2026,
                "genre": "Drama, Sci-Fi",
                "imdb_id": "tt7654321",
                "tmdb_id": 100,
                "tvdb_id": 200,
                "tvmaze_id": 300,
                "is_new_series": true,
                "season": 1,
                "episode": 1,
                "release_date": "2026-12-10"
            }),
            today,
            true,
        );
        assert!(ev.is_series_premiere());
        assert!(!ev.is_season_premiere());
        let links = ev.external_links();
        assert_eq!(links.len(), 4);
        assert_eq!(links[0].1, "https://www.imdb.com/title/tt7654321/");
        assert_eq!(links[1].1, "https://www.themoviedb.org/tv/100");
        assert_eq!(links[2].1, "https://thetvdb.com/dereferrer/series/200");
        assert_eq!(links[3].1, "https://www.tvmaze.com/shows/300");

        let filtered = filter_events_with_premiere(
            &[ev],
            KindFilter::All,
            StatusFilter::All,
            PremiereFilter::Returning,
            "",
        );
        assert!(filtered.is_empty());
    }

    #[test]
    fn normalize_language_maps_codes_regions_and_unknowns() {
        assert_eq!(normalize_language("en"), "English");
        assert_eq!(normalize_language("en-US"), "English");
        assert_eq!(normalize_language("eng"), "English");
        assert_eq!(normalize_language("english"), "English");
        assert_eq!(normalize_language("zh-CN"), "Chinese");
        assert_eq!(normalize_language("cmn"), "Chinese");
        assert_eq!(normalize_language("ja"), "Japanese");
        assert_eq!(normalize_language("kor"), "Korean");
        assert_eq!(normalize_language("und"), "");
        assert_eq!(normalize_language("xx"), "");
        assert_eq!(normalize_language("unknown"), "");
        assert_eq!(normalize_language("  "), "");
        assert_eq!(normalize_language("pt-BR"), "Portuguese");
    }

    #[test]
    fn muted_sources_sanitize_dedup_and_bound() {
        let hostile = "iQIYI\r\n  iqiyi  \n\x00\x07Tencent QQ\n\n".to_string()
            + &"X".repeat(120)
            + "\n"
            + &(0..250)
                .map(|i| format!("Src{i}"))
                .collect::<Vec<_>>()
                .join("\n");
        let decoded = decode_muted_sources(&hostile);
        assert_eq!(decoded.len(), MAX_MUTED_SOURCES);
        assert!(decoded.iter().any(|s| s == "iQIYI"));
        assert!(decoded.iter().any(|s| s == "Tencent QQ"));
        assert!(
            decoded
                .iter()
                .all(|s| s.chars().count() <= MAX_MUTED_SOURCE_LEN
                    && !s.chars().any(char::is_control))
        );

        let set: BTreeSet<String> = ["Netflix", "netflix", "  HBO\t", ""]
            .into_iter()
            .map(str::to_string)
            .collect();
        let encoded = encode_muted_sources(&set);
        assert_eq!(encoded, "HBO\nNetflix");
        assert_eq!(decode_muted_sources(&encoded), vec!["HBO", "Netflix"]);

        // Also supports JSON array representation cleanly.
        assert_eq!(
            decode_muted_sources(r#"["Viki","viki","Mango TV"]"#),
            vec!["Mango TV", "Viki"]
        );
    }

    #[test]
    fn source_sorting_grouping_facets_and_language_filtering() {
        let today = CalDate::new(2026, 12, 6).unwrap();
        let mk = |id: &str,
                  title: &str,
                  net: &str,
                  lang: &str,
                  heat: i64,
                  rating: Option<f64>,
                  date: &str,
                  streaming: bool,
                  in_lib: bool| {
            let mut obj = json!({
                "title_id": id,
                "kind": "tv",
                "title": title,
                "network": net,
                "language": lang,
                "heat_score": heat,
                "release_date": date,
                "is_streaming": streaming,
                "in_library": in_lib,
                "source": "horizon"
            });
            if let Some(r) = rating {
                if let Value::Object(ref mut m) = obj {
                    m.insert(
                        "rating".into(),
                        Value::Number(crate::json_lite::Number::F64(r)),
                    );
                }
            }
            parse_calendar_event(&obj, today, !in_lib)
        };
        let events = vec![
            mk(
                "1",
                "Zeta EN",
                "Netflix",
                "en",
                80,
                Some(7.5),
                "2026-12-03",
                true,
                false,
            ),
            mk(
                "2",
                "Alpha IT",
                "Netflix",
                "it",
                85,
                Some(6.0),
                "2026-12-02",
                true,
                false,
            ),
            mk(
                "3",
                "Drama ZH",
                "iQIYI",
                "zh",
                92,
                Some(9.2),
                "2026-12-02",
                true,
                false,
            ),
            mk(
                "4",
                "Show KO",
                "Viki",
                "ko",
                66,
                Some(8.1),
                "2026-12-05",
                true,
                false,
            ),
            mk(
                "5",
                "Mystery Show",
                "",
                "",
                50,
                None,
                "2026-12-01",
                false,
                false,
            ),
            mk(
                "6",
                "My Library Show",
                "iQIYI",
                "zh",
                40,
                Some(7.0),
                "2026-12-04",
                true,
                true,
            ),
        ];

        let facets = compute_source_facets(&events);
        let netflix = facets.iter().find(|f| f.key == "netflix").unwrap();
        assert!(!netflix.all_non_english);
        assert!(netflix.named);
        assert_eq!(netflix.total, 2);
        let iqiyi = facets.iter().find(|f| f.key == "iqiyi").unwrap();
        assert!(iqiyi.all_non_english);
        let unspec = facets.iter().find(|f| f.key == "unspecified").unwrap();
        assert!(!unspec.named);
        assert!(!unspec.all_non_english);

        let lang_sum = compute_language_summary(&events);
        assert_eq!(lang_sum.total, 6);
        assert_eq!(lang_sum.english, 1);
        assert_eq!(lang_sum.untagged, 1);
        assert_eq!(lang_sum.english_plus_untagged, 2);

        let mut by_src = events.clone();
        sort_premiere_events(&mut by_src, PremiereSort::SourceAsc);
        let src_labels: Vec<&str> = by_src.iter().map(|e| e.source_label()).collect();
        assert_eq!(
            src_labels,
            vec![
                "iQIYI",
                "iQIYI",
                "Netflix",
                "Netflix",
                "Viki",
                "Unspecified"
            ]
        );

        let grouped = group_premieres_by_source(&events);
        let group_names: Vec<&str> = grouped.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(group_names, vec!["iQIYI", "Netflix", "Viki", "Unspecified"]);
        assert_eq!(grouped[1].1[0].display_title, "Alpha IT");
        assert_eq!(grouped[1].1[1].display_title, "Zeta EN");

        assert_eq!(
            PremiereSort::from_str("lang_group"),
            PremiereSort::LangGroup
        );
        assert_eq!(
            PremiereSort::from_str("group_lang"),
            PremiereSort::LangGroup
        );
        assert_eq!(PremiereSort::LangGroup.as_str(), "lang_group");
        assert_eq!(PremiereSort::from_str("lang_asc"), PremiereSort::LangAsc);
        assert_eq!(PremiereSort::from_str("lang"), PremiereSort::LangAsc);
        assert_eq!(PremiereSort::from_str("language"), PremiereSort::LangAsc);
        assert_eq!(PremiereSort::LangAsc.as_str(), "lang_asc");

        let mut by_lang = events.clone();
        sort_premiere_events(&mut by_lang, PremiereSort::LangAsc);
        let lang_order: Vec<&str> = by_lang
            .iter()
            .map(|e| {
                if e.language.is_empty() {
                    "Untagged"
                } else {
                    e.language.as_str()
                }
            })
            .collect();
        assert_eq!(
            lang_order,
            vec!["English", "Chinese", "Chinese", "Italian", "Korean", "Untagged"]
        );
        // Within Chinese, both are iQIYI, ordered by heat desc (92 before 40).
        assert_eq!(by_lang[1].display_title, "Drama ZH");
        assert_eq!(by_lang[2].display_title, "My Library Show");

        let by_lang_groups = group_premieres_by_language(&events);
        let lang_group_names: Vec<&str> = by_lang_groups.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(
            lang_group_names,
            vec!["English", "Chinese", "Italian", "Korean", "Untagged"]
        );
        // Within Chinese group, ordered by date asc (Dec 2 before Dec 4).
        assert_eq!(by_lang_groups[1].1[0].display_title, "Drama ZH");
        assert_eq!(by_lang_groups[1].1[1].display_title, "My Library Show");

        let mut by_rating = events.clone();
        sort_premiere_events(&mut by_rating, PremiereSort::Rating);
        assert_eq!(by_rating[0].display_title, "Drama ZH");
        assert_eq!(by_rating.last().unwrap().display_title, "Mystery Show");

        let muted: BTreeSet<String> = ["iqiyi".to_string()].into_iter().collect();
        let en_untagged = filter_premiere_list(
            &events,
            &LanguageFilter::EnglishPlusUntagged,
            "",
            &muted,
            "",
        );
        assert_eq!(en_untagged.len(), 2);
        let en_only = filter_premiere_list(&events, &LanguageFilter::EnglishOnly, "", &muted, "");
        assert_eq!(en_only.len(), 1);
        assert_eq!(en_only[0].display_title, "Zeta EN");

        // Explicit focus overrides mute so [Only] works even on muted sources.
        let focused = filter_premiere_list(&events, &LanguageFilter::All, "iQIYI", &muted, "");
        assert_eq!(focused.len(), 2);

        // Month/Week/Agenda preserves in_library items even if their source is muted / non-English.
        let cal = filter_calendar_events(
            &events,
            KindFilter::All,
            StatusFilter::All,
            PremiereFilter::All,
            "",
            &LanguageFilter::EnglishOnly,
            &muted,
        );
        let cal_titles: Vec<&str> = cal.iter().map(|e| e.display_title.as_str()).collect();
        assert_eq!(cal_titles, vec!["Zeta EN", "My Library Show"]);
    }
}
