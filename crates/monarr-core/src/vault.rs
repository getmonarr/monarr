use crate::{MonarrError, Result, SecretString};
use base64::Engine as _;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

const AAD_PREFIX: &[u8] = b"monarr-secret-v1:";
const VAULT_KEY_FILENAME: &str = ".vault.key";

#[derive(Debug, Clone, Copy, Serialize)]
pub struct KnownSecretSpec {
    pub key: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub setup_hint: &'static str,
    pub verifies_live: bool,
}

/// Curated catalog of credentials managed via the encrypted vault and requested safely
/// without exposing plaintext in chat, logs, or config dumps.
pub const KNOWN_SECRETS: &[KnownSecretSpec] = &[
    KnownSecretSpec {
        key: "btn.api_key",
        label: "BTN JSON-RPC v1 API Key",
        description: "Authenticates direct native BTN JSON-RPC v1 search (150 req/hr) and Guardian H&R/snatchlist sync.",
        setup_hint: "In BTN User Settings -> API Keys, create a key authorized for your egress IP. Saved write-only and applied live; keep isolated from your tracker passkey.",
        verifies_live: true,
    },
    KnownSecretSpec {
        key: "btn.passkey",
        label: "BTN Tracker Passkey",
        description: "Private tracker announce and torrent download passkey for BTN (isolated from the BTN JSON-RPC API key).",
        setup_hint: "Use Import passkeys (from active transfers or an announce URL) or copy from BTN User Settings; never paste passkeys into chat.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "ptp.passkey",
        label: "PTP Tracker Passkey",
        description: "Private tracker announce and torrent download passkey for PassThePopcorn (isolated from ApiUser/ApiKey).",
        setup_hint: "Use Import passkeys (from active transfers or an announce URL) or copy from PTP Edit Profile -> Security.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "ptp.api_user",
        label: "PassThePopcorn ApiUser",
        description: "Account ApiUser paired with ptp.api_key for direct native PassThePopcorn JSON searches.",
        setup_hint: "Copy ApiUser from PTP Edit Profile -> Security. Requires ptp.api_key for live verification; removing an unused ptp.api_user clears the pair requirement.",
        verifies_live: true,
    },
    KnownSecretSpec {
        key: "ptp.api_key",
        label: "PassThePopcorn ApiKey",
        description: "Account ApiKey paired with ptp.api_user for native PassThePopcorn JSON searches (Golden Popcorn, Checked, Freeleech).",
        setup_hint: "Copy ApiKey from PTP Edit Profile -> Security. Requires ptp.api_user for live verification and reloads native indexers immediately on save or removal.",
        verifies_live: true,
    },
    KnownSecretSpec {
        key: "hdbits.username",
        label: "HDBits Username",
        description: "Account username paired with hdbits.passkey for direct native HDBits /api/torrents JSON queries.",
        setup_hint: "Enter your exact HDBits account username. Requires hdbits.passkey for live verification; removing an unused hdbits.username clears the pair requirement.",
        verifies_live: true,
    },
    KnownSecretSpec {
        key: "hdbits.passkey",
        label: "HDBits Passkey",
        description: "API and private tracker passkey for HDBits /api/torrents searches and torrent announces (isolated from web passwords).",
        setup_hint: "Use Import passkeys (from active transfers or an announce URL) or copy from HDBits Profile / Security. Requires hdbits.username to verify live.",
        verifies_live: true,
    },
    KnownSecretSpec {
        key: "bhd.api_key",
        label: "BeyondHD API Key",
        description: "Authenticates direct native BeyondHD /api/torrents/{api_key} JSON API searches.",
        setup_hint: "Copy from BeyondHD My Security -> API Key. Applied live to native indexers on save or removal; keep isolated from your BHD tracker passkey.",
        verifies_live: true,
    },
    KnownSecretSpec {
        key: "bhd.rss_key",
        label: "BeyondHD RSS Key",
        description: "Optional BeyondHD RSS download key for direct .torrent fetches (separate from the search API key and passkey).",
        setup_hint: "Copy from BeyondHD My Security -> RSS Key. Stored write-only and reloaded into native indexers on save or removal.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "bhd.passkey",
        label: "BeyondHD Tracker Passkey",
        description: "Private tracker announce and torrent download passkey for BeyondHD (isolated from BHD API and RSS keys).",
        setup_hint: "Use Import passkeys (from active transfers or an announce URL) or copy from BeyondHD My Security.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "blu.passkey",
        label: "Blutopia Tracker Passkey",
        description: "Private tracker announce and torrent download passkey for Blutopia (isolated from any site API key).",
        setup_hint: "Use Import passkeys (from active transfers or an announce URL) or copy from Blutopia Settings -> Security.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "aither.passkey",
        label: "Aither Tracker Passkey",
        description: "Private tracker announce and torrent download passkey for Aither (isolated from any site API key).",
        setup_hint: "Use Import passkeys (from active transfers or an announce URL) or copy from Aither Settings -> Security.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "red.passkey",
        label: "Redacted Tracker Passkey",
        description: "Private tracker announce and torrent download passkey for Redacted (isolated from any site API key).",
        setup_hint: "Use Import passkeys (from active transfers or an announce URL) or copy from Redacted User Settings -> Security.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "ops.passkey",
        label: "Orpheus Tracker Passkey",
        description: "Private tracker announce and torrent download passkey for Orpheus (isolated from any site API key).",
        setup_hint: "Use Import passkeys (from active transfers or an announce URL) or copy from Orpheus User Settings -> Access Settings.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "mtv.passkey",
        label: "MoreThanTV Tracker Passkey",
        description: "Private tracker announce and torrent download passkey for MoreThanTV (isolated from any site API key).",
        setup_hint: "Use Import passkeys (from active transfers or an announce URL) or copy from MoreThanTV User Settings -> Security.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "tl.passkey",
        label: "TorrentLeech Tracker Passkey",
        description: "Private tracker announce and torrent download passkey for TorrentLeech (isolated from any site API key).",
        setup_hint: "Use Import passkeys (from active transfers or an announce URL) or copy from TorrentLeech Profile -> Edit Profile.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "ipt.passkey",
        label: "IPTorrents Tracker Passkey",
        description: "Private tracker announce and torrent download passkey for IPTorrents (isolated from any site API key).",
        setup_hint: "Use Import passkeys (from active transfers or an announce URL) or copy from IPTorrents Settings -> Profile.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "ant.passkey",
        label: "Anthelion Tracker Passkey",
        description: "Private tracker announce and torrent download passkey for Anthelion (isolated from any site API key).",
        setup_hint: "Use Import passkeys (from active transfers or an announce URL) or copy from Anthelion User Settings -> Access.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "ggn.passkey",
        label: "GazelleGames Tracker Passkey",
        description: "Private tracker announce and torrent download passkey for GazelleGames (isolated from any site API key).",
        setup_hint: "Use Import passkeys (from active transfers or an announce URL) or copy from GazelleGames User Settings -> Security.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "mam.passkey",
        label: "MyAnonamouse Tracker Passkey",
        description: "Private tracker announce and torrent download passkey for MyAnonamouse (isolated from session cookies or API keys).",
        setup_hint: "Use Import passkeys (from active transfers or an announce URL) or copy from MyAnonamouse Preferences -> Security.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "filelist.username",
        label: "FileList Username",
        description: "Account username paired with filelist.passkey for direct native FileList api.php JSON searches.",
        setup_hint: "Enter your exact FileList account username. Requires filelist.passkey for live verification; removing an unused filelist.username clears the pair requirement.",
        verifies_live: true,
    },
    KnownSecretSpec {
        key: "filelist.passkey",
        label: "FileList Passkey",
        description: "API and private tracker passkey for FileList api.php JSON searches and torrent announces (isolated from web passwords).",
        setup_hint: "Use Import passkeys (from active transfers or an announce URL) or copy from FileList Profile -> Passkey. Requires filelist.username to verify live.",
        verifies_live: true,
    },
    KnownSecretSpec {
        key: "clients.qbittorrent.password",
        label: "qBittorrent WebUI Password",
        description: "Canonical WebUI login password for the primary qBittorrent instance when not using Bearer API key auth.",
        setup_hint: "Set the password from qBittorrent Options -> Web UI -> Authentication. Reloads live on save; named instances use clients.qbittorrent.<instance_id>.password.",
        verifies_live: true,
    },
    KnownSecretSpec {
        key: "qbit.password",
        label: "qBittorrent WebUI Password (Legacy)",
        description: "Legacy fallback WebUI password slot for the primary qBittorrent instance.",
        setup_hint: "Migrate to clients.qbittorrent.password when rotating credentials; both slots reload live, and removing this legacy slot falls back to canonical settings.",
        verifies_live: true,
    },
    KnownSecretSpec {
        key: "clients.qbittorrent.api_key",
        label: "qBittorrent WebUI API Key",
        description: "Canonical Bearer API key for the primary qBittorrent v5.2+ WebUI (preferred over username/password login).",
        setup_hint: "Generate in qBittorrent v5.2+ Options -> Web UI -> API Keys (format qbt_ + 28 alphanumeric chars). Reloads live; named instances use clients.qbittorrent.<instance_id>.api_key.",
        verifies_live: true,
    },
    KnownSecretSpec {
        key: "qbit.api_key",
        label: "qBittorrent WebUI API Key (Legacy)",
        description: "Legacy fallback Bearer API key slot for the primary qBittorrent v5.2+ WebUI.",
        setup_hint: "Migrate to clients.qbittorrent.api_key when rotating keys; format is qbt_ + 28 alphanumeric chars and reloads live on save.",
        verifies_live: true,
    },
    KnownSecretSpec {
        key: "plex.token",
        label: "Plex X-Plex-Token",
        description: "Authenticates Plex Media Server library refreshes, status checks, and availability matching.",
        setup_hint: "Recommended: sign in via Ops -> Plex using Plex.tv PIN OAuth. Fallback: paste X-Plex-Token from Plex Web (item -> Get Info -> View XML URL parameter). Applies live.",
        verifies_live: true,
    },
    KnownSecretSpec {
        key: "media.tmdb_api_key",
        label: "TMDB v3 API Key",
        description: "Powers native Movie & TV metadata, release dates, collections, posters, and fanart lookups.",
        setup_hint: "Create a free v3 API Key at themoviedb.org -> Settings -> API. Applies live to metadata lookups when saved or removed.",
        verifies_live: true,
    },
    KnownSecretSpec {
        key: "media.tvdb_api_key",
        label: "TheTVDB v4 API Key",
        description: "Optional TheTVDB v4 API key used for supplementary TV metadata and Horizon release verification.",
        setup_hint: "Generate a project API key at thetvdb.com -> Dashboard -> Developer Portal. Updates config live; restart only if cached resolvers need clearing.",
        verifies_live: true,
    },
    KnownSecretSpec {
        key: "irc.nickserv_password",
        label: "BTN IRC NickServ Password",
        description: "Identifies the listen-only #BTN-Announce IRC observer nick with NickServ on connect.",
        setup_hint: "Use the NickServ password registered for your observer nick (never store IRCKey or CableGuy commands). Manage networks under Ops -> Automation; reconnect IRC after rotating.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "web.auth_token",
        label: "Monarr Web & API Bearer Token",
        description: "Primary bearer token protecting non-loopback Web UI, /api/v1/* REST routes, and fallback compatibility endpoints.",
        setup_hint: "Generate a long random token when bind_addr is non-loopback. Rotation applies live — immediately update browsers, reverse proxies, and API clients (cannot be removed while active).",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "usenet.primary.password",
        label: "Primary Usenet provider password",
        description: "NNTP authentication password for the primary Usenet download provider.",
        setup_hint: "Copy from your Usenet provider dashboard, reference via ${secret:usenet.primary.password} in Settings -> Setup (provider config), and restart Monarr after rotating.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "web.usenet_compat.api_key",
        label: "Native Usenet queue key",
        description: "Dedicated API key protecting the opt-in SABnzbd and NZBGet compatible queue routes.",
        setup_hint: "Generate a separate random key (do not reuse your NNTP password or web.auth_token). Applies live; update external queue clients and allowed categories in web.usenet_compat.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "web.seerr_compat_api_key",
        label: "Seerr Compat API Key",
        description: "Dedicated X-Api-Key protecting /seerr/api/v1/* request compatibility routes (falls back to web.auth_token when unset).",
        setup_hint: "Generate a random key dedicated to Seerr/Overseerr clients such as Living Room Gateway. Applies live on save or removal; update those clients after rotating.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "mcp.auth_token",
        label: "Monarr MCP HTTP Bearer Token",
        description: "Dedicated bearer token protecting the /mcp HTTP endpoint (isolated from web.auth_token).",
        setup_hint: "Generate a separate random token before exposing /mcp to external MCP clients. Rotation applies live; update each MCP client's Authorization header.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "media.opensubtitles_api_key",
        label: "OpenSubtitles.com API Key",
        description: "Authenticates OpenSubtitles.com REST API v1 subtitle searches and downloads (consumer application key).",
        setup_hint: "Create a consumer API key at opensubtitles.com -> Profile -> API Consumers (free or paid API plans). Applies live; personal VIP belongs on the account login fields.",
        verifies_live: true,
    },
    KnownSecretSpec {
        key: "media.opensubtitles_username",
        label: "OpenSubtitles.com Username",
        description: "Optional OpenSubtitles.com account username paired with media.opensubtitles_password for higher daily download quotas or VIP.",
        setup_hint: "Enter only your opensubtitles.com username. Requires media.opensubtitles_password and media.opensubtitles_api_key to verify live; removing an unused username clears the pair requirement.",
        verifies_live: true,
    },
    KnownSecretSpec {
        key: "media.opensubtitles_password",
        label: "OpenSubtitles.com Password",
        description: "OpenSubtitles.com account password paired with media.opensubtitles_username (not needed for API-plan-only setups).",
        setup_hint: "Enter your opensubtitles.com account password. Requires media.opensubtitles_username to verify live; remove both unused login fields to rely solely on your consumer API key.",
        verifies_live: true,
    },
    KnownSecretSpec {
        key: "media.subdl_api_key",
        label: "SubDL API key",
        description: "Authenticates SubDL API subtitle searches and downloads.",
        setup_hint: "Generate or copy your key from subdl.com -> Account -> API Key. Read from the vault on subtitle lookups after saving.",
        verifies_live: true,
    },
    KnownSecretSpec {
        key: "media.podnapisi_username",
        label: "Podnapisi Username",
        description: "Optional Podnapisi.net account username paired with media.podnapisi_password for authenticated subtitle downloads.",
        setup_hint: "Copy your Podnapisi.net login username. Optional — leave unset or remove both fields if downloading without a Podnapisi account.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "media.podnapisi_password",
        label: "Podnapisi Password",
        description: "Optional Podnapisi.net account password paired with media.podnapisi_username.",
        setup_hint: "Enter your Podnapisi.net password alongside media.podnapisi_username; rotate here whenever changed on podnapisi.net.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "media.addic7ed_username",
        label: "Addic7ed Username",
        description: "Optional Addic7ed account username paired with media.addic7ed_password for direct TV subtitle downloads.",
        setup_hint: "Copy your addic7ed.com login username. Optional — remove both Addic7ed fields if you disable Addic7ed subtitle fetching.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "media.addic7ed_password",
        label: "Addic7ed Password",
        description: "Optional Addic7ed account password paired with media.addic7ed_username.",
        setup_hint: "Enter your addic7ed.com password alongside media.addic7ed_username; rotate here whenever changed on addic7ed.com.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "policy.github_token",
        label: "GitHub Token (TRaSH Guides)",
        description: "Optional GitHub personal access token that raises API rate limits when syncing TRaSH Guides policy trees.",
        setup_hint: "Create a fine-grained read-only public-repository PAT at github.com -> Settings -> Developer settings -> Personal access tokens. Applies to future syncs when rotated.",
        verifies_live: true,
    },
    KnownSecretSpec {
        key: "swarm.node_ed25519_pkcs8",
        label: "Monarr Mycelium Node Ed25519 Key (PKCS#8)",
        description: "Encrypted private Ed25519 identity key for Monarr Mycelium peer authentication and signing.",
        setup_hint: "Import the local device’s base64 PKCS#8 key before attaching its signed membership certificate.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "swarm.billing_token",
        label: "Mycelium billing mailbox authorization",
        description: "Dedicated mailbox credential scoped to hosted billing redemption.",
        setup_hint: "Store a mailbox token with only the billing.redeem scope for the configured billing origin.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "swarm.capmail_token",
        label: "Monarr Mycelium CAPMail Auth Token",
        description: "Scoped CAPMail mailbox credential for peer discovery, pings and catalog announcements.",
        setup_hint: "Provisioned automatically or imported via stdin; kept strictly isolated from MCP and web tokens.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "swarm.voucher_blinding_seed",
        label: "Monarr Mycelium Voucher Blinding Seed",
        description: "Local CSPRNG seed used to derive unlinkable voucher client randomness.",
        setup_hint: "Generated locally inside the vault; never transmitted or logged.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "swarm.standing_lease",
        label: "Monarr Mycelium Standing Lease",
        description: "Quorum-signed scap1 standing lease authorizing peer handshakes for Monarr Mycelium.",
        setup_hint: "Store the active scap1.<b64url> standing lease issued by independent witnesses.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "swarm.renewal_source",
        label: "Mycelium witness renewal service",
        description: "Dedicated HTTPS witness endpoint and token for unattended renewal.",
        setup_hint: "Import the issuer-provided JSON containing url and token through stdin. Use a separate service credential.",
        verifies_live: false,
    },
    KnownSecretSpec {
        key: "swarm.epoch_psk",
        label: "Monarr Mycelium Operational Epoch PSK",
        description: "Daily 32-byte SwarmEpochPSK_e secret for Noise_NNpsk0 peer transport authentication.",
        setup_hint: "Store the 32-byte key as 64 hex characters or base64 (rotated per operational epoch).",
        verifies_live: false,
    },
];

