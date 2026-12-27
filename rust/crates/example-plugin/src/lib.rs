//! A filter and a predicate that are not r7's own. `register` is what the builder image calls.

use r7::{Answer, ClientRequest, Filter, Gateway, Predicate, Request};
use serde::Deserialize;

pub fn register(gateway: &mut Gateway) {
    gateway.filter::<BlockToken>().predicate::<HasHeader>();
}

/// Answers 403 to a request that carries one certain token.
pub struct BlockToken {
    token_header: String,
    blocked_token: String,
}

#[derive(Deserialize)]
pub struct BlockTokenConfig {
    token_header: String,
    blocked_token: String,
}

impl Filter for BlockToken {
    const NAME: &'static str = "BlockToken";
    type Config = BlockTokenConfig;

    fn new(config: BlockTokenConfig) -> Result<Self, String> {
        if config.blocked_token.is_empty() {
            return Err("blocked_token must not be empty".to_owned());
        }
        Ok(Self {
            token_header: config.token_header,
            blocked_token: config.blocked_token,
        })
    }

    fn summary(&self) -> String {
        format!("BlockToken in {}", self.token_header)
    }

    async fn on_client_request(&self, exchange: &mut ClientRequest<'_>) -> Result<(), Answer> {
        match exchange.request().header(&self.token_header) {
            Some(token) if token == self.blocked_token => Err(Answer::text(403, "Access Denied")),
            _ => Ok(()),
        }
    }
}

/// Holds for a request that has the header, whatever its value.
pub struct HasHeader {
    header_name: String,
}

#[derive(Deserialize)]
pub struct HasHeaderConfig {
    header_name: String,
}

impl Predicate for HasHeader {
    const NAME: &'static str = "HasHeader";
    type Config = HasHeaderConfig;

    fn new(config: HasHeaderConfig) -> Result<Self, String> {
        Ok(Self {
            header_name: config.header_name,
        })
    }

    fn summary(&self) -> String {
        format!("HasHeader: {}", self.header_name)
    }

    fn test(&self, request: &Request<'_>) -> bool {
        request.header(&self.header_name).is_some()
    }
}
