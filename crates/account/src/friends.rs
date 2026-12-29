//! The friends of the listener's account: who they are, what they play, and inviting them to a Sonora
//! Session.

use anyhow::{Context as _, Result};
use music::answer::Bounded as _;
use reqwest::{Method, Url};
use wire::{Asked, Befriended, Friends, Invitation};

use crate::{Member, signed};

impl Member {
    /// The address of the picture `face` names in what the account tells of a friend.
    pub fn face(&self, face: &str) -> String {
        format!("{}/api/faces/{face}", self.server)
    }

    /// The address of the page of the listener called `name`, which only shows for a public profile.
    pub fn page_of(&self, name: &str) -> String {
        format!("{}/user/{name}", self.server)
    }
}

/// The listener's friends and what waits for an answer.
pub async fn friends(member: &Member) -> Result<Friends> {
    signed(member, Method::GET, "/api/friends", |request| request)
        .await?
        .json_within()
        .await
        .context("cannot read the friends")
}

/// Asks the listener called `name` to be a friend, or accepts what they asked.
pub async fn befriend(member: &Member, name: &str) -> Result<Asked> {
    let answer: Befriended = signed(member, Method::PUT, &path(name, None), |request| request)
        .await?
        .json_within()
        .await
        .context("cannot read what became of the request")?;
    Ok(answer.state)
}

/// Ends the friendship with `name`, turns down what they asked, or takes back what was asked of them.
pub async fn unfriend(member: &Member, name: &str) -> Result<()> {
    signed(member, Method::DELETE, &path(name, None), |request| request).await?;
    Ok(())
}

/// Invites the friend called `name` to the Sonora Session `code` names.
pub async fn invite(member: &Member, name: &str, code: &str) -> Result<()> {
    let invitation = Invitation {
        code: code.to_owned(),
    };
    signed(
        member,
        Method::POST,
        &path(name, Some("invite")),
        |request| request.json(&invitation),
    )
    .await?;
    Ok(())
}

/// Forgets the invitation the friend called `name` sent.
pub async fn dismiss(member: &Member, name: &str) -> Result<()> {
    signed(
        member,
        Method::DELETE,
        &path(name, Some("invite")),
        |request| request,
    )
    .await?;
    Ok(())
}

/// The name in what was typed or pasted to find someone: the name itself, one after an `@`, or the
/// address of their page.
pub fn named(typed: &str) -> &str {
    let typed = typed.trim();
    let name = typed.split_once("/user/").map_or(typed, |(_, name)| name);
    let name = name.split(['/', '?', '#']).next().unwrap_or_default();
    name.trim_start_matches('@')
}

/// The path of what concerns the listener called `name`, which is whatever was typed.
fn path(name: &str, rest: Option<&str>) -> String {
    let mut url = Url::parse("http://account/api/friends").expect("the address is a constant");
    if let Ok(mut parts) = url.path_segments_mut() {
        parts.push(name).extend(rest);
    }
    url.path().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn someone_is_found_by_name_or_by_their_page() {
        for typed in [
            " ada ",
            "@ada",
            "https://sono.rs/user/ada",
            "sono.rs/user/ada/songs?range=week",
        ] {
            assert_eq!(named(typed), "ada", "{typed}");
        }
        assert_eq!(named("  "), "");
    }

    #[test]
    fn a_typed_name_stays_one_part_of_the_path() {
        assert_eq!(path("ada", None), "/api/friends/ada");
        assert_eq!(
            path("a/b?c", Some("invite")),
            "/api/friends/a%2Fb%3Fc/invite"
        );
    }
}
