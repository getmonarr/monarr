//! A background link is a renewable association, separate from user-selected
//! external IDs. It never marks the series YouTube-only or subscribes to a feed.
//! The stored record can restrict a search. A grab needs fresh publisher proof.
use super::*;
use monarr_scoring::Language;

const PREFIX: &str = "tv.youtube.automatic.";
const LIFETIME: i64 = 86400;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AutomaticLink {
    pub channel_id: String,
    pub language: String,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Preference {
    Language(String),
    Original,
    LocalizedTitle,
}

impl Preference {
    fn resolve(title: &str, profile: Option<Language>) -> Option<Self> {
        let (base, edition) = split_locale(title);
        // Never treat production-country tags or unsupported profile
        // variants as a language. A contradictory profile needs review.
        if base != title && edition.is_none() {
            return None;
        }
        let profile = match profile {
            Some(Language::Any) | None => None,
            Some(Language::Original) if edition.is_none() => return Some(Self::Original),
            Some(
                Language::Original
                | Language::Multi
                | Language::Unknown
                | Language::SpanishLatino
                | Language::PortugueseBrazil
                | Language::Flemish,
            ) => return None,
            Some(lang) => Some(lang.iso_two_letter()),
        };
        if edition.as_deref().zip(profile).is_some_and(|(a, b)| a != b) {
            return None;
        }
        match edition.as_deref().or(profile) {
            Some(code) if wanted::supported_audio_language(code) => {
                Some(Self::Language(code.into()))
            }
            Some(_) => None,
            None => Some(Self::LocalizedTitle),
        }
    }

    fn select<'a>(&self, title: &str, rows: &'a [Candidate]) -> Option<&'a Candidate> {
        let normalized = words(title);
        let mut matches = rows.iter().filter(|c| match self {
            Self::Language(code) => c.lang == *code,
            Self::Original => c.original,
            Self::LocalizedTitle => !c.name.is_empty() && channel_name(&c.name) == normalized,
        });
        let row = matches.next()?;
        // Even an exact localized title cannot break a regional edition tie.
        if matches.next().is_some()
            || !wanted::supported_audio_language(&row.lang)
            || rows
                .iter()
                .any(|other| other.id != row.id && other.lang == row.lang)
        {
            return None;
        }
        Some(row)
    }
}

struct Target {
    ids: Identity,
    preference: Preference,
    // Bind the association to the original catalog record even if an ID is reused.
    identity: Value,
}

fn key(id: &str) -> String {
    format!("{PREFIX}{id}")
}

impl YouTubeEngine {
    async fn automatic_target(&self, item: &CatalogItem) -> Result<Option<Target>> {
        if item.kind != MediaKind::Tv
            || !item.monitored
            || matches!(item.status.as_str(), "unmonitored" | "retired")
        {
            return Ok(None);
        }
        let external = self.db.list_external_ids(&item.id).await?;
        if !official_channels(item, &external)?.is_empty() {
            return Ok(None);
        }
        // An adjacent directory may help Interactive Search, never enrollment.
        let ids = identity::series_ids(item, &external)?;
        if !ids.contains_key("P4835") && !ids.contains_key("P8600") {
            return Ok(None);
        }
        // Read an explicit language only. The general quality resolver can
        // synthesize an English preset for a missing or malformed profile.
        let requested = item.quality_profile.trim();
        let profile =
            monarr_scoring::resolve_quality_profile_identifier(&self.db, MediaKind::Tv, requested)
                .await?;
        let language = if let Some(row) = profile {
            let Some(profile) = self
                .db
                .get_quality_profile_by_name(MediaKind::Tv, &row.id)
                .await?
                .filter(|p| p.id == row.id && p.profile_json.is_object())
            else {
                return Ok(None);
            };
            let field = &profile.profile_json["language"];
            if field.is_null() {
                None
            } else if let Some(s) = field.as_str() {
                Some(Language::from_name(s))
            } else if let Some(n) = field["id"]
                .as_i64()
                .or_else(|| field.as_i64())
                .and_then(|n| i32::try_from(n).ok())
            {
                Some(Language::from_arr_id(n))
            } else {
                return Ok(None);
            }
        } else if requested.is_empty() || requested.eq_ignore_ascii_case("default") {
            None
        } else {
            // Do not infer a language when a specific profile cannot be read.
            return Ok(None);
        };
        let Some(preference) = Preference::resolve(&item.title, language) else {
            return Ok(None);
        };
        let identity = json!([
            item.id,
            item.created_at,
            item.root_path,
            item.title,
            item.year,
            item.quality_profile,
            preference,
            ids
        ]);
        Ok(Some(Target {
            ids,
            preference,
            identity,
        }))
    }

