use crate::log;
use hiqlite::{Client, Error};
use openraft::{RaftMetrics, RaftTypeConfig, ServerState};
use std::time::Duration;
use tokio::time;

/// What a cluster reports about itself has to be what it reports ten seconds later, when nothing
/// went through it: the same leader in the same term on every node, in both groups, and a leader
/// whose quorum acknowledgement is still there.
///
/// A heartbeat is the request a follower's election timer waits for, and it travels on a connection
/// of its own per peer and Raft group, apart from the socket that replicates. A cluster with no
/// traffic at all therefore has a leader whose lease stays fresh, and no reason to call an election.
pub async fn test_idle_cluster_keeps_its_state(clients: [&Client; 3]) -> Result<(), Error> {
    let before = state_of(&clients).await?;
    log(format!("idle phase starts, state is {before:?}"));

    time::sleep(Duration::from_secs(10)).await;

    let after = state_of(&clients).await?;
    assert_eq!(
        before, after,
        "ten idle seconds must not change the state of a cluster: {before:?} -> {after:?}"
    );

    log("Idle cluster kept its leaders, its terms and its leases");
    Ok(())
}

/// What one node reports about one Raft group: id, current leader, term, state, and whether its
/// leader has a quorum acknowledgement. That acknowledgement is the stamp a write is admitted on,
/// and an idle leader keeps it on the heartbeats of its peers.
type Reported = (u64, Option<u64>, u64, ServerState, bool);

fn reported<C: RaftTypeConfig<NodeId = u64, Term = u64>>(metrics: &RaftMetrics<C>) -> Reported {
    (
        metrics.id,
        metrics.current_leader,
        metrics.current_term,
        metrics.state,
        metrics.last_quorum_acked.is_some(),
    )
}

/// The `(db, cache)` report of every node, in the order of the clients given.
async fn state_of(clients: &[&Client; 3]) -> Result<[Reported; 6], Error> {
    let mut rows = Vec::new();
    for client in clients {
        let db = client.metrics_db().await?;
        let cache = client.metrics_cache().await?;
        rows.push(reported(&db));
        rows.push(reported(&cache));
    }
    let rows: [Reported; 6] = rows
        .try_into()
        .expect("three nodes report six Raft metrics");
    Ok(rows)
}
