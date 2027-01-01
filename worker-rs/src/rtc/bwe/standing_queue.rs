use super::types::ReceivedPacket;
use std::collections::VecDeque;

fn e(n: &str, d: i64) -> i64 {
    std::env::var(n)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(d)
}

#[derive(Debug, Default)]
pub(crate) struct StandingQueue {
    base: VecDeque<(i64, i64)>,
    recent: VecDeque<(i64, i64)>,
    draining_since_us: Option<i64>,
    last_us: i64,
    sent: VecDeque<(i64, i64)>,
    last_sent_us: i64,
    capacity: i64,
    now_us: i64,
}

impl StandingQueue {
    pub(crate) fn handle(&mut self, packets: &[ReceivedPacket], is_congested: bool, now_us: i64) {
        if !packets.is_empty() {
            self.last_us = now_us;
        }
        for p in packets {
            let owd = p.receive_time_us - p.sent_packet.send_time_us;
            self.recent.push_back((p.receive_time_us, owd));
            match self.base.back_mut() {
                Some((at, min)) if now_us - *at < 1_000_000 => *min = (*min).min(owd),
                _ => self.base.push_back((now_us, owd)),
            }
        }
        let last = self.recent.back().map_or(0, |it| it.0);
        while self
            .recent
            .front()
            .is_some_and(|it| last - it.0 > e("QWIN", 200) * 1000)
        {
            self.recent.pop_front();
        }
        while self
            .base
            .front()
            .is_some_and(|it| now_us - it.0 > 10_000_000)
        {
            self.base.pop_front();
        }

        self.now_us = now_us;
        if let Some(l) = packets.iter().map(|p| p.sent_packet.send_time_us).max() {
            self.last_sent_us = self.last_sent_us.max(l);
        }
        let delay = self.current_us();
        match self.draining_since_us {
            None => {
                if is_congested && delay > e("QMIN", 50) * 1000 {
                    self.draining_since_us = Some(now_us);
                }
            }
            Some(_) if delay < e("QEND", 20) * 1000 => self.draining_since_us = None,
            Some(since) if now_us - since > e("QTO", 3000) * 1000 => {
                self.draining_since_us = None;
                self.base.clear();
            }
            Some(_) => {}
        }
    }
    pub(crate) fn delay_us(&self) -> i64 {
        let min = |it: &VecDeque<(i64, i64)>| it.iter().map(|it| it.1).min();
        match (min(&self.recent), min(&self.base)) {
            (Some(r), Some(b)) => r - b,
            _ => 0,
        }
    }
    pub(crate) fn sent(&mut self, len: usize, now_us: i64) {
        self.sent.push_back((now_us, len as i64));
        while self
            .sent
            .front()
            .is_some_and(|it| now_us - it.0 > 5_000_000)
        {
            self.sent.pop_front();
        }
    }
    pub(crate) fn set_capacity(&mut self, c: i64) {
        self.capacity = c;
    }
    /// Queue that a packet sent right now would find.
    pub(crate) fn current_us(&self) -> i64 {
        if e("QI", 0) == 0 || self.capacity == 0 {
            return self.delay_us();
        }
        let bytes: i64 = self
            .sent
            .iter()
            .rev()
            .take_while(|it| it.0 > self.last_sent_us)
            .map(|it| it.1)
            .sum();
        (self.delay_us() + bytes * 8_000_000 / self.capacity - (self.now_us - self.last_sent_us))
            .max(0)
    }
    pub(crate) fn tick(&mut self, now_us: i64) {
        self.now_us = now_us;
        if e("QI", 0) != 0 {
            if self.is_draining() && self.current_us() < e("QEND", 20) * 1000 {
                self.draining_since_us = None;
            }
            return;
        }
        if now_us - self.last_us > self.delay_us() + e("QS", 200) * 1000 {
            self.draining_since_us = None;
        }
    }
    pub(crate) fn cancel(&mut self) {
        self.draining_since_us = None;
    }
    pub(crate) fn is_draining(&self) -> bool {
        self.draining_since_us.is_some()
    }
    pub(crate) fn limit(&self, bitrate: i64) -> i64 {
        if e("QT", 0) == 0 || !self.is_draining() {
            return bitrate;
        }
        let t = e("QT", 0) * 1000;
        (bitrate * (t - self.current_us()).max(t / 10) / t).max(1)
    }
}
