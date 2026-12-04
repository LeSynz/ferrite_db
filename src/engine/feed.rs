use std::collections::VecDeque;
use std::sync::atomic::{ AtomicBool, AtomicU64, Ordering };
use std::sync::{ Arc, Condvar, Mutex, MutexGuard };
use std::time::{ Duration, Instant };

use crate::document::document::Document;
use crate::document::value::Value;
use crate::error::Error;
use crate::query::aggregate::document_cost;
use crate::query::update::now as now_ms;

const RING: usize = 10_000;
const QUEUE: usize = 10_000;
// of events in the ring of a database and in the queue of a watcher, and the most one write puts in documents
const BYTES: usize = 64 << 20;

// how long changes are still kept after the last watcher is gone, so it can come back with its token
const LINGER: Duration = Duration::from_secs(60);

// two feeds made in the same millisecond still get different runs
static RUNS: AtomicU64 = AtomicU64::new(0);

pub struct Event {
    pub seq: u64,
    pub doc: Document,
    // what it takes in memory, set when it is published
    size: usize,
}

// the changes of one database in the order of its log, kept only while someone watches
pub struct Feed {
    name: String,
    run: u64,
    ring_max: usize,
    queue_max: usize,
    bytes_max: usize,
    linger: Duration,
    // read by every writer, so not behind the lock
    on: AtomicBool,
    inner: Mutex<Inner>,
}

struct Inner {
    next: u64,
    ring: VecDeque<Arc<Event>>,
    ring_bytes: usize,
    watchers: Vec<Arc<Watcher>>,
    keep_until: Instant,
    closed: Option<Error>,
}

struct Watcher {
    max: usize,
    max_bytes: usize,
    queue: Mutex<Queue>,
    ready: Condvar,
}

struct Queue {
    events: VecDeque<Arc<Event>>,
    bytes: usize,
    end: Option<Error>,
}

pub struct Subscription {
    feed: Arc<Feed>,
    watcher: Arc<Watcher>,
    token: String,
}

pub enum Wait {
    Events(Vec<Arc<Event>>),
    Quiet,
    Ended(Error),
}

