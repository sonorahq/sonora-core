//! A listener's star rating of a track, album or artist. Only providers that keep ratings on the
//! account, such as Subsonic and Navidrome, hand one out or take one in; a streaming service's
//! tracks carry none.

use serde::{Deserialize, Serialize};

/// How many stars a listener gave a track, album or artist on their provider, from one to five.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct Rating(u8);

impl Rating {
    /// The rating worth `stars` stars, or `None` when that is not from one to five.
    pub fn new(stars: u8) -> Option<Self> {
        (1..=5).contains(&stars).then_some(Self(stars))
    }

    /// How many stars the rating is worth, from one to five.
    pub fn stars(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for Rating {
    type Error = String;

    fn try_from(stars: u8) -> Result<Self, Self::Error> {
        Self::new(stars).ok_or_else(|| format!("{stars} is not a rating of one to five stars"))
    }
}

impl From<Rating> for u8 {
    fn from(rating: Rating) -> Self {
        rating.stars()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rating_is_one_to_five_stars() {
        assert_eq!(Rating::new(0), None);
        assert_eq!(Rating::new(6), None);
        assert_eq!(Rating::new(1).map(Rating::stars), Some(1));
        assert_eq!(Rating::new(5).map(Rating::stars), Some(5));
    }

    #[test]
    fn a_stored_rating_outside_the_scale_does_not_read() {
        assert_eq!(serde_json::from_str::<Rating>("3").unwrap().stars(), 3);
        assert!(serde_json::from_str::<Rating>("0").is_err());
        assert!(serde_json::from_str::<Rating>("6").is_err());
        assert_eq!(
            serde_json::to_string(&Rating::new(4).unwrap()).unwrap(),
            "4"
        );
    }
}
