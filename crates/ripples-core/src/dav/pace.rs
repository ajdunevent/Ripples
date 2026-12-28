use std::cell::RefCell;
use std::collections::HashMap;
use std::future::poll_fn;
use std::rc::Rc;
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};

const MIN: usize = 3;
pub const MAX: usize = 12;
const START: usize = 6;
const STEP: usize = 3;
const QUICK: Duration = Duration::from_millis(1000);
const SLOW: Duration = Duration::from_millis(2500);
const AFTER_OVERLOAD: Duration = Duration::from_secs(60);

/// How many small requests one server gets at the same time, from every connection together.
/// Follows how long the server takes to answer.
#[derive(Default)]
pub struct Pace(RefCell<Inner>);

struct Inner {
    limit: usize,
    running: usize,
    answers: Vec<Duration>,
    /// Answers to requests sent before this belong to the previous limit.
    since: Instant,
    overloaded: Option<Instant>,
    waiting: Vec<Waker>,
}

impl Default for Inner {
    fn default() -> Self {
        Inner { limit: START, running: 0, answers: Vec::new(), since: Instant::now(), overloaded: None, waiting: Vec::new() }
    }
}

pub struct Slot(Rc<Pace>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0 .0.borrow_mut().running -= 1;
        self.0.wake();
    }
}

impl Pace {
    pub fn of_server(url: &str) -> Rc<Pace> {
        thread_local!(static SERVERS: RefCell<HashMap<String, Rc<Pace>>> = RefCell::default());
        let server = url.splitn(4, '/').take(3).collect::<Vec<_>>().join("/").to_lowercase();
        SERVERS.with(|s| s.borrow_mut().entry(server).or_default().clone())
    }

    pub fn limit(&self) -> usize {
        self.0.borrow().limit
    }

    pub async fn slot(self: &Rc<Self>) -> Slot {
        poll_fn(|cx| {
            let mut i = self.0.borrow_mut();
            if i.running < i.limit {
                i.running += 1;
                Poll::Ready(())
            } else {
                i.waiting.push(cx.waker().clone());
                Poll::Pending
            }
        })
        .await;
        Slot(self.clone())
    }

    fn wake(&self) {
        let waiting = std::mem::take(&mut self.0.borrow_mut().waiting);
        waiting.into_iter().for_each(Waker::wake);
    }

    pub fn answered(&self, sent: Instant, took: Duration) {
        let mut i = self.0.borrow_mut();
        if i.running < i.limit || sent < i.since {
            return;
        }
        i.answers.push(took);
        if i.answers.len() < 2 * i.limit {
            return;
        }
        i.answers.sort();
        let median = i.answers[i.answers.len() / 2];
        i.answers.clear();
        let limit = i.limit;
        let calm = i.overloaded.is_none_or(|t| t.elapsed() >= AFTER_OVERLOAD);
        if median > SLOW {
            i.set((limit - STEP).max(MIN));
        } else if median < QUICK && calm {
            i.set((limit + STEP).min(MAX));
        }
        drop(i);
        self.wake();
    }

    pub fn overloaded(&self) {
        let mut i = self.0.borrow_mut();
        i.overloaded = Some(Instant::now());
        i.set(MIN);
    }
}

impl Inner {
    fn set(&mut self, limit: usize) {
        if limit != self.limit {
            self.limit = limit;
            self.since = Instant::now();
            self.answers.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    fn fill(p: &Rc<Pace>) -> Vec<Slot> {
        std::iter::from_fn(|| p.slot().now_or_never()).collect()
    }

    fn answer(p: &Rc<Pace>, ms: u64) {
        let slots = fill(p);
        for _ in 0..2 * slots.len() {
            p.answered(Instant::now(), Duration::from_millis(ms));
        }
    }

    #[test]
    fn follows_the_server() {
        let p = Rc::new(Pace::default());
        assert_eq!(fill(&p).len(), START);
        for want in [9, 12, 12] {
            answer(&p, 100);
            assert_eq!(p.limit(), want);
        }
        answer(&p, 1500);
        assert_eq!(p.limit(), 12);
        for want in [9, 6, 3, 3] {
            answer(&p, 4000);
            assert_eq!(p.limit(), want);
        }
    }

    #[test]
    fn a_few_requests_change_nothing() {
        let p = Rc::new(Pace::default());
        let _one = p.slot().now_or_never();
        for _ in 0..100 {
            p.answered(Instant::now(), Duration::from_millis(5));
        }
        assert_eq!(p.limit(), START);
    }

    #[test]
    fn overload_drops_to_the_minimum() {
        let p = Rc::new(Pace::default());
        let slots = fill(&p);
        p.overloaded();
        drop(slots);
        assert_eq!(fill(&p).len(), MIN);
        answer(&p, 100);
        assert_eq!(p.limit(), MIN);
    }

    #[test]
    fn answers_from_before_a_change_are_ignored() {
        let p = Rc::new(Pace::default());
        let before = Instant::now();
        std::thread::sleep(Duration::from_millis(2));
        answer(&p, 100);
        let _slots = fill(&p);
        for _ in 0..100 {
            p.answered(before, Duration::from_millis(9000));
        }
        assert_eq!(p.limit(), 9);
    }

    #[test]
    fn shared_by_server() {
        assert!(Rc::ptr_eq(&Pace::of_server("https://a.example/remote.php/dav"), &Pace::of_server("https://A.example")));
        assert!(!Rc::ptr_eq(&Pace::of_server("https://a.example/x"), &Pace::of_server("https://a.example:444/x")));
    }
}
