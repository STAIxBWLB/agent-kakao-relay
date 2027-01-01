//! `~/.agent-kakao-relay/config.yaml` loading, validation, and saving.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use jiff::{tz::TimeZone, Timestamp, ZonedDateTime};
use serde::{Deserialize, Serialize};

pub const DEFAULT_SYNC_ROOT: &str = "~/kakao-relay-data";
/// Only for an explicit first-run choice. Omitted keys in older profiles
/// must continue using their original data folder.
pub const SETUP_SYNC_ROOT: &str = "~/Documents/agent-kakao-relay";
pub const DEFAULT_BIND: &str = "127.0.0.1:8787";
pub const DEFAULT_POLL_INTERVAL_SECONDS: u64 = 300;
pub const MIN_POLL_INTERVAL_SECONDS: u64 = 60;
pub const DEFAULT_READ_LIMIT: u32 = 30;
/// Two ring entries per dated message (legacy and dated), with room for
/// two windows. A read can file up to MAX_READ_LIMIT + 1 loaded messages,
/// at most 202 pushes into the 400-entry ring.
pub const MAX_READ_LIMIT: u32 = (crate::poller::RING_CAPACITY / 4) as u32;
pub const DEFAULT_SCHEDULE_TIME: &str = "03:00";
pub const DEFAULT_FILES_MAX_MB: u64 = 50;
pub const DEFAULT_FILES_PER_CYCLE_LIMIT: u32 = 30;
pub const DEFAULT_FILES_MAX_PAGES: u32 = 5;
pub const DEFAULT_FILES_HELPER: &str = "auto";
pub const DEFAULT_FILES_ROOM_TIME_BUDGET_SECS: u64 = 120;

pub(crate) const CONFIG_CHANGED: &str = "Config changed on disk. Reload the relay";

/// The one log line for a config that still has the removed `kmsg:` block:
/// `self_chat` is migrated, every other `kmsg.*` key is ignored.
const KMSG_NOTE: &str = "config: the kmsg: section was removed; kmsg.self_chat was migrated to kakao.self_chat, every other kmsg.* key is ignored";

/// The daemon is the only first-run writer, including in a setup bundle.
pub const DEFAULT_CONFIG_YAML: &str = r#"schedule:
  time: "03:00"
chats: []
media:
  cache_dirs: []
files:
  enabled: false
send:
  enabled: false
ui:
  bind: 127.0.0.1:8787
"#;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub kakao: KakaoConfig,
    /// Omitted for the Mac's current time zone, including on config saves.
    /// This applies to legacy interval runs and manual reads too.
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "read_zone",
        serialize_with = "write_zone"
    )]
    pub timezone: Option<TimeZone>,
    /// `None` preserves legacy interval polling for existing configs. The
    /// seeded config includes a schedule block and therefore uses daily mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule: Option<ScheduleConfig>,
    /// Legacy setting retained so existing config files continue to load.
    /// The daemon now uses a fixed 60-second schedule heartbeat instead.
    pub poll_interval_seconds: u64,
    pub read_limit: u32,
    pub sync_root: String,
    pub chats: Vec<ChatConfig>,
    /// Storage locations retained across a change of display title.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub renamed_slugs: std::collections::BTreeMap<String, String>,
    pub media: MediaConfig,
    /// Attachment capture. `#[serde(default)]` keeps configs written before
    /// the feature existed loadable.
    #[serde(default)]
    pub files: FilesConfig,
    #[serde(skip_serializing_if = "ExportConfig::is_default")]
    pub export: ExportConfig,
    pub collect: CollectConfig,
    pub send: SendConfig,
    pub ui: UiConfig,
    /// Unknown top-level keys, preserved verbatim across load/save. Without
    /// this, an older build's `Config` silently drops any section a newer
    /// build added (e.g. `files:`) the next time it rewrites config.yaml.
    /// The removed `kmsg:` block rides along here too, so a rollback build
    /// still reads it.
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, serde_yaml::Value>,
    /// `KMSG_NOTE` when a `kmsg:` block was migrated on load; the daemon
    /// logs it once per process. Never serialized.
    #[serde(skip)]
    pub kmsg_note: Option<String>,
    /// Freeze an instant, leaving the actual zone conversion under test.
    #[cfg(test)]
    #[serde(skip)]
    pub(crate) test_now: Option<Timestamp>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleConfig {
    /// Daily collection target in strict 24-hour local HH:MM.
    pub time: String,
}

fn read_zone<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<TimeZone>, D::Error> {
    let name = String::deserialize(input)?;
    TimeZone::get(&name)
        .ok()
        .filter(|zone| zone.iana_name().is_some())
        .map(Some)
        .ok_or_else(|| serde::de::Error::custom("timezone must be an IANA name such as Asia/Seoul, or omitted for the Mac time zone"))
}

fn write_zone<S: serde::Serializer>(zone: &Option<TimeZone>, output: S) -> Result<S::Ok, S::Error> {
    let name = zone
        .as_ref()
        .and_then(TimeZone::iana_name)
        .ok_or_else(|| serde::ser::Error::custom("timezone requires an IANA name"))?;
    output.serialize_str(name)
}

