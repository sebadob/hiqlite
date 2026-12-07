//! The data transfer objects of the peer network.
//!
//! openraft 0.10 made the fields of its message types public, so every payload a node puts on a
//! peer socket is built here as our own type and put back together on the receiving side from
//! public fields and public constructors. That puts the network on bincode-next's derived `Encode`
//! / `Decode` and off the serde adapter, which is the faster encoder and the one that cannot be
//! pointed at a type we do not own.
//!
//! Most DTOs carry the same bytes as the openraft type they mirror, and the wire goldens in the
//! state machine compare both codecs on the same value, so a mirror is not a wire break. The
//! conversions are lossless, and every name is the openraft name with `Dto` in front. The append
//! answer is the one shape with no openraft bytes to match: openraft gives its leader an
//! `AppendResult`, a result with no serialization of its own, so the answer on a socket is shaped
//! here and carries the acknowledged log id, the conflicting one and the follower's hint.
//!
//! Log entries also go through these types on their way to the disk: `DtoEntryCodec` is the codec
//! `hiqlite-wal` writes a group's entries with, which is the same bytes as the serde adapter it
//! used before and the derived encoder on the hottest write a node has.
//!
//! Out of the socket the shape is a `From`, which cannot fail. Into the socket it is a `TryFrom`:
//! a membership that names a voter with no node is openraft's own `NodeNotFound`, it comes from a
//! peer we do not control, and it is answered as an error. No message a peer sends reaches an
//! `expect`, and a WAL file that carries one fails its read with the log index in the message.
//!
//! Three leaves stay on the serde adapter, and they are the only places in the network where it is.
//! openraft's error types keep their fields private and carry their source as a boxed `dyn Error`,
//! and `RaftMetrics` carries a log id list with no accessor at all: nothing can be built out of
//! those, and they are types we do not own - which is the line the serde adapter is allowed to sit
//! on. The third leaf is ours and it is a codec limit: bincode-next's `Cow` decoder hands back a
//! borrowed lifetime, so a `Cow<'static, str>` field cannot be filled by a derived decoder, and it
//! goes through the adapter. That is every string of our `Error`, `Query::sql`, `QueryWrite::Batch`,
//! `CacheRequest::Get` and `CounterGet`, `Param` and `ApiStreamRequestPayload::Batch`.

use crate::Node;
use crate::network::WireVote;
use bincode_next::{Decode, Encode};
use openraft::LogId;
use openraft::SnapshotMeta;
use openraft::StoredMembership;
use openraft::Vote;
use openraft::entry::Entry;
use openraft::entry::EntryPayload;
use openraft::errors::NodeNotFound;
use openraft::impls::leader_id_adv::LeaderId;
use openraft::raft::AppendEntriesRequest;
use openraft::raft::AppendError;
use openraft::raft::AppendResult;
use openraft::raft::ConflictHint;
use openraft::raft::SnapshotResponse;
use openraft::raft::TransferLeaderRequest;
use openraft::raft::VoteRequest;
use openraft::raft::VoteResponse;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io;

#[cfg(feature = "cache")]
use crate::store::state_machine::memory::TypeConfigCache;
#[cfg(feature = "cache")]
use crate::store::state_machine::memory::state_machine::CacheRequest;
#[cfg(feature = "sqlite")]
use crate::store::state_machine::sqlite::TypeConfigSqlite;
#[cfg(feature = "sqlite")]
use crate::store::state_machine::sqlite::state_machine::QueryWrite;

/// The leader id a wire message carries. openraft's `LeaderId` is a pair of a term and the node
/// that was voted for in it, and hiqlite uses the `adv` form of it for both of its groups.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Encode, Decode)]
pub(crate) struct DtoLeaderId {
    pub term: u64,
    pub node_id: u64,
}

/// A [`LogId`] in wire shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Encode, Decode)]
pub(crate) struct DtoLogId {
    pub leader_id: DtoLeaderId,
    pub index: u64,
}

