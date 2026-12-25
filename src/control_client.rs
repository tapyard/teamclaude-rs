//! Requests of this program's own commands to the control plane of a running server.
//!
//! They use the routes' old name, until 1.0. Every server answers to it; a Node server older than the rename takes the new one for
//! a path of the provider and forwards it, with the names of accounts in it.

use crate::brand::LEGACY_ROUTE_PREFIX;
use crate::error::Result;
use crate::transport::fetch::{FetchOptions, FetchResponse, fetch};

/// Ask `base` (`http://localhost:3456`) for a control route, given without the name: `/status`.
pub async fn control_fetch(base: &str, route: &str, options: FetchOptions) -> Result<FetchResponse> {
    fetch(&format!("{base}{LEGACY_ROUTE_PREFIX}{route}"), options).await
}
