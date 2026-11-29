use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};

use agent_client_protocol::v2::schema as wire;
use async_trait::async_trait;
use kernel::{EventSink, Kernel, SinkError};
use protocol::{
    AgentEvent, AgentEventPayload, RunId, Sequence, SessionId,
    SessionReplayItem, SessionRuntimeSnapshot,
};
use tokio::sync::broadcast;

use crate::AcpEventMapper;
use crate::elicitation::ElicitationChange;
use crate::permission::{ApprovalChange, ApprovalPeers, PendingApproval};
use crate::plan::{TodoToolCalls, ToolCallHistory};
use crate::recovery::{
    GroupMeta, OperationPhase, RecoveryMode, RecoveryPlan, SessionCursor,
};

/// All ACP notifications mapped from one indivisible Kernel event.
#[derive(Debug, Clone, typed_builder::TypedBuilder)]
pub(crate) struct EventGroup {
    /// Recoverable Operation owning this event, when one is active.
    #[builder(default, setter(strip_option))]
    pub(crate) run_id: Option<RunId>,
    /// Monotonic Kernel event sequence shared by every mapped update.
    pub(crate) sequence: Sequence,
    /// Existing ACP event correlation metadata.
    pub(crate) metadata: wire::Meta,
    /// ACP updates in mapper output order.
    pub(crate) updates: Vec<wire::SessionUpdate>,
    /// Explicit boundary for a recoverable Operation journal.
    #[builder(default, setter(strip_option))]
    pub(crate) operation_phase: Option<OperationPhase>,
    /// Internal Operation kind used to distinguish nested compaction boundaries.
    #[builder(default, setter(strip_option))]
    operation_kind: Option<OperationKind>,
    /// Elicitation change for live watchers; replay drops it so settled requests are not re-sent.
    #[builder(default)]
    pub(crate) elicitation: Option<ElicitationChange>,
    /// Tool or plan approval change for live watchers; replay drops it like an elicitation.
    #[builder(default)]
    pub(crate) approval: Option<ApprovalChange>,
    /// Namespaced snapshot key; a newer queue or terminal view replaces it in the journal.
    #[builder(default)]
    pub(crate) snapshot_of: Option<String>,
}

/// Recoverable top-level Operation owning one journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OperationKind {
    Run,
    SlashCommand,
    Compaction,
    UserBash,
}

impl EventGroup {
    /// Returns this group as history: without live-only state updates and notices,
    /// or `None` when nothing remains.
    ///
    /// Filtering before `notifications` keeps the projection count equal to what is sent.
    pub(crate) fn replayed(&self) -> Option<Self> {
        let updates: Vec<_> = self
            .updates
            .iter()
            .filter(|update| {
                !matches!(
                    update,
                    wire::SessionUpdate::StateUpdate(_)
                        | wire::SessionUpdate::Notice(_)
                )
            })
            .cloned()
            .collect();
        // Fields are listed so the updates are cloned once, not again with the group.
        (!updates.is_empty()).then(|| Self {
            run_id: self.run_id.clone(),
            sequence: self.sequence,
            metadata: self.metadata.clone(),
            updates,
            operation_phase: self.operation_phase,
            operation_kind: self.operation_kind,
            elicitation: None,
            approval: None,
            snapshot_of: self.snapshot_of.clone(),
        })
    }

    /// Builds ordered ACP notifications with an atomic projection-group envelope.
    pub(crate) fn notifications(
        &self,
        session_id: &SessionId,
        namespace: &str,
        history: ToolCallHistory,
    ) -> Result<Vec<wire::UpdateSessionNotification>, ProjectionError> {
        // Recovery cursors count only the notifications visible on this connection.
        let visible = self
            .updates
            .iter()
            .filter(|update| history.includes(update));
        let projection_count = visible.clone().count();
        visible
            .cloned()
            .enumerate()
            .map(|(projection_index, update)| {
                let mut metadata = self.metadata.clone();
                if let Some(run_id) = &self.run_id {
                    let builder = GroupMeta::builder()
                        .run_id(run_id.clone())
                        .projection_index(projection_index)
                        .projection_count(projection_count);
                    let recovery = match self.operation_phase {
                        Some(operation_phase) => builder
                            .operation_phase(operation_phase)
                            .build(),
                        None => builder.build(),
                    };
                    let product = metadata
                        .entry(namespace.to_string())
                        .or_insert_with(|| serde_json::json!({}));
                    let product = product.as_object_mut().ok_or_else(|| {
                        ProjectionError::Metadata(format!(
                            "ACP metadata namespace {namespace} is not an object"
                        ))
                    })?;
                    product.insert(
                        "sessionRecovery".to_string(),
                        serde_json::to_value(recovery).map_err(|error| {
                            ProjectionError::Metadata(error.to_string())
                        })?,
                    );
                }
                Ok(wire::UpdateSessionNotification::new(
                    session_id.to_string(),
                    update,
                )
                .meta(metadata))
            })
            .collect()
    }
}

/// Recoverable state retained for the current or most recently completed Operation.
#[derive(typed_builder::TypedBuilder)]
struct OperationJournal {
    /// Stable Operation identifier.
    run_id: RunId,
    /// Top-level lifecycle whose terminal event closes this journal.
    operation_kind: OperationKind,
    /// Durable Session projection captured before the start event.
    baseline: Vec<SessionReplayItem>,
    /// Ordered groups projected since the Operation started.
    groups: Vec<Arc<EventGroup>>,
    /// Whether this Operation can still append events.
    running: bool,
    /// Whether an incremental cursor can safely address this journal.
    incremental_available: bool,
}

/// Foreground state most recently projected for one Session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ForegroundState {
    Running,
    RequiresAction,
    #[default]
    Idle,
}

impl From<ForegroundState> for wire::StateUpdate {
    /// Builds a snapshot that reports the state without new completion or cancellation meaning.
    fn from(state: ForegroundState) -> Self {
        match state {
            ForegroundState::Running => {
                Self::Running(wire::RunningStateUpdate::new())
            }
            ForegroundState::RequiresAction => {
                Self::RequiresAction(wire::RequiresActionStateUpdate::new())
            }
            ForegroundState::Idle => Self::Idle(wire::IdleStateUpdate::new()),
        }
    }
}

/// Mutable journal state protected independently for each Session.
#[derive(Default)]
struct ProjectionState {
    journal: Option<OperationJournal>,
    /// Newest sequence broadcast for this Session, including groups outside any journal.
    last_sequence: Option<Sequence>,
    /// Foreground state left by the newest broadcast state update.
    foreground: ForegroundState,
    /// In-flight todo identities shared by every connection watching the Session.
    todo_tool_calls: TodoToolCalls,
}

impl ProjectionState {
    /// Records a broadcast group so delivery waits, subscriptions, and resume snapshots agree.
    /// Returns whether the Session started or stopped running (left or reached Idle).
    fn record_broadcast(&mut self, group: &EventGroup) -> bool {
        let was_idle = self.foreground == ForegroundState::Idle;
        self.last_sequence = self.last_sequence.max(Some(group.sequence));
        for update in &group.updates {
            if let wire::SessionUpdate::StateUpdate(state) = update {
                self.foreground = match state {
                    wire::StateUpdate::Running(_) => ForegroundState::Running,
                    wire::StateUpdate::RequiresAction(_) => {
                        ForegroundState::RequiresAction
                    }
                    wire::StateUpdate::Idle(_) => ForegroundState::Idle,
                    // An unknown future state leaves the running judgment unchanged.
                    _ => self.foreground,
                };
            }
        }
        was_idle != (self.foreground == ForegroundState::Idle)
    }
}

/// Tells every connection when one Session starts or stops running, including
/// Sessions no connection watches (subagents, other windows' Sessions).
struct RuntimeAnnouncer {
    session_id: SessionId,
    sender: broadcast::Sender<SessionRuntimeSnapshot>,
}

impl RuntimeAnnouncer {
    /// Broadcasts the running flag `foreground` implies; no receiver is fine.
    fn announce(&self, foreground: ForegroundState) {
        let _send_result = self.sender.send(SessionRuntimeSnapshot {
            session_id: self.session_id.clone(),
            running: foreground != ForegroundState::Idle,
        });
    }
}

/// Failures while retaining or replaying one Session projection.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ProjectionError {
    /// One Session projection lock was poisoned.
    #[error("ACP Session projection lock poisoned")]
    Poisoned,
    /// The requested Operation journal is unavailable.
    #[error("ACP Operation projection journal is unavailable")]
    CursorUnavailable,
    /// ACP projection metadata could not be represented on the wire.
    #[error("invalid ACP projection metadata: {0}")]
    Metadata(String),
}

/// Atomic journal snapshot plus the live receiver created before that snapshot.
#[derive(typed_builder::TypedBuilder)]
pub(crate) struct ProjectionFeed {
    /// Durable Session projection preceding the retained Operation.
    pub(crate) baseline: Vec<SessionReplayItem>,
    /// Retained event groups at or after the requested sequence.
    pub(crate) backlog: Vec<Arc<EventGroup>>,
    /// Receiver for groups published after subscription began.
    pub(crate) receiver: broadcast::Receiver<Arc<EventGroup>>,
    /// Operation journal attached by this subscription.
    pub(crate) run_id: RunId,
    /// Inclusive sequence requested by the client.
    pub(crate) next_sequence: Sequence,
    /// Last sequence present when the snapshot was captured.
    pub(crate) tail_sequence: Sequence,
    /// Newest Session sequence broadcast before the receiver subscribed.
    pub(crate) delivered: Option<Sequence>,
    /// Foreground state at subscription time, for the resume snapshot.
    pub(crate) state: ForegroundState,
    /// Whether the Operation was still active at snapshot time.
    pub(crate) running: bool,
}

/// Live receiver plus the newest sequence broadcast before it subscribed.
pub(crate) struct LiveFeed {
    pub(crate) receiver: broadcast::Receiver<Arc<EventGroup>>,
    /// Groups at or before this sequence never reach `receiver`.
    pub(crate) delivered: Option<Sequence>,
    /// Foreground state at subscription time, for the resume snapshot.
    pub(crate) state: ForegroundState,
}