/// A [`Vote`] in wire shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Encode, Decode)]
pub(crate) struct DtoVote {
    pub leader_id: DtoLeaderId,
    pub committed: bool,
}

/// A [`Membership`] in wire shape: the joint configs and the nodes map, which is what openraft's
/// own constructor takes. Only a replicated membership comes through here; `/cluster/membership`
/// answers openraft's own type on the serde path, because a client can ask for JSON.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
pub(crate) struct DtoMembership {
    pub configs: Vec<BTreeSet<u64>>,
    pub nodes: BTreeMap<u64, Node>,
}

/// A [`StoredMembership`] in wire shape. openraft keeps its two fields private and builds one with
/// `new`, so the reconstruction goes through that.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
pub(crate) struct DtoStoredMembership {
    pub log_id: Option<DtoLogId>,
    pub membership: DtoMembership,
}

/// A [`SnapshotMeta`] in wire shape.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
pub(crate) struct DtoSnapshotMeta {
    pub last_log_id: Option<DtoLogId>,
    pub last_membership: DtoStoredMembership,
}

/// The payload of one log entry, in wire shape. `Normal` carries the group's own application data,
/// which is a type of ours and gets derived here, so the bytes of a write go out through the derived
/// encoder and not through serde.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
pub(crate) enum DtoEntryPayload<D, M>
where
    D: Encode + Decode<()>,
    M: Encode + Decode<()>,
{
    Blank,
    Normal(D),
    Membership(M),
}

/// One log entry in wire shape.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
pub(crate) struct DtoEntry<D, M>
where
    D: Encode + Decode<()>,
    M: Encode + Decode<()>,
{
    pub log_id: DtoLogId,
    pub payload: DtoEntryPayload<D, M>,
}

/// An [`AppendEntriesRequest`] in wire shape. A heartbeat is the same message with no entries.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
pub(crate) struct DtoAppendEntriesRequest<D, M>
where
    D: Encode + Decode<()>,
    M: Encode + Decode<()>,
{
    pub vote: DtoVote,
    pub prev_log_id: Option<DtoLogId>,
    pub entries: Vec<DtoEntry<D, M>>,
    pub leader_commit: Option<DtoLogId>,
}

/// A [`Membership`] written straight out of openraft's own: the joint configs go as the slice they
/// already are, and the nodes map is walked in its own order. A replicated membership is the one
/// entry payload a write path cannot move, and this is what keeps a socket write and a WAL write from
/// copying it. Same bytes as `DtoMembership`, and the entry goldens pin that.
#[derive(Encode)]
pub(crate) struct DtoMembershipView<'a> {
    pub configs: &'a Vec<BTreeSet<u64>>,
    pub nodes: DtoNodesView<'a>,
}

/// The nodes map of a [`Membership`], written from openraft's own iterator: how many pairs it
/// yields, then the pairs. The iterator hands out owned ids and borrowed nodes, which is exactly
/// what an encode needs and nothing to copy.
pub(crate) struct DtoNodesView<'a>(&'a OpenMembership);

impl Encode for DtoNodesView<'_> {
    fn encode<E: bincode_next::enc::Encoder>(
        &self,
        encoder: &mut E,
    ) -> Result<(), bincode_next::error::EncodeError> {
        encoder.encode_map_len(self.0.nodes().count())?;
        for (id, node) in self.0.nodes() {
            Encode::encode(&id, encoder)?;
            Encode::encode(node, encoder)?;
        }
        Ok(())
    }
}

