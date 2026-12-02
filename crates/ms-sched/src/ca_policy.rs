//! Composable M10 `CaSink` policies: lazy leave with hysteresis and rejoin debounce (DEV-305).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use ms_ca::{CaService, TablesResult};

use crate::pmt::CaSink;

const DEFAULT_LOG: u32 = ms_log::LOG_TABLES;
/// Cap on tracked `(adapter, sid)` leave timestamps for rejoin debounce.
const MAX_LEAVE_HISTORY: usize = 1024;

/// Time source for [`PolicySink`] hysteresis and debounce timers.
pub trait PolicyClock {
    fn now_ms(&self) -> i64;
}

/// Monotonic wall-clock [`PolicyClock`] anchored at construction time.
pub struct InstantClock(Instant);

impl Default for InstantClock {
    fn default() -> Self {
        Self(Instant::now())
    }
}

impl PolicyClock for InstantClock {
    fn now_ms(&self) -> i64 {
        self.0.elapsed().as_millis().min(i64::MAX as u128) as i64
    }
}

/// Deterministic clock for unit tests (`Mutex` because 32-bit MIPS lacks `AtomicI64`).
#[derive(Clone, Default)]
pub struct ManualPolicyClock(Arc<Mutex<i64>>);

impl ManualPolicyClock {
    pub fn new(start_ms: i64) -> Self {
        Self(Arc::new(Mutex::new(start_ms)))
    }

    pub fn advance(&self, delta_ms: i64) {
        let mut now = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *now = now.saturating_add(delta_ms);
    }

    pub fn set(&self, ms: i64) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = ms;
    }
}

