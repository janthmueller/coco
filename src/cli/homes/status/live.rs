//! Maintain one independent, read-only watcher per home and one client view.

use std::ffi::OsString;
use std::io;
use std::time::Duration;

use anyhow::Result;
use futures_util::{StreamExt, stream::FuturesUnordered};
use tokio::sync::Semaphore;
use tokio::time::{sleep, timeout};

use crate::cli::args::StatusArgs;
use crate::cli::follow::{FollowOutput, stdout_supports_live_updates};
use crate::cli::homes::read::MAX_PARALLEL_READS;
use crate::cli::status::COLLECTION_POLL_INTERVAL;

use super::{
    CollectionQuery, CollectionSnapshot, Home, LocalStatus, PROBE_TIMEOUT, REPLY_TIMEOUT, Report,
    Reports, Request, decode_request, local_snapshot, names_where, render_overview,
};
use crate::cli::homes::session::{Server, Session};

pub(in crate::cli) const FOLLOW_COMMAND: &str = "__home-status-follow-v1";
const MAX_RETRY: Duration = Duration::from_secs(30);

pub(in crate::cli) async fn receive(argv: &[OsString]) -> Result<()> {
    let request = decode_request(argv)?;
    let local = LocalStatus::new(&request)?;
    Server::new()
        .serve(PROBE_TIMEOUT, async || local.read().await)
        .await
}

pub(super) async fn run(
    homes: &[Home],
    request: &Request,
    query: &CollectionQuery,
    args: &StatusArgs,
) -> Result<()> {
    let slots = Semaphore::new(MAX_PARALLEL_READS);
    let mut pending = homes
        .iter()
        .enumerate()
        .map(|(index, home)| Watch::new(index, home, request).sample(&slots))
        .collect::<FuturesUnordered<_>>();
    let mut reports = homes
        .iter()
        .map(|home| (home.name(), Report::Checking))
        .collect::<Vec<_>>();
    let signal = tokio::signal::ctrl_c();
    tokio::pin!(signal);
    let mut output = FollowOutput::new(io::stdout(), stdout_supports_live_updates())?;
    let mut previous = String::new();
    loop {
        let frame = render(&reports, query, args);
        if frame != previous {
            output.write_frame(&frame)?;
            previous = frame;
        }
        tokio::select! {
            biased;
            result = &mut signal => {
                result?;
                return Ok(());
            }
            Some((watch, report)) = pending.next() => {
                reports[watch.index].1 = report;
                pending.push(watch.sample(&slots));
            }
        }
    }
}

fn render(reports: &Reports<'_>, query: &CollectionQuery, args: &StatusArgs) -> String {
    let checking = names_where(reports, |report| matches!(report, Report::Checking));
    let unavailable = names_where(reports, |report| matches!(report, Report::Unavailable));
    let verdicts = [
        ("Unavailable homes", &unavailable),
        ("Checking homes", &checking),
    ];
    let mut frame = String::new();
    for (label, homes) in verdicts {
        if !homes.is_empty() {
            frame.push_str(&format!("{label}: {}\n", homes.join(", ")));
        }
    }
    let table = render_overview(
        reports,
        query,
        args,
        checking.is_empty() && unavailable.is_empty(),
    );
    if !frame.is_empty() && !table.is_empty() {
        frame.push('\n');
    }
    frame.push_str(&table);
    frame
}

struct Watch<'a> {
    index: usize,
    home: &'a Home,
    request: &'a Request,
    session: Option<Session>,
    delay: Duration,
    retry: Duration,
}

impl<'a> Watch<'a> {
    fn new(index: usize, home: &'a Home, request: &'a Request) -> Self {
        Self {
            index,
            home,
            request,
            session: None,
            delay: Duration::ZERO,
            retry: COLLECTION_POLL_INTERVAL,
        }
    }

    async fn sample(mut self, slots: &Semaphore) -> (Self, Report) {
        sleep(self.delay).await;
        // Share the bound on in-flight reads, never on live connections.
        let slot = slots.acquire().await.expect("follow semaphore stays open");
        let result = timeout(REPLY_TIMEOUT, self.read()).await;
        drop(slot);
        let report = match result {
            Ok(Ok(snapshot)) => {
                self.delay = COLLECTION_POLL_INTERVAL;
                self.retry = COLLECTION_POLL_INTERVAL;
                Report::Available(snapshot)
            }
            _ => {
                // A partial reply is not reusable. Closing the child also
                // closes the home receiver's poll pipe.
                self.session = None;
                self.delay = self.retry;
                self.retry = (self.retry * 2).min(MAX_RETRY);
                Report::Unavailable
            }
        };
        (self, report)
    }

    async fn read(&mut self) -> Result<CollectionSnapshot> {
        let Home::Remote(target) = self.home else {
            return local_snapshot(self.request).await;
        };
        if self.session.is_none() {
            self.session = Some(Session::open(target, FOLLOW_COMMAND, self.request)?);
        }
        self.session
            .as_mut()
            .expect("session was opened")
            .poll()
            .await
    }
}
