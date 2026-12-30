//! Reports what Sonora's engine streamed, the way Spotify's own players do, so a play counts for
//! the account and shows up among its recently played. Soloist reports its own streams.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use music::{Cause, Stream};
use spotiffi::id::track_uri;
use spotiffi::proto::event_sender::{self, Event, RawCoreStream, RawCoreStreamSegment};

use crate::connect::collection_uri;
use crate::session::Session;

/// The core build and player stack Spotify's desktop client 1.2.95 reports. The sender ignores a
/// stream without a plausible core version or a stack it knows, so Sonora names these.
const CORE_VERSION: i64 = 6_005_200_000_001_894;
const PLAYBACK_STACK: &str = "boombox";

/// Sends one finished stream as a `RawCoreStream` and the segments it was heard in. A stream
/// that played nothing is dropped, as Spotify's players drop it, and so is one Soloist played,
/// since the engine plays through Soloist whenever it is ready and Soloist reports its streams
/// itself.
pub(crate) async fn report(session: &Session, stream: Stream) -> Result<()> {
    if stream.played < Duration::from_millis(1) || soloist::ready_for(session.username()) {
        return Ok(());
    }
    let event = whole(&stream, session.username());
    let mut events: Vec<Event> = segments(&stream, &event).iter().map(Event::from).collect();
    events.push(Event::from(&event));
    event_sender::publish(session.api(), events).await?;
    log::debug!(
        "spotify: reported {} ms of {} ({} to {})",
        event.ms_played,
        event.content_uri,
        event.reason_start,
        event.reason_end
    );
    Ok(())
}

/// The stream as one event.
fn whole(stream: &Stream, username: &str) -> RawCoreStream {
    let content_uri = track_uri(&stream.track_id);
    RawCoreStream {
        reason_start: reason(stream.began, true).to_owned(),
        reason_end: reason(stream.stopped, false).to_owned(),
        playback_start_time: millis(stream.started),
        ms_played: length(stream.played),
        shuffle: stream.shuffle,
        // a track played outside any collection is its own context, as Connect publishes it
        play_context: stream.context.as_ref().map_or_else(
            || content_uri.clone(),
            |context| collection_uri(context, username),
        ),
        content_uri,
        core_version: CORE_VERSION,
        playback_stack: PLAYBACK_STACK.to_owned(),
        stream_id: std::iter::repeat_with(|| fastrand::u8(..))
            .take(16)
            .collect(),
        end_timestamp: millis(stream.ended),
    }
}

/// One segment for every stretch that was heard, since Spotify counts a play by its segments.
fn segments(stream: &Stream, whole: &RawCoreStream) -> Vec<RawCoreStreamSegment> {
    let last = stream.stretches.len().saturating_sub(1);
    let mut accumulated = 0i32;
    stream
        .stretches
        .iter()
        .enumerate()
        .map(|(index, stretch)| {
            let ms_played = length(stretch.to.saturating_sub(stretch.from));
            accumulated = accumulated.saturating_add(ms_played);
            RawCoreStreamSegment {
                start_position: length(stretch.from).into(),
                end_position: length(stretch.to).into(),
                ms_played,
                reason_start: match index == 0 {
                    true => whole.reason_start.clone(),
                    false => "play".to_owned(),
                },
                reason_end: match index == last {
                    true => whole.reason_end.clone(),
                    false => "pause".to_owned(),
                },
                start_timestamp: millis(stretch.began),
                end_timestamp: millis(stretch.ended),
                sequence_id: i64::try_from(index).ok(),
                core_version: whole.core_version,
                content_uri: whole.content_uri.clone(),
                is_last: index == last,
                playback_stack: whole.playback_stack.clone(),
                stream_id: whole.stream_id.clone(),
                play_context: whole.play_context.clone(),
                ms_played_accumulated: accumulated,
            }
        })
        .collect()
}

/// How Spotify names the way a stream began or ended.
fn reason(cause: Cause, start: bool) -> &'static str {
    match (cause, start) {
        (Cause::Finished, _) => "trackdone",
        (Cause::Skipped, _) => "fwdbtn",
        (Cause::Listener, true) => "playbtn",
        (Cause::Listener, false) => "endplay",
    }
}

/// A length in milliseconds.
fn length(time: Duration) -> i32 {
    i32::try_from(time.as_millis()).unwrap_or(i32::MAX)
}

fn millis(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |since| {
        i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
    })
}

#[cfg(test)]
mod tests {
    use music::Stretch;

    use super::*;

    fn stretch(from: u64, to: u64, began: u64) -> Stretch {
        let began = UNIX_EPOCH + Duration::from_secs(began);
        Stretch {
            from: Duration::from_secs(from),
            to: Duration::from_secs(to),
            began,
            ended: began + Duration::from_secs(to - from),
        }
    }

    #[test]
    fn a_paused_play_is_numbered_from_zero_and_only_its_end_is_last() {
        let stream = Stream {
            track_id: "7".to_owned(),
            context: None,
            started: UNIX_EPOCH,
            ended: UNIX_EPOCH,
            played: Duration::from_secs(35),
            stretches: vec![stretch(0, 20, 100), stretch(20, 35, 150)],
            began: Cause::Listener,
            stopped: Cause::Skipped,
            shuffle: false,
        };
        let whole = whole(&stream, "someone");
        let segments = segments(&stream, &whole);
        let told: Vec<_> = segments
            .iter()
            .map(|segment| {
                (
                    segment.sequence_id,
                    segment.is_last,
                    segment.reason_start.as_str(),
                    segment.reason_end.as_str(),
                    segment.ms_played_accumulated,
                )
            })
            .collect();
        assert_eq!(
            told,
            [
                (Some(0), false, "playbtn", "pause", 20_000),
                (Some(1), true, "play", "fwdbtn", 35_000),
            ]
        );
        assert!(segments.iter().all(|one| one.stream_id == whole.stream_id));
    }
}
