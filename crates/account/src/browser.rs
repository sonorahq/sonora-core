//! Signing in through the browser. The server's page confirms who the listener is and sends a code back to a port on
//! this computer. The code is worth nothing without a secret that never leaves the app.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use music::answer::Bounded as _;
use music::{escape, picture};
use percent_encoding::percent_decode_str;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use crate::{APP, Member, Profile, Refusal, http, send};

/// How long the listener has to finish in the browser. A new account needs a mailed code and a name first.
const WAIT: Duration = Duration::from_secs(20 * 60);
/// How long a connection may take to say what it wants, and in how many bytes.
const REQUEST: Duration = Duration::from_secs(2);
const REQUEST_LINE: u64 = 8 * 1024;
/// How many connections are read at once.
const CONNECTIONS: usize = 16;
/// How long to wait after a connection that could not be accepted, such as when the process has no free file handle.
const RETRY: Duration = Duration::from_millis(200);

/// A sign-in that waits for the browser. Dropping it closes the port.
pub struct Browser {
    server: String,
    device: String,
    listener: TcpListener,
    port: u16,
    /// Returned by the page with the code, so a request of any other page is told apart.
    state: String,
    secret: String,
}

#[derive(Serialize)]
struct Exchange<'a> {
    code: &'a str,
    secret: &'a str,
}

#[derive(Deserialize)]
struct SignedIn {
    token: String,
    #[serde(flatten)]
    profile: Profile,
}

impl Browser {
    /// Opens the port the browser comes back to, once `server` has answered that an app can sign in through it.
    pub async fn begin(server: &str) -> Result<Self> {
        #[derive(Deserialize)]
        struct Here {
            app_sign_in: bool,
        }
        let here: Here = send(http().get(format!("{server}/api/me")), |status| {
            (status == StatusCode::NOT_FOUND).then_some(Refusal::NotAServer)
        })
        .await?
        .json_within()
        .await
        .map_err(|error| match error.is::<reqwest::Error>() {
            true => error.context("cannot read what the server is"),
            false => Refusal::NotAServer.into(),
        })?;
        if !here.app_sign_in {
            return Err(Refusal::NotAServer.into());
        }

        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .context("cannot listen for the browser")?;
        let port = listener
            .local_addr()
            .context("cannot read the port the browser comes back to")?
            .port();
        let device = gethostname::gethostname();
        Ok(Self {
            server: server.to_owned(),
            device: format!("{APP}{}", device.to_string_lossy()),
            listener,
            port,
            state: random()?,
            secret: random()?,
        })
    }

    /// The page to open in the browser.
    pub fn address(&self) -> String {
        format!(
            "{}/device?device={}&challenge={}&port={}&state={}",
            self.server,
            escape::component(&self.device),
            hex(&Sha256::digest(&self.secret)),
            self.port,
            self.state,
        )
    }

    /// Waits for the listener to finish in the browser and signs this device in. The browser then shows how it went.
    pub async fn finish(self) -> Result<Member> {
        let (code, mut stream) = timeout(WAIT, self.code())
            .await
            .map_err(|_| Refusal::Expired)?;
        let entered = self.enter(&code).await;
        let result = match &entered {
            Ok(_) => "done",
            Err(_) => "failed",
        };
        let answer = format!(
            "HTTP/1.1 303 See Other\r\nLocation: {}/device?result={result}\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n",
            self.server
        );
        if let Err(error) = stream.write_all(answer.as_bytes()).await {
            log::debug!("account: cannot answer the browser: {error}");
        }
        stream.shutdown().await.ok();
        entered
    }

    /// Waits for the request that carries the code. Any other request is refused and ignored. Connections are read side
    /// by side, since a browser opens spare ones that say nothing.
    async fn code(&self) -> (String, TcpStream) {
        let free = Arc::new(Semaphore::new(CONNECTIONS));
        let mut asked = JoinSet::new();
        loop {
            tokio::select! {
                accepted = async {
                    let place = free.clone().acquire_owned().await;
                    (self.listener.accept().await, place)
                } => match accepted {
                    (Ok((stream, _)), place) => {
                        let state = self.state.clone();
                        asked.spawn(async move {
                            let _place = place;
                            timeout(REQUEST, code_of(stream, &state)).await.ok().flatten()
                        });
                    }
                    (Err(error), _) => {
                        log::warn!("account: cannot accept the browser: {error}");
                        sleep(RETRY).await;
                    }
                },
                Some(read) = asked.join_next() => {
                    if let Ok(Some(found)) = read {
                        return found;
                    }
                }
            }
        }
    }

    async fn enter(&self, code: &str) -> Result<Member> {
        let request = http()
            .post(format!("{}/api/session/device", self.server))
            .json(&Exchange {
                code,
                secret: &self.secret,
            });
        let SignedIn { token, profile } = send(request, |status| {
            (status == StatusCode::FORBIDDEN).then_some(Refusal::Expired)
        })
        .await?
        .json_within()
        .await
        .context("cannot read the sign-in")?;
        picture::trust(&self.server);
        Ok(Member {
            server: self.server.clone(),
            token,
            name: profile.name,
            email: profile.email,
            face: profile.face,
        })
    }
}

/// Reads one request. Returns the code in it when it also carries `ours`, and refuses it otherwise.
async fn code_of(mut stream: TcpStream, ours: &str) -> Option<(String, TcpStream)> {
    let mut line = String::new();
    let mut reader = BufReader::new(&mut stream).take(REQUEST_LINE);
    reader.read_line(&mut line).await.ok()?;
    let state = parameter(&line, "state");
    if let Some(code) = parameter(&line, "code").filter(|_| state.as_deref() == Some(ours)) {
        return Some((code, stream));
    }
    let refused = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    stream.write_all(refused).await.ok();
    None
}

/// 256 random bits from the operating system.
fn random() -> Result<String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).context("cannot make a secret")?;
    Ok(hex(&bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The query parameter `name` of the request `line`.
fn parameter(line: &str, name: &str) -> Option<String> {
    let (_, query) = line.split_whitespace().nth(1)?.split_once('?')?;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then(|| percent_decode_str(value).decode_utf8_lossy().into_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Any page in the browser can reach the port, and a code of its own would send the history here to somebody
    /// else's account.
    #[tokio::test]
    async fn only_the_page_the_app_opened_can_hand_over_a_code() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let browser = Browser {
            server: "https://sono.rs".into(),
            device: "Sonora on a & b".into(),
            listener,
            port,
            state: "ours".into(),
            secret: "secret".into(),
        };
        assert_eq!(
            browser.address(),
            format!(
                "https://sono.rs/device?device=Sonora%20on%20a%20%26%20b\
                 &challenge=2bb80d537b1da3e38bd30361aa855686bde0eacd7162fef6a25fe97bf527a25b\
                 &port={port}&state=ours"
            )
        );
        let ask = async |target: &str| {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let request = format!("GET {target} HTTP/1.1\r\n\r\n");
            stream.write_all(request.as_bytes()).await.unwrap();
            stream
        };
        let _silent = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let _stray = ask("/favicon.ico").await;
        let _stranger = ask("/?code=theirs&state=guess").await;
        let _page = ask("/?code=o%6Es&state=ours").await;
        assert_eq!(browser.code().await.0, "ons");
    }
}
