//! How a log store writes a Raft log entry and reads it back.
//!
//! The bytes of a log entry are the format of a WAL file, and the entry type is openraft's, which
//! no one can derive an encoder for. A host that has a wire shape of its own for that entry - the
//! data transfer object its network already carries - can hand the codec of that shape to the log
//! store and write its entries through a derived encoder.
//!
//! A codec must produce exactly the bytes of [`WalEntryCodec`], which is the format every
//! existing WAL file holds, or it is a format change and needs a migration.
//!
//! Only the log entries travel through a codec. The header records - the vote, the log ids, the
//! committed pointer - stay on the serde adapter, which is the smaller of the two jobs and the one
//! a node reads once at startup.

use crate::log_store_impl::deserialize;
use crate::log_store_impl::serialize;
use bincode_next::error::DecodeError;
use bincode_next::error::EncodeError;
use openraft::RaftTypeConfig;
use openraft::type_config::alias::EntryOf;

/// The entry codec of a log store.
pub trait EntryCodec<T>
where
    T: RaftTypeConfig,
{
    /// The bytes of one log entry, at one log index. It takes the entry by value: a WAL write must
    /// not clone a payload on its way to the disk.
    /// # Errors
    /// - [`bincode_next::error::EncodeError`] - if the entry cannot be encoded
    fn encode(entry: EntryOf<T>) -> Result<Vec<u8>, EncodeError>;

    /// The entry those bytes hold.
    /// # Errors
    /// - [`bincode_next::error::DecodeError`] - if the bytes do not hold an entry of this group, which
    ///   on a running node means a WAL file written in a format this codec cannot read
    fn decode(bytes: &[u8]) -> Result<EntryOf<T>, DecodeError>;
}

/// The format on disk: bincode-next's serde adapter with the legacy config.
///
/// A log store built without a codec uses this one and reads and writes the bytes it always did.
pub struct WalEntryCodec;

impl<T> EntryCodec<T> for WalEntryCodec
where
    T: RaftTypeConfig,
{
    fn encode(entry: EntryOf<T>) -> Result<Vec<u8>, EncodeError> {
        serialize(&entry)
    }

    fn decode(bytes: &[u8]) -> Result<EntryOf<T>, DecodeError> {
        deserialize(bytes)
    }
}