/// Exclusive source selected for a durable replay after its Store snapshot.
pub(crate) enum DurableResumeSelection {
    /// A newly available journal supersedes the captured Store snapshot.
    Retained(ProjectionFeed),
    /// No journal existed, so the captured Store snapshot precedes the live stream.
    Live {
        replay: Vec<SessionReplayItem>,
        live: LiveFeed,
    },
}

/// One Session's recoverable journal and connection-independent broadcast stream.
pub(crate) struct SessionProjection {
    state: Mutex<ProjectionState>,
    sender: broadcast::Sender<Arc<EventGroup>>,
    pub(crate) approval_peers: Arc<ApprovalPeers>,
    /// Registry-wide running announcements; absent for standalone projections.
    runtime: Option<RuntimeAnnouncer>,
}

impl SessionProjection {
    /// Creates one bounded Session projection broadcast stream.
    pub(crate) fn new(capacity: usize) -> Self {
        let (sender, _receiver) = broadcast::channel(capacity);
        Self {
            state: Mutex::new(ProjectionState::default()),
            sender,
            approval_peers: Arc::default(),
            runtime: None,
        }
    }

    /// Announces this Session's running changes on the registry-wide `sender`.
    fn announcing(
        mut self,
        session_id: SessionId,
        sender: broadcast::Sender<SessionRuntimeSnapshot>,
    ) -> Self {
        self.runtime = Some(RuntimeAnnouncer { session_id, sender });
        self
    }

    /// Ends a removed projection's running state: no Idle group may follow
    /// (a later one would start a fresh, already Idle projection), so clients
    /// would otherwise show the Session running until they reconnect.
    fn stop_running(&self) -> Result<(), ProjectionError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_poison_error| ProjectionError::Poisoned)?;
        let changed = state.foreground != ForegroundState::Idle;
        state.foreground = ForegroundState::Idle;
        self.announce_change(changed, state.foreground);
        Ok(())
    }

    /// Announces a running change found while the state lock is held, so two
    /// changes of one Session reach every connection in order.
    fn announce_change(&self, changed: bool, foreground: ForegroundState) {
        if changed && let Some(runtime) = &self.runtime {
            runtime.announce(foreground);
        }
    }

    /// Appends one group to its Operation journal before broadcasting it.
    pub(crate) fn append_group(
        &self,
        group: Arc<EventGroup>,
        baseline: Vec<SessionReplayItem>,
    ) -> Result<(), ProjectionError> {
        {
            let mut state = self
                .state
                .lock()
                .map_err(|_poison_error| ProjectionError::Poisoned)?;
            if group.operation_phase == Some(OperationPhase::Start) {
                let run_id = group
                    .run_id
                    .clone()
                    .ok_or(ProjectionError::CursorUnavailable)?;
                state.journal = Some(
                    OperationJournal::builder()
                        .run_id(run_id)
                        .operation_kind(
                            group.operation_kind.unwrap_or(OperationKind::Run),
                        )
                        .baseline(baseline)
                        .groups(vec![Arc::clone(&group)])
                        .running(true)
                        .incremental_available(true)
                        .build(),
                );
            } else if let Some(journal) = state.journal.as_mut()
                // A finished Operation still owns the events it caused: a
                // background process exits after its Run ended, so an ungrouped
                // or same-Run group must stay in the journal. Dropping it would
                // hide the exit from a resume, which prefers this journal over
                // the Store snapshot, and leave a phantom open terminal.
                && group
                    .run_id
                    .as_ref()
                    .is_none_or(|run_id| *run_id == journal.run_id)
            {
                // Complete queue and terminal snapshots supersede earlier views;
                // discarded sequence positions remain valid inclusive resume cursors.
                if let Some(snapshot_key) = &group.snapshot_of {
                    journal.groups.retain(|kept| {
                        kept.snapshot_of.as_ref() != Some(snapshot_key)
                    });
                }
                journal.groups.push(Arc::clone(&group));
                if group.operation_phase == Some(OperationPhase::End) {
                    journal.running = false;
                }
            }
            let changed = state.record_broadcast(&group);
            // Broadcasting under the state lock lets subscribers split the stream
            // at an exact sequence. A missing receiver is expected while every
            // ACP transport is offline.
            let _send_result = self.sender.send(group);
            self.announce_change(changed, state.foreground);
        }
        Ok(())
    }

    /// Subscribes to future groups together with the boundary already broadcast.
    pub(crate) fn subscribe_live(&self) -> Result<LiveFeed, ProjectionError> {
        let state = self
            .state
            .lock()
            .map_err(|_poison_error| ProjectionError::Poisoned)?;
        Ok(LiveFeed {
            receiver: self.sender.subscribe(),
            delivered: state.last_sequence,
            state: state.foreground,
        })
    }

    /// Returns the newest broadcast sequence, independent of any recovery cursor.
    pub(crate) fn last_sequence(
        &self,
    ) -> Result<Option<Sequence>, ProjectionError> {
        Ok(self
            .state
            .lock()
            .map_err(|_poison_error| ProjectionError::Poisoned)?
            .last_sequence)
    }

    /// Returns retained groups from one inclusive Operation event cursor.
    pub(crate) fn snapshot_from(
        &self,
        run_id: &RunId,
        sequence: Sequence,
    ) -> Result<Vec<Arc<EventGroup>>, ProjectionError> {
        let state = self
            .state
            .lock()
            .map_err(|_poison_error| ProjectionError::Poisoned)?;
        let journal = state
            .journal
            .as_ref()
            .filter(|journal| {
                &journal.run_id == run_id && journal.incremental_available
            })
            .ok_or(ProjectionError::CursorUnavailable)?;
        let head = journal
            .groups
            .first()
            .map(|group| group.sequence.get())
            .ok_or(ProjectionError::CursorUnavailable)?;
        let tail = journal
            .groups
            .last()
            .map(|group| group.sequence.get())
            .ok_or(ProjectionError::CursorUnavailable)?;
        if sequence.get() < head || sequence.get() > tail.saturating_add(1) {
            return Err(ProjectionError::CursorUnavailable);
        }
        Ok(journal
            .groups
            .iter()
            .filter(|group| group.sequence >= sequence)
            .map(Arc::clone)
            .collect())
    }

    /// Atomically attaches a receiver and snapshots one inclusive journal cursor.
    pub(crate) fn subscribe_from_cursor(
        &self,
        run_id: &RunId,
        sequence: Sequence,
    ) -> Result<ProjectionFeed, ProjectionError> {
        // Appends broadcast under this lock, so subscribing inside it splits the
        // stream exactly between the snapshot and the live receiver.
        let state = self
            .state
            .lock()
            .map_err(|_poison_error| ProjectionError::Poisoned)?;
        let receiver = self.sender.subscribe();
        let journal = state
            .journal
            .as_ref()
            .filter(|journal| {
                &journal.run_id == run_id && journal.incremental_available
            })
            .ok_or(ProjectionError::CursorUnavailable)?;
        let head = journal
            .groups
            .first()
            .map(|group| group.sequence.get())
            .ok_or(ProjectionError::CursorUnavailable)?;
        let tail_sequence = journal
            .groups
            .last()
            .map(|group| group.sequence)
            .ok_or(ProjectionError::CursorUnavailable)?;
        if sequence.get() < head
            || sequence.get() > tail_sequence.get().saturating_add(1)
        {
            return Err(ProjectionError::CursorUnavailable);
        }
        Ok(ProjectionFeed::builder()
            .baseline(Vec::new())
            .backlog(
                journal
                    .groups
                    .iter()
                    .filter(|group| group.sequence >= sequence)
                    .map(Arc::clone)
                    .collect(),
            )
            .receiver(receiver)
            .run_id(journal.run_id.clone())
            .next_sequence(sequence)
            .tail_sequence(tail_sequence)
            .delivered(state.last_sequence)
            .state(state.foreground)
            .running(journal.running)
            .build())
    }

    /// Atomically attaches a receiver and snapshots the full retained Operation.
    pub(crate) fn subscribe_from_start(
        &self,
    ) -> Result<ProjectionFeed, ProjectionError> {
        let state = self
            .state
            .lock()
            .map_err(|_poison_error| ProjectionError::Poisoned)?;
        let receiver = self.sender.subscribe();
        let journal = state
            .journal
            .as_ref()
            .ok_or(ProjectionError::CursorUnavailable)?;
        let next_sequence = journal
            .groups
            .first()
            .map(|group| group.sequence)
            .ok_or(ProjectionError::CursorUnavailable)?;
        let tail_sequence = journal
            .groups
            .last()
            .map(|group| group.sequence)
            .ok_or(ProjectionError::CursorUnavailable)?;
        Ok(ProjectionFeed::builder()
            .baseline(journal.baseline.clone())
            .backlog(journal.groups.iter().map(Arc::clone).collect())
            .receiver(receiver)
            .run_id(journal.run_id.clone())
            .next_sequence(next_sequence)
            .tail_sequence(tail_sequence)
            .delivered(state.last_sequence)
            .state(state.foreground)
            .running(journal.running)
            .build())
    }

    /// Records the identity of todo patches before the group enters the shared journal.
    pub(crate) fn identify_todo_calls(
        &self,
        payload: &protocol::AgentEventPayload,
        updates: &mut [wire::SessionUpdate],
    ) -> Result<(), ProjectionError> {
        self.state
            .lock()
            .map_err(|_poison_error| ProjectionError::Poisoned)?
            .todo_tool_calls
            .identify(payload, updates);
        Ok(())
    }

    /// Returns the active Operation identifier used by events without one in their payload.
    fn active_operation(
        &self,
    ) -> Result<Option<(RunId, OperationKind)>, ProjectionError> {
        let state = self
            .state
            .lock()
            .map_err(|_poison_error| ProjectionError::Poisoned)?;
        Ok(state
            .journal
            .as_ref()
            .filter(|journal| journal.running)
            .map(|journal| (journal.run_id.clone(), journal.operation_kind)))
    }

    /// Selects incremental watch only when the retained journal covers the cursor.
    fn recovery_plan(
        &self,
        cursor: &SessionCursor,
    ) -> Result<RecoveryPlan, ProjectionError> {
        let state = self
            .state
            .lock()
            .map_err(|_poison_error| ProjectionError::Poisoned)?;
        let Some(journal) = state.journal.as_ref() else {
            return Ok(RecoveryPlan::builder()
                .session_id(cursor.session_id.clone())
                .mode(RecoveryMode::Resume)
                .running(false)
                .build());
        };
        let covered = journal.incremental_available
            && journal.run_id == cursor.run_id
            && journal
                .groups
                .first()
                .is_some_and(|group| cursor.next_sequence >= group.sequence)
            && journal.groups.last().is_some_and(|group| {
                cursor.next_sequence.get()
                    <= group.sequence.get().saturating_add(1)
            });
        if covered {
            Ok(RecoveryPlan::builder()
                .session_id(cursor.session_id.clone())
                .mode(RecoveryMode::Watch)
                .run_id(cursor.run_id.clone())
                .next_sequence(cursor.next_sequence)
                .running(journal.running)
                .build())
        } else {
            Ok(RecoveryPlan::builder()
                .session_id(cursor.session_id.clone())
                .mode(RecoveryMode::Resume)
                .running(journal.running)
                .build())
        }
    }

    /// Returns whether an Operation journal is currently retained.
    fn has_journal(&self) -> Result<bool, ProjectionError> {
        Ok(self
            .state
            .lock()
            .map_err(|_poison_error| ProjectionError::Poisoned)?
            .journal
            .is_some())
    }

    /// Drops the retained Operation journal while keeping live subscribers.
    ///
    /// Tree navigation moves the active branch without an Operation, so the
    /// journal's baseline no longer matches the Store; loads must replay it.
    fn discard_journal(&self) -> Result<(), ProjectionError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_poison_error| ProjectionError::Poisoned)?;
        // A running journal began after the navigation released the Session,
        // so its baseline already reflects the moved branch.
        if state
            .journal
            .as_ref()
            .is_some_and(|journal| !journal.running)
        {
            state.journal = None;
        }
        Ok(())
    }

    /// Publishes an ungrouped Idle fallback and disables incremental recovery.
    fn publish_terminal_fallback(&self) -> Result<(), ProjectionError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_poison_error| ProjectionError::Poisoned)?;
        let next = state
            .journal
            .as_ref()
            .and_then(|journal| journal.groups.last())
            .map_or(1, |group| group.sequence.get().saturating_add(1));
        if let Some(journal) = state.journal.as_mut() {
            journal.running = false;
            journal.incremental_available = false;
        }
        let sequence = Sequence::try_from(next)
            .map_err(|error| ProjectionError::Metadata(error.to_string()))?;
        let terminal = EventGroup::builder()
            .sequence(sequence)
            .metadata(wire::Meta::default())
            .updates(vec![wire::SessionUpdate::StateUpdate(
                wire::StateUpdate::Idle(wire::IdleStateUpdate::new()),
            )])
            .build();
        let terminal = Arc::new(terminal);
        let changed = state.record_broadcast(&terminal);
        let _send_result = self.sender.send(terminal);
        self.announce_change(changed, state.foreground);
        Ok(())
    }
}

