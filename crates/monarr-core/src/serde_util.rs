use serde::{Deserialize, Deserializer};

/// Deserializes a JSON patch field into `Option<Option<T>>` so callers can distinguish:
/// - omitted field -> `None` (requires `#[serde(default)]`)
/// - explicit `null` -> `Some(None)` (clear existing value)
/// - explicit value `v` -> `Some(Some(v))` (set new value)
pub fn deserialize_double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Default, PartialEq, Eq, Deserialize)]
    #[serde(default)]
    struct SamplePatch {
        #[serde(default, deserialize_with = "deserialize_double_option")]
        text: Option<Option<String>>,
        #[serde(default, deserialize_with = "deserialize_double_option")]
        count: Option<Option<u32>>,
    }

    #[test]
    fn distinguishes_omitted_null_and_value() {
        let omitted: SamplePatch = serde_json::from_str("{}").unwrap();
        assert_eq!(omitted.text, None);
        assert_eq!(omitted.count, None);

        let cleared: SamplePatch = serde_json::from_str(r#"{"text":null,"count":null}"#).unwrap();
        assert_eq!(cleared.text, Some(None));
        assert_eq!(cleared.count, Some(None));

        let set: SamplePatch = serde_json::from_str(r#"{"text":"hi","count":0}"#).unwrap();
        assert_eq!(set.text, Some(Some("hi".to_string())));
        assert_eq!(set.count, Some(Some(0)));
    }
}
