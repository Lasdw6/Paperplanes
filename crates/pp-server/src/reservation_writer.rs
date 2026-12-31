use crate::{RuntimeError, runtime::StorageHealth};
use pp_store::{PreparedReservation, ReservationWrite, ReservationWriteResult, Store};
use std::{
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

const COLLECT_FOR: Duration = Duration::from_millis(3);
const MAX_BATCH: usize = 128;

pub(crate) enum Write {
    Reserve {
        request: Box<PreparedReservation>,
        key: Option<String>,
        max_per_node: u32,
        max_sandboxes: u32,
    },
    Ready(Uuid),
}

impl Write {
    fn as_store_write(&self) -> ReservationWrite<'_> {
        match self {
            Self::Reserve {
                request,
                key,
                max_per_node,
                max_sandboxes,
            } => ReservationWrite::Reserve {
                request,
                key: key.as_deref(),
                max_per_node: *max_per_node,
                max_sandboxes: *max_sandboxes,
            },
            Self::Ready(id) => ReservationWrite::Ready(*id),
        }
    }
}

pub(crate) struct CommittedWrite {
    pub result: ReservationWriteResult,
    pub wait: Duration,
    pub commit: Duration,
}

struct QueuedWrite {
    write: Write,
    queued: Instant,
    reply: mpsc::Sender<Result<CommittedWrite, RuntimeError>>,
}

pub(crate) struct ReservationWriter {
    send: Option<mpsc::Sender<QueuedWrite>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl ReservationWriter {
    pub(crate) fn start(
        store: Arc<Mutex<Store>>,
        storage: Arc<StorageHealth>,
    ) -> std::io::Result<Self> {
        // Lifecycle permits bound the queue to one outstanding write per create.
        let (send, receive) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("paperplanes-reservations".into())
            .spawn(move || run(&store, &storage, &receive))?;
        Ok(Self {
            send: Some(send),
            worker: Some(worker),
        })
    }

    pub(crate) fn write(&self, write: Write) -> Result<CommittedWrite, RuntimeError> {
        let (reply, result) = mpsc::channel();
        self.send
            .as_ref()
            .expect("writer is alive")
            .send(QueuedWrite {
                write,
                queued: Instant::now(),
                reply,
            })
            .map_err(|_| RuntimeError::ReservationWriterStopped)?;
        result
            .recv()
            .map_err(|_| RuntimeError::ReservationWriterStopped)?
    }
}

impl Drop for ReservationWriter {
    fn drop(&mut self) {
        self.send.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run(store: &Mutex<Store>, storage: &StorageHealth, receive: &mpsc::Receiver<QueuedWrite>) {
    let mut batch = Vec::with_capacity(MAX_BATCH);
    while let Ok(first) = receive.recv() {
        let deadline = first.queued + COLLECT_FOR;
        batch.push(first);
        while batch.len() < MAX_BATCH {
            let next = if let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
                receive.recv_timeout(remaining).ok()
            } else {
                receive.try_recv().ok()
            };
            let Some(next) = next else { break };
            batch.push(next);
        }

        let waiting = Instant::now();
        let committed = store
            .lock()
            .map_err(|_| RuntimeError::Poisoned)
            .and_then(|mut store| {
                storage.require_available()?;
                let started = Instant::now();
                let committed = store
                    .write_reservations(batch.iter().map(|item| item.write.as_store_write()))
                    .map_err(|error| {
                        storage.observe(RuntimeError::ReservationCommit(Arc::new(error)))
                    })?;
                tracing::debug!(
                    target: "pp_reservations",
                    writes = batch.len(),
                    writer_lock_wait_us = started.duration_since(waiting).as_micros() as u64,
                    sqlite_begin_wait_us = committed.begin_wait.as_micros() as u64,
                    commit_us = committed.commit.as_micros() as u64,
                    transaction_us = started.elapsed().as_micros() as u64,
                    "committed sandbox reservation batch"
                );
                Ok((started, committed))
            });

        match committed {
            Ok((started, committed)) => {
                for (item, result) in batch.drain(..).zip(committed.results) {
                    let _ = item.reply.send(
                        result
                            .map(|result| CommittedWrite {
                                result,
                                wait: started.duration_since(item.queued),
                                commit: committed.commit,
                            })
                            .map_err(RuntimeError::from),
                    );
                }
            }
            Err(RuntimeError::ReservationCommit(error)) => {
                for item in batch.drain(..) {
                    let _ = item
                        .reply
                        .send(Err(RuntimeError::ReservationCommit(Arc::clone(&error))));
                }
            }
            Err(RuntimeError::StorageUnavailable) => {
                for item in batch.drain(..) {
                    let _ = item.reply.send(Err(RuntimeError::StorageUnavailable));
                }
            }
            Err(_) => {
                // The writer lock is poisoned. Closing the channel fails current
                // and subsequent requests before any new node launch.
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pp_api::{Node, NodeState, Sandbox, SandboxState};
    use pp_store::StoreError;

    #[test]
    fn batch_errors_reach_all_waiters_and_outages_fence_queued_admission() {
        let mut store = Store::in_memory("batch-error").unwrap();
        let profiles = pp_profile::built_in_profiles().unwrap();
        let node = Node {
            id: "node".into(),
            state: NodeState::Ready,
            protocol_version: pp_api::NODE_PROTOCOL_VERSION.into(),
        };
        store.register_catalog(&profiles, &node).unwrap();
        let sandbox = Sandbox {
            id: Uuid::new_v4(),
            profile_id: "agent".into(),
            template_id: "agent".into(),
            node_id: node.id,
            state: SandboxState::Running,
            labels: Default::default(),
            created_at_ms: 1,
        };
        let (send, receive) = mpsc::channel();
        let queue = || {
            let (reply, result) = mpsc::channel();
            send.send(QueuedWrite {
                write: Write::Reserve {
                    request: Box::new(PreparedReservation::new(&sandbox).unwrap()),
                    key: None,
                    max_per_node: 2,
                    max_sandboxes: 2,
                },
                queued: Instant::now(),
                reply,
            })
            .unwrap();
            result
        };
        // Both writes collide on the sandbox identity, after the first insert.
        let first = queue();
        let second = queue();
        drop(send);
        let store = Mutex::new(store);
        run(&store, &StorageHealth::default(), &receive);

        let get_error = |reply: mpsc::Receiver<_>| match reply.try_recv() {
            Ok(Err(RuntimeError::ReservationCommit(error))) => error,
            _ => panic!("expected a batch commit error"),
        };
        assert!(Arc::ptr_eq(&get_error(first), &get_error(second)));
        let health = StorageHealth::default();
        health.observe(StoreError::from(std::io::Error::other("I/O fault")).into());
        let (send, pending) = mpsc::channel();
        let (send_result, blocked) = mpsc::channel();
        send.send(QueuedWrite {
            write: Write::Reserve {
                request: Box::new(PreparedReservation::new(&sandbox).unwrap()),
                key: None,
                max_per_node: 2,
                max_sandboxes: 2,
            },
            queued: Instant::now(),
            reply: send_result,
        })
        .unwrap();
        drop(send);
        run(&store, &health, &pending);
        assert!(matches!(
            blocked.try_recv(),
            Ok(Err(RuntimeError::StorageUnavailable))
        ));
        assert!(
            store
                .lock()
                .unwrap()
                .pending_sandboxes()
                .unwrap()
                .is_empty()
        );
    }
}
