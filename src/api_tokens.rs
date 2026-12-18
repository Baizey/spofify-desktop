//! Account token management uses the interactive cookie grant, never a bearer.
use super::{
    Api, ApiError, INVALID_INPUT, INVALID_RESPONSE, Session, decode, valid_id, valid_text,
};
use chrono::Utc;
use reqwest::{Method, header};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, time::Duration};

pub(super) const PATH: &str = "/api/me/tokens";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Draft {
    name: String,
    permissions: Vec<&'static str>,
    expires_at: Option<i64>,
}

impl Draft {
    pub(crate) fn new(
        name: &str,
        permissions: Vec<&'static str>,
        expires_at: Option<i64>,
        now: i64,
    ) -> Result<Self, &'static str> {
        let name = name.trim();
        if !valid_name(name) {
            return Err("Use 1–80 characters without control characters.");
        }
        if permissions.is_empty() {
            return Err("Select at least one permission.");
        }
        if expires_at.is_some_and(|expiry| expiry <= now) {
            return Err("Choose a future expiry date.");
        }
        Ok(Self {
            name: name.into(),
            permissions,
            expires_at,
        })
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.trim() == name
        && name.chars().count() <= 80
        && !name.chars().any(char::is_control)
}

fn token_id(id: &str) -> bool {
    valid_id(id)
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Token {
    pub id: String,
    pub name: String,
    pub permissions: Vec<String>,
    pub created_at: i64,
    #[serde(deserialize_with = "Option::deserialize")]
    pub expires_at: Option<i64>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub last_used_at: Option<i64>,
}

impl Token {
    fn valid(&self) -> bool {
        token_id(&self.id)
            && valid_name(&self.name)
            && !self.permissions.is_empty()
            && self.permissions.iter().all(|p| valid_text(p, 128))
            && self.permissions.iter().collect::<HashSet<_>>().len() == self.permissions.len()
            && [Some(self.created_at), self.expires_at, self.last_used_at]
                .into_iter()
                .flatten()
                .all(|t| (0..=253_402_300_799).contains(&t))
    }
}

#[derive(Deserialize)]
struct List {
    tokens: Vec<Token>,
}

// Deliberately separate from list metadata. Never Debug, Serialize or clone this result.
#[derive(Deserialize)]
pub(crate) struct Issued {
    pub token: Token,
    pub secret: String,
}

impl Api {
    pub(crate) async fn tokens(&self, session: &Session) -> Result<Vec<Token>, ApiError> {
        self.with_authenticated_network(session, async {
            let mut delays = [250, 750].into_iter();
            loop {
                let request = self
                    .request(self.origin.endpoint(PATH))?
                    .header(header::CACHE_CONTROL, "no-cache, no-store")
                    .header(header::COOKIE, session.cookie()?.clone());
                let result = self.personal_send::<List>(session, request).await;
                // 429/503 and their Retry-After budgets are handled in send_inner.
                if let Err(e) = result
                    && e.status != 503
                    && e.can_retry_restore()
                    && let Some(delay) = delays.next()
                {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    continue;
                }
                let tokens = result?.tokens;
                let mut ids = HashSet::new();
                if !tokens.iter().all(|t| t.valid() && ids.insert(&t.id)) {
                    return Err(INVALID_RESPONSE);
                }
                return Ok(tokens);
            }
        })
        .await
    }

    pub(crate) async fn create_token(
        &self,
        session: &Session,
        draft: &Draft,
    ) -> Result<Issued, ApiError> {
        self.with_authenticated_network(session, async {
            if draft
                .expires_at
                .is_some_and(|t| t <= Utc::now().timestamp())
            {
                return Err(INVALID_INPUT);
            }
            let request = self
                .request_with_method(Method::POST, self.origin.endpoint(PATH))?
                .header(header::CACHE_CONTROL, "no-store")
                .header(header::COOKIE, session.cookie()?.clone())
                .header("X-CSRF-Token", session.csrf()?.clone())
                .json(draft);
            let response = self.send(request, Some(session), false).await?;
            if response.status() != 201 {
                return Err(INVALID_RESPONSE);
            }
            let issued: Issued = decode(response, 16 * 1024).await?;
            if !issued.token.valid()
                || issued.token.name != draft.name
                || issued.token.expires_at != draft.expires_at
                || issued.token.permissions.len() != draft.permissions.len()
                || !issued
                    .token
                    .permissions
                    .iter()
                    .all(|p| draft.permissions.contains(&p.as_str()))
                || !valid_text(&issued.secret, 4096)
            {
                return Err(INVALID_RESPONSE);
            }
            Ok(issued)
        })
        .await
    }

    pub(crate) async fn revoke_token(&self, session: &Session, id: &str) -> Result<(), ApiError> {
        self.with_authenticated_network(session, async {
            if !token_id(id) {
                return Err(INVALID_INPUT);
            }
            let url = self
                .origin
                .endpoint_segments(&["api", "me", "tokens", id])?;
            let request = self
                .request_with_method(Method::DELETE, url)?
                .header(header::COOKIE, session.cookie()?.clone())
                .header("X-CSRF-Token", session.csrf()?.clone());
            let response = self.send(request, Some(session), false).await?;
            if response.status() != 204 {
                return Err(INVALID_RESPONSE);
            }
            Ok(())
        })
        .await
    }
}
