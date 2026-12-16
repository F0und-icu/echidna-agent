//! Shared validation for Config v1, project registrations and connection probes.

use super::{McpProtocolVersion, McpServerConfig};

#[derive(Debug, thiserror::Error)]
pub(crate) enum McpConfigError {
    #[error("{0}")]
    Invalid(String),
    #[error("{field} must be between 1 and 86400000 milliseconds")]
    Timeout { field: &'static str },
}

pub(crate) fn validate_server_id(id: &str) -> Result<(), McpConfigError> {
    if !(1..=32).contains(&id.len())
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(McpConfigError::Invalid(
            "server id must contain 1..32 ASCII letters, digits, underscores, or hyphens"
                .to_owned(),
        ));
    }
    Ok(())
}

pub(crate) fn validate_timeout(field: &'static str, value: u64) -> Result<(), McpConfigError> {
    if !(1..=86_400_000).contains(&value) {
        return Err(McpConfigError::Timeout { field });
    }
    Ok(())
}

impl McpServerConfig {
    pub(crate) fn validate(&self, id: &str) -> Result<(), McpConfigError> {
        validate_server_id(id)?;
        let invalid = |message: &str| McpConfigError::Invalid(message.to_owned());
        match (&self.url, &self.command) {
            (Some(url), None) => {
                if self.args.is_some() || self.env.is_some() || self.cwd.is_some() {
                    return Err(invalid("args, env and cwd require a stdio command"));
                }
                let url = reqwest::Url::parse(url)
                    .map_err(|error| McpConfigError::Invalid(error.to_string()))?;
                if !matches!(url.scheme(), "http" | "https")
                    || !url.username().is_empty()
                    || url.password().is_some()
                    || url.query().is_some()
                    || url.fragment().is_some()
                {
                    return Err(invalid(
                        "expected an absolute http(s) URL without credentials, query, or fragment",
                    ));
                }
            }
            (None, Some(command)) => {
                if !cfg!(unix) {
                    return Err(invalid("stdio MCP requires Unix"));
                }
                if self.protocol_version != McpProtocolVersion::Legacy20251125 {
                    return Err(invalid("stdio MCP supports only protocol 2025-11-25"));
                }
                if self.credential_ref.is_some() {
                    return Err(invalid(
                        "credential_ref is HTTP-only; use explicit stdio env",
                    ));
                }
                if command.as_os_str().is_empty()
                    || command.as_os_str().as_encoded_bytes().contains(&0)
                    || self.args.iter().flatten().any(|arg| arg.contains('\0'))
                    || self.env.iter().flatten().any(|(key, value)| {
                        key.is_empty() || key.contains(['=', '\0']) || value.contains('\0')
                    })
                    || self.cwd.as_ref().is_some_and(|cwd| {
                        cwd.as_os_str().is_empty()
                            || cwd.as_os_str().as_encoded_bytes().contains(&0)
                    })
                {
                    return Err(invalid(
                        "stdio command, arguments, environment or cwd are invalid",
                    ));
                }
            }
            _ => return Err(invalid("select exactly one MCP url or command")),
        }

        validate_timeout("mcp_servers.timeout_ms", self.timeout_ms)?;
        if let Some(timeout) = self.startup_timeout_ms {
            validate_timeout("mcp_servers.startup_timeout_ms", timeout)?;
        }
        if let Some(reference) = &self.credential_ref {
            let valid = reference
                .strip_prefix("CYBER_AGENT_MCP_")
                .and_then(|name| name.strip_suffix("_API_KEY"))
                .is_some_and(|name| {
                    !name.is_empty()
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                });
            if !valid {
                return Err(invalid(
                    "credential_ref must use the dedicated CYBER_AGENT_MCP_*_API_KEY namespace",
                ));
            }
        }
        Ok(())
    }
}
