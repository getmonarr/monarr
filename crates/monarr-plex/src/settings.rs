//! The configured server only. Plex's /:/prefs document also contains settings
//! that confer network access or expose secrets. Never serialize the raw data.
use crate::{PlexClient, PlexEngine};
use monarr_core::{MonarrError, Result};
use serde_json::{json, Map, Value};
use std::{collections::BTreeMap, future::Future, sync::atomic::Ordering};

#[derive(Clone, Copy)]
enum Kind {
    Boolean,
    Number(i64, i64),
    Choice(&'static [&'static str]),
}

fn kind(key: &str) -> Option<Kind> {
    match key {
        "FSEventLibraryPartialScanEnabled"
        | "FSEventLibraryUpdatesEnabled"
        | "ScannerLowPriority"
        | "ScheduledLibraryUpdatesEnabled"
        | "WatchMusicSections"
        | "ButlerTaskDeepMediaAnalysis"
        | "ButlerTaskOptimizeDatabase"
        | "ButlerTaskRefreshEpgGuides"
        | "ButlerTaskRefreshLibraries"
        | "ButlerTaskRefreshLocalMedia"
        | "ButlerTaskRefreshPeriodicMetadata"
        | "ButlerTaskUpgradeMediaAnalysis"
        | "ButlerTaskGenerateMediaIndexFiles"
        | "CinemaTrailersFromBluRay"
        | "CinemaTrailersFromLibrary"
        | "CinemaTrailersFromTheater"
        | "HardwareAcceleratedCodecs"
        | "HardwareAcceleratedEncoders"
        | "TranscoderCanOnlyRemuxVideo"
        | "TranscoderToneMapping"
        | "GenerateIndexFilesDuringAnalysis" => Some(Kind::Boolean),
        "ScheduledLibraryUpdateInterval" => Some(Kind::Number(900, 86_400)),
        "CinemaTrailersType" => Some(Kind::Number(0, 1)),
        "ButlerStartHour" | "ButlerEndHour" => Some(Kind::Number(0, 23)),
        "OnDeckWindow" => Some(Kind::Number(1, 520)),
        "LibraryVideoPlayedAtBehaviour" => Some(Kind::Choice(&["0", "1", "2", "3"])),
        "TranscodeCountLimit" => Some(Kind::Number(0, 128)),
        "TranscoderThrottleBuffer" => Some(Kind::Number(1, 3600)),
        "TranscoderQuality" => Some(Kind::Number(0, 3)),
        "GenerateBIFBehavior"
        | "GenerateChapterThumbBehavior"
        | "GenerateIntroMarkerBehavior"
        | "GenerateCreditsMarkerBehavior"
        | "GenerateAdMarkerBehavior" => Some(Kind::Choice(&["never", "scheduled", "asap"])),
        "TranscoderH264BackgroundPreset" => Some(Kind::Choice(&[
            "ultrafast",
            "superfast",
            "veryfast",
            "faster",
            "fast",
            "medium",
            "slow",
            "slower",
            "veryslow",
        ])),
        _ => None,
    }
}

impl Kind {
    fn normalize(self, v: &Value, wire: bool) -> Option<Value> {
        match self {
            Self::Boolean => {
                if let Some(b) = v.as_bool() {
                    return Some(json!(b));
                }
                if !wire {
                    return None;
                }
                match v {
                    _ if v == 1 || v == "1" || v == "true" => Some(json!(true)),
                    _ if v == 0 || v == "0" || v == "false" => Some(json!(false)),
                    _ => None,
                }
            }
            Self::Number(min, max) => {
                let n = v
                    .as_i64()
                    .or_else(|| if wire { v.as_str()?.parse().ok() } else { None })?;
                (min..=max).contains(&n).then(|| json!(n))
            }
            Self::Choice(choices) => choices.contains(&v.as_str()?).then(|| v.clone()),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Boolean => "bool",
            Self::Number(..) => "int",
            Self::Choice(..) => "text",
        }
    }
}

fn blocked() -> MonarrError {
    MonarrError::Policy(
        "Plex preference is protected, unavailable, or outside its supported range".into(),
    )
}

fn setting_map(data: &Value) -> Result<BTreeMap<String, Value>> {
    let rows = data
        .pointer("/MediaContainer/Setting")
        .and_then(Value::as_array)
        .ok_or_else(blocked)?;
    let mut result = BTreeMap::new();
    let mut seen = std::collections::HashSet::new();
    for row in rows {
        let Some(id) = row["id"].as_str() else {
            continue;
        };
        let Some(kind) = kind(id) else {
            continue;
        };
        if !seen.insert(id) {
            return Err(blocked());
        }
        if row["type"] != kind.name()
            || [
                "hidden",
                "protected",
                "secret",
                "readonly",
                "readOnly",
                "disabled",
            ]
            .iter()
            .any(|k| {
                row.get(k)
                    .is_some_and(|v| v != false && v != "false" && v != 0 && v != "0")
            })
            || row.get("Limitation").is_some()
        {
            continue;
        }
        let Some(value) = kind.normalize(&row["value"], true) else {
            continue;
        };
        let mut info = json!({"value":value, "type":kind.name()});
        if let Kind::Number(min, max) = kind {
            info["minimum"] = json!(min);
            info["maximum"] = json!(max);
        }
        let mut choices = match kind {
            Kind::Choice(allowed) => allowed.iter().map(|s| json!(s)).collect::<Vec<_>>(),
            _ if id == "ScheduledLibraryUpdateInterval" => {
                vec![900, 1800, 3600, 7200, 21600, 43200, 86400]
                    .into_iter()
                    .map(Value::from)
                    .collect()
            }
            _ => vec![],
        };
        if let Some(raw) = row.get("enumValues").filter(|v| !v.is_null() && *v != "") {
            let Some(raw) = raw.as_str() else {
                continue;
            };
            let advertised: Vec<_> = raw
                .split('|')
                .filter_map(|pair| kind.normalize(&json!(pair.split(':').next()?), true))
                .collect();
            if choices.is_empty() {
                choices = advertised;
            } else {
                choices.retain(|v| advertised.contains(v));
            }
            if choices.is_empty() {
                continue;
            }
        }
        if !choices.is_empty() {
            info["choices"] = json!(choices);
        }
        result.insert(id.to_string(), info);
    }
    Ok(result)
}

