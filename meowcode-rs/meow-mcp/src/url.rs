//! 最小可用的 `new URL()`（只认 http / https）。
//!
//! `mcp.ts` 只在两处真正读 URL：`createStdioOrHttpClient` 的 `url.host`（server 名缺省时用）
//! 与 `createMcpOAuthProvider` 的 `new URL(...).toString()`（token 文件的 issuer）。
//! 这里覆盖这两处需要的规范化：小写 scheme / host、默认端口抹掉、空路径补 `/`、
//! 相对地址按 base 解析。WHATWG 的边角（IDNA、百分号重编码、`..` 折叠）不复刻。

/// 解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUrl {
    /// 小写，不带冒号。
    pub scheme: String,
    /// 小写主机名（IPv6 保留方括号）。
    pub hostname: String,
    pub port: Option<u16>,
    /// 至少是 `/`。
    pub path: String,
    pub query: Option<String>,
    pub fragment: Option<String>,
    pub userinfo: Option<String>,
}

impl ParsedUrl {
    /// `URL.host`：默认端口被抹掉。
    pub fn host(&self) -> String {
        let default_port = if self.scheme == "https" { 443 } else { 80 };
        match self.port {
            Some(port) if port != default_port => format!("{}:{port}", self.hostname),
            _ => self.hostname.clone(),
        }
    }

    /// `URL.origin`
    pub fn origin(&self) -> String {
        format!("{}://{}", self.scheme, self.host())
    }

    /// `URL.href`
    pub fn href(&self) -> String {
        let mut out = format!("{}://", self.scheme);
        if let Some(userinfo) = &self.userinfo {
            out.push_str(userinfo);
            out.push('@');
        }
        out.push_str(&self.host());
        out.push_str(&self.path);
        if let Some(query) = &self.query {
            out.push('?');
            out.push_str(query);
        }
        if let Some(fragment) = &self.fragment {
            out.push('#');
            out.push_str(fragment);
        }
        out
    }

    /// `new URL(relative, base)`
    pub fn join(&self, relative: &str) -> Option<ParsedUrl> {
        if relative.contains("://") {
            return parse_url(relative);
        }
        if let Some(rest) = relative.strip_prefix("//") {
            // 协议相对地址
            return parse_url(&format!("{}://{rest}", self.scheme));
        }
        let (without_fragment, fragment) = match relative.split_once('#') {
            Some((head, tail)) => (head, Some(tail.to_owned())),
            None => (relative, None),
        };
        let (path_part, query) = match without_fragment.split_once('?') {
            Some((head, tail)) => (head, Some(tail.to_owned())),
            None => (without_fragment, None),
        };
        let path = if path_part.is_empty() {
            self.path.clone()
        } else if path_part.starts_with('/') {
            normalize_path(path_part)
        } else {
            let base = self.path.rsplit_once('/').map_or("/", |(head, _)| head);
            normalize_path(&format!("{base}/{path_part}"))
        };
        Some(ParsedUrl {
            scheme: self.scheme.clone(),
            hostname: self.hostname.clone(),
            port: self.port,
            path,
            query,
            fragment,
            userinfo: self.userinfo.clone(),
        })
    }
}

/// 折叠 `.` / `..`，保证以 `/` 开头。
fn normalize_path(path: &str) -> String {
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    let trailing = path.ends_with('/') || path.ends_with("/.") || path.ends_with("/..");
    let mut out = format!("/{}", segments.join("/"));
    if trailing && out.len() > 1 {
        out.push('/');
    }
    out
}

fn is_host_valid(host: &str) -> bool {
    !host.is_empty()
        && !host.chars().any(|ch| {
            ch.is_whitespace()
                || ch.is_control()
                || matches!(ch, '"' | '<' | '>' | '\\' | '^' | '|' | '{' | '}' | '`')
        })
}

/// `new URL(text)`：只认 http / https，解析不了返回 `None`（Node 抛 `TypeError: Invalid URL`）。
pub fn parse_url(text: &str) -> Option<ParsedUrl> {
    let (scheme, rest) = text.split_once("://")?;
    let scheme = scheme.to_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let after = &rest[authority_end..];

    let (userinfo, host_part) = match authority.rsplit_once('@') {
        Some((user, host)) => (Some(user.to_owned()), host),
        None => (None, authority),
    };
    let (hostname, port) = if let Some(stripped) = host_part.strip_prefix('[') {
        let (inside, after_bracket) = stripped.split_once(']')?;
        let port = match after_bracket.strip_prefix(':') {
            None => None,
            Some(digits) => Some(digits.parse::<u16>().ok()?),
        };
        (format!("[{inside}]"), port)
    } else {
        match host_part.rsplit_once(':') {
            Some((name, digits)) => (name.to_owned(), Some(digits.parse::<u16>().ok()?)),
            None => (host_part.to_owned(), None),
        }
    };
    if !is_host_valid(&hostname) {
        return None;
    }

    let (before_fragment, fragment) = match after.split_once('#') {
        Some((head, tail)) => (head, Some(tail.to_owned())),
        None => (after, None),
    };
    let (path, query) = match before_fragment.split_once('?') {
        Some((head, tail)) => (head, Some(tail.to_owned())),
        None => (before_fragment, None),
    };

    Some(ParsedUrl {
        scheme,
        hostname: hostname.to_lowercase(),
        port,
        path: if path.is_empty() {
            "/".to_owned()
        } else {
            path.to_owned()
        },
        query,
        fragment,
        userinfo,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn href_and_host_are_normalized_like_new_url() {
        let url = parse_url("HTTP://Example.COM").expect("可解析");
        assert_eq!(url.href(), "http://example.com/");
        assert_eq!(url.host(), "example.com");
        let url = parse_url("http://127.0.0.1:8080/mcp?x=1#y").expect("可解析");
        assert_eq!(url.href(), "http://127.0.0.1:8080/mcp?x=1#y");
        assert_eq!(url.host(), "127.0.0.1:8080");
        // 默认端口被抹掉
        assert_eq!(parse_url("http://a:80/x").expect("可解析").host(), "a");
        assert_eq!(parse_url("https://a:443/x").expect("可解析").host(), "a");
    }

    #[test]
    fn invalid_urls_are_rejected() {
        assert!(parse_url("not-a-url").is_none());
        assert!(parse_url("ftp://a/b").is_none());
        assert!(parse_url("http://").is_none());
        assert!(parse_url("http://a:99999/").is_none());
    }

    #[test]
    fn relative_endpoints_resolve_against_the_base() {
        let base = parse_url("http://127.0.0.1:9/sse").expect("可解析");
        let joined = base.join("/messages").expect("可解析");
        assert_eq!(joined.href(), "http://127.0.0.1:9/messages");
        let joined = base.join("messages").expect("可解析");
        assert_eq!(joined.href(), "http://127.0.0.1:9/messages");
        let joined = base.join("http://other/x").expect("可解析");
        assert_eq!(joined.origin(), "http://other");
    }
}
