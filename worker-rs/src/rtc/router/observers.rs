use super::{unknown_method, Router, Work};
use crate::channel::{ChannelRequest, HandlerId, Registration, RouterEntity};
use crate::error::{ms_new_error, ms_new_not_found_error, Error, Result};
use crate::fbs::channel::{ChannelNotificationBody, ChannelRequestBodyRef};
use crate::rtc::keys::{ProducerKey, RtpObserverKey};
use crate::rtc::rtp_observer::RtpObserver;
use std::rc::Rc;

const MS_CLASS: &str = "RTC::Router";

/// RtpObserver along with its id.
pub(super) struct RegisteredRtpObserver {
    pub(super) registration: Registration,
    pub(super) inner: RtpObserver,
}

impl Router {
    pub(super) fn create_rtp_observer(
        &mut self,
        method: &str,
        id: &str,
        create: impl FnOnce() -> Result<RtpObserver>,
    ) -> Result<()> {
        if self
            .rtp_observers
            .values()
            .any(|observer| observer.registration.id() == id)
        {
            return Err(ms_new_error!(
                "CheckNoRtpObserver",
                "an RtpObserver with same id already exists [method:{method}]"
            ));
        }

        let (shared, router_key) = (Rc::clone(&self.shared), self.key);
        let key = self.rtp_observers.try_insert_with_key(|key| {
            Ok::<_, Error>(RegisteredRtpObserver {
                registration: Registration::new(
                    &shared,
                    id,
                    HandlerId::RouterEntity(router_key, RouterEntity::RtpObserver(key)),
                )?,
                inner: create()?,
            })
        })?;

        self.schedule_rtp_observer(key);

        Ok(())
    }

    pub(super) fn close_rtp_observer(&mut self, method: &str, id: &str) -> Result<()> {
        let key = self
            .rtp_observers
            .iter()
            .find(|(_, observer)| observer.registration.id() == id)
            .map(|(key, _)| key)
            .ok_or_else(|| {
                ms_new_not_found_error!(
                    "AssertAndGetRtpObserverById",
                    "RtpObserver not found [method:{method}]"
                )
            })?;

        self.rtp_observers.remove(key);

        for producer in self.producers.values_mut() {
            if producer.observers.contains(&key) {
                producer.observers.retain(|other| *other != key);
                self.pending_work
                    .push_back(Work::MayCloseCopy(producer.transport));
            }
        }

        self.settle(self.shared.clock.now_us());

        Ok(())
    }

    pub(super) fn handle_rtp_observer_request(
        &mut self,
        key: RtpObserverKey,
        request: &ChannelRequest<'_>,
        now_us: i64,
    ) -> Result<()> {
        match request.body {
            ChannelRequestBodyRef::RtpObserverPause(_) => {
                let notification = self.rtp_observers[key].inner.pause();

                self.notify_from_rtp_observer(key, notification);
            }
            ChannelRequestBodyRef::RtpObserverResume(_) => {
                self.rtp_observers[key].inner.resume(now_us);
            }
            ChannelRequestBodyRef::RtpObserverAddProducer(body) => {
                let producer_key = self.producer_for_rtp_observer(body.producer_id()?)?;
                let producer = &mut self.producers[producer_key];

                self.rtp_observers[key].inner.add_producer(
                    producer_key,
                    producer.id(),
                    producer.kind,
                    producer.paused,
                    now_us,
                )?;

                if !producer.observers.contains(&key) {
                    producer.observers.push(key);
                }
            }
            ChannelRequestBodyRef::RtpObserverRemoveProducer(body) => {
                let producer_key = self.producer_for_rtp_observer(body.producer_id()?)?;
                let notification = self.rtp_observers[key]
                    .inner
                    .remove_producer(producer_key, now_us);

                self.notify_from_rtp_observer(key, notification);

                let producer = &mut self.producers[producer_key];

                producer.observers.retain(|other| *other != key);
                self.pending_work
                    .push_back(Work::MayCloseCopy(producer.transport));
            }
            _ => return Err(unknown_method(request.method)),
        }

        self.schedule_rtp_observer(key);
        request.accept();

        Ok(())
    }

    fn producer_for_rtp_observer(&self, id: &str) -> Result<ProducerKey> {
        self.producers
            .iter()
            .find(|(_, producer)| producer.id() == id)
            .map(|(key, _)| key)
            .ok_or_else(|| ms_new_not_found_error!("RtpObserverGetProducer", "Producer not found"))
    }

    pub(super) fn handle_rtp_observer_timeout(&mut self, key: RtpObserverKey, now_us: i64) {
        let Some(observer) = self.rtp_observers.get_mut(key) else {
            return;
        };
        let notification = observer.inner.handle_timeout(now_us);

        self.notify_from_rtp_observer(key, notification);
        self.schedule_rtp_observer(key);
    }

    fn schedule_rtp_observer(&self, key: RtpObserverKey) {
        self.schedule(
            RouterEntity::RtpObserver(key),
            self.rtp_observers[key].inner.next_timeout(),
        );
    }

    fn notify_from_rtp_observer(
        &self,
        key: RtpObserverKey,
        notification: Option<ChannelNotificationBody>,
    ) {
        if let Some(body) = notification {
            self.rtp_observers[key].registration.notify(body);
        }
    }
}
