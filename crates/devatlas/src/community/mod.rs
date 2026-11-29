mod account;
mod artifacts;
mod backup;
mod capture;
mod compose;
pub mod control_protocol;
mod editor;
mod lineage;
mod mcp;
mod repository;
mod restore;
mod runs;
mod storage;
mod store;
mod sync;
mod sync_crypto;
mod sync_hosted;
mod sync_outbox;
mod terminal;
mod timeline;
mod tools;
mod vault;
mod workspace;
pub use account::cognito_subject;
pub(crate) use timeline::SCHEMA as TIMELINE_SCHEMA;

use crate::ipc::Locations;
use std::{ffi::OsString, io};

pub fn command(verb: &str, args: Vec<OsString>) -> io::Result<Option<i32>> {
    let locations = Locations::from_env()?;
    match verb {
        "account" => account::command(&locations, args).map(|()| None),
        "run" => runs::execute(&locations, args).map(Some),
        "runs" => runs::list(&locations, args).map(|()| None),
        "artifact" => artifacts::register(&locations, args).map(|()| None),
        "lineage" => lineage::command(&locations, args).map(|()| None),
        "timeline" => timeline::command(&locations, args).map(|()| None),
        "capture" => capture::command(&locations, args).map(|()| None),
        "vault" => vault::command(&locations, args).map(|()| None),
        "workspace" => workspace::command(&locations, args).map(|()| None),
        "backup" => backup::command(&locations, args).map(|()| None),
        "sync" => sync::command(&locations, args).map(|()| None),
        "restore" => restore::command(&locations, args).map(|()| None),
        "mcp" => mcp::command(&locations, args).map(|()| None),
        "storage" => storage::command(&locations, args).map(|()| None),
        _ => Err(io::ErrorKind::InvalidInput.into()),
    }
}
