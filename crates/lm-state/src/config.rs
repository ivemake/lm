mod secrets;
pub use secrets::{SecretConfig, SecretGrants};

use std::{
    collections::BTreeMap,
    fmt,
    io::Write,
    net::{IpAddr, SocketAddr},
    num::NonZeroU32,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};

use lm_core::error::{Error, Result};

use crate::{context::Context, private_fs::atomic_replace};

pub const CODEX_PROVIDER: &str = "codex";

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ModelSelection(String);

impl ModelSelection {
    pub fn parse(value: &str) -> Result<Self> {
        let (provider, model) = value.split_once('/').ok_or_else(|| {
            Error::Message(format!(
                "invalid model {value:?}; expected `<provider>/<model>`"
            ))
        })?;
        if provider.is_empty() {
            return Err(Error::Message(format!(
                "invalid model {value:?}; provider cannot be empty"
            )));
        }
        if model.is_empty() {
            return Err(Error::Message(format!(
                "invalid model {value:?}; model cannot be empty"
            )));
        }
        Ok(Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn parts(&self) -> (&str, &str) {
        self.0.split_once('/').expect("validated model selection")
    }
}

impl fmt::Display for ModelSelection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Serialize for ModelSelection {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ModelSelection {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(D::Error::custom)
    }
}

const DEFAULT_SANDBOX_IMAGE: &str = "debian:stable-slim";
const DEFAULT_SANDBOX_MEMORY_MIB: u32 = 1024;
const DEFAULT_SANDBOX_VCPUS: u8 = 1;
const MIN_SANDBOX_MEMORY_MIB: u32 = 128;
const MAX_SANDBOX_MEMORY_MIB: u32 = 32 * 1024;
const MAX_SANDBOX_VCPUS: u8 = 32;
const DNS_NAMESERVERS_KEY: &str = "sandbox.dns_nameservers";
const DNS_NAMESERVERS_GLOBAL_ONLY: &str = "sandbox.dns_nameservers is global-only; use `lm config --global set` or edit the global config.toml";

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkMode {
    #[default]
    Allowlist,
    Public,
    None,
}

impl NetworkMode {
    pub const ALL: [Self; 3] = [Self::Allowlist, Self::Public, Self::None];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allowlist => "allowlist",
            Self::Public => "public",
            Self::None => "none",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|mode| mode.as_str() == value)
            .ok_or_else(|| {
                Error::Message(format!(
                    "invalid sandbox.network {value:?}, expected allowlist, public, or none"
                ))
            })
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_mib: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vcpus: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network: Option<NetworkMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_allowlist: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "deserialize_dns_nameservers",
        skip_serializing_if = "Option::is_none"
    )]
    pub dns_nameservers: Option<Vec<SocketAddr>>,
}

impl SandboxConfig {
    fn is_empty(&self) -> bool {
        self.image.is_none()
            && self.memory_mib.is_none()
            && self.vcpus.is_none()
            && self.network.is_none()
            && self.network_allowlist.is_none()
            && self.dns_nameservers.is_none()
    }

