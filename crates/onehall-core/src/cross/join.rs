//! The join code: what a headquarters hands a new branch so it can link up
//! with one paste. It holds the relay address, the headquarters' name, and
//! the branch's id and secret, so it is shown once and treated as a secret.
use super::model::invalid;
use super::store::name_valid;
use crate::error::HallError;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::{Deserialize, Serialize};

const PREFIX: &str = "oh1.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinCode {
    /// Format version.
    pub v: u8,
    /// `ws://` or `wss://` address of the headquarters' `/relay/ws`.
    pub url: String,
    /// The headquarters' own name (a branch grants it by name).
    pub hq: String,
    /// The branch's name as registered.
    pub name: String,
    #[serde(rename = "id")]
    pub hall_id: String,
    pub secret: String,
}

/// `http(s)://host:port[/]` or `ws(s)://...` to the relay address.
pub fn relay_url(base: &str) -> Result<String, HallError> {
    let url = url::Url::parse(base.trim()).map_err(|_| invalid("The headquarters address is not a URL"))?;
    let scheme = match url.scheme() {
        "http" | "ws" => "ws",
        "https" | "wss" => "wss",
        _ => return Err(invalid("The headquarters address must start with http://, https://, ws:// or wss://")),
    };
    let host = url.host_str().ok_or_else(|| invalid("The headquarters address has no host"))?;
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    Ok(format!("{scheme}://{host}{port}/relay/ws"))
}

pub fn encode(code: &JoinCode) -> String {
    format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(serde_json::to_vec(code).unwrap_or_default()))
}

pub fn decode(text: &str) -> Result<JoinCode, HallError> {
    let bad = || invalid("This is not a valid join code");
    // Pasted codes often carry spaces or line breaks.
    let clean: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let body = clean.strip_prefix(PREFIX).ok_or_else(bad)?;
    let bytes = URL_SAFE_NO_PAD.decode(body).map_err(|_| bad())?;
    let code: JoinCode = serde_json::from_slice(&bytes).map_err(|_| bad())?;
    if code.v != 1 || !name_valid(&code.hq) || !name_valid(&code.name) || code.hall_id.is_empty() || code.secret.is_empty() {
        return Err(bad());
    }
    relay_url(&code.url)?;
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> JoinCode {
        JoinCode {
            v: 1,
            url: "ws://192.0.2.7:47700/relay/ws".into(),
            hq: "总堂".into(),
            name: "mac".into(),
            hall_id: "id-1".into(),
            secret: "s3cret".into(),
        }
    }

    #[test]
    fn a_code_round_trips_with_chinese_names() {
        let c = sample();
        assert_eq!(decode(&encode(&c)).unwrap(), c);
        assert!(encode(&c).starts_with("oh1."));
    }

    #[test]
    fn pasted_whitespace_is_ignored() {
        let text = encode(&sample());
        let (a, b) = text.split_at(10);
        assert_eq!(decode(&format!("  {a}\n{b} \n")).unwrap(), sample());
    }

    #[test]
    fn garbage_is_refused() {
        for t in ["", "oh1.", "oh1.!!!", "abc", "oh2.e30", &format!("oh1.{}", URL_SAFE_NO_PAD.encode(b"{\"v\":1}"))] {
            assert!(decode(t).is_err(), "{t}");
        }
        let mut c = sample();
        c.url = "ftp://x/".into();
        assert!(decode(&encode(&c)).is_err());
    }

    #[test]
    fn the_relay_address_is_made_from_the_page_address() {
        assert_eq!(relay_url("http://192.0.2.7:47700").unwrap(), "ws://192.0.2.7:47700/relay/ws");
        assert_eq!(relay_url("https://hall.example/").unwrap(), "wss://hall.example/relay/ws");
        assert_eq!(relay_url("ws://hall.example:80/anything").unwrap(), "ws://hall.example/relay/ws");
        assert_eq!(relay_url("http://[::1]:5/").unwrap(), "ws://[::1]:5/relay/ws");
        assert!(relay_url("file:///x").is_err());
        assert!(relay_url("nonsense").is_err());
    }
}
