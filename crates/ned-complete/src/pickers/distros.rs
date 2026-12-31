// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! WSL distributions shared by file prompts. Only a file prompt starts a listing, when it opens or
//! when it retries a failed listing.

use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_core::redisplay::modeline::running;
use ned_core::{Cx, TaskHandle, TaskScope};
use ned_platform::fs::ssh;
use tokio::sync::watch;

const KEEP: Duration = Duration::from_secs(30);
type Names = Arc<[String]>;
type Listing = Option<(Instant, Result<Names, Arc<str>>)>;

pub(super) struct Distros {
    listing: watch::Receiver<Listing>,
    previous: Option<Names>,
    task: Option<TaskHandle>,
}

impl Drop for Distros {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.cancel();
        }
    }
}

/// Keep the answer between prompts. Only open prompts keep the task alive.
#[derive(Default)]
struct Cache {
    latest: Option<watch::Receiver<Listing>>,
    previous: Option<Names>,
    pending: Weak<Distros>,
}

impl Cache {
    fn open(
        &mut self,
        now: Instant,
        start: impl FnOnce(watch::Sender<Listing>) -> TaskHandle,
    ) -> Rc<Distros> {
        if let Some(listing) = &self.latest {
            match &*listing.borrow() {
                Some((at, Ok(_))) if now.duration_since(*at) < KEEP => {
                    return Rc::new(Distros {
                        listing: listing.clone(),
                        previous: None,
                        task: None,
                    });
                }
                Some((_, Ok(names))) => self.previous = Some(Arc::clone(names)),
                None if listing.has_changed().is_ok() => {
                    if let Some(active) = self.pending.upgrade() {
                        return active;
                    }
                }
                // Retry a failed or interrupted listing with the last good names.
                Some((_, Err(_))) | None => {}
            }
        }
        let (send, listing) = watch::channel(None);
        self.latest = Some(listing.clone());
        let distros = Rc::new(Distros {
            listing,
            previous: self.previous.clone(),
            task: Some(start(send)),
        });
        self.pending = Rc::downgrade(&distros);
        distros
    }
}

impl Distros {
    pub(super) fn prefetch(cx: &mut Cx<'_>) -> Option<Rc<Self>> {
        // The platform registers this method only where wsl::offered() holds.
        let list = ssh::program_hosts("/wsl:")?;
        let now = cx.services().clock.now();
        let core = cx.core();
        Some(cx.editor().ext.get_or_default::<Cache>().open(now, |send| {
            core.spawn(
                TaskScope::Detached,
                "complete.prefetch_distros",
                fetch(core.clone(), list, send),
            )
        }))
    }

    pub(super) fn failed(&self) -> bool {
        matches!(&*self.listing.borrow(), Some((_, Err(_))))
    }

    /// A failed refresh can return both the last good names and an error.
    pub(super) async fn visible(&self, include: impl Fn(&str) -> bool) -> (Vec<String>, Option<Arc<str>>) {
        let (names, failed) = self.names().await;
        (names.iter().filter(|s| include(s)).cloned().collect(), failed)
    }

    async fn names(&self) -> (Names, Option<Arc<str>>) {
        let mut listing = self.listing.clone();
        if let Some((_, listed)) = &*listing.borrow_and_update() {
            return self.answer(listed);
        }
        if let Some(previous) = &self.previous {
            return (Arc::clone(previous), None);
        }
        let _ = listing.changed().await;
        listing
            .borrow()
            .as_ref()
            .map_or_else(|| (Names::default(), None), |(_, listed)| self.answer(listed))
    }

    fn answer(&self, listed: &Result<Names, Arc<str>>) -> (Names, Option<Arc<str>>) {
        match listed {
            Ok(names) => (Arc::clone(names), None),
            Err(why) => (self.previous.clone().unwrap_or_default(), Some(Arc::clone(why))),
        }
    }
}

