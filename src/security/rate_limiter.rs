//! Sliding-window per-IP rate limiter with bounded memory.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug)]
struct LimiterState {
    requests: HashMap<String, Vec<Instant>>,
    request_order: VecDeque<String>,
    last_rejection_log: HashMap<String, Instant>,
    rejection_order: VecDeque<String>,
}

impl LimiterState {
    fn new() -> Self {
        Self {
            requests: HashMap::new(),
            request_order: VecDeque::new(),
            last_rejection_log: HashMap::new(),
            rejection_order: VecDeque::new(),
        }
    }
}

#[derive(Debug)]
pub struct RateLimiter {
    max_requests: AtomicUsize,
    window: Duration,
    max_tracked_ips: usize,
    state: Mutex<LimiterState>,
}

impl RateLimiter {
    pub fn new(max_requests: usize, window_seconds: u64, max_tracked_ips: usize) -> Self {
        Self {
            max_requests: AtomicUsize::new(max_requests.max(1)),
            window: Duration::from_secs(window_seconds),
            max_tracked_ips: max_tracked_ips.max(1),
            state: Mutex::new(LimiterState::new()),
        }
    }

    /// Hot-update the per-window request cap at runtime.
    pub fn set_max_requests(&self, max_requests: usize) {
        self.max_requests
            .store(max_requests.clamp(1, 10_000), Ordering::Release);
    }

    pub fn is_allowed(&self, ip: &str) -> bool {
        let now = Instant::now();
        let mut guard = self.state.lock().expect("rate limiter lock poisoned");

        if !guard.requests.contains_key(ip) {
            if guard.requests.len() >= self.max_tracked_ips {
                while let Some(evicted_ip) = guard.request_order.pop_front() {
                    if guard.requests.remove(&evicted_ip).is_some() {
                        guard.last_rejection_log.remove(&evicted_ip);
                        break;
                    }
                }
            }
            guard.requests.insert(ip.to_string(), Vec::new());
            guard.request_order.push_back(ip.to_string());
        } else {
            touch_order(&mut guard.request_order, ip);
        }

        let window = self.window;
        let max_requests = self.max_requests.load(Ordering::Acquire);
        let timestamps = guard.requests.get_mut(ip).expect("ip just inserted");
        timestamps.retain(|ts| now.saturating_duration_since(*ts) < window);

        if timestamps.len() >= max_requests {
            return false;
        }

        timestamps.push(now);
        true
    }

    /// Throttle repeated security event logs when an IP continues hitting the limit.
    pub fn should_log_rejection(&self, ip: &str, interval_seconds: u64) -> bool {
        let now = Instant::now();
        let interval = Duration::from_secs(interval_seconds);
        let mut guard = self.state.lock().expect("rate limiter lock poisoned");

        if let Some(last_logged) = guard.last_rejection_log.get(ip) {
            if now.saturating_duration_since(*last_logged) < interval {
                return false;
            }
        }

        if !guard.last_rejection_log.contains_key(ip)
            && guard.last_rejection_log.len() >= self.max_tracked_ips
        {
            while let Some(evicted) = guard.rejection_order.pop_front() {
                if guard.last_rejection_log.remove(&evicted).is_some() {
                    break;
                }
            }
        }

        guard.last_rejection_log.insert(ip.to_string(), now);
        touch_order(&mut guard.rejection_order, ip);
        true
    }
}

fn touch_order(order: &mut VecDeque<String>, ip: &str) {
    if let Some(pos) = order.iter().position(|existing| existing == ip) {
        order.remove(pos);
    }
    order.push_back(ip.to_string());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_max_requests_and_evicts_oldest_ip() {
        let limiter = RateLimiter::new(2, 60, 2);

        assert!(limiter.is_allowed("1.1.1.1"));
        assert!(limiter.is_allowed("1.1.1.1"));
        assert!(!limiter.is_allowed("1.1.1.1"));

        // Touch second and third IPs so 1.1.1.1 gets evicted (capacity=2)
        assert!(limiter.is_allowed("2.2.2.2"));
        assert!(limiter.is_allowed("3.3.3.3"));

        // Evicted IP starts fresh again
        assert!(limiter.is_allowed("1.1.1.1"));
    }

    #[test]
    fn throttles_rejection_logs() {
        let limiter = RateLimiter::new(1, 60, 10);
        assert!(limiter.should_log_rejection("1.1.1.1", 10));
        assert!(!limiter.should_log_rejection("1.1.1.1", 10));
    }
}
