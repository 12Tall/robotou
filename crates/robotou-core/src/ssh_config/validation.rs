use super::{ConfigError, Field};
use crate::ssh_config::parse::lex_arguments;
use std::net::Ipv6Addr;
use std::str::FromStr;

pub fn validate_alias(alias: &str) -> Result<(), ConfigError> {
    let bytes = alias.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 255
        || !bytes[0].is_ascii_alphanumeric()
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(ConfigError::InvalidAlias);
    }
    Ok(())
}

pub fn validate_option_name(name: &str) -> Result<(), ConfigError> {
    let b = name.as_bytes();
    if b.is_empty()
        || b.len() > 64
        || !b[0].is_ascii_alphabetic()
        || !b.iter().all(u8::is_ascii_alphanumeric)
        || ["host", "match", "include"]
            .iter()
            .any(|reserved| name.eq_ignore_ascii_case(reserved))
    {
        return Err(ConfigError::InvalidOptionName);
    }
    Ok(())
}

pub fn validate_value(field: Field, value: &str) -> Result<(), ConfigError> {
    if value.len() > 4096
        || value.chars().any(|c| {
            c == '\r'
                || c == '\n'
                || c == '\0'
                || c == '\u{2028}'
                || c == '\u{2029}'
                || c.is_control()
        })
    {
        return Err(ConfigError::InvalidControl { field });
    }
    Ok(())
}

pub fn validate_single_argument(
    field: Field,
    value: &str,
    whitespace: bool,
) -> Result<(), ConfigError> {
    validate_value(field, value)?;
    if value.is_empty() || (!whitespace && value.chars().any(char::is_whitespace)) {
        return Err(ConfigError::NotSingleArgument { field });
    }
    Ok(())
}

pub fn validate_port(value: &str) -> Result<(), ConfigError> {
    validate_value(Field::Port, value)?;
    if value.is_empty() {
        return Ok(());
    }
    if !value.bytes().all(|b| b.is_ascii_digit())
        || value
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)
            .is_none()
    {
        return Err(ConfigError::InvalidPort);
    }
    Ok(())
}

pub fn validate_proxy_jump(value: &str) -> Result<(), ConfigError> {
    validate_value(Field::ProxyJump, value)?;
    if value.is_empty() || value.eq_ignore_ascii_case("none") {
        return Ok(());
    }
    if value.chars().any(char::is_whitespace) {
        return Err(ConfigError::InvalidProxyJump);
    }
    for hop in value.split(',') {
        if hop.is_empty() || !valid_jump_hop(hop) {
            return Err(ConfigError::InvalidProxyJump);
        }
    }
    Ok(())
}

fn valid_jump_hop(hop: &str) -> bool {
    let (uri, authority) = hop
        .strip_prefix("ssh://")
        .map_or((false, hop), |authority| (true, authority));
    if authority.is_empty() || authority.contains(['/', '?', '#']) || authority.contains("://") {
        return false;
    }
    let (user, host_port) = match authority.rsplit_once('@') {
        Some((user, rest)) if !user.is_empty() && !user.contains(['@', ':']) => (Some(user), rest),
        Some(_) => return false,
        None => (None, authority),
    };
    if user.is_some_and(|u| u.is_empty()) || host_port.is_empty() {
        return false;
    }
    if let Some(rest) = host_port.strip_prefix('[') {
        let Some(close) = rest.find(']') else {
            return false;
        };
        let host = &rest[..close];
        let tail = &rest[close + 1..];
        if !valid_ipv6(host) {
            return false;
        }
        return tail.is_empty() || tail.strip_prefix(':').is_some_and(valid_port_text);
    }
    let colons = host_port.bytes().filter(|b| *b == b':').count();
    match colons {
        0 => valid_host_part(host_port),
        1 => {
            let (host, port) = host_port.rsplit_once(':').unwrap();
            valid_host_part(host) && valid_port_text(port)
        }
        _ => !uri && valid_ipv6(host_port),
    }
}

fn valid_ipv6(host: &str) -> bool {
    let (address, zone) = host
        .split_once('%')
        .map_or((host, None), |(a, z)| (a, Some(z)));
    if zone.is_some_and(|zone| {
        zone.is_empty()
            || !zone
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    }) {
        return false;
    }
    Ipv6Addr::from_str(address).is_ok()
}

fn valid_host_part(host: &str) -> bool {
    let ssh_token = matches!(host, "%h" | "%n" | "%p" | "%r")
        || host
            .strip_prefix("${")
            .and_then(|rest| rest.strip_suffix('}'))
            .is_some_and(|name| {
                !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            });
    if ssh_token {
        return true;
    }
    let bytes = host.as_bytes();
    !bytes.is_empty()
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn valid_port_text(port: &str) -> bool {
    !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().ok().is_some_and(|p| p != 0)
}

pub fn validate_free_option(key: &str, tail: &str) -> Result<(), ConfigError> {
    if key.is_empty() && tail.is_empty() {
        return Err(ConfigError::MissingOptionValue);
    }
    validate_option_name(key)?;
    validate_value(Field::OptionValue, tail)?;
    if tail.trim().is_empty() {
        return Err(ConfigError::MissingOptionValue);
    }
    let args = lex_arguments(tail.as_bytes()).ok_or(ConfigError::InvalidQuoting {
        field: Field::OptionValue,
    })?;
    if args.is_empty() {
        return Err(ConfigError::MissingOptionValue);
    }
    let named = ["hostname", "user", "port", "identityfile", "proxyjump"]
        .iter()
        .any(|named| key.eq_ignore_ascii_case(named));
    if named && args.iter().any(String::is_empty) {
        return Err(if key.eq_ignore_ascii_case("port") {
            ConfigError::InvalidPort
        } else if key.eq_ignore_ascii_case("proxyjump") {
            ConfigError::InvalidProxyJump
        } else {
            ConfigError::NotSingleArgument {
                field: Field::OptionValue,
            }
        });
    }
    if key.eq_ignore_ascii_case("port") {
        if args.len() != 1 {
            return Err(ConfigError::InvalidPort);
        }
        validate_port(&args[0])?;
    } else if key.eq_ignore_ascii_case("proxyjump") {
        if args.len() != 1 {
            return Err(ConfigError::InvalidProxyJump);
        }
        validate_proxy_jump(&args[0])?;
    } else if ["hostname", "user", "identityfile"]
        .iter()
        .any(|named| key.eq_ignore_ascii_case(named))
    {
        if args.len() != 1 {
            return Err(ConfigError::NotSingleArgument {
                field: Field::OptionValue,
            });
        }
        validate_single_argument(
            Field::OptionValue,
            &args[0],
            key.eq_ignore_ascii_case("identityfile"),
        )?;
    }
    Ok(())
}

pub(crate) fn validate_named(field: Field, value: &Option<String>) -> Result<(), ConfigError> {
    let Some(value) = value else { return Ok(()) };
    match field {
        Field::HostName | Field::User => validate_single_argument(field, value, false),
        Field::Port => {
            validate_value(field, value)?;
            validate_port(value)
        }
        Field::IdentityFile => validate_single_argument(field, value, true),
        Field::ProxyJump => validate_proxy_jump(value),
        _ => Ok(()),
    }
}
