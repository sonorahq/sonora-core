//! How Sonora introduces itself to the services it talks to: the version of the app that runs and
//! the user agents made of it.

use std::sync::{LazyLock, OnceLock, PoisonError, RwLock};

const HOME: &str = "https://github.com/sonorahq/sonora";

static APP: OnceLock<&'static str> = OnceLock::new();
static BROWSER: OnceLock<String> = OnceLock::new();
static MACHINE: RwLock<Option<String>> = RwLock::new(None);
static NAMED: LazyLock<String> = LazyLock::new(|| format!("sonora/{} ({HOME})", version()));
static REACHABLE: LazyLock<String> =
    LazyLock::new(|| format!("sonora/{} ({HOME}; team@sonorahq.org)", version()));

/// Tells every service the version of the app that runs, which an app with releases of its own
/// does before anything else. Only the first call counts.
pub fn introduce(version: &'static str) {
    APP.set(version).ok();
}

/// The version the app introduced itself with, or that of these crates when it did not.
pub fn version() -> &'static str {
    APP.get().copied().unwrap_or(env!("CARGO_PKG_VERSION"))
}

/// Tells the providers what the engine behind the app's browser windows calls itself, for one that
/// has to present the same browser in its own requests. An app names it before it restores an
/// account, and only the first call counts.
pub fn browse(browser: String) {
    BROWSER.set(browser).ok();
}

/// What the engine behind the app's browser windows calls itself, when the app named one.
pub fn browser() -> Option<&'static str> {
    BROWSER.get().map(String::as_str)
}

/// Tells the providers what the machine is called, for a phone, whose host name is no name at all.
pub fn call_machine(name: &str) {
    let name = Some(name.trim().to_owned()).filter(|name| !name.is_empty());
    *MACHINE.write().unwrap_or_else(PoisonError::into_inner) = name;
}

/// What the app called the machine. Without it the host name says which machine this is.
pub fn machine() -> Option<String> {
    let machine = MACHINE.read().unwrap_or_else(PoisonError::into_inner);
    machine.clone()
}

/// The user agent for a service that wants to know who asks.
pub fn named() -> &'static str {
    &NAMED
}

/// The user agent for a service whose terms ask for a contact as well.
pub fn reachable() -> &'static str {
    &REACHABLE
}