    fn validate(&self, path: &Path) -> Result<()> {
        let invalid = |message| Error::InvalidSandboxConfig {
            path: path.to_path_buf(),
            message,
        };
        if let Some(image) = &self.image {
            validate_sandbox_image(image).map_err(invalid)?;
        }
        if let Some(memory) = self.memory_mib {
            validate_memory_mib(memory).map_err(invalid)?;
        }
        if let Some(vcpus) = self.vcpus {
            validate_vcpus(vcpus).map_err(invalid)?;
        }
        if let Some(rules) = &self.network_allowlist {
            validate_network_allowlist(rules).map_err(invalid)?;
        }
        if let Some(nameservers) = &self.dns_nameservers
            && let Some(address) = nameservers.iter().find(|address| address.port() == 0)
        {
            return Err(invalid(invalid_dns_nameserver(&address.to_string())));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelConfig {
    pub max_input_tokens: NonZeroU32,
}

/// User-wide configuration; project files use the narrower schemas below.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secrets: BTreeMap<String, SecretConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelSelection>,
    #[serde(default, skip_serializing_if = "SandboxConfig::is_empty")]
    pub sandbox: SandboxConfig,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<ModelSelection, ModelConfig>,
}

/// Shareable project settings; personal model selection belongs in LocalConfig.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    #[serde(default, skip_serializing_if = "SandboxConfig::is_empty")]
    pub sandbox: SandboxConfig,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LocalConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelSelection>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SandboxImageSource {
    Oci(String),
    Containerfile(PathBuf),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EffectiveSandboxConfig {
    pub image: SandboxImageSource,
    pub memory_mib: u32,
    pub vcpus: u8,
    pub network: NetworkMode,
    pub network_allowlist: Vec<String>,
    pub dns_nameservers: Vec<SocketAddr>,
}

#[derive(Clone, Debug)]
pub struct EffectiveConfig {
    pub secrets: BTreeMap<String, SecretConfig>,
    pub model: Option<ModelSelection>,
    pub sandbox: EffectiveSandboxConfig,
    pub models: BTreeMap<ModelSelection, ModelConfig>,
}

#[derive(Clone, Debug)]
pub struct ConfigPaths {
    pub global: PathBuf,
}

impl ConfigPaths {
    pub fn from_env() -> Result<Self> {
        let global = match std::env::var_os("XDG_CONFIG_HOME") {
            Some(path) if Path::new(&path).is_absolute() => {
                PathBuf::from(path).join("lm/config.toml")
            }
            _ => {
                let home = std::env::var_os("HOME").ok_or_else(|| {
                    Error::Message("neither XDG_CONFIG_HOME nor HOME is set".into())
                })?;
                PathBuf::from(home).join(".config/lm/config.toml")
            }
        };
        Ok(Self { global })
    }
}

#[derive(Debug)]
struct ConfigScope {
    config: Config,
    containerfile: Option<PathBuf>,
}

fn containerfile_path(config_path: &Path) -> Result<PathBuf> {
    config_path
        .parent()
        .map(|directory| directory.join("Containerfile"))
        .ok_or_else(|| {
            Error::Message(format!(
                "invalid configuration path {}",
                config_path.display()
            ))
        })
}

fn inspect_containerfile(config: &Config, path: &Path) -> Result<Option<PathBuf>> {
    let containerfile = containerfile_path(path)?;
    let containerfile = match std::fs::symlink_metadata(&containerfile) {
        Ok(metadata) if metadata.file_type().is_file() => Some(containerfile),
        Ok(_) => {
            return Err(Error::InvalidSandboxConfig {
                path: path.to_path_buf(),
                message: format!("{} must be a real regular file", containerfile.display()),
            });
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(Error::io("inspect", containerfile, error)),
    };
    if config.sandbox.image.is_some() && containerfile.is_some() {
        return Err(Error::InvalidSandboxConfig {
            path: path.to_path_buf(),
            message: "sandbox.image and Containerfile cannot both be specified in the same configuration scope".into(),
        });
    }
    Ok(containerfile)
}

fn read_config<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match std::fs::read_to_string(path) {
        Ok(value) if value.trim().is_empty() => Ok(T::default()),
        Ok(value) => toml::from_str(&value).map_err(|source| Error::InvalidConfig {
            path: path.to_path_buf(),
            source,
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(Error::io("read", path, error)),
    }
}

fn load_scope(path: &Path, project: bool) -> Result<ConfigScope> {
    let config = if project {
        let project: ProjectConfig = read_config(path)?;
        if project.sandbox.dns_nameservers.is_some() {
            return Err(Error::InvalidSandboxConfig {
                path: path.to_path_buf(),
                message: DNS_NAMESERVERS_GLOBAL_ONLY.into(),
            });
        }
        Config {
            sandbox: project.sandbox,
            ..Config::default()
        }
    } else {
        read_config(path)?
    };
    secrets::validate(&config.secrets)?;
    config.sandbox.validate(path)?;

    let containerfile = inspect_containerfile(&config, path)?;

    Ok(ConfigScope {
        config,
        containerfile,
    })
}

pub fn load(path: &Path) -> Result<Config> {
    Ok(load_scope(path, false)?.config)
}

fn scope_image(scope: &ConfigScope) -> Option<SandboxImageSource> {
    scope
        .config
        .sandbox
        .image
        .clone()
        .map(SandboxImageSource::Oci)
        .or_else(|| {
            scope
                .containerfile
                .clone()
                .map(SandboxImageSource::Containerfile)
        })
}

pub fn effective(paths: &ConfigPaths, context: Option<&Context>) -> Result<EffectiveConfig> {
    let global = load_scope(&paths.global, false)?;
    let local = match context {
        Some(context) => load_scope(&context.config_path(), true)?,
        None => ConfigScope {
            config: Config::default(),
            containerfile: None,
        },
    };
    let personal: LocalConfig = match context {
        Some(context) => read_config(&context.local_config_path())?,
        None => LocalConfig::default(),
    };
    let image = scope_image(&local)
        .or_else(|| scope_image(&global))
        .unwrap_or_else(|| SandboxImageSource::Oci(DEFAULT_SANDBOX_IMAGE.into()));

    Ok(EffectiveConfig {
        secrets: global.config.secrets,
        model: personal.model.or(global.config.model),
        models: global.config.models,
        sandbox: EffectiveSandboxConfig {
            image,
            memory_mib: local
                .config
                .sandbox
                .memory_mib
                .or(global.config.sandbox.memory_mib)
                .unwrap_or(DEFAULT_SANDBOX_MEMORY_MIB),
            vcpus: local
                .config
                .sandbox
                .vcpus
                .or(global.config.sandbox.vcpus)
                .unwrap_or(DEFAULT_SANDBOX_VCPUS),
            network: local
                .config
                .sandbox
                .network
                .or(global.config.sandbox.network)
                .unwrap_or_default(),
            network_allowlist: local
                .config
                .sandbox
                .network_allowlist
                .or(global.config.sandbox.network_allowlist)
                .unwrap_or_default(),
            dns_nameservers: global.config.sandbox.dns_nameservers.unwrap_or_default(),
        },
    })
}

fn ceiling_model(key: &str) -> Result<Option<ModelSelection>> {
    key.strip_prefix("models.")
        .and_then(|key| key.strip_suffix(".max_input_tokens"))
        .map(ModelSelection::parse)
        .transpose()
}

/// Route writes by scope and key so personal settings never enter shared config.
pub fn set_value(
    paths: &ConfigPaths,
    context: Option<&Context>,
    global: bool,
    key: &str,
    raw_value: &str,
) -> Result<()> {
    if global {
        let mut config = load(&paths.global)?;
        set(&mut config, key, raw_value)?;
        return save(&paths.global, &config);
    }

    if ceiling_model(key)?.is_some() {
        return Err(Error::Message(format!(
            "{key} is global-only; use `lm config --global set`"
        )));
    }
    if key == DNS_NAMESERVERS_KEY {
        return Err(Error::Message(DNS_NAMESERVERS_GLOBAL_ONLY.into()));
    }
    let context = context.ok_or(Error::NoContext)?;
    if key == "model" {
        let path = context.local_config_path();
        let mut local: LocalConfig = read_config(&path)?;
        let mut config = Config::default();
        set(&mut config, key, raw_value)?;
        local.model = config.model;
        save_encoded(&path, &local)
    } else {
        let path = context.config_path();
        let mut config = load_scope(&path, true)?.config;
        set(&mut config, key, raw_value)?;
        config.sandbox.validate(&path)?;
        inspect_containerfile(&config, &path)?;
        save_encoded(
            &path,
            &ProjectConfig {
                sandbox: config.sandbox,
            },
        )
    }
}

pub fn get(
    paths: &ConfigPaths,
    context: Option<&Context>,
    global: bool,
    key: &str,
) -> Result<String> {
    if let Some(model) = ceiling_model(key)? {
        return load(&paths.global)?
            .models
            .get(&model)
            .map(|settings| settings.max_input_tokens.to_string())
            .ok_or_else(|| {
                Error::Message(format!("configuration key {key:?} is not set globally"))
            });
    }
    if global {
        let config = load(&paths.global)?;
        return value(&config, key)?.ok_or_else(|| {
            Error::Message(format!("configuration key {key:?} is not set globally"))
        });
    }

    let config = effective(paths, context)?;
    match key {
        "model" => config
            .model
            .map(|selection| selection.to_string())
            .ok_or(Error::ModelNotConfigured),
        "sandbox.image" => match config.sandbox.image {
            SandboxImageSource::Oci(image) => Ok(image),
            SandboxImageSource::Containerfile(path) => Err(Error::Message(format!(
                "sandbox.image is not set; using {}",
                path.display()
            ))),
        },
        "sandbox.memory_mib" => Ok(config.sandbox.memory_mib.to_string()),
        "sandbox.vcpus" => Ok(config.sandbox.vcpus.to_string()),
        "sandbox.network" => Ok(config.sandbox.network.as_str().to_owned()),
        "sandbox.network_allowlist" => Ok(format_string_array(&config.sandbox.network_allowlist)),
        DNS_NAMESERVERS_KEY => Ok(format_string_array(&config.sandbox.dns_nameservers)),
        _ => Err(unknown_key(key)),
    }
}

fn value(config: &Config, key: &str) -> Result<Option<String>> {
    match key {
        "model" => Ok(config.model.as_ref().map(ToString::to_string)),
        "sandbox.image" => Ok(config.sandbox.image.clone()),
        "sandbox.memory_mib" => Ok(config.sandbox.memory_mib.map(|value| value.to_string())),
        "sandbox.vcpus" => Ok(config.sandbox.vcpus.map(|value| value.to_string())),
        "sandbox.network" => Ok(config.sandbox.network.map(|mode| mode.as_str().to_owned())),
        "sandbox.network_allowlist" => Ok(config
            .sandbox
            .network_allowlist
            .as_ref()
            .map(|rules| format_string_array(rules))),
        DNS_NAMESERVERS_KEY => Ok(config
            .sandbox
            .dns_nameservers
            .as_ref()
            .map(|nameservers| format_string_array(nameservers))),
        _ => Err(unknown_key(key)),
    }
}

pub fn set(config: &mut Config, key: &str, raw_value: &str) -> Result<()> {
    let value = raw_value.trim();
    if value.is_empty() {
        return Err(Error::Message(format!(
            "configuration value for {key:?} cannot be empty"
        )));
    }

    match key {
        "model" => config.model = Some(ModelSelection::parse(value)?),
        "sandbox.image" => {
            validate_sandbox_image(value).map_err(Error::Message)?;
            config.sandbox.image = Some(value.to_owned());
        }
        "sandbox.memory_mib" => {
            let memory = value
                .parse::<u32>()
                .map_err(|_| Error::Message("sandbox.memory_mib must be an integer".into()))?;
            validate_memory_mib(memory).map_err(Error::Message)?;
            config.sandbox.memory_mib = Some(memory);
        }
        "sandbox.vcpus" => {
            let vcpus = value
                .parse::<u8>()
                .map_err(|_| Error::Message("sandbox.vcpus must be an integer".into()))?;
            validate_vcpus(vcpus).map_err(Error::Message)?;
            config.sandbox.vcpus = Some(vcpus);
        }
        "sandbox.network" => config.sandbox.network = Some(NetworkMode::parse(value)?),
        "sandbox.network_allowlist" => {
            let rules = parse_string_array(key, value, r#"["example.com:443"]"#)?;
            validate_network_allowlist(&rules).map_err(Error::Message)?;
            config.sandbox.network_allowlist = Some(rules);
        }
        DNS_NAMESERVERS_KEY => {
            let addresses = parse_string_array(key, value, r#"["127.0.0.1:5353"]"#)?;
            config.sandbox.dns_nameservers =
                Some(parse_dns_nameservers(&addresses).map_err(Error::Message)?);
        }
        _ => {
            let model = ceiling_model(key)?.ok_or_else(|| unknown_key(key))?;
            let max_input_tokens = value.parse().map_err(|_| {
                Error::Message(format!(
                    "{key} must be a positive integer up to {}",
                    u32::MAX
                ))
            })?;
            config
                .models
                .insert(model, ModelConfig { max_input_tokens });
        }
    }
    Ok(())
}

fn unknown_key(key: &str) -> Error {
    Error::Message(format!(
        "unknown configuration key {key:?}; expected `model`, `models.<provider>/<model>.max_input_tokens`, `sandbox.image`, `sandbox.memory_mib`, `sandbox.vcpus`, `sandbox.network`, `sandbox.network_allowlist`, or `{DNS_NAMESERVERS_KEY}`"
    ))
}

fn validate_memory_mib(memory: u32) -> std::result::Result<(), String> {
    if !(MIN_SANDBOX_MEMORY_MIB..=MAX_SANDBOX_MEMORY_MIB).contains(&memory) {
        return Err(format!(
            "sandbox.memory_mib must be between {MIN_SANDBOX_MEMORY_MIB} and {MAX_SANDBOX_MEMORY_MIB}"
        ));
    }
    Ok(())
}

fn validate_vcpus(vcpus: u8) -> std::result::Result<(), String> {
    if !(1..=MAX_SANDBOX_VCPUS).contains(&vcpus) {
        return Err(format!(
            "sandbox.vcpus must be between 1 and {MAX_SANDBOX_VCPUS}"
        ));
    }
    Ok(())
}

fn validate_sandbox_image(image: &str) -> std::result::Result<(), String> {
    if image.trim().is_empty() || image.chars().any(char::is_whitespace) {
        return Err("sandbox.image must be non-empty and contain no whitespace".into());
    }
    if image == "."
        || image == ".."
        || image.starts_with('/')
        || image.starts_with("./")
        || image.starts_with("../")
    {
        return Err(
            "sandbox.image must be an OCI image reference; host filesystem paths are not allowed"
                .into(),
        );
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StringArrayValue {
    value: Vec<String>,
}

fn parse_string_array(key: &str, value: &str, example: &str) -> Result<Vec<String>> {
    let encoded = format!("value = {value}");
    toml::from_str::<StringArrayValue>(&encoded)
        .map(|parsed| parsed.value)
        .map_err(|_| {
            Error::Message(format!(
                "{key} must be a TOML array of strings, for example `{example}`"
            ))
        })
}

fn format_string_array(values: &[impl Serialize]) -> String {
    serde_json::to_string(values).expect("serializing config array cannot fail")
}

fn deserialize_dns_nameservers<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Vec<SocketAddr>>, D::Error>
where
    D: Deserializer<'de>,
{
    let values = Vec::<String>::deserialize(deserializer)?;
    parse_dns_nameservers(&values)
        .map(Some)
        .map_err(D::Error::custom)
}

fn invalid_dns_nameserver(value: &str) -> String {
    format!(
        "invalid {DNS_NAMESERVERS_KEY} entry {value:?}; expected an IPv4 or IPv6 address with optional port (1–65535); use brackets around IPv6 with a port"
    )
}

fn parse_dns_nameservers(values: &[String]) -> std::result::Result<Vec<SocketAddr>, String> {
    values
        .iter()
        .map(|value| {
            value
                .parse::<SocketAddr>()
                .or_else(|_| value.parse::<IpAddr>().map(|ip| SocketAddr::new(ip, 53)))
                .ok()
                .filter(|address| address.port() != 0)
                .ok_or_else(|| invalid_dns_nameserver(value))
        })
        .collect()
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NetworkAllowRule {
    pub host: String,
    pub wildcard: bool,
    pub port: Option<u16>,
    pub is_ip: bool,
}

pub fn parse_network_allow_rule(rule: &str) -> std::result::Result<NetworkAllowRule, String> {
    if rule.is_empty() {
        return Err("rule cannot be empty".into());
    }
    if rule.trim() != rule || rule.chars().any(char::is_whitespace) {
        return Err("whitespace is not allowed".into());
    }
    if rule.contains("//") || rule.contains('/') || rule.contains('@') {
        return Err("use a hostname or IP with an optional port, not a URL".into());
    }

    let (host, port) = split_network_rule(rule)?;
    let port = port
        .map(|port| {
            port.parse::<u16>()
                .ok()
                .filter(|port| *port != 0)
                .ok_or_else(|| "port must be between 1 and 65535".to_owned())
        })
        .transpose()?;

    let suffix = host.strip_prefix("*.");
    let wildcard = suffix.is_some();
    let host = suffix.unwrap_or(host);
    let is_ip = host.parse::<IpAddr>().is_ok();
    if wildcard && is_ip {
        return Err("wildcards cannot be used with IP addresses".into());
    }
    if !is_ip {
        validate_dns_name(host)?;
    }
    Ok(NetworkAllowRule {
        host: host.to_ascii_lowercase(),
        wildcard,
        port,
        is_ip,
    })
}

fn validate_network_allowlist(rules: &[String]) -> std::result::Result<(), String> {
    for rule in rules {
        parse_network_allow_rule(rule).map_err(|message| {
            format!("invalid sandbox.network_allowlist rule {rule:?}: {message}")
        })?;
    }
    Ok(())
}

fn split_network_rule(rule: &str) -> std::result::Result<(&str, Option<&str>), String> {
    if let Some(rest) = rule.strip_prefix('[') {
        let (host, suffix) = rest
            .split_once(']')
            .ok_or_else(|| "unterminated bracketed IPv6 address".to_owned())?;
        host.parse::<std::net::Ipv6Addr>()
            .map_err(|_| "invalid IPv6 address".to_owned())?;
        return if suffix.is_empty() {
            Ok((host, None))
        } else if let Some(port) = suffix.strip_prefix(':') {
            Ok((host, Some(port)))
        } else {
            Err("unexpected text after bracketed IPv6 address".into())
        };
    }
    if rule.parse::<IpAddr>().is_ok() {
        return Ok((rule, None));
    }
    match rule.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => Ok((host, Some(port))),
        Some(_) => Err("IPv6 addresses with ports must use `[address]:port`".into()),
        None => Ok((rule, None)),
    }
}

fn validate_dns_name(host: &str) -> std::result::Result<(), String> {
    if host.is_empty() || host.len() > 253 || host.ends_with('.') {
        return Err("invalid DNS hostname".into());
    }
    for label in host.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err("invalid DNS hostname".into());
        }
    }
    Ok(())
}

pub fn save(path: &Path, config: &Config) -> Result<()> {
    secrets::validate(&config.secrets)?;
    config.sandbox.validate(path)?;
    inspect_containerfile(config, path)?;
    save_encoded(path, config)
}

fn save_encoded(path: &Path, config: &impl Serialize) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::Message(format!("invalid configuration path {}", path.display())))?;
    std::fs::create_dir_all(parent).map_err(|error| Error::io("create", parent, error))?;

    let encoded = toml::to_string_pretty(config)
        .map_err(|error| Error::Message(format!("serialize configuration: {error}")))?;
    atomic_replace(path, ".config.", true, |file, temporary| {
        file.write_all(encoded.as_bytes())
            .map_err(|error| Error::io("write", temporary, error))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_qualified_models() {
        for (reference, provider, model) in [
            ("openai/gpt-5.6", "openai", "gpt-5.6"),
            ("openrouter/org/model", "openrouter", "org/model"),
            ("ollama/qwen3:4b", "ollama", "qwen3:4b"),
            ("codex/org/model", CODEX_PROVIDER, "org/model"),
        ] {
            let selection = ModelSelection::parse(reference).unwrap();
            assert_eq!(selection.parts(), (provider, model));
            assert_eq!(selection.as_str(), format!("{provider}/{model}"));
        }
    }

    #[test]
    fn rejects_invalid_qualified_models() {
        for value in ["gpt-5.6", "/gpt-5.6", "openai/"] {
            assert!(ModelSelection::parse(value).is_err(), "accepted {value:?}");
        }
    }

    #[test]
    fn config_serializes_model_as_one_string() {
        let config: Config = toml::from_str("model = \"openai/gpt-5.6\"\n").unwrap();
        let selection = config.model.as_ref().unwrap();
        assert_eq!(selection.parts(), ("openai", "gpt-5.6"));
        assert_eq!(
            toml::to_string_pretty(&config).unwrap(),
            "model = \"openai/gpt-5.6\"\n"
        );
    }

    #[test]
    fn model_ceilings_are_global_only_and_survive_global_updates() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let paths = ConfigPaths {
            global: temp.path().join("global.toml"),
        };
        let context = Context::at(temp.path().join("project"));
        std::fs::create_dir_all(&context.lm_dir).unwrap();
        let settings = r#"
[models."openrouter/org/model"]
max_input_tokens = 100000
[models."ollama/qwen3:4b"]
max_input_tokens = 28000
"#;
        std::fs::write(&paths.global, settings).unwrap();
        set_value(&paths, None, true, "model", "ollama/qwen3:4b").unwrap();
        let merged = effective(&paths, Some(&context)).unwrap();
        assert_eq!(merged.models.len(), 2);
        assert_eq!(
            merged.models[merged.model.as_ref().unwrap()]
                .max_input_tokens
                .get(),
            28_000
        );
        assert_eq!(
            merged.models[&ModelSelection::parse("openrouter/org/model").unwrap()]
                .max_input_tokens
                .get(),
            100_000
        );

        for path in [context.config_path(), context.local_config_path()] {
            std::fs::write(&path, settings).unwrap();
            let error = effective(&paths, Some(&context)).unwrap_err();
            assert!(
                matches!(error, Error::InvalidConfig { path: rejected, .. } if rejected == path)
            );
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn rejects_invalid_model_ceilings() {
        for settings in [
            "[models.invalid]\nmax_input_tokens = 1",
            "[models.\"openai/\"]\nmax_input_tokens = 1",
            "[models.\"openai/test\"]\nmax_input_tokens = 0",
            "[models.\"openai/test\"]\nmax_input_tokens = -1",
            "[models.\"openai/test\"]\nmax_input_tokens = 1.5",
            "[models.\"openai/test\"]\nmax_input_tokens = 4294967296",
            "[models.\"openai/test\"]\nmax_input_tokens = 1\nother = 2",
            "[models.\"openai/test\"]",
        ] {
            assert!(
                toml::from_str::<Config>(settings).is_err(),
                "accepted {settings:?}"
            );
        }
    }

    #[test]
    fn local_model_selection_overrides_global_atomically() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let paths = ConfigPaths {
            global: temp.path().join("global.toml"),
        };
        save(
            &paths.global,
            &Config {
                model: Some(ModelSelection::parse("openai/global-model").unwrap()),
                ..Config::default()
            },
        )
        .unwrap();
        let context = Context::at(temp.path().join("project"));
        std::fs::create_dir_all(&context.lm_dir).unwrap();
        save_encoded(
            &context.local_config_path(),
            &LocalConfig {
                model: Some(ModelSelection::parse("codex/local-model").unwrap()),
            },
        )
        .unwrap();

        let merged = effective(&paths, Some(&context)).unwrap();
        assert_eq!(
            merged.model,
            Some(ModelSelection::parse("codex/local-model").unwrap())
        );
    }

    #[test]
    fn project_schemas_separate_personal_and_shared_settings() {
        assert!(toml::from_str::<ProjectConfig>("model = \"openai/test\"\n").is_err());
        assert!(toml::from_str::<LocalConfig>("[sandbox]\nvcpus = 2\n").is_err());
        assert!(toml::from_str::<LocalConfig>("model = \"unqualified\"\n").is_err());
        let local: LocalConfig = toml::from_str("model = \"codex/test\"\n").unwrap();
        assert_eq!(
            toml::to_string_pretty(&local).unwrap(),
            "model = \"codex/test\"\n"
        );
    }

    #[test]
    fn missing_and_empty_local_model_fall_back_to_global() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let paths = ConfigPaths {
            global: temp.path().join("global.toml"),
        };
        std::fs::write(&paths.global, "model = \"openai/global\"\n").unwrap();
        let context = Context::at(temp.path().join("project"));
        std::fs::create_dir_all(&context.lm_dir).unwrap();
        for content in [None, Some(""), Some("# no personal model\n")] {
            if let Some(content) = content {
                std::fs::write(context.local_config_path(), content).unwrap();
            }
            assert_eq!(
                effective(&paths, Some(&context))
                    .unwrap()
                    .model
                    .unwrap()
                    .to_string(),
                "openai/global"
            );
        }
        assert_eq!(
            effective(&paths, None).unwrap().model.unwrap().to_string(),
            "openai/global"
        );
    }

    #[test]
    fn invalid_project_files_report_their_paths() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let paths = ConfigPaths {
            global: temp.path().join("global.toml"),
        };
        let context = crate::context::initialize(temp.path()).unwrap();
        for content in [
            "invalid toml [",
            "[sandbox]\nvcpus = 2\n",
            "model = \"bad\"\n",
        ] {
            std::fs::write(context.local_config_path(), content).unwrap();
            let error = effective(&paths, Some(&context)).unwrap_err();
            assert!(
                matches!(error, Error::InvalidConfig { path, .. } if path == context.local_config_path())
            );
        }
        std::fs::write(context.local_config_path(), "").unwrap();
        std::fs::write(context.config_path(), "model = \"openai/legacy\"\n").unwrap();
        let error = effective(&paths, Some(&context)).unwrap_err();
        assert!(
            matches!(error, Error::InvalidConfig { path, .. } if path == context.config_path())
        );
    }

    #[test]
    fn personal_model_writes_do_not_inspect_containerfile() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let paths = ConfigPaths {
            global: temp.path().join("global.toml"),
        };
        let context = crate::context::initialize(temp.path()).unwrap();
        // A conflicting sandbox is unrelated to setting a personal model.
        std::fs::write(context.config_path(), "[sandbox]\nimage = \"alpine\"\n").unwrap();
        std::fs::write(context.lm_dir.join("Containerfile"), "FROM alpine\n").unwrap();
        set_value(&paths, Some(&context), false, "model", "codex/personal").unwrap();
        let local: LocalConfig = read_config(&context.local_config_path()).unwrap();
        assert_eq!(local.model.unwrap().to_string(), "codex/personal");
    }

    #[test]
    fn sandbox_defaults_and_merges_fields() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let paths = ConfigPaths {
            global: temp.path().join("global.toml"),
        };
        std::fs::write(
            &paths.global,
            "[sandbox]\nimage = \"global-image\"\nmemory_mib = 2048\nnetwork_allowlist = [\"global.example:443\"]\n",
        )
        .unwrap();
        let context = Context::at(temp.path().join("project"));
        std::fs::create_dir_all(&context.lm_dir).unwrap();
        std::fs::write(
            context.config_path(),
            "[sandbox]\nvcpus = 2\nnetwork_allowlist = []\n",
        )
        .unwrap();

        let merged = effective(&paths, Some(&context)).unwrap();
        assert_eq!(
            merged.sandbox,
            EffectiveSandboxConfig {
                image: SandboxImageSource::Oci("global-image".into()),
                memory_mib: 2048,
                vcpus: 2,
                network: NetworkMode::Allowlist,
                network_allowlist: Vec::new(),
                dns_nameservers: Vec::new(),
            }
        );
    }

    #[test]
    fn project_image_source_overrides_global_source_atomically() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let paths = ConfigPaths {
            global: temp.path().join("global/config.toml"),
        };
        std::fs::create_dir_all(paths.global.parent().unwrap()).unwrap();
        std::fs::write(
            paths.global.parent().unwrap().join("Containerfile"),
            "FROM alpine\n",
        )
        .unwrap();
        let context = Context::at(temp.path().join("project"));
        std::fs::create_dir_all(&context.lm_dir).unwrap();
        std::fs::write(
            context.config_path(),
            "[sandbox]\nimage = \"project-image\"\n",
        )
        .unwrap();

        assert_eq!(
            effective(&paths, Some(&context)).unwrap().sandbox.image,
            SandboxImageSource::Oci("project-image".into())
        );

        std::fs::remove_file(context.config_path()).unwrap();
        std::fs::write(context.lm_dir.join("Containerfile"), "FROM busybox\n").unwrap();
        std::fs::remove_file(paths.global.parent().unwrap().join("Containerfile")).unwrap();
        std::fs::write(&paths.global, "[sandbox]\nimage = \"global-image\"\n").unwrap();
        assert_eq!(
            effective(&paths, Some(&context)).unwrap().sandbox.image,
            SandboxImageSource::Containerfile(context.lm_dir.join("Containerfile"))
        );
    }

    #[test]
    fn rejects_image_and_containerfile_in_one_scope() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let path = temp.path().join("config.toml");
        std::fs::write(&path, "[sandbox]\nimage = \"alpine\"\n").unwrap();
        std::fs::write(temp.path().join("Containerfile"), "FROM alpine\n").unwrap();
        let error = load(&path).unwrap_err().to_string();
        assert!(error.contains("cannot both be specified"), "{error}");

        let error = save(
            &path,
            &Config {
                sandbox: SandboxConfig {
                    image: Some("busybox".into()),
                    ..SandboxConfig::default()
                },
                ..Config::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("cannot both be specified"), "{error}");
    }

    #[test]
    fn rejects_non_regular_containerfile() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let path = temp.path().join("config.toml");
        std::fs::create_dir(temp.path().join("Containerfile")).unwrap();
        assert!(
            load(&path)
                .unwrap_err()
                .to_string()
                .contains("regular file")
        );
    }

    #[test]
    fn sandbox_has_debian_stable_slim_and_deny_all_defaults() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let merged = effective(
            &ConfigPaths {
                global: temp.path().join("missing.toml"),
            },
            None,
        )
        .unwrap();
        assert_eq!(
            merged.sandbox.image,
            SandboxImageSource::Oci("debian:stable-slim".into())
        );
        assert_eq!(merged.sandbox.memory_mib, 1024);
        assert_eq!(merged.sandbox.vcpus, 1);
        assert!(merged.sandbox.network_allowlist.is_empty());
    }