pub fn lookup_known_secret(key: &str) -> Option<&'static KnownSecretSpec> {
    KNOWN_SECRETS.iter().find(|s| s.key == key)
}

/// Normalize and validate a vault secret key (`[a-zA-Z0-9._-]`, 1..=96 chars).
pub fn validate_secret_key(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 96 {
        return Err(MonarrError::Parse(
            "secret key must be between 1 and 96 characters".into(),
        ));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(MonarrError::Parse(format!(
            "invalid secret key '{trimmed}': allowed characters are [A-Za-z0-9._-]"
        )));
    }
    Ok(trimmed.to_string())
}

/// Produce a non-reversible masked hint (`"••••<last4>"` if `>=12` chars, else `"••••"`).
pub fn mask_secret_hint(plaintext: &str) -> String {
    let trimmed = plaintext.trim();
    let char_count = trimmed.chars().count();
    if char_count >= 12 {
        let tail: String = trimmed
            .chars()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("••••{tail}")
    } else {
        "••••".to_string()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecretCatalogEntry {
    pub key: String,
    pub label: String,
    pub description: String,
    pub setup_hint: String,
    pub configured: bool,
    pub hint: Option<String>,
    pub updated_at: Option<String>,
    pub verifies_live: bool,
    pub known: bool,
}

#[derive(Clone)]
pub struct SecretVault {
    master_key: Zeroizing<[u8; 32]>,
    rng: SystemRandom,
}

impl std::fmt::Debug for SecretVault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretVault([REDACTED_KEY])")
    }
}

