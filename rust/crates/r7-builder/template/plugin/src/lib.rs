//! `{{filter}}`: TODO say what it does. `register` is what the builder image calls.

use r7::{Answer, ClientRequest, Filter, Gateway};
use serde::Deserialize;

/// Everything this crate adds to the gateway.
pub fn register(gateway: &mut Gateway) {
    gateway.filter::<{{filter}}>();
}

/// TODO: what it does to a request.
pub struct {{filter}} {
    header_name: String,
}

/// Its settings in routes.yaml. A setting the struct does not have is refused, and so is a
/// missing one that is not an `Option`.
#[derive(Deserialize)]
pub struct {{filter}}Config {
    /// An example setting: replace it with the ones the filter needs.
    pub header_name: String,
}

impl Filter for {{filter}} {
    const NAME: &'static str = "{{filter}}";
    type Config = {{filter}}Config;

    /// Checks the settings: an `Err` refuses routes.yaml at this filter's line.
    fn new(config: {{filter}}Config) -> Result<Self, String> {
        if config.header_name.is_empty() {
            return Err("header_name must not be empty".to_owned());
        }
        Ok(Self {
            header_name: config.header_name,
        })
    }

    /// The line the management port shows. Never a secret.
    fn summary(&self) -> String {
        format!("{{filter}} on {}", self.header_name)
    }

    async fn on_client_request(&self, exchange: &mut ClientRequest<'_>) -> Result<(), Answer> {
        // TODO: look at the request, and answer the client with Err(Answer) to stop it here
        let _ = exchange.request().header(&self.header_name);
        Ok(())
    }
}
