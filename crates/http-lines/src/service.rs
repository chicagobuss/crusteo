//! A service asked one thing at a time, by a caller that waits.

use std::time::Duration;

use super::{Url, request};

/// Where a service is and the token it wants. One value, so that a token is
/// never sent to an address other than its own.
#[derive(Clone)]
pub struct Service {
    url: Url,
    token: Option<String>,
}

impl Service {
    pub fn new(url: Url, token: Option<String>) -> Self {
        Self { url, token }
    }

    /// `GET`s `path` and any query in it, or `POST`s `json` there, and waits
    /// on this thread for the whole answer, of at most `max` bytes and
    /// `limit` in all: its status and body. Not for a thread running async
    /// work.
    pub fn call(
        &self,
        path: &str,
        json: Option<&str>,
        limit: Duration,
        max: usize,
    ) -> Result<(u16, String), String> {
        // What comes back is read as it is.
        let mut headers = vec![("Accept-Encoding".to_string(), "identity".to_string())];
        if let Some(token) = &self.token {
            headers.push(("Authorization".into(), format!("Bearer {token}")));
        }
        if json.is_some() {
            headers.push(("Content-Type".into(), "application/json".into()));
        }
        let method = if json.is_some() { "POST" } else { "GET" };
        let target = self.url.target(path);
        let body = json.unwrap_or_default().as_bytes();
        let answer = async {
            let mut response = request(&self.url, method, &target, &headers, body).await?;
            let body = response.all(max).await?;
            let body = String::from_utf8(body).map_err(std::io::Error::other)?;
            Ok::<_, std::io::Error>((response.status, body))
        };
        super::lines::runtime().block_on(async {
            match tokio::time::timeout(limit, answer).await {
                Ok(answer) => answer.map_err(|err| err.to_string()),
                Err(_) => Err("no answer in time".into()),
            }
        })
    }

    /// [`Service::call`], for a `GET` whose status must say it worked.
    pub fn get(&self, path: &str, limit: Duration, max: usize) -> Result<String, String> {
        match self.call(path, None, limit, max)? {
            (200..300, body) => Ok(body),
            (status, _) => Err(format!("HTTP {status}")),
        }
    }
}