impl SecretVault {
    pub fn from_raw_key(raw: [u8; 32]) -> Self {
        Self {
            master_key: Zeroizing::new(raw),
            rng: SystemRandom::new(),
        }
    }

    /// Fallibly generate an ephemeral in-memory vault key using the system CSPRNG.
    pub fn try_ephemeral() -> Result<Self> {
        let rng = SystemRandom::new();
        let mut raw = Zeroizing::new([0u8; 32]);
        rng.fill(raw.as_mut()).map_err(|_| {
            MonarrError::Internal("system CSPRNG failure generating ephemeral vault key".into())
        })?;
        Ok(Self {
            master_key: raw,
            rng,
        })
    }

    /// Generate an ephemeral in-memory vault key (panics rather than falling back to an
    /// all-zero key if the OS CSPRNG fails).
    pub fn ephemeral() -> Self {
        Self::try_ephemeral().expect("system CSPRNG failure generating ephemeral vault key")
    }

    /// Load master 256-bit key from `MONARR_VAULT_KEY_FILE` (read-only secret file),
    /// `MONARR_VAULT_KEY` (64 hex chars or 32-byte base64), or auto-generate
    /// `<data_dir>/.vault.key` with restrictive `0o700`/`0o600` permissions.
    pub fn load_or_init(data_dir: &Path) -> Result<Self> {
        let key_file_env = std::env::var("MONARR_VAULT_KEY_FILE").ok();
        let key_env = std::env::var("MONARR_VAULT_KEY").ok();
        Self::load_or_init_with_overrides(data_dir, key_file_env.as_deref(), key_env.as_deref())
    }

    /// Deterministic loader used by `load_or_init` and unit tests.
    pub(crate) fn load_or_init_with_overrides(
        data_dir: &Path,
        vault_key_file: Option<&str>,
        vault_key: Option<&str>,
    ) -> Result<Self> {
        if let Some(vault) = Self::load_from_env_overrides(vault_key_file, vault_key)? {
            return Ok(vault);
        }
        Self::load_or_init_at_path(&Self::key_path_for(data_dir))
    }

