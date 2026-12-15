//! The action pump: drains `UserAction`s from the host and dispatches them.
//!
//! - `Submit` starts a turn with a fresh cancel token the pump owns as a local
//!   (one task → no shared-slot race with a new turn); `Queue` retains a
//!   follow-up until that turn reaches its terminal boundary.
//! - `Cancel` fires the token and denies any pending ask so the prompter
//!   unblocks and the turn winds down.
//! - `SetMode` swaps the engine mode atomically (immediate), tells the host via
//!   `ModeChanged`, and tells the driver to persist `session.mode` at the next
//!   idle.
//! - `PermissionAnswer` fulfills the pending ask's oneshot.
//! - `Quit` cancels any in-flight turn and exits (dropping `driver_tx` lets the
//!   driver exit once its current turn finishes).

use rc_core::{Author, PermissionChecker};
use std::collections::VecDeque;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::action::UserAction;
use crate::driver::{DriverCmd, DriverFeedback};
use crate::event::{AgentEvent, EventSender};
use crate::prompter::PendingAsks;

pub(crate) async fn pump_task(
    mut actions: mpsc::Receiver<UserAction>,
    driver_tx: mpsc::Sender<DriverCmd>,
    events: EventSender,
    permission: std::sync::Arc<dyn PermissionChecker>,
    pending: std::sync::Arc<PendingAsks>,
    mut feedback: mpsc::Receiver<DriverFeedback>,
) {
    let mut active: Option<(u64, CancellationToken)> = None;
    let mut next_turn_id = 0u64;
    let mut queued = VecDeque::new();
    loop {
        let action = tokio::select! {
            biased;
            feedback = feedback.recv(), if active.is_some() => {
                if let Some(DriverFeedback::TurnFinished { turn_id }) = feedback {
                    if active.as_ref().is_some_and(|(active_id, _)| *active_id == turn_id) {
                        active = None;
                        if let Some((prompt, author)) = queued.pop_front() {
                            let Some(next) =
                                start_turn(&mut next_turn_id, prompt, author, &driver_tx).await
                            else {
                                break;
                            };
                            active = Some(next);
                        }
                    }
                }
                continue;
            }
            action = actions.recv() => action,
        };
        let Some(action) = action else { break };
        match action {
            UserAction::Submit(prompt) => {
                if active.is_some() {
                    events.send(AgentEvent::Notice(
                        "a turn is already running; the duplicate submission was ignored".into(),
                    ));
                    continue;
                }
                let Some(next) = start_turn(&mut next_turn_id, prompt, None, &driver_tx).await
                else {
                    break;
                };
                active = Some(next);
            }
            UserAction::RemoteSubmit { prompt, author } => {
                if active.is_some() {
                    events.send(AgentEvent::Notice(
                        "a turn is already running; the remote submission was queued".into(),
                    ));
                    queued.push_back((prompt, Some(author)));
                    continue;
                }
                let Some(next) =
                    start_turn(&mut next_turn_id, prompt, Some(author), &driver_tx).await
                else {
                    break;
                };
                active = Some(next);
            }
            UserAction::Queue(prompt) => {
                if active.is_some() {
                    queued.push_back((prompt, None));
                } else {
                    let Some(next) = start_turn(&mut next_turn_id, prompt, None, &driver_tx).await
                    else {
                        break;
                    };
                    active = Some(next);
                }
            }
            UserAction::Cancel => {
                if let Some((_, token)) = &active {
                    token.cancel();
                }
                pending.drain_cancel();
            }
            UserAction::SetMode(mode) => {
                permission.set_mode(mode.into());
                events.send(AgentEvent::ModeChanged(mode));
                if driver_tx.send(DriverCmd::SetMode(mode)).await.is_err() {
                    break;
                }
            }
            UserAction::PermissionAnswer { id, response } => {
                pending.resolve(id, response);
            }
            UserAction::Rewind { steps } => {
                if active.is_none() {
                    if driver_tx.send(DriverCmd::Rewind { steps }).await.is_err() {
                        break;
                    }
                } else {
                    events.send(AgentEvent::Notice(
                        "finish or cancel the active turn before rewinding".into(),
                    ));
                }
            }
            UserAction::Compact => {
                if active.is_none() {
                    if driver_tx.send(DriverCmd::Compact).await.is_err() {
                        break;
                    }
                } else {
                    events.send(AgentEvent::Notice(
                        "finish or cancel the active turn before compacting".into(),
                    ));
                }
            }
            UserAction::SetGoal(goal) => {
                if active.is_none() {
                    if driver_tx.send(DriverCmd::SetGoal(goal)).await.is_err() {
                        break;
                    }
                } else {
                    events.send(AgentEvent::Notice(
                        "finish or cancel the active turn before changing its goal".into(),
                    ));
                }
            }
            UserAction::ShowGoal => {
                if driver_tx.send(DriverCmd::ShowGoal).await.is_err() {
                    break;
                }
            }
            UserAction::Quit => {
                if let Some((_, token)) = active.take() {
                    token.cancel();
                }
                pending.drain_cancel();
                break;
            }
        }
    }
}

async fn start_turn(
    next_turn_id: &mut u64,
    prompt: String,
    author: Option<Author>,
    driver_tx: &mpsc::Sender<DriverCmd>,
) -> Option<(u64, CancellationToken)> {
    *next_turn_id = next_turn_id.wrapping_add(1);
    let turn_id = *next_turn_id;
    let token = CancellationToken::new();
    driver_tx
        .send(DriverCmd::Run {
            turn_id,
            prompt,
            author,
            cancel: token.clone(),
        })
        .await
        .ok()?;
    Some((turn_id, token))
}