    async fn verified_link(
        &self,
        item: &CatalogItem,
        target: &Target,
    ) -> Result<Option<AutomaticLink>> {
        let verify = async {
            let rows = {
                let _permit = self
                    .discovery
                    .permits
                    .acquire()
                    .await
                    .expect("discovery pool is never closed");
                wikidata::candidates(self, &Lookup::Series(target.ids.clone())).await?
            };
            let Some(selected) = target.preference.select(&item.title, &rows) else {
                return Ok(None);
            };
            let Some(title) =
                corroboration::corroborate(self, &target.ids, selected, &rows).await?
            else {
                return Ok(None);
            };
            Ok(Some(AutomaticLink {
                channel_id: selected.id.clone(),
                language: selected.lang.clone(),
                title,
            }))
        };
        tokio::time::timeout(Duration::from_secs(20), verify)
            .await
            .map_err(|_| MonarrError::Network("Official channel verification timed out.".into()))?
    }

    /// Check at most one unlinked series per scheduler pass. Keep negative
    /// results out of the hot path without an individual DB read for every show.
    pub async fn automatic_link_schedule(&self) -> Result<HashMap<String, bool>> {
        let now = Utc::now().timestamp();
        self.db.with_conn(move |conn| {
            let err = |e:monarr_db::rusqlite::Error|MonarrError::Database(e.to_string());
            let mut stmt = conn.prepare_cached(
                "SELECT c.id, json_type(k.value_json, '$.link') = 'object'
                 FROM catalog_items c JOIN kv_settings k ON k.key = ?1 || c.id
                 WHERE c.kind='tv' AND c.monitored=1 AND json_extract(k.value_json,'$.until') > ?2
                 AND json_extract(k.value_json,'$.until') <= ?3
                 UNION ALL SELECT DISTINCT catalog_item_id, 0 FROM external_ids WHERE scheme='youtube_channel'"
            ).map_err(err)?;
            let rows = stmt.query_map(params![PREFIX, now, now+LIFETIME], |row|Ok((row.get::<_,String>(0)?,row.get::<_,bool>(1)?))).map_err(err)?;
            rows.collect::<std::result::Result<_,_>>().map_err(err)
        }).await
    }

    /// May only be invoked from the enabled, monitored TV worker.
    pub async fn refresh_automatic_link(
        &self,
        item: &CatalogItem,
    ) -> Result<Option<AutomaticLink>> {
        let key = key(&item.id);
        let now = Utc::now().timestamp();
        // Fail closed while refreshing and back off on a provider failure.
        self.db
            .set_kv(&key, &json!({"link":null,"until":now+900}))
            .await?;
        let Some(target) = self.automatic_target(item).await? else {
            self.db
                .set_kv(&key, &json!({"link":null,"until":now+3600}))
                .await?;
            return Ok(None);
        };
        let link = self.verified_link(item, &target).await?;
        let Some(current) = self.db.get_catalog_item(&item.id).await? else {
            return Ok(None);
        };
        if self
            .automatic_target(&current)
            .await?
            .is_none_or(|t| t.identity != target.identity)
        {
            return Ok(None);
        }
        self.db
            .set_kv(
                &key,
                &json!({"identity":target.identity,"link":link,"until":now+LIFETIME}),
            )
            .await?;
        Ok(link)
    }

    /// Local read only. A persisted hint never substitutes for checking the
    /// exact publisher and uploader at dispatch.
    pub async fn automatic_link(&self, item: &CatalogItem) -> Result<Option<AutomaticLink>> {
        Ok(self
            .stored_automatic_target(item)
            .await?
            .map(|(link, _)| link))
    }

