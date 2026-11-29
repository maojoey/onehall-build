// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/branches/mod.rs
//! Headquarters and branches: registration, trust, dispatch, intake rules,
//! the pull queue and its puller.
//!
//! Standalone P2 ports the domain only. Not here yet (P4/P5): the workspace
//! relay (`relay`, `relay_error`, `relay_http`, `relay_ws`, `policy`,
//! `tickets`) and the wire routes a remote host calls (`dispatch_wire`,
//! `dispatch_wire_v2`, `pull_wire`), with their tests (`relay_tests`,
//! `security_tests`, `ticket_tests`, `dispatch_wire_tests`,
//! `dispatch_wire_v2_tests`, `delivery_tests`, `pull_tests`).
pub mod model;
#[cfg(test)]
mod native_tests;
pub mod service;
#[cfg(test)]
mod tests;

mod desktop;

pub mod api;

#[cfg(test)]
mod api_tests;
mod validation;

#[cfg(test)]
mod dispatch_tests;

pub mod dispatch;

#[cfg(test)]
mod inbox_tests;

// Intake remains private until authenticated transport and local confirmation are wired.
#[allow(dead_code)]
mod inbox;

#[cfg(test)]
mod trust_tests;

// Trust management remains private until a local authorization flow exists.
#[allow(dead_code)]
mod trust;

#[allow(dead_code)]
mod binding;
#[cfg(test)]
mod binding_tests;

pub mod delivery;
mod delivery_v2;
mod dispatch_result;
pub mod local;
pub mod grant;
pub mod pull;
pub mod puller;
pub(crate) mod owner;
#[cfg(test)]
mod puller_tests;
#[cfg(test)]
mod grant_tests;
