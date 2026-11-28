//! The markers a node line carries in the cluster's node list.
//!
//! A node line is `id addr_raft addr_api`, plus the optional markers `election_disable` and
//! `learner_only`. [`NodeMarkers`] holds the markers of a whole node list, keyed by node id, and
//! [`crate::Node::parse_lines`] fills it while it parses the lines.

use crate::NodeId;
use bincode_next::{Decode, Encode};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::fmt::Display;

/// The marker a node line carries after its three values. A line may name both, and
/// [`NodeMarker::LearnerOnly`] wins that case: a Learner never nominates itself, never votes, and
/// can never lead, so `election_disable` would only repeat for it what a Learner already is.
///
/// [`Node::parse_lines`](crate::Node::parse_lines) resolves the markers of a node list into the
/// `markers` of the [`NodeConfig`](crate::NodeConfig), keyed by node id.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Encode, Decode,
)]
#[serde(rename_all = "snake_case")]
pub enum NodeMarker {
    /// The node never starts an election on its own. It stays a full voting member: it grants
    /// votes, it counts towards the quorum, and a leader can hand the leadership over to it.
    ElectionDisable,
    /// The node joins as a learner and stays one: it replicates, it serves reads, it never votes.
    LearnerOnly,
}

impl Display for NodeMarker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl NodeMarker {
    const ELECTION_DISABLE: &'static str = "election_disable";
    const LEARNER_ONLY: &'static str = "learner_only";

    /// The marker a node line token names, `None` for anything else.
    pub(crate) fn from_token(token: &str) -> Option<Self> {
        match token {
            Self::ELECTION_DISABLE => Some(Self::ElectionDisable),
            Self::LEARNER_ONLY => Some(Self::LearnerOnly),
            _ => None,
        }
    }

    /// The node line token of this marker.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::ElectionDisable => Self::ELECTION_DISABLE,
            Self::LearnerOnly => Self::LEARNER_ONLY,
        }
    }
}

/// The [`NodeMarker`] of every node line that carries one, keyed by node id.
///
/// A [`NodeConfig`](crate::NodeConfig) carries the markers of its node list in here, filled by
/// [`Node::parse_lines`](crate::Node::parse_lines). A node line naming both markers resolves to
/// [`NodeMarker::LearnerOnly`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeMarkers(FxHashMap<NodeId, NodeMarker>);

impl NodeMarkers {
    /// An empty set, the state of a node list where no line carries a marker.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The marker of one node, `None` when its node line carries none.
    #[must_use]
    pub fn get(&self, node_id: NodeId) -> Option<NodeMarker> {
        self.0.get(&node_id).copied()
    }

    /// Set the marker of one node and answer what it was before.
    pub fn insert(&mut self, node_id: NodeId, marker: NodeMarker) -> Option<NodeMarker> {
        self.0.insert(node_id, marker)
    }

    /// The count of marked nodes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// True when no node line carries a marker.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Every marked node id with its marker, in no particular order.
    pub fn iter(&self) -> impl Iterator<Item = (NodeId, NodeMarker)> + '_ {
        self.0.iter().map(|(node_id, marker)| (*node_id, *marker))
    }
}

impl FromIterator<(NodeId, NodeMarker)> for NodeMarkers {
    fn from_iter<T: IntoIterator<Item = (NodeId, NodeMarker)>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl Extend<(NodeId, NodeMarker)> for NodeMarkers {
    fn extend<T: IntoIterator<Item = (NodeId, NodeMarker)>>(&mut self, iter: T) {
        self.0.extend(iter);
    }
}