impl Default for ScheduleConfig {
    fn default() -> Self {
        Self {
            time: DEFAULT_SCHEDULE_TIME.to_string(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct KakaoConfig {
    /// The room the UI send test targets: the user's own chat. No default —
    /// set it in config.yaml. `kmsg.self_chat` from before the kmsg removal
    /// is migrated here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub self_chat: Option<String>,
    /// Private display name used only to map exported messages to (me).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub own_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatConfig {
    pub name: String,
    /// Managed rooms are read on every poll cycle.
    pub enabled: bool,
    pub priority: Priority,
    /// Enabling reads grants none of these permissions.
    pub send_allowed: bool,
    pub files_allowed: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub photos_allowed: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub export_allowed: bool,
    /// `direct` (1:1) or `group`: tells this room apart from another room
    /// with the same title in KakaoTalk's chat list. Unset, the title
    /// alone must be unique. Any other value fails the config load.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<RoomKind>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RoomKind {
    Direct,
    Group,
}

impl RoomKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RoomKind::Direct => "direct",
            RoomKind::Group => "group",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    High,
    #[default]
    Medium,
    Low,
}

impl Priority {
    /// Sort rank: high priority rooms are read first.
    pub fn rank(self) -> u8 {
        match self {
            Priority::High => 0,
            Priority::Medium => 1,
            Priority::Low => 2,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Priority::High => "high",
            Priority::Medium => "medium",
            Priority::Low => "low",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "high" => Some(Priority::High),
            "medium" => Some(Priority::Medium),
            "low" => Some(Priority::Low),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaConfig {
    /// Extra directories to watch for incoming media (correlation phase).
    pub cache_dirs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FilesConfig {
    /// Master switch: no file bubble is ever pressed while this is false.
    pub enabled: bool,
    /// Experimental photo-only bubble downloads also require room consent.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub photos_enabled: bool,
    /// Must equal KakaoTalk's Settings > Chats > `Download to:` folder —
    /// pressing Save drops the file there and nowhere else.
    pub download_dir: Option<String>,
    /// Place new captures under the managed room slug after arrival.
    pub room_folders: bool,
    /// Files whose size label exceeds this are skipped without a press.
    pub max_mb: u64,
    /// Upper bound on Save presses per room per cycle.
    pub per_cycle_limit: u32,
    /// Accepted for compatibility, unused: the pass lists every loaded
    /// transcript row once, whatever the scroll position, and no longer
    /// pages.
    pub max_pages: u32,
    /// Which accessibility backend drives the pass: `auto` (the native
    /// `agent-kakao-driver` when installed, otherwise the pass is disabled),
    /// `agent-kakao-driver` (legacy settings `maru-kakao-driver` and `axhelper` also work), or
    /// `system-events` (disabled because it cannot detect Save dialogs).
    pub helper: String,
    /// Wall-clock budget for one room's pass. No further Save is pressed once
    /// it is spent and the rest of that room's files wait for the next
    /// cycle. `0` disables the budget.
    pub room_time_budget_secs: u64,
    /// Let the driver answer KakaoTalk's non-friend download warning after a
    /// Save, pressing `OK` once, only on the exact sheet observed in the
    /// English UI; any other dialog still waits for the operator.
    /// `false` leaves every dialog to the operator.
    pub accept_nonfriend_warning: bool,
}

/// What a cycle collects beyond the transcript's text.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CollectConfig {
    /// File a long message's whole text instead of its 500-character
    /// preview: the driver opens and closes the message's own window once
    /// per new long message.
    pub expand_long: bool,
    /// Only after seven clean shadow observations for that room.
    pub skip_unchanged: bool,
}

impl Default for CollectConfig {
    fn default() -> Self {
        Self {
            expand_long: true,
            skip_unchanged: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SendConfig {
    /// Master switch: nothing is ever sent while this is false.
    pub enabled: bool,
    /// When set, queued requests need a timestamp newer than this limit.
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "send_age")]
    pub max_age_seconds: Option<u64>,
}

// Omission disables the limit. An explicit null must not disable it by mistake.
fn send_age<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<u64>, D::Error> {
    u64::deserialize(input).map(Some)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub bind: String,
    /// Explicit credential. Without it the daemon uses a private sidecar.
    pub token: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            kakao: KakaoConfig::default(),
            timezone: None,
            schedule: None,
            poll_interval_seconds: DEFAULT_POLL_INTERVAL_SECONDS,
            read_limit: DEFAULT_READ_LIMIT,
            sync_root: DEFAULT_SYNC_ROOT.to_string(),
            chats: Vec::new(),
            renamed_slugs: Default::default(),
            media: MediaConfig::default(),
            files: FilesConfig::default(),
            export: ExportConfig::default(),
            collect: CollectConfig::default(),
            send: SendConfig::default(),
            ui: UiConfig::default(),
            extra: std::collections::BTreeMap::new(),
            kmsg_note: None,
            #[cfg(test)]
            test_now: None,
        }
    }
}

impl Default for ChatConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            enabled: false,
            priority: Priority::Medium,
            send_allowed: false,
            files_allowed: false,
            photos_allowed: false,
            export_allowed: false,
            kind: None,
        }
    }
}

/// Desktop text exports also require a grant on each managed room.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExportConfig {
    pub enabled: bool,
    pub folder: Option<String>,
}

impl ExportConfig {
    fn is_default(&self) -> bool {
        self == &Self::default()
    }

