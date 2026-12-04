/// "192.168.1.20" or "192.168.1.20:1716" from the Connect dialog. Port 1716
/// (KDE Connect's) when none is given. Host names are not resolved.
pub fn parse_address(text: &str) -> Result<std::net::SocketAddr, String> {
    let text = text.trim();
    if let Ok(addr) = text.parse::<std::net::SocketAddr>() {
        return Ok(addr);
    }
    text.parse::<std::net::IpAddr>()
        .map(|ip| std::net::SocketAddr::new(ip, 1716))
        .map_err(|_| {
            format!("\"{text}\" is not a valid IP address. Enter an address like 192.168.1.20.")
        })
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// "Now", "5 min ago", "3 h ago", "2 d ago" from epoch milliseconds.
pub fn relative_time(at_ms: Option<i64>, now_ms: i64) -> String {
    let Some(at) = at_ms else {
        return String::new();
    };
    let minutes = (now_ms - at).max(0) / 60_000;
    match minutes {
        0 => "Now".into(),
        1..=59 => format!("{minutes} min ago"),
        60..=1439 => format!("{} h ago", minutes / 60),
        _ => format!("{} d ago", minutes / 1440),
    }
}

/// "1.2 MB", base 1000 like file managers.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1000.0 && unit < UNITS.len() - 1 {
        size /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

/// Local path from a `file://` URI, or `None` for other schemes.
pub fn file_uri_to_path(uri: &str) -> Option<std::path::PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = rest.get(i + 1..i + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt as _;
        Some(std::ffi::OsString::from_vec(out).into())
    }
    #[cfg(not(unix))]
    {
        String::from_utf8(out).ok().map(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatters_accept_valid_input_and_reject_invalid_input() {
        assert_eq!(
            parse_address(" 192.168.1.20 ").map(|a| a.to_string()),
            Ok("192.168.1.20:1716".into())
        );
        assert_eq!(parse_address("10.0.0.5:1717").map(|a| a.port()), Ok(1717));
        assert_eq!(
            parse_address("[fe80::1]:1716").map(|a| a.is_ipv6()),
            Ok(true)
        );
        for invalid in ["phone.local", "", "1.2.3.4:99999"] {
            assert!(parse_address(invalid).is_err(), "{invalid}");
        }

        assert_eq!(relative_time(None, 0), "");
        assert_eq!(relative_time(Some(1_000), 30_000), "Now");
        assert_eq!(relative_time(Some(0), 15 * 60_000), "15 min ago");
        assert_eq!(relative_time(Some(0), 3 * 3_600_000), "3 h ago");
        assert_eq!(
            relative_time(Some(10), 0),
            "Now",
            "clock skew is not negative"
        );
        assert_eq!(human_size(820), "820 B");
        assert_eq!(human_size(2_100_000), "2.1 MB");
        assert_eq!(
            file_uri_to_path("file:///home/a/My%20File.pdf").as_deref(),
            Some(std::path::Path::new("/home/a/My File.pdf"))
        );
        assert_eq!(file_uri_to_path("https://x"), None);
    }
}
