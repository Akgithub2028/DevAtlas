mod artifacts;
mod lineage;
mod repository;
mod runs;
mod store;
mod tools;

use crate::ipc::Locations;
use std::{ffi::OsString, io};

pub fn command(verb: &str, args: Vec<OsString>) -> io::Result<Option<i32>> {
    let locations = Locations::from_env()?;
    match verb {
        "run" => runs::execute(&locations, args).map(Some),
        "runs" => runs::list(&locations, args).map(|()| None),
        "artifact" => artifacts::register(&locations, args).map(|()| None),
        "lineage" => lineage::command(&locations, args).map(|()| None),
        _ => Err(io::ErrorKind::InvalidInput.into()),
    }
}
