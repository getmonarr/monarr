use monarr_core::config::IndexerKind;
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct CredentialFieldSpec {
    pub field: &'static str,
    pub label: &'static str,
    pub placeholder: &'static str,
    pub required: bool,
    pub vault_slot_default: Option<&'static str>,
    pub secret: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct IndexerPresetSpec {
    pub id: &'static str,
    pub name: &'static str,
    pub group: &'static str,
    pub group_label: &'static str,
    pub kind: IndexerKind,
    pub default_url: &'static str,
    pub privacy: &'static str,
    pub protocol: &'static str,
    pub default_categories: Vec<u32>,
    pub default_rpm: u32,
    pub default_burst: u32,
    pub default_max_qph: Option<u32>,
    pub description: &'static str,
    pub setup_hint: &'static str,
    pub verifies_live: bool,
    pub fields: Vec<CredentialFieldSpec>,
}

fn field_api_user(
    label: &'static str,
    placeholder: &'static str,
    vault_slot: Option<&'static str>,
) -> CredentialFieldSpec {
    CredentialFieldSpec {
        field: "api_user",
        label,
        placeholder,
        required: true,
        vault_slot_default: vault_slot,
        secret: true,
    }
}

fn field_api_key(
    label: &'static str,
    placeholder: &'static str,
    vault_slot: Option<&'static str>,
) -> CredentialFieldSpec {
    CredentialFieldSpec {
        field: "api_key",
        label,
        placeholder,
        required: true,
        vault_slot_default: vault_slot,
        secret: true,
    }
}

fn field_passkey(
    label: &'static str,
    placeholder: &'static str,
    required: bool,
    vault_slot: Option<&'static str>,
) -> CredentialFieldSpec {
    CredentialFieldSpec {
        field: "passkey",
        label,
        placeholder,
        required,
        vault_slot_default: vault_slot,
        secret: true,
    }
}

fn field_url(placeholder: &'static str) -> CredentialFieldSpec {
    CredentialFieldSpec {
        field: "url",
        label: "Base URL",
        placeholder,
        required: true,
        vault_slot_default: None,
        secret: false,
    }
}

fn field_extra(
    field: &'static str,
    label: &'static str,
    placeholder: &'static str,
    required: bool,
    vault_slot: Option<&'static str>,
    secret: bool,
) -> CredentialFieldSpec {
    CredentialFieldSpec {
        field,
        label,
        placeholder,
        required,
        vault_slot_default: vault_slot,
        secret,
    }
}

#[allow(clippy::too_many_arguments)]
fn unit3d_preset(
    id: &'static str,
    name: &'static str,
    default_url: &'static str,
    default_categories: Vec<u32>,
    description: &'static str,
    vault_slot: &'static str,
    include_url: bool,
) -> IndexerPresetSpec {
    let mut fields = Vec::new();
    if include_url {
        fields.push(field_url("https://tracker.example.org"));
    }
    fields.push(field_api_key(
        "API Token",
        "UNIT3D Bearer API token",
        Some(vault_slot),
    ));
    IndexerPresetSpec {
        id,
        name,
        group: "unit3d",
        group_label: "UNIT3D Private Trackers",
        kind: IndexerKind::Unit3d,
        default_url,
        privacy: "private",
        protocol: "torrent",
        default_categories,
        default_rpm: 20,
        default_burst: 5,
        default_max_qph: Some(300),
        description,
        setup_hint: "Generate an API token in your UNIT3D user settings -> Security -> API Key.",
        verifies_live: true,
        fields,
    }
}

fn newznab_preset(
    id: &'static str,
    name: &'static str,
    default_url: &'static str,
    description: &'static str,
    vault_slot: &'static str,
    include_url: bool,
) -> IndexerPresetSpec {
    let mut fields = Vec::new();
    if include_url {
        fields.push(field_url("https://api.indexer.example"));
    }
    fields.push(field_api_key(
        "API Key",
        "Newznab API key",
        Some(vault_slot),
    ));
    IndexerPresetSpec {
        id,
        name,
        group: "newznab",
        group_label: "Usenet (Newznab)",
        kind: IndexerKind::Newznab,
        default_url,
        privacy: "private",
        protocol: "usenet",
        default_categories: vec![2000, 5000],
        default_rpm: 30,
        default_burst: 10,
        default_max_qph: Some(500),
        description,
        setup_hint: "Copy your API key from your indexer profile page.",
        verifies_live: true,
        fields,
    }
}

fn gazelle_preset(
    id: &'static str,
    name: &'static str,
    default_url: &'static str,
    default_categories: Vec<u32>,
    description: &'static str,
    vault_slot: &'static str,
    include_url: bool,
) -> IndexerPresetSpec {
    let mut fields = Vec::new();
    if include_url {
        fields.push(field_url("https://tracker.example.org"));
    }
    fields.push(field_api_key(
        "API Key",
        "Gazelle API key",
        Some(vault_slot),
    ));
    IndexerPresetSpec {
        id,
        name,
        group: "gazelle",
        group_label: "Gazelle Trackers",
        kind: IndexerKind::Gazelle,
        default_url,
        privacy: "private",
        protocol: "torrent",
        default_categories,
        default_rpm: 10,
        default_burst: 3,
        default_max_qph: Some(250),
        description,
        setup_hint:
            "Create an API key under User Settings -> Access Settings with torrent permissions.",
        verifies_live: true,
        fields,
    }
}

fn avistaz_preset(
    id: &'static str,
    name: &'static str,
    default_url: &'static str,
    default_categories: Vec<u32>,
    description: &'static str,
    slot_prefix: &'static str,
) -> IndexerPresetSpec {
    let user_slot = match slot_prefix {
        "avistaz" => "avistaz_username",
        "cinemaz" => "cinemaz_username",
        "privatehd" => "privatehd_username",
        "exoticaz" => "exoticaz_username",
        _ => "animez_username",
    };
    let pass_slot = match slot_prefix {
        "avistaz" => "avistaz_password",
        "cinemaz" => "cinemaz_password",
        "privatehd" => "privatehd_password",
        "exoticaz" => "exoticaz_password",
        _ => "animez_password",
    };
    let pid_slot = match slot_prefix {
        "avistaz" => "avistaz_pid",
        "cinemaz" => "cinemaz_pid",
        "privatehd" => "privatehd_pid",
        "exoticaz" => "exoticaz_pid",
        _ => "animez_pid",
    };
    IndexerPresetSpec {
        id,
        name,
        group: "avistaz",
        group_label: "AvistaZ Network",
        kind: IndexerKind::Avistaz,
        default_url,
        privacy: "private",
        protocol: "torrent",
        default_categories,
        default_rpm: 10,
        default_burst: 3,
        default_max_qph: Some(200),
        description,
        setup_hint: "Use your tracker username, password, and personal PID from My Account -> Torrent Passkey / PID.",
        verifies_live: true,
        fields: vec![
            field_api_user("Username", "Tracker username", Some(user_slot)),
            field_passkey("Password", "Tracker account password", true, Some(pass_slot)),
            field_extra("extra_params.pid", "Personal PID", "32-char PID token", true, Some(pid_slot), true),
        ],
    }
}

pub fn all_presets() -> Vec<IndexerPresetSpec> {
    vec![
        // ---- elite_private ----
        IndexerPresetSpec {
            id: "ptp",
            name: "PassThePopcorn (PTP)",
            group: "elite_private",
            group_label: "Elite Private Trackers",
            kind: IndexerKind::Ptp,
            default_url: "https://passthepopcorn.me",
            privacy: "private",
            protocol: "torrent",
            default_categories: vec![2000],
            default_rpm: 10,
            default_burst: 3,
            default_max_qph: Some(300),
            description: "Premier private movie tracker via native JSON API (Golden Popcorn, Checked, Trumpable, Freeleech).",
            setup_hint: "Generate ApiUser and ApiKey in PTP Profile -> Security -> API Keys.",
            verifies_live: true,
            fields: vec![
                field_api_user("ApiUser", "PTP ApiUser header token", Some("ptp.api_user")),
                field_api_key("ApiKey", "PTP ApiKey header token", Some("ptp.api_key")),
            ],
        },
        IndexerPresetSpec {
            id: "btn",
            name: "BroadcasTheNet (BTN)",
            group: "elite_private",
            group_label: "Elite Private Trackers",
            kind: IndexerKind::BtnJsonRpc,
            default_url: "https://api.broadcasthe.net/",
            privacy: "private",
            protocol: "torrent",
            default_categories: vec![5000],
            default_rpm: 2,
            default_burst: 2,
            default_max_qph: Some(150),
            description: "Premier private TV tracker via strict JSON-RPC v1 with 150 calls/hr compliance budget.",
            setup_hint: "Create an API key in BTN User Settings and ensure this server's static IP is authorized.",
            verifies_live: true,
            fields: vec![
                field_api_key("API Key", "BTN JSON-RPC API key", Some("btn.api_key")),
            ],
        },
        IndexerPresetSpec {
            id: "hdbits",
            name: "HDBits",
            group: "elite_private",
            group_label: "Elite Private Trackers",
            kind: IndexerKind::Hdbits,
            default_url: "https://hdbits.org",
            privacy: "private",
            protocol: "torrent",
            default_categories: vec![2000, 5000],
            default_rpm: 10,
            default_burst: 3,
            default_max_qph: Some(300),
            description: "Elite HD movie and TV private tracker via native POST /api/torrents JSON API.",
            setup_hint: "Enter your HDBits username and passkey from Profile -> Security.",
            verifies_live: true,
            fields: vec![
                field_api_user("Username", "HDBits username", Some("hdbits.username")),
                field_passkey("Passkey", "HDBits passkey", true, Some("hdbits.passkey")),
            ],
        },
        IndexerPresetSpec {
            id: "bhd",
            name: "BeyondHD (BHD)",
            group: "elite_private",
            group_label: "Elite Private Trackers",
            kind: IndexerKind::BeyondHd,
            default_url: "https://beyond-hd.me",
            privacy: "private",
            protocol: "torrent",
            default_categories: vec![2000, 5000],
            default_rpm: 15,
            default_burst: 4,
            default_max_qph: Some(300),
            description: "High-tier HD private tracker via native BeyondHD JSON API (freeleech, limited, refund, internal).",
            setup_hint: "Copy your API Key and RSS Key from BeyondHD -> My Security.",
            verifies_live: true,
            fields: vec![
                field_api_key("API Key", "BeyondHD API key", Some("bhd.api_key")),
                field_passkey("RSS Key", "BeyondHD RSS key (required for download URLs)", false, Some("bhd.rss_key")),
            ],
        },
        IndexerPresetSpec {
            id: "filelist",
            name: "FileList",
            group: "elite_private",
            group_label: "Elite Private Trackers",
            kind: IndexerKind::FileList,
            default_url: "https://filelist.io",
            privacy: "private",
            protocol: "torrent",
            default_categories: vec![2000, 5000],
            default_rpm: 15,
            default_burst: 4,
            default_max_qph: Some(300),
            description: "Established general private tracker via native FileList API (freeleech, doubleup, internal).",
            setup_hint: "Enter your FileList username and passkey from your profile security settings.",
            verifies_live: true,
            fields: vec![
                field_api_user("Username", "FileList username", Some("filelist.username")),
                field_passkey("Passkey", "FileList API passkey", true, Some("filelist.passkey")),
            ],
        },

        // ---- unit3d ----
        unit3d_preset(
            "blu",
            "Blutopia (BLU)",
            "https://blutopia.cc",
            vec![2000, 5000],
            "Premier UNIT3D HD movie & TV tracker.",
            "blu_api_key",
            false,
        ),
        unit3d_preset(
            "aither",
            "Aither",
            "https://aither.cc",
            vec![2000, 5000],
            "High-quality UNIT3D movie & TV tracker.",
            "aither_api_key",
            false,
        ),
        unit3d_preset(
            "fearnopeer",
            "FearNoPeer (FNP)",
            "https://fearnopeer.com",
            vec![2000, 5000],
            "General UNIT3D private tracker for movies and TV.",
            "fearnopeer_api_key",
            false,
        ),
        unit3d_preset(
            "lst",
            "LST",
            "https://lst.gg",
            vec![2000, 5000],
            "UNIT3D private tracker for movies, TV, and packs.",
            "lst_api_key",
            false,
        ),
        unit3d_preset(
            "oldtoons",
            "OldToonsWorld (OTW)",
            "https://oldtoons.world",
            vec![2000, 5000],
            "Animation and classic cartoon UNIT3D tracker.",
            "oldtoons_api_key",
            false,
        ),
        unit3d_preset(
            "reelflix",
            "ReelFlix",
            "https://reelflix.xyz",
            vec![2000],
            "Movie-focused UNIT3D private tracker.",
            "reelflix_api_key",
            false,
        ),
        unit3d_preset(
            "uploadcx",
            "Upload.cx",
            "https://upload.cx",
            vec![2000, 5000],
            "UNIT3D private tracker for movies and TV.",
            "uploadcx_api_key",
            false,
        ),
        unit3d_preset(
            "unit3d-generic",
            "Generic UNIT3D Tracker",
            "",
            vec![2000, 5000],
            "Any custom UNIT3D-based private tracker with /api/torrents/filter.",
            "unit3d_api_key",
            true,
        ),

        // ---- newznab ----
        newznab_preset(
            "nzbgeek",
            "NZBgeek",
            "https://api.nzbgeek.info",
            "Popular Newznab Usenet indexer with broad movie and TV retention.",
            "nzbgeek_api_key",
            false,
        ),
        newznab_preset(
            "drunkenslug",
            "DrunkenSlug",
            "https://api.drunkenslug.com",
            "Curated Newznab Usenet indexer.",
            "drunkenslug_api_key",
            false,
        ),
        newznab_preset(
            "nzbplanet",
            "NZBPlanet",
            "https://api.nzbplanet.net",
            "Established Newznab Usenet indexer.",
            "nzbplanet_api_key",
            false,
        ),
        newznab_preset(
            "dognzb",
            "DOGnzb",
            "https://api.dognzb.cr",
            "Private Newznab Usenet indexer.",
            "dognzb_api_key",
            false,
        ),
        newznab_preset(
            "tabularasa",
            "Tabula Rasa",
            "https://www.tabula-rasa.pw",
            "Private Newznab Usenet indexer.",
            "tabularasa_api_key",
            false,
        ),
        newznab_preset(
            "althub",
            "altHUB",
            "https://api.althub.co.za",
            "Newznab Usenet indexer.",
            "althub_api_key",
            false,
        ),
        newznab_preset(
            "newznab-generic",
            "Generic Newznab Indexer",
            "",
            "Any custom Newznab-compatible Usenet indexer.",
            "newznab_api_key",
            true,
        ),

        // ---- gazelle ----
        gazelle_preset(
            "red",
            "Redacted (RED)",
            "https://redacted.sh",
            vec![3000],
            "Premier private music tracker via Gazelle JSON API.",
            "red_api_key",
            false,
        ),
        gazelle_preset(
            "ops",
            "Orpheus (OPS)",
            "https://orpheus.network",
            vec![3000],
            "Private music tracker via Gazelle JSON API.",
            "ops_api_key",
            false,
        ),
        gazelle_preset(
            "ggn",
            "GazelleGames (GGn)",
            "https://gazellegames.net",
            vec![1000, 4000],
            "Private games tracker via Gazelle JSON API.",
            "ggn_api_key",
            false,
        ),
        gazelle_preset(
            "gazelle-generic",
            "Generic Gazelle Tracker",
            "",
            vec![3000],
            "Any custom Gazelle-based tracker supporting ajax.php JSON API.",
            "gazelle_api_key",
            true,
        ),

        // ---- avistaz ----
        avistaz_preset(
            "avistaz",
            "AvistaZ",
            "https://avistaz.to",
            vec![2000, 5000],
            "Asian cinema and drama private tracker (AvistaZ network).",
            "avistaz",
        ),
        avistaz_preset(
            "cinemaz",
            "CinemaZ",
            "https://cinemaz.to",
            vec![2000, 5000],
            "World cinema, arthouse, and foreign film private tracker (AvistaZ network).",
            "cinemaz",
        ),
        avistaz_preset(
            "privatehd",
            "PrivateHD",
            "https://privatehd.to",
            vec![2000, 5000],
            "HD movie and TV private tracker (AvistaZ network).",
            "privatehd",
        ),
        avistaz_preset(
            "exoticaz",
            "ExoticaZ",
            "https://exoticaz.to",
            vec![6000],
            "Adult private tracker on the AvistaZ network.",
            "exoticaz",
        ),
        avistaz_preset(
            "animez",
            "AnimeZ",
            "https://animez.to",
            vec![5070],
            "Anime private tracker on the AvistaZ network.",
            "animez",
        ),

        // ---- generic ----
        IndexerPresetSpec {
            id: "torznab-generic",
            name: "Generic Torznab Indexer",
            group: "generic",
            group_label: "Generic & Public Feeds",
            kind: IndexerKind::Torznab,
            default_url: "",
            privacy: "private",
            protocol: "torrent",
            default_categories: vec![2000, 5000],
            default_rpm: 20,
            default_burst: 5,
            default_max_qph: Some(300),
            description: "Any Torznab-compatible tracker or Jackett/Prowlarr endpoint.",
            setup_hint: "Enter the Torznab API endpoint URL and API key.",
            verifies_live: true,
            fields: vec![
                field_url("https://prowlarr.local/1/api"),
                field_api_key("API Key", "Torznab API key", Some("torznab_api_key")),
            ],
        },
        IndexerPresetSpec {
            id: "torrent-rss",
            name: "Torrent RSS / Atom Feed",
            group: "generic",
            group_label: "Generic & Public Feeds",
            kind: IndexerKind::TorrentRss,
            default_url: "",
            privacy: "public",
            protocol: "torrent",
            default_categories: vec![2000, 5000],
            default_rpm: 15,
            default_burst: 5,
            default_max_qph: None,
            description: "Generic RSS 2.0 or Atom torrent feed with optional client-side title filtering.",
            setup_hint: "Enter the full RSS or Atom feed URL.",
            verifies_live: true,
            fields: vec![
                field_url("https://example.org/rss.xml"),
            ],
        },
        IndexerPresetSpec {
            id: "nyaa",
            name: "Nyaa.si",
            group: "generic",
            group_label: "Generic & Public Feeds",
            kind: IndexerKind::Nyaa,
            default_url: "https://nyaa.si",
            privacy: "public",
            protocol: "torrent",
            default_categories: vec![5070],
            default_rpm: 15,
            default_burst: 5,
            default_max_qph: None,
            description: "Public anime torrent tracker via native Nyaa RSS feed.",
            setup_hint: "Works out of the box with https://nyaa.si or a custom Nyaa mirror URL.",
            verifies_live: true,
            fields: vec![
                CredentialFieldSpec {
                    field: "url",
                    label: "Base URL",
                    placeholder: "https://nyaa.si",
                    required: false,
                    vault_slot_default: None,
                    secret: false,
                },
            ],
        },
    ]
}

pub fn find_preset(id: &str) -> Option<IndexerPresetSpec> {
    let target = id.trim();
    if target.is_empty() {
        return None;
    }
    all_presets()
        .into_iter()
        .find(|p| p.id.eq_ignore_ascii_case(target))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn presets_cover_all_six_groups_with_unique_ids() {
        let presets = all_presets();
        assert_eq!(presets.len(), 32);

        let mut ids = HashSet::new();
        let mut groups = HashSet::new();
        for p in &presets {
            assert!(ids.insert(p.id), "duplicate preset id: {}", p.id);
            groups.insert(p.group);
            assert!(!p.name.is_empty());
            assert!(!p.fields.is_empty());
        }

        for expected_group in [
            "elite_private",
            "unit3d",
            "newznab",
            "gazelle",
            "avistaz",
            "generic",
        ] {
            assert!(
                groups.contains(expected_group),
                "missing group {expected_group}"
            );
        }

        for expected_id in [
            "ptp",
            "btn",
            "hdbits",
            "bhd",
            "filelist",
            "blu",
            "aither",
            "fearnopeer",
            "lst",
            "oldtoons",
            "reelflix",
            "uploadcx",
            "unit3d-generic",
            "nzbgeek",
            "drunkenslug",
            "nzbplanet",
            "dognzb",
            "tabularasa",
            "althub",
            "newznab-generic",
            "red",
            "ops",
            "ggn",
            "gazelle-generic",
            "avistaz",
            "cinemaz",
            "privatehd",
            "exoticaz",
            "animez",
            "torznab-generic",
            "torrent-rss",
            "nyaa",
        ] {
            assert!(
                find_preset(expected_id).is_some(),
                "missing preset {expected_id}"
            );
        }
    }

    #[test]
    fn elite_private_preset_vault_slots_use_canonical_dot_keys() {
        let expected = [
            ("btn", vec![Some("btn.api_key")]),
            ("ptp", vec![Some("ptp.api_user"), Some("ptp.api_key")]),
            (
                "hdbits",
                vec![Some("hdbits.username"), Some("hdbits.passkey")],
            ),
            ("bhd", vec![Some("bhd.api_key"), Some("bhd.rss_key")]),
            (
                "filelist",
                vec![Some("filelist.username"), Some("filelist.passkey")],
            ),
        ];
        for (preset_id, expected_slots) in expected {
            let preset = find_preset(preset_id).expect("preset must exist");
            let actual_slots: Vec<Option<&'static str>> =
                preset.fields.iter().map(|f| f.vault_slot_default).collect();
            assert_eq!(
                actual_slots, expected_slots,
                "preset {preset_id} vault slots mismatch"
            );
            for slot in actual_slots.into_iter().flatten() {
                assert!(
                    monarr_core::vault::lookup_known_secret(slot).is_some(),
                    "vault slot {slot} on preset {preset_id} must exist in KNOWN_SECRETS"
                );
            }
        }
    }
}