    #[test]
    fn rejects_host_paths_as_sandbox_images() {
        for image in ["/", ".", "..", "./rootfs", "../rootfs"] {
            assert!(
                set(&mut Config::default(), "sandbox.image", image).is_err(),
                "accepted {image:?}"
            );
        }
        set(
            &mut Config::default(),
            "sandbox.image",
            "mirror.gcr.io/library/alpine:latest",
        )
        .unwrap();
    }

    #[test]
    fn cli_and_file_sandbox_validation_agree() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.toml");
        for (field, raw) in [
            ("memory_mib", "127"),
            ("memory_mib", "32769"),
            ("vcpus", "0"),
            ("vcpus", "33"),
            (
                "network_allowlist",
                r#"["example.com:443", "example.com:0"]"#,
            ),
        ] {
            std::fs::write(&path, format!("[sandbox]\n{field} = {raw}\n")).unwrap();
            let Error::InvalidSandboxConfig {
                path: reported,
                message,
            } = load(&path).unwrap_err()
            else {
                panic!("expected a path-aware validation error for {field}");
            };
            assert_eq!(reported, path);

            let mut config = Config::default();
            let key = format!("sandbox.{field}");
            let error = set(&mut config, &key, raw).unwrap_err();
            assert!(matches!(error, Error::Message(cli) if cli == message));
            assert!(config.sandbox.is_empty());
        }
        for (field, raw) in [
            ("memory_mib", "128"),
            ("memory_mib", "32768"),
            ("vcpus", "1"),
            ("vcpus", "32"),
        ] {
            std::fs::write(&path, format!("[sandbox]\n{field} = {raw}\n")).unwrap();
            let saved = load(&path).unwrap();
            let mut config = Config::default();
            let key = format!("sandbox.{field}");
            set(&mut config, &key, raw).unwrap();
            assert_eq!(value(&config, &key).unwrap(), value(&saved, &key).unwrap());
        }
    }

    #[test]
    fn dns_nameserver_addresses_preserve_order_and_default_to_port_53() {
        let temp = tempfile::tempdir().unwrap();
        let paths = ConfigPaths {
            global: temp.path().join("config.toml"),
        };
        let raw = r#"["127.0.0.1:5353", "192.0.2.53", "::1", "[2001:db8::53]:5353"]"#;
        std::fs::write(
            &paths.global,
            format!("[sandbox]\ndns_nameservers = {raw}\n"),
        )
        .unwrap();
        let expected = [
            "127.0.0.1:5353",
            "192.0.2.53:53",
            "[::1]:53",
            "[2001:db8::53]:5353",
        ]
        .map(|address| address.parse::<SocketAddr>().unwrap());
        assert_eq!(
            effective(&paths, None).unwrap().sandbox.dns_nameservers,
            expected
        );

        set_value(&paths, None, true, DNS_NAMESERVERS_KEY, raw).unwrap();
        assert_eq!(
            load(&paths.global)
                .unwrap()
                .sandbox
                .dns_nameservers
                .unwrap(),
            expected
        );
    }

    #[test]
    fn invalid_dns_nameservers_are_rejected_in_files_and_cli() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.toml");
        for entry in [
            "dns.example:5353",
            "999.0.0.1",
            "127.0.0.1:0",
            "[::1]:65536",
            "::1:65536",
            "",
        ] {
            let raw = format!(r#"["{entry}"]"#);
            std::fs::write(&path, format!("[sandbox]\ndns_nameservers = {raw}\n")).unwrap();
            let error = load(&path).unwrap_err();
            assert!(
                matches!(&error, Error::InvalidConfig { path: reported, .. } if reported == &path)
            );
            assert!(error.to_string().contains(DNS_NAMESERVERS_KEY), "{error}");

            let mut config = Config::default();
            let error = set(&mut config, DNS_NAMESERVERS_KEY, &raw)
                .unwrap_err()
                .to_string();
            assert!(error.contains(DNS_NAMESERVERS_KEY), "{error}");
            assert!(config.sandbox.is_empty());
        }
        let error = set(&mut Config::default(), DNS_NAMESERVERS_KEY, "[53]").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("sandbox.dns_nameservers must be a TOML array of strings")
        );
    }

    #[test]
    fn validates_and_formats_network_allowlist() {
        let mut config = Config::default();
        set(
            &mut config,
            "sandbox.network_allowlist",
            r#"["example.com:443", "*.example.org", "[2001:db8::1]:8443"]"#,
        )
        .unwrap();
        assert_eq!(
            value(&config, "sandbox.network_allowlist").unwrap(),
            Some(r#"["example.com:443","*.example.org","[2001:db8::1]:8443"]"#.into())
        );
        for invalid in [
            r#"["https://example.com"]"#,
            r#"["foo.*.example.com"]"#,
            r#"["example.com:0"]"#,
            r#"["example.com/path"]"#,
        ] {
            assert!(
                set(&mut Config::default(), "sandbox.network_allowlist", invalid).is_err(),
                "accepted {invalid}"
            );
        }
    }
}