impl PolicyClock for ManualPolicyClock {
    fn now_ms(&self) -> i64 {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Configuration for opt-in `CaSink` leave/rejoin policies (all off by default).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CaPolicyConfig {
    /// Defer `del_pmt` for this many milliseconds (0 disables lazy leave).
    pub lazy_leave_ms: i64,
    /// Delay fresh `add_pmt` for `(adapter, sid)` this long after a real leave (0 disables).
    pub rejoin_debounce_ms: i64,
}

impl CaPolicyConfig {
    pub fn is_active(self) -> bool {
        self.lazy_leave_ms > 0 || self.rejoin_debounce_ms > 0
    }
}

struct PendingLeave {
    service: CaService,
    deadline_ms: i64,
    seq: u64,
}

/// Wraps any [`CaSink`] with opt-in lazy-leave hysteresis and rejoin debounce.
pub struct PolicySink<S, C = InstantClock> {
    inner: S,
    config: CaPolicyConfig,
    clock: C,
    cross_adapter_evict: bool,
    bypass: Option<Box<dyn Fn(usize) -> bool>>,
    pending: BTreeMap<usize, PendingLeave>,
    next_seq: u64,
    last_leave: BTreeMap<(usize, u16), i64>,
}

impl<S> PolicySink<S, InstantClock> {
    pub fn new(inner: S, config: CaPolicyConfig) -> Self {
        Self::with_clock(inner, config, InstantClock::default())
    }
}

impl<S, C> PolicySink<S, C> {
    pub fn with_clock(inner: S, config: CaPolicyConfig, clock: C) -> Self {
        Self {
            inner,
            config,
            clock,
            cross_adapter_evict: true,
            bypass: None,
            pending: BTreeMap::new(),
            next_seq: 0,
            last_leave: BTreeMap::new(),
        }
    }

    /// Controls whether slot-pressure eviction may evict pending leaves on other adapters.
    pub fn with_cross_adapter_evict(mut self, allow: bool) -> Self {
        self.cross_adapter_evict = allow;
        self
    }

    /// Bypasses lazy leave and rejoin debounce for adapters matching `pred` (e.g. DDCI CI adapters).
    pub fn with_bypass(mut self, pred: impl Fn(usize) -> bool + 'static) -> Self {
        self.bypass = Some(Box::new(pred));
        self
    }

    fn is_bypassed(&self, adapter: usize) -> bool {
        self.bypass.as_ref().is_some_and(|pred| pred(adapter))
    }

    pub fn inner(&self) -> &S {
        &self.inner
    }

    #[cfg(test)]
    pub fn inner_mut(&mut self) -> &mut S {
        &mut self.inner
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }
}

impl<S: CaSink, C: PolicyClock> PolicySink<S, C> {
    fn record_leave(&mut self, service: &CaService, now_ms: i64) {
        if self.config.rejoin_debounce_ms <= 0 {
            return;
        }
        if self.last_leave.len() >= MAX_LEAVE_HISTORY {
            self.prune_leave_history(now_ms);
            if self.last_leave.len() >= MAX_LEAVE_HISTORY
                && let Some(&oldest_key) = self
                    .last_leave
                    .iter()
                    .min_by_key(|&(_, &ts)| ts)
                    .map(|(k, _)| k)
            {
                self.last_leave.remove(&oldest_key);
            }
        }
        self.last_leave
            .insert((service.adapter, service.sid), now_ms);
    }

    fn prune_leave_history(&mut self, now_ms: i64) {
        let debounce = self.config.rejoin_debounce_ms;
        if debounce <= 0 {
            self.last_leave.clear();
            return;
        }
        self.last_leave
            .retain(|_, &mut left_at| now_ms.saturating_sub(left_at) < debounce);
    }

    fn real_del(&mut self, service: &CaService, now_ms: i64) -> TablesResult {
        self.record_leave(service, now_ms);
        self.inner.del_pmt(service)
    }

    /// Evicts one pending leave: prefers overlapping CAID, then same adapter, then oldest.
    fn evict_one(&mut self, incoming: &CaService, now_ms: i64) -> bool {
        let victim = self
            .pending
            .iter()
            .filter(|(_, p)| self.cross_adapter_evict || p.service.adapter == incoming.adapter)
            .min_by_key(|(_, p)| {
                (
                    !caids_overlap(&p.service, incoming),
                    p.service.adapter != incoming.adapter,
                    p.seq,
                )
            })
            .map(|(&pmt_id, _)| pmt_id);
        let Some(pmt_id) = victim else {
            return false;
        };
        if let Some(evicted) = self.pending.remove(&pmt_id) {
            ms_log::logm!(
                "ca_policy: evicting lazy-leave PMT {} (ad {}, sid {}) under slot pressure",
                pmt_id,
                evicted.service.adapter,
                evicted.service.sid
            );
            let _ = self.real_del(&evicted.service, now_ms);
            return true;
        }
        false
    }
}

fn caids_overlap(a: &CaService, b: &CaService) -> bool {
    a.ca.iter().any(|x| b.ca.iter().any(|y| x.caid == y.caid))
}

fn same_service_identity(a: &CaService, b: &CaService) -> bool {
    a.adapter == b.adapter && a.sid == b.sid && a.pmt_pid == b.pmt_pid
}

fn same_service_body(a: &CaService, b: &CaService) -> bool {
    a.ca == b.ca
        && a.streams == b.streams
        && a.av_pids == b.av_pids
        && a.stream_descriptors == b.stream_descriptors
        && a.pcr_pid == b.pcr_pid
}

impl<S: CaSink, C: PolicyClock> CaSink for PolicySink<S, C> {
    fn add_pmt(&mut self, service: &CaService, update: bool) -> TablesResult {
        if self.is_bypassed(service.adapter) {
            return self.inner.add_pmt(service, update);
        }
        let now = self.clock.now_ms();
        if let Some(held) = self.pending.remove(&service.pmt_id) {
            if same_service_identity(&held.service, service)
                && held.service.generation == service.generation
            {
                if !update && same_service_body(&held.service, service) {
                    ms_log::logm!(
                        "ca_policy: rescued lazy-leave PMT {} (ad {}, sid {}) without CAPMT churn",
                        service.pmt_id,
                        service.adapter,
                        service.sid
                    );
                    return TablesResult::Ok;
                }
                ms_log::logm!(
                    "ca_policy: rescued lazy-leave PMT {} (ad {}, sid {}) as in-place update",
                    service.pmt_id,
                    service.adapter,
                    service.sid
                );
                let res = self.inner.add_pmt(service, true);
                if res == TablesResult::Retry {
                    // Keep the deferred leave tracked so a dropped retry cannot orphan the slot.
                    self.pending.insert(service.pmt_id, held);
                } else if res != TablesResult::Ok {
                    let _ = self.real_del(&held.service, now);
                }
                return res;
            }
            // Different identity or bumped generation: tear down old registration cleanly first.
            let _ = self.real_del(&held.service, now);
        }

        if self.config.rejoin_debounce_ms > 0
            && !update
            && let Some(&left_at) = self.last_leave.get(&(service.adapter, service.sid))
        {
            if now.saturating_sub(left_at) < self.config.rejoin_debounce_ms {
                return TablesResult::Retry;
            }
            self.last_leave.remove(&(service.adapter, service.sid));
        }

        let result = self.inner.add_pmt(service, update);
        if result == TablesResult::Retry && self.evict_one(service, now) {
            return self.inner.add_pmt(service, update);
        }
        result
    }

    fn del_pmt(&mut self, service: &CaService) -> TablesResult {
        if self.is_bypassed(service.adapter) {
            return self.inner.del_pmt(service);
        }
        let now = self.clock.now_ms();
        if self.config.lazy_leave_ms <= 0 {
            return self.real_del(service, now);
        }
        if let Some(prev) = self.pending.remove(&service.pmt_id)
            && !same_service_identity(&prev.service, service)
        {
            let _ = self.real_del(&prev.service, now);
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        self.pending.insert(
            service.pmt_id,
            PendingLeave {
                service: service.clone(),
                deadline_ms: now.saturating_add(self.config.lazy_leave_ms),
                seq,
            },
        );
        ms_log::logm!(
            "ca_policy: deferring leave of PMT {} (ad {}, sid {}) for {} ms",
            service.pmt_id,
            service.adapter,
            service.sid,
            self.config.lazy_leave_ms
        );
        TablesResult::Ok
    }

    fn add_pid(&mut self, service: &CaService, pid: i32) -> bool {
        self.inner.add_pid(service, pid)
    }

    fn del_pid(&mut self, service: &CaService, pid: i32) {
        self.inner.del_pid(service, pid);
    }

    fn accepts_service(&self, service: &CaService) -> bool {
        self.inner.accepts_service(service)
    }

    fn flush_expired(&mut self) -> usize {
        let now_ms = self.clock.now_ms();
        self.prune_leave_history(now_ms);
        let mut due: Vec<(u64, usize)> = self
            .pending
            .iter()
            .filter(|(_, p)| p.deadline_ms <= now_ms)
            .map(|(&id, p)| (p.seq, id))
            .collect();
        due.sort_unstable();
        let mut flushed = 0;
        for (_, id) in due {
            if let Some(item) = self.pending.remove(&id) {
                let _ = self.real_del(&item.service, now_ms);
                flushed += 1;
            }
        }
        flushed
    }

    fn flush_adapter(&mut self, aid: usize) -> usize {
        let now = self.clock.now_ms();
        let mut matching: Vec<(u64, usize)> = self
            .pending
            .iter()
            .filter(|(_, p)| p.service.adapter == aid)
            .map(|(&id, p)| (p.seq, id))
            .collect();
        matching.sort_unstable();
        let mut flushed = 0;
        for (_, id) in matching {
            if let Some(item) = self.pending.remove(&id) {
                let _ = self.real_del(&item.service, now);
                flushed += 1;
            }
        }
        flushed
    }

    fn flush_all(&mut self) -> usize {
        let now = self.clock.now_ms();
        let mut all: Vec<(u64, usize)> = self.pending.iter().map(|(&id, p)| (p.seq, id)).collect();
        all.sort_unstable();
        let mut flushed = 0;
        for (_, id) in all {
            if let Some(item) = self.pending.remove(&id) {
                let _ = self.real_del(&item.service, now);
                flushed += 1;
            }
        }
        flushed
    }

    fn drop_pending(&mut self, pmt_id: usize, generation: u64) -> bool {
        if self
            .pending
            .get(&pmt_id)
            .is_some_and(|p| p.service.generation == generation)
        {
            self.pending.remove(&pmt_id);
            return true;
        }
        false
    }

    fn close_dev(&mut self, aid: usize) {
        let _ = self.flush_adapter(aid);
        self.inner.close_dev(aid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ms_ca::{CaDescriptor, StreamPid};

    #[derive(Default)]
    struct CapacitySink {
        max_slots: usize,
        active: BTreeMap<usize, CaService>,
        adds: Vec<(usize, bool)>,
        dels: Vec<usize>,
    }

    impl CapacitySink {
        fn new(max_slots: usize) -> Self {
            Self {
                max_slots,
                ..Self::default()
            }
        }
    }

    impl CaSink for CapacitySink {
        fn add_pmt(&mut self, service: &CaService, update: bool) -> TablesResult {
            if !self.active.contains_key(&service.pmt_id) && self.active.len() >= self.max_slots {
                return TablesResult::Retry;
            }
            self.adds.push((service.pmt_id, update));
            self.active.insert(service.pmt_id, service.clone());
            TablesResult::Ok
        }

        fn del_pmt(&mut self, service: &CaService) -> TablesResult {
            self.dels.push(service.pmt_id);
            self.active.remove(&service.pmt_id);
            TablesResult::Ok
        }
    }

    fn svc(pmt_id: usize, adapter: usize, sid: u16, generation: u64) -> CaService {
        CaService {
            pmt_id,
            adapter,
            sid,
            pmt_pid: 0x100 + pmt_id as u16,
            generation,
            ca: vec![CaDescriptor {
                caid: 0x0B00,
                pid: 0x500 + pmt_id as u16,
                private_data: Vec::new(),
            }],
            streams: vec![StreamPid {
                stream_type: 2,
                pid: 0x600 + pmt_id as u16,
            }],
            av_pids: vec![0x600 + pmt_id as u16],
            ..CaService::default()
        }
    }

    #[test]
    fn lazy_leave_rescues_same_generation_and_replaces_bumped_generation() {
        let clock = ManualPolicyClock::new(1000);
        let cfg = CaPolicyConfig {
            lazy_leave_ms: 5000,
            rejoin_debounce_ms: 0,
        };
        let mut policy = PolicySink::with_clock(CapacitySink::new(2), cfg, clock.clone());
        let s1 = svc(1, 0, 100, 1);

        assert_eq!(policy.add_pmt(&s1, false), TablesResult::Ok);
        assert_eq!(policy.del_pmt(&s1), TablesResult::Ok);
        assert!(policy.inner().dels.is_empty(), "leave deferred");
        assert_eq!(policy.pending_len(), 1);

        // Exact same (pmt_id, generation, body) within 5 s: zero calls to inner.
        clock.advance(2000);
        assert_eq!(policy.add_pmt(&s1, false), TablesResult::Ok);
        assert_eq!(policy.pending_len(), 0);
        assert_eq!(policy.inner().adds, vec![(1, false)]);
        assert!(policy.inner().dels.is_empty());

        // Same generation with changed body: rescued as in-place update without del.
        assert_eq!(policy.del_pmt(&s1), TablesResult::Ok);
        clock.advance(1000);
        let mut s1_body2 = svc(1, 0, 100, 1);
        s1_body2.pcr_pid = 0x201;
        assert_eq!(policy.add_pmt(&s1_body2, false), TablesResult::Ok);
        assert_eq!(policy.inner().adds, vec![(1, false), (1, true)]);
        assert!(policy.inner().dels.is_empty());

        // Bumped generation: flushes old registration first, then issues a fresh add.
        assert_eq!(policy.del_pmt(&s1_body2), TablesResult::Ok);
        clock.advance(1000);
        let s1_gen2 = svc(1, 0, 100, 2);
        assert_eq!(policy.add_pmt(&s1_gen2, false), TablesResult::Ok);
        assert_eq!(policy.inner().dels, vec![1]);
        assert_eq!(policy.inner().adds, vec![(1, false), (1, true), (1, false)]);

        // After hysteresis expires, tick flushes the leave.
        assert_eq!(policy.del_pmt(&s1_gen2), TablesResult::Ok);
        clock.advance(4999);
        assert_eq!(policy.flush_expired(), 0);
        clock.advance(1);
        assert_eq!(policy.flush_expired(), 1);
        assert_eq!(policy.inner().dels, vec![1, 1]);
    }

    #[test]
    fn lazy_leave_failed_inplace_update_never_orphans_held_pmt() {
        struct ScriptedSink {
            next_add: TablesResult,
            dels: Vec<usize>,
        }
        impl CaSink for ScriptedSink {
            fn add_pmt(&mut self, _: &CaService, _: bool) -> TablesResult {
                self.next_add
            }
            fn del_pmt(&mut self, service: &CaService) -> TablesResult {
                self.dels.push(service.pmt_id);
                TablesResult::Ok
            }
        }

        let clock = ManualPolicyClock::new(0);
        let cfg = CaPolicyConfig {
            lazy_leave_ms: 5000,
            rejoin_debounce_ms: 0,
        };
        let mut policy = PolicySink::with_clock(
            ScriptedSink {
                next_add: TablesResult::Ok,
                dels: Vec::new(),
            },
            cfg,
            clock.clone(),
        );
        let s1 = svc(1, 0, 100, 1);
        assert_eq!(policy.add_pmt(&s1, false), TablesResult::Ok);
        assert_eq!(policy.del_pmt(&s1), TablesResult::Ok);

        // Retry on in-place update keeps held entry pending so expiry still flushes it.
        policy.inner_mut().next_add = TablesResult::Retry;
        let mut changed = svc(1, 0, 100, 1);
        changed.pcr_pid = 0x202;
        assert_eq!(policy.add_pmt(&changed, false), TablesResult::Retry);
        assert_eq!(policy.pending_len(), 1);
        assert!(policy.inner().dels.is_empty());

        // NoRetry on in-place update flushes the held entry immediately.
        policy.inner_mut().next_add = TablesResult::NoRetry;
        assert_eq!(policy.add_pmt(&changed, false), TablesResult::NoRetry);
        assert_eq!(policy.pending_len(), 0);
        assert_eq!(policy.inner().dels, vec![1]);
    }

    #[test]
    fn lazy_leave_evicts_oldest_under_slot_pressure_and_flushes_by_adapter() {
        let clock = ManualPolicyClock::new(0);
        let cfg = CaPolicyConfig {
            lazy_leave_ms: 10_000,
            rejoin_debounce_ms: 0,
        };
        let mut policy = PolicySink::with_clock(CapacitySink::new(1), cfg, clock.clone());
        let s1 = svc(1, 0, 100, 1);
        let s2 = svc(2, 0, 200, 2);

        assert_eq!(policy.add_pmt(&s1, false), TablesResult::Ok);
        assert_eq!(policy.del_pmt(&s1), TablesResult::Ok);
        assert!(policy.inner().dels.is_empty());

        // Capacity is 1: offering s2 hits Retry, immediately evicts s1, and succeeds.
        assert_eq!(policy.add_pmt(&s2, false), TablesResult::Ok);
        assert_eq!(policy.inner().dels, vec![1]);
        assert!(policy.inner().active.contains_key(&2));

        // flush_adapter flushes only the targeted adapter.
        assert_eq!(policy.del_pmt(&s2), TablesResult::Ok);
        assert_eq!(policy.flush_adapter(1), 0);
        assert_eq!(policy.flush_adapter(0), 1);
        assert_eq!(policy.inner().dels, vec![1, 2]);
    }

    #[test]
    fn rejoin_debounce_defers_fresh_add_after_real_leave_but_not_lazy_rescue() {
        let clock = ManualPolicyClock::new(100);
        let cfg = CaPolicyConfig {
            lazy_leave_ms: 0,
            rejoin_debounce_ms: 500,
        };
        let mut policy = PolicySink::with_clock(CapacitySink::new(2), cfg, clock.clone());
        let s1 = svc(1, 0, 100, 1);

        assert_eq!(policy.add_pmt(&s1, false), TablesResult::Ok);
        assert_eq!(policy.del_pmt(&s1), TablesResult::Ok);
        assert_eq!(policy.inner().dels, vec![1]);

        clock.advance(499);
        assert_eq!(policy.add_pmt(&s1, false), TablesResult::Retry);
        assert_eq!(policy.inner().adds.len(), 1);

        clock.advance(1);
        assert_eq!(policy.add_pmt(&s1, false), TablesResult::Ok);
        assert_eq!(policy.inner().adds.len(), 2);
    }

    #[test]
    fn drop_pending_forgets_released_pmt_without_forwarding_del_pmt() {
        let clock = ManualPolicyClock::new(0);
        let cfg = CaPolicyConfig {
            lazy_leave_ms: 5000,
            rejoin_debounce_ms: 0,
        };
        let mut policy = PolicySink::with_clock(CapacitySink::new(2), cfg, clock.clone());
        let s1 = svc(1, 8, 100, 7);

        assert_eq!(policy.add_pmt(&s1, false), TablesResult::Ok);
        assert_eq!(policy.del_pmt(&s1), TablesResult::Ok);
        assert!(!policy.drop_pending(1, 6), "stale generation ignored");
        assert!(policy.drop_pending(1, 7), "matching generation dropped");
        assert_eq!(policy.pending_len(), 0);
        clock.advance(10_000);
        assert_eq!(policy.flush_expired(), 0);
        assert!(policy.inner().dels.is_empty());
    }

    #[test]
    fn scheduler_dispatch_rescues_lazy_leave_and_flushes_on_adapter_clear() {
        use crate::{AdapterConfig, AdapterTuner, Scheduler, TuneError};
        use ms_tuner::{DeliverySystem, TuneParams};
        use std::cell::RefCell;
        use std::rc::Rc;

        struct NoTune;
        impl AdapterTuner for NoTune {
            fn tune(&mut self, _: &TuneParams) -> Result<(), TuneError> {
                Ok(())
            }
        }

        type SinkLog = (Vec<(usize, bool)>, Vec<usize>);

        #[derive(Default)]
        struct LogSink(Rc<RefCell<SinkLog>>);
        impl CaSink for LogSink {
            fn add_pmt(&mut self, service: &CaService, update: bool) -> TablesResult {
                self.0.borrow_mut().0.push((service.pmt_id, update));
                TablesResult::Ok
            }
            fn del_pmt(&mut self, service: &CaService) -> TablesResult {
                self.0.borrow_mut().1.push(service.pmt_id);
                TablesResult::Ok
            }
        }

        let log = Rc::new(RefCell::new((Vec::new(), Vec::new())));
        let clock = ManualPolicyClock::new(0);
        let cfg = CaPolicyConfig {
            lazy_leave_ms: 5000,
            rejoin_debounce_ms: 0,
        };
        let mut sched = Scheduler::new();
        sched.add_adapter(
            0,
            AdapterConfig::new(DeliverySystem::DvbS2),
            Box::new(NoTune),
        );
        let ca_id = sched.add_ca(Box::new(PolicySink::with_clock(
            LogSink(Rc::clone(&log)),
            cfg,
            clock.clone(),
        )));
        sched.init_ca_for_adapter(0, ca_id);

        let pmt_id = sched.pmt_add(0, 100, 0x100);
        sched.pmt_add_caid(pmt_id, 0x0B00, 0x500, &[]);
        sched.pmt_add_stream_pid(pmt_id, 0x101, 2, false, true);
        sched.pmt_add_active_pmt(0, pmt_id);
        sched.start_pmt(pmt_id);
        sched.send_pmt_to_cas(0, pmt_id);
        assert_eq!(log.borrow().0, vec![(pmt_id as usize, false)]);

        // Stop and quickly restart on the same mux: rescued with 0 del_pmt and 0 new add_pmt.
        sched.stop_pmt(pmt_id);
        assert!(log.borrow().1.is_empty(), "leave held by policy");
        clock.advance(2000);
        sched.start_pmt(pmt_id);
        sched.send_pmt_to_cas(0, pmt_id);
        assert_eq!(log.borrow().0, vec![(pmt_id as usize, false)]);
        assert!(log.borrow().1.is_empty());

        // Retune/clear adapter immediately flushes deferred leaves for that adapter.
        sched.stop_pmt(pmt_id);
        assert!(log.borrow().1.is_empty());
        sched.clear_pmt_for_adapter(0);
        assert_eq!(log.borrow().1, vec![pmt_id as usize]);
    }

    #[test]
    fn evict_prefers_caid_overlap_and_respects_cross_adapter_and_bypass() {
        let clock = ManualPolicyClock::new(0);
        let cfg = CaPolicyConfig {
            lazy_leave_ms: 10_000,
            rejoin_debounce_ms: 500,
        };
        let mut s_0b00 = svc(1, 0, 100, 1);
        s_0b00.ca[0].caid = 0x0B00;
        let mut s_0500 = svc(2, 1, 200, 1);
        s_0500.ca[0].caid = 0x0500;
        let mut s_new_0500 = svc(3, 0, 300, 1);
        s_new_0500.ca[0].caid = 0x0500;

        // Cross-adapter eviction prefers overlapping CAID 0x0500 over older 0x0B00 on same adapter.
        let mut pooled = PolicySink::with_clock(CapacitySink::new(2), cfg, clock.clone())
            .with_cross_adapter_evict(true);
        assert_eq!(pooled.add_pmt(&s_0b00, false), TablesResult::Ok);
        assert_eq!(pooled.add_pmt(&s_0500, false), TablesResult::Ok);
        assert_eq!(pooled.del_pmt(&s_0b00), TablesResult::Ok);
        assert_eq!(pooled.del_pmt(&s_0500), TablesResult::Ok);
        assert_eq!(pooled.add_pmt(&s_new_0500, false), TablesResult::Ok);
        assert_eq!(pooled.inner().dels, vec![2]);

        // Same-adapter-only eviction never disturbs another adapter's CAM.
        let mut per_ad = PolicySink::with_clock(CapacitySink::new(1), cfg, clock.clone())
            .with_cross_adapter_evict(false);
        assert_eq!(per_ad.add_pmt(&s_0b00, false), TablesResult::Ok);
        assert_eq!(per_ad.del_pmt(&s_0b00), TablesResult::Ok);
        assert_eq!(per_ad.add_pmt(&s_0500, false), TablesResult::Retry);
        assert!(per_ad.inner().dels.is_empty());

        // Bypassed adapters (e.g. DDCI CI adapters) pass add/del directly through.
        let mut bypassed =
            PolicySink::with_clock(CapacitySink::new(2), cfg, clock).with_bypass(|aid| aid == 8);
        let ci_svc = svc(4, 8, 400, 1);
        assert_eq!(bypassed.add_pmt(&ci_svc, false), TablesResult::Ok);
        assert_eq!(bypassed.del_pmt(&ci_svc), TablesResult::Ok);
        assert_eq!(bypassed.pending_len(), 0);
        assert_eq!(bypassed.inner().dels, vec![4]);
        assert_eq!(bypassed.add_pmt(&ci_svc, false), TablesResult::Ok);
    }

    #[test]
    fn close_adapter_for_stream_flushes_stopped_pmt_deferred_leave() {
        use crate::{AdapterConfig, AdapterTuner, Scheduler, TuneError};
        use ms_tuner::{DeliverySystem, TuneParams};
        use std::cell::RefCell;
        use std::rc::Rc;

        struct NoTune;
        impl AdapterTuner for NoTune {
            fn tune(&mut self, _: &TuneParams) -> Result<(), TuneError> {
                Ok(())
            }
        }

        #[derive(Default)]
        struct LogSink(Rc<RefCell<Vec<usize>>>);
        impl CaSink for LogSink {
            fn add_pmt(&mut self, _: &CaService, _: bool) -> TablesResult {
                TablesResult::Ok
            }
            fn del_pmt(&mut self, service: &CaService) -> TablesResult {
                self.0.borrow_mut().push(service.pmt_id);
                TablesResult::Ok
            }
        }

        let dels = Rc::new(RefCell::new(Vec::new()));
        let cfg = CaPolicyConfig {
            lazy_leave_ms: 10_000,
            rejoin_debounce_ms: 0,
        };
        let mut sched = Scheduler::new();
        sched.add_adapter(
            0,
            AdapterConfig::new(DeliverySystem::DvbS2),
            Box::new(NoTune),
        );
        let ca_id = sched.add_ca(Box::new(PolicySink::with_clock(
            LogSink(Rc::clone(&dels)),
            cfg,
            ManualPolicyClock::new(0),
        )));
        sched.init_ca_for_adapter(0, ca_id);
        assert!(sched.set_adapter_for_stream(0, 0));
        assert!(sched.mark_pid_add(0, 0, 0x101) >= 0);
        sched.update_adapter_pids(0);

        let pmt_id = sched.pmt_add(0, 100, 0x100);
        sched.pmt_add_caid(pmt_id, 0x0B00, 0x500, &[]);
        sched.pmt_add_stream_pid(pmt_id, 0x101, 2, false, true);
        sched.pmt_add_active_pmt(0, pmt_id);
        sched.start_pmt(pmt_id);
        sched.send_pmt_to_cas(0, pmt_id);
        assert_ne!(sched.pmt(pmt_id).unwrap().ca_mask, 0);
        assert!(dels.borrow().is_empty());

        // Closing the last stream stops the PMT during update_pids and flushes the leave before standby.
        sched.close_adapter_for_stream(0, 0);
        assert_eq!(*dels.borrow(), vec![pmt_id as usize]);
    }

    #[test]
    fn close_dev_flushes_pending_leave_before_closing_inner() {
        use std::cell::RefCell;
        use std::rc::Rc;

        #[derive(Debug, PartialEq, Eq)]
        enum Ev {
            Del(usize),
            CloseDev(usize),
        }

        struct OrderedSink(Rc<RefCell<Vec<Ev>>>);
        impl CaSink for OrderedSink {
            fn add_pmt(&mut self, _: &CaService, _: bool) -> TablesResult {
                TablesResult::Ok
            }
            fn del_pmt(&mut self, service: &CaService) -> TablesResult {
                self.0.borrow_mut().push(Ev::Del(service.pmt_id));
                TablesResult::Ok
            }
            fn close_dev(&mut self, aid: usize) {
                self.0.borrow_mut().push(Ev::CloseDev(aid));
            }
        }

        let events = Rc::new(RefCell::new(Vec::new()));
        let cfg = CaPolicyConfig {
            lazy_leave_ms: 10_000,
            rejoin_debounce_ms: 0,
        };
        let mut policy = PolicySink::with_clock(
            OrderedSink(Rc::clone(&events)),
            cfg,
            ManualPolicyClock::new(0),
        );
        let service = svc(7, 2, 700, 1);
        assert_eq!(policy.add_pmt(&service, false), TablesResult::Ok);
        assert_eq!(policy.del_pmt(&service), TablesResult::Ok);
        assert!(events.borrow().is_empty());

        policy.close_dev(2);
        assert_eq!(*events.borrow(), vec![Ev::Del(7), Ev::CloseDev(2)]);
        assert_eq!(policy.pending_len(), 0);
    }
}
