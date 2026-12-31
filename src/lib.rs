//! freeway: a self-hosted platform for deploying apps. One binary holds the
//! server (API, deploy pipeline, reverse proxy, dashboard) and the CLI.

pub mod appconfig;
pub mod cli;
pub mod detect;
pub mod fsutil;
pub mod local;
pub mod model;
pub mod out;
pub mod project_file;
pub mod schedule;
pub mod server;
pub mod staticserve;
pub mod term;
pub mod unit;
pub mod validate;
pub mod vars;