    /// Load an existing master 256-bit key from explicit overrides (`MONARR_VAULT_KEY_FILE`,
    /// `MONARR_VAULT_KEY`) or `<data_dir>/.vault.key` without creating directories or key
    /// files and without modifying filesystem permissions.
    pub fn load_existing_with_overrides(
        data_dir: &Path,
        vault_key_file: Option<&str>,
        vault_key: Option<&str>,
    ) -> Result<Self> {
        if let Some(vault) = Self::load_from_env_overrides(vault_key_file, vault_key)? {
            return Ok(vault);
        }
        let key_path = Self::key_path_for(data_dir);
        let link_meta = fs::symlink_metadata(&key_path).map_err(|e| {
            MonarrError::Config(format!(
                "failed inspecting vault master key '{}': {e}",
                key_path.display()
            ))
        })?;
        if link_meta.file_type().is_symlink() {
            return Err(MonarrError::Config(format!(
                "refusing symlink at vault master key '{}'",
                key_path.display()
            )));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = link_meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                return Err(MonarrError::Config(format!(
                    "vault master key '{}' has permissive mode {mode:03o}; run `chmod 600` (or 0400) before starting Monarr",
                    key_path.display()
                )));
            }
        }
        Self::load_from_key_file(&key_path)
    }

    fn load_from_env_overrides(
        vault_key_file: Option<&str>,
        vault_key: Option<&str>,
    ) -> Result<Option<Self>> {
        if let Some(raw_path) = vault_key_file.map(str::trim).filter(|s| !s.is_empty()) {
            return Self::load_from_key_file(Path::new(raw_path)).map(Some);
        }
        if let Some(trimmed) = vault_key.map(str::trim).filter(|s| !s.is_empty()) {
            let decoded = decode_master_key_material(trimmed)?;
            return Ok(Some(Self::from_raw_key(*decoded)));
        }
        Ok(None)
    }

    /// Load an existing master key from a read-only regular file (or orchestrator-mounted symlink
    /// such as Kubernetes `Secret` `..data/key` or Docker `/run/secrets`) without modifying its
    /// filesystem permissions or creating missing parent directories.
    ///
    /// Resolves symlinks to a canonical regular file and enforces on Unix that the target file
    /// is owned by `root` (`uid == 0`) or the current effective UID and has no group-write or
    /// world-accessible permission bits (`mode & 0o027 == 0`, permitting `0400`/`0440`/`0600`).
    /// `<data_dir>/.vault.key` continues to use [`Self::load_or_init_at_path`] with strict `O_NOFOLLOW`.
    pub fn load_from_key_file(key_path: &Path) -> Result<Self> {
        let _link_meta = fs::symlink_metadata(key_path).map_err(|e| {
            MonarrError::Config(format!(
                "failed inspecting vault key file '{}': {e}",
                key_path.display()
            ))
        })?;
        let resolved_path = fs::canonicalize(key_path).map_err(|e| {
            MonarrError::Config(format!(
                "failed resolving vault key file '{}': {e}",
                key_path.display()
            ))
        })?;
        let resolved_meta = fs::symlink_metadata(&resolved_path).map_err(|e| {
            MonarrError::Config(format!(
                "failed inspecting resolved vault key file '{}': {e}",
                resolved_path.display()
            ))
        })?;
        if !resolved_meta.file_type().is_file() {
            return Err(MonarrError::Config(format!(
                "vault key file '{}' is not a regular file",
                key_path.display()
            )));
        }
        #[cfg(unix)]
        let raw_text = {
            use std::io::Read as _;
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
            let mut file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
                .open(&resolved_path)
                .map_err(|e| {
                    MonarrError::Config(format!(
                        "failed opening vault key file '{}': {e} (for Kubernetes Secret mounts, use subPath with defaultMode: 0400)",
                        key_path.display()
                    ))
                })?;
            let opened_meta = file.metadata().map_err(|e| {
                MonarrError::Config(format!(
                    "failed inspecting vault key file '{}': {e}",
                    key_path.display()
                ))
            })?;
            if !opened_meta.is_file() {
                return Err(MonarrError::Config(format!(
                    "vault key file '{}' is not a regular file",
                    key_path.display()
                )));
            }
            let euid = rustix::process::geteuid().as_raw();
            let owner_uid = opened_meta.uid();
            if owner_uid != 0 && owner_uid != euid {
                return Err(MonarrError::Config(format!(
                    "vault key file '{}' is owned by untrusted uid {owner_uid} (expected root or current uid {euid})",
                    key_path.display()
                )));
            }
            let mode = opened_meta.permissions().mode() & 0o777;
            if mode & 0o027 != 0 {
                return Err(MonarrError::Config(format!(
                    "vault key file '{}' has permissive mode {mode:03o}; restrict permissions to 0400, 0440, or 0600 (no group-write or world access; for Kubernetes Secret mounts, use defaultMode: 0400/0440 or subPath with defaultMode: 0400)",
                    key_path.display()
                )));
            }
            let mut buf = Zeroizing::new(String::with_capacity(128));
            file.read_to_string(&mut buf).map_err(|e| {
                MonarrError::Config(format!(
                    "failed reading vault key file '{}': {e}",
                    key_path.display()
                ))
            })?;
            buf
        };
        #[cfg(not(unix))]
        let raw_text = {
            use std::io::Read as _;
            let mut file = fs::File::open(key_path).map_err(|e| {
                MonarrError::Config(format!(
                    "failed opening vault key file '{}': {e}",
                    key_path.display()
                ))
            })?;
            let opened_meta = file.metadata().map_err(|e| {
                MonarrError::Config(format!(
                    "failed inspecting vault key file '{}': {e}",
                    key_path.display()
                ))
            })?;
            if !opened_meta.is_file() {
                return Err(MonarrError::Config(format!(
                    "vault key file '{}' is not a regular file",
                    key_path.display()
                )));
            }
            let mut buf = Zeroizing::new(String::with_capacity(128));
            file.read_to_string(&mut buf).map_err(|e| {
                MonarrError::Config(format!(
                    "failed reading vault key file '{}': {e}",
                    key_path.display()
                ))
            })?;
            buf
        };
        let decoded = decode_master_key_material(raw_text.trim())?;
        Ok(Self::from_raw_key(*decoded))
    }

    pub fn load_or_init_at_path(key_path: &Path) -> Result<Self> {
        if let Some(parent) = key_path.parent() {
            fs::create_dir_all(parent)?;
            set_dir_owner_only(parent);
        }

        match fs::symlink_metadata(key_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(MonarrError::Config(format!(
                        "refusing symlink at vault master key '{}'",
                        key_path.display()
                    )));
                }
                if !meta.file_type().is_file() {
                    return Err(MonarrError::Config(format!(
                        "vault master key '{}' is not a regular file",
                        key_path.display()
                    )));
                }
                #[cfg(unix)]
                {
                    use std::io::Read as _;
                    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
                    let mut file = fs::OpenOptions::new()
                        .read(true)
                        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
                        .open(key_path)
                        .map_err(|e| {
                            MonarrError::Config(format!(
                                "failed opening vault master key '{}': {e}",
                                key_path.display()
                            ))
                        })?;
                    let opened_meta = file.metadata().map_err(|e| {
                        MonarrError::Config(format!(
                            "failed inspecting vault master key '{}': {e}",
                            key_path.display()
                        ))
                    })?;
                    if !opened_meta.is_file() {
                        return Err(MonarrError::Config(format!(
                            "vault master key '{}' is not a regular file",
                            key_path.display()
                        )));
                    }
                    let mode = opened_meta.permissions().mode() & 0o777;
                    if mode & 0o077 != 0 {
                        return Err(MonarrError::Config(format!(
                            "vault master key '{}' has permissive mode {mode:03o}; run `chmod 600` (or 0400) before starting Monarr",
                            key_path.display()
                        )));
                    }
                    let mut raw_text = Zeroizing::new(String::with_capacity(128));
                    file.read_to_string(&mut raw_text).map_err(|e| {
                        MonarrError::Config(format!(
                            "failed reading vault master key '{}': {e}",
                            key_path.display()
                        ))
                    })?;
                    let decoded = decode_master_key_material(raw_text.trim())?;
                    if mode != 0o400 && mode != 0o600 {
                        file.set_permissions(fs::Permissions::from_mode(0o600))
                            .map_err(|e| {
                                MonarrError::Config(format!(
                                    "failed tightening vault master key '{}' permissions to 0600: {e}",
                                    key_path.display()
                                ))
                            })?;
                        let updated_mode = file
                            .metadata()
                            .map_err(|e| {
                                MonarrError::Config(format!(
                                    "failed re-checking vault master key '{}' permissions: {e}",
                                    key_path.display()
                                ))
                            })?
                            .permissions()
                            .mode()
                            & 0o777;
                        if updated_mode & 0o077 != 0 {
                            return Err(MonarrError::Config(format!(
                                "vault master key '{}' retained permissive mode {updated_mode:03o} after chmod 0600",
                                key_path.display()
                            )));
                        }
                    }
                    return Ok(Self::from_raw_key(*decoded));
                }
                #[cfg(not(unix))]
                {
                    let mut file = fs::File::open(key_path).map_err(|e| {
                        MonarrError::Config(format!(
                            "failed opening vault master key '{}': {e}",
                            key_path.display()
                        ))
                    })?;
                    let opened_meta = file.metadata().map_err(|e| {
                        MonarrError::Config(format!(
                            "failed inspecting vault master key '{}': {e}",
                            key_path.display()
                        ))
                    })?;
                    if !opened_meta.is_file() {
                        return Err(MonarrError::Config(format!(
                            "vault master key '{}' is not a regular file",
                            key_path.display()
                        )));
                    }
                    let mut raw_text = Zeroizing::new(String::with_capacity(128));
                    std::io::Read::read_to_string(&mut file, &mut raw_text).map_err(|e| {
                        MonarrError::Config(format!(
                            "failed reading vault master key '{}': {e}",
                            key_path.display()
                        ))
                    })?;
                    let decoded = decode_master_key_material(raw_text.trim())?;
                    return Ok(Self::from_raw_key(*decoded));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(MonarrError::Config(format!(
                    "failed inspecting vault master key '{}': {e}",
                    key_path.display()
                )));
            }
        }

        let rng = SystemRandom::new();
        let mut raw = Zeroizing::new([0u8; 32]);
        rng.fill(raw.as_mut()).map_err(|_| {
            MonarrError::Internal("system CSPRNG failure generating vault key".into())
        })?;
        let hex_key = Zeroizing::new(hex::encode(raw.as_ref()));

        write_owner_only_file(key_path, hex_key.as_bytes())?;
        Ok(Self {
            master_key: raw,
            rng,
        })
    }

    pub fn key_path_for(data_dir: &Path) -> PathBuf {
        data_dir.join(VAULT_KEY_FILENAME)
    }

    /// Generate a fresh 32-byte CSPRNG `SecretVault` along with its `0600`-ready
    /// hex key encoding wrapped in `Zeroizing<String>`.
    pub fn generate_random() -> Result<(Self, Zeroizing<String>)> {
        let rng = SystemRandom::new();
        let mut raw = Zeroizing::new([0u8; 32]);
        rng.fill(raw.as_mut()).map_err(|_| {
            MonarrError::Internal("system CSPRNG failure generating vault key".into())
        })?;
        let hex_key = Zeroizing::new(hex::encode(raw.as_ref()));
        Ok((
            Self {
                master_key: raw,
                rng,
            },
            hex_key,
        ))
    }

    /// Load the existing master key at `key_path`, durably back up its exact key material to
    /// `backup_path` (`0600`, `O_NOFOLLOW`, `sync_all()` + atomic rename), and stage a fresh
    /// 32-byte CSPRNG key at `<key_path>.new.<uuid>` (`0600`, `O_NOFOLLOW`, `sync_all()`).
    ///
    /// Returns `(old_vault, new_vault, staged_new_key_path)`. Call [`Self::commit_staged_key`]
    /// only after the SQLite re-seal transaction commits durably.
    pub fn backup_and_stage_rotated_key(
        key_path: &Path,
        backup_path: &Path,
    ) -> Result<(Self, Self, PathBuf)> {
        if key_path == backup_path {
            return Err(MonarrError::Config(
                "vault key backup_path must differ from active key_path".into(),
            ));
        }
        let active_meta = fs::symlink_metadata(key_path).map_err(|e| {
            MonarrError::Config(format!(
                "failed inspecting active vault key '{}': {e}",
                key_path.display()
            ))
        })?;
        if active_meta.file_type().is_symlink() {
            return Err(MonarrError::Config(format!(
                "refusing symlink at active vault key '{}'",
                key_path.display()
            )));
        }
        if let Ok(meta) = fs::symlink_metadata(backup_path) {
            if meta.file_type().is_symlink() {
                return Err(MonarrError::Config(format!(
                    "refusing symlink at vault key backup '{}'",
                    backup_path.display()
                )));
            }
        }
        let old_vault = Self::load_from_key_file(key_path)?;
        let old_hex = Zeroizing::new(hex::encode(old_vault.master_key.as_ref()));

        let parent = key_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if let Some(bak_parent) = backup_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(bak_parent)?;
            set_dir_owner_only(bak_parent);
        }

        let stage_id = uuid::Uuid::new_v4().simple().to_string();
        let staged_bak = backup_path.with_extension(format!("bak.tmp.{stage_id}"));
        write_owner_only_file(&staged_bak, old_hex.as_bytes())?;
        if let Err(e) = fs::rename(&staged_bak, backup_path) {
            let _ = fs::remove_file(&staged_bak);
            return Err(MonarrError::Io(e));
        }
        if let Some(bak_parent) = backup_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            if let Ok(dir) = fs::File::open(bak_parent) {
                let _ = dir.sync_all();
            }
        }
        let verified_bak = Self::load_from_key_file(backup_path)?;
        if verified_bak.master_key.as_ref() != old_vault.master_key.as_ref() {
            return Err(MonarrError::Internal(
                "vault key backup verification mismatch".into(),
            ));
        }

        let (new_vault, new_hex) = Self::generate_random()?;
        let key_name = key_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(VAULT_KEY_FILENAME);
        let staged_new = parent.join(format!("{key_name}.new.{stage_id}"));
        write_owner_only_file(&staged_new, new_hex.as_bytes())?;
        let verified_new = Self::load_from_key_file(&staged_new)?;
        if verified_new.master_key.as_ref() != new_vault.master_key.as_ref() {
            let _ = fs::remove_file(&staged_new);
            return Err(MonarrError::Internal(
                "staged new vault key verification mismatch".into(),
            ));
        }
        Ok((old_vault, new_vault, staged_new))
    }

    /// Atomically replace `key_path` with `staged_new_key_path` and fsync the parent directory.
    pub fn commit_staged_key(staged_new_key_path: &Path, key_path: &Path) -> Result<()> {
        let link_meta = fs::symlink_metadata(key_path).map_err(|e| {
            MonarrError::Config(format!(
                "failed inspecting vault key file '{}' before atomic commit: {e}",
                key_path.display()
            ))
        })?;
        if link_meta.file_type().is_symlink() {
            return Err(MonarrError::Config(format!(
                "refusing to overwrite symlink at vault key '{}'",
                key_path.display()
            )));
        }
        fs::rename(staged_new_key_path, key_path)?;
        if let Some(parent) = key_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            if let Ok(dir) = fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    }

    /// Encrypt `plaintext` with AES-256-GCM binding AAD to `monarr-secret-v1:<key_name>`.
    pub fn seal(&self, key_name: &str, plaintext: &str) -> Result<(Vec<u8>, [u8; NONCE_LEN])> {
        let mut aad_bytes = Vec::with_capacity(AAD_PREFIX.len() + key_name.len());
        aad_bytes.extend_from_slice(AAD_PREFIX);
        aad_bytes.extend_from_slice(key_name.as_bytes());
        self.seal_with_aad(&aad_bytes, plaintext)
    }

    /// Encrypt `plaintext` with AES-256-GCM using an explicit caller-supplied AAD.
    pub fn seal_with_aad(&self, aad: &[u8], plaintext: &str) -> Result<(Vec<u8>, [u8; NONCE_LEN])> {
        let mut nonce_bytes = [0u8; NONCE_LEN];
        self.rng
            .fill(&mut nonce_bytes)
            .map_err(|_| MonarrError::Internal("CSPRNG failed generating AES-GCM nonce".into()))?;

        let unbound = UnboundKey::new(&AES_256_GCM, self.master_key.as_ref())
            .map_err(|_| MonarrError::Internal("invalid AES-256-GCM master key".into()))?;
        let aead_key = LessSafeKey::new(unbound);

        let mut in_out = Zeroizing::new(plaintext.as_bytes().to_vec());
        aead_key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce_bytes),
                Aad::from(aad),
                &mut *in_out,
            )
            .map_err(|_| MonarrError::Internal("AES-256-GCM seal failed".into()))?;

        Ok((std::mem::take(&mut *in_out), nonce_bytes))
    }

    /// Decrypt `ciphertext` (with appended GCM tag) under AES-256-GCM verifying AAD for `key_name`.
    pub fn open(&self, key_name: &str, ciphertext: &[u8], nonce: &[u8]) -> Result<SecretString> {
        let mut aad_bytes = Vec::with_capacity(AAD_PREFIX.len() + key_name.len());
        aad_bytes.extend_from_slice(AAD_PREFIX);
        aad_bytes.extend_from_slice(key_name.as_bytes());
        self.open_with_aad(&aad_bytes, ciphertext, nonce)
            .map_err(|_| {
                MonarrError::Policy(format!(
                    "failed decrypting secret '{key_name}': invalid vault key, wrong key name, or tampered ciphertext"
                ))
            })
    }

    /// Decrypt `ciphertext` (with appended GCM tag) under AES-256-GCM verifying an explicit AAD.
    pub fn open_with_aad(
        &self,
        aad: &[u8],
        ciphertext: &[u8],
        nonce: &[u8],
    ) -> Result<SecretString> {
        if nonce.len() != NONCE_LEN {
            return Err(MonarrError::Parse(format!(
                "invalid secret nonce length {} (expected {NONCE_LEN})",
                nonce.len()
            )));
        }
        let mut nonce_arr = [0u8; NONCE_LEN];
        nonce_arr.copy_from_slice(nonce);

        let unbound = UnboundKey::new(&AES_256_GCM, self.master_key.as_ref())
            .map_err(|_| MonarrError::Internal("invalid AES-256-GCM master key".into()))?;
        let aead_key = LessSafeKey::new(unbound);

        let mut buf = Zeroizing::new(ciphertext.to_vec());
        let plain_slice = aead_key
            .open_in_place(
                Nonce::assume_unique_for_key(nonce_arr),
                Aad::from(aad),
                &mut buf,
            )
            .map_err(|_| {
                MonarrError::Policy(
                    "failed decrypting sealed payload: invalid vault key, wrong AAD, or tampered ciphertext".into(),
                )
            })?;
        let s = std::str::from_utf8(plain_slice).map_err(|_| {
            MonarrError::Parse("decrypted secret payload is not valid UTF-8".into())
        })?;
        Ok(SecretString::new(s.to_string()))
    }

    /// Deterministically derive a domain-separated 32-byte subkey from the vault master key
    /// via `HKDF-SHA256` with the supplied `info` label.
    pub fn derive_subkey(&self, info: &[u8]) -> Zeroizing<[u8; 32]> {
        struct Len32;
        impl ring::hkdf::KeyType for Len32 {
            fn len(&self) -> usize {
                32
            }
        }
        let salt = ring::hkdf::Salt::new(ring::hkdf::HKDF_SHA256, b"");
        let prk = salt.extract(self.master_key.as_ref());
        let info_slices = [info];
        let okm = prk
            .expand(&info_slices, Len32)
            .expect("HKDF-SHA256 expand for 32 bytes is infallible");
        let mut out = Zeroizing::new([0u8; 32]);
        okm.fill(out.as_mut())
            .expect("HKDF-SHA256 fill for 32 bytes is infallible");
        out
    }
}

