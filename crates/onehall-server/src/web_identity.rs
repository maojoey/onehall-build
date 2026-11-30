//! Browser-only identity around stock Codeg, owned by the gateway. It never
//! changes API bodies, WebSockets, upstream files or the selected backend.
use crate::gateway::Reply;
use serde_json::Value;

pub const SCRIPT: &str = include_str!("../../../web/gateway/identity.js");
pub const STYLE: &str = include_str!("../../../web/gateway/identity.css");

pub fn decorate(mut reply: Reply, identity: &Value) -> Reply {
    let html = reply.headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v.split(';').next().is_some_and(|s| s.trim().eq_ignore_ascii_case("text/html")));
    let attachment = reply.headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("content-disposition") && v.to_ascii_lowercase().contains("attachment"));
    if reply.status != 200 || !html || attachment {
        return reply;
    }
    let Ok(document) = std::str::from_utf8(&reply.body) else { return reply };
    // JSON inside a script element must not terminate the element even when a
    // registered name contains HTML. The browser uses textContent throughout.
    let config = identity.to_string().replace('&', "\\u0026").replace('<', "\\u003c").replace('>', "\\u003e");
    let assets = format!("<script id=\"onehall-identity-data\" type=\"application/json\">{config}</script><link rel=\"stylesheet\" href=\"/_hall/gateway/identity.css\"><script defer src=\"/_hall/gateway/identity.js\"></script>");
    let at = document.to_ascii_lowercase().find("</head>").unwrap_or(0);
    let mut out = String::with_capacity(document.len() + assets.len());
    out.push_str(&document[..at]);
    out.push_str(&assets);
    out.push_str(&document[at..]);
    reply.body = out.into_bytes();
    // These validators describe the original document, not this hall's page.
    reply.headers.retain(|(k, _)| !["content-length", "etag", "last-modified", "cache-control", "expires"].contains(&k.to_ascii_lowercase().as_str()));
    reply.headers.push(("cache-control".into(), "no-store".into()));
    reply
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_cannot_escape_the_configuration_script_and_downloads_remain_bytes() {
        let identity = serde_json::json!({ "name": "</script><img src=x onerror=alert(1)>" });
        let page = Reply { status: 200, headers: vec![("content-type".into(), "text/html; charset=utf-8".into()), ("etag".into(), "old".into())], body: b"<HTML><HEAD></HEAD><body>ok</body></HTML>".to_vec() };
        let result = decorate(page, &identity);
        let body = String::from_utf8(result.body).unwrap();
        assert!(!body.contains("</script><img"));
        assert!(body.contains("\\u003c/script\\u003e"));
        assert!(body.find("onehall-identity-data").unwrap() < body.find("</HEAD>").unwrap());
        assert!(!result.headers.iter().any(|(k, _)| k == "etag"));
        for (kind, disposition) in [("application/json", ""), ("text/html", "attachment; filename=export.html"), ("text/javascript", "")] {
            let body = vec![0, 128, 255];
            let reply = Reply { status: 200, headers: vec![("content-type".into(), kind.into()), ("content-disposition".into(), disposition.into())], body: body.clone() };
            assert_eq!(decorate(reply, &identity).body, body);
        }
    }
}
