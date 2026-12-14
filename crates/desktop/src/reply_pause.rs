//! A stock gateway may interrupt a reply and start a hidden continuation after restarting.
use crate::i18n::tr;
use std::time::Duration;
use tokio::{sync::watch, time::Instant};
use tokio_util::sync::CancellationToken;

const CAP: Duration = Duration::from_secs(120);

#[derive(Clone, Copy)]
enum Phase {
    Awaiting(Option<u64>),
    Continuing,
}

#[derive(Default)]
pub(super) struct ReplyPause(watch::Sender<Option<(Phase, Instant)>>);

impl ReplyPause {
    pub fn active(&self) -> bool {
        self.0
            .borrow()
            .is_some_and(|(_, deadline)| deadline > Instant::now())
    }

    pub fn snapshot(&self, generation: u64, running: bool) {
        let newer = matches!(*self.0.borrow(), Some((Phase::Awaiting(Some(paused)), _)) if generation > paused);
        if newer && running {
            self.started();
        }
    }

    pub fn started(&self) {
        if matches!(*self.0.borrow(), Some((Phase::Awaiting(_), deadline)) if deadline > Instant::now())
        {
            self.0
                .send_replace(Some((Phase::Continuing, Instant::now() + CAP)));
        }
    }

    pub fn completed(&self, paused: bool, generation: Option<u64>) {
        if paused {
            self.0
                .send_replace(Some((Phase::Awaiting(generation), Instant::now() + CAP)));
        } else if matches!(*self.0.borrow(), Some((Phase::Continuing, _))) {
            self.0.send_replace(None);
        }
    }

    pub fn hold(
        &self,
        detach: CancellationToken,
    ) -> impl Future<Output = Result<(), String>> + use<> {
        let mut state = self.0.subscribe();
        async move {
            loop {
                if detach.is_cancelled() {
                    break;
                }
                let phase = *state.borrow_and_update();
                let Some((_, deadline)) = phase else {
                    return Ok(());
                };
                tokio::select! {
                    biased;
                    _ = detach.cancelled() => break,
                    changed = state.changed() => if changed.is_err() { break; },
                    _ = tokio::time::sleep_until(deadline) => {
                        return Err(tr("The reply did not finish continuing. Your message is still a draft.").into());
                    }
                }
            }
            Err(tr("The chat changed before the held message could be sent.").into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::futures::poll;

    #[tokio::test]
    async fn held_send_waits_through_another_pause_and_cannot_cross_a_chat_switch() {
        let pause = ReplyPause::default();
        pause.completed(true, Some(1));
        let detach = CancellationToken::new();
        let mut held = Box::pin(pause.hold(detach.clone()));
        assert!(poll!(&mut held).is_pending());
        pause.snapshot(1, true);
        pause.completed(false, Some(1));
        assert!(poll!(&mut held).is_pending());
        pause.snapshot(2, true);
        pause.completed(true, Some(1));
        assert!(poll!(&mut held).is_pending());
        pause.started();
        pause.completed(false, Some(2));
        tokio::time::timeout(Duration::from_secs(5), held).await.expect("the continuation finished").unwrap();
        assert!(!pause.active());
        pause.completed(true, Some(1));
        let abandoned = pause.hold(detach.clone());
        detach.cancel();
        pause.started();
        pause.completed(false, Some(2));
        assert!(abandoned.await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_held_send_expires_at_the_deadline_and_keeps_the_draft() {
        let pause = ReplyPause::default();
        pause.completed(true, Some(1));
        let mut held = Box::pin(pause.hold(CancellationToken::new()));
        tokio::time::advance(CAP - Duration::from_millis(1)).await;
        assert!(pause.active());
        assert!(poll!(&mut held).is_pending());

        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(!pause.active());
        assert_eq!(
            held.await.unwrap_err(),
            "The reply did not finish continuing. Your message is still a draft."
        );
    }

    #[test]
    fn a_pause_stays_active_until_its_continuation_finishes() {
        let pause = ReplyPause::default();
        assert!(!pause.active());
        pause.completed(true, Some(1));
        assert!(pause.active(), "an interrupted reply holds new sends");
        pause.started();
        assert!(pause.active(), "the continuation holds them too");
        pause.completed(false, None);
        assert!(!pause.active());

        pause.completed(true, Some(1));
        pause.snapshot(1, true);
        pause.completed(false, None);
        assert!(pause.active(), "the paused run itself is not its continuation");
        pause.snapshot(2, true);
        pause.completed(false, None);
        assert!(!pause.active(), "a newer running generation is the continuation");
    }
}