    pub(crate) fn allows(&self, chat: &ChatConfig) -> bool {
        self.enabled && chat.enabled && chat.export_allowed
    }
}

impl Default for FilesConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            photos_enabled: false,
            download_dir: None,
            room_folders: false,
            max_mb: DEFAULT_FILES_MAX_MB,
            per_cycle_limit: DEFAULT_FILES_PER_CYCLE_LIMIT,
            max_pages: DEFAULT_FILES_MAX_PAGES,
            helper: DEFAULT_FILES_HELPER.to_string(),
            room_time_budget_secs: DEFAULT_FILES_ROOM_TIME_BUDGET_SECS,
            accept_nonfriend_warning: true,
        }
    }
}

impl FilesConfig {
    pub(crate) fn allows_photos(&self, chat: &ChatConfig) -> bool {
        self.enabled
            && self.photos_enabled
            && chat.enabled
            && chat.files_allowed
            && chat.photos_allowed
    }

    /// The configured download folder with `~` expanded, or `None` when it
    /// is unset or blank. Capture cannot run without it: the saved file is
    /// verified there and nowhere else.
    pub fn download_dir_path(&self) -> Option<PathBuf> {
        self.download_dir
            .as_deref()
            .map(str::trim)
            .filter(|dir| !dir.is_empty())
            .map(expand_tilde)
    }
}

/// Browsers omit the default HTTP port from both Host and Origin.
pub fn http_authority(addr: std::net::SocketAddr) -> String {
    if addr.port() == 80 {
        match addr.ip() {
            std::net::IpAddr::V4(ip) => ip.to_string(),
            std::net::IpAddr::V6(ip) => format!("[{ip}]"),
        }
    } else {
        addr.to_string()
    }
}

impl UiConfig {
    /// Resolve the one supported hostname locally. Never bind or send a
    /// credential to a DNS result, a wildcard address or a remote socket.
    pub fn loopback_addr(&self) -> Option<std::net::SocketAddr> {
        let addr: std::net::SocketAddr = match self.bind.strip_prefix("localhost:") {
            Some(port) => ([127, 0, 0, 1], port.parse::<u16>().ok()?).into(),
            None => self.bind.parse().ok()?,
        };
        addr.ip().is_loopback().then_some(addr)
    }

    /// The client must not mint a credential if the daemon hasn't started.
    pub fn client_token(&self, profile: &Path) -> std::io::Result<String> {
        use std::io::Read;
        use std::os::unix::fs::MetadataExt;

        let invalid = || std::io::Error::other("invalid or insecure UI credential");
        if let Some(token) = self.token.as_deref().filter(|s| !s.trim().is_empty()) {
            // Existing header values can contain spaces. Preserve them exactly,
            // except trailing whitespace that HTTP strips from the field.
            if token.ends_with(' ') || !token.bytes().all(|b| b.is_ascii_graphic() || b == b' ') {
                return Err(invalid());
            }
            return Ok(token.to_owned());
        }
        let file = crate::atomic_file::open_regular(&profile.join("ui.token"))?;
        let meta = file.metadata()?;
        if meta.mode() & 0o077 != 0
            || meta.uid() != rustix::process::geteuid().as_raw()
            || meta.nlink() != 1
        {
            return Err(invalid());
        }
        let mut token = String::new();
        file.take(66).read_to_string(&mut token)?;
        if token.ends_with('\n') {
            token.pop();
        }
        if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        Ok(token)
    }

    /// Publish a complete token without replacing one won by another starter.
    /// Generated credentials never enter the serializable config.
    pub fn load_or_create_token(&self, profile: &Path) -> std::io::Result<String> {
        use std::io::Write;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        if self.token.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            return self.client_token(profile);
        }
        crate::atomic_file::create_private_dir_all(profile)?;
        let dir = fs::symlink_metadata(profile)?;
        if !dir.is_dir()
            || dir.uid() != rustix::process::geteuid().as_raw()
            || dir.mode() & 0o022 != 0
        {
            return Err(std::io::Error::other("unsafe relay profile directory"));
        }
        if dir.mode() & 0o077 != 0 {
            fs::set_permissions(profile, fs::Permissions::from_mode(dir.mode() & 0o700))?;
        }
        match self.client_token(profile) {
            Err(error) if error.kind() == ErrorKind::NotFound => (),
            result => return result,
        }
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|_| std::io::Error::other("no OS randomness"))?;
        let mut temp = tempfile::NamedTempFile::new_in(profile)?;
        for byte in bytes {
            write!(temp, "{byte:02x}")?;
        }
        writeln!(temp)?;
        temp.as_file().sync_all()?;
        match temp.persist_noclobber(profile.join("ui.token")) {
            Err(error) if error.error.kind() != ErrorKind::AlreadyExists => return Err(error.error),
            _ => (),
        }
        self.client_token(profile)
    }
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            bind: DEFAULT_BIND.to_string(),
            token: None,
        }
    }
}

