//! The open connection to the account, over which it tells at once what other devices do.

use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use reqwest::Method;
use tokio::sync::Notify;
use tokio::time::{Instant, sleep, timeout};
use wire::{Device, Elsewhere, Order, Ordered};

use crate::{Member, PATIENCE, Refusal, signed};

/// How long the server may stay silent before the connection counts as broken. It sends something
/// every twenty seconds.
const SILENCE: Duration = Duration::from_secs(50);
/// How long the first try to connect anew waits. Every further one waits twice as long.
const SOON: Duration = Duration::from_secs(1);
/// The longest wait before a try, which is also how often a server without open connections is asked.
const EVERY: Duration = Duration::from_secs(60);
/// How long a connection has to last before the next one is opened soon again. One that ends at once
/// would otherwise be opened every second, with a sync each time.
const LASTING: Duration = Duration::from_secs(10);
/// A connection may stay open for as long as it likes.
const FOREVER: Duration = Duration::from_secs(365 * 24 * 60 * 60);
/// The longest event that is read, in bytes.
const LONGEST: usize = 1 << 20;

/// What the account tells of.
#[derive(Clone, Debug, PartialEq)]
pub enum News {
    /// The connection is there. The history may have changed before it was, and the account may have
    /// forgotten what plays here.
    Open,
    /// The history may hold other plays by now, so it is time to sync.
    History,
    /// What another device plays or paused, or that there is nothing to go on with.
    Elsewhere(Option<Box<Elsewhere>>),
    /// Another device goes on with the music, so this one pauses.
    Taken,
    /// The other devices that are connected and take orders.
    Devices(Vec<Device>),
    /// Another device has this one do something.
    Order(Box<Order>),
}

/// Tells the news of the account for as long as `member` is signed in on this `kind` of device, and comes back once the device
/// was signed out from elsewhere. A connection that breaks is opened anew, at once when `hurry` is
/// notified. Without one the history is synced every minute.
pub async fn follow(member: &Member, kind: &str, hurry: &Notify, mut tell: impl FnMut(News)) {
    let mut wait = SOON;
    loop {
        let mut opened = None;
        let ended = listen(member, kind, |news| {
            opened.get_or_insert_with(Instant::now);
            tell(news);
        })
        .await;
        match ended {
            Err(error) if Refusal::of(&error) == Some(Refusal::SignedOut) => return,
            Err(error) => log::debug!("account: the connection ended: {error:#}"),
            Ok(()) => {}
        }
        let lasted = opened.is_some_and(|since: Instant| since.elapsed() >= LASTING);
        wait = match lasted {
            true => SOON,
            false => {
                // a short gap goes unnoticed, and a longer one leaves nothing to rely on
                tell(News::Elsewhere(None));
                tell(News::Devices(Vec::new()));
                tell(News::History);
                (wait * 2).min(EVERY)
            }
        };
        tokio::select! {
            () = sleep(wait) => {}
            () = hurry.notified() => wait = SOON,
        }
    }
}

/// Opens one connection and tells its news until it ends.
async fn listen(member: &Member, kind: &str, mut tell: impl FnMut(News)) -> Result<()> {
    let asked = signed(member, Method::GET, "/api/live", |request| {
        request.query(&[("kind", kind)]).timeout(FOREVER)
    });
    let mut answer = timeout(PATIENCE, asked)
        .await
        .context("the server does not answer")??;
    tell(News::Open);
    let mut events = Events::default();
    loop {
        let bytes = timeout(SILENCE, answer.chunk())
            .await
            .context("the server went silent")?
            .context("the connection broke")?;
        let Some(bytes) = bytes else {
            return Ok(());
        };
        for (name, data) in events.read(&bytes)? {
            match name.as_str() {
                "history" => tell(News::History),
                "taken" => tell(News::Taken),
                "playing" => {
                    let elsewhere =
                        serde_json::from_str(&data).context("cannot read what plays elsewhere")?;
                    tell(News::Elsewhere(elsewhere));
                }
                "devices" => {
                    let devices =
                        serde_json::from_str(&data).context("cannot read the other devices")?;
                    tell(News::Devices(devices));
                }
                "order" => match serde_json::from_str(&data) {
                    Ok(order) => tell(News::Order(Box::new(order))),
                    Err(error) => log::warn!("account: cannot read an order: {error}"),
                },
                _ => {}
            }
        }
    }
}

/// Has the device `to` do something. It fails when that device is not connected any more.
pub async fn order(member: &Member, to: i64, order: Order) -> Result<()> {
    let ordered = Ordered { to, order };
    signed(member, Method::POST, "/api/playing/order", |request| {
        request.json(&ordered)
    })
    .await?;
    Ok(())
}

/// Has every other device of the listener pause, since this one goes on with their music.
pub async fn take(member: &Member) -> Result<()> {
    signed(member, Method::POST, "/api/playing/take", |request| request).await?;
    Ok(())
}

/// Reads server-sent events out of the pieces they arrive in.
#[derive(Default)]
struct Events {
    /// What came after the last whole event.
    rest: Vec<u8>,
}

impl Events {
    /// The names and data of the events that `bytes` complete.
    fn read(&mut self, bytes: &[u8]) -> Result<Vec<(String, String)>> {
        self.rest.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some(end) = self.rest.windows(2).position(|pair| pair == b"\n\n") {
            let event: Vec<u8> = self.rest.drain(..end + 2).collect();
            let event = String::from_utf8_lossy(&event);
            let field = |name: &str| {
                let value = event.lines().find_map(|line| line.strip_prefix(name))?;
                Some(value.trim_start().to_owned())
            };
            if let (Some(name), Some(data)) = (field("event:"), field("data:")) {
                events.push((name, data));
            }
        }
        if self.rest.len() > LONGEST {
            bail!("an event is too long");
        }
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_are_read_from_any_pieces() {
        let sent = ": \n\nevent: playing\ndata: null\n\nevent: history\ndata: {}\n\n";
        let whole = [("playing", "null"), ("history", "{}")]
            .map(|(name, data)| (name.to_owned(), data.to_owned()));
        for size in [1, 7, sent.len()] {
            let mut events = Events::default();
            let read: Vec<_> = sent
                .as_bytes()
                .chunks(size)
                .flat_map(|bytes| events.read(bytes).unwrap())
                .collect();
            assert_eq!(read, whole, "in pieces of {size}");
        }
    }
}
