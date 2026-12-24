//! What `ellinden admin connect` prints (ADR-0035).

use std::fmt::Write as _;

use ellinden_protocol::{ApiError, Principal, Scope};

use crate::{
    deployment::{Config, Result},
    service::timestamp,
};

/// The variable that every printed command reads the token from. Client
/// configuration names the variable and never holds the token.
pub const TOKEN_VARIABLE: &str = "ELLINDEN_TOKEN";

pub fn parse_scope(value: &str) -> std::result::Result<Scope, String> {
    match value {
        "repo:read" => Ok(Scope::RepoRead),
        "repo:write" => Ok(Scope::RepoWrite),
        "repo:admin" => Ok(Scope::RepoAdmin),
        _ => Err("expected repo:read, repo:write, or repo:admin".into()),
    }
}

/// Both addresses are printed inside single quotes in shell commands. The
/// allow-list keeps a pasted command from meaning anything else.
fn printable(field: &str, value: &str) -> Result<String> {
    let url = url::Url::parse(value)?;
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-._~:/%+[]".contains(&byte);
    if !matches!(url.scheme(), "http" | "https") || !url.as_str().bytes().all(plain) {
        return Err(ApiError::invalid(
            field,
            "Expected an http or https URL without credentials, a query, or special characters",
        )
        .into());
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

/// The addresses that clients connect to.
pub struct Clients {
    pub mcp_url: String,
    pub git_url: String,
}

impl Clients {
    pub fn new(config: &Config, api_url: Option<&str>) -> Result<Self> {
        let api_url = match api_url {
            Some(value) => printable("api_url", value)?,
            None => format!("http://127.0.0.1:{}", config.api_listen.port()),
        };
        let git_url = config
            .instances()?
            .remove(config.new_repositories())
            .ok_or_else(|| ApiError::invalid("new_repositories", "Name a configured instance"))?
            .public_git_url;
        Ok(Self {
            mcp_url: format!("{api_url}/mcp"),
            git_url: printable("public_git_url", &git_url)?,
        })
    }

    pub fn guide(
        &self,
        tenant: &str,
        agent: &str,
        principal: &Principal,
        token: &str,
    ) -> Result<String> {
        let (mcp, git) = (&self.mcp_url, &self.git_url);
        let expires_at = timestamp(principal.expires_at_ms)?;
        let (tenant_id, agent_id, token_id) = (
            &principal.tenant_id,
            &principal.actor.identity_id,
            &principal.token_id,
        );
        let can = match principal.scope {
            Scope::RepoRead => "read",
            Scope::RepoWrite => "read and write",
            Scope::RepoAdmin | Scope::TenantAdmin => "create, read, write and delete",
        };
        let mut text = String::new();
        let _ = write!(
            text,
            r#"Agent "{agent}" can {can} repositories of tenant "{tenant}" until {expires_at}.

1. Put its token in the environment of your agent. It is not shown again:

   export {TOKEN_VARIABLE}={token}

2. Add Ellinden to your agent. These commands store the variable's name, not the token:

   Claude Code:
   claude mcp add --transport http ellinden '{mcp}' --header 'Authorization: Bearer ${{{TOKEN_VARIABLE}}}'

   Codex:
   codex mcp add ellinden --url '{mcp}' --bearer-token-env-var {TOKEN_VARIABLE}

   Others: Streamable HTTP at {mcp}, with the header "Authorization: Bearer <token>"

3. Start the agent from the same shell and ask it, for example:

   Create an Ellinden repository named hello, commit a README to it, and show me the commit.

To use stock git with the same token, add this once. It applies only to {git}:

   git config --global 'credential.{git}.helper' ''
   git config --global --add 'credential.{git}.helper' '!f() {{ echo username=agent; echo "password=${TOKEN_VARIABLE}"; }}; f'

Run this command again for a new token, or with --agent-name for another agent.
To end access, run "ellinden admin" the way you ran this command, with one of:

   revoke-token --tenant-id {tenant_id} --token-id {token_id}
   disable-identity --tenant-id {tenant_id} --identity-id {agent_id}
"#
        );
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ellinden_protocol::{Actor, IdentityId, IdentityKind, TenantId, TokenId};

    #[test]
    fn guide_shows_the_token_once_and_never_in_a_client_command() {
        let clients = Clients::new(&Config::default(), None).unwrap();
        let principal = Principal {
            tenant_id: TenantId::new(),
            token_id: TokenId::new(),
            actor: Actor {
                identity_id: IdentityId::new(),
                kind: IdentityKind::Agent,
            },
            scope: Scope::RepoAdmin,
            repositories: None,
            expires_at_ms: 0,
        };
        let guide = clients
            .guide("local", "agent", &principal, "SECRET")
            .unwrap();
        assert_eq!(guide.matches("SECRET").count(), 1);
        assert!(guide.contains(&format!(
            "revoke-token --tenant-id {} --token-id {}\n",
            principal.tenant_id, principal.token_id
        )));
        assert!(guide.contains("export ELLINDEN_TOKEN=SECRET\n"));
        assert!(guide.contains(
            "claude mcp add --transport http ellinden 'http://127.0.0.1:8080/mcp' --header 'Authorization: Bearer ${ELLINDEN_TOKEN}'"
        ));
        assert!(guide.contains("'credential.http://127.0.0.1:8083.helper'"));
        assert!(guide.contains(r#"echo "password=$ELLINDEN_TOKEN""#));
    }

    #[test]
    fn api_urls_that_could_change_a_printed_command_are_refused() {
        let config = Config::default();
        for bad in [
            "ftp://host",
            "https://user:pass@host",
            "https://host/?q=1",
            "https://host/$(id)",
            "https://host/'x",
            "https://host/a;id",
            "https://host/a&id",
            "https://host/a|id",
            "https://host/(id)",
            "not a url",
        ] {
            assert!(Clients::new(&config, Some(bad)).is_err(), "{bad}");
        }
        let unsafe_git = Config {
            public_git_url: Some("https://host/$(id)/".into()),
            ..Config::default()
        };
        assert!(Clients::new(&unsafe_git, None).is_err());
        let clients = Clients::new(&config, Some("https://git.example/api/")).unwrap();
        assert_eq!(clients.mcp_url, "https://git.example/api/mcp");
    }

    #[test]
    fn administrator_scope_is_not_offered() {
        assert_eq!(parse_scope("repo:write"), Ok(Scope::RepoWrite));
        assert!(parse_scope("tenant:admin").is_err());
    }
}
