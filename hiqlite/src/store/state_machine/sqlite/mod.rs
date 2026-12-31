use crate::Node;
use crate::Response;
use crate::store::state_machine::sqlite::state_machine::QueryWrite;
use std::io;
use std::path::{Path, PathBuf};

/// Removes a SQLite database and its journal sidecars from a blocking filesystem task. Missing
/// files are normal. Every path is attempted even after an error so one stale sidecar cannot hide
/// another cleanup failure. The first error is returned to the caller.
pub(crate) fn remove_sqlite_files_blocking(path: &Path, include_main: bool) -> io::Result<()> {
    let mut first_error = None;
    for suffix in ["", "-wal", "-shm", "-journal"] {
        if suffix.is_empty() && !include_main {
            continue;
        }
        let mut file = path.as_os_str().to_owned();
        file.push(suffix);
        let file = PathBuf::from(file);
        match std::fs::remove_file(&file) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        }
    }
    match first_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

#[cfg(feature = "backup")]
pub mod backup;
pub mod param;
pub mod snapshot_builder;
pub mod state_machine;
pub mod transaction_variable;
pub mod writer;

mod transaction_env;

openraft::declare_raft_types!(
    pub TypeConfigSqlite:
        D = QueryWrite,
        R = Response,
        Node = Node,
);