impl Config {
    pub(crate) fn check_disk(&self, path: &Path) -> Result<(), String> {
        let disk = Config::load(path).map_err(|e| e.to_string())?;
        if serde_yaml::to_value(&disk).map_err(|e| e.to_string())?
            != serde_yaml::to_value(self).map_err(|e| e.to_string())?
        {
            return Err(CONFIG_CHANGED.into());
        }
        Ok(())
    }

    /// Clamp/normalize values after loading or editing.
    pub fn normalize(&mut self) {
        if self.poll_interval_seconds < MIN_POLL_INTERVAL_SECONDS {
            self.poll_interval_seconds = MIN_POLL_INTERVAL_SECONDS;
        }
        if self.read_limit == 0 {
            self.read_limit = DEFAULT_READ_LIMIT;
        }
        // See MAX_READ_LIMIT: a larger window lets the dedupe ring evict a
        // hash the window still holds, which re-files it.
        if self.read_limit > MAX_READ_LIMIT {
            self.read_limit = MAX_READ_LIMIT;
        }
        if self.ui.bind.trim().is_empty() {
            self.ui.bind = DEFAULT_BIND.to_string();
        }
    }

    /// Validate user-editable schedule values after normalization.
    pub fn validate(&self) -> Result<(), String> {
        if self.time_zone().iana_name().is_none() {
            return Err("Cannot determine the Mac time zone. Set timezone to an IANA name such as Asia/Seoul in config.yaml.".into());
        }
        if self.send.max_age_seconds == Some(0) {
            return Err("send.max_age_seconds must be a positive integer or omitted".into());
        }
        let mut reserved = std::collections::HashSet::new();
        for (title, slug) in &self.renamed_slugs {
            // Deleting a chat by hand must not stop the other rooms.
            // Its storage stays reserved if the title is registered again.
            let problem = if !crate::rooms::valid_slug(slug) {
                "has an invalid storage slug"
            } else if !reserved.insert(slug) {
                "reuses another room's storage slug"
            } else {
                continue;
            };
            return Err(format!("renamed_slugs entry for {title:?} {problem}. Correct or remove that entry in config.yaml."));
        }
        let Some(schedule) = &self.schedule else {
            return Ok(());
        };
        parse_hhmm(&schedule.time).map(|_| ()).ok_or_else(|| {
            format!(
                "schedule.time must use strict HH:MM (00:00-23:59), got {:?}",
                schedule.time
            )
        })
    }

    pub fn time_zone(&self) -> TimeZone {
        self.timezone.clone().unwrap_or_else(TimeZone::system)
    }

    pub fn now(&self) -> ZonedDateTime {
        #[cfg(test)]
        let now = self.test_now.unwrap_or_else(Timestamp::now);
        #[cfg(not(test))]
        let now = Timestamp::now();
        now.to_zoned_datetime(self.time_zone())
    }

    pub fn now_string(&self) -> String {
        crate::state::fmt_time(&self.now())
    }

    pub fn schedule_minutes(&self) -> Option<u32> {
        self.schedule
            .as_ref()
            .and_then(|schedule| parse_hhmm(&schedule.time))
    }