/// Factory-wide registry retaining one projection stream per Kernel Session.
pub(crate) struct ProjectionRegistry {
    kernel: Arc<Kernel>,
    sessions: Mutex<BTreeMap<SessionId, Arc<SessionProjection>>>,
    /// Every Session's running changes, for each connection's runtime watcher.
    runtime: broadcast::Sender<SessionRuntimeSnapshot>,
}

/// Routes delegated and reporter runs into the same ACP recovery projection.
pub(crate) struct ProjectionSinks(pub(crate) Weak<ProjectionRegistry>);

impl kernel::SessionEventSinks for ProjectionSinks {
    /// Resolves a connection-independent event sink for the target Session.
    fn sink(&self, session_id: &SessionId) -> Arc<dyn EventSink> {
        Arc::new(ProjectionSink {
            session_id: session_id.clone(),
            registry: self.0.clone(),
        })
    }
}

impl ProjectionRegistry {
    /// Creates an empty projection registry for one shared Kernel.
    pub(crate) fn new(kernel: Arc<Kernel>) -> Self {
        // Changes are two per Run; a lagging connection is told to re-query.
        let (runtime, _receiver) = broadcast::channel(1024);
        Self {
            kernel,
            sessions: Mutex::new(BTreeMap::new()),
            runtime,
        }
    }

    /// Subscribes to every Session's running changes, then reads each
    /// projected Session's current state. Changes after the read also reach
    /// the receiver, so a connection that sends the snapshot first and then
    /// the changes ends on every Session's latest state.
    pub(crate) fn watch_runtime(
        &self,
    ) -> Result<
        (
            broadcast::Receiver<SessionRuntimeSnapshot>,
            Vec<SessionRuntimeSnapshot>,
        ),
        ProjectionError,
    > {
        let receiver = self.runtime.subscribe();
        Ok((receiver, self.runtime_snapshot()?))
    }

    /// Reads whether each projected Session is running; a Session without a
    /// projection has not run in this process.
    pub(crate) fn runtime_snapshot(
        &self,
    ) -> Result<Vec<SessionRuntimeSnapshot>, ProjectionError> {
        let projections = self
            .sessions
            .lock()
            .map_err(|_poison_error| ProjectionError::Poisoned)?
            .iter()
            .map(|(session_id, projection)| {
                (session_id.clone(), Arc::clone(projection))
            })
            .collect::<Vec<_>>();
        projections
            .into_iter()
            .map(|(session_id, projection)| {
                let foreground = projection
                    .state
                    .lock()
                    .map_err(|_poison_error| ProjectionError::Poisoned)?
                    .foreground;
                Ok(SessionRuntimeSnapshot {
                    session_id,
                    running: foreground != ForegroundState::Idle,
                })
            })
            .collect()
    }

    /// Creates a connection-independent event sink for one Session.
    pub(crate) fn sink(
        self: &Arc<Self>,
        session_id: SessionId,
    ) -> Arc<dyn EventSink> {
        Arc::new(ProjectionSink {
            session_id,
            registry: Arc::downgrade(self),
        })
    }

    /// Subscribes to future projected groups for one Session with their delivery boundary.
    pub(crate) fn subscribe_live(
        &self,
        session_id: &SessionId,
    ) -> Result<LiveFeed, ProjectionError> {
        self.projection(session_id)?.subscribe_live()
    }

    /// Returns the newest broadcast sequence for a projected Session, if any.
    pub(crate) fn last_sequence(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<Sequence>, ProjectionError> {
        let projection = self
            .sessions
            .lock()
            .map_err(|_poison_error| ProjectionError::Poisoned)?
            .get(session_id)
            .map(Arc::clone);
        projection.map_or(Ok(None), |projection| projection.last_sequence())
    }

    /// Atomically subscribes from one inclusive Operation cursor.
    pub(crate) fn subscribe_from_cursor(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
        sequence: Sequence,
    ) -> Result<ProjectionFeed, ProjectionError> {
        self.projection(session_id)?
            .subscribe_from_cursor(run_id, sequence)
    }

    /// Reads retained groups for watcher lag compensation.
    pub(crate) fn snapshot_from(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
        sequence: Sequence,
    ) -> Result<Vec<Arc<EventGroup>>, ProjectionError> {
        self.projection(session_id)?.snapshot_from(run_id, sequence)
    }

    /// Atomically subscribes from the retained Operation baseline.
    pub(crate) fn subscribe_from_start(
        &self,
        session_id: &SessionId,
    ) -> Result<ProjectionFeed, ProjectionError> {
        self.projection(session_id)?.subscribe_from_start()
    }

    /// Selects either a retained journal or an earlier durable snapshot, never both.
    pub(crate) fn select_durable_resume(
        &self,
        session_id: &SessionId,
        live: LiveFeed,
        replay: Vec<SessionReplayItem>,
    ) -> Result<DurableResumeSelection, ProjectionError> {
        match self.subscribe_from_start(session_id) {
            Ok(subscription) => {
                Ok(DurableResumeSelection::Retained(subscription))
            }
            Err(ProjectionError::CursorUnavailable) => {
                Ok(DurableResumeSelection::Live { replay, live })
            }
            Err(error) => Err(error),
        }
    }

    /// Returns whether a Session has a recoverable current or completed journal.
    pub(crate) fn has_journal(
        &self,
        session_id: &SessionId,
    ) -> Result<bool, ProjectionError> {
        let projection = self
            .sessions
            .lock()
            .map_err(|_poison_error| ProjectionError::Poisoned)?
            .get(session_id)
            .map(Arc::clone);
        projection.map_or(Ok(false), |projection| projection.has_journal())
    }

    /// Drops retained projection state after Session close or deletion.
    pub(crate) fn remove(
        &self,
        session_id: &SessionId,
    ) -> Result<(), ProjectionError> {
        let removed = self
            .sessions
            .lock()
            .map_err(|_poison_error| ProjectionError::Poisoned)?
            .remove(session_id);
        if let Some(removed) = removed {
            tracing::info!("removed ACP projection for Session {}", session_id);
            removed.stop_running()?;
        }
        Ok(())
    }

    /// Selects the recovery plan for one Initialize cursor.
    pub(crate) fn recovery_plan(
        &self,
        cursor: &SessionCursor,
    ) -> Result<RecoveryPlan, ProjectionError> {
        let projection = self
            .sessions
            .lock()
            .map_err(|_poison_error| ProjectionError::Poisoned)?
            .get(&cursor.session_id)
            .map(Arc::clone);
        match projection {
            Some(projection) => projection.recovery_plan(cursor),
            None => Ok(RecoveryPlan::builder()
                .session_id(cursor.session_id.clone())
                .mode(RecoveryMode::Resume)
                .running(false)
                .build()),
        }
    }

    /// Ends the live UI state after a fatal Kernel error without claiming a complete cursor.
    pub(crate) fn publish_terminal_fallback(
        &self,
        session_id: &SessionId,
    ) -> Result<(), ProjectionError> {
        self.projection(session_id)?.publish_terminal_fallback()
    }

    /// Resolves or creates one Session projection without holding the map lock afterward.
    pub(crate) fn projection(
        &self,
        session_id: &SessionId,
    ) -> Result<Arc<SessionProjection>, ProjectionError> {
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_poison_error| ProjectionError::Poisoned)?;
        Ok(Arc::clone(
            sessions.entry(session_id.clone()).or_insert_with(|| {
                Arc::new(
                    SessionProjection::new(256)
                        .announcing(session_id.clone(), self.runtime.clone()),
                )
            }),
        ))
    }
}