fn locked<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Feed {
    pub fn new(name: &str) -> Feed {
        Feed::with_limits(name, RING, QUEUE, BYTES, LINGER)
    }

    pub fn with_limits(
        name: &str,
        ring_max: usize,
        queue_max: usize,
        bytes_max: usize,
        linger: Duration
    ) -> Feed {
        let count = RUNS.fetch_add(1, Ordering::Relaxed);
        Feed {
            name: name.to_string(),
            run: ((now_ms() as u64) << 8) | (count & 0xff),
            ring_max,
            queue_max,
            bytes_max,
            linger,
            on: AtomicBool::new(false),
            inner: Mutex::new(Inner {
                next: 1,
                ring: VecDeque::new(),
                ring_bytes: 0,
                watchers: Vec::new(),
                keep_until: Instant::now(),
                closed: None,
            }),
        }
    }

    pub fn recording_all(name: &str) -> Feed {
        let feed = Feed::new(name);
        feed.on.store(true, Ordering::Relaxed);
        feed
    }

    // writers ask this first and build no events when it is false
    pub fn recording(&self) -> bool {
        self.on.load(Ordering::Relaxed)
    }

    pub fn event(
        &self,
        op: &str,
        coll: Option<&str>,
        id: Option<Value>,
        doc: Option<Document>
    ) -> Event {
        let mut fields = Document::new();
        fields.fields.insert("op", Value::String(op.to_string()));
        fields.fields.insert("db", Value::String(self.name.clone()));
        if let Some(coll) = coll {
            fields.fields.insert("coll", Value::String(coll.to_string()));
        }
        if let Some(id) = id {
            fields.fields.insert("id", id);
        }
        if let Some(doc) = doc {
            fields.fields.insert("doc", Value::Document(doc));
        }
        Event { seq: 0, doc: fields, size: 0 }
    }

    // how many bytes of documents one write may put in its events, half of what a queue holds so the rest has room
    pub fn body_budget(&self) -> usize {
        self.bytes_max / 2
    }

    // the document goes in while the budget lasts, after that the event says it was left out
    pub fn event_with_body(
        &self,
        op: &str,
        coll: Option<&str>,
        id: Option<Value>,
        doc: &Document,
        left: &mut usize
    ) -> Event {
        let cost = document_cost(doc);
        if cost > *left {
            let mut event = self.event(op, coll, id, None);
            event.doc.fields.insert("truncated", Value::Bool(true));
            return event;
        }
        *left -= cost;
        self.event(op, coll, id, Some(doc.clone()))
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        locked(&self.inner)
    }

    fn token_for(&self, seq: u64) -> String {
        format!("{:x}.{}", self.run, seq)
    }

    #[cfg(test)]
    pub fn token(&self) -> String {
        self.token_for(self.lock().next - 1)
    }

    fn parse(&self, text: &str) -> Result<u64, Error> {
        let parsed = text
            .split_once('.')
            .and_then(|(run, seq)| Some((u64::from_str_radix(run, 16).ok()?, seq.parse().ok()?)));
        let Some((run, seq)) = parsed else {
            return Err(Error::bad_request("resumeAfter is not a token from a watch"));
        };
        if run != self.run {
            return Err(
                Error::invalid(
                    "that token is from another database or from before the last restart, tokens do not survive a restart"
                )
            );
        }
        Ok(seq)
    }

    // called with the log locked and the entries in it, so this order is the log's
    pub fn publish(&self, events: Vec<Event>) {
        self.publish_with(|| events);
    }

    // `build` runs with the feed locked and only if someone is watching, so a watcher that starts during a write either sees its events or starts after them
    pub fn publish_with(&self, build: impl FnOnce() -> Vec<Event>) {
        if !self.recording() {
            return;
        }
        let mut inner = self.lock();
        if inner.closed.is_some() || !self.recording() {
            return;
        }
        if inner.watchers.is_empty() && Instant::now() >= inner.keep_until {
            // the jump in numbers keeps an older token from passing for one with nothing missed
            self.on.store(false, Ordering::Relaxed);
            inner.ring.clear();
            inner.ring_bytes = 0;
            inner.next += 1;
            return;
        }
        let mut ended = false;
        for mut event in build() {
            event.seq = inner.next;
            inner.next += 1;
            event.doc.fields.insert("token", Value::String(self.token_for(event.seq)));
            event.size = document_cost(&event.doc);
            let event = Arc::new(event);
            inner.ring_bytes += event.size;
            inner.ring.push_back(event.clone());
            while
                inner.ring.len() > self.ring_max ||
                (inner.ring_bytes > self.bytes_max && inner.ring.len() > 1)
            {
                if let Some(old) = inner.ring.pop_front() {
                    inner.ring_bytes -= old.size;
                }
            }
            for watcher in &inner.watchers {
                ended |= !watcher.push(&event);
            }
        }
        if ended {
            inner.watchers.retain(|watcher| !watcher.is_over());
            if inner.watchers.is_empty() {
                inner.keep_until = Instant::now() + self.linger;
            }
        }
    }

    // from now on, or from the change after `after`
    pub fn watch(self: &Arc<Feed>, after: Option<&str>) -> Result<Subscription, Error> {
        let resume = after.map(|text| self.parse(text)).transpose()?;
        let mut inner = self.lock();
        if let Some(reason) = &inner.closed {
            return Err(reason.clone());
        }
        let watcher = Arc::new(Watcher::new(self.queue_max, self.bytes_max));
        if let Some(seq) = resume {
            let oldest = inner.ring.front().map_or(inner.next, |event| event.seq);
            if seq >= inner.next {
                return Err(Error::invalid("that token is newer than any change made so far"));
            }
            if seq.saturating_add(1) < oldest {
                return Err(
                    Error::invalid("that token is older than the changes the server still keeps")
                );
            }
            let mut queue = locked(&watcher.queue);
            for event in inner.ring.iter().filter(|event| event.seq > seq) {
                queue.bytes += event.size;
                queue.events.push_back(event.clone());
            }
        }
        inner.watchers.push(watcher.clone());
        self.on.store(true, Ordering::Relaxed);
        let token = self.token_for(inner.next - 1);
        Ok(Subscription { feed: self.clone(), watcher, token })
    }

    pub fn close(&self, reason: Error) {
        let mut inner = self.lock();
        for watcher in inner.watchers.drain(..) {
            watcher.end(reason.clone());
        }
        inner.ring.clear();
        inner.ring_bytes = 0;
        inner.closed = Some(reason);
        self.on.store(false, Ordering::Relaxed);
    }
}