async fn fetch(core: ned_core::AsyncCx, list: ssh::HostListing, send: watch::Sender<Listing>) {
    let mut job = list();
    let result = tokio::select! {
        biased;
        result = &mut job => result,
        () = core.services().clock.sleep(crate::session::SLOW_SEARCH) => {
            let _activity = running(&core, "wsl.distros", "Listing WSL distributions");
            job.await
        }
    };
    let listed = result.map(Names::from).map_err(|err| Arc::from(err.to_string()));
    let _ = send.send(Some((core.services().clock.now(), listed)));
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt;
    use ned_app::headless::Harness;
    use ned_app::headless::isolation::Isolation;
    use ned_platform::test_tools;

    use super::*;

    #[test]
    fn closing_the_last_prompt_stops_a_hanging_listing() {
        use ned_core::redisplay::modeline::activity;
        use ned_core::runtime::feed::InputFeed;

        const NAME: &str = "pickers::distros::tests::closing_the_last_prompt_stops_a_hanging_listing";
        test_tools::in_own_process(NAME, || {
            let limit = Duration::from_secs(20);
            let hung = test_tools::FakeWsl::hanging("wsl-prompt").unwrap();
            let mut h = Harness::new(Default::default()).unwrap();
            let busy = |h: &Harness| {
                h.core()
                    .read(|r| activity(r.editor(), "wsl.distros").is_some())
                    .unwrap()
            };
            h.keys("C-x C-f");
            h.wait_for(|_| hung.is_running(), limit).expect("prefetch");
            let joined = h.update(Distros::prefetch).expect("another prompt");
            h.advance(crate::session::SLOW_SEARCH);
            assert!(busy(&h));
            // The harness waits for a file listing to finish between calls. Quit from the
            // core once the prompt has requested the distributions.
            let input = h
                .update(|cx| cx.editor().ext.get::<InputFeed>().cloned())
                .expect("input feed");
            h.run("quit during listing", move |core| async move {
                input.keys("/wsl:").unwrap();
                while core.activity().streams_idle {
                    core.idle().await;
                }
                input.keys(&core.interrupt_key().to_string()).unwrap();
            })
            .expect("quit while waiting for distributions");
            assert!(h.update(|cx| cx.editor().prompts.is_empty()));
            assert!(hung.is_running(), "the second prompt is still open");
            assert_eq!(hung.runs(), 1);
            drop(joined);
            h.wait_for(|h| !hung.is_running() && !busy(h), limit)
                .expect("the last prompt releases the child and the spinner");

            h.keys("C-x C-f");
            h.wait_for(|_| hung.is_running(), limit).expect("a fresh listing");
            h.interrupt();
            h.wait_for(|_| !hung.is_running(), limit)
                .expect("closing before typing the prefix stops prefetch too");
            assert_eq!(hung.runs(), 2);
        });
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test sets up and runs an isolated child"
    )]
    fn unix_file_prompts_never_probe_wsl() {
        if !test_tools::unix_only("wsl.exe must be ignored even when it is executable") {
            return;
        }
        const MARKER: &str = "NED_TEST_WSL_PROBE_MARKER";
        if std::env::var_os(MARKER).is_some() {
            let mut h = Harness::new(Default::default()).expect("headless editor");
            for _ in 0..2 {
                h.keys("C-x C-f");
                assert_eq!(h.update(|cx| cx.editor().prompts.len()), 1);
                h.type_text("/wsl:").interrupt();
                assert!(h.update(|cx| cx.editor().prompts.is_empty()));
            }
            h.settle();
            assert!(ssh::program_hosts("/wsl:").is_none());
            return;
        }

        // Only the child sees the fake executable, through both ways ned locates wsl.exe.
        let isolation = Isolation::new().unwrap();
        let root = isolation.root();
        let bin = root.join("System32");
        std::fs::create_dir(&bin).unwrap();
        let wsl = bin.join("wsl.exe");
        std::fs::write(
            &wsl,
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$NED_TEST_WSL_PROBE_MARKER\"\n",
        )
        .unwrap();
        test_tools::set_mode(&wsl, 0o755).unwrap();
        let old_path = std::env::var_os("PATH").unwrap_or_default();
        let path =
            std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&old_path))).unwrap();
        let marker = root.join("calls");
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "pickers::distros::tests::unix_file_prompts_never_probe_wsl",
            ])
            .env("SystemRoot", root)
            .env("PATH", path)
            .env(MARKER, &marker)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&child.stderr)
        );
        assert!(!marker.try_exists().unwrap(), "opening a file prompt ran wsl.exe");
    }

    fn start(cache: &mut Cache, at: Instant) -> (Rc<Distros>, watch::Sender<Listing>) {
        let mut lister = None;
        let handle = cache.open(at, |send| {
            lister = Some(send);
            TaskHandle::new(Default::default(), ned_base::CancelToken::detached())
        });
        (handle, lister.unwrap())
    }

    #[test]
    fn a_stale_listing_answers_while_one_refresh_runs() {
        let now = Instant::now();
        let mut cache = Cache::default();
        let (original, send) = start(&mut cache, now);
        send.send(Some((now, Ok(Arc::from(["Debian".to_owned()])))))
            .unwrap();
        let later = now + KEEP;
        let (refreshing, send) = start(&mut cache, later);
        assert_eq!(&*refreshing.names().now_or_never().unwrap().0, &["Debian"]);
        let joined = cache.open(later, |_| panic!("already refreshing"));
        send.send(Some((later, Ok(Names::default())))).unwrap();
        assert!(joined.names().now_or_never().unwrap().0.is_empty());
        assert!(
            cache
                .open(later, |_| panic!("fresh empty listing"))
                .names()
                .now_or_never()
                .unwrap()
                .0
                .is_empty()
        );
        assert_eq!(&*original.names().now_or_never().unwrap().0, &["Debian"]);
    }

    #[test]
    fn a_failed_listing_says_why_keeps_the_last_names_and_is_tried_again() {
        let now = Instant::now();
        let mut cache = Cache::default();
        let (first, send) = start(&mut cache, now);
        send.send(Some((now, Err(Arc::from("wsl.exe -l -q failed")))))
            .unwrap();
        let (names, failed) = first.names().now_or_never().unwrap();
        assert!(names.is_empty());
        assert_eq!(failed.as_deref(), Some("wsl.exe -l -q failed"));
        assert!(first.failed());

        let (second, send) = start(&mut cache, now);
        send.send(Some((now, Ok(Arc::from(["Debian".to_owned()])))))
            .unwrap();
        assert!(!second.failed());

        let later = now + KEEP;
        let (refresh, send) = start(&mut cache, later);
        send.send(Some((later, Err(Arc::from("WSL offline"))))).unwrap();
        let (names, failed) = refresh.names().now_or_never().unwrap();
        assert_eq!(&*names, &["Debian"], "the last successful listing stays");
        assert_eq!(failed.as_deref(), Some("WSL offline"));
        let (retry, _) = start(&mut cache, later);
        assert_eq!(&*retry.names().now_or_never().unwrap().0, &["Debian"]);
    }
}