/// Kernel event sink that journals and broadcasts ACP updates independently of transports.
struct ProjectionSink {
    session_id: SessionId,
    registry: Weak<ProjectionRegistry>,
}

#[async_trait]
impl EventSink for ProjectionSink {
    /// Maps one Kernel event once before retaining and broadcasting its ACP group.
    async fn emit(&self, event: AgentEvent) -> Result<(), SinkError> {
        // The protocol host may disappear while the Kernel remains usable headlessly.
        let Some(registry) = self.registry.upgrade() else {
            return Ok(());
        };
        let projection =
            registry.projection(&self.session_id).map_err(|error| {
                tracing::error!(
                    "failed to resolve ACP projection for Session {}: {}",
                    self.session_id,
                    error
                );
                SinkError::Consumer(error.to_string())
            })?;
        // Tree navigation is not an Operation, so a retained journal still
        // holds the branch before the move; loads must replay the Store.
        if matches!(event.payload, AgentEventPayload::BranchNavigated { .. }) {
            projection.discard_journal().map_err(|error| {
                tracing::error!(
                    "failed to discard ACP journal for Session {}: {}",
                    self.session_id,
                    error
                );
                SinkError::Consumer(error.to_string())
            })?;
        }
        let active_operation =
            projection.active_operation().map_err(|error| {
                tracing::error!(
                    "failed to read active ACP Operation for Session {}: {}",
                    self.session_id,
                    error
                );
                SinkError::Consumer(error.to_string())
            })?;
        let (run_id, operation_phase, operation_kind) = match &event.payload {
            AgentEventPayload::RunStart { run_id } => (
                Some(run_id.clone()),
                Some(OperationPhase::Start),
                Some(OperationKind::Run),
            ),
            AgentEventPayload::SlashCommandStart { run_id, .. } => (
                Some(run_id.clone()),
                Some(OperationPhase::Start),
                Some(OperationKind::SlashCommand),
            ),
            AgentEventPayload::AgentSettled { run_id, .. } => (
                Some(run_id.clone()),
                Some(OperationPhase::End),
                Some(OperationKind::Run),
            ),
            AgentEventPayload::SlashCommandEnd { run_id, .. } => (
                Some(run_id.clone()),
                Some(OperationPhase::End),
                Some(OperationKind::SlashCommand),
            ),
            AgentEventPayload::UserBashStarted { run_id, .. } => (
                Some(run_id.clone()),
                Some(OperationPhase::Start),
                Some(OperationKind::UserBash),
            ),
            AgentEventPayload::UserBashFinished { run_id, .. } => (
                Some(run_id.clone()),
                Some(OperationPhase::End),
                Some(OperationKind::UserBash),
            ),
            AgentEventPayload::CompactionStart { run_id, .. }
                if active_operation.is_none() =>
            {
                (
                    Some(run_id.clone()),
                    Some(OperationPhase::Start),
                    Some(OperationKind::Compaction),
                )
            }
            AgentEventPayload::CompactionEnd { run_id, .. }
                if active_operation.as_ref().is_some_and(
                    |(active_run_id, kind)| {
                        active_run_id == run_id
                            && *kind == OperationKind::Compaction
                    },
                ) =>
            {
                (
                    Some(run_id.clone()),
                    Some(OperationPhase::End),
                    Some(OperationKind::Compaction),
                )
            }
            AgentEventPayload::TurnStart { run_id }
            | AgentEventPayload::RetryScheduled { run_id, .. }
            | AgentEventPayload::RetryStart { run_id, .. }
            | AgentEventPayload::RetryEnd { run_id, .. }
            | AgentEventPayload::ToolExecutionStart { run_id, .. }
            | AgentEventPayload::ToolExecutionUpdate { run_id, .. }
            | AgentEventPayload::ToolExecutionEnd { run_id, .. }
            | AgentEventPayload::RunEnd { run_id, .. } => {
                (Some(run_id.clone()), None, None)
            }
            AgentEventPayload::CompactionStart { run_id, .. }
            | AgentEventPayload::CompactionEnd { run_id, .. } => {
                // A nested compaction has its own operation id, but recovery
                // groups must remain correlated with the active Agent Run.
                let recovery_run_id = active_operation.as_ref().map_or_else(
                    || run_id.clone(),
                    |(run_id, _kind)| run_id.clone(),
                );
                (Some(recovery_run_id), None, None)
            }
            _ => (active_operation.map(|(run_id, _kind)| run_id), None, None),
        };
        let baseline = if operation_phase == Some(OperationPhase::Start) {
            registry
                .kernel
                .session_replay(&self.session_id)
                .map_err(|error| {
                    tracing::error!(
                        "failed to capture ACP projection baseline for Session {}: {}",
                        self.session_id,
                        error
                    );
                    SinkError::Consumer(error.to_string())
                })?
        } else {
            Vec::new()
        };
        // Reuse one metadata projection for the group and its individual updates.
        let mapper = AcpEventMapper::new(&event).map_err(|error| {
            tracing::error!(
                "failed to map ACP metadata for Session {}: {}",
                self.session_id,
                error
            );
            SinkError::Consumer(error.to_string())
        })?;
        let sequence = event.metadata.sequence;
        // shortcut: the outbound queue still holds every unsent snapshot; upgrade
        // by keeping only the newest unsent snapshot per terminal in the watcher.
        let snapshot_of = match &event.payload {
            AgentEventPayload::QueueChanged { .. } => Some("queue".to_string()),
            AgentEventPayload::UserBashOutput { message_id, .. } => {
                Some(format!("terminal:{message_id}"))
            }
            AgentEventPayload::ExecOutput { tool_call_id, .. } => {
                Some(format!("terminal:{tool_call_id}"))
            }
            _ => None,
        };
        let elicitation = match &event.payload {
            AgentEventPayload::McpElicitationRequested { request } => {
                Some(ElicitationChange::Requested(Box::new(request.clone())))
            }
            AgentEventPayload::McpElicitationResolved {
                request_id, ..
            } => Some(ElicitationChange::Resolved {
                request_id: request_id.clone(),
            }),
            _ => None,
        };
        let approval = match &event.payload {
            AgentEventPayload::PlanApprovalRequested { request } => {
                Some(ApprovalChange::Requested(Arc::new(
                    PendingApproval::Plan(request.clone()),
                )))
            }
            AgentEventPayload::FileApprovalRequested { request } => {
                Some(ApprovalChange::Requested(Arc::new(
                    PendingApproval::File(request.clone()),
                )))
            }
            AgentEventPayload::PlanApprovalResolved { request_id, .. }
            | AgentEventPayload::FileApprovalResolved { request_id, .. } => {
                Some(ApprovalChange::Resolved {
                    request_id: request_id.clone(),
                })
            }
            _ => None,
        };
        let metadata = mapper.metadata();
        let mut updates = mapper.updates().map_err(|error| {
            tracing::error!(
                "failed to map ACP updates for Session {} at sequence {}: {}",
                self.session_id,
                sequence,
                error
            );
            SinkError::Consumer(error.to_string())
        })?;
        projection
            .identify_todo_calls(&event.payload, &mut updates)
            .map_err(|error| SinkError::Consumer(error.to_string()))?;
        // Release native event payloads before publishing or waiting for downstream capacity.
        drop(mapper);
        drop(event);
        let builder = EventGroup::builder()
            .sequence(sequence)
            .metadata(metadata)
            .updates(updates)
            .elicitation(elicitation)
            .approval(approval)
            .snapshot_of(snapshot_of);
        let group = match (run_id, operation_phase, operation_kind) {
            (Some(run_id), Some(operation_phase), Some(operation_kind)) => {
                builder
                    .run_id(run_id)
                    .operation_phase(operation_phase)
                    .operation_kind(operation_kind)
                    .build()
            }
            (Some(run_id), None, _) => builder.run_id(run_id).build(),
            (None, Some(_), _) => {
                tracing::error!(
                    "rejected ACP Operation boundary without Run id for Session {} at sequence {}",
                    self.session_id,
                    sequence
                );
                return Err(SinkError::Consumer(
                    "ACP Operation boundary has no Run id".to_string(),
                ));
            }
            (None, None, _) => builder.build(),
            (Some(_), Some(_), None) => {
                tracing::error!(
                    "rejected ACP Operation boundary without kind for Session {} at sequence {}",
                    self.session_id,
                    sequence
                );
                return Err(SinkError::Consumer(
                    "ACP Operation boundary has no Operation kind".to_string(),
                ));
            }
        };
        let group = Arc::new(group);
        projection
            .append_group(Arc::clone(&group), baseline)
            .map_err(|error| {
                tracing::error!(
                    "failed to append ACP projection for Session {} at sequence {}: {}",
                    self.session_id,
                    sequence,
                    error
                );
                SinkError::Consumer(error.to_string())
            })?;
        if group.run_id.is_some()
            && let Some(operation_phase) = group.operation_phase
        {
            tracing::info!(
                "recorded ACP Operation {:?} for Session {}, sequence {}",
                operation_phase,
                self.session_id,
                sequence
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use agent_client_protocol::v2::schema as wire;
    use extension::StaticExtensionFactory;
    use futures::stream;
    use kernel::{
        Kernel, KernelFactory, Model, ModelError, ModelFactory, ModelStream,
        NanoidIdGenerator,
    };
    use prompt::FilesystemPromptFactory;
    use protocol::{
        AgentEvent, AgentEventPayload, AgentOutcome, CompactionOutcome,
        CompactionReason, EventMetadata, MessageId, ModelFinal, ModelProfile,
        ModelRequest, ModelStreamEvent, RunId, Sequence, SessionId, StopReason,
        TimestampMs, TurnId,
    };
    use store::{JsonlStoreFactory, SessionCreateOptions, SystemClock};
    use tokio_util::sync::CancellationToken;
    use tools::BuiltinToolFactory;

    use super::{
        DurableResumeSelection, EventGroup, ForegroundState, ProjectionError,
        ProjectionRegistry, SessionProjection,
    };
    use crate::recovery::{OperationPhase, RecoveryMode, SessionCursor};

    /// Deterministic local model used only to construct a real Kernel boundary.
    struct ProjectionModel {
        profile: ModelProfile,
    }

    #[async_trait::async_trait]
    impl Model for ProjectionModel {
        /// Returns the local projection-test model profile.
        fn profile(&self) -> &ModelProfile {
            &self.profile
        }

        /// Confirms that the local model has no external readiness dependency.
        async fn preflight(&self) -> Result<(), ModelError> {
            Ok(())
        }

        /// Returns one successful empty model turn.
        async fn stream(
            &self,
            _request: ModelRequest,
            _cancellation: CancellationToken,
        ) -> Result<ModelStream, ModelError> {
            Ok(Box::pin(stream::iter([Ok(ModelStreamEvent::Finished(
                ModelFinal::builder()
                    .stop_reason(StopReason::EndTurn)
                    .raw_stop_reason(None)
                    .usage(protocol::ModelUsage::from(
                        protocol::Usage::new()
                            .input_tokens(0)
                            .output_tokens(0)
                            .cached_input_tokens(0)
                            .cache_creation_input_tokens(0)
                            .total_tokens(0),
                    ))
                    .build(),
            ))])))
        }
    }

    /// Returns the same in-memory model for each Kernel Session runtime.
    struct ProjectionModelFactory(Arc<ProjectionModel>);

    impl ModelFactory for ProjectionModelFactory {
        /// Clones the shared local model.
        fn create(&self) -> Result<Arc<dyn Model>, ModelError> {
            Ok(Arc::clone(&self.0) as Arc<dyn Model>)
        }
    }

    /// Builds a production Kernel around local deterministic dependencies.
    fn projection_kernel(root: &Path) -> Arc<Kernel> {
        let clock: Arc<dyn store::Clock> = Arc::new(SystemClock);
        let model = Arc::new(ProjectionModel {
            profile: ModelProfile::builder()
                .provider_id("fixture".to_string())
                .model_id("projection".to_string())
                .display_name("Projection fixture".to_string())
                .context_tokens(128_000)
                .max_output_tokens(1_024)
                .build(),
        });
        Arc::new(
            KernelFactory::builder()
                .model_factory(Arc::new(ProjectionModelFactory(model)))
                .tool_factory(Arc::new(BuiltinToolFactory::new()))
                .store_factory(Arc::new(JsonlStoreFactory::new(
                    root,
                    Arc::clone(&clock),
                )))
                .prompt_factory(Arc::new(FilesystemPromptFactory::new(
                    root.join("config"),
                    protocol::PromptPolicy::default(),
                )))
                .extension_factory(Arc::new(StaticExtensionFactory::default()))
                .clock(clock)
                .id_generator(Arc::new(NanoidIdGenerator))
                .build()
                .build()
                .expect("projection Kernel"),
        )
    }

    /// Builds one empty projected group for journal boundary tests.
    fn group(
        run_id: &str,
        sequence: u64,
        operation_phase: Option<OperationPhase>,
    ) -> Arc<EventGroup> {
        let builder = EventGroup::builder()
            .run_id(RunId::try_from(run_id).expect("Run id"))
            .sequence(Sequence::try_from(sequence).expect("sequence"))
            .metadata(wire::Meta::default())
            .updates(Vec::new());
        match operation_phase {
            Some(operation_phase) => {
                Arc::new(builder.operation_phase(operation_phase).build())
            }
            None => Arc::new(builder.build()),
        }
    }

    /// Builds one group that reports `state` for the running announcement tests.
    fn state_group(sequence: u64, state: wire::StateUpdate) -> Arc<EventGroup> {
        Arc::new(
            EventGroup::builder()
                .sequence(Sequence::try_from(sequence).expect("sequence"))
                .metadata(wire::Meta::default())
                .updates(vec![wire::SessionUpdate::StateUpdate(state)])
                .build(),
        )
    }

    /// Every connection learns when any Session starts or stops running, once
    /// per change, and a new watcher starts from each Session's current state.
    #[tokio::test]
    async fn announces_running_changes_of_every_session() {
        let root = tempfile::tempdir().expect("store root");
        let registry = ProjectionRegistry::new(projection_kernel(root.path()));
        let child = SessionId::try_from("child").expect("Session id");
        let (mut changes, current) =
            registry.watch_runtime().expect("first watcher");
        assert!(current.is_empty());

        let projection = registry.projection(&child).expect("projection");
        let running =
            || wire::StateUpdate::Running(wire::RunningStateUpdate::new());
        projection
            .append_group(state_group(1, running()), Vec::new())
            .expect("start");
        // A second running report and an approval wait do not change whether it runs.
        projection
            .append_group(state_group(2, running()), Vec::new())
            .expect("still running");
        projection
            .append_group(
                state_group(
                    3,
                    wire::StateUpdate::RequiresAction(
                        wire::RequiresActionStateUpdate::new(),
                    ),
                ),
                Vec::new(),
            )
            .expect("approval");
        let started = changes.recv().await.expect("start announced");
        assert_eq!(
            (started.session_id.clone(), started.running),
            (child.clone(), true)
        );

        let (_late, current) = registry.watch_runtime().expect("late watcher");
        assert_eq!(
            current
                .iter()
                .map(|snapshot| (snapshot.session_id.clone(), snapshot.running))
                .collect::<Vec<_>>(),
            vec![(child.clone(), true)]
        );

        projection
            .append_group(
                state_group(
                    4,
                    wire::StateUpdate::Idle(wire::IdleStateUpdate::new()),
                ),
                Vec::new(),
            )
            .expect("settle");
        let settled = changes.recv().await.expect("stop announced");
        assert_eq!((settled.session_id, settled.running), (child, false));
        assert_eq!(
            changes.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty),
            "one announcement per change"
        );
    }

    /// A Session whose projection is dropped while it runs reads as stopped,
    /// since no Idle group can follow on the dropped projection.
    #[test]
    fn removing_a_running_projection_announces_it_stopped() {
        let root = tempfile::tempdir().expect("store root");
        let registry = ProjectionRegistry::new(projection_kernel(root.path()));
        let session = SessionId::try_from("closed").expect("Session id");
        let (mut changes, _current) =
            registry.watch_runtime().expect("watcher");
        registry
            .projection(&session)
            .expect("projection")
            .append_group(
                state_group(
                    1,
                    wire::StateUpdate::Running(wire::RunningStateUpdate::new()),
                ),
                Vec::new(),
            )
            .expect("start");
        assert!(changes.try_recv().expect("start announced").running);

        registry.remove(&session).expect("remove");
        let stopped = changes.try_recv().expect("stop announced");
        assert_eq!(
            (stopped.session_id, stopped.running),
            (session.clone(), false)
        );
        // An idle projection is dropped quietly.
        registry.projection(&session).expect("fresh projection");
        registry.remove(&session).expect("remove idle");
        assert_eq!(
            changes.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        );
    }

    /// One projected Kernel event is broadcast identically to every watcher.
    #[tokio::test]
    async fn broadcasts_one_group_to_multiple_watchers() {
        let projection = SessionProjection::new(8);
        let mut first = projection.subscribe_live().expect("first").receiver;
        let mut second = projection.subscribe_live().expect("second").receiver;
        let group = Arc::new(
            EventGroup::builder()
                .run_id(RunId::try_from("run-1").expect("Run id"))
                .sequence(Sequence::try_from(1_u64).expect("sequence"))
                .metadata(wire::Meta::default())
                .updates(vec![wire::SessionUpdate::StateUpdate(
                    wire::StateUpdate::Running(wire::RunningStateUpdate::new()),
                )])
                .operation_phase(OperationPhase::Start)
                .build(),
        );

        projection
            .append_group(Arc::clone(&group), Vec::new())
            .expect("append projected group");

        let first_group = first.recv().await.expect("first watcher group");
        let second_group = second.recv().await.expect("second watcher group");
        assert!(Arc::ptr_eq(&group, &first_group));
        assert!(Arc::ptr_eq(&group, &second_group));
    }

    /// Publishing without a watcher keeps the journal available for later recovery.
    #[test]
    fn appends_group_without_live_watchers() {
        let projection = SessionProjection::new(8);
        let group = Arc::new(
            EventGroup::builder()
                .run_id(RunId::try_from("run-1").expect("Run id"))
                .sequence(Sequence::try_from(1_u64).expect("sequence"))
                .metadata(wire::Meta::default())
                .updates(Vec::new())
                .operation_phase(OperationPhase::Start)
                .build(),
        );

        let run_id = RunId::try_from("run-1").expect("Run id");
        projection
            .append_group(group, Vec::new())
            .expect("append without watchers");

        let backlog = projection
            .snapshot_from(
                &run_id,
                Sequence::try_from(1_u64).expect("sequence"),
            )
            .expect("retained journal");
        assert_eq!(backlog.len(), 1);
    }

    /// A completed journal remains recoverable until the next Operation starts.
    #[test]
    fn retains_completed_journal_until_next_operation() {
        let projection = SessionProjection::new(8);
        let first_run = RunId::try_from("run-1").expect("first Run id");
        projection
            .append_group(
                group("run-1", 10, Some(OperationPhase::Start)),
                Vec::new(),
            )
            .expect("append first start");
        projection
            .append_group(
                group("run-1", 11, Some(OperationPhase::End)),
                Vec::new(),
            )
            .expect("append first end");

        let completed = projection
            .snapshot_from(
                &first_run,
                Sequence::try_from(11_u64).expect("completed sequence"),
            )
            .expect("completed journal");
        assert_eq!(completed.len(), 1);
        assert_eq!(
            completed
                .first()
                .expect("completed terminal group")
                .operation_phase,
            Some(OperationPhase::End)
        );

        projection
            .append_group(
                group("run-2", 12, Some(OperationPhase::Start)),
                Vec::new(),
            )
            .expect("append replacement start");
        let error = projection
            .snapshot_from(
                &first_run,
                Sequence::try_from(11_u64).expect("stale sequence"),
            )
            .expect_err("replacement must invalidate old Run cursor");
        assert_eq!(
            error,
            ProjectionError::CursorUnavailable,
            "replacement must reject the stale journal"
        );
    }

    /// Discarding the journal sends the next load to the durable Store replay
    /// while live subscribers keep receiving groups.
    #[test]
    fn discarded_journal_falls_back_to_durable_replay() {
        let projection = SessionProjection::new(8);
        let mut live = projection.subscribe_live().expect("live feed");
        projection
            .append_group(
                group("run-1", 10, Some(OperationPhase::Start)),
                Vec::new(),
            )
            .expect("append start");
        projection
            .append_group(
                group("run-1", 11, Some(OperationPhase::End)),
                Vec::new(),
            )
            .expect("append end");
        assert!(projection.has_journal().expect("journal state"));

        projection.discard_journal().expect("discard journal");

        assert!(!projection.has_journal().expect("journal state"));
        projection
            .append_group(group("run-2", 12, None), Vec::new())
            .expect("append after discard");
        let received =
            std::iter::from_fn(|| live.receiver.try_recv().ok()).count();
        assert_eq!(received, 3, "live subscribers keep every group");
    }

    /// A running journal started after the navigation already has a fresh
    /// baseline, so discarding leaves it in place.
    #[test]
    fn running_journal_survives_discard() {
        let projection = SessionProjection::new(8);
        projection
            .append_group(
                group("run-1", 10, Some(OperationPhase::Start)),
                Vec::new(),
            )
            .expect("append start");

        projection.discard_journal().expect("discard journal");

        assert!(projection.has_journal().expect("journal state"));
    }

    /// Cursor validation rejects gaps while accepting exactly tail plus one.
    #[test]
    fn validates_incremental_cursor_range() {
        let projection = SessionProjection::new(8);
        let run_id = RunId::try_from("run-1").expect("Run id");
        projection
            .append_group(
                group("run-1", 10, Some(OperationPhase::Start)),
                Vec::new(),
            )
            .expect("append start");
        projection
            .append_group(group("run-1", 11, None), Vec::new())
            .expect("append update");

        let early_error = projection
            .snapshot_from(
                &run_id,
                Sequence::try_from(9_u64).expect("early sequence"),
            )
            .expect_err("cursor before journal head must fail");
        assert_eq!(
            early_error,
            ProjectionError::CursorUnavailable,
            "cursor before the journal head must be unavailable"
        );
        assert!(
            projection
                .snapshot_from(
                    &run_id,
                    Sequence::try_from(12_u64).expect("tail sequence"),
                )
                .expect("tail plus one cursor")
                .is_empty()
        );
        let late_error = projection
            .snapshot_from(
                &run_id,
                Sequence::try_from(13_u64).expect("late sequence"),
            )
            .expect_err("cursor after tail plus one must fail");
        assert_eq!(
            late_error,
            ProjectionError::CursorUnavailable,
            "cursor after tail plus one must be unavailable"
        );
    }

    /// Subscription snapshots backlog before continuing with later live groups.
    #[tokio::test]
    async fn subscribes_across_backlog_and_live_boundary() {
        let projection = SessionProjection::new(8);
        let run_id = RunId::try_from("run-1").expect("Run id");
        projection
            .append_group(
                group("run-1", 10, Some(OperationPhase::Start)),
                Vec::new(),
            )
            .expect("append start");
        projection
            .append_group(group("run-1", 11, None), Vec::new())
            .expect("append backlog update");

        let mut subscription = projection
            .subscribe_from_cursor(
                &run_id,
                Sequence::try_from(11_u64).expect("cursor sequence"),
            )
            .expect("subscribe from cursor");
        projection
            .append_group(group("run-1", 12, None), Vec::new())
            .expect("append live update");

        assert_eq!(subscription.backlog.len(), 1);
        assert_eq!(subscription.tail_sequence.get(), 11);
        let live = subscription.receiver.recv().await.expect("live group");
        assert_eq!(live.sequence.get(), 12);
    }

    /// Full projection recovery returns the whole retained Operation journal.
    #[test]
    fn subscribes_from_operation_start() {
        let projection = SessionProjection::new(8);
        projection
            .append_group(
                group("run-1", 10, Some(OperationPhase::Start)),
                Vec::new(),
            )
            .expect("append start");
        projection
            .append_group(
                group("run-1", 11, Some(OperationPhase::End)),
                Vec::new(),
            )
            .expect("append end");

        let subscription = projection
            .subscribe_from_start()
            .expect("subscribe from Operation start");

        assert_eq!(subscription.backlog.len(), 2);
        assert_eq!(subscription.next_sequence.get(), 10);
        assert_eq!(subscription.tail_sequence.get(), 11);
        assert!(!subscription.running);
    }

    /// The shared sink maps a Kernel event once into the Session projection stream.
    #[tokio::test]
    async fn projection_sink_maps_and_journals_kernel_event() {
        let state = tempfile::tempdir().expect("store root");
        let workspace = tempfile::tempdir().expect("workspace root");
        let kernel = projection_kernel(state.path());
        let session_id =
            SessionId::try_from("session-projection").expect("Session id");
        kernel
            .create_session(
                SessionCreateOptions::builder()
                    .session_id(session_id.clone())
                    .cwd(workspace.path().to_path_buf())
                    .build(),
            )
            .await
            .expect("create Session");
        let registry = Arc::new(ProjectionRegistry::new(kernel));
        let mut receiver = registry
            .subscribe_live(&session_id)
            .expect("subscribe live projection");
        let sink = registry.sink(session_id.clone());

        sink.emit(AgentEvent {
            metadata: EventMetadata {
                turn_id: TurnId::try_from("turn-1").expect("Turn id"),
                timestamp_ms: TimestampMs::from(1_u64),
                sequence: Sequence::try_from(1_u64).expect("sequence"),
            },
            payload: AgentEventPayload::RunStart {
                run_id: RunId::try_from("run-1").expect("Run id"),
            },
        })
        .await
        .expect("emit projected event");

        let group = receiver.receiver.recv().await.expect("projected group");
        assert_eq!(group.run_id.as_ref().map(RunId::as_str), Some("run-1"));
        assert_eq!(group.operation_phase, Some(OperationPhase::Start));
        assert!(!group.updates.is_empty());
    }

    /// A Kernel branch-navigation event drops the completed journal, so the
    /// next load replays the moved branch from the Store.
    #[tokio::test]
    async fn branch_navigation_discards_completed_journal() {
        let state = tempfile::tempdir().expect("store root");
        let workspace = tempfile::tempdir().expect("workspace root");
        let kernel = projection_kernel(state.path());
        let session_id =
            SessionId::try_from("session-navigated").expect("Session id");
        kernel
            .create_session(
                SessionCreateOptions::builder()
                    .session_id(session_id.clone())
                    .cwd(workspace.path().to_path_buf())
                    .build(),
            )
            .await
            .expect("create Session");
        let registry = Arc::new(ProjectionRegistry::new(kernel));
        let sink = registry.sink(session_id.clone());
        let event = |sequence: u64, payload: AgentEventPayload| AgentEvent {
            metadata: EventMetadata {
                turn_id: TurnId::try_from("turn-1").expect("Turn id"),
                timestamp_ms: TimestampMs::from(sequence),
                sequence: Sequence::try_from(sequence).expect("sequence"),
            },
            payload,
        };
        let run_id = RunId::try_from("run-1").expect("Run id");
        sink.emit(event(
            1,
            AgentEventPayload::RunStart {
                run_id: run_id.clone(),
            },
        ))
        .await
        .expect("emit start");
        sink.emit(event(
            2,
            AgentEventPayload::AgentSettled {
                run_id,
                outcome: AgentOutcome::Succeeded,
                usage: protocol::ModelUsage::default(),
            },
        ))
        .await
        .expect("emit settled");
        assert!(registry.has_journal(&session_id).expect("journal state"));

        sink.emit(event(
            3,
            AgentEventPayload::BranchNavigated {
                old_leaf_id: None,
                new_leaf_id: None,
            },
        ))
        .await
        .expect("emit navigation");

        assert!(!registry.has_journal(&session_id).expect("journal state"));
    }

    /// Kernel-initiated runs use the same live projection and recovery journal as ACP prompts.
    #[tokio::test]
    async fn kernel_initiated_runs_are_projected() {
        let state = tempfile::tempdir().expect("state");
        let workspace = tempfile::tempdir().expect("workspace");
        let kernel = projection_kernel(state.path());
        let session = SessionId::try_from("internal-submit").expect("id");
        kernel
            .create_session(
                SessionCreateOptions::builder()
                    .session_id(session.clone())
                    .cwd(workspace.path().into())
                    .build(),
            )
            .await
            .expect("session");
        let registry = Arc::new(ProjectionRegistry::new(Arc::clone(&kernel)));
        kernel
            .install_event_sinks(Arc::new(super::ProjectionSinks(
                Arc::downgrade(&registry),
            )))
            .expect("install");
        let mut receiver = registry.subscribe_live(&session).expect("live");
        let placement = kernel
            .deliver_mail(
                kernel::MailDelivery::builder()
                    .recipient(session.clone())
                    .mail(
                        protocol::AgentMail::builder()
                            .author(
                                protocol::AgentPath::try_from("/root/peer")
                                    .expect("author"),
                            )
                            .recipient(protocol::AgentPath::root())
                            .kind(protocol::MailKind::NewTask)
                            .payload("internal input".into())
                            .build(),
                    )
                    .build(),
            )
            .await
            .expect("deliver");
        assert_eq!(placement, kernel::MailPlacement::Woken);
        // The woken Run starts and settles in the background.
        let group =
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if let Ok(group) = receiver.receiver.try_recv() {
                        break group;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10))
                        .await;
                }
            })
            .await
            .expect("RunStart");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while kernel
                .session_runtime(&session)
                .await
                .expect("runtime")
                .running
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("woken Run settled");
        assert_eq!(group.operation_phase, Some(OperationPhase::Start));
        assert!(
            registry
                .subscribe_from_start(&session)
                .expect("retained journal")
                .backlog
                .len()
                > 1
        );
    }

    /// Installing event routing must not retain a registry through a Kernel reference cycle.
    #[test]
    fn event_sink_installation_does_not_retain_projection_registry() {
        let state = tempfile::tempdir().expect("state");
        let kernel = projection_kernel(state.path());
        let registry = Arc::new(ProjectionRegistry::new(Arc::clone(&kernel)));
        let weak = Arc::downgrade(&registry);
        kernel
            .install_event_sinks(Arc::new(super::ProjectionSinks(
                Arc::downgrade(&registry),
            )))
            .expect("install");
        drop(registry);
        assert!(weak.upgrade().is_none());
    }

    /// Emits a running shell with `snapshots` output updates into a fresh projection.
    async fn shell_projection(
        state: &std::path::Path,
        workspace: &std::path::Path,
        snapshots: u64,
    ) -> (Arc<ProjectionRegistry>, SessionId, RunId) {
        let kernel = projection_kernel(state);
        let session_id =
            SessionId::try_from("session-shell").expect("Session id");
        kernel
            .create_session(
                SessionCreateOptions::builder()
                    .session_id(session_id.clone())
                    .cwd(workspace.to_path_buf())
                    .build(),
            )
            .await
            .expect("create Session");
        let registry = Arc::new(ProjectionRegistry::new(kernel));
        let sink = registry.sink(session_id.clone());
        let run_id = RunId::try_from("run-shell").expect("Run id");
        let message_id = MessageId::try_from("message-shell").expect("id");
        let started = AgentEventPayload::UserBashStarted {
            run_id: run_id.clone(),
            message_id: message_id.clone(),
            command: "yes".to_string(),
            cwd: workspace.to_path_buf(),
            exclude_from_context: false,
        };
        let outputs =
            (1..=snapshots).map(|index| AgentEventPayload::UserBashOutput {
                run_id: run_id.clone(),
                message_id: message_id.clone(),
                output: format!("line {index}"),
            });
        for (index, payload) in
            std::iter::once(started).chain(outputs).enumerate()
        {
            sink.emit(AgentEvent {
                metadata: EventMetadata {
                    turn_id: TurnId::try_from("turn-shell").expect("Turn id"),
                    timestamp_ms: TimestampMs::from(index as u64 + 1),
                    sequence: Sequence::try_from(index as u64 + 1)
                        .expect("sequence"),
                },
                payload,
            })
            .await
            .expect("emit shell event");
        }
        (registry, session_id, run_id)
    }

    /// A long-running shell keeps one retained snapshot per terminal.
    #[tokio::test]
    async fn journal_keeps_only_latest_terminal_snapshot() {
        let state = tempfile::tempdir().expect("store root");
        let workspace = tempfile::tempdir().expect("workspace root");
        let (registry, session_id, _run_id) =
            shell_projection(state.path(), workspace.path(), 1_000).await;
        let subscription = registry
            .subscribe_from_start(&session_id)
            .expect("running shell projection");
        let sequences = subscription
            .backlog
            .iter()
            .map(|group| group.sequence.get())
            .collect::<Vec<_>>();
        // The start and the newest snapshot, still in sequence order.
        assert_eq!(sequences, vec![1, 1_001]);
        assert_eq!(
            subscription.backlog[1].snapshot_of.as_deref(),
            Some("terminal:message-shell")
        );
    }

    /// Queue snapshots release old image payloads while live delivery and skipped cursors stay valid.
    #[tokio::test]
    async fn queue_snapshots_keep_latest_without_losing_terminal_or_cursor() {
        let state = tempfile::tempdir().expect("state");
        let workspace = tempfile::tempdir().expect("workspace");
        let (registry, session_id, run_id) =
            shell_projection(state.path(), workspace.path(), 0).await;
        let projection = registry.projection(&session_id).expect("projection");
        let mut live = projection.subscribe_live().expect("live").receiver;
        let sink = registry.sink(session_id.clone());
        let item = protocol::QueuedMessage::builder()
            .queue_id(
                protocol::QueueId::try_from("queue-image").expect("queue id"),
            )
            .kind(protocol::QueueKind::FollowUp)
            .message(protocol::AgentMessage {
                identity: protocol::MessageIdentity {
                    message_id: MessageId::try_from("image-message")
                        .expect("message"),
                    turn_id: TurnId::try_from("image-turn").expect("turn"),
                },
                timing: protocol::MessageTiming::try_from((
                    TimestampMs::from(1),
                    TimestampMs::from(1),
                    TimestampMs::from(1),
                ))
                .expect("timing"),
                content: protocol::MessageContent::User {
                    blocks: vec![protocol::ContentBlock::Image {
                        data: "A".repeat(128 * 1024),
                        mime_type: "image/png".into(),
                    }],
                },
            })
            .build();
        for sequence in 2..=5 {
            let payload = if sequence == 3 {
                AgentEventPayload::UserBashOutput {
                    run_id: run_id.clone(),
                    message_id: MessageId::try_from("queue")
                        .expect("terminal id"),
                    output: "keep terminal".into(),
                }
            } else {
                AgentEventPayload::QueueChanged {
                    pending: protocol::PendingMessages::builder()
                        .steering(Vec::new())
                        .follow_up(if sequence == 5 {
                            Vec::new()
                        } else {
                            vec![item.clone()]
                        })
                        .build(),
                }
            };
            sink.emit(AgentEvent {
                metadata: EventMetadata {
                    turn_id: TurnId::try_from("queue-turn").expect("turn"),
                    timestamp_ms: TimestampMs::from(sequence),
                    sequence: Sequence::try_from(sequence).expect("sequence"),
                },
                payload,
            })
            .await
            .expect("emit");
            assert_eq!(
                live.recv().await.expect("live event").sequence.get(),
                sequence
            );
        }
        let full = registry
            .subscribe_from_start(&session_id)
            .expect("full replay");
        assert_eq!(
            full.backlog
                .iter()
                .map(|group| group.sequence.get())
                .collect::<Vec<_>>(),
            [1, 3, 5]
        );
        let notifications = full
            .backlog
            .last()
            .expect("latest queue")
            .notifications(&session_id, "clawcode", Default::default())
            .expect("notifications");
        let json = serde_json::to_value(notifications).expect("serialize");
        assert_eq!(
            json[0]["update"]["payload"]["pending"]["followUp"],
            serde_json::json!([])
        );
        for (cursor, expected) in [(2, vec![3, 5]), (4, vec![5]), (6, vec![])] {
            let feed = projection
                .subscribe_from_cursor(
                    &run_id,
                    Sequence::try_from(cursor).expect("cursor"),
                )
                .expect("resume across replaced snapshots");
            assert_eq!(
                feed.backlog
                    .iter()
                    .map(|group| group.sequence.get())
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }

    /// A cursor that points at a replaced snapshot resumes from the latest one.
    #[tokio::test]
    async fn cursor_into_replaced_snapshot_replays_latest() {
        let state = tempfile::tempdir().expect("store root");
        let workspace = tempfile::tempdir().expect("workspace root");
        let (registry, session_id, run_id) =
            shell_projection(state.path(), workspace.path(), 5).await;
        let groups = registry
            .projection(&session_id)
            .expect("projection")
            .snapshot_from(&run_id, Sequence::try_from(3).expect("sequence"))
            .expect("cursor still available");
        assert_eq!(
            groups
                .iter()
                .map(|group| group.sequence.get())
                .collect::<Vec<_>>(),
            vec![6]
        );
    }

    /// Nested compaction events stay inside the active Agent Run recovery journal.
    #[tokio::test]
    async fn nested_compaction_uses_active_agent_run_id() {
        let state = tempfile::tempdir().expect("store root");
        let workspace = tempfile::tempdir().expect("workspace root");
        let kernel = projection_kernel(state.path());
        let session_id =
            SessionId::try_from("session-compaction").expect("Session id");
        kernel
            .create_session(
                SessionCreateOptions::builder()
                    .session_id(session_id.clone())
                    .cwd(workspace.path().to_path_buf())
                    .build(),
            )
            .await
            .expect("create Session");
        let registry = Arc::new(ProjectionRegistry::new(kernel));
        let sink = registry.sink(session_id.clone());
        let agent_run = RunId::try_from("run-agent").expect("Agent Run id");
        let compaction_run =
            RunId::try_from("run-compaction").expect("compaction Run id");
        let payloads = [
            AgentEventPayload::RunStart {
                run_id: agent_run.clone(),
            },
            AgentEventPayload::CompactionStart {
                run_id: compaction_run.clone(),
                reason: CompactionReason::Manual,
            },
            AgentEventPayload::CompactionEnd {
                run_id: compaction_run,
                reason: CompactionReason::Manual,
                outcome: CompactionOutcome::Cancelled,
            },
            AgentEventPayload::AgentSettled {
                run_id: agent_run.clone(),
                outcome: AgentOutcome::Succeeded,
                usage: protocol::ModelUsage::default(),
            },
        ];
        for (index, payload) in payloads.into_iter().enumerate() {
            sink.emit(AgentEvent {
                metadata: EventMetadata {
                    turn_id: TurnId::try_from("turn-compaction")
                        .expect("Turn id"),
                    timestamp_ms: TimestampMs::from(index as u64 + 1),
                    sequence: Sequence::try_from(index as u64 + 1)
                        .expect("sequence"),
                },
                payload,
            })
            .await
            .expect("emit projected event");
        }

        let subscription = registry
            .subscribe_from_start(&session_id)
            .expect("retained Agent Run projection");

        assert_eq!(subscription.backlog.len(), 4);
        assert!(
            subscription
                .backlog
                .iter()
                .all(|group| { group.run_id.as_ref() == Some(&agent_run) })
        );
        assert_eq!(
            subscription
                .backlog
                .iter()
                .map(|group| group.operation_phase)
                .collect::<Vec<_>>(),
            vec![
                Some(OperationPhase::Start),
                None,
                None,
                Some(OperationPhase::End),
            ]
        );
        assert!(!subscription.running);
    }

    /// A resume snapshot taken while an elicitation blocks the Run reports requires_action.
    #[tokio::test]
    async fn pending_action_is_the_resume_snapshot_state() {
        let state = tempfile::tempdir().expect("store root");
        let workspace = tempfile::tempdir().expect("workspace root");
        let kernel = projection_kernel(state.path());
        let session_id =
            SessionId::try_from("session-action").expect("Session id");
        kernel
            .create_session(
                SessionCreateOptions::builder()
                    .session_id(session_id.clone())
                    .cwd(workspace.path().to_path_buf())
                    .build(),
            )
            .await
            .expect("create Session");
        let registry = Arc::new(ProjectionRegistry::new(kernel));
        let sink = registry.sink(session_id.clone());
        let run_id = RunId::try_from("run-action").expect("Run id");
        for (sequence, payload) in [
            (1_u64, AgentEventPayload::RunStart { run_id }),
            (
                2,
                AgentEventPayload::ActionRequired {
                    request_id: "elicit-1".to_string(),
                },
            ),
        ] {
            sink.emit(AgentEvent {
                metadata: EventMetadata {
                    turn_id: TurnId::try_from("turn-action").expect("Turn id"),
                    timestamp_ms: TimestampMs::from(sequence),
                    sequence: Sequence::try_from(sequence).expect("sequence"),
                },
                payload,
            })
            .await
            .expect("emit projected event");
        }

        let subscription = registry
            .subscribe_from_start(&session_id)
            .expect("running journal");
        assert_eq!(subscription.state, ForegroundState::RequiresAction);
    }

    /// A running shell retains its accepted message before the final transcript write.
    #[tokio::test]
    async fn user_bash_journal_retains_started_message_until_finished() {
        let state = tempfile::tempdir().expect("store root");
        let workspace = tempfile::tempdir().expect("workspace root");
        let kernel = projection_kernel(state.path());
        let session_id =
            SessionId::try_from("session-user-bash").expect("Session id");
        kernel
            .create_session(
                SessionCreateOptions::builder()
                    .session_id(session_id.clone())
                    .cwd(workspace.path().to_path_buf())
                    .build(),
            )
            .await
            .expect("create Session");
        let registry = Arc::new(ProjectionRegistry::new(kernel));
        let sink = registry.sink(session_id.clone());
        let run_id = RunId::try_from("run-user-bash").expect("Run id");
        let message_id = MessageId::try_from("message-user-bash").expect("id");
        let emit = async |sequence: u64, payload: AgentEventPayload| {
            sink.emit(AgentEvent {
                metadata: EventMetadata {
                    turn_id: TurnId::try_from("turn-user-bash")
                        .expect("Turn id"),
                    timestamp_ms: TimestampMs::from(sequence),
                    sequence: Sequence::try_from(sequence).expect("sequence"),
                },
                payload,
            })
            .await
            .expect("emit projected event");
        };

        emit(
            1,
            AgentEventPayload::UserBashStarted {
                run_id: run_id.clone(),
                message_id: message_id.clone(),
                command: "sleep 1".to_string(),
                cwd: workspace.path().to_path_buf(),
                exclude_from_context: false,
            },
        )
        .await;
        let running = registry
            .subscribe_from_start(&session_id)
            .expect("running shell journal");
        assert!(running.running);
        assert_eq!(running.backlog.len(), 1);
        assert_eq!(running.backlog[0].run_id.as_ref(), Some(&run_id));
        assert!(running.backlog[0].updates.iter().any(|update| matches!(
            update,
            wire::SessionUpdate::UserMessage(message)
                if message.message_id.to_string() == message_id.as_str()
        )));

        emit(
            2,
            AgentEventPayload::UserBashFinished {
                run_id: run_id.clone(),
                message_id,
                outcome: AgentOutcome::Succeeded,
                result_emitted: true,
            },
        )
        .await;
        let finished = registry
            .subscribe_from_start(&session_id)
            .expect("finished shell journal");
        assert!(!finished.running);
        assert_eq!(
            finished
                .backlog
                .iter()
                .map(|group| group.operation_phase)
                .collect::<Vec<_>>(),
            vec![Some(OperationPhase::Start), Some(OperationPhase::End)]
        );
    }

    /// A journal appearing after durable capture replaces that snapshot completely.
    #[tokio::test]
    async fn durable_resume_selects_new_journal_without_mixing_replay() {
        let state = tempfile::tempdir().expect("store root");
        let workspace = tempfile::tempdir().expect("workspace root");
        let kernel = projection_kernel(state.path());
        let session_id =
            SessionId::try_from("session-durable-race").expect("Session id");
        kernel
            .create_session(
                SessionCreateOptions::builder()
                    .session_id(session_id.clone())
                    .cwd(workspace.path().to_path_buf())
                    .build(),
            )
            .await
            .expect("create Session");
        let registry = Arc::new(ProjectionRegistry::new(kernel));
        let live_receiver = registry
            .subscribe_live(&session_id)
            .expect("pre-resume live receiver");
        let sink = registry.sink(session_id.clone());
        sink.emit(AgentEvent {
            metadata: EventMetadata {
                turn_id: TurnId::try_from("turn-durable-race")
                    .expect("Turn id"),
                timestamp_ms: TimestampMs::from(1_u64),
                sequence: Sequence::try_from(1_u64).expect("sequence"),
            },
            payload: AgentEventPayload::RunStart {
                run_id: RunId::try_from("run-durable-race").expect("Run id"),
            },
        })
        .await
        .expect("start concurrent Run");

        let selection = registry
            .select_durable_resume(&session_id, live_receiver, Vec::new())
            .expect("select durable resume source");

        let DurableResumeSelection::Retained(subscription) = selection else {
            panic!("new journal must replace the captured durable replay");
        };
        assert_eq!(subscription.backlog.len(), 1);
        assert_eq!(subscription.run_id.as_str(), "run-durable-race");
    }

    /// Every notification in one mapped event carries a complete atomic group boundary.
    #[test]
    fn projected_group_adds_recovery_metadata_to_notifications() {
        let group = EventGroup::builder()
            .run_id(RunId::try_from("run-1").expect("Run id"))
            .sequence(Sequence::try_from(7_u64).expect("sequence"))
            .metadata(wire::Meta::default())
            .updates(vec![
                wire::SessionUpdate::StateUpdate(wire::StateUpdate::Running(
                    wire::RunningStateUpdate::new(),
                )),
                wire::SessionUpdate::StateUpdate(wire::StateUpdate::Idle(
                    wire::IdleStateUpdate::new(),
                )),
            ])
            .operation_phase(OperationPhase::Start)
            .build();

        let notifications = group
            .notifications(
                &SessionId::try_from("session-1").expect("Session id"),
                "clawcode",
                Default::default(),
            )
            .expect("build grouped notifications");

        assert_eq!(notifications.len(), 2);
        for (index, notification) in notifications.iter().enumerate() {
            let value = serde_json::to_value(notification)
                .expect("serialize grouped notification");
            assert_eq!(
                value["_meta"]["clawcode"]["sessionRecovery"],
                serde_json::json!({
                    "runId": "run-1",
                    "projectionIndex": index,
                    "projectionCount": 2,
                    "operationPhase": "start"
                })
            );
        }
    }

    /// Recovery planning preserves a cursor only while its journal is covered.
    #[test]
    fn plans_watch_for_covered_cursor_and_resume_for_stale_run() {
        let projection = SessionProjection::new(8);
        projection
            .append_group(
                group("run-1", 10, Some(OperationPhase::Start)),
                Vec::new(),
            )
            .expect("append start");
        let session_id = SessionId::try_from("session-1").expect("Session id");
        let watch = projection
            .recovery_plan(&SessionCursor {
                session_id: session_id.clone(),
                run_id: RunId::try_from("run-1").expect("Run id"),
                next_sequence: Sequence::try_from(11_u64)
                    .expect("next sequence"),
            })
            .expect("watch plan");
        let resume = projection
            .recovery_plan(&SessionCursor {
                session_id,
                run_id: RunId::try_from("run-old").expect("stale Run id"),
                next_sequence: Sequence::try_from(10_u64)
                    .expect("stale sequence"),
            })
            .expect("Resume plan");

        assert_eq!(watch.mode, RecoveryMode::Watch);
        assert_eq!(resume.mode, RecoveryMode::Resume);
    }

    /// Fatal Kernel errors publish Idle while forcing the next attachment to replay fully.
    #[tokio::test]
    async fn terminal_fallback_invalidates_incremental_journal() {
        let projection = SessionProjection::new(8);
        let mut receiver = projection.subscribe_live().expect("live").receiver;
        projection
            .append_group(
                group("run-1", 10, Some(OperationPhase::Start)),
                Vec::new(),
            )
            .expect("append start");
        receiver.recv().await.expect("start broadcast");

        projection
            .publish_terminal_fallback()
            .expect("publish terminal fallback");

        let terminal = receiver.recv().await.expect("terminal broadcast");
        assert!(terminal.run_id.is_none());
        assert!(matches!(
            terminal.updates.as_slice(),
            [wire::SessionUpdate::StateUpdate(wire::StateUpdate::Idle(_))]
        ));
        let plan = projection
            .recovery_plan(&SessionCursor {
                session_id: SessionId::try_from("session-1")
                    .expect("Session id"),
                run_id: RunId::try_from("run-1").expect("Run id"),
                next_sequence: Sequence::try_from(11_u64)
                    .expect("next sequence"),
            })
            .expect("fallback plan");
        assert_eq!(plan.mode, RecoveryMode::Resume);
    }
}
