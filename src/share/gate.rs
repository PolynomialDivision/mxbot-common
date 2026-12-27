//! The share gate's client. No error or log line here has a share's ID, its link or the token.

use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use reqwest::{
    header::{HeaderValue, AUTHORIZATION},
    redirect::Policy,
    Client, Method, RequestBuilder, Response, StatusCode,
};
use serde::Deserialize;
use url::Url;

use crate::supervise;

/// How long the gate may take: a message waits for it.
const WITHIN: Duration = Duration::from_secs(5);
const CONNECT_WITHIN: Duration = Duration::from_secs(2);

#[derive(Clone, Debug)]
pub(super) struct Gate {
    url: Url,
    /// `Bearer …`, marked sensitive: its `Debug` does not show it.
    token: HeaderValue,
    http: Client,
}

/// A share the gate made.
pub(super) struct Share {
    pub id: String,
    /// Where the site opens with it; the secret is in its path.
    base: Url,
    /// Unix seconds.
    pub ends: i64,
}

impl Share {
    /// `address`, a page of the share's site, as a share link.
    pub fn link(&self, address: &Url) -> Url {
        let mut link = self.base.clone();
        link.set_path(&format!("{}{}", self.base.path(), address.path()));
        link.set_query(address.query());
        link
    }
}

impl Gate {
    pub fn new(url: Url, token: HeaderValue) -> Result<Self> {
        let http = Client::builder()
            .timeout(WITHIN)
            .connect_timeout(CONNECT_WITHIN)
            .redirect(Policy::none())
            // the operator's own service: the token goes through no proxy
            .no_proxy()
            .build()
            .context("the share gate's HTTP client")?;
        Ok(Self { url, token, http })
    }

    /// A new share for `site`, the host of a frontend: of the whole site, or of its one page
    /// `path` (path and query) and what that page needs.
    pub async fn make(&self, site: &str, path: Option<&str>) -> Result<Share> {
        #[derive(Deserialize)]
        struct Made {
            id: String,
            base: String,
            expires_at: i64,
            #[serde(default)]
            opens: String,
        }
        let request = self.request(Method::POST, &[]).json(&match path {
            Some(path) => serde_json::json!({ "site": site, "path": path }),
            None => serde_json::json!({ "site": site }),
        });
        let answer = self.answer(request, StatusCode::CREATED).await?;
        // a parser's error quotes what it read: said without it
        let Ok(made) = answer.json::<Made>().await else {
            bail!("its answer is no share");
        };
        ensure!(is_share_id(&made.id), "its answer has no share ID");
        if path.is_some() && made.opens != "page" {
            // a gate of before shares of one page, which made one of the whole site
            self.end(&made.id).await?;
            bail!("it makes no shares of one page");
        }
        match opens_at(&made.base, site) {
            Some(base) => Ok(Share {
                id: made.id,
                base,
                ends: made.expires_at,
            }),
            None => {
                // nobody will show it
                self.end(&made.id).await?;
                bail!("its answer opens no page of that site");
            }
        }
    }

    /// End the share `id`; one that is gone already is fine.
    pub async fn end(&self, id: &str) -> Result<()> {
        self.answer(self.request(Method::DELETE, &[id]), StatusCode::NO_CONTENT)
            .await
            .map(|_| ())
    }

    fn request(&self, method: Method, path: &[&str]) -> RequestBuilder {
        let mut url = self.url.clone();
        if let Ok(mut segments) = url.path_segments_mut() {
            segments
                .pop_if_empty()
                .extend(["v1", "shares"])
                .extend(path);
        }
        self.http
            .request(method, url)
            .header(AUTHORIZATION, self.token.clone())
    }

    /// The answer to `request` if its status is `expected`. How it went is shown in the bot's
    /// status file.
    async fn answer(&self, request: RequestBuilder, expected: StatusCode) -> Result<Response> {
        let task = supervise::report("share gate");
        let answer = match request.send().await.map_err(reqwest::Error::without_url) {
            Ok(answer) if answer.status() == expected => Ok(answer),
            Ok(answer) => Err(anyhow::anyhow!("it answered {}", answer.status())),
            Err(error) => Err(anyhow::Error::new(error).context("it gave no answer")),
        };
        match &answer {
            Ok(_) => task.ok(),
            Err(error) => task.failed(format!("{error:#}")),
        }
        answer
    }
}

fn is_share_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-".contains(c))
}

/// The gate's `base` as an address of `site` a path can follow.
fn opens_at(base: &str, site: &str) -> Option<Url> {
    let url = Url::parse(base).ok()?;
    let fine = matches!(url.scheme(), "https" | "http")
        && url.host_str() == Some(site)
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && url.path().len() > 1
        && !url.path().ends_with('/');
    fine.then_some(url)
}