impl Watcher {
    fn new(max: usize, max_bytes: usize) -> Watcher {
        Watcher {
            max,
            max_bytes,
            queue: Mutex::new(Queue { events: VecDeque::new(), bytes: 0, end: None }),
            ready: Condvar::new(),
        }
    }

    // never waits: a full queue ends the watch instead, so a slow client can't hold up a writer. False if it is over
    fn push(&self, event: &Arc<Event>) -> bool {
        let mut queue = locked(&self.queue);
        if queue.end.is_some() {
            return false;
        }
        let heavy = !queue.events.is_empty() && queue.bytes + event.size > self.max_bytes;
        if queue.events.len() >= self.max || heavy {
            queue.events.clear();
            queue.bytes = 0;
            queue.end = Some(
                Error::limit(
                    "this watch fell behind and was closed, watch again from the last token you saw"
                )
            );
            self.ready.notify_one();
            return false;
        }
        let asleep = queue.events.is_empty();
        queue.bytes += event.size;
        queue.events.push_back(event.clone());
        if asleep {
            self.ready.notify_one();
        }
        true
    }

    fn end(&self, reason: Error) {
        let mut queue = locked(&self.queue);
        if queue.end.is_none() {
            queue.end = Some(reason);
        }
        self.ready.notify_one();
    }

    fn is_over(&self) -> bool {
        locked(&self.queue).end.is_some()
    }
}