fn decode_master_key_material(raw: &str) -> Result<Zeroizing<[u8; 32]>> {
    if raw.len() == 64 && raw.chars().all(|c| c.is_ascii_hexdigit()) {
        let bytes = Zeroizing::new(
            hex::decode(raw)
                .map_err(|e| MonarrError::Config(format!("invalid hex vault key: {e}")))?,
        );
        if bytes.len() == 32 {
            let mut out = Zeroizing::new([0u8; 32]);
            out.copy_from_slice(&bytes);
            return Ok(out);
        }
    }
    if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(raw) {
        let z = Zeroizing::new(bytes);
        if z.len() == 32 {
            let mut out = Zeroizing::new([0u8; 32]);
            out.copy_from_slice(&z);
            return Ok(out);
        }
    }
    Err(MonarrError::Config(
        "vault master key must be 64 hex chars (32 bytes) or 32-byte base64".into(),
    ))
}

fn write_owner_only_file(path: &Path, data: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(path)?;
        f.write_all(data)?;
        f.sync_all()?;
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = f.metadata()?.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                f.set_permissions(fs::Permissions::from_mode(0o600))
                    .map_err(|e| {
                        MonarrError::Config(format!(
                            "failed setting mode 0600 on new vault master key '{}': {e}",
                            path.display()
                        ))
                    })?;
                let verified_mode = f.metadata()?.permissions().mode() & 0o777;
                if verified_mode & 0o077 != 0 {
                    return Err(MonarrError::Config(format!(
                        "new vault master key '{}' retained permissive mode {verified_mode:03o}",
                        path.display()
                    )));
                }
            }
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            if let Ok(dir) = fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        f.write_all(data)?;
        f.sync_all()?;
        Ok(())
    }
}