    pub fn schedule_mode(&self) -> &'static str {
        if self.schedule.is_some() {
            "daily"
        } else {
            "legacy_interval"
        }
    }

    pub fn sync_root(&self) -> PathBuf {
        expand_tilde(&self.sync_root)
    }

    pub fn media_cache_dirs(&self) -> Vec<PathBuf> {
        self.media
            .cache_dirs
            .iter()
            .map(|d| expand_tilde(d))
            .collect()
    }

    /// KakaoTalk's `Download to:` folder, where captured files land.
    pub fn files_download_dir(&self) -> Option<PathBuf> {
        self.files.download_dir_path()
    }

    pub fn chat(&self, name: &str) -> Option<&ChatConfig> {
        self.chats.iter().find(|c| c.name == name)
    }

    /// Managed (read-enabled) chats in poll order: priority, then config order.
    pub fn managed_chats(&self) -> Vec<&ChatConfig> {
        let mut managed: Vec<&ChatConfig> = self.chats.iter().filter(|c| c.enabled).collect();
        managed.sort_by_key(|c| c.priority.rank());
        managed
    }

    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let raw = fs::read_to_string(path).map_err(|err| {
            let text = format!("cannot read {}: {err}", path.display());
            match err.kind() {
                ErrorKind::NotFound => ConfigError::NotFound(text),
                // Not UTF-8.
                ErrorKind::InvalidData => ConfigError::Invalid(text),
                _ => ConfigError::NotAccessible(text),
            }
        })?;
        Self::parse(&raw, path).map_err(ConfigError::Invalid)
    }

    fn parse(raw: &str, path: &Path) -> Result<Self, String> {
        reject_explicit_null_schedule(raw)?;
        let mut config: Config = serde_yaml::from_str(raw).map_err(|err| {
            // Deserializer error text may contain the UI credential.
            let detail = err.to_string();
            if detail.starts_with("ui.") || detail.starts_with("ui:") {
                format!("cannot parse {}: check the ui field types", path.display())
            } else {
                format!("cannot parse {}: {detail}", path.display())
            }
        })?;
        config.migrate_kmsg_block();
        config.normalize();
        config.validate()?;
        Ok(config)
    }

    /// Migrate the removed `kmsg:` block: `kmsg.self_chat` becomes
    /// `kakao.self_chat` when that is unset, the other `kmsg.*` keys are
    /// ignored, and the block itself stays in `extra` so a rollback build
    /// still reads it. `kmsg_note` is the one log line the daemon writes.
    fn migrate_kmsg_block(&mut self) {
        let Some(kmsg) = self.extra.get("kmsg").cloned() else {
            return;
        };
        if self.kakao.self_chat.is_none() {
            if let Some(self_chat) = kmsg.get("self_chat").and_then(|value| value.as_str()) {
                let self_chat = self_chat.trim();
                if !self_chat.is_empty() {
                    self.kakao.self_chat = Some(self_chat.to_string());
                }
            }
        }
        self.kmsg_note = Some(KMSG_NOTE.to_string());
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let yaml =
            serde_yaml::to_string(self).map_err(|err| format!("cannot serialize config: {err}"))?;
        crate::atomic_file::write_atomic_private(path, yaml.as_bytes())
    }

    /// Load the config, or start with no rooms when missing.
    pub fn load_or_create(path: &Path) -> Result<Self, ConfigError> {
        match Self::load(path) {
            Err(ConfigError::NotFound(_)) => {
                crate::atomic_file::write_atomic_private(path, DEFAULT_CONFIG_YAML.as_bytes())
                    .map_err(ConfigError::NotWritten)?;
                Self::load(path)
            }
            loaded => loaded,
        }
    }
}

/// Why there is no config, by the operation that failed: the next step
/// depends on it. The text is what the logs have always said.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    NotAccessible(String),
    #[error("{0}")]
    Invalid(String),
    /// The starter config of a first run.
    #[error("{0}")]
    NotWritten(String),
}

fn reject_explicit_null_schedule(raw: &str) -> Result<(), String> {
    let value: serde_yaml::Value = serde_yaml::from_str(raw)
        .map_err(|_| "cannot inspect schedule config: invalid YAML".to_string())?;
    let Some(mapping) = value.as_mapping() else {
        return Ok(());
    };
    let key = serde_yaml::Value::String("schedule".to_string());
    if mapping.get(&key).is_some_and(serde_yaml::Value::is_null) {
        return Err(
            "schedule must be omitted for legacy mode or include time: HH:MM; null is invalid"
                .to_string(),
        );
    }
    Ok(())
}

