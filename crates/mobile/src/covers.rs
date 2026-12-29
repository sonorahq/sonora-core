//! What signs the covers of a listener's own server, and the key a picture is cached under.

use std::time::Duration;

pub(crate) use music::cover::signed::{Covers, blank};
use spotify::SpotifyProvider;

use crate::{CoreError, Sonora};

/// How long a picture on screen may take to arrive.
const PATIENCE: Duration = Duration::from_secs(60);

/// [`Covers::signed`] for a list the phone kept. The first versions kept Spotify's covers at their
/// smallest size, which comes back as the one lists show.
pub(crate) fn restored(covers: &Covers, slug: &str, cover: &str) -> Option<String> {
    SpotifyProvider::listed_at(cover).or_else(|| covers.signed(slug, cover))
}

/// What a cache keeps the picture at `address` under, which is the address without what signs the
/// listener in. Any other address is its own key.
#[uniffi::export]
pub fn cover_key(address: String) -> String {
    blank(&address)
}

/// Whether the app may follow a redirect from the picture at `from` to `to`, which must not lead
/// into the listener's network.
#[uniffi::export]
pub fn picture_may_redirect(from: String, to: String) -> bool {
    music::picture::may_redirect(&from, &to)
}

#[uniffi::export]
impl Sonora {
    /// The picture at `address` as the server sent it, for the app to decode. It comes through the
    /// checks the desktop's pictures go through, which a system's own loader cannot make: the address
    /// a name resolves to, every redirect and how large the answer grows.
    pub async fn picture(&self, address: String) -> Result<Vec<u8>, CoreError> {
        self.run(async move { music::picture::get(&address, PATIENCE).await })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLEX: &str = "https://plex.example/photo/:/transcode?width=300&url=%2Flibrary%2Fmetadata%2F7%2Fthumb%2F1&X-Plex-Token=secret";

    #[test]
    fn a_tiny_cover_an_older_version_kept_comes_back_at_the_size_of_a_list() {
        let covers = Covers::in_memory();
        let at = |code: &str| {
            format!(
                "https://image-cdn-fa.spotifycdn.com/image/ab67616d0000{code}0123456789abcdef01234567"
            )
        };
        assert_eq!(restored(&covers, "spotify", &at("4851")), Some(at("1e02")));
        assert_eq!(restored(&covers, "spotify", &at("b273")), Some(at("b273")));
        let bare = covers.bare("plex", PLEX);
        assert_eq!(restored(&covers, "plex", &bare).as_deref(), Some(PLEX));
    }
}