fn set_dir_owner_only(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn vault_seal_open_aad_tamper_and_permissions_work() {
        let dir = tempdir().unwrap();
        let key_path = dir.path().join(".vault.key");
        let vault = SecretVault::load_or_init_at_path(&key_path).unwrap();
        assert!(key_path.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let (mut ct, nonce) = vault
            .seal("btn.api_key", "super_secret_btn_key_9999")
            .unwrap();
        assert_ne!(ct, b"super_secret_btn_key_9999");

        let opened = vault.open("btn.api_key", &ct, &nonce).unwrap();
        assert_eq!(opened.expose_secret(), "super_secret_btn_key_9999");

        // Wrong AAD key name rejects decryption cleanly.
        assert!(vault.open("other.key", &ct, &nonce).is_err());

        // Bit-flipped ciphertext rejects authentication tag cleanly.
        ct[0] ^= 0xff;
        assert!(vault.open("btn.api_key", &ct, &nonce).is_err());

        // Masking preserves only tail on >=12 char secrets.
        assert_eq!(mask_secret_hint("short"), "••••");
        assert_eq!(mask_secret_hint("abcdefghijkl"), "••••ijkl");
        assert!(format!("{vault:?}").contains("REDACTED"));
    }

    #[test]
    fn vault_key_file_takes_precedence_and_supports_readonly_mount() {
        let data_dir = tempdir().unwrap();
        let secret_dir = tempdir().unwrap();
        let secret_file = secret_dir.path().join("monarr.vault.key");
        let hex_key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        fs::write(&secret_file, format!("{hex_key}\n")).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&secret_file, fs::Permissions::from_mode(0o400)).unwrap();
        }

        // Write a different key into data_dir/.vault.key to verify key_file wins.
        let alt_key = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        fs::write(data_dir.path().join(".vault.key"), alt_key).unwrap();

        let vault_from_file = SecretVault::load_or_init_with_overrides(
            data_dir.path(),
            Some(secret_file.to_str().unwrap()),
            Some(alt_key),
        )
        .unwrap();

        let expected = SecretVault::load_from_key_file(&secret_file).unwrap();
        let (ct, nonce) = expected.seal("test.key", "hello-vault").unwrap();
        let opened = vault_from_file.open("test.key", &ct, &nonce).unwrap();
        assert_eq!(opened.expose_secret(), "hello-vault");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&secret_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                mode, 0o400,
                "load_from_key_file must preserve 0400 read-only permissions"
            );
        }
    }

    #[test]
    fn vault_seal_with_aad_and_derive_subkey_are_domain_separated() {
        let v1 = SecretVault::from_raw_key([0x11; 32]);
        let v2 = SecretVault::from_raw_key([0x22; 32]);

        let (ct, nonce) = v1
            .seal_with_aad(
                b"monarr-livetv-url-v1:stream-1",
                "https://u:p@iptv.example/1.ts",
            )
            .unwrap();
        let opened = v1
            .open_with_aad(b"monarr-livetv-url-v1:stream-1", &ct, &nonce)
            .unwrap();
        assert_eq!(opened.expose_secret(), "https://u:p@iptv.example/1.ts");
        assert!(v1
            .open_with_aad(b"monarr-livetv-url-v1:stream-2", &ct, &nonce)
            .is_err());

        let p1 = v1.derive_subkey(b"monarr-livetv-pepper-v1");
        let p1_again = v1.derive_subkey(b"monarr-livetv-pepper-v1");
        let p1_other = v1.derive_subkey(b"monarr-other-v1");
        let p2 = v2.derive_subkey(b"monarr-livetv-pepper-v1");
        assert_eq!(p1, p1_again);
        assert_ne!(p1, p1_other);
        assert_ne!(p1, p2);
    }

    #[test]
    fn vault_load_or_init_rejects_symlink_and_derives_zeroizing_subkey() {
        let dir = tempdir().unwrap();
        let target_dir = tempdir().unwrap();
        let real_key = target_dir.path().join("real.key");
        let hex_key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        fs::write(&real_key, hex_key).unwrap();

        let subkey_holder = SecretVault::from_raw_key([0x55; 32]);
        let derived: Zeroizing<[u8; 32]> = subkey_holder.derive_subkey(b"monarr-subkey-test-v1");
        assert_eq!(derived.len(), 32);

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let vault_symlink = dir.path().join(".vault.key");
            symlink(&real_key, &vault_symlink).unwrap();
            let err = SecretVault::load_or_init_at_path(&vault_symlink).unwrap_err();
            assert!(
                err.to_string().contains("symlink"),
                "expected symlink rejection, got: {err}"
            );

            let dangling_dir = tempdir().unwrap();
            let dangling_symlink = dangling_dir.path().join(".vault.key");
            symlink(target_dir.path().join("does-not-exist"), &dangling_symlink).unwrap();
            let err_dangling = SecretVault::load_or_init_at_path(&dangling_symlink).unwrap_err();
            assert!(
                err_dangling.to_string().contains("symlink"),
                "expected dangling symlink rejection, got: {err_dangling}"
            );

            // Explicit load_from_key_file (MONARR_VAULT_KEY_FILE) supports Kubernetes ..data/key
            // symlinks resolving to a canonical regular file with mode & 0o027 == 0 (0400/0440/0600),
            // while rejecting dangling symlinks, group-writable (0660), and world-readable (0644) targets.
            use std::os::unix::fs::PermissionsExt;
            let err_dangling_key = SecretVault::load_from_key_file(&dangling_symlink).unwrap_err();
            assert!(
                err_dangling_key.to_string().contains("resolving"),
                "expected dangling symlink rejection from load_from_key_file, got: {err_dangling_key}"
            );

            fs::set_permissions(&real_key, fs::Permissions::from_mode(0o644)).unwrap();
            let err_perm = SecretVault::load_from_key_file(&real_key).unwrap_err();
            assert!(
                err_perm.to_string().contains("permissive mode")
                    && err_perm.to_string().contains("subPath")
                    && err_perm.to_string().contains("defaultMode: 0400"),
                "expected 0644 rejection with K8s hint from load_from_key_file, got: {err_perm}"
            );

            fs::set_permissions(&real_key, fs::Permissions::from_mode(0o660)).unwrap();
            let err_group_write = SecretVault::load_from_key_file(&vault_symlink).unwrap_err();
            assert!(
                err_group_write.to_string().contains("permissive mode"),
                "expected 0660 group-write rejection from load_from_key_file, got: {err_group_write}"
            );

            // Simulate Kubernetes Secret volume projection: ..2026_12/key (0440) <- ..data <- key.
            let k8s_dir = tempdir().unwrap();
            let k8s_ver = k8s_dir.path().join("..2026_12");
            fs::create_dir_all(&k8s_ver).unwrap();
            let k8s_target = k8s_ver.join("vault_key");
            fs::copy(&real_key, &k8s_target).unwrap();
            fs::set_permissions(&k8s_target, fs::Permissions::from_mode(0o440)).unwrap();
            symlink("..2026_12", k8s_dir.path().join("..data")).unwrap();
            let k8s_mounted_key = k8s_dir.path().join("vault_key");
            symlink("..data/vault_key", &k8s_mounted_key).unwrap();

            let loaded = SecretVault::load_from_key_file(&k8s_mounted_key).unwrap();
            let (ct, nonce) = loaded.seal("k8s.secret", "mounted").unwrap();
            assert_eq!(
                loaded
                    .open("k8s.secret", &ct, &nonce)
                    .unwrap()
                    .expose_secret(),
                "mounted"
            );
            fs::set_permissions(&real_key, fs::Permissions::from_mode(0o600)).unwrap();
        }

        let eph = SecretVault::try_ephemeral().unwrap();
        let (ct, nonce) = eph.seal("eph.key", "ephemeral-secret").unwrap();
        assert_eq!(
            eph.open("eph.key", &ct, &nonce).unwrap().expose_secret(),
            "ephemeral-secret"
        );
    }

    #[test]
    fn vault_load_existing_never_creates_key_and_ignores_stray_vault_key() {
        let dir = tempdir().unwrap();
        let hex_key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

        // Missing .vault.key must fail without creating it.
        assert!(SecretVault::load_existing_with_overrides(dir.path(), None, None).is_err());
        assert!(!dir.path().join(".vault.key").exists());

        // Stray plaintext vault.key must be ignored when .vault.key is absent.
        let stray_key = dir.path().join("vault.key");
        fs::write(&stray_key, hex_key).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&stray_key, fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert!(SecretVault::load_existing_with_overrides(dir.path(), None, None).is_err());
        assert!(!dir.path().join(".vault.key").exists());

        // Explicit env key works without creating .vault.key.
        let from_env =
            SecretVault::load_existing_with_overrides(dir.path(), None, Some(hex_key)).unwrap();
        let (ct, nonce) = from_env.seal("slot", "secret").unwrap();
        assert!(!dir.path().join(".vault.key").exists());

        // Canonical .vault.key with 0o600 succeeds.
        let canonical = dir.path().join(".vault.key");
        fs::write(&canonical, hex_key).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&canonical, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let loaded = SecretVault::load_existing_with_overrides(dir.path(), None, None).unwrap();
        assert_eq!(
            loaded.open("slot", &ct, &nonce).unwrap().expose_secret(),
            "secret"
        );
    }

    #[test]
    fn load_or_init_at_path_rejects_permissive_mode_and_passkey_slots_exist() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempdir().unwrap();
            let key_path = dir.path().join(".vault.key");
            let hex_key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
            fs::write(&key_path, hex_key).unwrap();
            fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644)).unwrap();
            let err = SecretVault::load_or_init_at_path(&key_path).unwrap_err();
            assert!(
                err.to_string().contains("permissive mode")
                    && err.to_string().contains("chmod 600"),
                "expected fail-closed permissive mode error, got: {err}"
            );
            fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600)).unwrap();
            assert!(SecretVault::load_or_init_at_path(&key_path).is_ok());
            // Owner-only 0o400 must remain accepted without weakening permissions.
            fs::set_permissions(&key_path, fs::Permissions::from_mode(0o400)).unwrap();
            assert!(SecretVault::load_or_init_at_path(&key_path).is_ok());
            assert_eq!(
                fs::metadata(&key_path).unwrap().permissions().mode() & 0o777,
                0o400
            );
        }

        for (domain, expected_slot) in [
            ("broadcasthe.net", "btn.passkey"),
            ("landof.tv", "btn.passkey"),
            ("passthepopcorn.me", "ptp.passkey"),
            ("hdbits.org", "hdbits.passkey"),
            ("beyond-hd.me", "bhd.passkey"),
            ("blutopia.cc", "blu.passkey"),
            ("aither.cc", "aither.passkey"),
            ("redacted.sh", "red.passkey"),
            ("orpheus.network", "ops.passkey"),
            ("morethantv.me", "mtv.passkey"),
            ("torrentleech.org", "tl.passkey"),
            ("iptorrents.com", "ipt.passkey"),
            ("filelist.io", "filelist.passkey"),
            ("anthelion.me", "ant.passkey"),
            ("gazellegames.net", "ggn.passkey"),
            ("myanonamouse.net", "mam.passkey"),
        ] {
            let (slot, _) = crate::canonical_passkey_slot(domain);
            assert_eq!(slot, expected_slot, "domain {domain}");
            assert!(
                lookup_known_secret(&slot).is_some(),
                "passkey slot '{slot}' for '{domain}' missing from KNOWN_SECRETS"
            );
        }
    }

    #[test]
    fn vault_backup_and_stage_rotated_key_preserves_backup_and_swaps_atomically() {
        let dir = tempdir().unwrap();
        let key_path = dir.path().join(".vault.key");
        let bak_path = dir.path().join(".vault.key.bak");
        let initial = SecretVault::load_or_init_at_path(&key_path).unwrap();
        let (ct_old, nonce_old) = initial.seal("btn.api_key", "secret-v1").unwrap();

        let (old_v, new_v, staged_path) =
            SecretVault::backup_and_stage_rotated_key(&key_path, &bak_path).unwrap();
        assert_eq!(
            old_v
                .open("btn.api_key", &ct_old, &nonce_old)
                .unwrap()
                .expose_secret(),
            "secret-v1"
        );
        assert!(new_v.open("btn.api_key", &ct_old, &nonce_old).is_err());

        let (ct_new, nonce_new) = new_v.seal("btn.api_key", "secret-v1").unwrap();
        SecretVault::commit_staged_key(&staged_path, &key_path).unwrap();
        assert!(!staged_path.exists());

        let active = SecretVault::load_from_key_file(&key_path).unwrap();
        let backup = SecretVault::load_from_key_file(&bak_path).unwrap();
        assert_eq!(
            active
                .open("btn.api_key", &ct_new, &nonce_new)
                .unwrap()
                .expose_secret(),
            "secret-v1"
        );
        assert!(active.open("btn.api_key", &ct_old, &nonce_old).is_err());
        assert_eq!(
            backup
                .open("btn.api_key", &ct_old, &nonce_old)
                .unwrap()
                .expose_secret(),
            "secret-v1"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&key_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(&bak_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn swarm_known_secrets_registered_and_seal_with_dedicated_aad() {
        let vault = SecretVault::try_ephemeral().unwrap();
        for key in [
            "swarm.node_ed25519_pkcs8",
            "swarm.capmail_token",
            "swarm.billing_token",
            "swarm.voucher_blinding_seed",
            "swarm.standing_lease",
            "swarm.renewal_source",
            "swarm.epoch_psk",
        ] {
            assert!(
                lookup_known_secret(key).is_some(),
                "expected '{key}' in KNOWN_SECRETS"
            );
            let (ct, nonce) = vault
                .seal_with_aad(b"monarr-swarm-key-v1:", "sample-val")
                .unwrap();
            assert_eq!(
                vault
                    .open_with_aad(b"monarr-swarm-key-v1:", &ct, &nonce)
                    .unwrap()
                    .expose_secret(),
                "sample-val"
            );
            assert!(vault.open(key, &ct, &nonce).is_err());
        }
    }

    #[test]
    fn prowlarr_is_retired_from_known_secrets_and_entries_have_distinct_guidance() {
        assert!(
            lookup_known_secret("prowlarr.api_key").is_none(),
            "prowlarr.api_key must not appear in KNOWN_SECRETS"
        );
        let mut seen_keys = std::collections::HashSet::new();
        let mut seen_descriptions = std::collections::HashSet::new();
        let mut seen_hints = std::collections::HashSet::new();
        for spec in KNOWN_SECRETS {
            assert!(
                seen_keys.insert(spec.key),
                "duplicate KNOWN_SECRETS key: {}",
                spec.key
            );
            let desc = spec.description.trim();
            let hint = spec.setup_hint.trim();
            assert!(!desc.is_empty(), "empty description on {}", spec.key);
            assert!(!hint.is_empty(), "empty setup_hint on {}", spec.key);
            assert_ne!(
                desc, hint,
                "description and setup_hint must differ on {}",
                spec.key
            );
            assert!(
                seen_descriptions.insert(desc),
                "duplicate description on {}",
                spec.key
            );
            assert!(
                seen_hints.insert(hint),
                "duplicate setup_hint on {}",
                spec.key
            );
        }
    }
}