/// The payload of one log entry, written straight from openraft's own payload, with the same
/// variants in the same order as `DtoEntryPayload`.
#[derive(Encode)]
#[bincode(bounds = "D: Encode")]
pub(crate) enum DtoEntryPayloadView<'a, D>
where
    D: Encode,
{
    Blank,
    Normal(&'a D),
    Membership(DtoMembershipView<'a>),
}

/// One log entry, written straight from openraft's own entry: a socket write and a WAL write take
/// the entry as it already is, so no payload is copied on the way out.
#[derive(Encode)]
#[bincode(bounds = "D: Encode")]
pub(crate) struct DtoEntryView<'a, D>
where
    D: Encode,
{
    pub log_id: DtoLogId,
    pub payload: DtoEntryPayloadView<'a, D>,
}

impl<'a, D> From<&'a OpenEntry<D>> for DtoEntryView<'a, D>
where
    D: openraft::AppData + Encode,
{
    fn from(v: &'a OpenEntry<D>) -> Self {
        let payload = match &v.payload {
            EntryPayload::Blank => DtoEntryPayloadView::Blank,
            EntryPayload::Normal(data) => DtoEntryPayloadView::Normal(data),
            EntryPayload::Membership(membership) => {
                DtoEntryPayloadView::Membership(DtoMembershipView {
                    configs: membership.get_joint_config(),
                    nodes: DtoNodesView(membership),
                })
            }
        };
        Self {
            log_id: v.log_id.into(),
            payload,
        }
    }
}

/// A [`VoteRequest`] in wire shape.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
pub(crate) struct DtoVoteRequest {
    pub vote: DtoVote,
    pub last_log_id: Option<DtoLogId>,
    pub leadership_transfer_from: Option<DtoVote>,
}

/// The log positions a follower hands back with a conflict: its own log after it dropped the
/// conflicting entries. The leader compares these against its own log to find where the two share a
/// prefix, which is what the next probe starts from. They acknowledge nothing.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
pub(crate) struct DtoConflictHint {
    pub log_ids: Vec<DtoLogId>,
}

/// The answer to an [`AppendEntriesRequest`] in wire shape: the log id the follower acknowledges,
/// or the reason it refused the request. openraft's `AppendResult` is that same pair, and the names
/// here are its two halves, so an answer is carried as it is produced on either side and the leader
/// has nothing to rebuild from the request it sent.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
pub(crate) enum DtoAppendEntriesResponse {
    /// The follower holds everything up to this log id. `None` is a request that had nothing to
    /// acknowledge, which is a heartbeat.
    Ack(Option<DtoLogId>),
    /// The request's `prev_log_id` is not this follower's log. The hint names the log it is left
    /// with, and is `None` when the peer sends none.
    Conflict {
        log_id: DtoLogId,
        hint: Option<DtoConflictHint>,
    },
    /// The follower holds a higher vote than the request carried.
    HigherVote(DtoVote),
}

/// A [`VoteResponse`] in wire shape.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
pub(crate) struct DtoVoteResponse {
    pub vote: DtoVote,
    pub vote_granted: bool,
    pub last_log_id: Option<DtoLogId>,
}

/// A `SnapshotResponse` in wire shape.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
pub(crate) struct DtoSnapshotResponse {
    pub vote: DtoVote,
}

/// A [`TransferLeaderRequest`] in wire shape. Its fields are private in openraft and it is built
/// with `new`, which is where the reconstruction goes.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
pub(crate) struct DtoTransferLeaderRequest {
    pub from_leader: DtoVote,
    pub to_node_id: u64,
    pub last_log_id: Option<DtoLogId>,
}

impl From<DtoLeaderId> for LeaderId<u64, u64> {
    fn from(v: DtoLeaderId) -> Self {
        Self {
            term: v.term,
            node_id: v.node_id,
        }
    }
}

impl From<LeaderId<u64, u64>> for DtoLeaderId {
    fn from(v: LeaderId<u64, u64>) -> Self {
        Self {
            term: v.term,
            node_id: v.node_id,
        }
    }
}

impl From<DtoLogId> for LogId<LeaderId<u64, u64>> {
    fn from(v: DtoLogId) -> Self {
        Self {
            leader_id: v.leader_id.into(),
            index: v.index,
        }
    }
}

impl From<LogId<LeaderId<u64, u64>>> for DtoLogId {
    fn from(v: LogId<LeaderId<u64, u64>>) -> Self {
        Self {
            leader_id: v.leader_id.into(),
            index: v.index,
        }
    }
}

impl From<DtoVote> for WireVote {
    fn from(v: DtoVote) -> Self {
        Vote {
            leader_id: v.leader_id.into(),
            committed: v.committed,
        }
    }
}

impl From<WireVote> for DtoVote {
    fn from(v: WireVote) -> Self {
        Self {
            leader_id: v.leader_id.into(),
            committed: v.committed,
        }
    }
}

/// The openraft side of the membership types, as our configs resolve them.
type OpenMembership = openraft::Membership<u64, Node>;
type OpenLeaderId = LeaderId<u64, u64>;
type OpenStoredMembership = StoredMembership<OpenLeaderId, OpenMembership>;
type OpenSnapshotMeta = SnapshotMeta<OpenLeaderId, OpenMembership>;

/// What a wire membership is refused for: a voter in the configs that the nodes map does not
/// carry. openraft's own constructor names the node it could not find.
type WireMembershipError = NodeNotFound<u64>;

/// A membership from a peer is built by openraft's constructor, which refuses a config whose voter
/// has no node. The refusal is the answer a peer gets, never a stop of the node that received it.
impl TryFrom<DtoMembership> for OpenMembership {
    type Error = WireMembershipError;

    fn try_from(v: DtoMembership) -> Result<Self, Self::Error> {
        OpenMembership::new(v.configs, v.nodes)
    }
}

impl From<OpenMembership> for DtoMembership {
    fn from(v: OpenMembership) -> Self {
        Self {
            configs: v.get_joint_config().clone(),
            nodes: v.nodes().map(|(id, node)| (*id, node.clone())).collect(),
        }
    }
}

impl TryFrom<DtoStoredMembership> for OpenStoredMembership {
    type Error = WireMembershipError;

    fn try_from(v: DtoStoredMembership) -> Result<Self, Self::Error> {
        Ok(StoredMembership::new(
            v.log_id.map(Into::into),
            v.membership.try_into()?,
        ))
    }
}

impl From<OpenStoredMembership> for DtoStoredMembership {
    fn from(v: OpenStoredMembership) -> Self {
        Self {
            log_id: (*v.log_id()).map(Into::into),
            membership: v.membership().clone().into(),
        }
    }
}

impl TryFrom<DtoSnapshotMeta> for OpenSnapshotMeta {
    type Error = WireMembershipError;

    fn try_from(v: DtoSnapshotMeta) -> Result<Self, Self::Error> {
        Ok(Self {
            last_log_id: v.last_log_id.map(Into::into),
            last_membership: v.last_membership.try_into()?,
        })
    }
}

impl From<OpenSnapshotMeta> for DtoSnapshotMeta {
    fn from(v: OpenSnapshotMeta) -> Self {
        Self {
            last_log_id: v.last_log_id.map(Into::into),
            last_membership: v.last_membership.into(),
        }
    }
}

/// The openraft side of one log entry, generic over the group's application data.
type OpenEntry<D> = Entry<OpenLeaderId, EntryPayload<D, OpenMembership>>;

impl<D> TryFrom<DtoEntry<D, DtoMembership>> for OpenEntry<D>
where
    D: openraft::AppData + Encode + Decode<()>,
{
    type Error = WireMembershipError;

    fn try_from(v: DtoEntry<D, DtoMembership>) -> Result<Self, Self::Error> {
        let payload = match v.payload {
            DtoEntryPayload::Blank => EntryPayload::Blank,
            DtoEntryPayload::Normal(data) => EntryPayload::Normal(data),
            DtoEntryPayload::Membership(membership) => {
                EntryPayload::Membership(membership.try_into()?)
            }
        };
        Ok(Entry {
            log_id: v.log_id.into(),
            payload,
        })
    }
}

impl<D> From<OpenEntry<D>> for DtoEntry<D, DtoMembership>
where
    D: openraft::AppData + Encode + Decode<()>,
{
    fn from(v: OpenEntry<D>) -> Self {
        let payload = match v.payload {
            EntryPayload::Blank => DtoEntryPayload::Blank,
            EntryPayload::Normal(data) => DtoEntryPayload::Normal(data),
            EntryPayload::Membership(membership) => DtoEntryPayload::Membership(membership.into()),
        };
        Self {
            log_id: v.log_id.into(),
            payload,
        }
    }
}

/// The Raft messages of one group, in both directions. hiqlite runs exactly two groups and the
/// guards in `network` pin that their node id, term and leader id resolve to the same types, so
/// every conversion is written against the group's own config and its own application data.
macro_rules! dto_raft_messages {
    ($config:ty, $data:ty) => {
        impl TryFrom<DtoAppendEntriesRequest<$data, DtoMembership>>
            for AppendEntriesRequest<$config>
        {
            type Error = WireMembershipError;

            fn try_from(
                v: DtoAppendEntriesRequest<$data, DtoMembership>,
            ) -> Result<Self, Self::Error> {
                Ok(Self {
                    vote: v.vote.into(),
                    prev_log_id: v.prev_log_id.map(Into::into),
                    entries: v
                        .entries
                        .into_iter()
                        .map(TryInto::try_into)
                        .collect::<Result<_, _>>()?,
                    leader_commit: v.leader_commit.map(Into::into),
                })
            }
        }

        impl From<AppendEntriesRequest<$config>> for DtoAppendEntriesRequest<$data, DtoMembership> {
            fn from(v: AppendEntriesRequest<$config>) -> Self {
                Self {
                    vote: v.vote.into(),
                    prev_log_id: v.prev_log_id.map(Into::into),
                    entries: v.entries.into_iter().map(Into::into).collect(),
                    leader_commit: v.leader_commit.map(Into::into),
                }
            }
        }

        impl From<DtoVoteRequest> for VoteRequest<$config> {
            fn from(v: DtoVoteRequest) -> Self {
                Self {
                    vote: v.vote.into(),
                    last_log_id: v.last_log_id.map(Into::into),
                    leadership_transfer_from: v.leadership_transfer_from.map(Into::into),
                }
            }
        }

        impl From<VoteRequest<$config>> for DtoVoteRequest {
            fn from(v: VoteRequest<$config>) -> Self {
                Self {
                    vote: v.vote.into(),
                    last_log_id: v.last_log_id.map(Into::into),
                    leadership_transfer_from: v.leadership_transfer_from.map(Into::into),
                }
            }
        }

        impl From<DtoConflictHint> for ConflictHint<$config> {
            fn from(v: DtoConflictHint) -> Self {
                ConflictHint::new(v.log_ids.into_iter().map(Into::into).collect())
            }
        }

        impl From<ConflictHint<$config>> for DtoConflictHint {
            fn from(v: ConflictHint<$config>) -> Self {
                Self {
                    log_ids: v.log_ids.iter().map(|id| (*id).into()).collect(),
                }
            }
        }

        impl From<DtoAppendEntriesResponse> for AppendResult<$config> {
            fn from(v: DtoAppendEntriesResponse) -> Self {
                match v {
                    DtoAppendEntriesResponse::Ack(log_id) => Ok(log_id.map(Into::into)),
                    DtoAppendEntriesResponse::Conflict { log_id, hint } => {
                        Err(AppendError::Conflict {
                            log_id: log_id.into(),
                            hint: hint.map(Into::into),
                        })
                    }
                    DtoAppendEntriesResponse::HigherVote(vote) => {
                        Err(AppendError::HigherVote(vote.into()))
                    }
                }
            }
        }

        impl From<AppendResult<$config>> for DtoAppendEntriesResponse {
            fn from(v: AppendResult<$config>) -> Self {
                match v {
                    Ok(log_id) => Self::Ack(log_id.map(Into::into)),
                    Err(AppendError::Conflict { log_id, hint }) => Self::Conflict {
                        log_id: log_id.into(),
                        hint: hint.map(Into::into),
                    },
                    Err(AppendError::HigherVote(vote)) => Self::HigherVote(vote.into()),
                }
            }
        }

        impl From<DtoVoteResponse> for VoteResponse<$config> {
            fn from(v: DtoVoteResponse) -> Self {
                Self {
                    vote: v.vote.into(),
                    vote_granted: v.vote_granted,
                    last_log_id: v.last_log_id.map(Into::into),
                }
            }
        }

        impl From<VoteResponse<$config>> for DtoVoteResponse {
            fn from(v: VoteResponse<$config>) -> Self {
                Self {
                    vote: v.vote.into(),
                    vote_granted: v.vote_granted,
                    last_log_id: v.last_log_id.map(Into::into),
                }
            }
        }

        impl From<DtoSnapshotResponse> for SnapshotResponse<$config> {
            fn from(v: DtoSnapshotResponse) -> Self {
                Self {
                    vote: v.vote.into(),
                }
            }
        }

        impl From<SnapshotResponse<$config>> for DtoSnapshotResponse {
            fn from(v: SnapshotResponse<$config>) -> Self {
                Self {
                    vote: v.vote.into(),
                }
            }
        }

        impl From<DtoTransferLeaderRequest> for TransferLeaderRequest<$config> {
            fn from(v: DtoTransferLeaderRequest) -> Self {
                TransferLeaderRequest::new(
                    v.from_leader.into(),
                    v.to_node_id,
                    v.last_log_id.map(Into::into),
                )
            }
        }

        impl From<TransferLeaderRequest<$config>> for DtoTransferLeaderRequest {
            fn from(v: TransferLeaderRequest<$config>) -> Self {
                Self {
                    from_leader: v.from_leader().clone().into(),
                    to_node_id: *v.to_node_id(),
                    last_log_id: v.last_log_id().copied().map(Into::into),
                }
            }
        }
    };
}

#[cfg(feature = "sqlite")]
dto_raft_messages!(TypeConfigSqlite, QueryWrite);
#[cfg(feature = "cache")]
dto_raft_messages!(TypeConfigCache, CacheRequest);

/// The application data of a group, which is the payload of a `Normal` entry.
pub(crate) type DtoAppDataOf<C> = <C as openraft::RaftTypeConfig>::D;

// The error half of an answer stays on the serde adapter. openraft's error types keep their fields
// private and carry their source as a boxed `dyn Error`, which nothing can encode, and a node prints
// one of them for every variant anyway. The half of an answer a node acts on - the vote, the log id
// it reached, the ack - is built here and goes through the derived encoder.

/// The error half of a Raft answer: openraft's own error type, kept as a serde leaf.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
#[bincode(bounds = "C: openraft::RaftTypeConfig")]
pub(crate) struct DtoRaftError<C>(#[bincode(with_serde)] pub openraft::errors::RaftError<C>)
where
    C: openraft::RaftTypeConfig;

/// The error half of a snapshot answer: openraft's own stream error, kept as a serde leaf.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
#[bincode(bounds = "C: openraft::RaftTypeConfig")]
pub(crate) struct DtoStreamingError<C>(
    #[bincode(with_serde)] pub openraft::errors::StreamingError<C>,
)
where
    C: openraft::RaftTypeConfig;

/// The reason a leader handover was refused: openraft's own error type, kept as a serde leaf.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
#[bincode(bounds = "C: openraft::RaftTypeConfig")]
pub(crate) struct DtoTransferLeaderError<C>(
    #[bincode(with_serde)] pub openraft::raft::TransferLeaderError<C>,
)
where
    C: openraft::RaftTypeConfig;
/// The WAL codec of a Raft group: a log entry goes out as a DTO through the derived encoder and
/// comes back as openraft's own entry. It writes the same bytes the serde adapter writes - the wire
/// goldens compare the two on one and the same entry - so an existing WAL file reads unchanged, and
/// it writes through `DtoEntryView`, which takes the entry by reference, so the hottest write a
/// node has copies no payload at all, a replicated membership included.
pub(crate) struct DtoEntryCodec<C>
where
    C: openraft::RaftTypeConfig,
{
    _marker: std::marker::PhantomData<fn() -> C>,
}

impl<C> std::fmt::Debug for DtoEntryCodec<C>
where
    C: openraft::RaftTypeConfig,
{
    /// Hand-written so it does not demand `C: Debug`: the codec carries only a `PhantomData`, and
    /// the type name is the whole content there is to show.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DtoEntryCodec")
            .field("config", &std::any::type_name::<C>())
            .finish()
    }
}

impl<C> DtoEntryCodec<C>
where
    C: openraft::RaftTypeConfig,
{
    /// A log entry whose membership lost its nodes is a WAL record this codec cannot hand back,
    /// and the node openraft could not find has to be in the message the replay prints.
    fn membership_error(err: &WireMembershipError) -> bincode_next::error::DecodeError {
        bincode_next::error::DecodeError::Io {
            inner: io::Error::other(format!(
                "log entry membership names a node this group does not have: {err}"
            )),
            additional: 0,
        }
    }
}

macro_rules! dto_entry_codec {
    ($config:ty, $data:ty) => {
        impl hiqlite_wal::codec::EntryCodec<$config> for DtoEntryCodec<$config> {
            fn encode(
                entry: openraft::type_config::alias::EntryOf<$config>,
            ) -> Result<Vec<u8>, bincode_next::error::EncodeError> {
                crate::helpers::serialize(&DtoEntryView::from(&entry))
            }

            fn decode(
                bytes: &[u8],
            ) -> Result<
                openraft::type_config::alias::EntryOf<$config>,
                bincode_next::error::DecodeError,
            > {
                crate::helpers::deserialize::<DtoEntry<$data, DtoMembership>>(bytes)?
                    .try_into()
                    .map_err(|err| DtoEntryCodec::<$config>::membership_error(&err))
            }
        }
    };
}

#[cfg(feature = "sqlite")]
dto_entry_codec!(TypeConfigSqlite, QueryWrite);
#[cfg(feature = "cache")]
dto_entry_codec!(TypeConfigCache, CacheRequest);

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: u64) -> Node {
        Node {
            id,
            addr_raft: format!("127.0.0.1:{}", 3080 + id),
            addr_api: format!("127.0.0.1:{}", 3000 + id),
        }
    }

    /// A voter in the configs with no node in the nodes map is what a broken peer sends, and
    /// openraft's own constructor is the control that refuses it.
    #[test]
    fn wire_membership_without_its_node_is_refused() {
        let wire = DtoMembership {
            configs: vec![BTreeSet::from_iter([1u64, 2u64])],
            nodes: [(1u64, node(1))].into_iter().collect(),
        };

        let err =
            OpenMembership::try_from(wire.clone()).expect_err("a voter with no node is refused");
        assert_eq!(err.node_id, 2u64, "{wire:?}");
    }

    /// The same membership inside a log entry is a WAL record, and a WAL record that cannot be
    /// handed back is a failed read that names the node, never a stop of the node replaying it.
    #[cfg(feature = "sqlite")]
    #[test]
    fn wal_decode_of_an_incomplete_membership_fails_with_the_node() {
        use hiqlite_wal::codec::EntryCodec;

        let entry = DtoEntry::<QueryWrite, DtoMembership> {
            log_id: DtoLogId {
                leader_id: DtoLeaderId {
                    term: 1,
                    node_id: 1,
                },
                index: 7,
            },
            payload: DtoEntryPayload::Membership(DtoMembership {
                configs: vec![BTreeSet::from_iter([1u64, 2u64])],
                nodes: [(1u64, node(1))].into_iter().collect(),
            }),
        };
        let bytes = crate::helpers::serialize(&entry).expect("a fixture entry encodes");

        let err = <DtoEntryCodec<TypeConfigSqlite> as EntryCodec<TypeConfigSqlite>>::decode(&bytes)
            .expect_err("an entry with a voter that has no node does not decode");
        assert!(
            format!("{err}").contains("node this group does not have"),
            "{err}"
        );
    }
}
