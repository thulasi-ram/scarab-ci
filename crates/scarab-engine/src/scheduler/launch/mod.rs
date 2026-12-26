//! Launch intents: claiming the ones that are due, handing each to a slot (or
//! driving it here), and limiting how long one may take.

mod claimed;
mod drive;

pub use self::claimed::{AttemptWakes, ClaimedLaunch, LaunchSlots};

use super::*;

impl Scheduler<'_> {
    /// Claim the launch intents that are due and drive each one
    /// ([`drive_launch`](Self::drive_launch)): in the driver's
    /// [`LaunchSlots`] when it has them, else here, one after another.
    pub async fn reconcile(&self) -> Result<(), SchedulerError> {
        let batch = match self.launch_slots {
            Some(slots) => self.cfg.outbox_batch.min(slots.free()),
            None => self.cfg.outbox_batch,
        };
        if batch == 0 {
            return Ok(());
        }
        // Attempt wakes (GH 287): the units an executor saw change since the
        // last reconcile get this replica's own claims on their intents
        // freed now, so the claim below polls them without waiting out the
        // window. Never the claim of an intent this replica is driving (see
        // `AttemptWakes`). Best-effort; a failed expedite leaves the claims
        // to lapse, as without wakes.
        let woken = self.wakes.take(self.clock.now().await.0);
        if !woken.is_empty() {
            let _ = self
                .db
                .expedite_outbox_claims(&self.owner, LAUNCH_STEP, &woken)
                .await;
        }
        let msgs = self
            .db
            .claim_outbox(
                &self.owner,
                Some(LAUNCH_STEP),
                batch,
                self.cfg.outbox_visibility_ms,
            )
            .await?;
        // All of them before the first is driven, so a wake never frees one
        // that waits here behind another.
        let launches: Vec<ClaimedLaunch> = msgs
            .into_iter()
            .filter_map(|msg| self.wakes.begin(msg))
            .collect();
        for launch in launches {
            match self.launch_slots {
                Some(slots) => slots.start(launch),
                None => self.drive_launch(launch).await?,
            }
        }
        Ok(())
    }

    /// Drive one claimed launch intent: launch (or adopt), poll, and settle
    /// the step if its execution reached a terminal state, retrying per
    /// ADR-0047 policy. Cut off after `launch_limit_ms`, if set; its claim
    /// then lapses within one window and the intent is driven again.
    pub async fn drive_launch(&self, launch: ClaimedLaunch) -> Result<(), SchedulerError> {
        let limit_ms = self.cfg.launch_limit_ms;
        let window_ms = self.cfg.outbox_visibility_ms;
        launch
            // On the heap: the work of a launch is a large future, and held in
            // this one it would sit on the stack of every caller of a tick.
            .work_within(self.clock, limit_ms, window_ms, |intent| {
                Box::pin(self.drive_claimed(intent))
            })
            .await
            .unwrap_or(Ok(()))
    }
}