/// Parse exactly `HH:MM`: two digits for hours and minutes, no whitespace or
/// seconds, in the 24-hour range.
pub fn parse_hhmm(raw: &str) -> Option<u32> {
    let bytes = raw.as_bytes();
    if bytes.len() != 5
        || bytes[2] != b':'
        || !bytes[..2].iter().all(u8::is_ascii_digit)
        || !bytes[3..].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let hours = raw[0..2].parse::<u32>().ok()?;
    let minutes = raw[3..5].parse::<u32>().ok()?;
    (hours < 24 && minutes < 60).then_some(hours * 60 + minutes)
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

pub fn config_dir() -> PathBuf {
    home_dir().join(".agent-kakao-relay")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.yaml")
}

/// Expand a leading `~` or `~/` to the user's home directory.
pub fn expand_tilde(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return home_dir();
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn config_seed_and_new_save_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let seed = dir.path().join("config.yaml");
        let saved = dir.path().join("saved.yaml");
        let mut config = Config::load_or_create(&seed).unwrap();
        config.ui.token = Some("example-token".into());
        config.save(&saved).unwrap();
        for path in [seed, saved] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn config_save_removes_group_and_other_access() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        fs::write(&path, DEFAULT_CONFIG_YAML).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let mut config = Config::load(&path).unwrap();
        config.ui.token = Some("example-token".into());
        config.save(&path).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(Config::load(&path).unwrap().ui.token, config.ui.token);
    }

    #[test]
    fn tilde_expansion() {
        assert_eq!(expand_tilde("~/x/y"), home_dir().join("x/y"));
        assert_eq!(expand_tilde("~"), home_dir());
        assert_eq!(expand_tilde("/abs/path"), PathBuf::from("/abs/path"));
    }

    #[test]
    fn defaults_are_applied_and_clamped() {
        let mut config: Config = serde_yaml::from_str("poll_interval_seconds: 5\n").unwrap();
        config.normalize();
        assert_eq!(config.poll_interval_seconds, MIN_POLL_INTERVAL_SECONDS);
        assert!(config.schedule.is_none());
        assert_eq!(config.schedule_mode(), "legacy_interval");
        assert_eq!(config.read_limit, 30);
        // The self chat has no default.
        assert_eq!(config.kakao.self_chat, None);
        assert_eq!(config.sync_root, DEFAULT_SYNC_ROOT);
        assert!(!config.send.enabled);
        assert_eq!(config.ui.bind, DEFAULT_BIND);
    }

    #[test]
    fn text_exports_require_global_and_managed_room_consent() {
        let mut chat: ChatConfig = serde_yaml::from_str(
            "name: Sample\nenabled: true\nfiles_allowed: true\nphotos_allowed: true\n",
        )
        .unwrap();
        assert!(!chat.export_allowed);
        assert!(!serde_yaml::to_string(&chat)
            .unwrap()
            .contains("export_allowed"));
        let mut export = ExportConfig {
            enabled: true,
            ..Default::default()
        };
        assert!(!export.allows(&chat));
        chat.export_allowed = true;
        assert!(export.allows(&chat));
        chat.enabled = false;
        assert!(!export.allows(&chat));
        chat.enabled = true;
        export.enabled = false;
        assert!(!export.allows(&chat));
    }

    #[test]
    fn send_age_is_optional_but_must_be_positive_when_present() {
        let path = Path::new("config.yaml");
        let default = Config::parse("send: {}", path).unwrap();
        assert!(!default.send.enabled);
        assert_eq!(default.send.max_age_seconds, None);
        assert!(!serde_yaml::to_string(&default)
            .unwrap()
            .contains("max_age_seconds"));
        for value in ["0", "-1", "null", "true", "1.5", "invalid"] {
            let yaml = format!("send:\n  max_age_seconds: {value}\n");
            assert!(Config::parse(&yaml, path).is_err(), "{value}");
        }
        let config = Config::parse("send: {max_age_seconds: 30}", path).unwrap();
        assert_eq!(config.send.max_age_seconds, Some(30));
        assert!(!config.send.enabled);
    }

    #[test]
    fn schedule_time_is_strict_hhmm() {
        for valid in ["00:00", "03:00", "23:59"] {
            assert!(parse_hhmm(valid).is_some(), "{valid}");
        }
        for invalid in [
            "3:00", "03:0", "03:000", " 03:00", "03:00 ", "24:00", "03:60", "0300",
        ] {
            assert!(parse_hhmm(invalid).is_none(), "{invalid}");
        }
    }

    #[test]
    fn orphaned_rename_reserves_its_slug_without_blocking_config_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let mut config = Config::default();
        config
            .renamed_slugs
            .insert("Former".into(), "stable".into());
        config.save(&path).unwrap();
        let saved = Config::load(&path).unwrap();
        assert_eq!(saved.renamed_slugs["Former"], "stable");
        for bad in ["stable", "../outside"] {
            config.renamed_slugs.insert("Other".into(), bad.into());
            assert!(config.validate().unwrap_err().contains("renamed_slugs"));
        }
    }

    #[test]
    fn invalid_schedule_is_rejected() {
        let mut config: Config = serde_yaml::from_str("schedule:\n  time: 3:00\n").unwrap();
        config.normalize();
        assert!(config.validate().is_err());
        let mut empty: Config = serde_yaml::from_str("schedule:\n  time: '  '\n").unwrap();
        empty.normalize();
        assert!(empty.validate().is_err());
    }

    #[test]
    fn schedule_presence_distinguishes_legacy_and_invalid_explicit_values() {
        let dir = tempfile::tempdir().unwrap();
        let omitted = dir.path().join("omitted.yaml");
        fs::write(&omitted, "poll_interval_seconds: 300\n").unwrap();
        assert_eq!(
            Config::load(&omitted).unwrap().schedule_mode(),
            "legacy_interval"
        );

        for (name, raw) in [
            ("null.yaml", "schedule: null\n"),
            ("bare.yaml", "schedule:\n"),
        ] {
            let path = dir.path().join(name);
            fs::write(&path, raw).unwrap();
            assert!(Config::load(&path).is_err(), "{name}");
        }
        let empty_path = dir.path().join("empty-block.yaml");
        fs::write(&empty_path, "schedule: {}\n").unwrap();
        assert!(Config::load(&empty_path).is_err());
    }

    #[test]
    fn generated_tokens_are_private_stable_and_not_saved_in_config() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        let path = profile.join("ui.token");
        let mut ui = UiConfig::default();
        assert!(ui.client_token(&profile).is_err());
        assert!(!profile.exists());
        let secret = ui.load_or_create_token(&profile).unwrap();
        assert_eq!(secret.len(), 64);
        assert!(ui.client_token(&profile).unwrap() == secret);
        assert!(ui.load_or_create_token(&profile).unwrap() == secret);
        assert!(!serde_yaml::to_string(&ui).unwrap().contains(&secret));
        assert!(ui.load_or_create_token(&dir.path().join("other")).unwrap() != secret);
        for (file, mode) in [(&profile, 0o700), (&path, 0o600)] {
            assert_eq!(
                fs::metadata(file).unwrap().permissions().mode() & 0o777,
                mode
            );
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(ui.load_or_create_token(&profile).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&path, "").unwrap();
        assert!(ui.load_or_create_token(&profile).is_err());
        fs::remove_file(&path).unwrap();
        symlink(dir.path().join("other/ui.token"), &path).unwrap();
        assert!(ui.load_or_create_token(&profile).is_err());
        ui.token = Some("explicit".into());
        assert_eq!(ui.load_or_create_token(&profile).unwrap(), "explicit");
        for invalid in ["invalid\r\nheader", "tab\tinside", "trailing "] {
            ui.token = Some(invalid.into());
            assert!(ui.load_or_create_token(&profile).is_err());
        }
    }

    #[test]
    fn token_validation_diagnostics_do_not_quote_input() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.yaml");
        for yaml in [
            "ui: {token: [invented-sensitive]}",
            "ui: {token: 'invented-sensitive'",
        ] {
            fs::write(&file, yaml).unwrap();
            let error = Config::load(&file).unwrap_err().to_string();
            assert!(!error.contains("invented-sensitive"));
        }
    }

    #[test]
    fn first_run_is_empty_and_existing_profiles_keep_their_rooms() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let config = Config::load_or_create(&path).unwrap();
        assert!(config.chats.is_empty());
        assert!(config.kakao.self_chat.is_none());
        assert!(!config.send.enabled && !config.files.enabled);
        assert!(config.media.cache_dirs.is_empty());
        assert_eq!(config.schedule.unwrap().time, DEFAULT_SCHEDULE_TIME);
        assert_eq!(config.ui.bind, DEFAULT_BIND);
        assert!(config.ui.token.is_none());

        let example = include_str!("../config.example.yaml");
        fs::write(&path, example).unwrap();
        let loaded = Config::load_or_create(&path).unwrap();
        assert_eq!(loaded.chats.len(), 12);
        assert!(loaded
            .chats
            .iter()
            .all(|c| c.enabled && !c.send_allowed && !c.files_allowed));
        assert_eq!(fs::read_to_string(path).unwrap(), example);
    }

    #[test]
    fn known_sections_leave_extra_empty() {
        // Every top-level key in the seeded config is a known `Config`
        // field, so nothing should fall through to `extra`.
        let config: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();
        assert!(config.extra.is_empty());
    }

    #[test]
    fn unknown_top_level_keys_survive_a_save_reload_round_trip() {
        // An older build must not erase a newer build's config
        // section it doesn't know about just by loading and re-saving.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        fs::write(
            &path,
            "read_limit: 12\nfuture_section:\n  a: 1\n  flags: [yes, 0644, '~']\n  3: future\n",
        )
        .unwrap();

        let config = Config::load(&path).unwrap();
        assert_eq!(config.read_limit, 12);
        assert_eq!(
            config.extra.get("future_section").and_then(|v| v.get("a")),
            Some(&serde_yaml::Value::from(1))
        );

        config.save(&path).unwrap();
        let reloaded = Config::load(&path).unwrap();
        assert_eq!(reloaded.read_limit, 12);
        assert_eq!(reloaded.extra, config.extra);
        assert_eq!(
            reloaded
                .extra
                .get("future_section")
                .and_then(|v| v.get("a")),
            Some(&serde_yaml::Value::from(1))
        );
    }

    #[test]
    fn read_limit_is_clamped_to_half_the_dedupe_ring() {
        let mut config: Config = serde_yaml::from_str("read_limit: 500\n").unwrap();
        config.normalize();
        assert_eq!(config.read_limit, 100);
        let mut config: Config = serde_yaml::from_str("read_limit: 30\n").unwrap();
        config.normalize();
        assert_eq!(config.read_limit, 30);
    }

    /// Long messages are expanded unless `collect.expand_long` is off.
    #[test]
    fn expand_long_defaults_on() {
        let config: Config = serde_yaml::from_str("read_limit: 30\n").unwrap();
        assert!(config.collect.expand_long);
        let off: Config = serde_yaml::from_str("collect:\n  expand_long: false\n").unwrap();
        assert!(!off.collect.expand_long);
        assert!(off.extra.is_empty());
    }

    #[test]
    fn skip_unchanged_needs_explicit_opt_in() {
        for yaml in [
            DEFAULT_CONFIG_YAML,
            "collect: {expand_long: false}",
            include_str!("../config.example.yaml"),
        ] {
            let config: Config = serde_yaml::from_str(yaml).unwrap();
            assert!(!config.collect.skip_unchanged);
        }
        let config: Config = serde_yaml::from_str("collect: {skip_unchanged: true}").unwrap();
        assert!(config.collect.skip_unchanged && config.collect.expand_long);
        assert!(serde_yaml::from_str::<Config>("collect: {skip_unchanged: 1}").is_err());
    }

    #[test]
    fn files_defaults_are_off_and_configs_without_the_block_still_load() {
        let config: Config = serde_yaml::from_str("read_limit: 30\n").unwrap();
        assert!(!config.files.enabled);
        assert!(!config.files.room_folders);
        assert_eq!(config.files.max_mb, DEFAULT_FILES_MAX_MB);
        assert_eq!(config.files.per_cycle_limit, DEFAULT_FILES_PER_CYCLE_LIMIT);
        assert_eq!(config.files.max_pages, DEFAULT_FILES_MAX_PAGES);
        assert!(config.files.accept_nonfriend_warning);
        assert_eq!(config.files_download_dir(), None);

        let configured: Config = serde_yaml::from_str(
            "files:\n  enabled: true\n  room_folders: true\n  download_dir: ~/drop/kakao\n",
        )
        .unwrap();
        assert!(configured.files.enabled);
        assert!(configured.files.room_folders);
        assert!(configured.files.accept_nonfriend_warning);
        let off: Config =
            serde_yaml::from_str("files:\n  accept_nonfriend_warning: false\n").unwrap();
        assert!(!off.files.accept_nonfriend_warning);
        assert_eq!(
            configured.files_download_dir(),
            Some(home_dir().join("drop/kakao"))
        );
        // A blank path is as unusable as a missing one.
        let blank: Config = serde_yaml::from_str("files:\n  download_dir: '  '\n").unwrap();
        assert_eq!(blank.files_download_dir(), None);
    }

    /// `kmsg.self_chat` migrates to `kakao.self_chat`, an explicit
    /// `kakao.self_chat` wins, the other `kmsg.*` keys are ignored with the
    /// one note, and the block survives in `extra` for a rollback build.
    #[test]
    fn the_kmsg_block_is_migrated_and_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        fs::write(
            &path,
            "kmsg:\n  self_chat: My Old Self Chat\n  read_engine: native\n  native_fallback: true\n",
        )
        .unwrap();

        let config = Config::load(&path).unwrap();
        assert_eq!(config.kakao.self_chat.as_deref(), Some("My Old Self Chat"));
        assert_eq!(config.kmsg_note.as_deref(), Some(KMSG_NOTE));
        // Ignored keys and the block itself survive a save/reload round trip.
        config.save(&path).unwrap();
        let reloaded = Config::load(&path).unwrap();
        assert_eq!(
            reloaded
                .extra
                .get("kmsg")
                .and_then(|block| block.get("read_engine"))
                .and_then(|value| value.as_str()),
            Some("native")
        );
        assert_eq!(
            reloaded.kakao.self_chat.as_deref(),
            Some("My Old Self Chat")
        );

        // An explicit kakao.self_chat wins over the migrated one.
        fs::write(
            &path,
            "kakao:\n  self_chat: My New Self Chat\nkmsg:\n  self_chat: My Old Self Chat\n",
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.kakao.self_chat.as_deref(), Some("My New Self Chat"));
        assert_eq!(config.kmsg_note.as_deref(), Some(KMSG_NOTE));

        // No kmsg block: no migration, no note.
        fs::write(&path, "read_limit: 30\n").unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.kakao.self_chat, None);
        assert_eq!(config.kmsg_note, None);
    }

    /// `kind` is optional, takes only `direct` or `group`, and a config
    /// without it saves without it.
    #[test]
    fn chat_kind_is_optional_and_rejects_unknown_values() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.yaml");
        std::fs::write(
            &path,
            "chats:\n  - {name: Garden Club, kind: group}\n  - {name: Sample Buddy, kind: direct}\n  - {name: Chess}\n",
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
        let kinds: Vec<Option<RoomKind>> = config.chats.iter().map(|chat| chat.kind).collect();
        assert_eq!(kinds, [Some(RoomKind::Group), Some(RoomKind::Direct), None]);
        config.save(&path).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert_eq!(saved.matches("kind:").count(), 2, "{saved}");

        std::fs::write(&path, "chats:\n  - {name: Chess, kind: dm}\n").unwrap();
        let err = Config::load(&path).unwrap_err().to_string();
        assert!(err.contains("unknown variant `dm`"), "{err}");
        assert!(err.contains("`direct` or `group`"), "{err}");
    }

    #[test]
    fn managed_chats_sort_by_priority() {
        let config: Config = serde_yaml::from_str(
            r#"
chats:
  - {name: low-room, enabled: true, priority: low}
  - {name: off-room, enabled: false, priority: high}
  - {name: high-room, enabled: true, priority: high}
"#,
        )
        .unwrap();
        let names: Vec<&str> = config
            .managed_chats()
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, vec!["high-room", "low-room"]);
    }
}
