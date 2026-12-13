//! The event-source supervisor: one task per enabled camera that has credentials, running the
//! camera's [`EventSource`](crate::drivers::EventSource) and feeding its events to the health
//! tracker, the walk test and (V2) the state machine. It chooses the driver from the user's
//! choice and the camera's offer ([`pick`]), restarts the source when the camera, its
//! credentials or its choice change, and stops it when the camera is disabled or deleted.
//!
//! **Owner: work package F.**
//!
//! Todo (F): [`Supervisor::start`]/[`Supervisor::stop`] (a `watch` stop flag per camera, a
//! bounded event channel, the source's status into `crate::health`), restart on secrets
//! delivery (`crate::secrets`), events lost since the source went down.

use rynas_api_types::surveillance::{EventDriver, EventSourceChoice, EventSourceOffer};

/// The driver to run: the user's choice when the camera offers it, otherwise (and for `Auto`)
/// the first offer in D-SV-EVSRC priority order, push excluded unless chosen (D-SV-PUSH);
/// `None` when nothing fits.
pub fn pick(choice: EventSourceChoice, offers: &[EventSourceOffer]) -> EventDriver {
    const ORDER: [EventDriver; 3] = [EventDriver::Isapi, EventDriver::OnvifPull, EventDriver::FoscamPoll];
    match choice {
        EventSourceChoice::None => return EventDriver::None,
        EventSourceChoice::Auto => {}
        chosen => {
            if let Some(o) = offers.iter().find(|o| o.driver.choice() == chosen) {
                return o.driver;
            }
        }
    }
    ORDER.into_iter().find(|d| offers.iter().any(|o| o.driver == *d)).unwrap_or(EventDriver::None)
}

/// The running sources. Todo (F).
#[derive(Debug, Default)]
pub struct Supervisor {}

impl Supervisor {
    /// Starts (or restarts) camera `id`'s source. Todo (F).
    pub fn start(&self, id: u64) {
        let _ = id;
    }

    /// Stops camera `id`'s source (unsubscribing). Todo (F).
    pub fn stop(&self, id: u64) {
        let _ = id;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(d: EventDriver) -> EventSourceOffer {
        EventSourceOffer { driver: d, kinds: vec![] }
    }

    #[test]
    fn auto_takes_the_best_and_a_choice_wins_when_offered() {
        let abus = [offer(EventDriver::OnvifPull), offer(EventDriver::Isapi)];
        assert_eq!(pick(EventSourceChoice::Auto, &abus), EventDriver::Isapi);
        assert_eq!(pick(EventSourceChoice::OnvifPullpoint, &abus), EventDriver::OnvifPull);
        // a choice the camera does not offer falls back to auto
        assert_eq!(pick(EventSourceChoice::Polling, &abus), EventDriver::Isapi);
        let foscam = [offer(EventDriver::FoscamPoll), offer(EventDriver::OnvifPush)];
        assert_eq!(pick(EventSourceChoice::Auto, &foscam), EventDriver::FoscamPoll, "push never by auto");
        assert_eq!(pick(EventSourceChoice::Push, &foscam), EventDriver::OnvifPush);
        assert_eq!(pick(EventSourceChoice::Auto, &[]), EventDriver::None);
        assert_eq!(pick(EventSourceChoice::None, &abus), EventDriver::None);
    }
}