async fn snapshot(
    client: &PlexClient,
    machine: Option<&str>,
) -> Result<(String, BTreeMap<String, Value>)> {
    let id = client
        .identity()
        .await
        .map_err(|_| MonarrError::Policy("Plex identity unavailable".into()))?
        .machine_identifier;
    if id.trim().is_empty() || machine.is_some_and(|m| m != id) {
        return Err(MonarrError::Policy("Plex server identity changed".into()));
    }
    let settings = setting_map(&client.read_preferences().await?)?;
    Ok((id, settings))
}

fn checked_query(
    settings: &BTreeMap<String, Value>,
    changes: &Map<String, Value>,
) -> Result<String> {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    for (key, v) in changes {
        let current = settings.get(key).ok_or_else(blocked)?;
        let value = kind(key)
            .and_then(|k| k.normalize(v, false))
            .ok_or_else(blocked)?;
        if current["choices"]
            .as_array()
            .is_some_and(|allowed| !allowed.contains(&value))
        {
            return Err(blocked());
        }
        if current["value"] == value {
            continue;
        }
        let wire = match value {
            Value::Bool(b) => u8::from(b).to_string(),
            Value::Number(n) => n.to_string(),
            Value::String(s) => s,
            _ => return Err(blocked()),
        };
        query.append_pair(key, &wire);
    }
    Ok(query.finish())
}

impl PlexEngine {
    pub async fn server_settings<F, Fut>(
        &self,
        changes: Value,
        expected_revision: Option<&str>,
        before_write: F,
    ) -> Result<Value>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let patch = changes.as_object().ok_or_else(blocked)?;
        if patch.keys().any(|id| kind(id).is_none())
            || (expected_revision.is_some() && patch.is_empty())
        {
            return Err(blocked());
        }
        let _guard = self.settings_writer.lock().await;
        let generation = self.reader_generation.load(Ordering::Acquire);
        let cfg = self.current_config();
        if !cfg.enabled {
            return Err(MonarrError::Policy("Plex server disabled".into()));
        }
        let client = self
            .client_for(&cfg)
            .map_err(|_| MonarrError::Config("Plex connection must be configured".into()))?;
        // The configured base may include a reverse-proxy path, but never a
        // query or fragment that would absorb the fixed /:/prefs endpoint.
        let base = url::Url::parse(client.base_url()).map_err(|_| blocked())?;
        if !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err(MonarrError::Config(
                "Plex settings require a server URL without embedded credentials, query or fragment".into(),
            ));
        }
        let (id, settings) =
            snapshot(&client, cfg.machine_id.as_deref().filter(|x| !x.is_empty())).await?;
        let query = checked_query(&settings, patch)?;
        // Stable ordered data only. No owner tokens or preference labels enter a preview.
        let scope = serde_json::to_vec(&(client.base_url(), generation, &id, &settings, patch))
            .map_err(|_| blocked())?;
        let revision = monarr_core::usenet_job_id("plex-settings", &scope);
        if let Some(expected) = expected_revision {
            if expected != revision || generation != self.reader_generation.load(Ordering::Acquire)
            {
                return Err(MonarrError::Policy(
                    "Plex server or settings changed, preview again".into(),
                ));
            }
            if !query.is_empty() {
                before_write().await?;
                if generation != self.reader_generation.load(Ordering::Acquire) {
                    return Err(blocked());
                }
                client.put_preferences(&query).await?;
            }
            let verify_error = || {
                MonarrError::Network(
                    "Plex settings readback did not confirm all changes. Inspect before retrying"
                        .into(),
                )
            };
            let (_, observed) = snapshot(&client, Some(&id))
                .await
                .map_err(|_| verify_error())?;
            if generation != self.reader_generation.load(Ordering::Acquire)
                || patch
                    .iter()
                    .any(|(k, v)| observed.get(k).is_none_or(|row| row["value"] != *v))
            {
                return Err(verify_error());
            }
            return Ok(
                json!({"verified":true,"changed":!query.is_empty(),"values":patch,"dry_run":false}),
            );
        }
        Ok(
            json!({"settings":settings, "changes":patch, "would_change":!query.is_empty(),
            "revision":revision,"dry_run":true}),
        )
    }
}