    async fn stored_automatic_target(
        &self,
        item: &CatalogItem,
    ) -> Result<Option<(AutomaticLink, Target)>> {
        let Some(record) = self.db.get_kv(&key(&item.id)).await? else {
            return Ok(None);
        };
        let now = Utc::now().timestamp();
        if record["until"]
            .as_i64()
            .is_none_or(|t| t <= now || t > now + LIFETIME)
        {
            return Ok(None);
        }
        let Ok(link) = serde_json::from_value::<AutomaticLink>(record["link"].clone()) else {
            return Ok(None);
        };
        if !is_valid_channel_id(&link.channel_id)
            || !wanted::supported_audio_language(&link.language)
        {
            return Ok(None);
        }
        match self.automatic_target(item).await {
            Ok(Some(target)) if target.identity == record["identity"] => Ok(Some((link, target))),
            Ok(_) | Err(MonarrError::Policy(_)) => Ok(None),
            Err(err) => Err(err),
        }
    }

    async fn current_automatic_target_matches(
        &self,
        id: &str,
        link: &AutomaticLink,
        identity: &Value,
    ) -> Result<bool> {
        let Some(current) = self.db.get_catalog_item(id).await? else {
            return Ok(false);
        };
        Ok(self
            .stored_automatic_target(&current)
            .await?
            .is_some_and(|(saved, active)| saved == *link && active.identity == *identity))
    }

    /// Check for an original-language release while waiting for an English dub.
    /// This lookup never changes the linked edition or authorizes a download.
    pub async fn verified_original_uploads(
        &self,
        item: &CatalogItem,
        link: &AutomaticLink,
        episode: &str,
    ) -> Result<Option<(AutomaticLink, Vec<Value>)>> {
        if link.language != "en" || episode.trim().is_empty() {
            return Ok(None);
        }
        let Some(mut target) = self.automatic_target(item).await? else {
            return Ok(None);
        };
        if !self
            .current_automatic_target_matches(&item.id, link, &target.identity)
            .await?
        {
            return Ok(None);
        }
        target.preference = Preference::Original;
        let Some(original) = self
            .verified_link(item, &target)
            .await?
            .filter(|original| original.language == "ru" && original.channel_id != link.channel_id)
        else {
            return Ok(None);
        };
        let videos = youtube_native_extractor::search_videos_innertube_at(
            &self.http,
            &format!("{} {episode}", original.title),
            10,
            std::slice::from_ref(&original.channel_id),
            self.discovery_test_base(),
        )
        .await?;
        Ok(self
            .current_automatic_target_matches(&item.id, link, &target.identity)
            .await?
            .then_some((original, videos)))
    }

    pub(in crate::domains::youtube) async fn recheck_automatic_link(
        &self,
        item: &CatalogItem,
        channel: &str,
    ) -> Result<()> {
        let Some(expected) = self
            .automatic_link(item)
            .await?
            .filter(|link| link.channel_id == channel)
        else {
            return Err(conflict());
        };
        let target = self.automatic_target(item).await?.ok_or_else(conflict)?;
        match self.verified_link(item, &target).await {
            Ok(Some(current)) if current == expected => Ok(()),
            Ok(_) | Err(MonarrError::Policy(_)) => {
                self.db.delete_kv(&key(&item.id)).await?;
                Err(conflict())
            }
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editions_and_profile_must_agree_and_never_break_regional_ties() {
        let mut rows = vec![
            Candidate {
                id: "1".into(),
                lang: "en".into(),
                name: "Show".into(),
                ..Default::default()
            },
            Candidate {
                id: "2".into(),
                lang: "ru".into(),
                name: "Сериал".into(),
                original: true,
                ..Default::default()
            },
        ];
        assert_eq!(
            Preference::resolve("Show", None)
                .unwrap()
                .select("Show", &rows)
                .unwrap()
                .lang,
            "en"
        );
        assert_eq!(
            Preference::resolve("Show", Some(Language::Original))
                .unwrap()
                .select("Show", &rows)
                .unwrap()
                .lang,
            "ru"
        );
        assert!(Preference::resolve("Show (RU)", Some(Language::English)).is_none());
        assert!(Preference::resolve("Show (US)", None).is_none());
        assert!(Preference::resolve("Show (XX)", None).is_none());
        assert!(Preference::resolve("Show", Some(Language::Multi)).is_none());
        assert!(Preference::LocalizedTitle
            .select("Unrelated", &rows)
            .is_none());
        rows.push(Candidate {
            id: "3".into(),
            lang: "ru".into(),
            name: "Other".into(),
            ..Default::default()
        });
        assert!(Preference::resolve("Show (RU)", None)
            .unwrap()
            .select("Show (RU)", &rows)
            .is_none());
        rows[0].lang.clear();
        assert!(Preference::LocalizedTitle.select("Show", &rows).is_none());
    }
}
