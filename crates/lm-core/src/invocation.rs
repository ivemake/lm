use std::{collections::HashSet, str::FromStr};

/// A TCP port published on host loopback for one invocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PortMapping {
    pub host: u16,
    pub guest: u16,
}

impl FromStr for PortMapping {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (host, guest) = value.split_once(':').unwrap_or((value, value));
        let parse = |part: &str| {
            if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            part.parse::<u16>().ok().filter(|port| *port != 0)
        };
        match (parse(host), parse(guest)) {
            (Some(host), Some(guest)) => Ok(Self { host, guest }),
            _ => Err("expected HOST:GUEST or PORT, with ports in 1..=65535".into()),
        }
    }
}

/// A guest-loopback listener targeting a fixed host-loopback service.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RemotePortMapping {
    pub guest: u16,
    pub host: u16,
}

impl FromStr for RemotePortMapping {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let mapping = value
            .parse::<PortMapping>()
            .map_err(|_| "expected GUEST:HOST or PORT, with ports in 1..=65535".to_owned())?;
        Ok(Self {
            guest: mapping.host,
            host: mapping.guest,
        })
    }
}

pub fn validate_remote_ports(ports: &[RemotePortMapping]) -> Result<(), String> {
    let mut guests = HashSet::new();
    for port in ports {
        if port.host == 0 || port.guest == 0 {
            return Err("ports must be in 1..=65535".into());
        }
        if !guests.insert(port.guest) {
            return Err(format!(
                "guest port {} is forwarded more than once",
                port.guest
            ));
        }
    }
    Ok(())
}

pub fn validate_ports(ports: &[PortMapping]) -> Result<(), String> {
    let mut hosts = HashSet::new();
    for port in ports {
        if port.host == 0 || port.guest == 0 {
            return Err("ports must be in 1..=65535".into());
        }
        if !hosts.insert(port.host) {
            return Err(format!(
                "host port {} is published more than once",
                port.host
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
}

impl ReasoningEffort {
    pub const ALL: [Self; 6] = [
        Self::None,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Xhigh,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
        }
    }
}

impl FromStr for ReasoningEffort {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|effort| effort.as_str() == value)
            .ok_or_else(|| {
                format!(
                    "expected one of: {}",
                    Self::ALL.map(Self::as_str).join(", ")
                )
            })
    }
}
