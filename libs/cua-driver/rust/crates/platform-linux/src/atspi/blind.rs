// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows of applications known not to be on the accessibility bus.
//!
//! A bridge can register late, so a walk that finds no application waits and
//! tries again, three times. For an application that has no bridge at all (a
//! terminal, a game, an Electron app started without accessibility) every
//! read paid that wait. Once all tries have come back empty for a process
//! that is past its start, and again some seconds later, the next reads try
//! once.
//!
//! A registered application whose window is still empty is never remembered:
//! a click may fill it, and the read after the click waits for that.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Bridges register while an application starts. One this old has started.
const STARTED_AFTER: Duration = Duration::from_secs(15);
/// The first read may itself be what turns accessibility on (Chromium), and
/// the tree then follows it. So the tries must come back empty twice, this
/// far apart.
const WOKEN_AFTER: Duration = Duration::from_secs(5);
/// How long an empty result spares the later tries. Then one read makes all
/// of them again.
const REMEMBERED_FOR: Duration = Duration::from_secs(60);
/// Entries nobody asked about for this long are dropped.
const KEPT_FOR: Duration = Duration::from_secs(600);
const CAPACITY: usize = 64;

/// A window of one process instance.
type Key = (u32, u64, u64);

/// When all tries came back empty: the first time and the last time.
struct Empty {
    first: Instant,
    last: Instant,
}

#[derive(Default)]
struct Blind(HashMap<Key, Empty>);

impl Blind {
    fn contains(&self, key: Key, now: Instant) -> bool {
        self.0.get(&key).is_some_and(|empty| {
            empty.last.duration_since(empty.first) >= WOKEN_AFTER
                && now.duration_since(empty.last) < REMEMBERED_FOR
        })
    }

    fn insert(&mut self, key: Key, age: Duration, now: Instant) {
        if age < STARTED_AFTER {
            return;
        }
        self.0
            .retain(|_, empty| now.duration_since(empty.last) < KEPT_FOR);
        if self.0.len() >= CAPACITY && !self.0.contains_key(&key) {
            let oldest = self.0.iter().min_by_key(|(_, empty)| empty.last);
            if let Some(oldest) = oldest.map(|(key, _)| *key) {
                self.0.remove(&oldest);
            }
        }
        self.0
            .entry(key)
            .or_insert(Empty {
                first: now,
                last: now,
            })
            .last = now;
    }
}

fn blind() -> std::sync::MutexGuard<'static, Blind> {
    static BLIND: OnceLock<Mutex<Blind>> = OnceLock::new();
    BLIND.get_or_init(Default::default).lock().unwrap()
}

fn key(pid: u32, xid: u64) -> Option<Key> {
    Some((pid, crate::proc_fs::process_instance_id(pid)?, xid))
}

/// Whether `pid`, asked for window `xid`, was recently not found in any try.
pub(super) fn is_known(pid: u32, xid: u64) -> bool {
    key(pid, xid).is_some_and(|key| blind().contains(key, Instant::now()))
}

/// Every try found no application for `pid`.
pub(super) fn remember(pid: u32, xid: u64) {
    if let Some((key, age)) = key(pid, xid).zip(crate::proc_fs::process_age(pid)) {
        blind().insert(key, age, Instant::now());
    }
}

/// The application is registered.
pub(super) fn forget(pid: u32, xid: u64) {
    if let Some(key) = key(pid, xid) {
        blind().0.remove(&key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: Key = (7, 1000, 42);
    const OLD: Duration = Duration::from_secs(3600);

    /// A window whose tries came back empty at `now` and before it.
    fn known(blind: &mut Blind, key: Key, now: Instant) {
        blind.insert(key, OLD, now - WOKEN_AFTER);
        blind.insert(key, OLD, now);
    }

    #[test]
    fn an_empty_window_is_known_until_it_expires() {
        let mut blind = Blind::default();
        let now = Instant::now() + KEPT_FOR;
        assert!(!blind.contains(KEY, now));
        known(&mut blind, KEY, now);
        assert!(blind.contains(KEY, now));
        assert!(blind.contains(KEY, now + REMEMBERED_FOR / 2));
        // Another window, and a later process with the same pid, are not it.
        assert!(!blind.contains((7, 1000, 43), now));
        assert!(!blind.contains((7, 2000, 42), now));
        // Then one read makes all tries, and an empty result counts again.
        let later = now + REMEMBERED_FOR;
        assert!(!blind.contains(KEY, later));
        blind.insert(KEY, OLD, later);
        assert!(blind.contains(KEY, later));
    }

    #[test]
    fn a_tree_the_first_read_woke_is_waited_for() {
        let (mut blind, now) = (Blind::default(), Instant::now());
        blind.insert(KEY, OLD, now);
        assert!(!blind.contains(KEY, now));
        // One empty read is not enough, however long ago it was.
        assert!(!blind.contains(KEY, now + WOKEN_AFTER * 2));
        blind.insert(KEY, OLD, now + WOKEN_AFTER - Duration::from_millis(1));
        assert!(!blind.contains(KEY, now + WOKEN_AFTER));
        blind.insert(KEY, OLD, now + WOKEN_AFTER);
        assert!(blind.contains(KEY, now + WOKEN_AFTER));
    }

    #[test]
    fn a_process_that_may_still_be_starting_is_never_remembered() {
        let (mut blind, now) = (Blind::default(), Instant::now());
        blind.insert(KEY, STARTED_AFTER - Duration::from_millis(1), now);
        assert!(blind.0.is_empty());
        blind.insert(KEY, STARTED_AFTER, now);
        assert!(blind.0.contains_key(&KEY));
    }

    #[test]
    fn old_entries_make_room() {
        let mut blind = Blind::default();
        let now = Instant::now() + KEPT_FOR;
        for xid in 0..=CAPACITY as u64 {
            known(&mut blind, (7, 1000, xid), now + Duration::from_millis(xid));
        }
        assert_eq!(blind.0.len(), CAPACITY);
        assert!(!blind.contains((7, 1000, 0), now + Duration::from_secs(1)));
        assert!(blind.contains((7, 1000, 1), now + Duration::from_secs(1)));
        blind.insert(KEY, OLD, now + Duration::from_secs(1) + KEPT_FOR);
        assert_eq!(blind.0.len(), 1);
    }
}