impl Subscription {
    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn wait(&self, timeout: Duration) -> Wait {
        let mut queue = locked(&self.watcher.queue);
        if queue.events.is_empty() && queue.end.is_none() && !timeout.is_zero() {
            queue = self.watcher.ready
                .wait_timeout(queue, timeout)
                .unwrap_or_else(|poisoned| poisoned.into_inner()).0;
        }
        if !queue.events.is_empty() {
            queue.bytes = 0;
            return Wait::Events(queue.events.drain(..).collect());
        }
        match &queue.end {
            Some(reason) => Wait::Ended(reason.clone()),
            None => Wait::Quiet,
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut inner = self.feed.lock();
        inner.watchers.retain(|watcher| !Arc::ptr_eq(watcher, &self.watcher));
        if inner.watchers.is_empty() {
            inner.keep_until = Instant::now() + self.feed.linger;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    fn feed() -> Arc<Feed> {
        Arc::new(Feed::with_limits("shop", 100, 100, BYTES, Duration::from_secs(3600)))
    }

    fn change(feed: &Feed, n: i64) -> Event {
        feed.event("insert", Some("c"), Some(Value::Int(n)), None)
    }

    fn publish(feed: &Feed, numbers: &[i64]) {
        feed.publish(
            numbers
                .iter()
                .map(|n| change(feed, *n))
                .collect()
        );
    }

    fn taken(subscription: &Subscription) -> Vec<Arc<Event>> {
        match subscription.wait(Duration::ZERO) {
            Wait::Events(events) => events,
            _ => Vec::new(),
        }
    }

    fn numbers(events: &[Arc<Event>]) -> Vec<i64> {
        events
            .iter()
            .map(|event| {
                match event.doc.fields.get("id") {
                    Some(Value::Int(n)) => *n,
                    _ => panic!("no id"),
                }
            })
            .collect()
    }

    fn token_of(event: &Event) -> String {
        match event.doc.fields.get("token") {
            Some(Value::String(token)) => token.clone(),
            _ => panic!("no token"),
        }
    }

    #[test]
    fn events_get_numbers_and_tokens_in_the_order_they_are_published() {
        let feed = feed();
        let subscription = feed.watch(None).unwrap();
        publish(&feed, &[1, 2]);
        publish(&feed, &[3]);

        let events = taken(&subscription);
        assert_eq!(numbers(&events), [1, 2, 3]);
        let seqs: Vec<u64> = events.iter().map(|event| event.seq).collect();
        assert!(seqs.windows(2).all(|pair| pair[1] == pair[0] + 1), "{:?}", seqs);
        assert_eq!(token_of(&events[2]), feed.token());
        assert!(token_of(&events[0]) != token_of(&events[1]));
        assert!(taken(&subscription).is_empty());
    }

    #[test]
    fn an_event_says_what_changed_in_which_database_and_collection() {
        let feed = feed();
        let subscription = feed.watch(None).unwrap();
        let doc = Document::from_pairs(vec![("a", Value::Int(1))]);
        feed.publish(vec![feed.event("update", Some("c"), Some(Value::Int(9)), Some(doc))]);
        feed.publish(vec![feed.event("dropDatabase", None, None, None)]);

        let events = taken(&subscription);
        let fields = &events[0].doc.fields;
        assert!(fields.get("op") == Some(&Value::String(String::from("update"))));
        assert!(fields.get("db") == Some(&Value::String(String::from("shop"))));
        assert!(fields.get("coll") == Some(&Value::String(String::from("c"))));
        assert!(fields.get("id") == Some(&Value::Int(9)));
        assert!(matches!(fields.get("doc"), Some(Value::Document(_))));
        assert!(fields.get("token").is_some());
        let last = &events[1].doc.fields;
        for name in ["coll", "id", "doc"] {
            assert!(last.get(name).is_none());
        }
    }

    #[test]
    fn a_new_watcher_starts_after_what_was_already_there() {
        let feed = feed();
        let first = feed.watch(None).unwrap();
        publish(&feed, &[1, 2]);
        let second = feed.watch(None).unwrap();
        assert!(taken(&second).is_empty());
        assert_eq!(second.token(), feed.token());
        publish(&feed, &[3]);
        assert_eq!(numbers(&taken(&first)), [1, 2, 3]);
        assert_eq!(numbers(&taken(&second)), [3]);
    }

    #[test]
    fn resuming_replays_the_changes_after_the_token() {
        let feed = feed();
        let first = feed.watch(None).unwrap();
        publish(&feed, &[1, 2, 3, 4]);
        let seen = taken(&first);

        let second = feed.watch(Some(&token_of(&seen[1]))).unwrap();
        assert_eq!(numbers(&taken(&second)), [3, 4]);
        publish(&feed, &[5]);
        assert_eq!(numbers(&taken(&second)), [5]);

        let latest = feed.watch(Some(&feed.token())).unwrap();
        assert!(taken(&latest).is_empty());
        let start = feed.watch(Some(first.token())).unwrap();
        assert_eq!(numbers(&taken(&start)), [1, 2, 3, 4, 5]);
    }

    #[test]
    fn a_token_older_than_the_ring_is_refused_and_the_oldest_one_that_still_works_is_not() {
        let feed = Arc::new(Feed::with_limits("shop", 3, 100, BYTES, Duration::from_secs(3600)));
        let first = feed.watch(None).unwrap();
        publish(&feed, &[1, 2, 3, 4, 5]);
        let seen = taken(&first);

        let error = feed.watch(Some(&token_of(&seen[0]))).err().unwrap();
        assert_eq!(error.code(), "invalid");
        assert!(error.message().contains("older"), "{}", error);
        let error = feed.watch(Some(first.token())).err().unwrap();
        assert!(error.message().contains("older"), "{}", error);

        let second = feed.watch(Some(&token_of(&seen[1]))).unwrap();
        assert_eq!(numbers(&taken(&second)), [3, 4, 5]);
    }

    #[test]
    fn a_token_that_is_not_ours_or_comes_from_the_future_is_refused() {
        let feed = feed();
        let other = Arc::new(Feed::new("shop"));
        let subscription = other.watch(None).unwrap();
        publish(&other, &[1]);
        let foreign = token_of(&taken(&subscription)[0]);

        let error = feed.watch(Some(&foreign)).err().unwrap();
        assert_eq!(error.code(), "invalid");
        assert!(error.message().contains("restart"), "{}", error);
        for text in ["", "nonsense", "1", "1.", ".1", "zz.1", "1.-1", "1.1.1"] {
            let error = feed.watch(Some(text)).err().unwrap();
            assert_eq!(error.code(), "bad_request", "{:?}", text);
        }

        let ahead = feed.token_for(50);
        let error = feed.watch(Some(&ahead)).err().unwrap();
        assert!(error.message().contains("newer"), "{}", error);
        let huge = feed.token_for(u64::MAX);
        assert!(feed.watch(Some(&huge)).is_err());
    }

    #[test]
    fn a_watcher_that_falls_behind_is_ended_and_the_others_are_not() {
        let feed = Arc::new(Feed::with_limits("shop", 100, 2, BYTES, Duration::from_secs(3600)));
        let slow = feed.watch(None).unwrap();
        let quick = feed.watch(None).unwrap();
        publish(&feed, &[1, 2]);
        assert_eq!(numbers(&taken(&quick)), [1, 2]);
        publish(&feed, &[3]);
        publish(&feed, &[4]);

        match slow.wait(Duration::ZERO) {
            Wait::Ended(error) => {
                assert_eq!(error.code(), "limit");
                assert!(error.message().contains("behind"), "{}", error);
            }
            _ => panic!("the slow watcher was not ended"),
        }
        assert_eq!(numbers(&taken(&quick)), [3, 4]);
        assert!(matches!(slow.wait(Duration::ZERO), Wait::Ended(_)));
    }

    fn heavy(feed: &Feed, n: i64) -> Event {
        let text = Value::String("x".repeat(1000));
        let doc = Document::from_pairs(vec![("text", text)]);
        feed.event("insert", Some("c"), Some(Value::Int(n)), Some(doc))
    }

    // room for two heavy events and a little more
    fn two_heavy() -> Arc<Feed> {
        let one = document_cost(&heavy(&feed(), 0).doc);
        Arc::new(Feed::with_limits("shop", 100, 100, one * 5 / 2, Duration::from_secs(3600)))
    }

    #[test]
    fn the_ring_keeps_events_up_to_a_number_of_bytes() {
        let feed = two_heavy();
        let first = feed.watch(None).unwrap();
        for n in 1..=5 {
            feed.publish(vec![heavy(&feed, n)]);
            taken(&first);
        }
        let seen = feed.watch(Some(first.token())).err().unwrap();
        assert!(seen.message().contains("older"), "{}", seen);
        let from_third = feed.watch(Some(&feed.token_for(3))).unwrap();
        assert_eq!(numbers(&taken(&from_third)), [4, 5]);
        let from_second = feed.watch(Some(&feed.token_for(2))).err().unwrap();
        assert!(from_second.message().contains("older"), "{}", from_second);
    }

    #[test]
    fn a_watcher_with_too_many_bytes_waiting_is_ended() {
        let feed = two_heavy();
        let slow = feed.watch(None).unwrap();
        feed.publish(vec![heavy(&feed, 1), heavy(&feed, 2)]);
        assert_eq!(taken(&slow).len(), 2);
        feed.publish(vec![heavy(&feed, 3), heavy(&feed, 4), heavy(&feed, 5)]);
        match slow.wait(Duration::ZERO) {
            Wait::Ended(error) => assert!(error.message().contains("behind"), "{}", error),
            _ => panic!("the watcher was not ended"),
        }
    }

    #[test]
    fn a_document_past_the_budget_is_left_out_of_its_event() {
        let feed = feed();
        let doc = Document::from_pairs(vec![("text", Value::String("x".repeat(1000)))]);
        let cost = document_cost(&doc);
        let mut left = cost + cost / 2;
        let first = feed.event_with_body("insert", Some("c"), None, &doc, &mut left);
        let second = feed.event_with_body("insert", Some("c"), None, &doc, &mut left);
        assert!(first.doc.fields.contains_key("doc") && !first.doc.fields.contains_key("truncated"));
        assert!(!second.doc.fields.contains_key("doc"));
        assert!(second.doc.fields.get("truncated") == Some(&Value::Bool(true)));
        assert!(second.doc.fields.get("op") == Some(&Value::String(String::from("insert"))));
    }

    #[test]
    fn events_are_built_with_the_feed_locked_so_a_watcher_starts_before_or_after_them() {
        let feed = Arc::new(Feed::with_limits("shop", 100, 100, BYTES, Duration::from_secs(3600)));
        let first = feed.watch(None).unwrap();
        let (started, done) = std::sync::mpsc::channel();
        let mut starter = None;
        feed.publish_with(|| {
            let other = feed.clone();
            starter = Some(
                thread::spawn(move || {
                    let subscription = other.watch(None).unwrap();
                    started.send(()).unwrap();
                    subscription
                })
            );
            thread::sleep(Duration::from_millis(100));
            assert!(done.try_recv().is_err(), "a watcher started while the events were built");
            vec![change(&feed, 1)]
        });
        let late = starter.unwrap().join().unwrap();
        assert_eq!(numbers(&taken(&first)), [1]);
        assert!(taken(&late).is_empty());
        assert_eq!(late.token(), feed.token());
    }

    #[test]
    fn nothing_is_built_while_nobody_watches() {
        let feed = feed();
        feed.publish_with(|| panic!("built for nobody"));
    }

    #[test]
    fn closing_hands_over_what_is_waiting_and_then_ends_the_watch() {
        let feed = feed();
        let subscription = feed.watch(None).unwrap();
        publish(&feed, &[1]);
        feed.close(Error::invalid("the database was dropped"));

        assert_eq!(numbers(&taken(&subscription)), [1]);
        match subscription.wait(Duration::ZERO) {
            Wait::Ended(error) => assert!(error.message().contains("dropped")),
            _ => panic!("not ended"),
        }
        assert!(feed.watch(None).is_err());
        assert!(!feed.recording());
    }

    #[test]
    fn the_feed_records_only_while_someone_watches_or_has_just_stopped() {
        let feed = Arc::new(Feed::with_limits("shop", 100, 100, BYTES, Duration::ZERO));
        assert!(!feed.recording());
        let before = feed.token();
        publish(&feed, &[1]);
        assert_eq!(feed.token(), before);

        let subscription = feed.watch(None).unwrap();
        let first = feed.token();
        assert!(feed.recording());
        publish(&feed, &[1]);
        let seen = token_of(&taken(&subscription)[0]);
        drop(subscription);

        // the change that finds nobody watching stops the recording
        publish(&feed, &[2]);
        assert!(!feed.recording());
        publish(&feed, &[3]);
        assert!(feed.token() != seen);

        for old in [first, seen] {
            let error = feed.watch(Some(&old)).err().unwrap();
            assert!(error.message().contains("older"), "{}", error);
        }
        let again = feed.watch(None).unwrap();
        assert!(feed.recording());
        publish(&feed, &[4]);
        assert_eq!(numbers(&taken(&again)), [4]);
    }

    #[test]
    fn a_watcher_that_comes_back_in_time_gets_what_it_missed() {
        let feed = feed();
        let subscription = feed.watch(None).unwrap();
        publish(&feed, &[1, 2]);
        let token = token_of(taken(&subscription).last().unwrap());
        drop(subscription);
        assert!(feed.recording());

        publish(&feed, &[3, 4]);
        let back = feed.watch(Some(&token)).unwrap();
        assert_eq!(numbers(&taken(&back)), [3, 4]);
    }

    #[test]
    fn waiting_ends_when_something_is_published() {
        let feed = feed();
        let subscription = feed.watch(None).unwrap();
        let writer = feed.clone();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            publish(&writer, &[7]);
        });

        let started = Instant::now();
        let Wait::Events(events) = subscription.wait(Duration::from_secs(10)) else {
            panic!("no events")
        };
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(numbers(&events), [7]);
        handle.join().unwrap();
        assert!(matches!(subscription.wait(Duration::from_millis(10)), Wait::Quiet));
    }
}
