//! SeaORM entities of the host tables (see `migration::m20261020_000000_host_tables`).
//! Domain tables (`hall_*`) keep their entities next to their code in
//! onehall-core, or are used through raw SQL.
pub mod app_metadata;
pub mod assistant;
pub mod folder;
pub mod remote_workspace_connection;
